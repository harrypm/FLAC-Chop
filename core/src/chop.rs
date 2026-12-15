//! SoX-driven sample-exact cutter.
//!
//! The actual cut is done by SoX: `sox <in> <out> trim <start>s <len>s`, where
//! the `s` suffix makes the numbers sample counts (per channel). This was
//! validated against a real 115 GB RF capture: a 10 s / 20 MSPS request
//! produced exactly 200,000,000 samples, 8-bit, with the 20 kHz header
//! preserved. The default path is a pure sample-exact trim; optional output
//! conversion controls can also apply rate/bit-depth processing.
//!
//! Two backends, selected at build time:
//!  - default: shell out to a `sox` executable (resolved beside the app exe,
//!    then PATH). Used when SoX is a bundled runtime binary (e.g. inside an
//!    AppImage / .app / extracted portable folder).
//!  - `static-sox` cargo feature: link libSoX statically and run the cut
//!    in-process via the effects-chain C API (no external `sox` binary). Used
//!    for the true single-binary Windows build (and any other self-contained
//!    build that static-links libSoX). The effect ordering mirrors the SoX
//!    CLI: user effects (`trim`, optional `sinc`) in order, then the automatic
//!    `rate` effect when the output rate differs, then the output sink —
//!    reproducing `sox in -r R -b B out trim Ss Ls sinc …`.
//!
//! No dither is ever applied: the 6-bit profile is a pure bit-shift
//! requantization (MISRC-style scaling math), which also compresses better.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};

use crate::probe::{self, InputFormat};
#[cfg(not(feature = "static-sox"))]
use std::process::Command;
#[cfg(not(feature = "static-sox"))]
use std::process::Stdio;

// Cancellation for an in-flight cut, uniform across both backends.
//
// `Global` is the legacy single-cut flag: the GUI sets it via `cancel_chop()` /
// `fc_chop_cancel()`; the shell-out backend polls it while waiting on the sox
// child and kills the child promptly when it is set, and the static-sox
// backend checks it before starting the effects chain (in-process libSoX has
// no mid-flow cancellation hook). The flag is cleared at the START of every
// chop, so it must never be shared by parallel cuts: one job starting would
// clear another job's pending cancel, and one cancel request would kill every
// running job.
//
// `Job` is the per-job flag for parallel batch processing: a plain `AtomicI32`
// OWNED BY THE CALLER (the C++ GUI creates one `std::atomic<int>` per queued
// file and passes it to `fc_chop_ex` / `chop_with_options_and_cancel`).
// Nonzero = cancel requested. It is never written or reset here — the caller
// owns its lifetime (it must stay alive for the whole call) and initializes
// it fresh per job.
static CANCEL: AtomicBool = AtomicBool::new(false);

/// Progress of the currently-running single cut (0-100; 101 = idle/not started).
/// The shell-out backend updates it from the SoX `-S` stderr reader thread.
/// The GUI polls it via `fc_chop_get_progress()` from a QTimer.
static PROGRESS: AtomicU32 = AtomicU32::new(101);

/// Read the current progress (0-100, 101 = idle).
pub fn get_progress() -> u32 {
    PROGRESS.load(Ordering::Relaxed)
}

// Caller-authored Vorbis comments for the NEXT cut's output (the GUI's
// pre-conversion metadata editor rows for raw/packed sources, which cannot
// carry tags themselves). Set (or cleared) by the GUI immediately before
// every Process; consumed by that cut's post-cut tag rewrite
// (rewrite_tags_after_cut), which merges them into the output before the
// core's own RF numeric tags (those win).
static PENDING_OUTPUT_COMMENTS: std::sync::Mutex<Vec<String>> =
    std::sync::Mutex::new(Vec::new());

/// Set the caller-authored comments embedded into the NEXT cut's output
/// (replaces any previous pending set; an empty list clears). See
/// [`PENDING_OUTPUT_COMMENTS`].
pub fn set_pending_output_comments(comments: Vec<String>) {
    *PENDING_OUTPUT_COMMENTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = comments;
}

// Bit-perfect output verification (the pre-deletion safety net — see the
// `verify` module and `verify_after_conversion`): after a successful PLAIN
// non-FLAC conversion, decode the output and compare every sample of the
// cut window against the native source read. Enabled by default; the
// GUI/CLI toggle it via `set_verify_output()` / `fc_set_verify_output()`.
static VERIFY_OUTPUT: AtomicBool = AtomicBool::new(true);

/// Enable/disable the bit-perfect output verification (default: enabled).
pub fn set_verify_output(on: bool) {
    VERIFY_OUTPUT.store(on, Ordering::Relaxed);
}

/// Collapse terminal-style `\r` overwrites: within each `\n`-delimited
/// line, keep only the text AFTER the last `\r` — exactly what a terminal
/// would display. SoX `-S` and ld-compress-ng `--progress` both repaint one
/// stderr line with `\r`; the raw byte stream accumulates every intermediate
/// repaint, which alone can overflow the 1024-byte FFI stderr buffer and
/// push the final notes (the compressed summary, the verify verdict) out.
#[cfg(not(feature = "static-sox"))]
fn collapse_cr_lines(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for (i, line) in raw.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        match line.rfind('\r') {
            Some(pos) => out.push_str(&line[pos + 1..]),
            None => out.push_str(line),
        }
    }
    out
}

/// Reduce a SoX `-S` stderr capture to what SoX actually had to SAY.
///
/// `-S` is only there to drive the progress bar, but it also makes SoX print
/// a description of the input (`Input File : …`, rate, duration, and every
/// one of the source's Vorbis comments), a status line it repaints in place,
/// and a closing `Done.`. None of that is a diagnostic, and all of it used to
/// land in the result notes — on a tagged capture it filled the 1024-byte
/// FFI buffer and pushed the verify verdict and the checksum out of it.
///
/// What survives: everything else, verbatim — `sox WARN …` / `sox FAIL …`
/// lines (also when SoX appended one to a status line, which it does because
/// the status line has no newline of its own) and anything the loader or a
/// library printed.
#[cfg(not(feature = "static-sox"))]
fn clean_sox_stderr(raw: &str) -> String {
    let text = collapse_cr_lines(raw);
    let mut out: Vec<&str> = Vec::new();
    let mut in_info_block = false;
    for line in text.split('\n') {
        let t = line.trim_end();
        if in_info_block {
            // The description block runs to the first blank line.
            if t.trim().is_empty() {
                in_info_block = false;
            }
            continue;
        }
        let lead = t.trim_start();
        if lead.is_empty() || lead == "Done." || lead == "Aborted." {
            continue;
        }
        if lead.starts_with("Input File") && lead["Input File".len()..].trim_start().starts_with(':') {
            in_info_block = true;
            continue;
        }
        if lead.starts_with("In:") {
            // A status line: `In:… Out:… [meter] <headroom> Clip:<n>` and then,
            // sometimes, a message SoX printed on the same line.
            if let Some(clip) = lead.find("Clip:") {
                let after = &lead[clip + "Clip:".len()..];
                let msg = after
                    .trim_start()
                    .trim_start_matches(|c: char| !c.is_whitespace())
                    .trim();
                if !msg.is_empty() {
                    out.push(msg);
                }
            }
            continue;
        }
        out.push(t);
    }
    out.join("\n")
}

/// The number of samples SoX has written, from the LAST `-S` status line in
/// a chunk of its stderr: `In:16.7% 00:08:20.00 [00:41:40.00] Out:2.22M […]`.
///
/// `Out:` is the one field that tracks a cut's progress whatever the input
/// is. `In:` is the read position as a share of the WHOLE input — a 20 s cut
/// an hour into a tape sits at "61.2%" from start to finish, reads 0% for a
/// stdin feed, and runs past 100% when the header total has wrapped. (The
/// first version of the progress bar looked for an `overall:` field that no
/// SoX release prints, so it never moved.)
///
/// SoX prints the count to three significant figures with a k/M/G/… suffix
/// (`lsx_sigfigs3`): `0`, `999`, `1.00k`, `525k`, `2.22M`, `12.3M`, `1.05G`.
#[cfg(not(feature = "static-sox"))]
fn parse_sox_out_samples(chunk: &str) -> Option<u64> {
    let pos = chunk.rfind("Out:")?;
    let token: &str = chunk[pos + 4..].split_whitespace().next()?;
    let digits_end = token
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(token.len());
    let value: f64 = token[..digits_end].parse().ok()?;
    let scale = match &token[digits_end..] {
        "" => 1e0,
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        "P" => 1e15,
        "E" => 1e18,
        _ => return None,
    };
    Some((value * scale) as u64)
}

/// Parse ld-compress-ng's `--progress` stderr line — `compressing: 42% (100
/// MiB/240 MiB, ...)` — updating one line with `\r`. Fed raw chunks, returns
/// the last percentage.
#[cfg(not(feature = "static-sox"))]
fn parse_ldc_progress(chunk: &str) -> Option<u32> {
    let marker = "compressing:";
    let pos = chunk.rfind(marker)?;
    let after = chunk[pos + marker.len()..].trim_start();
    let pct_pos = after.find('%')?;
    let num_str = &after[..pct_pos];
    let pct: f64 = num_str.parse().ok()?;
    Some((pct as u32).min(100))
}

/// Which program a child process is: it decides how its stderr is read (the
/// progress line format, what counts as chatter) and what a failure to start
/// it is called.
#[cfg(not(feature = "static-sox"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Sox,
    Ldc,
}

#[cfg(not(feature = "static-sox"))]
impl Tool {
    fn name(self) -> &'static str {
        match self {
            Tool::Sox => "sox",
            Tool::Ldc => "ld-compress-ng",
        }
    }
}

/// What a child's stderr contributes to the 0-100 progress the GUI polls.
#[cfg(not(feature = "static-sox"))]
#[derive(Clone, Copy)]
enum Progress {
    /// Samples written so far (SoX `Out:`) over the samples the cut will
    /// write. Held at 99 until the child exits: the count is rounded to three
    /// figures, so it can read "done" a moment early.
    SoxOut { expected: u64 },
    /// ld-compress-ng's own percentage.
    LdcPercent,
    /// Report nothing: a second pass of a cut, or a parallel batch job (the
    /// one global progress value belongs to the single Chop-tab cut — a batch
    /// job writing to it would make that bar jump around).
    Silent,
}

#[cfg(not(feature = "static-sox"))]
impl Progress {
    fn read(self, stderr_tail: &str) -> Option<u32> {
        match self {
            Progress::SoxOut { expected } => {
                let done = parse_sox_out_samples(stderr_tail)?;
                if expected == 0 {
                    return None;
                }
                Some(((done as f64 / expected as f64) * 100.0).min(99.0) as u32)
            }
            Progress::LdcPercent => parse_ldc_progress(stderr_tail),
            Progress::Silent => None,
        }
    }

    fn reports(self) -> bool {
        !matches!(self, Progress::Silent)
    }
}

#[derive(Clone, Copy)]
enum Cancel<'a> {
    Global,
    Job(&'a AtomicI32),
}

impl Cancel<'_> {
    fn requested(&self) -> bool {
        match self {
            Cancel::Global => CANCEL.load(Ordering::Relaxed),
            Cancel::Job(f) => f.load(Ordering::Relaxed) != 0,
        }
    }

    // Consume the legacy global flag after a cancel was honoured so the next
    // single cut starts clean. Per-job flags are caller-owned and untouched.
    fn consume(&self) {
        if matches!(self, Cancel::Global) {
            CANCEL.store(false, Ordering::Relaxed);
        }
    }
}

// Unique tag for every temp file this process creates (pid + monotonic
// counter). The old pid-only names collided as soon as two cuts ran
// concurrently in one process (parallel batch) — the two jobs would then
// corrupt each other's 6/12-bit pass-1 temps.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_tag() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// Engine for whole-file `.lds` → FLAC conversions (partial cuts always use
/// the SoX path — `ld-compress-ng compress` is whole-file only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LdsBackend {
    /// ld-compress-ng (GPU) when resolvable; fall back to the SoX streaming
    /// path when it is not or when it fails.
    #[default]
    Auto,
    /// Require ld-compress-ng: fail when it is not found (no fallback).
    Ldc,
    /// Always the SoX streaming path.
    Sox,
}

/// Optional post-cut processing controls for SoX.
#[derive(Debug, Clone, Copy, Default)]
pub struct ChopOptions {
    // NOTE: `is_rf` defaults to `false` via `Default` (plain audio), so
    // existing callers that don't set it get non-RF tag semantics.
    /// Output FLAC header sample rate in Hz (e.g. 20000 for 20 MSPS RF files
    /// that use the /1000 header convention). `None` keeps the source rate.
    pub output_rate_hz: Option<u64>,
    /// Requested output bit depth. `None` keeps source precision.
    ///
    /// Note: SoX/FLAC cannot encode true 6-bit FLAC. When this is `Some(6)`,
    /// the command writes an 8-bit FLAC container and applies pure bit-shift
    /// requantization (no dither, matching MISRC-style capture scaling math).
    pub output_bits: Option<u32>,
    /// Apply the wiki-aligned basic RF low-pass profile (`sinc -n 2500 0-...`)
    /// when changing output rate.
    pub basic_rf_filter: bool,
    /// Whether the source is an RF capture (uses the /1000 header convention).
    /// Drives the post-cut Vorbis-tag rewrite (RF_SAMPLE_RATE = header*1000,
    /// RF_TOTAL_SAMPLES = streaminfo*1000, + RF_SAMPLE_RATE_KHZ) so the
    /// output's embedded metadata reflects the new altered capture params.
    /// Also pins non-FLAC inputs to the /1000 SoX stream rate (see
    /// [`sox_input_args`]).
    pub is_rf: bool,
    /// Input container format. `None` (default) sniffs the file by magic or
    /// extension (`probe::sniff_format`) at chop time — the normal path.
    pub input_format: Option<probe::InputFormat>,
    /// Real input sample rate (Hz) for non-FLAC inputs whose stream rate SoX
    /// cannot infer. `None` = derive: raw PCM takes it from the `<n>msps`
    /// filename hint, WAV from its fmt chunk. For RF sources SoX reads the
    /// input pinned to the /1000 convention rate (real/1000) so every
    /// sinc cutoff and resample keeps its FLAC-path semantics; audio sources
    /// use the real rate as-is. Ignored for FLAC (SoX reads the header).
    pub input_rate_hz: Option<f64>,
    /// Channel count for headerless raw PCM (no header to sniff it from).
    /// `None` = 1 (cxadc/DdD RF captures are mono).
    pub input_channels: Option<u32>,
    /// Engine for whole-file `.lds` → FLAC conversions (see [`LdsBackend`]).
    /// The default (Auto) uses the GPU-accelerated ld-compress-ng when it is
    /// resolvable beside the app or on PATH.
    pub lds_backend: LdsBackend,
}

/// SoX CLI args that must precede the input path for the sniffed input
/// format. FLAC: nothing (SoX sniffs the `fLaC` marker). WAV: normally
/// nothing, but a real-rate RF WAV (header > 1 MHz) is pinned to the /1000
/// convention rate so every sinc/rate effect keeps its FLAC-path semantics
/// (the cutoffs are specified against the kHz-rate stream). Raw PCM has no
/// header at all and needs the full `-t <type> -r <rate> -c <ch>` set; its
/// rate is the /1000-convention header rate for RF (msps*1000, exactly what
/// SoX sees for the equivalent FLAC) or the real rate for audio.
/// Returns Err when a raw file has no derivable rate (the probe requires an
/// `<n>msps` filename hint, so this mirrors the probe's own hard error).
#[cfg_attr(feature = "static-sox", allow(dead_code))] // the CLI backend's; unit-tested in both
fn sox_input_args(
    fmt: InputFormat,
    in_path: &str,
    opts: &ChopOptions,
) -> Result<Vec<String>, String> {
    Ok(match fmt {
        // SoX sniffs the fLaC marker. (Ogg FLAC never reaches here: the
        // chop wrapper remuxes it to a temp native FLAC first — the bundled
        // SoX has no Ogg support. Packed .lds never reaches here either:
        // the chop wrapper unpacks the cut window to a temp s16 first.)
        InputFormat::Flac | InputFormat::OggFlac => Vec::new(),
        InputFormat::Lds => {
            return Err(
                "packed .lds must be unpacked to a temp s16 by the chop wrapper first"
                    .to_string(),
            )
        }
        InputFormat::Wav => {
            // Pin only real-rate RF WAVs (header > 1 MHz): override SoX's
            // view of the input rate to the /1000 convention so the sinc
            // cutoffs and the output header stay in FLAC-pipeline units.
            // kHz-convention WAVs and audio WAVs need nothing.
            if opts.is_rf {
                if let Some(real) = wav_header_real_rate(in_path)? {
                    if real > 1_000_000.0 {
                        vec!["-r".into(), (real / 1000.0).to_string()]
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            }
        }
        InputFormat::U8 | InputFormat::S8 | InputFormat::U16 | InputFormat::S16 => {
            let mut args = vec![
                "-t".to_string(),
                fmt.sox_type().unwrap().to_string(),
            ];
            // Raw has no header: the stream rate is REQUIRED (SoX would assume
            // 8 kHz otherwise). RF sources use the /1000 convention rate —
            // identical to the stream rate SoX sees for the equivalent FLAC.
            let real = input_real_rate_hz(in_path, opts)?;
            let stream_rate = if opts.is_rf { real / 1000.0 } else { real };
            args.push("-r".into());
            args.push(stream_rate.to_string());
            args.push("-c".into());
            args.push(opts.input_channels.unwrap_or(1).to_string());
            args
        }
    })
}

/// Real input rate (Hz): explicit override, else the `<n>msps` filename hint.
/// Used only for non-FLAC inputs (SoX reads FLAC/WAV headers itself).
fn input_real_rate_hz(in_path: &str, opts: &ChopOptions) -> Result<f64, String> {
    if let Some(r) = opts.input_rate_hz {
        if r > 0.0 {
            return Ok(r as f64);
        }
    }
    crate::msps::extract_msps(in_path)
        .map(|m| m * 1_000_000.0)
        .ok_or_else(|| {
            "raw input needs a sample rate: rename the file with the rate (e.g. ..._8-bit_20msps.u8) — the <n>msps hint is required".to_string()
        })
}

/// Real rate (Hz) of a WAV input, resolved from its fmt chunk by the probe
/// (the single source of the rate rules). Used to decide whether a WAV needs
/// the /1000-convention rate pin (real-rate RF headers only). Errors when the
/// header can't be parsed — the caller surfaces it instead of guessing.
fn wav_header_real_rate(in_path: &str) -> Result<Option<f64>, String> {
    let res = probe::probe(Path::new(in_path));
    if res.ok {
        Ok(Some(res.real_rate_hz))
    } else {
        Err(res.error)
    }
}

/// Map an RF output sample-rate header (Hz) to a basic wiki profile cutoff
/// (kHz) for SoX `sinc`.
fn rf_filter_cutoff_khz(output_rate_hz: u64) -> Option<u32> {
    match output_rate_hz {
        // 10 MSPS HiFi FM profile (vhs-decode 40msps-to-10msps-8-bit-HiFi.sh:
        // `sinc -n 2500 0-3050` — FM subcarriers sit below ~2.3 MHz, leaving
        // generous margin under the 5 MHz Nyquist of the 10 kHz stream).
        10_000 => Some(3050),
        // 16 MSPS (experimental VHS profile)
        16_000 => Some(7650),
        // 20 MSPS VHS profile
        20_000 => Some(9650),
        // 24 MSPS profile
        24_000 => Some(9400),
        // 28.6 MSPS (8fsc) fallback profile (conservative, same as 24 MSPS profile)
        28_600 => Some(9400),
        _ => None,
    }
}

/// The header-only probe of a native FLAC input that the cut path's
/// decisions share ([`probe::probe_headers`]: no length lookup, no scan, no
/// repeated warnings). `None` for any other format, and for a FLAC whose
/// header cannot be read (SoX then reports the problem in its own words).
fn flac_header_probe(fmt: InputFormat, in_path: &str) -> Option<probe::ProbeResult> {
    if fmt != InputFormat::Flac {
        return None;
    }
    let p = probe::probe_headers(Path::new(in_path));
    p.ok.then_some(p)
}

/// Detect a true 12-bit FLAC source: returns the FLAC header (rate, channels)
/// when the input is a FLAC whose STREAMINFO declares 12 bits. Such files
/// cannot be read by SoX/libSoX at all (non-byte-aligned bit depth — see the
/// note in `chop_with_options`), so every cut of one must come from a claxon
/// decode instead. Shared by both backends (the static-sox backend uses it
/// only to reject the input with a clear message).
fn twelve_bit_flac_source(flac: Option<&probe::ProbeResult>) -> Option<(u32, u32)> {
    let p = flac?;
    if p.bits_per_sample == 12 && p.header_sample_rate > 0 && p.channels > 0 {
        Some((p.header_sample_rate as u32, p.channels as u32))
    } else {
        None
    }
}

/// Outcome of a SoX cut.
pub struct ChopResult {
    pub ok: bool,
    pub exit_code: i32,
    pub stderr: String,
}

// ===========================================================================
// Default backend: shell out to a `sox` executable.
// ===========================================================================

#[cfg(not(feature = "static-sox"))]
mod shelldet {
    use std::env;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::Mutex;

    fn binary_name() -> &'static str {
        if cfg!(windows) {
            "sox.exe"
        } else {
            "sox"
        }
    }

    pub(super) fn candidates() -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(raw) = env::var("FLAC_CHOP_SOX") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                out.push(PathBuf::from(trimmed));
            }
        }
        if let Ok(exe) = env::current_exe() {
            if let Some(dir) = exe.parent() {
                out.push(dir.join(binary_name()));
                #[cfg(target_os = "macos")]
                if let Some(contents_dir) = dir.parent() {
                    out.push(contents_dir.join("Resources").join("bin").join("sox"));
                }
            }
        }
        out.push(PathBuf::from("sox"));
        out
    }

    fn can_run(program: &Path) -> bool {
        Command::new(program)
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Does this SoX have a FLAC handler? `sox --help-format flac` prints
    /// `Format: flac …` when it does and `Cannot find a format called
    /// `flac'.` when it does not. Anything else (a fork with different
    /// wording) is taken as yes — a real lack then shows up as SoX's own
    /// error on the first cut instead of a false refusal here.
    ///
    /// Why this is asked at all: Debian/Ubuntu build SoX with its formats as
    /// separate plugins, loaded from a path compiled into libsox
    /// (`/usr/lib/<triplet>/sox/libsox_fmt_flac.so`, package
    /// libsox-fmt-base). A copy of that `sox` bundled into an AppImage runs
    /// fine and answers `--version`, but on a machine without those plugins
    /// it cannot open a single FLAC — every cut failed with "no handler for
    /// detected file type `flac'".
    fn has_flac(program: &Path) -> bool {
        let probe = Command::new(program)
            .args(["--help-format", "flac"])
            .stdin(Stdio::null())
            .output()
            .ok();
        match probe {
            Some(o) => {
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                );
                !text.contains("Cannot find a format")
            }
            None => true,
        }
    }

    /// The successful resolution, remembered per `FLAC_CHOP_SOX` value: the
    /// lookup spawns up to two processes per candidate and used to run again
    /// for every cut. Failures are never cached — installing SoX while the
    /// app is open must take effect on the next try.
    static RESOLVED: Mutex<Option<(String, PathBuf)>> = Mutex::new(None);

    /// The `sox` to run: the first candidate (FLAC_CHOP_SOX, beside the app,
    /// PATH) that starts AND can handle FLAC. A bundled SoX that lost its
    /// FLAC plugin is passed over for a working one on PATH. Err carries the
    /// message to show the user.
    pub(super) fn resolve() -> Result<PathBuf, String> {
        let key = env::var("FLAC_CHOP_SOX").unwrap_or_default();
        if let Ok(guard) = RESOLVED.lock() {
            if let Some((k, p)) = guard.as_ref() {
                if *k == key {
                    return Ok(p.clone());
                }
            }
        }
        let mut without_flac: Option<PathBuf> = None;
        for cand in candidates() {
            if !can_run(&cand) {
                continue;
            }
            if has_flac(&cand) {
                if let Ok(mut guard) = RESOLVED.lock() {
                    *guard = Some((key, cand.clone()));
                }
                return Ok(cand);
            }
            without_flac.get_or_insert(cand);
        }
        Err(match without_flac {
            Some(p) => format!(
                "SoX was found ({}) but it has no FLAC support, so it cannot cut anything — its FLAC format handler is missing. On Debian/Ubuntu/Mint install it with `sudo apt install libsox-fmt-base`; otherwise install a SoX built with FLAC, or point FLAC_CHOP_SOX at one.",
                p.display()
            ),
            None => "SoX was not found — FLAC-Chop runs the `sox` program for every cut. Linux: `sudo apt install sox libsox-fmt-base` (or your distribution's sox package); macOS: `brew install sox`; Windows: keep the bundled sox.exe beside flac-chop.exe. FLAC_CHOP_SOX=<full path to sox> overrides the search.".to_string(),
        })
    }
}

#[cfg(not(feature = "static-sox"))]
mod ldcdet {
    use std::env;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    fn binary_name() -> &'static str {
        if cfg!(windows) {
            "ld-compress-ng.exe"
        } else {
            "ld-compress-ng"
        }
    }

    pub(super) fn candidates() -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(raw) = env::var("FLAC_CHOP_LDC") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                out.push(PathBuf::from(trimmed));
            }
        }
        if let Ok(exe) = env::current_exe() {
            if let Some(dir) = exe.parent() {
                out.push(dir.join(binary_name()));
                #[cfg(target_os = "macos")]
                if let Some(contents_dir) = dir.parent() {
                    out.push(contents_dir.join("Resources").join("bin").join("ld-compress-ng"));
                }
            }
        }
        out.push(PathBuf::from("ld-compress-ng"));
        out
    }

    fn can_run(program: &Path) -> bool {
        Command::new(program)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    pub(super) fn resolve() -> Option<PathBuf> {
        candidates().into_iter().find(|p| can_run(p))
    }
}

#[cfg(not(feature = "static-sox"))]
/// True when the GPU-accelerated ld-compress-ng CLI is resolvable (beside
/// the app exe, then PATH; FLAC_CHOP_LDC overrides) and responds to
/// `--version`. The GUI surfaces this via `fc_ldc_available()`.
pub fn ldc_available() -> bool {
    ldcdet::resolve().is_some()
}

#[cfg(not(feature = "static-sox"))]
/// The resolved ld-compress-ng CLI path (None when not found) — for tests
/// and tooling that need to run the CLI directly (e.g. probing for a usable
/// compute device before asserting GPU-path behaviour; CI runners have
/// none, so the required-backend tests must skip there, not fail).
pub fn ldc_path() -> Option<std::path::PathBuf> {
    ldcdet::resolve()
}

#[cfg(feature = "static-sox")]
/// The static-sox single-binary backend runs everything in-process (no
/// subprocesses), so the ld-compress-ng CLI is never used there.
pub fn ldc_available() -> bool {
    false
}

#[cfg(feature = "static-sox")]
/// The static-sox backend never uses the ld-compress-ng CLI.
pub fn ldc_path() -> Option<std::path::PathBuf> {
    None
}

#[cfg(not(feature = "static-sox"))]
/// Run the whole-file accelerated conversion through ld-compress-ng:
/// `compress --backend auto --overwrite --progress IN OUT`. The GPU does the
/// FLAC frame analysis (Metal/Vulkan/OpenCL); a frame-threaded writer encodes
/// the selected decisions; the output is native FLAC. Progress parses from
/// the `--progress` stderr line (see [`parse_ldc_progress`]); cancel kills
/// the child (it publishes transactionally from a private staging dir, so a
/// killed or failed run never leaves a partial output). The child's stderr —
/// which ends with the `compressed N bytes (X%, backend, threads)` summary —
/// becomes the result's stderr (surfaced as notes).
fn run_ldc_compress(
    program: &Path,
    in_path: &str,
    out_path: &str,
    cancel: Cancel<'_>,
) -> Result<ChopResult, ChopResult> {
    let mut cmd = Command::new(program);
    cmd.arg("compress");
    // No --backend flag: the default selection is already auto (the first
    // usable of Metal / Vulkan / OpenCL / CPU-libFLAC), and it reports the
    // chosen backend in the summary instead of silently rerunning CPU.
    // The caller's overwrite check already ran (the GUI prompts); the
    // ld-compress-ng staging publication then atomically replaces.
    cmd.arg("--overwrite");
    cmd.arg("--progress");
    cmd.arg(in_path);
    cmd.arg(out_path);
    // Only the single (Chop tab / CLI) cut drives the global progress value.
    let progress = if matches!(cancel, Cancel::Global) {
        Progress::LdcPercent
    } else {
        Progress::Silent
    };
    let (status, stderr, _) = match run_child(cmd, Tool::Ldc, None, cancel, progress) {
        Ok(v) => v,
        Err(cancelled) => {
            // A killed run stages privately and never publishes; remove any
            // partial output defensively anyway (the SoX cancel contract).
            let _ = std::fs::remove_file(out_path);
            return Err(cancelled);
        }
    };
    let ok = status.success();
    if !ok {
        let _ = std::fs::remove_file(out_path);
    }
    Ok(ChopResult {
        ok,
        exit_code: status.code().unwrap_or(-1),
        stderr,
    })
}

/// A stdin feeder: runs on its own thread, writes the child's input stream,
/// and returns when the stream is complete OR the child has stopped reading.
#[cfg(not(feature = "static-sox"))]
type Feed = Box<dyn FnOnce(&mut std::process::ChildStdin) -> Result<(), String> + Send>;

/// Write one batch of a stdin feed. `Ok(false)` = the reader closed the pipe:
/// the feed is over, and that is not an error. SoX stops reading the moment
/// it has the whole trim window, so on a partial cut the feeder still holds
/// audio SoX will never ask for; a cancelled or failed child closes the pipe
/// the same way. The child's exit status and the output validation decide the
/// cut's outcome, not the feeder.
///
/// The feeders must STOP on `Ok(false)`. They used to treat a closed pipe as
/// a successful write and carry on — a 12-bit feed then decoded the rest of
/// the capture into a pipe nobody was reading (a core busy for as long as a
/// full decode takes, after every converted cut), and a cancelled whole-file
/// `.lds` conversion went on reading the remaining hundreds of gigabytes.
#[cfg(not(feature = "static-sox"))]
fn feed_write(sink: &mut impl std::io::Write, buf: &[u8], what: &str) -> Result<bool, String> {
    match sink.write_all(buf) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(format!("{what}: sox stdin write failed: {e}")),
    }
}

#[cfg(not(feature = "static-sox"))]
/// Spawn a child (SoX or ld-compress-ng) and poll it until exit, supporting
/// cancellation. `feed` (when Some) runs on a writer thread that pumps the
/// child's stdin — used for sources SoX cannot read from the file itself:
/// true 12-bit FLAC (decoded to raw s16), packed `.lds` (unpacked to raw
/// s16), and FLAC whose STREAMINFO total stops short of the cut (the frames
/// from the cut on, behind a clean header).
///
/// Returns the exit status, the (cleaned) stderr, and the feeder's error if
/// it reported one. What a feed error means is the caller's call: it may be a
/// stream cut short (the cut must fail) or a broken frame AFTER everything
/// the child needed (an interrupted capture's tail — the cut is complete).
fn run_child(
    mut cmd: Command,
    tool: Tool,
    feed: Option<Feed>,
    cancel: Cancel<'_>,
    progress: Progress,
) -> Result<(std::process::ExitStatus, String, Option<String>), ChopResult> {
    if feed.is_some() {
        // SoX stops reading (and closes the pipe) once it has the full trim
        // window — on a partial cut of a large capture that happens while the
        // feeder still holds megabytes of post-window audio. A delivered
        // SIGPIPE would kill the whole process (the C++ GUI binary does not
        // inherit Rust's SIG_IGN default — observed: exit 141 mid-cut), so
        // ignore it for the feed and let the EPIPE write error be the benign
        // end-of-feed signal instead (see `feed_write`).
        #[cfg(unix)]
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::piped());
    let idle = || {
        if progress.reports() {
            PROGRESS.store(101, Ordering::Relaxed);
        }
    };

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            idle();
            return Err(ChopResult {
                ok: false,
                exit_code: -1,
                stderr: format!("could not start {}: {e}", tool.name()),
            });
        }
    };

    // Feed stdin from a writer thread (when requested). A feed error is
    // captured and handed to the caller after the child exits — an early
    // drop of the stdin pipe would otherwise look like a normal EOF to sox and
    // silently mask the truncation.
    let feed_err = feed.map(|f| {
        let mut stdin = child.stdin.take().expect("stdin was piped");
        let slot = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let slot2 = slot.clone();
        std::thread::spawn(move || {
            if let Err(e) = f(&mut stdin) {
                if let Ok(mut s) = slot2.lock() {
                    *s = Some(e);
                }
            }
            // stdin dropped here → clean EOF for sox
        });
        slot
    });

    // stderr reader thread: reads stderr continuously, turns the child's
    // status line into PROGRESS (SoX `-S` "Out:<samples>" over the expected
    // count, or ld-compress-ng's "compressing: NN%"), and accumulates the
    // text for the notes/error message after exit. EOF is seen when the child
    // exits (or is killed), and the channel delivers the accumulated stderr.
    let mut stderr_handle = child.stderr.take().expect("stderr was piped");
    let (stderr_tx, stderr_rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = [0u8; 4096];
        let mut acc = String::new();
        let mut partial = String::new();
        loop {
            match stderr_handle.read(&mut buf) {
                Ok(0) => break, // EOF: the child exited (or was killed)
                Ok(n) => {
                    let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                    acc.push_str(&chunk);
                    partial.push_str(&chunk);
                    if let Some(pct) = progress.read(&partial) {
                        PROGRESS.store(pct, Ordering::Relaxed);
                    }
                    // Keep only the tail: the status line repaints in place
                    // with \r, so only the last few KB are needed to read it.
                    if partial.len() > 16384 {
                        let mut cut = partial.len() - 8192;
                        while !partial.is_char_boundary(cut) {
                            cut += 1;
                        }
                        partial.drain(..cut);
                    }
                }
                Err(_) => break,
            }
        }
        let text = match tool {
            Tool::Sox => clean_sox_stderr(&acc),
            Tool::Ldc => collapse_cr_lines(&acc),
        };
        let _ = stderr_tx.send(text);
    });

    // Poll try_wait (non-blocking) so a cancel request can kill the child
    // without waiting for the whole (potentially long) cut to finish. Checked
    // every 50 ms — low overhead, sub-100ms cancel latency.
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {}
            Err(e) => {
                // The OS no longer lets us ask about the child: stop it and
                // fail the cut instead of polling forever.
                let _ = child.kill();
                let _ = child.wait();
                idle();
                return Err(ChopResult {
                    ok: false,
                    exit_code: -1,
                    stderr: format!("lost track of the {} process: {e}", tool.name()),
                });
            }
        }
        if cancel.requested() {
            let _ = child.kill();
            let _ = child.wait(); // reap the killed child
            // The stderr reader sees EOF after the kill; wait briefly for
            // the accumulated stderr.
            let stderr = stderr_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap_or_default();
            idle();
            cancel.consume(); // consume the flag
            return Err(ChopResult {
                ok: false,
                exit_code: -1,
                // ALWAYS name the cancel (the GUI's batch worker and the
                // tests classify on the word): a killed child may have left
                // output buffered (observed on macOS — it replaced the
                // message entirely), so keep that only as a diagnostic tail
                // after the classification line.
                stderr: if stderr.trim().is_empty() {
                    "cancelled by user".to_string()
                } else {
                    format!("cancelled by user — {} said:\n{stderr}", tool.name())
                },
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };

    // Normal exit: the stderr reader sees EOF and delivers the text. The
    // reader's last PROGRESS store precedes its send, so this is race-free.
    let stderr = stderr_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap_or_default();
    idle();

    let feed_error = feed_err.and_then(|slot| slot.lock().ok().and_then(|mut s| s.take()));
    Ok((status, stderr, feed_error))
}

/// Open a true 12-bit FLAC source for decoding from the frame that holds
/// `start_samples`. Returns the claxon reader and the index of the first
/// sample it will yield (always <= `start_samples`, less than one block
/// before it).
///
/// claxon cannot seek, so a cut used to decode the capture from sample 0 — a
/// snippet an hour into a 40 MSPS tape decoded 144 billion samples to throw
/// them away. [`crate::flacseek`] finds the frame from the file itself. If
/// the frame lookup fails for any reason the old whole-file decode still
/// works, just slowly.
#[cfg(not(feature = "static-sox"))]
fn open_12bit_source(
    in_path: &str,
    start_samples: u64,
) -> Result<(claxon::FlacReader<Box<dyn std::io::Read + Send>>, u64), String> {
    if start_samples > 0 {
        if let Ok((stream, loc, _)) = crate::flacseek::stream_from(Path::new(in_path), start_samples) {
            let boxed: Box<dyn std::io::Read + Send> = Box::new(stream);
            if let Ok(reader) = claxon::FlacReader::new(boxed) {
                return Ok((reader, loc.first_sample));
            }
        }
    }
    let file = std::fs::File::open(in_path)
        .map_err(|e| format!("12-bit FLAC source is unreadable: {e}"))?;
    let boxed: Box<dyn std::io::Read + Send> = Box::new(file);
    let reader = claxon::FlacReader::new(boxed)
        .map_err(|e| format!("12-bit FLAC source is unreadable: {e}"))?;
    Ok((reader, 0))
}

/// Decode a true 12-bit FLAC into `sink` as raw s16 little-endian, every
/// sample left-justified ×16 — byte-for-byte what SoX would have read from
/// the equivalent 16-bit FLAC. Works for any channel count (claxon yields
/// interleaved samples). Stops as soon as the reader closes the pipe (see
/// [`feed_write`]). Returns the number of samples written.
#[cfg(not(feature = "static-sox"))]
fn pump_12bit_s16<R: std::io::Read>(
    reader: &mut claxon::FlacReader<R>,
    sink: &mut impl std::io::Write,
) -> Result<u64, String> {
    let mut samples = reader.samples();
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut fed: u64 = 0;
    loop {
        buf.clear();
        let mut eof = false;
        for _ in 0..4096 {
            match samples.next() {
                Some(Ok(v)) => {
                    if !(-2048..=2047).contains(&v) {
                        return Err(format!("12-bit source sample {v} outside [-2048, 2047]"));
                    }
                    // Left-justify the 12-bit value into the 16-bit
                    // container (the exact inverse of the >>4 re-encode).
                    buf.extend_from_slice(&((v * 16) as i16).to_le_bytes());
                }
                Some(Err(e)) => return Err(format!("12-bit FLAC source decode failed: {e}")),
                None => {
                    eof = true;
                    break;
                }
            }
        }
        // The partial batch is written BEFORE the end of the stream is
        // honoured, so the final partial FLAC frame's samples are not dropped
        // (a full-length cut would otherwise come up short by up to
        // BLOCK_SIZE-1 samples).
        if !buf.is_empty() {
            if !feed_write(sink, &buf, "12-bit source")? {
                return Ok(fed); // SoX has the window: stop decoding
            }
            fed += (buf.len() / 2) as u64;
        }
        if eof {
            return Ok(fed);
        }
    }
}

#[cfg(not(feature = "static-sox"))]
/// Build the stdin feeder for a true 12-bit FLAC source (see
/// [`pump_12bit_s16`]). The stream starts at the frame holding
/// `start_samples`; the returned index of its first sample is what the
/// caller subtracts from the cut start for SoX's `trim`.
fn make_12bit_s16_feed(in_path: &str, start_samples: u64) -> Result<(Feed, u64), String> {
    let (mut reader, first_sample) = open_12bit_source(in_path, start_samples)?;
    Ok((
        Box::new(move |stdin: &mut std::process::ChildStdin| {
            pump_12bit_s16(&mut reader, stdin).map(|_| ())
        }),
        first_sample,
    ))
}

/// Copy `src` into `sink` until the end of the stream or until the reader
/// closes the pipe (see [`feed_write`]). Returns the number of bytes written.
#[cfg(not(feature = "static-sox"))]
fn pump_bytes(
    src: &mut impl std::io::Read,
    sink: &mut impl std::io::Write,
    what: &str,
) -> Result<u64, String> {
    let mut buf = vec![0u8; 1 << 20];
    let mut fed: u64 = 0;
    loop {
        let n = match src.read(&mut buf) {
            Ok(0) => return Ok(fed),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("{what}: read failed: {e}")),
        };
        if !feed_write(sink, &buf[..n], what)? {
            return Ok(fed);
        }
        fed += n as u64;
    }
}

#[cfg(not(feature = "static-sox"))]
/// Build the stdin feeder for a FLAC whose STREAMINFO total stops short of
/// the cut: the file's own frames from the one holding `start_samples` on,
/// behind a synthesized header whose total reads "unknown"
/// ([`crate::flacseek::stream_from`]). Nothing is decoded or re-encoded here
/// — SoX reads the very same frames it would have read from the file, minus
/// the header field that stopped it. Returns the index of the first sample
/// in the stream (the caller subtracts it from the cut start).
///
/// Why SoX cannot simply read the file: libFLAC refuses to seek past the
/// declared total, and SoX turns that into end-of-file. A capture longer than
/// 2^36 samples (57 min at 20 MSPS, 28.6 min at 40 MSPS) stores a WRAPPED
/// total, so everything past the wrap point was uncuttable — a cut starting
/// there wrote a header-only file, a cut straddling it came up short.
fn make_flac_stream_feed(in_path: &str, start_samples: u64) -> Result<(Feed, u64), String> {
    let (mut stream, loc, _) = crate::flacseek::stream_from(Path::new(in_path), start_samples)?;
    Ok((
        Box::new(move |stdin: &mut std::process::ChildStdin| {
            pump_bytes(&mut stream, stdin, "FLAC stream").map(|_| ())
        }),
        loc.first_sample,
    ))
}

/// The SoX input options for WAV sample data fed on stdin as headerless
/// PCM: what SoX would have taken from the WAV header itself. 8-bit WAV is
/// unsigned, everything wider is signed little-endian. A real-rate RF WAV
/// (header above 1 MHz) is pinned to the /1000 convention, exactly as
/// [`sox_input_args`] pins it when SoX reads the file.
#[cfg_attr(feature = "static-sox", allow(dead_code))] // the CLI backend's; unit-tested in both
fn wav_raw_input_args(w: &crate::wav::WavInfo, opts: &ChopOptions) -> Vec<String> {
    let (real, _) = crate::rate::resolve_wav_rate(u64::from(w.sample_rate));
    let rate = if opts.is_rf && real > 1_000_000.0 {
        (real / 1000.0).to_string()
    } else {
        w.sample_rate.to_string()
    };
    let mut args = vec![
        "-t".to_string(),
        "raw".to_string(),
        "-e".to_string(),
        if w.bits == 8 { "unsigned-integer" } else { "signed-integer" }.to_string(),
        "-b".to_string(),
        w.bits.to_string(),
        "-c".to_string(),
        w.channels.to_string(),
        "-r".to_string(),
        rate,
    ];
    if w.bits > 8 {
        args.push("-L".to_string()); // WAV sample data is little-endian
    }
    args
}

#[cfg(not(feature = "static-sox"))]
/// Build the stdin feeder for a WAV that SoX's own reader cannot be handed:
/// the bytes of the cut window, straight from the data chunk, as the
/// headerless PCM [`wav_raw_input_args`] describes. The stream starts exactly
/// at `start_samples` (a seek: nothing before the cut is read) and ends with
/// the window, or with the data if that comes first.
///
/// Why SoX cannot simply read the file ([`crate::wav`], measured on 14.4.2):
/// past 4 GiB a plain WAV header holds a size that is wrapped, 0xFFFFFFFF or
/// 0, and SoX ends the audio at the wrapped length, one frame short of
/// 4 GiB, or before the first sample. RF64/BW64 it reads — but one path for
/// every WAV whose header is not simply right does not depend on what a
/// given SoX build makes of it. Sony Wave64 the bundled SoX cannot read at
/// all.
fn make_wav_raw_feed(
    in_path: &str,
    w: &crate::wav::WavInfo,
    start_samples: u64,
    length_samples: u64,
) -> Result<Feed, String> {
    use std::io::{Read, Seek, SeekFrom};
    let frame_bytes = w.frame_bytes();
    if frame_bytes == 0 {
        return Err("WAV: zero-size frames (bad fmt chunk)".to_string());
    }
    let start_byte = start_samples
        .checked_mul(frame_bytes)
        .ok_or("cut start out of range")?;
    // Whole frames only, and never past the data span (a trailing tag chunk
    // is not audio).
    if start_byte >= w.data_len {
        return Err(format!(
            "the cut starts at sample {start_samples}, past the end of the audio ({} samples)",
            w.frames()
        ));
    }
    let available = w.data_len.saturating_sub(start_byte) / frame_bytes * frame_bytes;
    let want = length_samples.saturating_mul(frame_bytes).min(available);
    let mut f = std::fs::File::open(in_path).map_err(|e| format!("open failed: {e}"))?;
    f.seek(SeekFrom::Start(w.data_offset.saturating_add(start_byte)))
        .map_err(|e| format!("seek failed: {e}"))?;
    let mut window = f.take(want);
    Ok(Box::new(move |stdin: &mut std::process::ChildStdin| {
        pump_bytes(&mut window, stdin, "WAV data").map(|_| ())
    }))
}

#[cfg(not(feature = "static-sox"))]
/// Where a streamed `.lds` cut starts and what it feeds.
struct LdsFeedPlan {
    /// On-disk sample index of the FIRST sample fed to SoX (the group-aligned
    /// floor of the requested start).
    first_sample: u64,
    /// Leading group-mates before the requested start (0..=3) — the inner SoX
    /// `trim <skip>s` drops them exactly.
    skip: u64,
    /// Total samples the stream yields (skip + length, clamped at the last
    /// whole packing group).
    samples: u64,
}

/// Unpack packed-`.lds` groups from `src` into `sink` as s16 LE (the
/// ld-lds-converter `(value - 512) * 64` scaling) until `target` samples
/// have been written or the reader closes the pipe (see [`feed_write`]).
/// Returns the number of samples written.
#[cfg(not(feature = "static-sox"))]
fn pump_lds_s16(
    src: &mut impl std::io::Read,
    sink: &mut impl std::io::Write,
    target: u64,
) -> Result<u64, String> {
    const BATCH: usize = 8 * 1024 * 1024;
    let mut group = [0u8; 5];
    let mut batch: Vec<u8> = Vec::with_capacity(BATCH);
    let mut queued: u64 = 0; // samples unpacked so far (incl. the skip)
    let mut fed: u64 = 0; // samples actually written
    'outer: while queued < target {
        crate::lds::read_exact_group(src, &mut group)?;
        for s in crate::lds::unpack_group(&group) {
            if queued >= target {
                break 'outer; // the full window has been unpacked
            }
            batch.extend_from_slice(&s.to_le_bytes());
            queued += 1;
        }
        if batch.len() >= BATCH {
            if !feed_write(sink, &batch, "packed .lds")? {
                return Ok(fed); // SoX stopped reading: stop unpacking
            }
            fed = queued;
            batch.clear();
        }
    }
    // The final partial batch is written BEFORE returning (a full-window cut
    // must not come up short).
    if !batch.is_empty() && feed_write(sink, &batch, "packed .lds")? {
        fed = queued;
    }
    Ok(fed)
}

#[cfg(not(feature = "static-sox"))]
/// Build the packed-`.lds` stdin feeder: unpacks ONLY the packing groups
/// covering the cut window straight into SoX's stdin as s16 LE instead of
/// materializing the whole unpacked window as a temp s16 on disk — a
/// whole-file conversion of a 352 GB `.lds` streams through the pipe
/// (~704 GB) without ever needing window-sized free space, and reads the
/// source exactly once.
fn make_lds_s16_feed(
    in_path: &str,
    start_samples: u64,
    length_samples: u64,
) -> Result<(Feed, LdsFeedPlan), String> {
    let file_size = std::fs::metadata(in_path)
        .map_err(|e| format!("stat failed: {e}"))?
        .len();
    let (total, _trailing) = crate::lds::total_samples(file_size);
    if start_samples >= total {
        return Err(format!(
            "start sample {start_samples} is at or past the end of the .lds data ({total} samples)"
        ));
    }
    if length_samples == 0 {
        return Err("length must be > 0".to_string());
    }
    let first_group = start_samples / crate::lds::GROUP_SAMPLES;
    let skip = start_samples % crate::lds::GROUP_SAMPLES; // 0..=3 leading group-mates
    let first_sample = first_group * crate::lds::GROUP_SAMPLES;
    // The stream covers [first_sample, first_sample + skip + len) — the leading
    // group-mates INCLUDED (the inner `trim <skip>s` drops them; see
    // [`crate::lds::unpack_window`]) — clamped at the last whole group (a short
    // stream makes SoX clamp the cut to the file end, like the Ogg path).
    let need = skip + length_samples;
    let available = total - first_sample;
    let target = need.min(available); // total samples the stream will yield

    let in_path = in_path.to_string();
    Ok((
        Box::new(move |stdin: &mut std::process::ChildStdin| {
            use std::io::{BufReader, Seek, SeekFrom};
            let mut src = std::fs::File::open(&in_path)
                .map_err(|e| format!("open failed: {e}"))?;
            src.seek(SeekFrom::Start(first_group * crate::lds::GROUP_BYTES))
                .map_err(|e| format!("seek failed: {e}"))?;
            // Buffered group reads: no per-5-byte syscall storms on huge files.
            let mut src = BufReader::with_capacity(8 << 20, src);
            pump_lds_s16(&mut src, stdin, target).map(|_| ())
        }),
        LdsFeedPlan { first_sample, skip, samples: target },
    ))
}

#[cfg(not(feature = "static-sox"))]
/// Run `sox in out trim <start>s <len>s` with optional output conversion on
/// a NATIVE (non-Ogg) input. [`chop_with_options`] is the public entry point:
/// it remuxes Ogg FLAC inputs to a temp native FLAC and then calls this.
fn chop_native_input(
    in_path: &str,
    out_path: &str,
    start_samples: u64,
    length_samples: u64,
    opts: ChopOptions,
    cancel: Cancel<'_>,
    extra_comments: &[String],
) -> ChopResult {
    chop_native_input_ex(
        in_path,
        out_path,
        start_samples,
        length_samples,
        opts,
        cancel,
        None,
        extra_comments,
    )
}

#[cfg(not(feature = "static-sox"))]
/// The `trim` effect(s) for a cut that starts `skip` samples into the stream
/// SoX reads and keeps `len` samples.
///
/// The `sox` command has a shortcut: when `trim` is its first effect and the
/// start is not 0, it seeks the input to the start instead of reading up to
/// it, whenever it takes the input for seekable. SoX's git snapshot (what
/// MSYS2 builds, so what the Windows bundle runs) takes an input for
/// seekable when `fseek(fp, 0, SEEK_CUR)` succeeds, and on Windows that
/// succeeds on a pipe. Seeking the pipe then fails: on the Windows CI runner
/// every streamed FLAC cut came out empty, and a 12-bit cut that ran out of
/// input was accepted. So a piped input gets a first `trim` that starts at
/// 0 (nothing for the shortcut to act on) and the skip in a second `trim`,
/// which SoX carries out by reading. A file keeps the single `trim` and the
/// seek.
fn trim_args(piped: bool, skip: u64, len: u64) -> Vec<String> {
    let mut args = Vec::with_capacity(6);
    if piped && skip > 0 {
        args.extend(["trim".to_string(), "0s".to_string(), format!("{}s", skip.saturating_add(len))]);
    }
    args.extend(["trim".to_string(), format!("{skip}s"), format!("{len}s")]);
    args
}

#[cfg(not(feature = "static-sox"))]
/// [`chop_native_input`] plus a caller-provided stdin feed: `ext_feed` is
/// (input args that precede the stdin "-" input, the feeder). The packed-`.lds`
/// streaming path uses it — the unpacked window flows straight into SoX.
fn chop_native_input_ex(
    in_path: &str,
    out_path: &str,
    start_samples: u64,
    length_samples: u64,
    opts: ChopOptions,
    cancel: Cancel<'_>,
    ext_feed: Option<(Vec<String>, Feed)>,
    // Caller-authored comments for the output, threaded to the post-cut
    // tag rewrite (the GUI's pre-conversion metadata rows).
    extra_comments: &[String],
) -> ChopResult {
    // 6-bit is emulated on a 6-bit grid in an 8-bit FLAC container via a
    // pure bit-shift requantization (no dither — MISRC-style capture math).
    // SoX has no mid-chain quantizer, so this needs two passes: pass 1
    // quantizes the signal onto the 6-bit grid (vol 0.25 + 8-bit sink
    // rounding), pass 2 rescales x4 so the file keeps the MISRC full-scale
    // container convention (values = 4·round(v/4), never clipped). The x4
    // rescale is lossless on integer samples.
    // Sniff the input container (FLAC / WAV / raw PCM) and build the SoX
    // args that must precede the input path (filetype + rate pin for raw;
    // rate pin only for real-rate RF WAVs).
    let in_fmt = match opts.input_format.map_or_else(
        || probe::sniff_format(Path::new(in_path)),
        Ok,
    ) {
        Ok(f) => f,
        Err(e) => return ChopResult { ok: false, exit_code: -1, stderr: e },
    };
    // ONE header-only probe of a FLAC input serves every decision below (the
    // STREAMINFO repair, the 12-bit routing, whether SoX can reach the cut,
    // the progress scale). This used to be three full probes per cut — and a
    // full probe of an unfinalized capture read the whole file each time.
    let flac = if ext_feed.is_none() {
        flac_header_probe(in_fmt, in_path)
    } else {
        None
    };
    let (si_note, repaired) = maybe_repair_streaminfo(flac.as_ref(), in_path);
    let twelve_bit_source = twelve_bit_flac_source(flac.as_ref());

    // Pure-Rust path for plain trims of true 12-bit FLAC sources: with no
    // conversion requested, `output_bits: None` means "keep source precision"
    // — a true 12-bit FLAC, which SoX cannot write either. Decode → trim →
    // re-encode entirely in Rust (claxon + [`crate::enc12`]), sample-exact by
    // construction. Anything else (bit-depth/rate conversion) goes through the
    // SoX stdin-feed path below, which handles all conversions from the ×16
    // s16 stream.
    if twelve_bit_source.is_some() {
        if opts.output_bits.is_none() && opts.output_rate_hz.is_none() {
            let mut r = chop_12bit_source_pure(
                in_path,
                out_path,
                start_samples,
                length_samples,
                opts.is_rf,
                cancel,
                extra_comments,
            );
            if !si_note.is_empty() {
                r.stderr = if r.stderr.is_empty() {
                    si_note
                } else {
                    format!("{si_note}\n{}", r.stderr)
                };
            }
            return r;
        }
    }
    // True 12-bit FLAC sources with conversions: SoX cannot read non-byte-aligned
    // FLAC at all (sox_precision(FLAC, bps) is 0 unless bps % 8 == 0 —
    // src/formats.c; verified on 14.4.2: it also fails on libFLAC-C-API-written
    // 12-bit files with "data encoding or sample size was not specified"). Feed
    // the cut as a raw s16 stream on stdin instead: decode the 12-bit FLAC
    // sample-exactly (claxon) and left-justify every sample ×16 into the 16-bit
    // container — byte-for-byte what SoX would have read from the equivalent
    // 16-bit FLAC. The rest of the pipeline (trim/sinc/rate/6-bit/12-bit
    // passes) is unchanged; the stream rate is the FLAC header rate (the
    // /1000-convention value for RF, same stream SoX sees for the FLAC).
    // 16-bit raw (u16/s16) can NEVER take the GPU path (16-bit samples do
    // not fit the .lds 10-bit grid): a whole-file Ldc-required conversion
    // gets a clear error instead of a silent SoX run; Auto uses SoX.
    if matches!(in_fmt, InputFormat::U16 | InputFormat::S16)
        && opts.lds_backend == LdsBackend::Ldc
        && opts.input_channels.unwrap_or(1) == 1
        && opts.output_rate_hz.is_none()
        && opts.output_bits.is_none()
        && start_samples == 0
    {
        let file_size = std::fs::metadata(in_path).map(|m| m.len()).unwrap_or(0);
        let total = file_size / 2;
        if file_size > 0 && length_samples >= total {
            return ChopResult {
                ok: false,
                exit_code: -1,
                stderr: "raw 16-bit: the GPU (ld-compress-ng) path packs onto the .lds 10-bit grid, which cannot represent 16-bit samples — use SoX".to_string(),
            };
        }
    }
    // (2) GPU whole-file path for RAW 8-bit captures (u8/s8) — the encoder
    // preference is GLOBAL, not .lds-only: the raw stream packs exactly onto
    // the .lds 10-bit grid ((b-128)*256 / s*256 are multiples of 256, hence
    // always on the 64-grid) and runs through the accelerated ld-compress-ng
    // conversion as a 16-bit native FLAC (ld-compress-ng's wasted-bits
    // support compresses the 8 low zero bits away). Guards: whole-file,
    // PLAIN (no rate/bit-depth/filter processing), MONO (the .lds form is
    // mono), group-aligned size, and exactly 40 MSPS (ld-compress-ng writes
    // the fixed 40 kHz header). 16-bit raw (u16/s16 cannot fit the 10-bit
    // grid) and any other rate always use SoX; Ldc-required gets a clear
    // error instead of a silent SoX run.
    let mut gpu_fallback_note = String::new();
    if matches!(in_fmt, InputFormat::U8 | InputFormat::S8)
        && opts.lds_backend != LdsBackend::Sox
        && opts.input_channels.unwrap_or(1) == 1
        && opts.output_rate_hz.is_none()
        && opts.output_bits.is_none()
        && start_samples == 0
    {
        let file_size = std::fs::metadata(in_path).map(|m| m.len()).unwrap_or(0);
        let rate_ok = file_size > 0
            && file_size % crate::lds::GROUP_SAMPLES == 0
            && length_samples >= file_size
            && input_real_rate_hz(in_path, &opts)
                .map(|r| (r - 40_000_000.0).abs() < 1.0)
                .unwrap_or(false);
        if opts.lds_backend == LdsBackend::Ldc && !rate_ok {
            return ChopResult {
                ok: false,
                exit_code: -1,
                stderr: "raw 8-bit: the GPU (ld-compress-ng) path needs a whole, exactly-40-MSPS, group-aligned mono capture (it packs onto the .lds 10-bit grid and writes the fixed 40 kHz header); this capture does not qualify (use SoX)".to_string(),
            };
        }
        if rate_ok {
            let ldc = ldcdet::resolve();
            if opts.lds_backend == LdsBackend::Ldc && ldc.is_none() {
                return ChopResult {
                    ok: false,
                    exit_code: -1,
                    stderr: "raw 8-bit: GPU (ld-compress-ng) conversion requested but the executable was not found — place ld-compress-ng(.exe) beside the app or on PATH (FLAC_CHOP_LDC overrides)".to_string(),
                };
            }
            if let Some(ldc_program) = &ldc {
                let tmp = raw_lds_temp_path(out_path);
                let _guard = TempFileGuard(tmp.clone());
                let mut gpu_result: Option<ChopResult> = None;
                match pack_raw8_to_lds(Path::new(in_path), in_fmt, &tmp) {
                    Ok(()) => match run_ldc_compress(
                        ldc_program,
                        &tmp.to_string_lossy(),
                        out_path,
                        cancel,
                    ) {
                        Ok(mut res) => {
                            if res.ok {
                                if let Err(msg) = validate_cut_output(out_path, &res.stderr, false) {
                                    res.ok = false;
                                    res.exit_code = -1;
                                    res.stderr = msg;
                                }
                            }
                            if res.ok {
                                rewrite_tags_after_cut(
                                    out_path,
                                    opts.is_rf,
                                    extra_comments,
                                    &mut res,
                                );
                            }
                            gpu_result = Some(res);
                        }
                        Err(failure) => {
                            if opts.lds_backend == LdsBackend::Ldc {
                                return failure; // required: no fallback
                            }
                            let reason = failure.stderr.lines().next().unwrap_or("");
                            gpu_fallback_note = format!(
                                "note: GPU (ld-compress-ng) conversion failed ({reason}); fell back to the SoX path"
                            );
                        }
                    },
                    Err(e) => {
                        if opts.lds_backend == LdsBackend::Ldc {
                            return ChopResult {
                                ok: false,
                                exit_code: -1,
                                stderr: format!("raw 8-bit: pack to .lds failed: {e}"),
                            };
                        }
                        gpu_fallback_note =
                            format!("note: raw pack to .lds failed ({e}); fell back to the SoX path");
                    }
                }
                if let Some(mut res) = gpu_result {
                    let note = format!(
                        "note: raw 8-bit input — packed exactly onto the .lds 10-bit grid ((b\u{b1}128)\u{d7}256) and converted via the GPU ld-compress-ng path"
                    );
                    res.stderr = if res.stderr.is_empty() {
                        note
                    } else {
                        format!("{note}\n{}", res.stderr)
                    };
                    return res;
                }
            }
        }
    }
    // The header total SoX will see for a FLAC it reads from the file: the
    // real count when the repair just patched it, else whatever STREAMINFO
    // declares (0 = unknown).
    let header_total = flac.as_ref().map_or(0, |p| {
        if repaired {
            p.total_samples
        } else {
            p.declared_total_samples
        }
    });
    // Where the stream handed to SoX starts, in source samples: 0 for a file
    // SoX reads itself; the first sample of the located frame for a feed.
    let mut stream_first: u64 = 0;
    let mut reach_note = String::new();
    // SoX is reading a FLAC source through a pipe (the 12-bit decode or the
    // frame stream): it cannot know the input length, which changes how a
    // window that runs past the end shows up (see `validate_cut_output`).
    let mut fed_from_flac = twelve_bit_source.is_some();
    // A WAV whose header SoX's own reader cannot be trusted with — RF64/BW64,
    // Sony Wave64 (no SoX reader at all), or a plain WAV past 4 GiB whose 32-bit size is wrapped, 0xFFFFFFFF or
    // 0 (see `crate::wav`): its samples are fed to SoX from the data chunk
    // instead. An ordinary WAV (None here) is read by SoX as before, and so
    // is one this reader cannot parse — SoX then reports it in its own words.
    let wav_fed = if ext_feed.is_none() && in_fmt == InputFormat::Wav {
        crate::wav::read_info(Path::new(in_path))
            .ok()
            .filter(|w| !w.sox_reads_same_span())
    } else {
        None
    };
    let (in_args, sox_input, stdin_feed): (Vec<String>, String, Option<Feed>) = match ext_feed {
        // A caller-provided stdin stream (the packed-.lds path): the input is
        // stdin ("-") with the caller's raw-s16 input args.
        Some((args, feed)) => (args, "-".to_string(), Some(feed)),
        None => match twelve_bit_source {
            Some((rate, ch)) => match make_12bit_s16_feed(in_path, start_samples) {
                Ok((feed, first)) => {
                    stream_first = first;
                    (
                        vec![
                            "-t".to_string(),
                            "s16".to_string(),
                            "-r".to_string(),
                            rate.to_string(),
                            "-c".to_string(),
                            ch.to_string(),
                        ],
                        "-".to_string(),
                        Some(feed),
                    )
                }
                Err(e) => return ChopResult { ok: false, exit_code: -1, stderr: e },
            },
            // A FLAC that SoX cannot be trusted to seek in by its header:
            //  - the STREAMINFO total stops short of this cut (a 36-bit wrap
            //    on a long capture, or a mis-declared header the repair could
            //    not patch — e.g. a read-only source): libFLAC refuses to
            //    seek past the declared total and SoX reads that as the end
            //    of the audio;
            //  - the total is 0 (an unfinalized capture) and the cut does not
            //    start at 0: libFLAC then guesses where the stream ends, and
            //    when the last frame was cut off mid-write — the normal state
            //    of a capture that was killed — its first probe lands on that
            //    broken frame and the seek fails outright, for EVERY start.
            // Hand SoX the frames from the cut on over stdin instead, behind
            // a header that makes no claim about the length. The frames are
            // found by [`crate::flacseek`], which needs neither.
            None if flac.is_some() && {
                let short = header_total != 0
                    && start_samples.saturating_add(length_samples) > header_total;
                let unfinalized = header_total == 0 && start_samples > 0;
                short || unfinalized
            } =>
            {
                match make_flac_stream_feed(in_path, start_samples) {
                    Ok((feed, first)) => {
                        stream_first = first;
                        fed_from_flac = true;
                        reach_note = if header_total != 0 {
                            format!(
                                "note: the FLAC header declares {header_total} samples, short of this cut (the 36-bit total field overflows on long captures) — cut streamed from the frame at sample {first}"
                            )
                        } else {
                            format!(
                                "note: the FLAC header declares no length (an unfinalized capture) — cut streamed from the frame at sample {first}"
                            )
                        };
                        (
                            vec!["-t".to_string(), "flac".to_string()],
                            "-".to_string(),
                            Some(feed),
                        )
                    }
                    // The header total rules the direct read out: say so.
                    Err(e) if header_total != 0 => {
                        return ChopResult {
                            ok: false,
                            exit_code: -1,
                            stderr: format!(
                                "the cut reaches past the {header_total} samples the FLAC header declares, and the frames could not be located directly: {e}"
                            ),
                        }
                    }
                    // Unknown total: SoX's own seek may still manage.
                    Err(_) => match sox_input_args(in_fmt, in_path, &opts) {
                        Ok(a) => (a, in_path.to_string(), None),
                        Err(e) => return ChopResult { ok: false, exit_code: -1, stderr: e },
                    },
                }
            }
            None if wav_fed.is_some() => {
                let w = wav_fed.as_ref().unwrap();
                // The feed hands SoX integer PCM. Float or compressed data
                // behind a header like this cannot be described to it.
                if w.pcm_tag != 1 || !matches!(w.bits, 8 | 16 | 24 | 32) {
                    return ChopResult {
                        ok: false,
                        exit_code: -1,
                        stderr: format!(
                            "this WAV's header cannot be read by SoX ({}) and its audio is not integer PCM (format {}, {}-bit), so it cannot be fed directly either",
                            w.size_note
                                .clone()
                                .unwrap_or_else(|| format!("a {} container", w.container_name())),
                            w.pcm_tag,
                            w.bits
                        ),
                    };
                }
                match make_wav_raw_feed(in_path, w, start_samples, length_samples) {
                    Ok(feed) => {
                        // The stream starts at the cut itself.
                        stream_first = start_samples;
                        if let Some(why) = &w.size_note {
                            reach_note = format!(
                                "note: {why}; the cut was read straight from the WAV's data chunk"
                            );
                        }
                        (wav_raw_input_args(w, &opts), "-".to_string(), Some(feed))
                    }
                    Err(e) => return ChopResult { ok: false, exit_code: -1, stderr: e },
                }
            }
            None => match sox_input_args(in_fmt, in_path, &opts) {
                Ok(a) => (a, in_path.to_string(), None),
                Err(e) => return ChopResult { ok: false, exit_code: -1, stderr: e },
            },
        },
    };
    // Where the cut starts inside the stream SoX reads (see `trim_args`).
    let skip = start_samples - stream_first;

    // The samples this cut will write, for the progress bar: the cut length,
    // scaled by the rate change when one is requested (the stream rate SoX
    // reads is the `-r` pin of a raw/stdin input, else the file's header rate).
    let expected_out = {
        let in_rate = in_args
            .iter()
            .position(|a| a == "-r")
            .and_then(|i| in_args.get(i + 1))
            .and_then(|v| v.parse::<f64>().ok())
            .or_else(|| flac.as_ref().map(|p| p.header_sample_rate as f64))
            .or_else(|| {
                (in_fmt == InputFormat::Wav)
                    .then(|| probe::probe_headers(Path::new(in_path)))
                    .filter(|p| p.ok)
                    .map(|p| p.header_sample_rate as f64)
            })
            .filter(|r| *r > 0.0);
        match (opts.output_rate_hz.filter(|r| *r > 0), in_rate) {
            (Some(out_rate), Some(in_rate)) => {
                (length_samples as f64 * (out_rate as f64 / in_rate)).round() as u64
            }
            _ => length_samples,
        }
    };
    // Only the single (Chop tab / CLI) cut drives the global progress value.
    let progress = if matches!(cancel, Cancel::Global) {
        Progress::SoxOut { expected: expected_out }
    } else {
        Progress::Silent
    };
    let sox_program = match shelldet::resolve() {
        Ok(p) => p,
        Err(e) => return ChopResult { ok: false, exit_code: -1, stderr: e },
    };

    let six_bit = matches!(opts.output_bits, Some(6));
    let twelve_bit = matches!(opts.output_bits, Some(12));
    // 12-bit output runs the same two-pass shape as 6-bit: pass 1 cuts into a
    // 16-bit temp FLAC (12-bit sources land there exactly ×16 left-justified —
    // the exact inverse of the >>4 re-encode pass), pass 2 produces the true
    // 12-bit FLAC via the `flac` CLI encoder.
    let sink_bits: u32 = match opts.output_bits {
        Some(6) => 8,
        Some(12) => 16,
        Some(b) => b,
        None => 0,
    };
    let tmp_path = if six_bit {
        Some(std::env::temp_dir().join(format!(
            "flac-chop-6bit-{tag}.flac",
            tag = temp_tag()
        )))
    } else if twelve_bit {
        Some(std::env::temp_dir().join(format!(
            "flac-chop-12bit-{tag}.flac",
            tag = temp_tag()
        )))
    } else {
        None
    };

    let mut cmd = Command::new(&sox_program);
    // Global -D: no automatic dithering anywhere (dither noise is
    // incompressible and hurts both SNR and FLAC compression efficiency).
    // Global -S: show progress — SoX repaints an "In:… Out:<samples> …"
    // status line on stderr; the stderr reader thread turns its Out: count
    // into the PROGRESS atomic (and strips the -S chatter from the notes).
    cmd.arg("-D");
    cmd.arg("-S");
    // Input options (filetype/rate/channels) must precede the input path.
    for a in &in_args {
        cmd.arg(a);
    }
    cmd.arg(&sox_input);

    if let Some(rate) = opts.output_rate_hz {
        if rate > 0 {
            cmd.arg("-r").arg(rate.to_string());
        }
    }

    if sink_bits > 0 {
        cmd.arg("-b").arg(sink_bits.to_string());
    }

    let out_target: PathBuf = if six_bit || twelve_bit {
        tmp_path.clone().unwrap()
    } else {
        PathBuf::from(out_path)
    };
    cmd.arg(&out_target);
    cmd.args(trim_args(sox_input == "-", skip, length_samples));

    if let Some(rate) = opts.output_rate_hz {
        if rate > 0 && opts.basic_rf_filter {
            if let Some(cutoff_khz) = rf_filter_cutoff_khz(rate) {
                cmd.arg("sinc")
                    .arg("-n")
                    .arg("2500")
                    .arg(format!("0-{cutoff_khz}"));
            }
        }
    }

    if six_bit {
        // Pass 1 sink: quantize to the 6-bit grid (¼ amplitude, round-to-nearest).
        cmd.arg("vol").arg("0.25");
    }

    let (status, stderr, feed_error) =
        match run_child(cmd, Tool::Sox, stdin_feed, cancel, progress) {
            Ok(v) => v,
            Err(cancelled) => {
                // Clean up the partial pass-1 temp file on failure/cancel.
                if let Some(tmp) = &tmp_path {
                    let _ = std::fs::remove_file(tmp);
                }
                return cancelled;
            }
        };
    let code = status.code().unwrap_or(-1);
    let mut r = ChopResult {
        ok: status.success(),
        exit_code: code,
        stderr,
    };
    // The feeder reported an error. For a FLAC source that is decided by
    // what SoX got, not by the feeder: it reads ahead of SoX, so on a capture
    // that was interrupted mid-frame it runs into the broken last frame
    // AFTER it has delivered a window that ends on the last complete one —
    // and whether SoX had already closed the pipe by then was a race. A
    // window SoX could not complete is caught by the output validation below
    // (strict for piped FLAC), which then carries this error as the reason.
    // Any other feed (packed .lds: a read error mid-window) fails the cut
    // outright, as before.
    let mut feed_trouble = String::new();
    if let Some(e) = feed_error {
        if fed_from_flac {
            feed_trouble = e;
        } else {
            if let Some(tmp) = &tmp_path {
                let _ = std::fs::remove_file(tmp);
            }
            return ChopResult { ok: false, exit_code: -1, stderr: e };
        }
    }

    // Pass 2 (6-bit only): rescale x4 back to full container scale. Lossless
    // on integer samples (every value is already a multiple of 4 after pass 1).
    if r.ok && six_bit {
        let mut cmd2 = Command::new(&sox_program);
        cmd2.arg("-D");
        cmd2.arg(tmp_path.as_ref().unwrap());
        cmd2.arg("-b").arg("8");
        cmd2.arg(out_path);
        cmd2.arg("vol").arg("4");
        // Pass 2 reports no progress: the bar already ran over the cut in
        // pass 1, and this pass only rescales the finished window.
        match run_child(cmd2, Tool::Sox, None, cancel, Progress::Silent) {
            Ok((st, se, _)) => {
                if !st.success() {
                    r.ok = false;
                    r.exit_code = st.code().unwrap_or(-1);
                    r.stderr = if se.trim().is_empty() {
                        format!("6-bit rescale pass failed (sox exit {})", r.exit_code)
                    } else {
                        format!("6-bit rescale pass failed: {se}")
                    };
                }
            }
            Err(cr) => {
                r = cr;
            }
        }
        // The temp file is no longer needed in any path.
        let _ = std::fs::remove_file(tmp_path.as_ref().unwrap());
    }

    // Pass 2 (12-bit only): decode the 16-bit temp FLAC, arithmetic-shift
    // every sample >>4 back onto the 12-bit grid, and encode a TRUE 12-bit
    // FLAC via the `flac` CLI (SoX/libFLAC cannot write 12-bit directly).
    if r.ok && twelve_bit {
        if let Err(e) = encode_true_12bit(tmp_path.as_ref().unwrap(), out_path) {
            r.ok = false;
            r.exit_code = -1;
            r.stderr = e;
        }
        let _ = std::fs::remove_file(tmp_path.as_ref().unwrap());
    }

    if r.ok {
        // A piped FLAC source is also held to its sample count (see
        // `check_piped_output_count`); a resampled cut may round by a
        // sample or two.
        let slack = if opts.output_rate_hz.is_some_and(|r| r > 0) { 2 } else { 0 };
        let verdict = validate_cut_output(out_path, &r.stderr, fed_from_flac).and_then(|()| {
            if fed_from_flac {
                check_piped_output_count(out_path, expected_out, slack, &r.stderr)
            } else {
                Ok(())
            }
        });
        if let Err(msg) = verdict {
            r.ok = false;
            r.exit_code = -1;
            r.stderr = if feed_trouble.is_empty() {
                msg
            } else {
                // Why the audio ended: the source itself broke off there.
                format!("{msg}\nThe source could not be read further: {feed_trouble}")
            };
        }
    } else if !feed_trouble.is_empty() {
        r.stderr = if r.stderr.is_empty() {
            feed_trouble
        } else {
            format!("{feed_trouble}\n{}", r.stderr)
        };
    }
    for note in [reach_note, si_note] {
        if !note.is_empty() {
            r.stderr = if r.stderr.is_empty() {
                note
            } else {
                format!("{note}\n{}", r.stderr)
            };
        }
    }
    // The GPU raw path declined mid-flight (Auto): say why the SoX path ran.
    if !gpu_fallback_note.is_empty() {
        r.stderr = if r.stderr.is_empty() {
            gpu_fallback_note
        } else {
            format!("{gpu_fallback_note}\n{}", r.stderr)
        };
    }
    if r.ok {
        rewrite_tags_after_cut(out_path, opts.is_rf, extra_comments, &mut r);
    }
    r
}

#[cfg(not(feature = "static-sox"))]
/// Where to put the temp .lds for a GPU raw-8-bit conversion: beside the
/// OUTPUT file (the user already needs space there), falling back to the
/// system temp dir.
fn raw_lds_temp_path(out_path: &str) -> PathBuf {
    let name = format!(".flac-chop-rawsrc-{tag}.tmp.lds", tag = temp_tag());
    if let Some(dir) = Path::new(out_path).parent() {
        let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
        let cand = dir.join(&name);
        if std::fs::File::create(&cand).is_ok() {
            return cand;
        }
    }
    std::env::temp_dir().join(name)
}

#[cfg(not(feature = "static-sox"))]
/// Pack a whole RAW 8-bit capture (u8/s8, mono) into a .lds for the GPU path.
/// u8 sample = (b - 128) * 256, s8 sample = s * 256 — always multiples of
/// 256, hence exactly on the .lds 64-grid, so [`crate::lds::pack_group`]
/// quantizes with zero loss and the ld-compress-ng output decodes to
/// exactly the scaled samples. The caller guarantees whole-file + size % 4 == 0.
fn pack_raw8_to_lds(in_path: &Path, fmt: InputFormat, out_lds: &Path) -> Result<(), String> {
    use std::io::{BufReader, BufWriter, Read, Write};
    let mut src = BufReader::with_capacity(
        1 << 20,
        std::fs::File::open(in_path).map_err(|e| format!("open failed: {e}"))?,
    );
    let mut out = BufWriter::with_capacity(
        1 << 20,
        std::fs::File::create(out_lds).map_err(|e| format!("create failed: {e}"))?,
    );
    let scale = |b: u8| -> i16 {
        match fmt {
            InputFormat::U8 => ((i32::from(b) - 128) * 256) as i16,
            InputFormat::S8 => (i32::from(b as i8) * 256) as i16,
            _ => 0,
        }
    };
    let mut carry: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut s16 = [0i16; 4];
    loop {
        let n = src.read(&mut buf).map_err(|e| format!("read failed: {e}"))?;
        if n == 0 {
            break;
        }
        carry.extend_from_slice(&buf[..n]);
        let base = (carry.len() / 4) * 4;
        let mut i = 0;
        while i < base {
            for j in 0..4 {
                s16[j] = scale(carry[i + j]);
            }
            let group = crate::lds::pack_group(&s16);
            out.write_all(&group)
                .map_err(|e| format!("write failed: {e}"))?;
            i += 4;
        }
        carry.drain(..base);
    }
    // The caller guarantees a group-aligned size; a stray tail must be an
    // error, not a silently dropped partial group.
    if !carry.is_empty() {
        return Err(format!(
            "raw input has a {}-byte tail that cannot form a .lds packing group",
            carry.len()
        ));
    }
    out.flush().map_err(|e| format!("flush failed: {e}"))?;
    Ok(())
}

#[cfg(not(feature = "static-sox"))]
/// True if a usable `sox` (one that starts and handles FLAC) is bundled
/// beside the app or on PATH.
pub fn sox_available() -> bool {
    shelldet::resolve().is_ok()
}

#[cfg(not(feature = "static-sox"))]
/// Why SoX cannot be used, as a message for the user — `None` when it can.
/// Distinguishes "not installed" from "installed without FLAC support" (see
/// `shelldet::has_flac`), which need different fixes.
pub fn sox_problem() -> Option<String> {
    shelldet::resolve().err()
}

#[cfg(not(feature = "static-sox"))]
/// Plain trim of a true 12-bit FLAC source, entirely in Rust (no SoX):
/// claxon-decode → drop `start` → take `len` → re-encode with
/// [`crate::enc12`] at the source's header rate. Sample-exact by
/// construction (the encoder's only transform is the identity).
///
/// Cancellable mid-decode (the flag is polled as samples flow; the caller
/// removes the partial output). Mono only ([`crate::enc12`] is a mono encoder; multichannel
/// 12-bit sources with conversions use the SoX path, and without conversions
/// they error here with the explanation).
fn chop_12bit_source_pure(
    in_path: &str,
    out_path: &str,
    start_samples: u64,
    length_samples: u64,
    is_rf: bool,
    cancel: Cancel<'_>,
    // Caller-authored comments for the output (threaded to the tag rewrite).
    extra_comments: &[String],
) -> ChopResult {
    let fail = |stderr: String| ChopResult { ok: false, exit_code: -1, stderr };
    if cancel.requested() {
        cancel.consume();
        return fail("cancelled by user".into());
    }
    // Decoding starts at the frame holding the cut start, not at sample 0
    // (see `open_12bit_source`): `first` is the index of the first sample the
    // reader yields, at most one block before the cut.
    let (mut reader, first) = match open_12bit_source(in_path, start_samples) {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    let si = reader.streaminfo();
    if si.channels != 1 {
        return fail(format!(
            "true 12-bit output supports mono streams (the source has {} channels)",
            si.channels
        ));
    }
    let skip = match usize::try_from(start_samples - first) {
        Ok(s) => s,
        Err(_) => return fail(format!("cut start {start_samples} out of range")),
    };
    let mut decoded: u64 = 0;
    let samples = reader
        .samples()
        .skip(skip)
        .take(usize::try_from(length_samples).unwrap_or(usize::MAX))
        .map(|s| {
            // A long keep-precision cut is minutes of decoding: poll the
            // cancel flag as it goes (every 64k samples — free).
            decoded += 1;
            if decoded & 0xFFFF == 0 && cancel.requested() {
                return Err("cancelled by user".to_string());
            }
            match s {
                Ok(v) if (-2048..=2047).contains(&v) => Ok(v as i16),
                Ok(v) => Err(format!("12-bit source sample {v} outside [-2048, 2047]")),
                Err(e) => Err(format!("12-bit source decode failed: {e}")),
            }
        });
    if let Err(e) = crate::enc12::encode_12bit_mono(samples, si.sample_rate, length_samples, Path::new(out_path)) {
        if e.contains("cancelled") {
            cancel.consume();
        }
        return fail(e);
    }
    // A start past the real end of the stream yields fewer samples than
    // requested and the encoder already rejected the count mismatch, so
    // reaching here means the cut is exact.
    let mut r = ChopResult { ok: true, exit_code: 0, stderr: String::new() };
    rewrite_tags_after_cut(out_path, is_rf, extra_comments, &mut r);
    r
}

// ===========================================================================
// static-sox backend: in-process libSoX effects chain.
// ===========================================================================

#[cfg(feature = "static-sox")]
use crate::sox_ffi;

#[cfg(feature = "static-sox")]
use std::ffi::CString;
#[cfg(feature = "static-sox")]
use std::os::raw::c_char;
#[cfg(feature = "static-sox")]
use std::sync::{Mutex, Once};

#[cfg(feature = "static-sox")]
static SOX_INIT: Once = Once::new();

/// libSoX global state (sox_init, format handlers, effects machinery) is not
/// documented as thread-safe, so static-sox chops serialize on this mutex —
/// parallel callers simply queue here until the running chain finishes. The
/// shell-out backend has no such constraint: every cut is a separate sox
/// *process*.
#[cfg(feature = "static-sox")]
static SOX_FLOW_MUTEX: Mutex<()> = Mutex::new(());

#[cfg(feature = "static-sox")]
fn ensure_sox_init() -> Result<(), String> {
    static mut INIT_OK: bool = false;
    SOX_INIT.call_once(|| {
        unsafe { INIT_OK = sox_ffi::sox_init() == sox_ffi::SOX_SUCCESS; }
    });
    if unsafe { INIT_OK } { Ok(()) } else { Err("sox_init() failed".to_string()) }
}

/// Add a string-arg effect (trim / sinc / dither / rate) to the chain.
#[cfg(feature = "static-sox")]
unsafe fn add_str_effect(
    chain: *mut sox_ffi::sox_effects_chain_t,
    name: &str,
    args: &[CString],
    in_sig: *mut sox_ffi::sox_signalinfo_t,
    out_sig: *const sox_ffi::sox_signalinfo_t,
) -> Result<(), String> {
    let cname = CString::new(name).map_err(|e| format!("effect name nul: {e}"))?;
    let handler = sox_ffi::sox_find_effect(cname.as_ptr());
    if handler.is_null() {
        return Err(format!("sox_find_effect({name}) returned null"));
    }
    let eff = sox_ffi::sox_create_effect(handler);
    if eff.is_null() {
        return Err(format!("sox_create_effect({name}) returned null"));
    }
    let mut argv: Vec<*mut c_char> = args.iter().map(|s| s.as_ptr() as *mut c_char).collect();
    let rc = sox_ffi::sox_effect_options(eff, argv.len() as i32, argv.as_mut_ptr());
    if rc != sox_ffi::SOX_SUCCESS {
        return Err(format!("sox_effect_options({name}) failed: {rc}"));
    }
    let rc = sox_ffi::sox_add_effect(chain, eff, in_sig, out_sig);
    if rc != sox_ffi::SOX_SUCCESS {
        return Err(format!("sox_add_effect({name}) failed: {rc}"));
    }
    Ok(())
}

/// Add the `input` or `output` sink effect, whose single arg is the
/// `sox_format_t*` (cast to `char*`), per example0.c.
#[cfg(feature = "static-sox")]
unsafe fn add_io_effect(
    chain: *mut sox_ffi::sox_effects_chain_t,
    name: &str,
    fmt: *mut sox_ffi::sox_format_t,
    in_sig: *mut sox_ffi::sox_signalinfo_t,
    out_sig: *const sox_ffi::sox_signalinfo_t,
) -> Result<(), String> {
    let cname = CString::new(name).map_err(|e| format!("name nul: {e}"))?;
    let handler = sox_ffi::sox_find_effect(cname.as_ptr());
    if handler.is_null() {
        return Err(format!("sox_find_effect({name}) null"));
    }
    let eff = sox_ffi::sox_create_effect(handler);
    if eff.is_null() {
        return Err(format!("sox_create_effect({name}) null"));
    }
    let mut argv: [*mut c_char; 1] = [fmt as *mut c_char];
    let rc = sox_ffi::sox_effect_options(eff, 1, argv.as_mut_ptr());
    if rc != sox_ffi::SOX_SUCCESS {
        return Err(format!("sox_effect_options({name}) {rc}"));
    }
    let rc = sox_ffi::sox_add_effect(chain, eff, in_sig, out_sig);
    if rc != sox_ffi::SOX_SUCCESS {
        return Err(format!("sox_add_effect({name}) {rc}"));
    }
    Ok(())
}

#[cfg(feature = "static-sox")]
/// Input hints for `sox_open_read` with headerless raw PCM: libSoX cannot
/// guess signal/encoding/filetype without a header. FLAC/WAV pass None
/// (headers are sniffed). A real-rate RF WAV gets only the rate pin.
struct InHints {
    signal: sox_ffi::sox_signalinfo_t,
    encoding: sox_ffi::sox_encodinginfo_t,
    filetype: Option<CString>,
}

#[cfg(feature = "static-sox")]
/// Build the `sox_open_read` hints for the sniffed input format. Mirrors the
/// CLI semantics in [`sox_input_args`]: raw PCM gets filetype + rate +
/// channels (+ signedness), a real-rate RF WAV gets the /1000 rate pin only.
fn in_hints_for(
    fmt: InputFormat,
    in_path: &str,
    opts: &ChopOptions,
) -> Result<Option<InHints>, String> {
    let hints = match fmt {
        InputFormat::Flac | InputFormat::OggFlac => None,
        // Packed .lds never reaches libSoX: the chop wrapper unpacks the cut
        // window to a temp s16 first (see chop_with_options_and_cancel).
        InputFormat::Lds => {
            return Err(
                "packed .lds must be unpacked to a temp s16 by the chop wrapper first"
                    .to_string(),
            )
        }
        InputFormat::Wav => match (opts.is_rf, {
            // libSoX reads the file itself here and cannot be given the real
            // length of a plain WAV whose 32-bit size is wrapped or missing
            // (past 4 GiB — see `crate::wav`); the shell-out backend feeds
            // those from the data chunk. RF64/BW64 libSoX reads natively.
            if let Ok(w) = crate::wav::read_info(Path::new(in_path)) {
                if w.w64 {
                    return Err("Sony Wave64 is not read by this in-process (static-sox) build; cut this file with the standard build".to_string());
                }
                if !w.rf64 && !w.sox_reads_same_span() {
                    return Err(format!(
                        "{} — this in-process (static-sox) build reads WAV through libSoX, which stops at the header's size; cut this file with the standard build",
                        w.size_note.as_deref().unwrap_or("WAV header size is not usable")
                    ));
                }
            }
            wav_header_real_rate(in_path)?
        }) {
            (true, Some(real)) if real > 1_000_000.0 => Some(InHints {
                signal: sox_ffi::sox_signalinfo_t {
                    rate: real / 1000.0,
                    ..sox_ffi::sox_signalinfo_t::default()
                },
                encoding: sox_ffi::sox_encodinginfo_t::default(),
                filetype: None,
            }),
            _ => None,
        },
        _ => {
            let real = input_real_rate_hz(in_path, opts)?;
            let stream_rate = if opts.is_rf { real / 1000.0 } else { real };
            let (bits, encoding) = match fmt {
                InputFormat::U8 => (8u32, sox_ffi::SOX_ENCODING_UNSIGNED),
                InputFormat::S8 => (8, sox_ffi::SOX_ENCODING_SIGN2),
                InputFormat::U16 => (16, sox_ffi::SOX_ENCODING_UNSIGNED),
                _ => (16, sox_ffi::SOX_ENCODING_SIGN2),
            };
            Some(InHints {
                signal: sox_ffi::sox_signalinfo_t {
                    rate: stream_rate,
                    channels: opts.input_channels.unwrap_or(1),
                    precision: bits,
                    length: 0,
                    mult: std::ptr::null_mut(),
                },
                encoding: sox_ffi::sox_encodinginfo_t {
                    encoding,
                    bits_per_sample: bits,
                    ..sox_ffi::sox_encodinginfo_t::default()
                },
                filetype: Some(
                    CString::new(fmt.sox_type().unwrap())
                        .map_err(|e| format!("input filetype has an embedded NUL: {e}"))?,
                ),
            })
        }
    };
    Ok(hints)
}

#[cfg(feature = "static-sox")]
/// Run one in-process libSoX effects chain: input → trim → [sinc] →
/// [rate, if output rate differs] → [vol] → output. No dither is ever added.
/// `in_hints` carries the headerless-raw/rate-pin input hints (None for
/// FLAC/WAV). Pass 2 of the 6-bit flow reads a temp FLAC → None.
unsafe fn run_chain(
    in_path: &str,
    out_path: &str,
    start_samples: u64,
    length_samples: u64,
    opts: &ChopOptions,
    quantize_vol: Option<f64>,
    in_hints: Option<&InHints>,
) -> Result<(), String> {
    let (in_c, out_c) = match (CString::new(in_path), CString::new(out_path)) {
        (Ok(i), Ok(o)) => (i, o),
        (Err(e), _) | (_, Err(e)) => return Err(format!("path nul: {e}")),
    };

    // Pointers for sox_open_read: nulls for FLAC/WAV (sniffed), the hint
    // structs for raw/rate-pinned inputs ( CString outlives the call ).
    let (sig_ptr, enc_ptr, ft_ptr) = match in_hints {
        Some(h) => (
            &h.signal as *const sox_ffi::sox_signalinfo_t,
            &h.encoding as *const sox_ffi::sox_encodinginfo_t,
            h.filetype.as_ref().map(|c| c.as_ptr()).unwrap_or(std::ptr::null()),
        ),
        None => (
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
        ),
    };

    unsafe {
        let in_fmt = sox_ffi::sox_open_read(
            in_c.as_ptr(), sig_ptr, enc_ptr, ft_ptr,
        );
        if in_fmt.is_null() {
            return Err("sox_open_read failed".into());
        }

        // Build the output signal/encoding from the input, applying the
        // requested rate / bit-depth overrides (the `-r` / `-b` equivalents).
        let mut out_signal = (*in_fmt).signal;
        let mut out_encoding = (*in_fmt).encoding;
        if let Some(rate) = opts.output_rate_hz {
            if rate > 0 {
                out_signal.rate = rate as f64;
            }
        }
        if let Some(bits) = opts.output_bits {
            if bits == 6 {
                out_signal.precision = 8;
                out_encoding.bits_per_sample = 8;
            } else if bits > 0 {
                out_signal.precision = bits;
                out_encoding.bits_per_sample = bits;
            }
        }
        out_signal.length = 0; // let the writer infer length from the chain.

        let out_fmt = sox_ffi::sox_open_write(
            out_c.as_ptr(), &out_signal, &out_encoding,
            std::ptr::null(), std::ptr::null(), None,
        );
        if out_fmt.is_null() {
            sox_ffi::sox_close(in_fmt);
            return Err("sox_open_write failed".into());
        }

        let chain = sox_ffi::sox_create_effects_chain(&(*in_fmt).encoding, &(*out_fmt).encoding);
        if chain.is_null() {
            sox_ffi::sox_close(out_fmt);
            sox_ffi::sox_close(in_fmt);
            return Err("sox_create_effects_chain failed".into());
        }

        // `in_sig` is mutated by sox_add_effect as effects change the stream;
        // start from the input signal and let each effect update it.
        let mut in_sig = (*in_fmt).signal;
        let out_sig_ref = (*out_fmt).signal;

        let mut err: Option<String> = None;
        if let Err(e) = add_io_effect(chain, "input", in_fmt, &mut in_sig, &out_sig_ref) {
            err = Some(e);
        }
        if err.is_none() {
            let a0 = CString::new(format!("{}s", start_samples)).unwrap();
            let a1 = CString::new(format!("{}s", length_samples)).unwrap();
            if let Err(e) = add_str_effect(chain, "trim", &[a0, a1], &mut in_sig, &out_sig_ref) {
                err = Some(e);
            }
        }
        if err.is_none() {
            if let Some(rate) = opts.output_rate_hz {
                if rate > 0 && opts.basic_rf_filter {
                    if let Some(cutoff) = rf_filter_cutoff_khz(rate) {
                        let s0 = CString::new("-n").unwrap();
                        let s1 = CString::new("2500").unwrap();
                        let s2 = CString::new(format!("0-{cutoff}")).unwrap();
                        if let Err(e) = add_str_effect(chain, "sinc", &[s0, s1, s2], &mut in_sig, &out_sig_ref) {
                            err = Some(e);
                        }
                    }
                }
            }
        }
        // Automatic `rate` effect: the SoX CLI inserts this when the output
        // rate differs from the stream's current rate. The library API does
        // NOT auto-insert, so add it explicitly before the output sink.
        if err.is_none() {
            if let Some(rate) = opts.output_rate_hz {
                if rate > 0 && (in_sig.rate as u64) != rate {
                    let r = CString::new(rate.to_string()).unwrap();
                    if let Err(e) = add_str_effect(chain, "rate", &[r], &mut in_sig, &out_sig_ref) {
                        err = Some(e);
                    }
                }
            }
        }
        if err.is_none() {
            if let Some(v) = quantize_vol {
                let a = vol_effect_args(v);
                if let Err(e) = add_str_effect(chain, "vol", &[a], &mut in_sig, &out_sig_ref) {
                    err = Some(e);
                }
            }
        }
        if err.is_none() {
            if let Err(e) = add_io_effect(chain, "output", out_fmt, &mut in_sig, &out_sig_ref) {
                err = Some(e);
            }
        }

        // Borrow `err` (it is matched again below); the flow's own message is
        // carried by `err`/the final match, so the second tuple field is unused.
        let (ok, _flow_msg) = match &err {
            Some(e) => (false, e.clone()),
            None => {
                let rc = sox_ffi::sox_flow_effects(chain, None, std::ptr::null_mut());
                if rc == sox_ffi::SOX_SUCCESS {
                    (true, String::new())
                } else {
                    (false, format!("sox_flow_effects failed: {rc}"))
                }
            }
        };

        sox_ffi::sox_delete_effects_chain(chain);
        sox_ffi::sox_close(out_fmt);
        sox_ffi::sox_close(in_fmt);

        match (err, ok) {
            (Some(e), _) => Err(e),
            (None, true) => Ok(()),
            (None, false) => Err("sox_flow_effects failed".into()),
        }
    }
}

#[cfg(feature = "static-sox")]
unsafe fn vol_effect_args(v: f64) -> CString {
    CString::new(format!("{v}")).unwrap()
}

#[cfg(feature = "static-sox")]
/// Run the cut in-process via libSoX on a NATIVE (non-Ogg) input. The 6-bit
/// profile is a pure bit-shift requantization (no dither): pass 1 quantizes
/// onto the 6-bit grid (vol 0.25 + 8-bit sink rounding), pass 2 rescales x4
/// back to the MISRC full-scale container convention (values =
/// 4·round(v/4), lossless on integer samples, never clipped).
/// [`chop_with_options`] is the public entry point (it remuxes Ogg FLAC first).
fn chop_native_input(
    in_path: &str,
    out_path: &str,
    start_samples: u64,
    length_samples: u64,
    opts: ChopOptions,
    cancel: Cancel<'_>,
    // Caller-authored comments for the output, threaded to the post-cut
    // tag rewrite (the GUI's pre-conversion metadata rows).
    extra_comments: &[String],
) -> ChopResult {
    // libSoX is not thread-safe: one in-process cut at a time; parallel
    // callers queue on this lock until the running chain finishes.
    let _sox_lock = SOX_FLOW_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // The static-sox backend runs the cut in-process via sox_flow_effects,
    // which has no mid-flow cancellation hook. Honour a cancel that was
    // requested before the chain starts; once flow begins it runs to
    // completion (the shipping builds use the shell-out backend, which can
    // cancel mid-cut).
    if cancel.requested() {
        return ChopResult { ok: false, exit_code: -1, stderr: "cancelled by user".into() };
    }
    if let Err(e) = ensure_sox_init() {
        return ChopResult { ok: false, exit_code: -1, stderr: e };
    }

    // Sniff the input container and build the sox_open_read hints for
    // headerless raw PCM / real-rate RF WAV rate pins (None for FLAC/WAV).
    let (in_fmt, hints) = match opts
        .input_format
        .map_or_else(|| probe::sniff_format(Path::new(in_path)), Ok)
        .and_then(|f| in_hints_for(f, in_path, &opts).map(|h| (f, h)))
    {
        Ok(v) => v,
        Err(e) => return ChopResult { ok: false, exit_code: -1, stderr: e },
    };
    // libSoX cannot read true 12-bit FLAC either (same non-byte-aligned
    // precision check as the CLI) — reject with the explanation instead of a
    // bare "sox_open_read failed".
    let flac = flac_header_probe(in_fmt, in_path);
    if twelve_bit_flac_source(flac.as_ref()).is_some() {
        return ChopResult {
            ok: false,
            exit_code: -1,
            stderr: "the input is a true 12-bit FLAC, which libSoX cannot read (non-byte-aligned bit depth); use a build that shells out to the sox CLI".into(),
        };
    }
    let (si_note, _repaired) = maybe_repair_streaminfo(flac.as_ref(), in_path);

    let result: Result<(), String> = (|| {
        let six_bit = matches!(opts.output_bits, Some(6));
        let twelve_bit = matches!(opts.output_bits, Some(12));
        unsafe {
            if six_bit {
                // Pass 1: quantize to the 6-bit grid (vol 0.25, 8-bit sink) into
                // a temp file; pass 2 rescales x4 back to full container scale.
                let tmp = std::env::temp_dir()
                    .join(format!("flac-chop-6bit-{tag}.flac", tag = temp_tag()));
                let tmp_str = tmp.to_string_lossy().into_owned();
                if let Err(e) = run_chain(
                    in_path,
                    &tmp_str,
                    start_samples,
                    length_samples,
                    &opts,
                    Some(0.25),
                    hints.as_ref(),
                ) {
                    return Err(e);
                }
                // Pass 2: rescale x4 (lossless on integer samples). No rate
                // change, no filter — the temp file is already the finished cut.
                let r2 = run_chain(&tmp_str, out_path, 0, length_samples, &opts, Some(4.0), None);
                let _ = std::fs::remove_file(&tmp_str);
                r2
            } else if twelve_bit {
                // Pass 1: the cut into a 16-bit temp FLAC (12-bit sources land
                // there exactly ×16 left-justified); pass 2 = true 12-bit encode
                // via the shared `flac` CLI helper.
                let tmp = std::env::temp_dir()
                    .join(format!("flac-chop-12bit-{tag}.flac", tag = temp_tag()));
                let tmp_str = tmp.to_string_lossy().into_owned();
                let mut pass1 = opts.clone();
                pass1.output_bits = Some(16);
                if let Err(e) = run_chain(
                    in_path,
                    &tmp_str,
                    start_samples,
                    length_samples,
                    &pass1,
                    None,
                    hints.as_ref(),
                ) {
                    return Err(e);
                }
                let r2 = encode_true_12bit(Path::new(&tmp_str), out_path);
                let _ = std::fs::remove_file(&tmp_str);
                r2
            } else {
                run_chain(
                    in_path,
                    out_path,
                    start_samples,
                    length_samples,
                    &opts,
                    None,
                    hints.as_ref(),
                )
            }
        }
    })();

    let mut r = match result {
        Ok(()) => ChopResult { ok: true, exit_code: 0, stderr: String::new() },
        Err(e) => ChopResult { ok: false, exit_code: -1, stderr: e },
    };
    if r.ok {
        if let Err(msg) = validate_cut_output(out_path, &r.stderr, false) {
            r.ok = false;
            r.exit_code = -1;
            r.stderr = msg;
        }
    }
    if !si_note.is_empty() {
        r.stderr = if r.stderr.is_empty() {
            si_note
        } else {
            format!("{si_note}\n{}", r.stderr)
        };
    }
    // Rewrite the RF Vorbis tags on the output to reflect the new cut
    // (MISRC-GUI embedding model). Non-fatal: the cut already succeeded, so a
    // tag-rewrite failure is surfaced as a warning in stderr, not a hard fail.
    if r.ok {
        rewrite_tags_after_cut(out_path, opts.is_rf, extra_comments, &mut r);
    }
    r
}

#[cfg(feature = "static-sox")]
/// SoX is statically linked, so it is always available.
pub fn sox_available() -> bool {
    true
}

#[cfg(feature = "static-sox")]
/// SoX is statically linked: there is never a problem to report.
pub fn sox_problem() -> Option<String> {
    None
}

// ===========================================================================
// Shared helpers.
// ===========================================================================

/// Deletes the remuxed Ogg-window temp file on every return path.
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Where to put the temp s16 for a packed .lds window: next to the OUTPUT
/// file (same placement policy as the Ogg window remux — the user already
/// needs space there), falling back to the system temp dir. Only used by the
/// static-sox backend now (in-process libSoX reads files); the shell-out
/// backend streams the unpacked window straight into the sox stdin pipe.
#[cfg(feature = "static-sox")]
fn lds_window_temp_path(out_path: &str) -> PathBuf {
    let name = format!(".flac-chop-ldssrc-{tag}.tmp.s16", tag = temp_tag());
    if let Some(dir) = Path::new(out_path).parent() {
        let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
        let cand = dir.join(&name);
        if std::fs::File::create(&cand).is_ok() {
            return cand;
        }
    }
    std::env::temp_dir().join(name)
}

/// Cut a packed 10-bit `.lds` input (DdD/ld-decode raw RF — see
/// [`crate::lds`]). Only the packing groups covering the cut are unpacked,
/// with the reference ld-lds-converter scaling `(value - 512) * 64` (the
/// stream is byte-for-byte what that tool's unpack writes).
///
/// Shell-out backend: the unpacking STREAMS straight into SoX's stdin (the
/// same contract as the true-12-bit feed, [`make_lds_s16_feed`]) — no temp
/// s16 is ever materialized, so a whole-file conversion of a huge `.lds`
/// needs no window-sized free space and reads the source exactly once (the
/// old temp-file path wrote the ENTIRE unpacked window to disk first — a
/// 352 GB `.lds` unpacked to a ~704 GB s16 — then read it all back to
/// compress it). Static-sox backend: in-process libSoX reads files, so the
/// unpacked window keeps the temp-s16 form there.
fn chop_lds_input(
    in_path: &str,
    out_path: &str,
    start_samples: u64,
    length_samples: u64,
    opts: ChopOptions,
    cancel: Cancel<'_>,
    // Caller-authored comments for the output, threaded to the post-cut
    // tag rewrite (the GUI's pre-conversion metadata rows).
    pending_extra: &[String],
) -> ChopResult {
    // The temp/stream filename carries no <n>msps hint: pin the stream rate
    // from the .lds probe (msps hint or the 40 MSPS ld-decode default).
    let p = probe::probe(Path::new(in_path));
    if !p.ok {
        return ChopResult {
            ok: false,
            exit_code: -1,
            stderr: p.error,
        };
    }

    let (first_sample, samples, mut r);
    #[cfg(not(feature = "static-sox"))]
    {
        // (1) PLAIN whole-file + ld-compress-ng resolvable: run the GPU-
        // accelerated native-FLAC conversion (Metal/Vulkan/OpenCL frame
        // analysis + a frame-threaded writer). Validated on real captures:
        // ~4x faster and ~4% smaller than the SoX streaming path, decoding
        // byte-exact. PLAIN only: ld-compress-ng compresses the .lds as-is
        // (16-bit at the /1000-convention header rate) — a rate/bit-depth/
        // filter conversion cannot be expressed, so processed cuts always
        // take the SoX path. LdsBackend::Sox skips it, Ldc requires it, Auto
        // falls back to the SoX path below when it is not found or fails.
        let ldc = if opts.lds_backend == LdsBackend::Sox {
            None
        } else {
            ldcdet::resolve()
        };
        // ld-compress-ng writes a FIXED 40 kHz FLAC header (the .lds format
        // convention — `compress` has no rate option): only exactly-40-MSPS
        // captures can take the GPU path, or the output would be mislabeled
        // (a 20 MSPS capture would present as 40 MSPS with a halved duration).
        let rate_ok = (p.real_rate_hz - 40_000_000.0).abs() < 1.0;
        let whole_file = start_samples == 0
            && length_samples >= p.total_samples
            && opts.output_rate_hz.is_none()
            && opts.output_bits.is_none();
        // The rate guard applies only where the GPU path would engage
        // (whole-file + plain): partial cuts and processed conversions run
        // SoX regardless of the preference, so they must not error out.
        if whole_file && opts.lds_backend == LdsBackend::Ldc && !rate_ok {
            return ChopResult {
                ok: false,
                exit_code: -1,
                stderr: format!(
                    "packed .lds: the GPU (ld-compress-ng) path writes the fixed .lds-format 40 kHz header — only exactly-40-MSPS captures can use it; this one probes as {:.0} MSPS (use SoX)",
                    p.real_rate_hz / 1_000_000.0
                ),
            };
        }
        let whole_file = whole_file && rate_ok;
        // The required-binary check follows the same rule as the rate guard:
        // it applies only where the GPU path would actually engage
        // (whole-file + plain + 40 MSPS). Partial cuts and processed
        // conversions run SoX regardless of the preference — a missing
        // binary must not error them out (CI's sox-only runner exposed the
        // old unconditional ordering: a partial Ldc cut failed with the
        // not-found error instead of just running SoX).
        if whole_file && opts.lds_backend == LdsBackend::Ldc && ldc.is_none() {
            return ChopResult {
                ok: false,
                exit_code: -1,
                stderr: "packed .lds: GPU (ld-compress-ng) conversion requested but the executable was not found — place ld-compress-ng(.exe) beside the app or on PATH (FLAC_CHOP_LDC overrides)".to_string(),
            };
        }
        let mut ldc_result: Option<ChopResult> = None;
        let mut ldc_note = String::new();
        if whole_file {
            if let Some(ldc_program) = &ldc {
                match run_ldc_compress(ldc_program, in_path, out_path, cancel) {
                    Ok(mut res) => {
                        if res.ok {
                            if let Err(msg) = validate_cut_output(out_path, &res.stderr, false) {
                                res.ok = false;
                                res.exit_code = -1;
                                res.stderr = msg;
                            }
                        }
                        if res.ok {
                            rewrite_tags_after_cut(
                                out_path,
                                opts.is_rf,
                                pending_extra,
                                &mut res,
                            );
                        }
                        ldc_result = Some(res);
                    }
                    Err(failure) => {
                        if opts.lds_backend == LdsBackend::Ldc {
                            return failure; // required: no fallback
                        }
                        // Auto: report and fall through to the SoX path.
                        let reason = failure.stderr.lines().next().unwrap_or("");
                        ldc_note = format!(
                            "note: ld-compress-ng conversion failed ({reason}); fell back to the SoX path"
                        );
                    }
                }
            }
        }
        if let Some(res) = ldc_result {
            r = res;
            first_sample = 0;
            samples = p.total_samples;
        } else {
        // (2) Streaming path: unpack straight into SoX's stdin — no temp s16.
        let (feed, plan) = match make_lds_s16_feed(in_path, start_samples, length_samples) {
            Ok(v) => v,
            Err(e) => {
                return ChopResult {
                    ok: false,
                    exit_code: -1,
                    stderr: format!("packed .lds: {e}"),
                }
            }
        };
        // The raw-s16 stdin stream pinned to the /1000-convention stream rate
        // for RF — exactly what sox_input_args(S16) pinned for the old
        // temp-file path (a byte-identical stream into SoX).
        let stream_rate = if p.is_rf {
            p.real_rate_hz / 1000.0
        } else {
            p.real_rate_hz
        };
        let in_args = vec![
            "-t".to_string(),
            "s16".to_string(),
            "-r".to_string(),
            stream_rate.to_string(),
            "-c".to_string(),
            "1".to_string(),
        ];
        let mut inner = opts;
        inner.input_format = Some(InputFormat::S16);
        inner.input_rate_hz = Some(p.real_rate_hz);
        r = chop_native_input_ex(
            "-", // the input is the unpacked stdin stream
            out_path,
            plan.skip, // the leading group-mates the inner trim drops
            // The window as the stream holds it (clamped at the last whole
            // group). With the skip in a second `trim` (see `trim_args`),
            // asking for more would read as "audio shorter than expected"
            // and fail a window that is clamped by design.
            plan.samples - plan.skip,
            inner,
            cancel,
            Some((in_args, feed)),
            pending_extra,
        );
        first_sample = plan.first_sample;
        samples = plan.samples;
        if !ldc_note.is_empty() {
            r.stderr = if r.stderr.is_empty() {
                ldc_note
            } else {
                format!("{ldc_note}\n{}", r.stderr)
            };
        }
        }
    }
    #[cfg(feature = "static-sox")]
    {
        // Static-sox path: in-process libSoX reads files — unpack the covering
        // window to a temp s16 next to the output, then run on that file.
        let tmp = lds_window_temp_path(out_path);
        let _guard = TempFileGuard(tmp.clone());
        let win = match crate::lds::unpack_window(
            Path::new(in_path),
            &tmp,
            start_samples,
            length_samples,
            &|| cancel.requested(),
        ) {
            Ok(w) => w,
            Err(e) => {
                if e.contains("cancelled") {
                    cancel.consume(); // consume the flag
                }
                return ChopResult {
                    ok: false,
                    exit_code: -1,
                    stderr: format!("packed .lds: {e}"),
                };
            }
        };
        let mut inner = opts;
        inner.input_format = Some(InputFormat::S16);
        inner.input_rate_hz = Some(p.real_rate_hz);
        r = chop_native_input(
            &tmp.to_string_lossy(),
            out_path,
            start_samples - win.first_sample,
            length_samples,
            inner,
            cancel,
            pending_extra,
        );
        first_sample = win.first_sample;
        samples = win.samples;
    }
    let note = format!(
        "note: packed .lds input — cut from an unpacked 10-bit window of samples {}..{} (the ld-lds-converter (value-512)*64 scaling)",
        first_sample,
        first_sample + samples
    );
    r.stderr = if r.stderr.is_empty() {
        note
    } else {
        format!("{note}\n{}", r.stderr)
    };
    r
}

/// Where to put the temp native FLAC for an Ogg FLAC window: next to the
/// OUTPUT file (the user already needs space there, and `/tmp` is often a
/// RAM-backed tmpfs), falling back to the system temp dir if that directory
/// is not writable.
fn ogg_window_temp_path(out_path: &str) -> PathBuf {
    let name = format!(".flac-chop-oggsrc-{tag}.tmp.flac", tag = temp_tag());
    if let Some(dir) = Path::new(out_path).parent() {
        let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
        let cand = dir.join(&name);
        if std::fs::File::create(&cand).is_ok() {
            return cand;
        }
    }
    std::env::temp_dir().join(name)
}

/// Cut `length_samples` samples starting at `start_samples` from `in_path`,
/// with the optional rate / bit-depth conversion in `opts`. Public entry point
/// for both backends. Uses the legacy global cancel flag (`cancel_chop`) —
/// single-cut callers; see [`chop_with_options_and_cancel`] for parallel runs.
///
/// Ogg FLAC inputs (the real-world `.ldf`) are first reduced to exactly the
/// pages covering the cut and remuxed — losslessly, no re-encode — into a
/// temporary native FLAC ([`crate::ogg::remux_window`]); the normal SoX /
/// 12-bit pipeline then runs on that file with the start shifted by the
/// window's first sample. The bundled SoX has no Ogg support, so this is what
/// makes `.ldf` work in the release builds (and the static-sox backend).
///
/// Packed `.lds` inputs (DdD/ld-decode 10-bit raw RF) are handled the same
/// way: only the packing groups covering the cut are unpacked ([`crate::lds`],
/// the ld-lds-converter bit layout and scaling) into a temp s16, on which the
/// normal pipeline then runs ([`chop_lds_input`]).
pub fn chop_with_options(
    in_path: &str,
    out_path: &str,
    start_samples: u64,
    length_samples: u64,
    opts: ChopOptions,
) -> ChopResult {
    chop_with_options_and_cancel(in_path, out_path, start_samples, length_samples, opts, None)
}

/// Per-job cancel variant of [`chop_with_options`] for parallel batch runs.
///
/// `cancel_flag` is a caller-owned [`AtomicI32`] (the C++ GUI passes one
/// `std::atomic<int>` per queued file; nonzero = cancel requested). It is
/// polled like the global flag but never written or reset here — the caller
/// owns its lifetime. `None` selects the legacy global flag, which is cleared
/// at the start of every chop and therefore must not be shared by parallel
/// jobs.
pub fn chop_with_options_and_cancel(
    in_path: &str,
    out_path: &str,
    start_samples: u64,
    length_samples: u64,
    opts: ChopOptions,
    cancel_flag: Option<&AtomicI32>,
) -> ChopResult {
    // The output must never be the input. SoX opens (and truncates) its
    // output before it reads a sample, so "cut the capture onto itself" does
    // not fail — it destroys the capture: a 56 MB source was left as a 7.8 KB
    // stub, with exit 1 as the only sign. Same file under another spelling
    // (a relative path, a symlink, a hard link) counts.
    if same_file(Path::new(in_path), Path::new(out_path)) {
        return ChopResult {
            ok: false,
            exit_code: -1,
            stderr: "the output file is the input file itself — writing the cut there would destroy the source capture. Choose a different output name.".to_string(),
        };
    }
    let before = OutputState::of(out_path);
    let r = chop_dispatch(
        in_path,
        out_path,
        start_samples,
        length_samples,
        opts,
        cancel_flag,
    );
    if !r.ok {
        // A cut that failed or was cancelled leaves nothing behind: whatever
        // it wrote to the output path is a header-only stub or a truncated
        // stream, and a later run would otherwise find it, take it for a
        // finished cut, and skip or number around it.
        before.discard_if_written(out_path);
    }
    r
}

/// What was at the output path before the cut started — so a failed cut can
/// remove what IT wrote there without ever touching a file it did not (a cut
/// refused before SoX starts must leave an existing output exactly as it is).
struct OutputState {
    /// (length, modification time) of the pre-existing file, if any.
    existing: Option<(u64, Option<std::time::SystemTime>)>,
}

impl OutputState {
    fn of(out_path: &str) -> Self {
        Self {
            existing: std::fs::metadata(out_path)
                .ok()
                .map(|m| (m.len(), m.modified().ok())),
        }
    }

    /// Remove the output if this cut created or rewrote it.
    fn discard_if_written(&self, out_path: &str) {
        let Ok(now) = std::fs::metadata(out_path) else {
            return; // nothing there
        };
        if !now.is_file() {
            return;
        }
        let untouched = match &self.existing {
            Some((len, modified)) => *len == now.len() && *modified == now.modified().ok(),
            None => false,
        };
        if !untouched {
            let _ = std::fs::remove_file(out_path);
        }
    }
}

/// True when `a` and `b` name the same existing file — by canonical path
/// (resolves relative spellings, `..`, symlinks, and on Windows case), and on
/// Unix also by device + inode (hard links).
fn same_file(a: &Path, b: &Path) -> bool {
    // A path that does not exist yet cannot be the (existing) input.
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if ma.dev() == mb.dev() && ma.ino() == mb.ino() {
            return true;
        }
    }
    #[cfg(not(unix))]
    let _ = (&ma, &mb);
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// The cut itself: format dispatch, verification, provenance notes. See
/// [`chop_with_options_and_cancel`] for the contract around it.
fn chop_dispatch(
    in_path: &str,
    out_path: &str,
    start_samples: u64,
    length_samples: u64,
    opts: ChopOptions,
    cancel_flag: Option<&AtomicI32>,
) -> ChopResult {
    let cancel = match cancel_flag {
        Some(f) => Cancel::Job(f),
        None => Cancel::Global,
    };
    // Only the single (Chop tab / CLI) cut owns the global cancel flag and
    // the global progress value; parallel batch/sync jobs touch neither.
    let single = matches!(cancel, Cancel::Global);
    if single {
        // Clear a stale flag left by a previous single cut. Per-job flags are
        // caller-owned and never touched here.
        CANCEL.store(false, Ordering::Relaxed);
        // Reset the progress (0% = started; updated by the stderr reader
        // thread; the GUI polls fc_chop_get_progress() from a QTimer).
        PROGRESS.store(0, Ordering::Relaxed);
    }
    // The single-cut (Global) path owns the caller-authored output comments
    // (the GUI's pre-conversion metadata editor rows): take them HERE — at
    // the cut START — so exactly this cut consumes them (the take window is
    // one statement, not the whole cut), threaded down to the post-cut tag
    // rewrite. Per-job (batch/sync) cuts never touch them.
    let pending_extra: Vec<String> = if matches!(cancel, Cancel::Global) {
        std::mem::take(&mut *PENDING_OUTPUT_COMMENTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()))
    } else {
        Vec::new()
    };
    // Early failures never reach a sox child: go straight back to idle.
    let fail = |stderr: String| {
        if single {
            PROGRESS.store(101, Ordering::Relaxed);
        }
        ChopResult { ok: false, exit_code: -1, stderr }
    };
    let fmt = match opts
        .input_format
        .map_or_else(|| probe::sniff_format(Path::new(in_path)), Ok)
    {
        Ok(f) => f,
        Err(e) => return fail(e),
    };
    // Whether the conversion processes the samples (rate/bit-depth change)
    // and the RF flag — read before `opts` is consumed by the dispatch
    // below. Only a PLAIN conversion can be bit-perfect (the verify pass
    // depends on this); is_rf drives the post-completion tag pass.
    let processed = opts.output_rate_hz.is_some() || opts.output_bits.is_some();
    let is_rf = opts.is_rf;
    let mut r = if fmt != InputFormat::OggFlac {
        // Packed .lds (DdD 10-bit): unpack the cut window to a temp s16 first,
        // then run the normal pipeline on that (chop_lds_input).
        if fmt == InputFormat::Lds {
            chop_lds_input(
                in_path,
                out_path,
                start_samples,
                length_samples,
                opts,
                cancel,
                &pending_extra,
            )
        } else {
            chop_native_input(
                in_path,
                out_path,
                start_samples,
                length_samples,
                opts,
                cancel,
                &pending_extra,
            )
        }
    } else {
        let tmp = ogg_window_temp_path(out_path);
        let _guard = TempFileGuard(tmp.clone());
        let win = match crate::ogg::remux_window(
            Path::new(in_path),
            &tmp,
            start_samples,
            length_samples,
            &|| cancel.requested(),
        ) {
            Ok(w) => w,
            Err(e) => {
                if e.contains("cancelled") {
                    cancel.consume(); // consume the flag
                }
                return fail(format!("Ogg FLAC: {e}"));
            }
        };
        let mut inner = opts;
        inner.input_format = Some(InputFormat::Flac);
        let mut r = chop_native_input(
            &tmp.to_string_lossy(),
            out_path,
            start_samples - win.first_sample,
            length_samples,
            inner,
            cancel,
            &pending_extra,
        );
        let note = format!(
            "note: Ogg FLAC input — cut from a lossless native-FLAC remux of samples {}..{} ({} frames)",
            win.first_sample,
            win.first_sample + win.samples,
            win.frames
        );
        r.stderr = if r.stderr.is_empty() { note } else { format!("{note}\n{}", r.stderr) };
        r
    };
    // Bit-perfect output verification (the pre-deletion safety net): plain
    // non-FLAC conversions prove the output decodes back to the source
    // before the user deletes it; processed conversions report an explicit
    // skip; FLAC/Ogg sources are lossless by construction (no note).
    if r.ok && VERIFY_OUTPUT.load(Ordering::Relaxed) {
        verify_after_conversion(
            in_path,
            out_path,
            fmt,
            start_samples,
            length_samples,
            processed,
            &mut r,
        );
    }
    // Post-completion provenance, part 1: the SOURCE file's whole-byte
    // SHA-256 embedded in the output's Vorbis tags (SOURCE_SHA256) — the
    // permanent record of exactly which source bytes produced this output,
    // surviving the source's deletion (a later decompression of the output
    // can be byte-compared against it). Conversions only — a FLAC-family
    // source is a cut of a kept file, not a replaced one. The output's own
    // whole-file checksum cannot be embedded in itself (writing the tag
    // changes the bytes); FLAC's STREAMINFO md5 remains the format's own
    // decoded-audio integrity record.
    if r.ok
        && matches!(
            fmt,
            InputFormat::Lds
                | InputFormat::Wav
                | InputFormat::U8
                | InputFormat::S8
                | InputFormat::U16
                | InputFormat::S16
        )
    {
        match crate::sha256::file_sha256(Path::new(in_path)) {
            Ok(hex) => {
                let extra = vec![format!("SOURCE_SHA256={hex}")];
                if let Err(e) =
                    crate::tags::rewrite_cut_tags(Path::new(out_path), is_rf, &extra)
                {
                    append_note(
                        &mut r,
                        &format!("warning: SOURCE_SHA256 tag embed failed: {e}"),
                    );
                }
            }
            Err(e) => append_note(
                &mut r,
                &format!("warning: source checksum could not be computed: {e}"),
            ),
        }
    }
    // Part 2, LAST (after every tag write, so it matches the FINAL file
    // bytes): the completed OUTPUT's whole-file SHA-256 as a note — the
    // same value `sha256sum <file>` / `certutil -hashfile <file> SHA256`
    // reports, for re-checking the file at any time after the source is
    // deleted.
    if r.ok {
        match crate::sha256::file_sha256(Path::new(out_path)) {
            Ok(hex) => append_note(&mut r, &format!("sha256(output): {hex}")),
            Err(e) => append_note(
                &mut r,
                &format!("warning: output checksum could not be computed: {e}"),
            ),
        }
    }
    r
}

// ===========================================================================
// 12-bit FLAC (MISRC/HdSDAOH standard): true signed 12-bit samples
// [-2048, 2047], STREAMINFO bits_per_sample = 12, mono.
// ===========================================================================

/// Pass 2 of the 12-bit flow (both backends): decode the 16-bit temp FLAC
/// sample-exactly, arithmetic-shift every sample >>4 back onto the 12-bit
/// grid, and encode a TRUE 12-bit FLAC ([`crate::enc12`]).
///
/// The shift is the exact inverse of the ×16 left-justification SoX applied
/// writing the 16-bit temp (a 12-bit source value v lands there as v × 16),
/// so a 12-bit → 12-bit cut round-trips sample-exactly. The output header
/// rate comes from the temp FLAC's own STREAMINFO (SoX already applied any
/// `-r` there). No external encoder is used: no CLI encoder can write 12-bit
/// FLAC (flac/SoX/ffmpeg all refuse or round it — see the [`crate::enc12`]
/// module docs), while the MISRC standard needs STREAMINFO bps = 12 exactly.
fn encode_true_12bit(tmp_path: &Path, out_path: &str) -> Result<(), String> {
    use claxon::FlacReader;

    let mut reader = FlacReader::open(tmp_path)
        .map_err(|e| format!("12-bit re-encode: temp FLAC unreadable: {e}"))?;
    let si = reader.streaminfo();
    if si.bits_per_sample != 16 {
        return Err(format!(
            "12-bit re-encode: expected a 16-bit temp FLAC, got {}-bit",
            si.bits_per_sample
        ));
    }
    if si.channels != 1 {
        return Err(format!(
            "12-bit output supports mono streams (the cut has {} channels)",
            si.channels
        ));
    }
    let rate = si.sample_rate;
    let total = si
        .samples
        .ok_or_else(|| "12-bit re-encode: temp FLAC has an unknown total".to_string())?;

    // Stream the temp FLAC through the >>4 shift into the 12-bit encoder.
    let mut samples = reader.samples();
    let shifted = std::iter::from_fn(move || {
        match samples.next() {
            Some(Ok(w)) => Some(Ok((w >> 4) as i16)), // arithmetic shift: 16-bit -> 12-bit grid
            Some(Err(e)) => Some(Err(format!(
                "12-bit re-encode: temp FLAC decode failed: {e}"
            ))),
            None => None,
        }
    });
    crate::enc12::encode_12bit_mono(shifted, rate, total, Path::new(out_path))
}

/// Repair a mis-declared STREAMINFO total on a FLAC input before the cut.
/// Some capture writers never seek back to finalize the header: the MISRC
/// HiFi writer stores the real count / 1000, so SoX trusts the declared total
/// and refuses every cut past it ("Start position is after expected end of
/// audio"). When the probe has an authoritative count (RF_TOTAL_SAMPLES tag)
/// that differs from the declared value and fits the 36-bit field, patch the
/// field in place ([`crate::streaminfo`]). Returns a note for stderr
/// (possibly empty) and whether the header now holds the real total. A repair
/// that cannot be done never blocks the cut: a total that does not fit the
/// field (a capture past 2^36 samples) or a file that cannot be written (a
/// read-only source) is cut through the stdin stream instead
/// ([`make_flac_stream_feed`]), which needs no header at all.
fn maybe_repair_streaminfo(flac: Option<&probe::ProbeResult>, in_path: &str) -> (String, bool) {
    let Some(p) = flac else {
        return (String::new(), false);
    };
    if !p.total_samples_known || !p.total_samples_from_vorbis {
        // No authoritative count → nothing to repair.
        return (String::new(), false);
    }
    let declared = p.declared_total_samples;
    let real = p.total_samples;
    if declared == 0 || real == declared {
        return (String::new(), false);
    }
    match crate::streaminfo::repair_declared_total(Path::new(in_path), declared, real) {
        Ok(true) => (
            format!(
                "note: repaired STREAMINFO declared total ({declared} → {real}, per the RF_TOTAL_SAMPLES tag) — the capture writer never finalized the header"
            ),
            true,
        ),
        Ok(false) => (String::new(), false),
        // Not a warning any more: the cut does not depend on the repair.
        Err(e) => (
            format!("note: the STREAMINFO total was left as written ({e})"),
            false,
        ),
    }
}

/// Sanity-check a successful SoX run before declaring the cut good. Two
/// failure classes both produce `sox exit 0` + a corrupt output file:
/// 1. The input's STREAMINFO total lies (trimmed/piped writers) and SoX's
///    trim cannot reach the planned start — it emits "audio shorter than
///    expected" and writes a header-only FLAC (metadata, zero frames).
/// 2. Any other in-flight failure that still exits 0.
/// A real cut is always ≥ 1 audio frame; the metadata blocks alone are
/// ~110 bytes, so < 200 bytes means no frames were written.
///
/// `piped_flac`: the cut came from a FLAC source SoX read through a pipe. SoX
/// then does not know how long the input is, and reports a window it could
/// not complete as a bare "Last N position(s) not reached." — without the
/// "(audio shorter than expected)" it adds for a file. Such a cut is just as
/// short, so it is rejected just the same: a FLAC cut that came out shorter
/// than asked for was silently accepted whenever the source was 12-bit.
/// (Packed `.lds` windows are clamped at the end of the data by design, so
/// they keep the lenient check.)
fn validate_cut_output(out_path: &str, stderr: &str, piped_flac: bool) -> Result<(), String> {
    if stderr.contains("audio shorter than expected")
        || (piped_flac && stderr.contains("position(s) not reached"))
    {
        // SoX ran out of audio before the cut window was complete. That is
        // one of two things, and the message must not guess which: the file
        // holds less audio than its header/tags say (a trimmed or interrupted
        // capture), or the window runs past the real end of the stream.
        return Err(format!(
            "the audio ended before the cut was complete, so the cut would have been shorter than asked for and was rejected — the file holds less audio than its header or tags declare, or the cut runs past the real end of the stream.\n{stderr}"
        ));
    }
    let len = std::fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);
    // A header-only FLAC ends exactly where its metadata chain ends. Use the
    // real metadata end when the output parses as FLAC, so a legitimately tiny
    // cut (a few samples is ~130 bytes, under the old fixed 200-byte rule) is
    // accepted; fall back to the fixed threshold only for unparseable files.
    let frameless = match std::fs::File::open(out_path)
        .map_err(|e| e.to_string())
        .and_then(|mut f| probe::find_audio_offset(&mut f))
    {
        Ok(audio_off) => len <= audio_off,
        Err(_) => len < 200,
    };
    if frameless {
        let said = if stderr.trim().is_empty() {
            String::new()
        } else {
            format!("\n{stderr}")
        };
        return Err(format!(
            "no audio was written ({len}-byte output) — the cut window lies past the real end of the stream, or the input's header total is unreliable{said}"
        ));
    }
    Ok(())
}

#[cfg(not(feature = "static-sox"))]
/// Hold a cut from a FLAC source that SoX read through a pipe (the 12-bit
/// decode, the frame stream) to its sample count. What SoX says about a
/// window it could not finish is not enough on its own: on the Windows CI
/// runner a 12-bit cut that ran out of input came back with exit 0 and no
/// "not reached" warning. The count is the output's STREAMINFO total, which
/// SoX fills in when it closes the (seekable) output file.
///
/// `expected`: the samples the cut should hold, scaled by any rate change;
/// `slack`: how far a resampled cut may round away from it. Skipped when
/// the header cannot say: a non-FLAC output, a total of 0, or a cut of
/// 2^36 samples or more (the field wraps).
fn check_piped_output_count(
    out_path: &str,
    expected: u64,
    slack: u64,
    stderr: &str,
) -> Result<(), String> {
    if expected == 0 || expected >= 1u64 << 36 {
        return Ok(());
    }
    let p = probe::probe_headers(Path::new(out_path));
    if !p.ok || p.format != InputFormat::Flac || p.declared_total_samples == 0 {
        return Ok(());
    }
    let got = p.declared_total_samples;
    if got.saturating_add(slack) < expected {
        let said = if stderr.trim().is_empty() {
            String::new()
        } else {
            format!("\n{stderr}")
        };
        return Err(format!(
            "the audio ended before the cut was complete ({got} of {expected} samples were written), so the cut would have been shorter than asked for and was rejected — the file holds less audio than its header or tags declare, or the cut runs past the real end of the stream.{said}"
        ));
    }
    Ok(())
}

/// Rewrite the RF Vorbis tags on a just-cut output file to reflect the new
/// altered metadata (MISRC-GUI embedding model). Non-fatal: on failure,
/// appends a warning to `r.stderr` but leaves `r.ok` true (the cut itself
/// succeeded). The rewrite is a manual metadata splice (src/tags.rs) that
/// self-verifies before renaming over the output, so a failure never damages
/// the cut; the catch_unwind is belt-and-braces in case a dependency still
/// panics on a pathological file.
fn rewrite_tags_after_cut(
    out_path: &str,
    is_rf: bool,
    // Caller-authored comments for the output — the caller took them from
    // the global pending list at the CUT START (chop_with_options_and_cancel)
    // and threaded them here; merged into the output before the owned RF
    // numeric tags (those win).
    extra: &[String],
    r: &mut ChopResult,
) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::tags::rewrite_cut_tags(std::path::Path::new(out_path), is_rf, extra)
    }));
    let inner = match outcome {
        Ok(v) => v,
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<&'static str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "unknown cause".to_string()
            };
            Err(format!("tag writer panicked: {msg}"))
        }
    };
    match inner {
        Ok(()) => {}
        Err(e) => {
            let note = format!("warning: tag rewrite failed: {e}");
            if r.stderr.is_empty() {
                r.stderr = note;
            } else {
                r.stderr.push('\n');
                r.stderr.push_str(&note);
            }
        }
    }
}

/// Append a note to a chop result's stderr (the notes channel the GUI/CLI
/// surface; a "warning:" prefix makes the GUI pop a message box).
fn append_note(r: &mut ChopResult, note: &str) {
    if r.stderr.is_empty() {
        r.stderr = note.to_string();
    } else {
        r.stderr.push('\n');
        r.stderr.push_str(note);
    }
}

/// Bit-perfect output verification after a successful conversion (see the
/// `verify` module — the pre-deletion safety net). Plain non-FLAC
/// conversions decode the output and compare every sample of the cut window
/// against the native source read; processed conversions (rate/bit-depth)
/// report an explicit skip (the samples are intentionally transformed — the
/// output is NOT a proven replacement, keep the source); FLAC/Ogg sources
/// are lossless cuts by construction and get no note at all.
fn verify_after_conversion(
    in_path: &str,
    out_path: &str,
    fmt: InputFormat,
    start_samples: u64,
    length_samples: u64,
    processed: bool,
    r: &mut ChopResult,
) {
    use crate::verify::VerifyOutcome;
    match fmt {
        InputFormat::Flac | InputFormat::OggFlac => {} // lossless: no note
        InputFormat::Lds
        | InputFormat::Wav
        | InputFormat::U8
        | InputFormat::S8
        | InputFormat::U16
        | InputFormat::S16 => {
            if processed {
                append_note(
                    r,
                    "verify: skipped — output processing (rate/bit-depth) transforms the samples, so bit-perfection is undefined; the output is NOT a proven replacement — keep the source",
                );
                return;
            }
            let outcome = crate::verify::verify_conversion(
                Path::new(in_path),
                Path::new(out_path),
                fmt,
                start_samples,
                length_samples,
            );
            match outcome {
                // "safe to delete the source" is said only when the output
                // holds ALL of the source. (It used to follow every PASS — a
                // 1000-sample cut of a 7-hour capture included — and the
                // Batch tab's delete-after-PASS acts on this line.)
                Ok(VerifyOutcome::Pass { samples, whole_source: true }) => append_note(
                    r,
                    &format!(
                        "verify: PASS ({samples} samples, bit-perfect) — safe to delete the source"
                    ),
                ),
                Ok(VerifyOutcome::Pass { samples, whole_source: false }) => append_note(
                    r,
                    &format!(
                        "verify: PASS ({samples} samples, bit-perfect) — the cut matches the source exactly; the source holds more than this cut, keep it"
                    ),
                ),
                Ok(VerifyOutcome::Fail { samples, reason }) => append_note(
                    r,
                    &format!(
                        "warning: verify: FAILED after {samples} samples: {reason} — do NOT delete the source"
                    ),
                ),
                Ok(VerifyOutcome::Unsupported(reason)) => append_note(
                    r,
                    &format!(
                        "verify: skipped — {reason}; the output is NOT a proven replacement — keep the source"
                    ),
                ),
                Err(e) => append_note(
                    r,
                    &format!(
                        "warning: verify: could not run: {e} — do not treat the output as verified"
                    ),
                ),
            }
        }
    }
}

/// Request cancellation of the currently-running single cut (if any). Safe
/// to call from the GUI thread while a `Cancel::Global` chop runs on a worker
/// thread. Per-job (`Cancel::Job`) chops are cancelled by the caller's own
/// flag, not this.
pub fn cancel_chop() {
    CANCEL.store(true, Ordering::Relaxed);
}

/// Run `sox in out trim <start>s <len>s`. Captures stderr for the GUI.
pub fn chop(in_path: &str, out_path: &str, start_samples: u64, length_samples: u64) -> ChopResult {
    chop_with_options(in_path, out_path, start_samples, length_samples, ChopOptions::default())
}

/// Build a sibling output path: `<dir>/<stem>-cut.<ext>` (ext defaults to
/// flac). If that file already exists, `-cut-2`, `-cut-3`, … are tried so an
/// earlier cut is never silently overwritten by SoX.
///
/// `stem_override` (when non-empty) replaces the input's stem, so the GUI can
/// rename the output to reflect the new altered metadata — e.g. an input named
/// `20msps_8-bit` cut to 16 MSPS / 6-bit becomes `16msps_6-bit` (matching the
/// MISRC capture naming convention). Clobber avoidance then appends `-2`,
/// `-3`, … to that stem.
pub fn generate_output_path(in_path: &str, out_dir: &str, stem_override: &str) -> Option<String> {
    let p = Path::new(in_path);
    let src_stem = p.file_stem()?.to_str()?;
    let stem = if !stem_override.is_empty() { stem_override } else { src_stem };
    // The cut is ALWAYS written as FLAC, whatever the input container was:
    // reusing the input's extension would name a FLAC `x-cut.ldf` / `x-cut.wav`
    // / `x-cut.u8`, and SoX picks the OUTPUT format from that extension (an
    // `.ldf` has no SoX handler; `.wav`/`.u8` would write a different format
    // than the RF Vorbis-tag rewrite and the rest of the pipeline expect).
    let ext = "flac";
    // out_dir selects where the cut is written. An empty out_dir means "next
    // to the source" (the original sibling -cut.flac behaviour); otherwise the
    // cut goes into the user-chosen directory. A non-existent out_dir is not
    // created here — the caller (GUI) ensures it exists before chopping.
    let parent: PathBuf = if !out_dir.is_empty() {
        PathBuf::from(out_dir)
    } else {
        match p.parent() {
            Some(par) if !par.as_os_str().is_empty() => par.to_path_buf(),
            _ => PathBuf::from("."),
        }
    };
    let suffix = if stem_override.is_empty() { "-cut" } else { "" };
    let mut out = parent.join(format!("{}{}.{}", stem, suffix, ext));
    let mut n = 2u32;
    while out.exists() && n < 10_000 {
        out = parent.join(format!("{}{}-{}.{}", stem, suffix, n, ext));
        n += 1;
    }
    Some(out.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn parse_ldc_progress_extracts_last_percentage() {
        // The --progress stderr line updates in place with \r; the parser
        // must find the LAST "compressing: NN%" in a chunk stream.
        assert_eq!(parse_ldc_progress("compressing: 0% (0 MiB/240 MiB)"), Some(0));
        assert_eq!(
            parse_ldc_progress("\rcompressing: 42% (100 MiB/240 MiB, 84 Msamples)"),
            Some(42)
        );
        assert_eq!(
            parse_ldc_progress(
                "compressing: 41% (99 MiB/240 MiB)\rcompressing: 99% (238 MiB/240 MiB)"
            ),
            Some(99)
        );
        // The final "complete" line still carries a percentage.
        assert_eq!(
            parse_ldc_progress(
                "compressing: 100% (240 MiB/240 MiB, 201 Msamples), complete, average 15 MiB/s, elapsed 15s"
            ),
            Some(100)
        );
        // No marker, no progress.
        assert_eq!(parse_ldc_progress("average 15 MiB/s"), None);
        assert_eq!(parse_ldc_progress(""), None);
    }

    #[test]
    fn output_path_appends_cut() {
        let p = generate_output_path("/tmp/foo/bar.flac", "", "").unwrap();
        assert!(p.ends_with("bar-cut.flac"));
    }

    #[test]
    fn output_path_is_always_flac_even_for_ldf_and_raw_inputs() {
        // Regression: the input's extension used to be reused, producing
        // `x-cut.ldf` (no SoX output handler) / `x-cut.wav` / `x-cut.u8`.
        for (input, want) in [
            ("/tmp/Opening to Pretty in Pink (US VHS, 1986).ldf", "Opening to Pretty in Pink (US VHS, 1986)-cut.flac"),
            ("/tmp/tape.raw.oga", "tape.raw-cut.flac"),
            ("/tmp/tape_8-bit_20msps.u8", "tape_8-bit_20msps-cut.flac"),
            ("/tmp/tape.wav", "tape-cut.flac"),
            ("/tmp/TAPE.FLAC", "TAPE-cut.flac"),
        ] {
            let p = generate_output_path(input, "", "").unwrap();
            assert!(p.ends_with(want), "{input} -> {p}");
        }
        // Stem override path keeps the .flac extension too.
        let p = generate_output_path("/tmp/cap.ldf", "", "16msps_6-bit").unwrap();
        assert!(p.ends_with("16msps_6-bit.flac"), "got {p}");
    }

    #[test]
    fn output_path_no_ext_defaults_flac() {
        let p = generate_output_path("/tmp/foo/RAW", "", "").unwrap();
        assert!(p.ends_with("RAW-cut.flac"));
    }

    #[test]
    fn output_path_no_parent_uses_dot() {
        // When the input has no parent dir, the output is written to the
        // current dir ("."). The exact separator differs by platform
        // ("./local-cut.flac" on Unix, ".\\local-cut.flac" on Windows), so
        // assert on the platform-correct form rather than a hard-coded string.
        let p = generate_output_path("local.flac", "", "").unwrap();
        let expected = {
            let mut pb = std::path::PathBuf::from(".");
            pb.push("local-cut.flac");
            pb.to_string_lossy().into_owned()
        };
        assert_eq!(p, expected);
        // And it must always end with the stem-cut.flac regardless of platform.
        assert!(p.ends_with("local-cut.flac"));
    }

    #[test]
    fn output_path_uses_explicit_out_dir() {
        // A non-empty out_dir redirects the cut into that directory while
        // keeping the <stem>-cut.<ext> naming + clobber avoidance.
        let dir = std::env::temp_dir().join("fc_test_outdir");
        let _ = std::fs::create_dir_all(&dir);
        let p = generate_output_path("/tmp/foo/bar.flac", dir.to_str().unwrap(), "").unwrap();
        let expected = dir.join("bar-cut.flac").to_string_lossy().into_owned();
        assert_eq!(p, expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_path_uses_stem_override() {
        // A non-empty stem_override renames the output to reflect the new
        // altered metadata (e.g. 20msps_8-bit -> 16msps_6-bit), with no
        // `-cut` suffix and clobber avoidance as `<stem>-2`.
        let dir = std::env::temp_dir().join("fc_test_stem");
        let _ = std::fs::create_dir_all(&dir);
        let base = dir.join("20msps_8-bit.flac");
        std::fs::write(&base, b"").unwrap();
        let p = generate_output_path(base.to_str().unwrap(), dir.to_str().unwrap(), "16msps_6-bit").unwrap();
        let expected = dir.join("16msps_6-bit.flac").to_string_lossy().into_owned();
        assert_eq!(p, expected, "got {p}, expected {expected}");
        // Simulate an existing file -> must pick -2.
        std::fs::write(&expected, b"").unwrap();
        let p2 = generate_output_path(base.to_str().unwrap(), dir.to_str().unwrap(), "16msps_6-bit").unwrap();
        assert!(p2.ends_with("16msps_6-bit-2.flac"), "got {p2}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_path_avoids_clobbering_existing_cut() {
        let dir = std::env::temp_dir().join("fc_test_chop");
        let _ = std::fs::create_dir_all(&dir);
        let input = dir.join("tape.flac");
        std::fs::write(&input, b"").unwrap();
        // First call: no existing cut → plain -cut.flac.
        let first = generate_output_path(input.to_str().unwrap(), "", "").unwrap();
        assert!(first.ends_with("tape-cut.flac"));
        // Simulate an existing previous cut → must pick -cut-2.flac.
        std::fs::write(&first, b"").unwrap();
        let second = generate_output_path(input.to_str().unwrap(), "", "").unwrap();
        assert!(second.ends_with("tape-cut-2.flac"), "got {second}");
        let _ = std::fs::remove_file(&first);
    }

    #[test]
    fn rf_filter_profiles_match_expected_presets() {
        assert_eq!(rf_filter_cutoff_khz(10_000), Some(3050));
        assert_eq!(rf_filter_cutoff_khz(16_000), Some(7650));
        assert_eq!(rf_filter_cutoff_khz(20_000), Some(9650));
        assert_eq!(rf_filter_cutoff_khz(24_000), Some(9400));
        assert_eq!(rf_filter_cutoff_khz(28_600), Some(9400));
        assert_eq!(rf_filter_cutoff_khz(12_000), None);
    }

    #[test]
    fn validate_rejects_shorter_than_expected_warning() {
        // sox exit-0 + WARN trim: audio shorter than expected → hard fail.
        let dir = std::env::temp_dir().join("fc_test_validate");
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("header_only.flac");
        std::fs::write(&out, [0u8; 110]).unwrap();
        let err = validate_cut_output(
            out.to_str().unwrap(),
            "sox WARN trim: Last 2 position(s) not reached (audio shorter than expected).",
            false,
        )
        .unwrap_err();
        assert!(err.contains("audio ended before the cut was complete"), "got: {err}");
        // SoX's own words are kept, not replaced.
        assert!(err.contains("not reached"), "got: {err}");
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn validate_rejects_a_short_cut_from_a_piped_flac_source() {
        // Through a pipe SoX does not know the input length, so a window it
        // could not complete is reported WITHOUT "(audio shorter than
        // expected)". For a FLAC source that is still a short cut.
        let dir = std::env::temp_dir().join("fc_test_validate");
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("piped_short.flac");
        std::fs::write(&out, [0u8; 4096]).unwrap();
        let msg = "sox WARN trim: Last 1 position(s) not reached.";
        let err = validate_cut_output(out.to_str().unwrap(), msg, true).unwrap_err();
        assert!(err.contains("audio ended before the cut was complete"), "got: {err}");
        // A packed .lds window is clamped at the end of the data by design.
        assert!(validate_cut_output(out.to_str().unwrap(), msg, false).is_ok());
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn validate_rejects_frameless_output() {
        // Header-only FLAC (metadata ~110 bytes, zero frames) must fail even
        // without the stderr warning (covers the static-sox backend).
        let dir = std::env::temp_dir().join("fc_test_validate");
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("frameless.flac");
        std::fs::write(&out, [0u8; 110]).unwrap();
        let err = validate_cut_output(out.to_str().unwrap(), "", false).unwrap_err();
        assert!(err.contains("no audio was written"), "got: {err}");
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn validate_accepts_tiny_real_flac_and_rejects_header_only_flac() {
        // A real FLAC (STREAMINFO-only chain, last flag set) followed by a
        // 13-byte frame is a valid tiny cut even though it is < 200 bytes;
        // the same header with NO frame bytes must still be rejected.
        let dir = std::env::temp_dir().join("fc_test_validate");
        let _ = std::fs::create_dir_all(&dir);
        let mut hdr = b"fLaC".to_vec();
        hdr.extend_from_slice(&[0x80, 0, 0, 34]);
        hdr.extend_from_slice(&[0u8; 34]);
        let header_only = dir.join("hdr_only_real.flac");
        std::fs::write(&header_only, &hdr).unwrap();
        let err = validate_cut_output(header_only.to_str().unwrap(), "", false).unwrap_err();
        assert!(err.contains("no audio was written"), "got: {err}");
        let mut with_frame = hdr.clone();
        with_frame.extend_from_slice(&[0xFF, 0xF8, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let tiny = dir.join("tiny_real.flac");
        std::fs::write(&tiny, &with_frame).unwrap();
        assert!(with_frame.len() < 200);
        assert!(validate_cut_output(tiny.to_str().unwrap(), "", false).is_ok());
        let _ = std::fs::remove_file(&header_only);
        let _ = std::fs::remove_file(&tiny);
    }

    #[test]
    fn validate_accepts_output_with_frames() {
        let dir = std::env::temp_dir().join("fc_test_validate");
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("real.flac");
        std::fs::write(&out, [0u8; 4096]).unwrap();
        assert!(validate_cut_output(out.to_str().unwrap(), "", false).is_ok());
        let _ = std::fs::remove_file(&out);
    }

    fn opts(rf: bool) -> ChopOptions {
        ChopOptions {
            is_rf: rf,
            ..Default::default()
        }
    }

    #[test]
    fn input_args_flac_and_wav_are_empty() {
        assert_eq!(sox_input_args(probe::InputFormat::Flac, "x.flac", &opts(true)).unwrap(), Vec::<String>::new());
        // Audio WAV: no pin at all.
        assert_eq!(
            sox_input_args(probe::InputFormat::Wav, "/tmp/whatever.wav", &opts(false)).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn input_args_raw_rf_uses_convention_rate() {
        // 40 msps raw u8 named with the msps hint: SoX must see -t u8 -r 40000
        // (the /1000 convention rate — identical to the equivalent FLAC).
        let o = ChopOptions { is_rf: true, ..Default::default() };
        let a = sox_input_args(probe::InputFormat::U8, "/tmp/tape_8-bit_40msps.u8", &o).unwrap();
        assert_eq!(a, vec!["-t", "u8", "-r", "40000", "-c", "1"]);
    }

    #[test]
    fn input_args_raw_audio_uses_real_rate() {
        let o = ChopOptions { is_rf: false, input_rate_hz: Some(48_000.0), ..Default::default() };
        let a = sox_input_args(probe::InputFormat::S16, "/tmp/song_48k.s16", &o).unwrap();
        assert_eq!(a, vec!["-t", "s16", "-r", "48000", "-c", "1"]);
        // And an explicit channel count is honoured.
        let o2 = ChopOptions { input_channels: Some(2), input_rate_hz: Some(48000.0), ..Default::default() };
        let a2 = sox_input_args(probe::InputFormat::U8, "x.u8", &o2).unwrap();
        assert_eq!(a2, vec!["-t", "u8", "-r", "48000", "-c", "2"]);
    }

    #[test]
    fn input_args_raw_without_rate_hint_is_an_error() {
        let o = ChopOptions::default();
        let e = sox_input_args(probe::InputFormat::U8, "/tmp/nohint.u8", &o).unwrap_err();
        assert!(e.contains("msps"), "got: {e}");
    }

    // --- Ogg FLAC (.ldf) end to end, through the public entry point --------
    //
    // The synthetic .ldf is 12-bit mono, so a plain trim runs the pure-Rust
    // decode/trim/re-encode path (no SoX needed) — the whole Ogg route
    // (sniff → window remux → shifted start → cut → tag rewrite) is exercised
    // and compared sample-for-sample with the known source samples.

    fn decode12(path: &str) -> Vec<i32> {
        let mut r = claxon::FlacReader::open(path).unwrap();
        r.samples().map(|s| s.unwrap()).collect()
    }

    #[test]
    fn ogg_flac_cut_is_sample_exact_through_chop_with_options() {
        let n = 700_000usize;
        for max_segs in [3usize, 255] {
            let name = format!("fc_chop_ogg_{max_segs}");
            let (p, samples) =
                crate::ogg::testutil::make_ogg_ldf(&name, n, 40_000, max_segs, true, true);
            let dir = std::env::temp_dir().join(format!("fc_chop_ogg_out_{max_segs}"));
            let _ = std::fs::create_dir_all(&dir);
            for (i, (start, len)) in [
                (0u64, 10_000u64),
                (4095, 3),
                (123_457, 250_000),
                (n as u64 - 7_000, 7_000),
                (n as u64 - 1, 1),
            ]
            .into_iter()
            .enumerate()
            {
                let out = dir.join(format!("cut{i}.flac"));
                let r = chop_with_options(
                    p.to_str().unwrap(),
                    out.to_str().unwrap(),
                    start,
                    len,
                    ChopOptions { is_rf: true, ..Default::default() },
                );
                assert!(r.ok, "start {start} len {len}: {}", r.stderr);
                assert!(r.stderr.contains("Ogg FLAC input"), "note missing: {}", r.stderr);
                let got = decode12(out.to_str().unwrap());
                let want: Vec<i32> = samples[start as usize..(start + len) as usize]
                    .iter()
                    .map(|&v| v as i32)
                    .collect();
                assert_eq!(got, want, "start {start} len {len} max_segs {max_segs}");
                // The RF tags were rewritten for the cut (RF_TOTAL_SAMPLES = len).
                let (_, tags) = crate::tags::read_all_comments(&out).unwrap();
                assert!(
                    tags.iter().any(|(k, v)| k == "RF_TOTAL_SAMPLES" && *v == len.to_string()),
                    "tags: {tags:?}"
                );
                // The temp remux file never outlives the call.
                let leftovers: Vec<_> = std::fs::read_dir(&dir)
                    .unwrap()
                    .flatten()
                    .filter(|e| e.file_name().to_string_lossy().contains("oggsrc"))
                    .collect();
                assert!(leftovers.is_empty(), "temp remux left behind: {leftovers:?}");
            }
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_file(&p);
        }
    }

    #[test]
    fn flaldf_style_native_flac_ldf_probes_cuts_and_edits_in_place() {
        // FlaLDF (vhs-decode's GPU ld-compress) writes NATIVE FLAC named .ldf:
        // [STREAMINFO (MD5 set)][VORBIS_COMMENT, vendor only, 0 comments]
        // [PADDING 4096, last][frames]. Build exactly that layout and run it
        // through the public paths a user hits: probe, cut (output must be
        // .flac, never .ldf), and the in-place metadata editor.
        use crate::ogg::testutil::{lcg_samples, native_flac, split_native};
        let n = 200_000usize;
        let samples = lcg_samples(n, 7);
        let native = native_flac(&samples, 40_000, "fc_flaldf_src.flac");
        let (mut si, frames) = split_native(&native);
        si[18..34].copy_from_slice(&[0xBE, 0x56, 0x7A, 0x7A, 0x99, 0x87, 0x7B, 0x7B, 0xC1, 0xA9, 0xEC, 0x62, 0x5A, 0xCE, 0x57, 0xA8]);
        let mut f = b"fLaC".to_vec();
        f.extend_from_slice(&[0x00, 0, 0, 34]);
        f.extend_from_slice(&si);
        let mut vc = Vec::new();
        vc.extend_from_slice(&12u32.to_le_bytes());
        vc.extend_from_slice(b"FlaLDF 0.1.0");
        vc.extend_from_slice(&0u32.to_le_bytes());
        f.extend_from_slice(&[0x04, 0, 0, vc.len() as u8]);
        f.extend_from_slice(&vc);
        f.extend_from_slice(&[0x81, 0x00, 0x10, 0x00]);
        f.extend_from_slice(&[0u8; 4096]);
        for fr in &frames {
            f.extend_from_slice(fr);
        }
        let dir = std::env::temp_dir().join("fc_flaldf");
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("Opening to Something (Widescreen Series).ldf");
        std::fs::write(&src, &f).unwrap();
        let src_s = src.to_str().unwrap();

        // Probe: native FLAC (not Ogg), exact header total, RF /1000 rate.
        let p = probe::probe(&src);
        assert!(p.ok, "{}", p.error);
        assert_eq!(p.format, probe::InputFormat::Flac);
        assert_eq!(p.total_samples, n as u64);
        assert!(p.is_rf && !p.total_samples_from_ogg);
        assert!((p.real_rate_hz - 40_000_000.0).abs() < 1e-6);

        // The generated output name must be .flac (SoX has no .ldf handler).
        let out = generate_output_path(src_s, dir.to_str().unwrap(), "").unwrap();
        assert!(out.ends_with("(Widescreen Series)-cut.flac"), "got {out}");
        let r = chop_with_options(
            src_s,
            &out,
            12_345,
            100_000,
            ChopOptions { is_rf: true, ..Default::default() },
        );
        assert!(r.ok, "{}", r.stderr);
        let got = decode12(&out);
        let want: Vec<i32> = samples[12_345..112_345].iter().map(|&v| v as i32).collect();
        assert_eq!(got, want);

        // Metadata editor: the 4 KiB padding absorbs new tags IN PLACE (same
        // file size, frames untouched), and they read back.
        let size_before = std::fs::metadata(&src).unwrap().len();
        crate::tags::replace_all_comments(
            &src,
            &[
                ("PROJECT".to_string(), "rocky".to_string()),
                ("RF_SAMPLE_RATE".to_string(), "40000000".to_string()),
            ],
        )
        .unwrap();
        assert_eq!(std::fs::metadata(&src).unwrap().len(), size_before);
        let (vendor, tags) = crate::tags::read_all_comments(&src).unwrap();
        assert_eq!(vendor, "FlaLDF 0.1.0");
        assert!(tags.contains(&("PROJECT".to_string(), "rocky".to_string())));
        let after = decode12(src_s);
        assert_eq!(after.len(), n, "audio must be intact after the tag edit");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- SoX -S stderr: progress + chatter --------------------------------
    //
    // The fixtures below are real SoX 14.4.2 `-S` captures (a 20,000,000-
    // sample cut starting 10,000,000 samples into a 60,000,000-sample file),
    // `\r` repaints included.

    #[cfg(not(feature = "static-sox"))]
    const SOX_S_SUCCESS: &str = "\nInput File     : 'src8.flac'\nChannels       : 1\nSample Rate    : 20000\nPrecision      : 8-bit\nDuration       : 00:50:00.00 = 60000000 samples ~ 225000 CDDA sectors\nFile Size      : 56.4M\nBit Rate       : 150k\nSample Encoding: 8-bit FLAC\nComment        : 'Comment=Processed by SoX'\n\n\rIn:16.7% 00:08:20.00 [00:41:40.00] Out:0     [      |      ]        Clip:0    \rIn:20.4% 00:10:11.00 [00:39:49.00] Out:2.22M [ =====|===== ]        Clip:0    \rIn:33.0% 00:16:30.29 [00:33:29.71] Out:9.80M [ =====|===== ]        Clip:0    \rIn:50.0% 00:25:00.24 [00:24:59.76] Out:20.0M [ =====|===== ]        Clip:0    \nDone.\n";

    #[cfg(not(feature = "static-sox"))]
    const SOX_S_SHORT: &str = "\nInput File     : 'wrap_20msps.flac'\nChannels       : 1\nSample Rate    : 20000\nPrecision      : 8-bit\nDuration       : 156:40:26.16 = 11280523264 samples ~ 4.2302e+07 CDDA sectors\nFile Size      : 36.9M\nBit Rate       : 523\nSample Encoding: 8-bit FLAC\nComments       : \nRF_TOTAL_SAMPLES=80000000000\nRF_SAMPLE_RATE=20000000\nRF_SAMPLE_RATE_KHZ=20000\n\nsox WARN trim: Start position is after expected end of audio.\n\rIn:665%  1041:40:00.00 [00:00:00.00] Out:0     [      |      ]        Clip:0    sox WARN trim: Last 2 position(s) not reached (audio shorter than expected).\n\rIn:665%  1041:40:00.00 [00:00:00.00] Out:0     [      |      ]        Clip:0    \nDone.\n";

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn sox_progress_reads_the_out_field_of_real_status_lines() {
        // The status line SoX really prints has no "overall:" field — the
        // parser that looked for one never matched, so the bar never moved.
        assert!(!SOX_S_SUCCESS.contains("overall:"));
        assert_eq!(parse_sox_out_samples(SOX_S_SUCCESS), Some(20_000_000));
        // Mid-run: the LAST status line in the chunk wins.
        let mid = &SOX_S_SUCCESS[..SOX_S_SUCCESS.find("Out:9.80M").unwrap() + 9];
        assert_eq!(parse_sox_out_samples(mid), Some(9_800_000));
        // Every lsx_sigfigs3 shape.
        for (text, want) in [
            ("Out:0     [", 0u64),
            ("Out:999   [", 999),
            ("Out:1.00k [", 1_000),
            ("Out:525k  [", 525_000),
            ("Out:12.3M [", 12_300_000),
            ("Out:1.05G [", 1_050_000_000),
            ("Out:2.50T [", 2_500_000_000_000),
        ] {
            assert_eq!(parse_sox_out_samples(text), Some(want), "{text}");
        }
        assert_eq!(parse_sox_out_samples("no status line here"), None);
        assert_eq!(parse_sox_out_samples("Out:"), None);
        assert_eq!(parse_sox_out_samples("Out:abc"), None);
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn sox_progress_is_the_share_of_the_cut_written() {
        let p = Progress::SoxOut { expected: 20_000_000 };
        assert_eq!(p.read("In:16.7% 00:08:20.00 [00:41:40.00] Out:0     ["), Some(0));
        assert_eq!(p.read("In:33.0% 00:16:30.29 [00:33:29.71] Out:9.80M ["), Some(49));
        // Held at 99 until the child exits (the count is rounded to 3 figures).
        assert_eq!(p.read(SOX_S_SUCCESS), Some(99));
        // The In: percentage is NOT the progress: this cut sat at 16.7%..50%.
        assert_ne!(p.read("In:33.0% 00:16:30.29 [00:33:29.71] Out:9.80M ["), Some(33));
        assert_eq!(Progress::Silent.read(SOX_S_SUCCESS), None);
        assert_eq!(Progress::SoxOut { expected: 0 }.read(SOX_S_SUCCESS), None);
        assert_eq!(
            Progress::LdcPercent.read("\rcompressing: 42% (100 MiB/240 MiB)"),
            Some(42)
        );
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn sox_chatter_is_stripped_and_real_messages_survive() {
        // A clean run says nothing worth keeping: no input description, no
        // status line, no "Done." — and none of the source's tags.
        assert_eq!(clean_sox_stderr(SOX_S_SUCCESS), "");
        // A failing run keeps exactly SoX's diagnostics — including the one
        // it printed on the END of a status line.
        let kept = clean_sox_stderr(SOX_S_SHORT);
        assert_eq!(
            kept,
            "sox WARN trim: Start position is after expected end of audio.\nsox WARN trim: Last 2 position(s) not reached (audio shorter than expected)."
        );
        assert!(!kept.contains("RF_TOTAL_SAMPLES") && !kept.contains("Input File"));
        // Anything that is not -S chatter passes through untouched: a loader
        // error, a FAIL line carrying the full path SoX was started with.
        let loader = "/opt/app/sox: error while loading shared libraries: libsox.so.3: cannot open shared object file\n";
        assert_eq!(clean_sox_stderr(loader), loader.trim_end());
        let fail = "/tmp/.mount_x/usr/bin/sox FAIL formats: no handler for detected file type `flac'\n";
        assert_eq!(clean_sox_stderr(fail), fail.trim_end());
        // A status line with nothing after it leaves nothing.
        assert_eq!(clean_sox_stderr("In:0.00% 00:00:00.00 [00:00:00.00] Out:0     [      |      ]        Clip:0    "), "");
    }

    // --- stdin feeders stop when the reader goes away ----------------------

    /// A sink that accepts `limit` bytes and then reports a closed pipe — what
    /// SoX's stdin does once SoX has its trim window (or has been killed).
    #[cfg(not(feature = "static-sox"))]
    struct ClosingPipe {
        limit: usize,
        taken: usize,
        writes_after_close: usize,
    }

    #[cfg(not(feature = "static-sox"))]
    impl std::io::Write for ClosingPipe {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.taken >= self.limit {
                self.writes_after_close += 1;
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            let n = buf.len().min(self.limit - self.taken);
            self.taken += n;
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn twelve_bit_feed_stops_decoding_when_sox_closes_the_pipe() {
        // 2,000,000 samples; the reader goes away after 100,000 bytes. The
        // feeder must stop there — it used to treat the closed pipe as a
        // successful write and decode the remaining 1.95 million samples
        // into it (on a real capture: the rest of the tape, every cut).
        use crate::ogg::testutil::lcg_samples;
        let samples = lcg_samples(2_000_000, 9);
        let p = std::env::temp_dir().join(format!("fc_feed12-{}.flac", std::process::id()));
        crate::enc12::encode_12bit_mono(samples.iter().map(|&v| Ok(v)), 40_000, samples.len() as u64, &p).unwrap();
        let mut reader = claxon::FlacReader::open(&p).unwrap();
        let mut pipe = ClosingPipe { limit: 100_000, taken: 0, writes_after_close: 0 };
        let fed = pump_12bit_s16(&mut reader, &mut pipe).unwrap();
        assert!(fed <= 100_000 / 2 + 4096, "fed {fed} samples into a closed pipe");
        assert!(pipe.writes_after_close <= 1, "kept writing: {} writes after close", pipe.writes_after_close);
        // With a reader that never closes, every sample arrives, x16.
        let mut reader = claxon::FlacReader::open(&p).unwrap();
        let mut all: Vec<u8> = Vec::new();
        assert_eq!(pump_12bit_s16(&mut reader, &mut all).unwrap(), samples.len() as u64);
        assert_eq!(all.len(), samples.len() * 2);
        for (i, &v) in samples.iter().enumerate().step_by(9973) {
            assert_eq!(i16::from_le_bytes([all[2 * i], all[2 * i + 1]]), v * 16);
        }
        let _ = std::fs::remove_file(&p);
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn lds_feed_stops_unpacking_when_sox_closes_the_pipe() {
        // 40 MiB of packed groups asked for in full; the reader goes away
        // after the first 8 MiB batch. A cancelled whole-file conversion used
        // to keep unpacking (and reading) the entire rest of the source.
        struct CountingZeros(u64);
        impl std::io::Read for CountingZeros {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                for b in buf.iter_mut() {
                    *b = 0x80;
                }
                self.0 += buf.len() as u64;
                Ok(buf.len())
            }
        }
        let mut src = CountingZeros(0);
        let mut pipe = ClosingPipe { limit: 9 << 20, taken: 0, writes_after_close: 0 };
        let target: u64 = 32 << 20; // samples
        let fed = pump_lds_s16(&mut src, &mut pipe, target).unwrap();
        assert!(fed < target / 2, "fed {fed} of {target} samples into a closed pipe");
        assert!(src.0 < 16 << 20, "read {} source bytes after the pipe closed", src.0);
        assert!(pipe.writes_after_close <= 1);
        // And the complete window arrives when the reader stays: 10 samples.
        let mut src = std::io::Cursor::new(vec![0x80u8; 15]);
        let mut all: Vec<u8> = Vec::new();
        assert_eq!(pump_lds_s16(&mut src, &mut all, 10).unwrap(), 10);
        assert_eq!(all.len(), 20);
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn byte_feed_stops_when_sox_closes_the_pipe() {
        let mut src = std::io::Cursor::new(vec![7u8; 6 << 20]);
        let mut pipe = ClosingPipe { limit: 1 << 20, taken: 0, writes_after_close: 0 };
        let fed = pump_bytes(&mut src, &mut pipe, "test").unwrap();
        assert!(fed <= 1 << 20);
        assert!(src.position() <= 3 << 20, "read on after the pipe closed");
        let mut src = std::io::Cursor::new(vec![7u8; 12345]);
        let mut all: Vec<u8> = Vec::new();
        assert_eq!(pump_bytes(&mut src, &mut all, "test").unwrap(), 12345);
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn a_piped_input_never_hands_sox_a_trim_it_would_seek() {
        // A file keeps the single trim: SoX seeks it.
        assert_eq!(trim_args(false, 1234, 50), ["trim", "1234s", "50s"]);
        // A pipe: the first trim starts at 0, the skip is read in the second.
        assert_eq!(
            trim_args(true, 1234, 50),
            ["trim", "0s", "1284s", "trim", "1234s", "50s"]
        );
        // Nothing to skip: one trim from 0 (the shortcut ignores a 0 start).
        assert_eq!(trim_args(true, 0, 50), ["trim", "0s", "50s"]);
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn a_piped_flac_cut_is_held_to_its_sample_count() {
        use crate::flacseek::testutil::{build, Spec};
        let dir = std::env::temp_dir().join(format!("fc_count-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("out.flac");
        std::fs::write(&out, build(&Spec::fixed(10_000, 4096)).0).unwrap();
        let o = out.to_str().unwrap();
        assert!(check_piped_output_count(o, 10_000, 0, "").is_ok());
        let e = check_piped_output_count(o, 10_005, 0, "sox WARN x").unwrap_err();
        assert!(e.contains("audio ended before the cut was complete"), "{e}");
        assert!(e.contains("10000 of 10005") && e.contains("sox WARN x"), "{e}");
        // A resampled cut may round by a sample or two.
        assert!(check_piped_output_count(o, 10_002, 2, "").is_ok());
        // Nothing to compare against: not FLAC, or more than the field holds.
        let junk = dir.join("junk.flac");
        std::fs::write(&junk, b"not a flac file").unwrap();
        assert!(check_piped_output_count(junk.to_str().unwrap(), 10_005, 0, "").is_ok());
        assert!(check_piped_output_count(o, 1u64 << 36, 0, "").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- the output can never be the input; failed cuts leave nothing ------

    #[test]
    fn a_cut_onto_the_input_itself_is_refused_and_the_source_is_untouched() {
        use crate::flacseek::testutil::{build, Spec};
        let dir = std::env::temp_dir().join(format!("fc_same_file-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (bytes, _) = build(&Spec::fixed(40 * 4096, 4096));
        let src = dir.join("capture.flac");
        std::fs::write(&src, &bytes).unwrap();
        let src_s = src.to_str().unwrap().to_string();
        // The same file under three spellings: itself, a `..` detour, and
        // (Unix) a symlink and a hard link.
        let mut spellings = vec![
            src_s.clone(),
            dir.join("sub").join("..").join("capture.flac").to_string_lossy().into_owned(),
        ];
        let _ = std::fs::create_dir_all(dir.join("sub"));
        #[cfg(unix)]
        {
            let sym = dir.join("alias.flac");
            let _ = std::fs::remove_file(&sym);
            std::os::unix::fs::symlink(&src, &sym).unwrap();
            spellings.push(sym.to_string_lossy().into_owned());
            let hard = dir.join("hardlink.flac");
            let _ = std::fs::remove_file(&hard);
            std::fs::hard_link(&src, &hard).unwrap();
            spellings.push(hard.to_string_lossy().into_owned());
        }
        for out in &spellings {
            let r = chop_with_options(&src_s, out, 0, 4096, ChopOptions { is_rf: true, ..Default::default() });
            assert!(!r.ok, "a cut onto the input was allowed via {out}");
            assert!(r.stderr.contains("input file itself"), "got: {}", r.stderr);
            assert_eq!(std::fs::read(&src).unwrap(), bytes, "the source was modified via {out}");
        }
        // A different, not-yet-existing output is not "the same file".
        assert!(!same_file(&src, &dir.join("capture-cut.flac")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_cut_removes_what_it_wrote_but_never_a_file_it_did_not_touch() {
        // True 12-bit source, plain trim (pure Rust: no SoX needed). The cut
        // window runs past the end of the audio, so the encoder fails AFTER it
        // has started writing the output.
        use crate::ogg::testutil::lcg_samples;
        let dir = std::env::temp_dir().join(format!("fc_failed_out-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let samples = lcg_samples(20_000, 3);
        let src = dir.join("src12.flac");
        crate::enc12::encode_12bit_mono(samples.iter().map(|&v| Ok(v)), 40_000, 20_000, &src).unwrap();
        let out = dir.join("cut.flac");
        let r = chop_with_options(
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            15_000,
            10_000, // only 5,000 samples exist past the start
            ChopOptions { is_rf: true, ..Default::default() },
        );
        assert!(!r.ok, "a short cut was accepted");
        assert!(!out.exists(), "the failed cut left {} behind", out.display());

        // A cut refused before anything is written leaves an existing output
        // file exactly as it was (here: the input does not exist).
        std::fs::write(&out, b"an earlier, good cut").unwrap();
        let r = chop_with_options(
            dir.join("missing.flac").to_str().unwrap(),
            out.to_str().unwrap(),
            0,
            10,
            ChopOptions::default(),
        );
        assert!(!r.ok);
        assert_eq!(std::fs::read(&out).unwrap(), b"an earlier, good cut");

        // And a failed cut that DID overwrite an existing output removes it —
        // what is left there is no longer the earlier cut.
        let r = chop_with_options(
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            15_000,
            10_000,
            ChopOptions { is_rf: true, ..Default::default() },
        );
        assert!(!r.ok);
        assert!(!out.exists(), "a truncated output was left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- 12-bit cuts start at the cut, not at sample 0 ---------------------

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn twelve_bit_source_opens_at_the_frame_holding_the_cut() {
        use crate::ogg::testutil::lcg_samples;
        let n = 300_000usize;
        let samples = lcg_samples(n, 11);
        let p = std::env::temp_dir().join(format!("fc_open12-{}.flac", std::process::id()));
        crate::enc12::encode_12bit_mono(samples.iter().map(|&v| Ok(v)), 40_000, n as u64, &p).unwrap();
        let path = p.to_str().unwrap();
        for start in [0u64, 1, 4095, 4096, 123_456, 299_999] {
            let (mut reader, first) = open_12bit_source(path, start).unwrap();
            // Never more than one block (4096) of decoding before the cut.
            assert!(first <= start && start - first < 4096, "start {start} -> first {first}");
            let got: Vec<i32> = reader
                .samples()
                .skip((start - first) as usize)
                .take(50)
                .map(|s| s.unwrap())
                .collect();
            let want: Vec<i32> = samples[start as usize..(start as usize + 50).min(n)]
                .iter()
                .map(|&v| i32::from(v))
                .collect();
            assert_eq!(got, want, "start {start}");
        }
        let _ = std::fs::remove_file(&p);
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn an_interrupted_twelve_bit_capture_converts_up_to_its_last_complete_frame() {
        if !sox_available() {
            eprintln!("skipping: no usable sox");
            return;
        }
        // A 12-bit capture killed mid-frame, header never finalized. A
        // conversion cut that ends exactly on the last complete frame must
        // succeed: the feeder reads ahead of SoX and runs into the broken
        // frame after the window, which used to fail the cut (or not,
        // depending on whether SoX had closed the pipe yet).
        use crate::ogg::testutil::lcg_samples;
        let n = 50 * 4096usize;
        let samples = lcg_samples(n, 21);
        let dir = std::env::temp_dir().join(format!("fc_int12-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let whole = dir.join("whole.flac");
        crate::enc12::encode_12bit_mono(samples.iter().map(|&v| Ok(v)), 40_000, n as u64, &whole).unwrap();
        let mut bytes = std::fs::read(&whole).unwrap();
        // total_samples -> 0 (never finalized) and the last frame cut short.
        let packed = u64::from_be_bytes(bytes[18..26].try_into().unwrap()) & !((1u64 << 36) - 1);
        bytes[18..26].copy_from_slice(&packed.to_be_bytes());
        bytes.truncate(bytes.len() - 2500);
        let src = dir.join("killed_12-bit_40msps.flac");
        std::fs::write(&src, &bytes).unwrap();
        let p = probe::probe(&src);
        assert!(p.ok && p.total_samples_known, "{}", p.error);
        assert_eq!(p.total_samples, 49 * 4096, "the broken frame must not count");

        let out = dir.join("tail8.flac");
        let (start, len) = (p.total_samples - 30_000, 30_000u64);
        let r = chop_with_options(
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            start,
            len,
            ChopOptions { is_rf: true, output_bits: Some(16), ..Default::default() },
        );
        assert!(r.ok, "{}", r.stderr);
        let want: Vec<i32> = samples[start as usize..(start + len) as usize]
            .iter()
            .map(|&v| i32::from(v) * 16)
            .collect();
        assert_eq!(decode_all(out.to_str().unwrap()), want);

        // A window that DOES reach into the broken frame is rejected, with
        // the reason, and leaves nothing behind.
        let bad = dir.join("into_broken.flac");
        let r = chop_with_options(
            src.to_str().unwrap(),
            bad.to_str().unwrap(),
            start,
            len + 2000,
            ChopOptions { is_rf: true, output_bits: Some(16), ..Default::default() },
        );
        assert!(!r.ok, "a cut into the broken frame was accepted");
        assert!(r.stderr.contains("audio ended before the cut was complete"), "got: {}", r.stderr);
        assert!(r.stderr.contains("could not be read further"), "got: {}", r.stderr);
        assert!(!bad.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deep_twelve_bit_plain_cut_is_sample_exact() {
        // The pure-Rust keep-precision path, cutting near the end of the file.
        use crate::ogg::testutil::lcg_samples;
        let n = 400_000usize;
        let samples = lcg_samples(n, 5);
        let dir = std::env::temp_dir().join(format!("fc_deep12-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("src.flac");
        crate::enc12::encode_12bit_mono(samples.iter().map(|&v| Ok(v)), 40_000, n as u64, &src).unwrap();
        for (i, (start, len)) in [(390_001u64, 9_999u64), (4095, 2), (250_000, 100_000)].into_iter().enumerate() {
            let out = dir.join(format!("cut{i}.flac"));
            let r = chop_with_options(
                src.to_str().unwrap(),
                out.to_str().unwrap(),
                start,
                len,
                ChopOptions { is_rf: true, ..Default::default() },
            );
            assert!(r.ok, "start {start}: {}", r.stderr);
            let want: Vec<i32> = samples[start as usize..(start + len) as usize]
                .iter()
                .map(|&v| i32::from(v))
                .collect();
            assert_eq!(decode12(out.to_str().unwrap()), want, "start {start} len {len}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- cuts SoX could not reach by the header total ----------------------

    /// Decode a FLAC into its (interleaved) samples.
    #[cfg(not(feature = "static-sox"))]
    fn decode_all(path: &str) -> Vec<i32> {
        let mut r = claxon::FlacReader::open(path).unwrap();
        r.samples().map(|s| s.unwrap()).collect()
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn cuts_past_the_36_bit_wrap_point_are_sample_exact() {
        if !sox_available() {
            eprintln!("skipping: no usable sox");
            return;
        }
        // A capture of 2^36 + 1.5 billion samples (57 min + at 20 MSPS):
        // STREAMINFO can only hold the wrapped total (1.5 billion), the RF
        // tag holds the real one. Constant frames keep it to ~13 MB.
        use crate::flacseek::testutil::{build, expected_constant, Spec};
        let block = 65_535u32;
        let wrap = probe::FLAC_TOTAL_SAMPLES_FIELD_MOD;
        let total: u64 = wrap + 1_500_000_000;
        let mut spec = Spec::fixed(total, block);
        spec.comments = Some(vec![
            format!("RF_TOTAL_SAMPLES={total}"),
            "RF_SAMPLE_RATE=20000000".to_string(),
            "PROJECT=wrap".to_string(),
        ]);
        let (bytes, _) = build(&spec);
        let dir = std::env::temp_dir().join(format!("fc_wrap-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("long_8-bit_20msps.flac");
        std::fs::write(&src, &bytes).unwrap();
        let declared = total - wrap; // what the header says
        let cases: [(&str, u64, u64, bool); 5] = [
            // (name, start, length, streamed?)
            ("inside the declared total", 1_000_000_007, 250_000, false),
            ("ending exactly at the declared total", declared - 100_000, 100_000, false),
            ("straddling the declared total", declared - 70_000, 200_000, true),
            ("past the declared total", declared + 5_000_000_123, 300_000, true),
            ("the last samples of the capture", total - 131_072, 131_072, true),
        ];
        for (i, (name, start, len, streamed)) in cases.into_iter().enumerate() {
            let out = dir.join(format!("cut{i}.flac"));
            let r = chop_with_options(
                src.to_str().unwrap(),
                out.to_str().unwrap(),
                start,
                len,
                ChopOptions { is_rf: true, ..Default::default() },
            );
            assert!(r.ok, "{name}: {}", r.stderr);
            assert_eq!(
                r.stderr.contains("cut streamed from the frame"),
                streamed,
                "{name}: wrong path taken — notes: {}",
                r.stderr
            );
            assert_eq!(
                decode_all(out.to_str().unwrap()),
                expected_constant(start, len, block),
                "{name}: samples differ"
            );
            // The source's own tags ride along, and the RF totals are the cut's.
            let (_, tags) = crate::tags::read_all_comments(&out).unwrap();
            assert!(tags.iter().any(|(k, v)| k == "PROJECT" && v == "wrap"), "{name}: {tags:?}");
            assert!(
                tags.iter().any(|(k, v)| k == "RF_TOTAL_SAMPLES" && *v == len.to_string()),
                "{name}: {tags:?}"
            );
            // The notes carry no SoX -S chatter.
            assert!(!r.stderr.contains("Input File") && !r.stderr.contains("In:"), "{name}: {}", r.stderr);
        }
        // The source header is still the wrapped value: nothing was patched
        // (the real total does not fit the field).
        assert_eq!(probe::probe(&src).declared_total_samples, declared);
        assert_eq!(std::fs::read(&src).unwrap(), bytes, "the source was modified");

        // A window that runs past the real end is still rejected, in plain
        // words, and leaves no file.
        let out = dir.join("past_end.flac");
        let r = chop_with_options(
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            total - 1000,
            5000,
            ChopOptions { is_rf: true, ..Default::default() },
        );
        assert!(!r.ok);
        assert!(r.stderr.contains("audio ended before the cut was complete"), "got: {}", r.stderr);
        assert!(!out.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn a_wrapped_capture_converts_through_the_stream_too() {
        if !sox_available() {
            eprintln!("skipping: no usable sox");
            return;
        }
        // The same reach problem with output processing on top: 6-bit (two
        // SoX passes) and 16-bit, from past the wrap point.
        use crate::flacseek::testutil::{build, expected_constant, Spec};
        let block = 65_535u32;
        let total: u64 = probe::FLAC_TOTAL_SAMPLES_FIELD_MOD + 300_000_000;
        let mut spec = Spec::fixed(total, block);
        spec.comments = Some(vec![
            format!("RF_TOTAL_SAMPLES={total}"),
            "RF_SAMPLE_RATE=20000000".to_string(),
        ]);
        let (bytes, _) = build(&spec);
        let dir = std::env::temp_dir().join(format!("fc_wrapconv-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("long.flac");
        std::fs::write(&src, &bytes).unwrap();
        let (start, len) = (total - 200_000, 150_000u64);
        let want8 = expected_constant(start, len, block);

        let out16 = dir.join("cut16.flac");
        let r = chop_with_options(
            src.to_str().unwrap(),
            out16.to_str().unwrap(),
            start,
            len,
            ChopOptions { is_rf: true, output_bits: Some(16), ..Default::default() },
        );
        assert!(r.ok, "16-bit: {}", r.stderr);
        let want16: Vec<i32> = want8.iter().map(|v| v * 256).collect();
        assert_eq!(decode_all(out16.to_str().unwrap()), want16);

        let out6 = dir.join("cut6.flac");
        let r = chop_with_options(
            src.to_str().unwrap(),
            out6.to_str().unwrap(),
            start,
            len,
            ChopOptions { is_rf: true, output_bits: Some(6), ..Default::default() },
        );
        assert!(r.ok, "6-bit: {}", r.stderr);
        let got6 = decode_all(out6.to_str().unwrap());
        assert_eq!(got6.len() as u64, len);
        assert!(got6.iter().all(|v| v % 4 == 0), "6-bit grid");
        assert!(got6.iter().zip(&want8).all(|(g, w)| (g - w).abs() <= 2), "6-bit values");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn a_read_only_source_with_an_unfinalized_header_is_cut_without_patching_it() {
        if !sox_available() {
            eprintln!("skipping: no usable sox");
            return;
        }
        // The MISRC case: STREAMINFO holds count/1000, the RF tag the real
        // count. Normally the header is repaired in place; a read-only source
        // (an archive drive, optical media) cannot be — the cut must work
        // anyway, and the file must not change.
        use crate::flacseek::testutil::{build, expected_constant, Spec};
        let block = 4096u32;
        let total: u64 = 3_000_000;
        let mut spec = Spec::fixed(total, block);
        spec.declared = total / 1000;
        spec.comments = Some(vec![
            format!("RF_TOTAL_SAMPLES={total}"),
            "RF_SAMPLE_RATE=20000000".to_string(),
        ]);
        let (bytes, _) = build(&spec);
        let dir = std::env::temp_dir().join(format!("fc_readonly-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("misrc.flac");
        std::fs::write(&src, &bytes).unwrap();
        let mut perms = std::fs::metadata(&src).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&src, perms).unwrap();

        let out = dir.join("cut.flac");
        let (start, len) = (2_000_001u64, 500_000u64);
        let r = chop_with_options(
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            start,
            len,
            ChopOptions { is_rf: true, ..Default::default() },
        );
        assert!(r.ok, "{}", r.stderr);
        assert_eq!(decode_all(out.to_str().unwrap()), expected_constant(start, len, block));
        assert!(!r.stderr.contains("warning:"), "a cut that worked must not warn: {}", r.stderr);

        // Restore write permission so the temp dir can be removed (Windows
        // refuses to delete a read-only file).
        let mut perms = std::fs::metadata(&src).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = std::fs::set_permissions(&src, perms);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn an_unfinalized_capture_cuts_to_its_last_complete_frame() {
        if !sox_available() {
            eprintln!("skipping: no usable sox");
            return;
        }
        // STREAMINFO total = 0 and the last frame cut off mid-write (a capture
        // that was killed). The probe's length is the complete frames; a cut
        // "to the end" planned from it succeeds and is exact.
        use crate::flacseek::testutil::{build, Spec};
        fn fill(i: u64) -> u8 {
            (i.wrapping_mul(2654435761) >> 9) as u8
        }
        let mut spec = Spec::fixed(300 * 4096, 4096);
        spec.declared = 0;
        spec.verbatim = Some(fill);
        let (bytes, offsets) = build(&spec);
        let dir = std::env::temp_dir().join(format!("fc_unfinal-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("killed.flac");
        std::fs::write(&src, &bytes[..offsets[299] as usize + 2000]).unwrap();
        let p = probe::probe(&src);
        assert!(p.ok && p.total_samples_known, "{}", p.error);
        assert_eq!(p.total_samples, 299 * 4096);
        let (start, len) = (p.total_samples - 50_000, 50_000u64);
        let out = dir.join("tail.flac");
        let r = chop_with_options(
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            start,
            len,
            ChopOptions { is_rf: true, ..Default::default() },
        );
        assert!(r.ok, "{}", r.stderr);
        assert!(r.stderr.contains("declares no length"), "notes: {}", r.stderr);
        let want: Vec<i32> = (start..start + len).map(|i| i32::from(fill(i) as i8)).collect();
        assert_eq!(decode_all(out.to_str().unwrap()), want);
        // From sample 0 SoX reads the file itself (no seek involved).
        let head = dir.join("head.flac");
        let r = chop_with_options(
            src.to_str().unwrap(),
            head.to_str().unwrap(),
            0,
            30_000,
            ChopOptions { is_rf: true, ..Default::default() },
        );
        assert!(r.ok, "{}", r.stderr);
        assert!(!r.stderr.contains("streamed"), "notes: {}", r.stderr);
        let want: Vec<i32> = (0..30_000u64).map(|i| i32::from(fill(i) as i8)).collect();
        assert_eq!(decode_all(head.to_str().unwrap()), want);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn a_wav_conversion_is_verified_bit_perfect() {
        if !sox_available() {
            eprintln!("skipping: no usable sox");
            return;
        }
        // An ordinary 16-bit stereo PCM WAV (fmt, then data). The verify pass
        // could never find the data chunk of one, so every WAV conversion
        // ended with "warning: verify: could not run" (and a warning popup
        // in the GUI) instead of the PASS verdict.
        let frames = 6000usize;
        let vals: Vec<i16> = (0..frames * 2)
            .map(|i| (((i * 7919) % 60_000) as i32 - 30_000) as i16)
            .collect();
        let pcm: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&((36 + pcm.len()) as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(&pcm);
        let dir = std::env::temp_dir().join(format!("fc_wavverify-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("linear.wav");
        std::fs::write(&src, &wav).unwrap();
        let out = dir.join("linear-cut.flac");
        let (start, len) = (1000u64, 4000u64);
        let r = chop_with_options(
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            start,
            len,
            ChopOptions::default(),
        );
        assert!(r.ok, "{}", r.stderr);
        assert!(
            r.stderr.contains("verify: PASS (4000 samples, bit-perfect)"),
            "notes: {}",
            r.stderr
        );
        assert!(!r.stderr.contains("warning:"), "notes: {}", r.stderr);
        let want: Vec<i32> = vals[(start * 2) as usize..((start + len) * 2) as usize]
            .iter()
            .map(|&v| i32::from(v))
            .collect();
        assert_eq!(decode_all(out.to_str().unwrap()), want);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 16-bit stereo test audio (every sample distinct enough to place) and
    /// its little-endian bytes.
    #[cfg(not(feature = "static-sox"))]
    fn wav_test_pcm(frames: usize) -> (Vec<i16>, Vec<u8>) {
        let vals: Vec<i16> = (0..frames * 2)
            .map(|i| (((i * 7919) % 60_000) as i32 - 30_000) as i16)
            .collect();
        let pcm = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        (vals, pcm)
    }

    /// Cut `[start, start + len)` frames out of the WAV at `src`; returns the
    /// result and the decoded output.
    #[cfg(not(feature = "static-sox"))]
    fn cut_wav(src: &std::path::Path, tag: &str, start: u64, len: u64) -> (ChopResult, Vec<i32>) {
        let out = src.with_extension(format!("{tag}.flac"));
        let r = chop_with_options(
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            start,
            len,
            ChopOptions::default(),
        );
        let got = if r.ok { decode_all(out.to_str().unwrap()) } else { Vec::new() };
        let _ = std::fs::remove_file(&out);
        (r, got)
    }

    #[cfg(not(feature = "static-sox"))]
    fn as_i32(vals: &[i16]) -> Vec<i32> {
        vals.iter().map(|&v| i32::from(v)).collect()
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn an_rf64_wav_is_cut_and_verified() {
        if !sox_available() {
            eprintln!("skipping: no usable sox");
            return;
        }
        // RF64 and BW64 (what long captures are saved as) were refused
        // outright as an "unsupported file type".
        let frames = 6000usize;
        let (vals, pcm) = wav_test_pcm(frames);
        for outer in [b"RF64", b"BW64"] {
            let mut wav = crate::wav::testwav::rf64_header(outer, 48_000, 16, 2, pcm.len() as u64);
            wav.extend_from_slice(&pcm);
            let src = crate::wav::testwav::temp_path(&format!(
                "fc_chop_{}",
                String::from_utf8_lossy(outer)
            ));
            std::fs::write(&src, &wav).unwrap();

            // A cut from the middle: exact, verified, and NOT called safe to
            // delete (the source holds more than the cut).
            let (r, got) = cut_wav(&src, "mid", 1000, 4000);
            assert!(r.ok, "{}", r.stderr);
            assert_eq!(got, as_i32(&vals[2000..10_000]));
            assert!(
                r.stderr.contains("verify: PASS (4000 samples, bit-perfect)"),
                "notes: {}",
                r.stderr
            );
            assert!(!r.stderr.contains("safe to delete"), "notes: {}", r.stderr);
            assert!(!r.stderr.contains("warning:"), "notes: {}", r.stderr);

            // The whole file: every frame, and safe to delete.
            let (r, got) = cut_wav(&src, "all", 0, frames as u64);
            assert!(r.ok, "{}", r.stderr);
            assert_eq!(got, as_i32(&vals));
            assert!(
                r.stderr
                    .contains("verify: PASS (6000 samples, bit-perfect) — safe to delete the source"),
                "notes: {}",
                r.stderr
            );
            let _ = std::fs::remove_file(&src);
        }
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn a_long_24_bit_stereo_wav_verifies() {
        if !sox_available() {
            eprintln!("skipping: no usable sox");
            return;
        }
        // More than 64 KiB of 24-bit samples: the verifier lost a byte at
        // every read boundary and called this (correct) output FAILED.
        let frames = 30_000usize;
        let vals: Vec<i32> = (0..(frames * 2) as i32)
            .map(|i| (i * 7919) % 8_000_000 - 4_000_000)
            .collect();
        let pcm: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()[..3].to_vec()).collect();
        for fed in [false, true] {
            // Read by SoX itself (a plain header) and fed from the data
            // chunk (a size of 0): the same samples either way.
            let mut wav = crate::wav::testwav::riff_header(
                48_000,
                24,
                2,
                if fed { 0 } else { pcm.len() as u32 },
            );
            wav.extend_from_slice(&pcm);
            let src = crate::wav::testwav::temp_path(&format!("fc_chop_24bit_{fed}"));
            std::fs::write(&src, &wav).unwrap();
            let (r, got) = cut_wav(&src, "all", 0, frames as u64);
            let _ = std::fs::remove_file(&src);
            assert!(r.ok, "fed={fed}: {}", r.stderr);
            assert!(got == vals, "fed={fed}: decoded output differs from the source");
            assert!(
                r.stderr
                    .contains("verify: PASS (30000 samples, bit-perfect) — safe to delete the source"),
                "fed={fed} notes: {}",
                r.stderr
            );
        }
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn a_wav_with_fmt_after_data_is_cut() {
        if !sox_available() {
            eprintln!("skipping: no usable sox");
            return;
        }
        // Legal, rare; SoX itself answers "Could not find data chunk".
        let frames = 3000usize;
        let (vals, pcm) = wav_test_pcm(frames);
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(4 + 8 + pcm.len() as u32 + 24).to_le_bytes());
        wav.extend_from_slice(b"WAVEdata");
        wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(&pcm);
        wav.extend_from_slice(&crate::wav::testwav::fmt_chunk(48_000, 16, 2));
        let src = crate::wav::testwav::temp_path("fc_chop_data_first");
        std::fs::write(&src, &wav).unwrap();
        let (r, got) = cut_wav(&src, "all", 0, frames as u64);
        let _ = std::fs::remove_file(&src);
        assert!(r.ok, "{}", r.stderr);
        assert_eq!(got, as_i32(&vals));
        assert!(r.stderr.contains("safe to delete the source"), "notes: {}", r.stderr);
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn a_32_bit_wav_reports_the_24_bit_limit_not_a_failed_verify() {
        if !sox_available() {
            eprintln!("skipping: no usable sox");
            return;
        }
        let frames = 2000usize;
        let pcm: Vec<u8> = (0..(frames * 2) as i32)
            .flat_map(|i| (i.wrapping_mul(1_000_003)).to_le_bytes())
            .collect();
        let mut wav = crate::wav::testwav::riff_header(48_000, 32, 2, pcm.len() as u32);
        wav.extend_from_slice(&pcm);
        let src = crate::wav::testwav::temp_path("fc_chop_32bit");
        std::fs::write(&src, &wav).unwrap();
        let (r, got) = cut_wav(&src, "all", 0, frames as u64);
        let _ = std::fs::remove_file(&src);
        assert!(r.ok, "{}", r.stderr);
        assert_eq!(got.len(), frames * 2);
        assert!(r.stderr.contains("verify: skipped"), "notes: {}", r.stderr);
        assert!(r.stderr.contains("keep the source"), "notes: {}", r.stderr);
        assert!(!r.stderr.contains("FAILED"), "notes: {}", r.stderr);
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn a_wave64_file_is_cut_and_verified() {
        if !sox_available() {
            eprintln!("skipping: no usable sox");
            return;
        }
        // Sony Wave64 (.w64): SoX has no reader for it, so the audio is fed
        // from the data chunk. Named .bin here: the container is recognized
        // by its magic, not its extension.
        let frames = 6000usize;
        let (vals, pcm) = wav_test_pcm(frames);
        let mut wav =
            crate::wav::testwav::w64_header(48_000, 16, 2, pcm.len() as u64, pcm.len() as u64 + 24);
        wav.extend_from_slice(&pcm);
        let src = crate::wav::testwav::temp_path("fc_chop_w64").with_extension("bin");
        std::fs::write(&src, &wav).unwrap();

        let (r, got) = cut_wav(&src, "mid", 1000, 4000);
        assert!(r.ok, "{}", r.stderr);
        assert_eq!(got, as_i32(&vals[2000..10_000]));
        assert!(
            r.stderr.contains("verify: PASS (4000 samples, bit-perfect)"),
            "notes: {}",
            r.stderr
        );
        assert!(!r.stderr.contains("safe to delete"), "notes: {}", r.stderr);

        let (r, got) = cut_wav(&src, "all", 0, frames as u64);
        let _ = std::fs::remove_file(&src);
        assert!(r.ok, "{}", r.stderr);
        assert_eq!(got, as_i32(&vals));
        assert!(
            r.stderr
                .contains("verify: PASS (6000 samples, bit-perfect) — safe to delete the source"),
            "notes: {}",
            r.stderr
        );
        assert!(!r.stderr.contains("warning:"), "notes: {}", r.stderr);
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn a_wav_with_an_unfinished_size_is_converted_whole() {
        if !sox_available() {
            eprintln!("skipping: no usable sox");
            return;
        }
        // A capture that was never finalized stores 0 as its size, a piped
        // one 0xFFFFFFFF. SoX reads nothing from the first and trusts the
        // second; the audio is whatever follows the header, to the end of
        // the file.
        let frames = 6000usize;
        let (vals, pcm) = wav_test_pcm(frames);
        for (name, size) in [("zero", 0u32), ("ffff", u32::MAX)] {
            let mut wav = crate::wav::testwav::riff_header(48_000, 16, 2, size);
            wav.extend_from_slice(&pcm);
            let src = crate::wav::testwav::temp_path(&format!("fc_chop_size_{name}"));
            std::fs::write(&src, &wav).unwrap();

            let (r, got) = cut_wav(&src, "all", 0, frames as u64);
            assert!(r.ok, "{name}: {}", r.stderr);
            assert_eq!(got, as_i32(&vals), "{name}");
            assert!(
                r.stderr.contains("read straight from the WAV's data chunk"),
                "{name} notes: {}",
                r.stderr
            );
            assert!(
                r.stderr
                    .contains("verify: PASS (6000 samples, bit-perfect) — safe to delete the source"),
                "{name} notes: {}",
                r.stderr
            );

            // A cut from the start of the audio (the case that wrote nothing).
            let (r, got) = cut_wav(&src, "head", 0, 1500);
            assert!(r.ok, "{name}: {}", r.stderr);
            assert_eq!(got, as_i32(&vals[..3000]), "{name}");
            assert!(!r.stderr.contains("safe to delete"), "{name} notes: {}", r.stderr);

            // A start past the end is an error that says so.
            let (r, _) = cut_wav(&src, "past", frames as u64 + 10, 100);
            assert!(!r.ok);
            assert!(r.stderr.contains("past the end of the audio"), "{name}: {}", r.stderr);
            let _ = std::fs::remove_file(&src);
        }
    }

    #[cfg(not(feature = "static-sox"))]
    #[test]
    fn a_cut_past_4gib_of_a_wrapped_wav_lands_on_the_real_position() {
        if !sox_available() {
            eprintln!("skipping: no usable sox");
            return;
        }
        // SoX finishes a WAV longer than 4 GiB with the size wrapped modulo
        // 2^32, and reads such a file back as the wrapped length: a 6 h 56 m
        // capture came out 43 minutes long and "verified". Here the data is
        // 2^32 + 4,000,000 bytes (a sparse file) and the header says
        // 4,000,000; the last 4000 frames are real audio, and the cut asks
        // for exactly them.
        let tail_frames = 4000usize;
        let (vals, pcm) = wav_test_pcm(tail_frames);
        let data_len: u64 = (1u64 << 32) + 4_000_000;
        let header = crate::wav::testwav::riff_header(48_000, 16, 2, 4_000_000);
        let src = crate::wav::testwav::temp_path("fc_chop_wrapped");
        crate::wav::testwav::write_sparse(&src, &header, header.len() as u64 + data_len, &pcm);
        let total_frames = data_len / 4;
        let start = total_frames - tail_frames as u64;

        let (r, got) = cut_wav(&src, "tail", start, tail_frames as u64);
        let _ = std::fs::remove_file(&src);
        assert!(r.ok, "{}", r.stderr);
        assert_eq!(got, as_i32(&vals));
        assert!(r.stderr.contains("wrapped past 4 GiB"), "notes: {}", r.stderr);
        assert!(
            r.stderr.contains("verify: PASS (4000 samples, bit-perfect)"),
            "notes: {}",
            r.stderr
        );
        assert!(!r.stderr.contains("safe to delete"), "notes: {}", r.stderr);
    }

    #[test]
    fn raw_wav_feed_is_described_to_sox_from_the_header() {
        let mut wav = crate::wav::testwav::riff_header(44_100, 24, 2, 0);
        wav.extend_from_slice(&[0u8; 600]);
        let src = crate::wav::testwav::temp_path("fc_chop_rawargs24");
        std::fs::write(&src, &wav).unwrap();
        let w = crate::wav::read_info(&src).unwrap();
        let _ = std::fs::remove_file(&src);
        assert_eq!(
            wav_raw_input_args(&w, &ChopOptions::default()),
            ["-t", "raw", "-e", "signed-integer", "-b", "24", "-c", "2", "-r", "44100", "-L"]
        );

        // 8-bit WAV is unsigned and has no byte order.
        let mut wav = crate::wav::testwav::riff_header(8000, 8, 1, 0);
        wav.extend_from_slice(&[0x80u8; 100]);
        let src = crate::wav::testwav::temp_path("fc_chop_rawargs8");
        std::fs::write(&src, &wav).unwrap();
        let w = crate::wav::read_info(&src).unwrap();
        let _ = std::fs::remove_file(&src);
        assert_eq!(
            wav_raw_input_args(&w, &ChopOptions::default()),
            ["-t", "raw", "-e", "unsigned-integer", "-b", "8", "-c", "1", "-r", "8000"]
        );
    }

    #[test]
    fn ogg_flac_cut_reports_a_clear_error_for_a_start_past_the_end() {
        let (p, _) = crate::ogg::testutil::make_ogg_ldf("fc_chop_ogg_pastend", 50_000, 40_000, 255, true, false);
        let out = std::env::temp_dir().join("fc_chop_ogg_pastend-cut.flac");
        let r = chop_with_options(
            p.to_str().unwrap(),
            out.to_str().unwrap(),
            60_000,
            10,
            ChopOptions { is_rf: true, ..Default::default() },
        );
        assert!(!r.ok);
        assert!(r.stderr.contains("Ogg FLAC") && r.stderr.contains("past the end"), "got: {}", r.stderr);
        let _ = std::fs::remove_file(&p);
    }
}
