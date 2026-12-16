# FLAC-Chop


<img width="150" height="" alt="" src="assets/icons/flac-chop-icon-512.png" />


A cross-platform all-in-one tool for **sample-exact** cutting, bulk conversion, metadata editing, resampling, bit crushing and more for FM RF Archival captures!

Ideally using captures produced by the [MISRC-GUI](https://github.com/harrypm/MISRC-GUI) pipeline, it also has cross-integration with [tbc-tools](https://github.com/harrypm/tbc-tools/) for frame exact extraction and analysis use. 


## Downloads


Downloads for Windows / MacOS / Linux X86 & ARM64 are under [Releases](https://github.com/harrypm/FLAC-Chop/releases)

Windows (per arch, x86_64 + arm64):

- `windows_FLAC-Chop_<version>_<arch>_installer.exe` — the **installer** (Inno Setup, per-user: no admin needed, Start-menu/desktop shortcuts, uninstaller).
- `windows_FLAC-Chop_<version>_<arch>_portable.zip` — the **portable** build: extract anywhere and run `flac-chop.exe`; nothing is written outside that folder.

Linux (per arch, `x86` + `arm64`) — both are self-contained (bundled Qt 6, a FLAC-capable SoX and `ld-compress-ng`); no separate SoX install is needed:

- `linux_FLAC-Chop_<version>_<arch>.AppImage` — runs on **any distribution with glibc 2.35 or newer** (Fedora, Arch, openSUSE, Debian 12+, Ubuntu 22.04+, Mint 21+, …): `chmod +x` it and run.
- `linux_FLAC-Chop_<version>_<arch>.deb` — the same build packaged for **Debian 12+ / Ubuntu 22.04+ / Mint 21+**: `sudo apt install ./linux_FLAC-Chop_<version>_<arch>.deb`. Installs under `/opt/flac-chop` with a `flac-chop` command and a menu entry.

Every packaged build reports its release version (window title, `flac-chop --version`); the CI packaging tests fail the build if a packaged binary would report a `dev-` version on a release.


## Screenshots


<img height="400" alt="Chop tab: one capture, IN and OUT markers set" src="assets/screenshots/chop.png" /><img height="400" alt="Batch Task tab: a queue of captures" src="assets/screenshots/batch-task.png" />

<img height="400" alt="Sync Edit tab: one time range applied to a tape's file set" src="assets/screenshots/sync-edit.png" /><img height="400" alt="Metadata Editor tab: stream info and Vorbis comments" src="assets/screenshots/metadata-editor.png" />

<sub>v1.2.2 on Linux, default dark theme. The captures shown are synthetic test files.</sub>


## Building 


Packaged [release](https://github.com/harrypm/FLAC-Chop/releases) artifacts are self-contained: they bundle SoX and required
runtime libraries. 

You should not need to install SoX separately when using
release downloads however if you build FLAC-Chop from source, SoX still needs to be available on PATH
(or via `FLAC_CHOP_SOX=/path/to/sox`).

On Debian / Ubuntu / Mint that is `sudo apt install sox libsox-fmt-base`: the distribution's SoX keeps
its FLAC support in the separate `libsox-fmt-base` package, and a SoX without it cannot cut anything.
FLAC-Chop checks for this and says so (at start-up and as the reason of a failed cut) instead of
failing with SoX's `no handler for detected file type`.


## Supported input formats


| Input | Recognized by | Rate source |
|---|---|---|
| **DdD/ld-decode packed 10-bit `.lds`** (4 samples per 5 bytes, mono, centre 512 — the format `ld-lds-converter` unpacks) | extension | the 40 MSPS ld-decode format rate (an `<n>msps` hint overrides); totals exact from the file size |
| Native FLAC (`.flac`, any file starting with the `fLaC` magic) | header + magic | header (RF /1000 rule applies) |
| **Ogg FLAC** (`.ldf`, `.oga`, `.raw.oga`, `.ogg` — any file starting with `OggS` + a FLAC mapping header) | magic, never the extension | header (RF /1000 rule applies); length from the last Ogg page |
| PCM WAV (`.wav`): RIFF, RF64, BW64; Sony Wave64 (`.w64`) | header | header: audio rate as-is; >1 MHz = real RF rate; else /1000 |
| headerless raw PCM `.u8` `.u16` `.s8` `.s16` (also `.r8`/`.r16`, the reversed `.8u`/`.8s`/`.16u`/`.16s`, and `.raw`/`.bin`/`.pcm`) | extension | filename only: an `<n>msps` hint (e.g. `..._8-bit_20msps.u8`) is REQUIRED |

- Unknown extensions with a `fLaC`, `OggS`, `RIFF`, `RF64`, `BW64` or Wave64 magic header are detected
  by sniffing the first bytes of the file, so renamed captures just work.

- **WAVs longer than 4 GiB** are read at their real length. A plain WAV
  header holds a 32-bit size, so a long capture is saved as RF64/BW64 (the
  real size sits in its `ds64` chunk) or as a plain WAV whose size field is
  wrong: wrapped past 4 GiB (SoX writes this), `0xFFFFFFFF` (ffmpeg, piped
  writers) or `0` (a capture that was never finalized). FLAC-Chop works the
  real length out from the file, says so in a warning, and feeds SoX the
  audio straight from the data chunk, so the whole capture is converted and
  cuts past 4 GiB land on the right samples. Sony Wave64 (`.w64`, 64-bit
  sizes throughout) is read the same way: the bundled SoX has no reader for
  it, so its audio is always fed from the data chunk.

- **WAV sample formats**: 8/16/24-bit integer PCM converts bit-perfectly.
  A 32-bit WAV is stored as 24-bit FLAC (the most SoX's FLAC writer holds):
  the probe warns, and verify reports a skip instead of a PASS, so keep the
  source. Float WAVs are refused.

- **`.ldf` files are Ogg-wrapped FLAC** (decode's legacy`ld-compress` runs
  `ffmpeg … -acodec flac -f ogg`), not native FLAC. FLAC-Chop reads them with
  its own Ogg demuxer: the exact length comes from the last page's granule
  position (64-bit, so no 36-bit wrap, and correct even though a piped ffmpeg
  write leaves STREAMINFO `total_samples` = 0), and a cut losslessly remuxes
  only the pages it needs into a temporary native FLAC (frame bytes are copied,
  frame numbers rebased, CRCs recomputed — nothing is re-encoded) that the
  normal SoX pipeline then trims. This works with the bundled SoX, which has no
  Ogg support. The temp file is written next to the output (falling back to the
  system temp dir) and is removed afterwards; it is only as large as the cut.
  Cuts are always written as native `.flac`, whatever the input container.

- Clear errors instead of a generic failure: non-FLAC Ogg (Vorbis/Opus/…) and
  an ID3v2-prefixed FLAC each get a message that says what the file is and what
  to do.

- Ogg FLAC metadata is read-only in the Metadata Editor tab (Ogg header packets
  cannot be rewritten in place); the cut output is a native FLAC whose tags are
  editable.

- Raw PCM files have no header at all: the rate comes only from the filename
  (`..._20msps.u8` → 20 MSPS) and total samples from the file size. Without an
  `<n>msps` hint the probe refuses to guess.

- Raw files are treated as mono (cxadc/DdD RF convention) unless a channel
  count is set explicitly.

- Headerless raw RF is pinned to the same /1000 SoX stream rate as the
  equivalent FLAC, so sinc cutoffs and resample modes behave identically.


## Features


It correctly handles the things that trip up generic audio editors on these
files: the RF "20 kHz header = 20 MSPS real" convention, the 36-bit
`total_samples` wrap that long captures hit, and unfinalized/piped captures whose FLAC header total is unknown.

A Rust core reads the file metadata directly (no `soxi`/`ffprobe` shell-out) and
[SoX](https://sox.sourceforge.net/) performs the actual cut. The GUI is Qt6.

- Real-time HH:MM:SS duration for RF captures, not the 1000×-wrong header value.

- Handles `total_samples` wrapping past 2³⁶ (recovers the true sample count) —
  and cuts anywhere in such a capture. SoX itself cannot seek past the total
  the header declares, so a cut that reaches beyond it is streamed to SoX from
  the frame that holds the cut start (found by bisecting the file's own frame
  headers, a few small reads on a 100 GB capture).

- Reads the MISRC/DdD Vorbis tags (`RF_TOTAL_SAMPLES`, `RF_SAMPLE_RATE`,
  `DURATION_SECONDS`) as the authoritative in-file record.

- Unfinalized captures (header total 0): the length is read from the last
  complete frame — exact and instant, and it stops at the last frame a decoder
  can actually read when the capture was interrupted mid-frame. A sibling
  `.log`/`.wav` and a walk over every frame header are the fallbacks.

- Surfaces non-fatal probe warnings (tag-unit corrections, Vorbis
  self-consistency mismatches, scan misalignment) in the GUI and on CLI stderr.

- Async probing — loading a 100 GB file doesn't freeze the window.

- IN / OUT markers via a single time box + Set IN / Set OUT buttons (ld-analyse
  style), with a dual-handle slider.

- Optional output processing modes for RF captures: keep source rate, or
  downsample to 10 (HiFi FM) / 16 / 20 / 24 / 28.6 MSPS, with wiki-aligned
  basic SoX sinc filter presets.

- Bit-depth control (keep source, 8-bit, true **12-bit FLAC** output, or 6-bit
  crush emulation stored in an 8-bit FLAC container; no dither — pure
  requantization for maximum compression efficiency and SNR).

- **Batch Task tab**: multi-file queue with parallel whole-file processing
  (up to one worker per CPU thread), per-file status, Stop, skip-existing or
  overwrite, and per-input output naming (ported from tbc-tools
  ld-lds-converter's batch model).

- **Packed 10-bit `.lds` inputs** (DdD/ld-decode raw RF — the format tbc-tools'
  `ld-lds-converter` handles): probed exactly from the file size and cut like
  any RF capture, with the reference `(value - 512) * 64` unpack scaling. Only
  the packing groups covering the cut are unpacked (a temp s16 beside the
  output, like the `.ldf` window remux) — a 10 s cut of a 352 GB `.lds` never
  touches the rest of the file. Output conversions (8/12-bit, resampling)
  work as on any input.

- **GPU-accelerated whole-file conversions** (`.lds` and 8-bit raw u8/s8) via
  [ld-compress-ng](https://github.com/JoeyLemur/ld-compress-ng) (Vulkan / OpenCL /
  Metal frame analysis, a frame-threaded writer): ~4× faster than the SoX path
  on a real capture (15.97 s vs 63.97 s for a 251 MB `.lds`) and ~4% smaller,
  decoding byte-exact. Automatic when the `ld-compress-ng` CLI sits beside the
  app (or on PATH — `FLAC_CHOP_LDC` overrides); the Encoder chooser (Auto /
  GPU / SoX) is in the Output Processing box, the CLI takes
  `--encoder auto|gpu|sox` (`--lds-backend` still works). PLAIN whole-file,
  mono, exactly-40-MSPS conversions only — partial cuts, rate/bit-depth
  conversions, WAV, 16-bit raw, and other rates always use SoX (a required-GPU
  preference that cannot engage gets a clear error). On any ld-compress-ng
  failure Auto falls back to SoX and says so in the notes. Every GPU raw
  conversion is bit-perfect verified against its source at the output's
  depth (the ×256 10-bit-grid scaling is exact).

- **Bit-perfect output verification (on by default)** — the pre-deletion
  safety net: after a PLAIN conversion from a tag-less source (`.lds`, WAV,
  raw PCM), the output FLAC is decoded and compared against the source
  sample-for-sample. `verify: PASS (N samples, bit-perfect) — safe to delete
  the source` in the finish notes is the green light that the output is a
  proven bit-perfect replacement of the WHOLE source. A PASS on a partial
  cut says the cut matches and to keep the source, because the source holds
  more than the cut. A mismatch is a loud warning (do NOT delete the
  source), and the CLI exits 1. Processed conversions (rate/bit-depth changed)
  intentionally transform the samples and report a skip instead — keep the
  source. The core never deletes sources on its own; the Batch tab's opt-in
  "Delete source after PASS verify" checkbox automates exactly that verdict —
  a permanent delete only on a proven bit-perfect PASS of the whole source
  (never on a partial cut, a skip, failure, or cancel), and only while
  Verify output is on. GUI checkbox in the
  Output Processing box; the Batch and Sync Edit tabs carry their own verify
  checkboxes — each job's verdict shows under its "Done in …" row status
  (failed verdicts flagged) and the run summary appends
  "Verified: N passed, M flagged."; CLI `--verify` / `--no-verify`.

- **Lite/Dark theme** (Theme menu at the top, the tbc-tools model): Dark uses
  the ld-analyse-style dark Fusion palette, Light the default; with no saved
  choice the default follows your OS theme, and the choice is remembered.

- Headless `probe_cli` and `chop_cli` for scripting / validation.

- Self-healing FLAC headers: when a capture's STREAMINFO `total_samples` was
  never finalized (some MISRC HiFi writers store the real count / 1000), the
  true count is recovered from the `RF_TOTAL_SAMPLES` Vorbis tag and the
  header is repaired in place before cutting — without it SoX refuses every
  cut past the mis-declared end. When the header cannot be repaired — the
  true count does not fit the 36-bit field, or the source is read-only —
  nothing is patched and the cut is streamed from the right frame instead.

- The output can never be the input: a cut whose output path is the source
  file itself (also via a symlink, hard link or another spelling of the path)
  is refused before anything is written, and a failed or cancelled cut removes
  whatever it had written.

- Cut outputs are validated (a SoX run that exits 0 but writes a header-only
  file is a hard failure) and the cut's RF Vorbis tags are rewritten to the
  new altered metadata **in place** — the same method the MISRC-GUI recorder
  uses (grow the comment into adjacent padding / trim the vendor string), so
  no temp file and no full-file rewrite is ever needed. Files that cannot fit
  get a full verified splice that leaves 4096 bytes of padding behind (the
  old lofty-based writer was dropped: its FLAC writer corrupts files).

## Using the GUI

1. **Browse** to a capture file — FLAC (`.flac`), Ogg FLAC (`.ldf`/`.oga`), PCM WAV, or headerless
   raw PCM (`.u8`/`.u16`/`.s8`/`.s16`, also `.r8`/`.r16`/`.8u`/`.8s`/`.16u`/`.16s`/`.raw`/`.bin`/`.pcm`);
   any file with a matching magic header is accepted too. Drag-and-drop takes
   any local file and lets the probe decide (a clear error appears if the
   format is unsupported).

2. The probe runs on a background thread; the "Total (real)" label shows the
   real-time duration and a provenance tag (`vorbis RF_TOTAL_SAMPLES`,
   `companion file`, `counted from the frames`, or `wrap-corrected +N×2³⁶`). If
   the probe emitted non-fatal warnings (e.g. a tag-unit correction), a ⚠ with
   the details is appended to the label and shown in the status line.

3. Move the slider or type a time into the time box, then click **Set IN** /
   **Set OUT** to drop the IN (green) and OUT (red) markers. On load the
   handles sit at the start/end of the tape.

4. Click **Process**. FLAC-Chop writes `<input>-cut.flac` next to the source
   via `sox <in> <out> trim <start>s <len>s` (the `s` suffix = sample counts,
   so the cut is sample-exact at the real MSPS rate).

## Using the Batch Task tab

The **Batch Task** tab (ported from tbc-tools ld-lds-converter's batch model)
processes many capture files with the same output settings:

1. **Add…** files (multi-select), or drop several files anywhere on the window
   (a single dropped file still loads into the Chop tab for marker cuts).
   Duplicate paths are ignored; **Remove selected** / **Clear** edit the queue.

2. Pick the output settings (mode / bit-depth / sinc filter) and an optional
   output directory — empty means each input file's own folder. Every queued
   file is processed **whole** (start → end), i.e. batch re-compression, not
   marker cuts (use the Chop tab for those).

3. **Parallel processing** (on by default) runs up to one job per CPU thread
   concurrently; each job runs on a worker thread either way, so the window
   never freezes and **Stop** always works (running jobs are cancelled, files
   not yet started are skipped, partial outputs are cleaned up).

4. Per-file status is shown in the queue (Queued / Working… / Done / Failed
   with the reason / Cancelled / Skipped — output already exists). A file whose
   rate is below the selected output mode (or that is not an RF capture)
   fails individually with that reason; the rest of the batch continues.

5. Existing outputs are skipped by default (re-runs are idempotent); tick
   **Overwrite existing outputs** to replace them. Two queued files that map
   to the same output name get `_2`, `_3` suffixes so they never overwrite
   each other.

## Headless use

```bash
# probe a file (print sniffed format, real rate, total samples, real duration, provenance)
cargo run --release --manifest-path core/Cargo.toml --example probe_cli -- file.flac

# cut: chop_cli <in> <out.flac> <start_sec> <len_sec>
cargo run --release --manifest-path core/Cargo.toml --example chop_cli -- file.flac out.flac 60 10

# cut + convert: chop_convert_cli <in> <out> <start_sec> <len_sec> <out_rate_khz|0=keep> <out_bits|0=source> [filter 0/1]
# e.g. cut to 10 MSPS (HiFi FM) 6-bit with the sinc profile:
cargo run --release --manifest-path core/Cargo.toml --example chop_convert_cli -- file.flac out.flac 60 10 10000 6 1
```
The CLIs run the exact same probe → plan → SoX path as the GUI and accept the
same input formats. Headerless raw inputs must carry the rate in their name
(e.g. `..._8-bit_20msps.u8`).

## Automated GUI testing (CLI → GUI parity)

The binary doubles as the CLI and the GUI, and the GUI is drivable from
outside for automated feature testing (the MISRC GUI model) — 1:1 parity
with the CLI is asserted by `scripts/gui_cli_parity.sh` (also a CI step):

```bash
# GUI smoke test: the full app + window + optional file preload, then
# exit 0. Headless-safe with QT_QPA_PLATFORM=offscreen.
QT_QPA_PLATFORM=offscreen flac-chop --smoke-test

# Drive the Chop tab on a file through the real event loop: the probe +
# plan state is dumped, then (with _RUN) the exact Process click path runs
# and the run report (verify verdict, checksum, output) is dumped before
# the app self-exits.
FLAC_CHOP_GUI_TEST=1 FLAC_CHOP_GUI_TEST_RUN=1 \
FLAC_CHOP_GUI_TEST_OUT=gui_report.json FLAC_CHOP_GUI_TEST_QUIT=1 \
  flac-chop --gui capture.lds

# Drive a Batch run: queue files, set the option checkboxes, process, and
# get the per-job report (status / verify verdict / deleted_source /
# source_exists per job).
FLAC_CHOP_GUI_BATCH_FILES='a.lds;b.lds' FLAC_CHOP_GUI_BATCH_RUN=1 \
FLAC_CHOP_GUI_BATCH_VERIFY=1 FLAC_CHOP_GUI_BATCH_DELETE=0 \
FLAC_CHOP_GUI_TEST_OUT=batch_report.json FLAC_CHOP_GUI_TEST_QUIT=1 \
  flac-chop --gui

# Drive a Sync Edit run: build the set (FILES2 is added once FILES have
# been probed), fill the time range, process, and get the report — the rows
# as the table shows them plus the per-job results. _SYNC_SERIAL unticks
# "Parallel processing"; _SYNC_STOP_AFTER_MS presses Stop.
FLAC_CHOP_GUI_SYNC_FILES='rf.flac;hifi.flac' FLAC_CHOP_GUI_SYNC_FILES2='linear.wav' \
FLAC_CHOP_GUI_SYNC_IN=00:00:12 FLAC_CHOP_GUI_SYNC_OUT=01:32:40 FLAC_CHOP_GUI_SYNC_RUN=1 \
FLAC_CHOP_GUI_TEST_OUT=sync_report.json FLAC_CHOP_GUI_TEST_QUIT=1 \
  flac-chop --gui

# The parity gate: one fixture through BOTH surfaces, asserting equal
# probe fields, verify verdicts, and byte-identical decoded audio.
scripts/gui_cli_parity.sh build/gui/flac-chop
```

`--config <dir>` launches the GUI with settings from a chosen directory
(INI format) instead of the platform default, so automated runs launch
with a pre-written config and never touch the user's real preferences.

## Command-line usage

The main binary doubles as a full headless CLI (no window opens for any
non-GUI argument form). It reuses the exact FFI path the GUI uses, so it
doubles as a smoke/automation harness for the whole cut pipeline.

```
flac-chop <in> <out.flac|dir> <start> <len>
          [--units samples|seconds] [--rate 10000|16000|20000|24000|28600]
          [--bits 8|12|6] [--no-filter]
flac-chop --probe <in> [--json]
flac-chop --gui [<file>] [--in <pos>] [--out <pos>] [--units samples|seconds]
flac-chop --version
```

- `<in>`: FLAC (`.flac`/`fLaC` magic), Ogg FLAC (`.ldf`/`.oga`/`OggS` magic), PCM WAV, or headerless raw PCM
  (`.u8`/`.u16`/`.s8`/`.s16`/`.r8`/`.r16`/`.8u`/`.8s`/`.16u`/`.16s`/`.raw`/`.bin`/`.pcm`;
  raw needs an `<n>msps` filename hint).

- `<out>`: a full `.flac` output path OR a directory. A directory gets a
  renamed stem reflecting the chosen rate/bits (MISRC convention:
  `<base>_<B>-bit_<N>msps`, e.g. `tape_8-bit_20msps` cut to 16 MSPS 6-bit
  becomes `tape_6-bit_16msps-cut.flac`), with `-2`, `-3`, … clobber avoidance.

- `<start>`/`<len>`: real seconds (default) or exact sample counts with
  `--units samples`. Seconds mode is unchanged from earlier releases
  (back-compat). Samples mode takes **exact integer real RF sample counts** —
  the same units as vhs-decode metadata `fileLoc` — passed 1:1 to the cutter
  and clamped to the probed end of the file exactly like second-derived
  counts.

- `--rate <kHz>`: output header rate (the /1000 MSPS convention values:
  10000/16000/20000/24000/28600). With `--no-filter` the wiki-aligned basic
  sinc profile is skipped; by default it is applied to the matching preset.

- `--bits`: `8`, `12` (true 12-bit FLAC output — see below), or `6` (6-bit
  grid in an 8-bit container, no dither). Omit to keep the source precision.

- `--probe <in> [--json]`: prints the probe report; `--json` emits stable
  snake_case JSON covering every probe field (including `warnings` as an
  array, `format`, `is_rf`, `msps`) — stable for scripting/automation.

- `--gui [<file>] [--in <pos>] [--out <pos>] [--units samples|seconds]`:
  launches the GUI pre-loaded with `<file>` and the IN/OUT markers set from
  `--in`/`--out` (interpreted per `--units`). A bare positional file
  (`flac-chop file.flac`) opens the GUI pre-loaded the same way.

Exit codes: `0` = ok, `1` = pipeline error or a FAILED verify (reason on
stderr), `2` = usage error.

### True 12-bit FLAC output

`--bits 12` writes a **true 12-bit FLAC** — STREAMINFO `bits_per_sample = 12`,
signed samples on the [-2048, 2047] grid — per the MISRC/HdSDAOH capture
standard. No command-line encoder can produce this (the `flac` CLI rejects
`--bps 12`, SoX warns it "can't encode to 12-bit", and ffmpeg silently
upgrades to 24-bit), so FLAC-Chop encodes the 12-bit stream itself: the cut
runs through SoX into a 16-bit temp FLAC (12-bit samples left-justified ×16),
then a second pass decodes it sample-exactly, shifts every sample back onto
the 12-bit grid (`>>4`), and writes the true 12-bit FLAC. A 12-bit → 12-bit
cut round-trips **sample-exact**, validated against the `claxon` decoder, the
reference `flac` CLI decoder, and ffprobe in the test suite.

Two SoX 12-bit limitations the pipeline works around (they are properties of
SoX, not of the files):

- **SoX cannot READ true 12-bit FLAC at all** (`sox_precision` only accepts
  byte-aligned bit depths: 8/16/24/32 — verified on SoX 14.4.2 with
  libFLAC-written 12-bit files). A 12-bit source is therefore fed to SoX as a
  raw signed 16-bit stream on stdin (decoded with claxon, left-justified ×16 —
  byte-for-byte what SoX would have read from the equivalent 16-bit FLAC),
  so every cut of a 12-bit capture (the main MISRC case) works: to 12/16/8/6
  bits and/or any rate conversion.
- A plain trim of a 12-bit source (no conversion requested, "keep source
  precision") skips SoX entirely and runs decode → trim → re-encode in Rust,
  since SoX can neither read nor write 12-bit FLAC.

Either way the decode starts at the frame that holds the cut, not at the
start of the capture: a cut an hour into a tape takes as long as its own
length, not as long as the hour before it.

## Status & Limitations

- The Chop tab's progress percentage follows the samples SoX has written; a
  plain trim of a true 12-bit source (done without SoX) and the second pass
  of a 6-bit / 12-bit output run without one.
- 6-bit RF output is emulated by pure bit-shift requantization to 6-bit
  precision stored in an 8-bit FLAC container, with no dither (SoX/FLAC
  cannot encode true 6-bit FLAC directly; dithering was removed as it adds
  incompressible noise and hurts compression efficiency and SNR).

## Author

© Harry Munday 2026 harry@opcomedia.com (therealharrypm - Discord) 
