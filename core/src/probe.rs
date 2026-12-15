//! FLAC metadata probe.
//!
//! Uses claxon's `metadata_only` reader option so constructing the reader
//! stops immediately after the STREAMINFO block. For an RF capture this means
//! we learn sample rate / bits / total samples from the first metadata block
//! without scanning audio frames — a 115 GB file probes in milliseconds.
//!
//! ## The 36-bit `total_samples` wrap
//!
//! The FLAC STREAMINFO `total_samples` field is only 36 bits wide
//! (max 2^36 = 68,719,476,736 samples). RF captures longer than that wrap
//! modulo 2^36: a ~1h38 VHS capture at 20 MSPS is ~118 billion samples, which
//! overflows the field and is stored as `118,247,751,100 mod 2^36 =
//! 49,528,274,364`. Trusting the raw header count would report 41:16 instead of
//! the true 01:38:32.
//!
//! This module ports the wrap-detection logic from
//! `vhs-decode/vhsdecode/hifi/utils.py` (`check_flac_header_total_samples`):
//! compare the declared sample count against the actual audio payload bytes in
//! the file; if the file holds more audio than the declared count could account
//! for, the field wrapped, and we recover the true count by adding `k * 2^36`
//! for the unique `k` that fits the frame-size bounds. When frame-size stats
//! are unavailable we fall back to the smallest `k` consistent with "FLAC never
//! expands the data" (correct for RF noise, which compresses poorly).

use claxon::{FlacReader, FlacReaderOptions};
use crate::ogg;
use crate::rate::resolve_real_rate;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// 2^36 — the modulus of the FLAC STREAMINFO `total_samples` field.
pub const FLAC_TOTAL_SAMPLES_FIELD_MOD: u64 = 1 << 36; // 68_719_476_736

/// Result of probing a FLAC file's header. `ok` is false on any error; `error`
/// then carries a human-readable message.
#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub ok: bool,
    pub error: String,
    /// Non-fatal diagnostics accumulated during the probe (tag-unit
    /// corrections, scan misalignment, vorbis self-consistency mismatches).
    /// Empty when everything checked out. Also echoed to stderr for the CLIs.
    pub warnings: String,
    /// Sample rate as stored in the FLAC STREAMINFO (e.g. 20000 for a 20 MSPS
    /// RF capture that divides the real rate by 1000).
    pub header_sample_rate: u64,
    /// Raw `total_samples` straight from STREAMINFO, BEFORE wrap correction.
    pub declared_total_samples: u64,
    /// Total inter-channel samples, AFTER 36-bit wrap correction. For mono RF
    /// this is the total sample count SoX's `trim` works in.
    pub total_samples: u64,
    pub total_samples_known: bool,
    /// Number of 2^36 blocks added to `declared_total_samples` to get
    /// `total_samples`. 0 means the header count was trusted as-is.
    pub total_samples_wraps: u32,
    /// True if the wrap count could not be pinned down from frame-size stats
    /// and was instead estimated from the uncompressed-byte lower bound
    /// (assumes light compression — typical for RF noise).
    pub total_samples_estimated: bool,
    /// True if the total sample count was obtained by scanning FLAC frame
    /// headers (the STREAMINFO total was 0/unknown — an unfinalized, typically
    /// piped/streamed capture). The count is exact, summed from every frame's
    /// block size; false means the count came from the STREAMINFO header.
    pub total_samples_scanned: bool,
    /// True if the total was inferred from a companion file (a sibling .log
    /// with a `duration=Ns` line, or a sibling .wav header) sharing the capture
    /// base name. Exact (the companion is finalized even when this file isn't).
    pub total_samples_from_companion: bool,
    /// True if the total was read from a Vorbis comment `RF_TOTAL_SAMPLES` tag
    /// inside the FLAC itself (the MISRC/DdD pipeline's authoritative in-file
    /// record). Highest-priority source — beats the header, companions, and
    /// frame scan.
    pub total_samples_from_vorbis: bool,
    /// True if the total was read from the last Ogg page's granule position
    /// (Ogg FLAC / `.ldf` input). Exact, 64-bit (no 36-bit wrap), and valid
    /// even when the encoder never finalised STREAMINFO.
    pub total_samples_from_ogg: bool,
    /// True if `RF_SAMPLE_RATE` was present in the Vorbis comment and used to
    /// confirm the RF /1000 rate resolution.
    pub rate_from_vorbis: bool,
    pub bits_per_sample: u32,
    pub channels: u32,
    /// Total file size in bytes (from stat, no read).
    pub file_size: u64,
    /// Byte offset where the first audio frame starts (just past the last
    /// metadata block). `file_size - audio_offset` is the compressed audio
    /// payload size used by the wrap check.
    pub audio_offset: u64,
    /// Real sample rate in Hz, resolved from the header rate via the RF /1000
    /// rule (see [`crate::rate`]). For a 20 MSPS RF capture this is
    /// 20,000,000 even though the header says 20000.
    pub real_rate_hz: f64,
    /// True if the file is treated as RF (header rate was multiplied by 1000
    /// or an msps hint was used). False for real audio files.
    pub is_rf: bool,
    /// Sniffed input container format (FLAC / WAV / raw PCM width+sign).
    /// Drives the SoX `-t` input type in the cutter for headerless raw PCM.
    pub format: InputFormat,
}

impl Default for ProbeResult {
    fn default() -> Self {
        Self {
            ok: false,
            error: String::new(),
            warnings: String::new(),
            header_sample_rate: 0,
            declared_total_samples: 0,
            total_samples: 0,
            total_samples_known: false,
            total_samples_wraps: 0,
            total_samples_estimated: false,
            total_samples_scanned: false,
            total_samples_from_companion: false,
            total_samples_from_vorbis: false,
            total_samples_from_ogg: false,
            rate_from_vorbis: false,
            bits_per_sample: 0,
            channels: 0,
            file_size: 0,
            audio_offset: 0,
            real_rate_hz: 0.0,
            is_rf: false,
            format: InputFormat::Flac,
        }
    }
}

thread_local! {
    /// Set while a header-only probe runs on this thread ([`probe_headers`],
    /// the cutter's internal re-probe): its warnings were already shown by
    /// the user-facing probe of the same file, so they are not echoed again.
    static QUIET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Append a non-fatal warning to the result and echo it to stderr (for CLIs).
fn add_warning(r: &mut ProbeResult, msg: &str) {
    if !QUIET.with(|q| q.get()) {
        eprintln!("[probe] WARNING: {msg}");
    }
    if !r.warnings.is_empty() {
        r.warnings.push_str("; ");
    }
    r.warnings.push_str(msg);
}

/// Walk the FLAC metadata block headers from the start of `file` and return the
/// byte offset just past the last metadata block (i.e. the first audio frame).
/// Validates the `fLaC` stream marker. Does not parse block bodies.
pub(crate) fn find_audio_offset(file: &mut File) -> Result<u64, String> {
    file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).map_err(|e| e.to_string())?;
    if &magic != b"fLaC" {
        return Err(format!(
            "not a native FLAC stream (missing fLaC marker; first bytes {:02x} {:02x} {:02x} {:02x})",
            magic[0], magic[1], magic[2], magic[3]
        ));
    }
    loop {
        let mut hdr = [0u8; 4];
        file.read_exact(&mut hdr).map_err(|e| e.to_string())?;
        let is_last = (hdr[0] & 0x80) != 0;
        let length = u32::from_be_bytes([0, hdr[1], hdr[2], hdr[3]]);
        file.seek(SeekFrom::Current(length as i64))
            .map_err(|e| e.to_string())?;
        if is_last {
            return Ok(file.stream_position().map_err(|e| e.to_string())?);
        }
    }
}

// --- FLAC frame-header scanning (for files with unknown STREAMINFO total) ---
//
// When the STREAMINFO `total_samples` is 0/unknown (an unfinalized, typically
// piped/streamed capture), the only way to get the true sample count is to
// walk every FLAC frame header and sum each frame's block size. This does NOT
// decode audio — it reads only the small fixed header at the start of each
// frame. The bit layout mirrors claxon's `frame::read_frame_header_or_eof`
// (claxon-0.4.3/src/frame.rs) so we don't re-derive the format.
//
// Robustness: a stray 0xFF 0xF8/0xF9 inside compressed audio could look like a
// frame sync. We reject such false positives three ways: (1) every header field
// must have a valid (non-reserved) encoding, (2) the header CRC-8 must match,
// and (3) the frame/sample number must equal the expected sequential value
// (frame index for fixed-blocksize, running sample count for variable). A
// random byte sequence satisfying all three is astronomically unlikely, so the
// summed count is exact.

/// CRC-8 table (polynomial x^8 + x^2 + x + 1, init 0) — same as claxon crc.rs.
const CRC8_TABLE: [u8; 256] = [
    0x00, 0x07, 0x0e, 0x09, 0x1c, 0x1b, 0x12, 0x15, 0x38, 0x3f, 0x36, 0x31, 0x24, 0x23, 0x2a, 0x2d,
    0x70, 0x77, 0x7e, 0x79, 0x6c, 0x6b, 0x62, 0x65, 0x48, 0x4f, 0x46, 0x41, 0x54, 0x53, 0x5a, 0x5d,
    0xe0, 0xe7, 0xee, 0xe9, 0xfc, 0xfb, 0xf2, 0xf5, 0xd8, 0xdf, 0xd6, 0xd1, 0xc4, 0xc3, 0xca, 0xcd,
    0x90, 0x97, 0x9e, 0x99, 0x8c, 0x8b, 0x82, 0x85, 0xa8, 0xaf, 0xa6, 0xa1, 0xb4, 0xb3, 0xba, 0xbd,
    0xc7, 0xc0, 0xc9, 0xce, 0xdb, 0xdc, 0xd5, 0xd2, 0xff, 0xf8, 0xf1, 0xf6, 0xe3, 0xe4, 0xed, 0xea,
    0xb7, 0xb0, 0xb9, 0xbe, 0xab, 0xac, 0xa5, 0xa2, 0x8f, 0x88, 0x81, 0x86, 0x93, 0x94, 0x9d, 0x9a,
    0x27, 0x20, 0x29, 0x2e, 0x3b, 0x3c, 0x35, 0x32, 0x1f, 0x18, 0x11, 0x16, 0x03, 0x04, 0x0d, 0x0a,
    0x57, 0x50, 0x59, 0x5e, 0x4b, 0x4c, 0x45, 0x42, 0x6f, 0x68, 0x61, 0x66, 0x73, 0x74, 0x7d, 0x7a,
    0x89, 0x8e, 0x87, 0x80, 0x95, 0x92, 0x9b, 0x9c, 0xb1, 0xb6, 0xbf, 0xb8, 0xad, 0xaa, 0xa3, 0xa4,
    0xf9, 0xfe, 0xf7, 0xf0, 0xe5, 0xe2, 0xeb, 0xec, 0xc1, 0xc6, 0xcf, 0xc8, 0xdd, 0xda, 0xd3, 0xd4,
    0x69, 0x6e, 0x67, 0x60, 0x75, 0x72, 0x7b, 0x7c, 0x51, 0x56, 0x5f, 0x58, 0x4d, 0x4a, 0x43, 0x44,
    0x19, 0x1e, 0x17, 0x10, 0x05, 0x02, 0x0b, 0x0c, 0x21, 0x26, 0x2f, 0x28, 0x3d, 0x3a, 0x33, 0x34,
    0x4e, 0x49, 0x40, 0x47, 0x52, 0x55, 0x5c, 0x5b, 0x76, 0x71, 0x78, 0x7f, 0x6a, 0x6d, 0x64, 0x63,
    0x3e, 0x39, 0x30, 0x37, 0x22, 0x25, 0x2c, 0x2b, 0x06, 0x01, 0x08, 0x0f, 0x1a, 0x1d, 0x14, 0x13,
    0xae, 0xa9, 0xa0, 0xa7, 0xb2, 0xb5, 0xbc, 0xbb, 0x96, 0x91, 0x98, 0x9f, 0x8a, 0x8d, 0x84, 0x83,
    0xde, 0xd9, 0xd0, 0xd7, 0xc2, 0xc5, 0xcc, 0xcb, 0xe6, 0xe1, 0xe8, 0xef, 0xfa, 0xfd, 0xf4, 0xf3,
];

/// Read the FLAC "UTF-8"-coded variable-length integer from the start of `w`.
/// Returns `(value, bytes_consumed)` or `None` if invalid / not enough bytes.
/// Mirrors claxon `frame::read_var_length_int`.
pub(crate) fn read_utf8_coded(w: &[u8]) -> Option<(u64, usize)> {
    if w.is_empty() {
        return None;
    }
    let first = w[0];
    let mut read_additional = 0u8;
    let mut mask_data = 0b0111_1111u8;
    let mut mask_mark = 0b1000_0000u8;
    while first & mask_mark != 0 {
        read_additional += 1;
        mask_data >>= 1;
        mask_mark >>= 1;
    }
    if read_additional > 0 {
        if read_additional == 1 {
            return None; // a lone continuation byte as the first byte is invalid
        }
        read_additional -= 1;
    }
    let total = 1 + read_additional as usize;
    if total > w.len() {
        return None; // not enough bytes yet
    }
    let mut result = ((first & mask_data) as u64) << (6 * read_additional as usize);
    for k in 0..read_additional as usize {
        let byte = w[1 + k];
        if byte & 0b1100_0000 != 0b1000_0000 {
            return None; // continuation byte must start with 10xxxxxx
        }
        let shift = 6 * (read_additional as usize - 1 - k);
        result |= ((byte & 0b0011_1111) as u64) << shift;
    }
    Some((result, total))
}

/// Try to parse a FLAC frame header at the start of `w`. Returns
/// `(block_size, header_len, number, variable)` on a header that is
/// structurally valid and whose CRC-8 checks out; `None` otherwise. The
/// caller applies the sequential-number cross-check (so this does not need the
/// expected value). `w` must be at least `MAX_HEADER_LEN` bytes when not at EOF.
pub const MAX_HEADER_LEN: usize = 17;
pub(crate) fn parse_frame_header(w: &[u8]) -> Option<(u16, usize, u64, bool)> {
    if w.len() < 2 {
        return None;
    }
    let sync = u16::from_be_bytes([w[0], w[1]]);
    // 14-bit sync 11111111111110, then reserved bit (must be 0), then blocking.
    if sync & 0b1111_1111_1111_1110 != 0b1111_1111_1111_1000 {
        return None;
    }
    if sync & 0b0000_0000_0000_0010 != 0 {
        return None; // reserved bit set
    }
    let variable = sync & 0b0000_0000_0000_0001 != 0;

    if w.len() < 4 {
        return None;
    }
    let bs_sr = w[2];
    let mut block_size: u16 = 0;
    let mut read_8bit_bs = false;
    let mut read_16bit_bs = false;
    match bs_sr >> 4 {
        0b0000 => return None, // reserved
        0b0001 => block_size = 192,
        n if (0b0010..=0b0101).contains(&n) => block_size = 576 * (1u16 << (n - 2)),
        0b0110 => read_8bit_bs = true,
        0b0111 => read_16bit_bs = true,
        n => block_size = 256 * (1u16 << (n - 8)),
    }
    let mut read_8bit_sr = false;
    let mut read_16bit_sr = false;
    let mut read_16bit_sr_ten = false;
    match bs_sr & 0b0000_1111 {
        0b0000 => {}                  // get sample rate from STREAMINFO
        0b0001..=0b1011 => {}          // predefined rate; value not needed here
        0b1100 => read_8bit_sr = true,
        0b1101 => read_16bit_sr = true,
        0b1110 => read_16bit_sr_ten = true,
        0b1111 => return None,         // invalid (would fool sync detection)
        _ => return None,
    }

    let chan_bps_res = w[3];
    if chan_bps_res >> 4 >= 0b1011 {
        return None; // channel assignment 1011..1111 reserved
    }
    match (chan_bps_res & 0b0000_1110) >> 1 {
        0b000 | 0b001 | 0b010 | 0b100 | 0b101 | 0b110 => {}
        _ => return None, // 011 and 111 reserved
    }
    if chan_bps_res & 0b0000_0001 != 0 {
        return None; // reserved bit
    }

    // UTF-8 coded frame/sample number starts at index 4.
    let (number, utf8_len) = read_utf8_coded(&w[4..])?;
    let mut pos = 4 + utf8_len;

    if read_8bit_bs {
        if pos + 1 > w.len() {
            return None;
        }
        block_size = w[pos] as u16 + 1;
        pos += 1;
    }
    if read_16bit_bs {
        if pos + 2 > w.len() {
            return None;
        }
        let bs = u16::from_be_bytes([w[pos], w[pos + 1]]);
        if bs == 0xffff {
            return None; // exceeds max block size
        }
        block_size = bs + 1;
        pos += 2;
    }
    if read_8bit_sr {
        if pos + 1 > w.len() {
            return None;
        }
        pos += 1;
    }
    if read_16bit_sr {
        if pos + 2 > w.len() {
            return None;
        }
        pos += 2;
    }
    if read_16bit_sr_ten {
        if pos + 2 > w.len() {
            return None;
        }
        pos += 2;
    }

    // Trailing CRC-8 over all header bytes so far.
    if pos + 1 > w.len() {
        return None;
    }
    let mut crc = 0u8;
    for &b in &w[..pos] {
        crc = CRC8_TABLE[(crc ^ b) as usize];
    }
    if crc != w[pos] {
        return None;
    }

    Some((block_size, pos + 1, number, variable))
}

/// Walk FLAC frame headers from `audio_offset` to EOF, summing each frame's
/// block size. Exact (no audio decoding). Used only when STREAMINFO
/// `total_samples` is 0/unknown.
///
/// `min_frame_size` (from STREAMINFO, if known) is used to skip forward after
/// each accepted frame: the next frame sync cannot be closer than one full
/// min-size frame after the current frame start, so we jump past the current
/// frame's body instead of byte-scanning it. This both speeds up the scan
/// (skipping the bulk of each frame's compressed bytes) and avoids chasing
/// false sync patterns inside frame data.
fn count_samples_by_scanning(
    file: &mut File,
    audio_offset: u64,
    min_frame_size: Option<u32>,
) -> Result<u64, String> {
    file.seek(SeekFrom::Start(audio_offset))
        .map_err(|e| e.to_string())?;

    const CHUNK: usize = 8 << 20; // 8 MiB — fewer syscalls on slow disks
    const TAIL: usize = 64; // carried unprocessed tail (a header is <= 17)
    const SOFT_EOF_AFTER: u64 = 4 * 1024 * 1024; // 4 MiB seed-fallback window
    let min_frame_skip = min_frame_size.map(|f| f as usize).unwrap_or(0);
    // One persistent window buffer, reused across chunks: the <=64-byte tail is
    // moved to the front and the next chunk is read in after it. This avoids
    // the previous per-chunk 8 MiB allocation + full memcpy (a 115 GB scan did
    // ~14k of those, copying every byte twice).
    let mut window: Vec<u8> = Vec::with_capacity(CHUNK + TAIL);
    // `running` tracks the expected next sample number for variable-blocksize
    // streams (it is seeded from the first frame's number on a mid-stream
    // cut). `counted` is the actual number of samples observed — the two only
    // differ when the seed number is non-zero, and `counted` is what we
    // return. (Previously `running` was returned, which over-reported a
    // mid-stream file's length by its seed offset.)
    let mut running: u64 = 0;
    let mut counted: u64 = 0;
    let mut frame_index: u64 = 0;   // expected frame number for fixed-blocksize
    let mut seeded = false;         // have we accepted the first frame yet?
    let mut strict = true;          // require sequential frame/sample numbers
    let mut scanned_so_far: u64 = 0; // bytes scanned since audio_offset (for seed fallback)
    let mut frames_found: u64 = 0;

    loop {
        let tail_len = window.len();
        window.resize(tail_len + CHUNK, 0);
        let n = file.read(&mut window[tail_len..]).map_err(|e| e.to_string())?;
        window.truncate(tail_len + n);
        let eof = n == 0;

        let mut i = 0usize;
        while i + 1 < window.len() {
            let b0 = window[i];
            let b1 = window[i + 1];
            if b0 == 0xFF && (b1 == 0xF8 || b1 == 0xF9) {
                // Need a full header's worth of bytes to parse definitively,
                // unless we're at EOF (no more bytes are coming).
                if !eof && window.len() - i < MAX_HEADER_LEN {
                    break; // NeedMore — keep this candidate for the next chunk
                }
                match parse_frame_header(&window[i..]) {
                    Some((block_size, hlen, number, variable)) => {
                        let expected = if variable { running } else { frame_index };
                        if !strict && !seeded {
                            // Seed the counters from this frame's number so a
                            // mid-stream cut (first frame # != 0) still works.
                            if variable {
                                running = number;
                            } else {
                                frame_index = number;
                            }
                        } else if number != expected {
                            // Sequential cross-check failed — not our frame.
                            i += 1;
                            continue;
                        }
                        running = running.saturating_add(block_size as u64);
                        counted = counted.saturating_add(block_size as u64);
                        frame_index = frame_index.saturating_add(1);
                        seeded = true;
                        strict = true; // subsequent frames must be sequential
                        frames_found += 1;
                        i += hlen;
                        // Speedup: the next frame sync is at least one
                        // min-size frame away from this frame's start, so skip
                        // past the body. Safe because a real sync can't appear
                        // inside a frame, and it dodges false syncs in the data.
                        if min_frame_skip > hlen {
                            i += min_frame_skip - hlen;
                        }
                        continue;
                    }
                    None => {
                        i += 1;
                    }
                }
            } else {
                i += 1;
            }
        }

        if eof {
            break;
        }

        scanned_so_far += n as u64;
        // If we scanned 4 MiB without accepting a single frame, the stream
        // probably doesn't start at frame #0 (mid-stream cut). Relax to seed
        // from the first structurally-valid, CRC-valid header we find.
        if !seeded && strict && scanned_so_far >= SOFT_EOF_AFTER {
            strict = false;
        }

        if i >= window.len() {
            // The min_frame_size skip jumped past the buffered data: the
            // remainder of the skip applies to bytes not yet read, so seek
            // forward instead of reading and re-scanning them. (Previously the
            // overshoot was silently dropped, so the skip was truncated at
            // every chunk boundary.)
            let overshoot = (i - window.len()) as u64;
            if overshoot > 0 {
                file.seek(SeekFrom::Current(overshoot as i64))
                    .map_err(|e| e.to_string())?;
            }
            window.clear();
        } else {
            // Keep an unprocessed tail, capped at TAIL bytes, so candidates
            // split across chunk boundaries survive. Bytes before `i` are
            // fully processed (any accepted frame is before `i`, so no
            // double-count); the tail is unprocessed.
            let keep_from = i.max(window.len().saturating_sub(TAIL));
            window.copy_within(keep_from.., 0);
            let keep_len = window.len() - keep_from;
            window.truncate(keep_len);
        }
    }

    eprintln!(
        "[probe] scan done: frames_found={}, samples={}, min_frame_size={:?}",
        frames_found, counted, min_frame_size
    );

    Ok(counted)
}

/// Decide whether the declared `total_samples` can be trusted, and if not,
/// recover the true count by undoing 36-bit wraps. Mirrors
/// `check_flac_header_total_samples` from vhs-decode.
///
/// Returns `(trustworthy, corrected_or_none)`. `corrected` is `Some(true_count)`
/// only when a wrap was detected AND a unique recovery was possible via the
/// frame-size bounds. When `(false, None)` is returned the header is known to
/// be wrapped but the precise wrap count could not be determined — the caller
/// then applies the uncompressed lower-bound fallback.
fn check_total_samples(
    declared: u64,
    audio_bytes: u64,
    min_block: u16,
    max_block: u16,
    min_frame: Option<u32>,
    max_frame: Option<u32>,
    channels: u32,
    bps: u32,
) -> (bool, Option<u64>) {
    if audio_bytes == 0 {
        return (true, None);
    }
    if declared == 0 {
        // 0 means "unknown" in STREAMINFO — not a wrap, just absent.
        return (false, None);
    }

    // Upper bound on the bytes the declared sample count could occupy.
    let declared_max_bytes: u128 = if min_block > 0 && max_frame.map_or(false, |f| f > 0) {
        // Each block holds >= min_block samples and occupies <= max_frame bytes,
        // so declared samples occupy at most (declared/min_block + 1) frames.
        (declared as u128 / min_block as u128 + 1) * max_frame.unwrap() as u128
    } else {
        // Frame-size stats unknown: fall back to verbatim worst case + margin.
        // Use the EXACT bit depth: integer `bps / 8` rounds 12-bit down to 1
        // byte/sample (really 1.5), which made a healthy 12-bit file look as
        // if its 36-bit total had wrapped (reported 2^36 + real).
        (declared as u128 * channels as u128 * bps as u128 * 105 / 800) + 65536
    };

    if (audio_bytes as u128) <= declared_max_bytes {
        return (true, None);
    }

    // The file holds more audio than the declared count could account for: the
    // 36-bit field wrapped. Try to recover the true count from the frame-size
    // bounds, accepting it only if exactly one wrap count fits.
    if min_block > 0
        && max_block > 0
        && min_frame.map_or(false, |f| f > 0)
        && max_frame.map_or(false, |f| f > 0)
    {
        let min_b = min_block as u128;
        let max_b = max_block as u128;
        let min_f = min_frame.unwrap() as u128;
        let max_f = max_frame.unwrap() as u128;
        let lower = audio_bytes as u128 / max_f * min_b;
        let upper = audio_bytes as u128 / min_f * max_b;
        let mut candidates: Vec<u64> = Vec::new();
        let mut k = 1u64;
        loop {
            let candidate =
                declared as u128 + (k as u128) * (FLAC_TOTAL_SAMPLES_FIELD_MOD as u128);
            if candidate > upper {
                break;
            }
            if candidate >= lower {
                candidates.push(candidate as u64);
            }
            k += 1;
        }
        if candidates.len() == 1 {
            return (false, Some(candidates[0]));
        }
    }

    (false, None)
}

/// Detected input container format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFormat {
    /// Native FLAC (also `.ldf` and unknown extensions with an `fLaC` marker).
    Flac,
    /// RIFF/WAVE (PCM).
    Wav,
    /// Headerless raw PCM: unsigned 8-bit (cxadc 8-bit mode).
    U8,
    /// Headerless raw signed 8-bit.
    S8,
    /// Headerless raw unsigned 16-bit little-endian (cxadc tenbit/u16).
    U16,
    /// Headerless raw signed 16-bit little-endian (DdD s16 / general s16le).
    S16,
    /// FLAC inside an Ogg container (`OggS` magic, `0x7F "FLAC"` mapping
    /// header) — the real-world `.ldf` / `.raw.oga` ld-compress output.
    OggFlac,
    /// DdD/ld-decode packed 10-bit raw RF (`.lds`): mono, 4 samples per 5
    /// bytes, centre 512 (see [`crate::lds`]). Appended LAST: the
    /// discriminants are part of the FFI format codes (0=flac 1=wav 2=u8
    /// 3=s8 4=u16 5=s16 6=ogg-flac 7=lds).
    Lds,
}

impl InputFormat {
    /// SoX `-t` filetype (or None when SoX can sniff it from the header or
    /// extension itself, e.g. `.flac`/`.wav`).
    pub fn sox_type(&self) -> Option<&'static str> {
        match self {
            InputFormat::Flac => None, // sniffed from the fLaC marker
            // Ogg FLAC is remuxed to a temp native FLAC before SoX sees it.
            OggFlac => None,
            Wav => None,
            // Packed .lds never reaches SoX as-is: the chop wrapper unpacks
            // the cut window to a temp s16 first (chop_with_options_and_cancel).
            Lds => None,
            InputFormat::U8 => Some("u8"),
            S8 => Some("s8"),
            U16 => Some("u16"),
            S16 => Some("s16"),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Flac => "flac",
            OggFlac => "ogg-flac",
            Wav => "wav",
            U8 => "u8",
            S8 => "s8",
            U16 => "u16",
            S16 => "s16",
            Lds => "lds",
        }
    }
}

use InputFormat::{Flac, Lds, OggFlac, S16, S8, U16, U8, Wav};

/// Sniff the container format: FLAC/WAV by magic header, raw PCM by the
/// common ld-decode/cxadc file extensions (.u8/.s8/.u16/.s16/.r8/.r16 and
/// the reversed <bits><sign> form .8u/.8s/.16u/.16s), .pcm (u8 default),
/// .ldf (Ogg-wrapped FLAC from the vhs-decode `ld-compress` pipeline — but
/// also accepted as native FLAC when it carries a bare `fLaC` marker), and
/// anything else by header magic. The container is ALWAYS decided by content
/// first: `fLaC` → native FLAC, `OggS` + FLAC mapping header → Ogg FLAC,
/// `RIFF/WAVE` → WAV; the extension is only consulted for headerless raw PCM.
/// Returns Err (with an actionable message) for files we cannot handle.
pub fn sniff_format(path: &Path) -> Result<InputFormat, String> {
    use std::io::Read;
    let mut f = File::open(path).map_err(|e| format!("open failed: {e}"))?;
    let mut magic = [0u8; 64];
    let n = f.read(&mut magic).map_err(|e| e.to_string())?;
    if n >= 4 && &magic[..4] == b"fLaC" {
        return Ok(Flac);
    }
    if n >= 4 && &magic[..4] == b"OggS" {
        return match ogg::sniff_ogg(&magic[..n]) {
            ogg::OggKind::Flac => Ok(OggFlac),
            ogg::OggKind::Other(codec) => Err(format!(
                "this is an Ogg {codec} stream, not Ogg FLAC — FLAC-Chop only cuts FLAC RF/audio captures"
            )),
            ogg::OggKind::NotOgg => unreachable!("OggS magic was just matched"),
        };
    }
    if n >= 10 && &magic[..3] == b"ID3" {
        return Err(
            "this FLAC carries a leading ID3v2 tag, which FLAC-Chop cannot read — strip it first, e.g. `ffmpeg -i in.flac -c copy -map_metadata -1 -write_id3v2 0 out.flac`"
                .to_string(),
        );
    }
    // RIFF, and the 64-bit forms a capture past 4 GiB is written as (RF64,
    // BW64, Sony Wave64) — see [`crate::wav`].
    if crate::wav::is_wave_magic(&magic[..n]) {
        return Ok(Wav);
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "u8" | "r8" => Ok(InputFormat::U8),
        "s8" => Ok(S8),
        "u16" | "r16" => Ok(U16),
        "s16" => Ok(S16),
        // The reversed <bits><sign> naming (the same formats as above): .8u
        // = unsigned 8-bit, .8s = signed 8-bit, .16u/.16s = 16-bit LE.
        "8u" => Ok(InputFormat::U8),
        "8s" => Ok(S8),
        "16u" => Ok(U16),
        "16s" => Ok(S16),
        // .ldf is the vhs-decode pipeline's compressed-RF extension. Real
        // files are Ogg FLAC (caught by the OggS magic above); a .ldf with
        // neither magic is corrupt, so routing it to the FLAC prober yields
        // a precise "first bytes …" error.
        "ldf" => Ok(Flac),
        // DdD/ld-decode packed 10-bit raw RF (the format tbc-tools'
        // ld-lds-converter unpacks). No header, but the packing is fully
        // defined — probe_lds derives the totals from the file size and the
        // rate from an <n>msps filename hint (or the 40 MSPS ld-decode
        // default), and the cutter unpacks the needed window (crate::lds).
        "lds" => Ok(Lds),
        "raw" | "bin" | "pcm" => {
            // 8-bit vs 16-bit raw is ambiguous without a header; the cxadc
            // 8-bit mode is by far the most common, so default to u8 and say so.
            Ok(InputFormat::U8)
        }
        _ => Err(format!(
            "unsupported file type (extension .{ext}): expected FLAC (fLaC marker), WAV (RIFF, RF64 or Wave64), or raw u8/s8/u16/s16 RF data (also .8u/.8s/.16u/.16s/.pcm)"
        )),
    }
}

/// Read a PCM WAV header (plain RIFF, RF64 or BW64) through the shared
/// reader ([`crate::wav::read_info`]) and check that it is a layout the
/// pipeline handles: PCM, 8/16/24/32-bit, 1–8 channels. The reader works out
/// how much audio the file really holds — a capture past 4 GiB stores a
/// size its plain-WAV header cannot hold (wrapped, 0xFFFFFFFF or 0).
fn parse_wav(path: &Path) -> Result<crate::wav::WavInfo, String> {
    let w = crate::wav::read_info(path)?;
    // Accept PCM (0x0001) and WAVE_FORMAT_EXTENSIBLE (0xFFFE) PCM.
    if !(w.format_tag == 0x0001 || w.format_tag == 0xFFFE) {
        return Err(format!(
            "WAV fmt is not PCM (format tag 0x{:04x}) — only PCM WAV is supported",
            w.format_tag
        ));
    }
    // WAVE_FORMAT_EXTENSIBLE names the real format in its SubFormat: float
    // (3) and the compressed ones are no more PCM there than in a plain fmt
    // chunk, where they were always refused.
    if !(w.pcm_tag == 0x0001 || w.pcm_tag == 0xFFFE) {
        return Err(format!(
            "WAV audio is not integer PCM (extensible SubFormat 0x{:04x}{}) — only PCM WAV is supported",
            w.pcm_tag,
            if w.pcm_tag == 3 { ", IEEE float" } else { "" }
        ));
    }
    if !matches!(w.bits, 8 | 16 | 24 | 32) || w.channels == 0 || w.channels > 8 {
        return Err(format!(
            "WAV: unsupported PCM layout ({}-bit, {} ch) — expected 8/16/24/32-bit mono/stereo",
            w.bits, w.channels
        ));
    }
    if w.sample_rate == 0 {
        return Err("WAV: zero sample rate or bit depth in fmt chunk".into());
    }
    Ok(w)
}

/// Open `path` and probe it: FLAC (STREAMINFO + 36-bit wrap correction),
/// WAV (fmt + data chunk), or headerless raw PCM (rate from the <n>msps
/// filename hint only). Dispatches on the sniffed container format.
pub fn probe(path: &Path) -> ProbeResult {
    probe_depth(path, true)
}

/// Header-only probe, for the cutter's own use: everything [`probe`] reports
/// from the metadata blocks (format, rate, depth, channels, the declared and
/// the tag/wrap-corrected totals), but an UNKNOWN total stays unknown — no
/// frame lookup, no companion search, no whole-file scan. The cut path only
/// needs the header facts (the caller already planned the cut from a full
/// probe), and it used to pay for a full probe up to three times per cut —
/// on an unfinalized capture each one read the whole file. Warnings are not
/// echoed (the full probe already showed them).
pub fn probe_headers(path: &Path) -> ProbeResult {
    let was = QUIET.with(|q| q.replace(true));
    let r = probe_depth(path, false);
    QUIET.with(|q| q.set(was));
    r
}

fn probe_depth(path: &Path, full: bool) -> ProbeResult {
    let mut r = ProbeResult::default();

    // File size from stat (no read) — needed by every probe path.
    let file_size = match std::fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) => {
            r.error = format!("stat failed: {e}");
            return r;
        }
    };
    r.file_size = file_size;

    // Sniff: FLAC/WAV by magic (so unknown extensions with the right magic
    // work), raw PCM by the common cxadc/DdD extensions, .ldf as FLAC.
    let fmt = match sniff_format(path) {
        Ok(f) => f,
        Err(e) => {
            r.error = e;
            return r;
        }
    };
    r.format = fmt;

    // A bare .raw/.bin has no way to tell 8-bit from 16-bit: sniff_format
    // defaults to u8 (the cxadc 8-bit mode is by far the most common) — warn.
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if ext == "raw" || ext == "bin" {
        add_warning(
            &mut r,
            "headerless .raw/.bin: assumed unsigned 8-bit mono; use .u8/.s8/.u16/.s16 extensions to disambiguate",
        );
    }

    match fmt {
        InputFormat::Flac => probe_flac(path, &mut r, full),
        InputFormat::OggFlac => probe_ogg_flac(path, &mut r),
        InputFormat::Wav => probe_wav(path, &mut r),
        InputFormat::U8 | InputFormat::S8 | InputFormat::U16 | InputFormat::S16 => {
            probe_raw(path, &mut r, fmt)
        }
        InputFormat::Lds => probe_lds(path, &mut r),
    }
    r
}

/// Probe a PCM WAV file (RIFF, RF64 or BW64): the fmt chunk carries the true
/// rate/bits/channels and the data span gives an exact sample count without
/// scanning — worked out by [`crate::wav`], since a plain WAV header cannot
/// hold the size of a capture past 4 GiB. Real-rate RF WAVs (>1 MHz header) are reported with the
/// /1000 convention applied on the real rate so all downstream cut math
/// matches the FLAC pipeline; SoX reads such inputs pinned to that rate.
fn probe_wav(path: &Path, r: &mut ProbeResult) {
    let w = match parse_wav(path) {
        Ok(v) => v,
        Err(e) => {
            r.error = e;
            return;
        }
    };
    let (rate, bits, ch, data_offset, data_len) =
        (w.sample_rate, w.bits, w.channels, w.data_offset, w.data_len);
    // The header's size was not usable as stored (wrapped past 4 GiB,
    // unfinalized, truncated): say what was used instead. The length below
    // is the real one either way.
    if let Some(note) = &w.size_note {
        add_warning(r, note);
    }
    if bits > 24 {
        add_warning(
            r,
            "32-bit WAV: FLAC output holds at most 24 bits (SoX's FLAC writer), so the conversion drops the low 8 bits of every sample and cannot be bit-perfect — keep the source",
        );
    }
    r.ok = true;
    r.header_sample_rate = u64::from(rate);
    r.bits_per_sample = u32::from(bits);
    r.channels = u32::from(ch);
    r.audio_offset = data_offset;
    let bytes_per_sample = u64::from(ch) * (u64::from(bits) / 8);
    r.total_samples = if bytes_per_sample > 0 {
        data_len / bytes_per_sample
    } else {
        0
    };
    r.total_samples_known = true;
    let (real, is_rf) = crate::rate::resolve_wav_rate(u64::from(rate));
    r.real_rate_hz = real;
    r.is_rf = is_rf;
    if is_rf && rate > 1_000_000 {
        add_warning(
            r,
            "WAV stores the real RF rate; SoX reads the input pinned to the /1000 convention so cut math matches the FLAC pipeline",
        );
    }
}

/// Probe headerless raw PCM: everything is inferred. Width/signedness come
/// from the sniffed format, channels default to 1 (cxadc/DdD RF captures are
/// mono), the sample count is exact from the file size, and the REAL rate can
/// only come from an `<n>msps` filename hint — without it the rate is
/// unknowable, which is a hard error (never guess).
fn probe_raw(path: &Path, r: &mut ProbeResult, fmt: InputFormat) {
    let msps = match crate::msps::extract_msps(&path.to_string_lossy()) {
        Some(m) if m > 0.0 => m,
        _ => {
            r.error = format!(
                "raw {} audio has no header, so the sample rate is unknowable: rename the file with the rate (e.g. ..._8-bit_20msps.u8) — the <n>msps hint is required",
                fmt.as_str()
            );
            return;
        }
    };
    r.ok = true;
    r.bits_per_sample = match fmt {
        InputFormat::U8 | InputFormat::S8 => 8,
        _ => 16,
    };
    r.channels = 1; // cxadc/DdD RF captures are mono (no header to say otherwise)
    r.audio_offset = 0;
    r.real_rate_hz = msps * 1_000_000.0;
    r.is_rf = true;
    // The /1000-convention header equivalent this file would carry in the
    // FLAC pipeline (20 MSPS → 20000 Hz), so the GUI rate label stays sane.
    r.header_sample_rate = (msps * 1000.0) as u64;
    r.total_samples = r.file_size / u64::from(r.bits_per_sample / 8);
    r.total_samples_known = true;
}

/// Probe a DdD/ld-decode packed 10-bit `.lds` file (the format tbc-tools'
/// ld-lds-converter unpacks): the packing is fully defined (4 samples per 5
/// bytes, mono, centre 512 — see [`crate::lds`]), so the totals are exact
/// from the file size. Like raw PCM there is no header, but the format has
/// exactly one rate: every `.lds` is a 40 MSPS ld-decode LaserDisc RF capture
/// (ld-lds-converter's own default rate), so 40 MSPS is the format rate —
/// used SILENTLY, not a guess that needs a warning. An explicit `<n>msps`
/// filename hint still wins if the user renamed a file to pin something else.
fn probe_lds(path: &Path, r: &mut ProbeResult) {
    let msps = crate::msps::extract_msps(&path.to_string_lossy())
        .filter(|m| *m > 0.0)
        .unwrap_or(crate::lds::DEFAULT_MSPS);
    r.ok = true;
    r.bits_per_sample = 10; // the true source depth (packed into 5-byte groups)
    r.channels = 1;
    r.audio_offset = 0;
    r.real_rate_hz = msps * 1_000_000.0;
    r.is_rf = true;
    // The /1000-convention header equivalent (40 MSPS → 40000 Hz), so the GUI
    // rate label and the SoX stream rate match the FLAC pipeline.
    r.header_sample_rate = (msps * 1000.0) as u64;
    let (total, trailing) = crate::lds::total_samples(r.file_size);
    r.total_samples = total;
    r.total_samples_known = true;
    if trailing > 0 {
        add_warning(
            r,
            &format!(
                "packed .lds file size is not a multiple of 5: dropping {trailing} trailing byte(s) that don't form a whole 4-sample group"
            ),
        );
    }
}

/// Native-FLAC probe entry: opens the file, locates the first audio frame,
/// and hands a metadata-only claxon reader to [`probe_flac_common`].
fn probe_flac(path: &Path, r: &mut ProbeResult, full: bool) {
    // Handle for the claxon metadata-only reader (moved into the reader).
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            r.error = format!("open failed: {e}");
            return;
        }
    };

    // Walk metadata block headers on a separate handle to find the audio
    // offset (claxon doesn't expose where its metadata-only reader stopped).
    let mut off_file = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            r.error = format!("open failed: {e}");
            return;
        }
    };
    let audio_offset = match find_audio_offset(&mut off_file) {
        Ok(o) => o,
        Err(e) => {
            r.error = e;
            return;
        }
    };

    // metadata_only + read_vorbis_comment => claxon parses the metadata blocks
    // (STREAMINFO + Vorbis comment) and stops before any audio frame. Reading
    // the comment here lets us pull the RF tags from this same reader instead
    // of opening and re-parsing the file a second time.
    let opts = FlacReaderOptions {
        metadata_only: true,
        read_vorbis_comment: true,
    };
    let reader = match FlacReader::new_ext(file, opts) {
        Ok(rd) => rd,
        Err(e) => {
            r.error = format!("not a valid FLAC stream: {e}");
            return;
        }
    };
    probe_flac_common(path, r, reader, audio_offset, Some(off_file), None, full);
}

/// Ogg FLAC probe entry (`.ldf` / `.oga`): parses the Ogg mapping header +
/// metadata packets, presents them to claxon as a native metadata chain, and
/// reads the EXACT length from the last Ogg page's granule position.
fn probe_ogg_flac(path: &Path, r: &mut ProbeResult) {
    let hdr = match ogg::read_header(path) {
        Ok(h) => h,
        Err(e) => {
            r.error = e;
            return;
        }
    };
    let opts = FlacReaderOptions {
        metadata_only: true,
        read_vorbis_comment: true,
    };
    let reader = match FlacReader::new_ext(std::io::Cursor::new(hdr.native_bytes()), opts) {
        Ok(rd) => rd,
        Err(e) => {
            r.error = format!("not a valid Ogg FLAC stream: {e}");
            return;
        }
    };
    let granule = ogg::last_granule(path, &hdr);
    probe_flac_common(path, r, reader, hdr.audio_offset, None, granule, true);
}

/// The shared FLAC probe body: STREAMINFO + 36-bit wrap correction + RF
/// vorbis tags (see the module docs). Never reads audio frames unless the
/// header total is unknown — then the length comes from the last complete
/// frame ([`crate::flacseek::tail_total`], a few small reads), a companion
/// file, or as the last resort a walk over every frame header (native FLAC
/// only — `off_file` is `None` for Ogg FLAC, whose exact length comes from
/// the last page's granule position, `ogg_total`). `full` = false stops
/// before any of that (see [`probe_headers`]).
fn probe_flac_common<R: Read>(
    path: &Path,
    r: &mut ProbeResult,
    reader: FlacReader<R>,
    audio_offset: u64,
    mut off_file: Option<File>,
    ogg_total: Option<u64>,
    full: bool,
) {
    r.audio_offset = audio_offset;
    let file_size = r.file_size;

    let si = reader.streaminfo();
    r.ok = true;
    r.header_sample_rate = u64::from(si.sample_rate);
    r.bits_per_sample = si.bits_per_sample;
    r.channels = si.channels;

    // Read the custom RF Vorbis comment tags (RF_TOTAL_SAMPLES / RF_SAMPLE_RATE
    // / DURATION_SECONDS) that the MISRC/DdD pipeline writes inside the FLAC.
    // These are the capture tool's authoritative in-file record and beat every
    // other source. The tags are self-consistent by construction:
    //   RF_TOTAL_SAMPLES / RF_SAMPLE_RATE = DURATION_SECONDS
    //
    // The pipeline has used two tag schemas (both self-consistent:
    // RF_TOTAL_SAMPLES / RF_SAMPLE_RATE = DURATION_SECONDS — in BOTH schemas
    // the tag pair is (count at the tag's rate, the tag's rate)):
    //  - EARLY: RF_SAMPLE_RATE holds the /1000 kHz header value (20000), and
    //    RF_TOTAL_SAMPLES is a count at that rate — the on-disk count / 1000.
    //    (A 4403.98 s capture at 20 MSPS holds ~88e9 samples on disk; the tag
    //    says 88,079,600.) On-disk = tag × 1000.
    //  - LATER (current MISRC-GUI writer, gui_record_finalize_flac_metadata):
    //    RF_SAMPLE_RATE holds the real Hz value (20000000, with
    //    RF_SAMPLE_RATE_KHZ carrying the /1000 value) and RF_TOTAL_SAMPLES is
    //    the true on-disk count (the writer's `total_samples` is the raw
    //    encoder count: duration = total/(rate_hz*1000); STREAMINFO is patched
    //    to the /1000 kHz-domain count). Used as-is.
    //
    // Everything downstream (the GUI duration, `fc_plan`, and SoX's `trim Ns`,
    // which counts ACTUAL on-disk samples) works in on-disk units, so
    // early-schema tag values must be rescaled by 1000 — otherwise cuts
    // planned from them land 1000× short. Schema detection: an RF_SAMPLE_RATE
    // below 1 MHz cannot be a real RF rate, so it is the /1000 kHz value.
    let rf_tags = crate::vorbis::rf_tags_from_reader(&reader);

    let msps_hint = crate::msps::extract_msps(&path.to_string_lossy());
    let (mut real_rate, is_rf) = resolve_real_rate(r.header_sample_rate, msps_hint);
    // Conversion applied to the RF_TOTAL_SAMPLES tag to get the on-disk count.
    let mut vorbis_scale: u64 = 1;
    // The schema logic only applies to RF files: a standard-audio-rate header
    // (44.1k/48k/…) is NOT a /1000 kHz value, so RF_SAMPLE_RATE=48000 on a cut
    // of a 48 kHz source (the cut-tag rewrite writes real-Hz tags on non-RF
    // files, later schema) must not be re-scaled ×1000 — that would corrupt
    // the sample count 1000× and wrongly flip the file to RF. Genuine RF
    // captures never carry an audio-rate header (20/40 kHz are not in
    // AUDIO_RATES), so gating on the header classification is safe.
    if is_rf {
        if let Some(tag_sr) = rf_tags.sample_rate {
            if tag_sr > 0 {
                if tag_sr < 1_000_000 {
                    // Early schema: RF_TOTAL_SAMPLES is a count at the kHz
                    // header rate (on-disk / 1000).
                    vorbis_scale = 1000;
                    real_rate = tag_sr as f64 * 1000.0;
                } else {
                    // Later schema: RF_TOTAL_SAMPLES is already the on-disk
                    // count (the MISRC-GUI writer stores the raw encoder
                    // count and patches STREAMINFO to the kHz domain).
                    real_rate = tag_sr as f64;
                }
                r.rate_from_vorbis = true;
            }
        }
    }
    r.real_rate_hz = real_rate;
    r.is_rf = is_rf;

    let declared = si.samples.unwrap_or(0);
    let known = si.samples.is_some();
    r.declared_total_samples = declared;
    r.total_samples = declared;
    r.total_samples_known = known;

    // Ogg FLAC: the last page's granule position IS the exact on-disk sample
    // count (64-bit: no 36-bit wrap; correct for unfinalised ffmpeg-piped
    // `.ldf` whose STREAMINFO total is 0). It describes the audio physically
    // present in this file, so it outranks the header and the RF tags.
    if let Some(g) = ogg_total {
        r.total_samples = g;
        r.total_samples_known = true;
        r.total_samples_from_ogg = true;
        if declared != 0 && declared != g {
            add_warning(
                r,
                &format!(
                    "Ogg FLAC STREAMINFO declares {declared} samples but the stream holds {g} (from the last Ogg page); using {g}"
                ),
            );
        }
        if is_rf {
            if let Some(ts) = rf_tags.total_samples {
                let tag_total = ts.saturating_mul(vorbis_scale);
                let tol = u64::from(si.max_block_size.max(1)) * 2;
                if ts > 0 && tag_total.abs_diff(g) > tol {
                    add_warning(
                        r,
                        &format!(
                            "vorbis RF_TOTAL_SAMPLES ({tag_total}) disagrees with the Ogg stream length ({g}); using the stream length"
                        ),
                    );
                }
            }
        }
        return;
    }

    // --- Total sample count resolution (priority order) ---
    // 1. Vorbis `RF_TOTAL_SAMPLES` tag — authoritative, in-file, exact (RF
    //    files only). The tag schema is RF-only: on a non-RF audio file the
    //    tags are our own cut-rewrite's real-Hz records (same count the
    //    header already carries), and the payload sanity checks would
    //    falsely trip on verbatim content, where FLAC's per-frame overhead
    //    makes the payload slightly LARGER than the raw sample size.
    // 2. STREAMINFO header (+ 36-bit wrap correction) — finalized files.
    // 3. Companion .log/.wav — unfinalized files with a sibling.
    // 4. Frame-header scan — unfinalized files with no sibling (slow).
    // Raw tag values converted to the on-disk count (×1000 for the early
    // /1000 schema; the later schema's tag is already the on-disk count).
    let audio_bytes = if file_size > audio_offset {
        file_size - audio_offset
    } else {
        0
    };
    // Uncompressed-payload estimate per sample uses the exact bit depth
    // (12-bit = 1.5 bytes/sample — integer division would round to 1 and
    // falsely trip the "too small" rescale for every 12-bit capture).
    let bits_per_sample_all = u128::from(si.channels) * u128::from(si.bits_per_sample);
    let mut vorbis_total: Option<u64> = None;
    if is_rf {
        if let Some(ts) = rf_tags.total_samples {
            if ts > 0 {
                vorbis_total = Some(ts.saturating_mul(vorbis_scale));
            }
        }
        // Sanity 1: the tags' own math is RF_TOTAL_SAMPLES / RF_SAMPLE_RATE =
        // DURATION_SECONDS (both raw, so the check is schema-independent).
        // Verify they agree; warn if not, but still trust the integer total.
        if let (Some(ts), Some(tag_sr), Some(dur)) =
            (rf_tags.total_samples, rf_tags.sample_rate, rf_tags.duration_seconds)
        {
            if tag_sr > 0 && ts > 0 {
                let implied = ts as f64 / tag_sr as f64;
                if (implied - dur).abs() > 1.0 {
                    add_warning(
                        r,
                        &format!(
                            "vorbis RF_TOTAL_SAMPLES={} / RF_SAMPLE_RATE={} = {:.3}s but DURATION_SECONDS={}; mismatch",
                            ts, tag_sr, implied, dur
                        ),
                    );
                }
            }
        }
    }
    // Sanity 2: cross-check the (scaled) total against the compressed payload.
    // FLAC never expands the data, so total * bytes_per_sample must be >= the
    // audio payload size. A total that fails this by ~1000× means the tag was
    // in /1000 units despite the schema detection — rescale and warn. A total
    // that fails it outright is unusable — drop it and fall through to the
    // header / companion / scan sources.
    if let Some(ts) = vorbis_total {
        if audio_bytes > 0 && bits_per_sample_all > 0 {
            let uncompressed = (ts as u128) * bits_per_sample_all / 8;
            if uncompressed < audio_bytes as u128 {
                // FLAC's per-frame overhead (frame/subframe headers, byte-
                // alignment pad, CRC-16) can push the payload a fraction of a
                // percent PAST the raw sample size for verbatim content
                // (e.g. a 12-bit capture: 40M samples = 60.0 MB raw but a
                // 60.1 MB payload). That is NOT a /1000-unit tag — a genuine
                // /1000-unit count lands ~970× under the payload for RF noise
                // (~97% compression). Only rescale when the unscaled raw
                // estimate is far (100×) below the payload; a payload within
                // the framing-overhead margin of the raw estimate means the
                // tag count is the true on-disk count and stands unchanged.
                if uncompressed * 100 < audio_bytes as u128
                    && uncompressed * 1000 >= audio_bytes as u128
                {
                    add_warning(
                        r,
                        &format!(
                            "vorbis RF_TOTAL_SAMPLES ({}) too small for the {}-byte audio payload; interpreting it as a /1000-unit count (×1000)",
                            ts, audio_bytes
                        ),
                    );
                    vorbis_total = Some(ts.saturating_mul(1000));
                } else if uncompressed * 1000 < audio_bytes as u128 {
                    add_warning(
                        r,
                        &format!(
                            "vorbis RF_TOTAL_SAMPLES ({}) inconsistent with the {}-byte audio payload; ignoring the tag",
                            ts, audio_bytes
                        ),
                    );
                    vorbis_total = None;
                }
                // else: payload within the framing-overhead margin of the raw
                // estimate — the tag count is trusted as-is (self-consistent
                // file; rescaling it here would inflate the duration 1000×).
            }
        }
    }

    if let Some(ts) = vorbis_total {
        // `ts` is now the actual on-disk sample count at `real_rate_hz` (the
        // schema scaling above converted early /1000-unit tags). Duration =
        // ts / real_rate_hz, matching DURATION_SECONDS.
        r.total_samples = ts;
        r.total_samples_known = true;
        r.total_samples_from_vorbis = true;
    } else if known && audio_offset > 0 && file_size > audio_offset {
        // Over-declaration sanity (mirror of the wrap check): a header total
        // whose uncompressed size is >1000× the audio payload implies <0.1%
        // compression — impossible for RF content (noise sits at ~97%), so
        // the header lies (trimmed/piped writer that never seeked back).
        // Warn so a later "audio shorter than expected" cut failure is
        // explainable; the count itself stays as declared (a full frame scan
        // just to confirm is not worth the I/O at probe time).
        let hdr_bytes = u64::from(si.channels) * u64::from(si.bits_per_sample / 8);
        if hdr_bytes > 0 {
            let uncompressed = (declared as u128) * (hdr_bytes as u128);
            if uncompressed > (audio_bytes as u128) * 1000 {
                add_warning(
                    r,
                    &format!(
                        "STREAMINFO declares {} samples but the {}-byte audio payload is >1000× too small for that — the header total is suspect (trimmed/piped capture); cuts near the end may fail",
                        declared, audio_bytes
                    ),
                );
            }
        }
        let (trustworthy, corrected) = check_total_samples(
            declared,
            audio_bytes,
            si.min_block_size,
            si.max_block_size,
            si.min_frame_size,
            si.max_frame_size,
            si.channels,
            si.bits_per_sample,
        );
        if !trustworthy {
            if let Some(c) = corrected {
                // Precise recovery from frame-size bounds.
                r.total_samples_wraps = ((c - declared) / FLAC_TOTAL_SAMPLES_FIELD_MOD) as u32;
                r.total_samples = c;
            } else {
                // Frame-size stats missing or ambiguous: fall back to the
                // smallest wrap count k>=1 for which the true sample count is
                // at least the uncompressed audio payload (FLAC never expands
                // the data; RF noise compresses poorly, so the smallest k is
                // the right estimate).
                let bytes_per_sample = u64::from(si.channels) * (u64::from(si.bits_per_sample) / 8);
                if bytes_per_sample > 0 {
                    let lower = (audio_bytes + bytes_per_sample - 1) / bytes_per_sample; // ceil
                    let mut k = 1u64;
                    while k <= 4096 {
                        let cand = declared + k * FLAC_TOTAL_SAMPLES_FIELD_MOD;
                        if cand >= lower {
                            r.total_samples = cand;
                            r.total_samples_wraps = k as u32;
                            r.total_samples_estimated = true;
                            break;
                        }
                        k += 1;
                    }
                }
            }
        }
    } else if !known && full {
        // SANITY CHECK: STREAMINFO total_samples is 0/unknown ONLY when the
        // encoder could not seek back to finalize the header (a piped/streamed
        // or interrupted capture). We must NOT guess the count from the file
        // size (FLAC compression varies too much — a 70 GB file can be 58 min
        // or 1h42 depending on content).
        //
        // 1. The last complete frame. Every frame header carries its own
        //    position, so the stream length is the last frame's position plus
        //    its block size — found by bisecting the file (a few dozen small
        //    reads on a 100 GB capture, where walking every header reads the
        //    whole file). Exact, and it stops at the last frame a decoder can
        //    actually read: an interrupted capture's trailing partial frame is
        //    not counted, so a cut "to the end" does not run past the audio.
        let mut tail_failed: Option<String> = None;
        if off_file.is_some() && audio_offset > 0 && audio_bytes > 0 {
            match crate::flacseek::tail_total(path) {
                Ok(total) if total > 0 => {
                    r.total_samples = total;
                    r.total_samples_known = true;
                    r.total_samples_scanned = true;
                }
                Ok(_) => {}
                Err(e) => tail_failed = Some(e),
            }
        }

        // 2. A companion file that shares the capture base name — a sibling
        //    .log with an explicit `duration=Ns` line, or a sibling .wav
        //    header. Only when the frames could not be read: the companion's
        //    duration is rounded (a log's 0.01 s is 200,000 samples at
        //    20 MSPS), the frame count is not. Verified on Tape_12: the misrc
        //    log says duration=6120.27s, the frames hold 6120.77s.
        if !r.total_samples_known {
            if let Some(secs) = crate::companions::companion_duration(path) {
                if secs > 0.0 {
                    r.total_samples = (secs * r.real_rate_hz).round() as u64;
                    r.total_samples_known = true;
                    r.total_samples_from_companion = true;
                }
            }
        }

        // 3. Last resort: walk the FLAC frame headers and sum every frame's
        //    block size (reads the whole file). Only reached when the frame
        //    lookup failed AND no companion exists.
        if let (false, true, true, Some(scan_file)) = (
            r.total_samples_known,
            audio_offset > 0,
            file_size > audio_offset,
            off_file.as_mut(),
        ) {
            if let Some(e) = &tail_failed {
                add_warning(
                    r,
                    &format!("frame lookup failed ({e}); counting every frame header instead"),
                );
            }
            match count_samples_by_scanning(scan_file, audio_offset, si.min_frame_size) {
                Ok(scanned) if scanned > 0 => {
                    // FLAC barely expands the data (verbatim frames add a
                    // fraction of a percent of framing), so the uncompressed
                    // size of the scanned samples must be about >= the
                    // compressed payload. If it is well short, the scan is
                    // suspect (corrupt stream / misalignment) — flag it but
                    // still report the scanned count, which comes from
                    // validated frame headers. Exact bit depth: integer
                    // `bps / 8` counted 12-bit as 1 byte/sample (really 1.5)
                    // and warned on every healthy 12-bit capture.
                    let uncompressed = u128::from(scanned) * bits_per_sample_all / 8;
                    if bits_per_sample_all > 0
                        && uncompressed + uncompressed / 50 < u128::from(audio_bytes)
                    {
                        add_warning(
                            r,
                            &format!(
                                "scanned {} samples = {} uncompressed bytes < audio payload {} bytes; scan may be misaligned",
                                scanned, uncompressed, audio_bytes
                            ),
                        );
                    }
                    r.total_samples = scanned;
                    r.total_samples_known = true;
                    r.total_samples_scanned = true;
                }
                Ok(_) => {
                    // No frames found — leave known=false; the GUI shows unknown.
                }
                Err(e) => {
                    add_warning(r, &format!("frame scan failed: {e}"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_reported_not_panicked() {
        let r = probe(Path::new("/nonexistent/nope.flac"));
        assert!(!r.ok);
        // The first failure is the stat() in the dispatcher (before sniffing
        // or opening the file).
        assert!(r.error.contains("stat failed"), "got: {}", r.error);
    }

    #[test]
    fn check_trusts_short_file_no_wrap() {
        // 1 min @ 20 MSPS, 8-bit mono: 1.2e9 samples, ~1.2 GB uncompressed.
        // Compressed payload (1.0 GB) fits the declared count → trustworthy.
        let (trust, corrected) = check_total_samples(
            1_200_000_000,
            1_000_000_000,
            65535,
            65535,
            Some(64_000),
            Some(70_000),
            1,
            8,
        );
        assert!(trust);
        assert_eq!(corrected, None);
    }

    #[test]
    fn check_detects_wrap_and_recovers_precisely() {
        // Tape_15-like: declared = 49.5e9 (wrapped), true = 118.2e9 (one wrap),
        // audio payload ~115 GB. Frame sizes chosen so the [lower, upper] range
        // contains exactly the k=1 candidate.
        let declared: u64 = 49_528_274_364;
        let audio_bytes: u64 = 115_000_000_000;
        // blocksize 65535; min_frame 60000, max_frame 74000:
        //   lower = 115e9 / 74000 * 65535 ≈ 101.8e9
        //   upper = 115e9 / 60000 * 65535 ≈ 125.6e9
        //   k=1 cand = 118.247e9  -> inside  ✓
        //   k=2 cand = 186.967e9  -> > upper ✗
        let (trust, corrected) = check_total_samples(
            declared,
            audio_bytes,
            65535,
            65535,
            Some(60_000),
            Some(74_000),
            1,
            8,
        );
        assert!(!trust);
        let c = corrected.expect("expected a unique recovery");
        assert_eq!(c - declared, FLAC_TOTAL_SAMPLES_FIELD_MOD);
        assert_eq!(c, 118_247_751_100);
    }

    use std::io::Write;

    fn crc8(bytes: &[u8]) -> u8 {
        let mut c = 0u8;
        for &b in bytes {
            c = CRC8_TABLE[(c ^ b) as usize];
        }
        c
    }

    /// Fixed-blocksize (192-sample) frame header, frame number 0..=127.
    fn fixed_frame_header(frame_no: u8) -> Vec<u8> {
        assert!(frame_no < 128, "single-byte UTF-8-coded number only");
        // sync FF F8 | blocksize code 0001 (=192), rate code 0000 | mono, bps
        // from STREAMINFO, reserved 0 | frame number | CRC-8.
        let mut h = vec![0xFF, 0xF8, 0x10, 0x00, frame_no];
        let c = crc8(&h);
        h.push(c);
        h
    }

    /// Variable-blocksize frame header with an 8-bit blocksize field (192
    /// samples) and a two-byte UTF-8-coded starting sample number (< 2048).
    fn variable_frame_header(sample_no: u16) -> Vec<u8> {
        assert!((128..2048).contains(&sample_no));
        let b0 = 0xC0 | ((sample_no >> 6) as u8 & 0x1F);
        let b1 = 0x80 | (sample_no as u8 & 0x3F);
        // sync FF F9 | blocksize code 0110 (8-bit follows), rate code 0000 |
        // mono, bps from STREAMINFO | number | bs-1 | CRC-8.
        let mut h = vec![0xFF, 0xF9, 0x60, 0x00, b0, b1, 191];
        let c = crc8(&h);
        h.push(c);
        h
    }

    fn write_temp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(name);
        let mut f = File::create(&p).unwrap();
        f.write_all(bytes).unwrap();
        p
    }

    #[test]
    fn scan_counts_sequential_fixed_frames() {
        // Two valid, CRC-checked, sequential fixed-blocksize frames with junk
        // between and after them → exactly 2 × 192 samples.
        let mut data = Vec::new();
        data.extend_from_slice(&fixed_frame_header(0));
        data.extend_from_slice(&[0x00; 37]); // frame "body" junk (no FF sync)
        data.extend_from_slice(&fixed_frame_header(1));
        data.extend_from_slice(&[0x00; 100]);
        let p = write_temp("fc_test_scan_fixed.bin", &data);
        let mut f = File::open(&p).unwrap();
        let n = count_samples_by_scanning(&mut f, 0, None).unwrap();
        assert_eq!(n, 384);
    }

    #[test]
    fn scan_rejects_nonsequential_false_sync() {
        // A CRC-valid header with the WRONG frame number (5 instead of the
        // expected 1) must be rejected by the sequential cross-check.
        let mut data = Vec::new();
        data.extend_from_slice(&fixed_frame_header(0));
        data.extend_from_slice(&[0x00; 20]);
        data.extend_from_slice(&fixed_frame_header(5)); // out of sequence
        data.extend_from_slice(&[0x00; 20]);
        let p = write_temp("fc_test_scan_seq.bin", &data);
        let mut f = File::open(&p).unwrap();
        let n = count_samples_by_scanning(&mut f, 0, None).unwrap();
        assert_eq!(n, 192); // only frame 0 counted
    }

    #[test]
    fn scan_survives_chunk_boundary_via_carry() {
        // Place a frame pair straddling the 8 MiB chunk boundary so the second
        // header is split across reads and must survive in the carried tail.
        const CHUNK: usize = 8 << 20;
        let h0 = fixed_frame_header(0);
        let h1 = fixed_frame_header(1);
        let mut data = vec![0u8; CHUNK - h0.len() - 3];
        let mut full = Vec::new();
        full.extend_from_slice(&h0); // frame 0 near the start
        full.append(&mut data);
        full.extend_from_slice(&h1); // frame 1 straddles the boundary
        full.extend_from_slice(&[0u8; 64]);
        // sanity: header 1 starts 3 bytes before the chunk boundary
        assert!(CHUNK - 3 < full.len());
        let p = write_temp("fc_test_scan_boundary.bin", &full);
        let mut f = File::open(&p).unwrap();
        let n = count_samples_by_scanning(&mut f, 0, None).unwrap();
        assert_eq!(n, 384);
    }

    #[test]
    fn scan_midstream_seed_counts_only_observed_samples() {
        // A "mid-stream" variable-blocksize file: 8.5 MiB of zeros (so the
        // strict seed relaxes after the first 8 MiB chunk), then two frames
        // whose first sample number is 1000. The returned count must be the
        // OBSERVED samples (2 × 192 = 384), not seed + observed (1384), which
        // is what the pre-fix code returned.
        let mut data = vec![0u8; (8 << 20) + (512 * 1024)];
        let f1 = variable_frame_header(1000);
        let f2 = variable_frame_header(1192); // 1000 + 192, sequential
        let at = data.len() - 200;
        data.splice(at..at + f1.len(), f1.iter().copied());
        let at2 = at + f1.len() + 10;
        data.splice(at2..at2 + f2.len(), f2.iter().copied());
        let p = write_temp("fc_test_scan_midstream.bin", &data);
        let mut f = File::open(&p).unwrap();
        let n = count_samples_by_scanning(&mut f, 0, None).unwrap();
        assert_eq!(n, 384, "count must exclude the 1000-sample seed offset");
    }

    #[test]
    fn scan_min_frame_skip_overshoot_is_preserved() {
        // With min_frame_size set, the skip after an accepted frame can jump
        // past the end of the buffered window; the overshoot must be applied
        // to the NEXT chunk (via seek), not dropped. Frame 1 sits exactly one
        // min-frame stride after frame 0, straddling the chunk boundary.
        const CHUNK: usize = 8 << 20;
        let h0 = fixed_frame_header(0);
        let h1 = fixed_frame_header(1);
        let min_frame: u32 = (CHUNK + 50) as u32; // forces overshoot past chunk 1
        let mut full = vec![0u8; CHUNK + 50 + h1.len() + 32];
        full[..h0.len()].copy_from_slice(&h0);
        let at = CHUNK + 50;
        full[at..at + h1.len()].copy_from_slice(&h1);
        let p = write_temp("fc_test_scan_overshoot.bin", &full);
        let mut f = File::open(&p).unwrap();
        let n = count_samples_by_scanning(&mut f, 0, Some(min_frame)).unwrap();
        assert_eq!(n, 384);
    }

    /// Build a metadata-only FLAC: STREAMINFO (20 kHz, mono, 8-bit) + a
    /// Vorbis comment block carrying the given tags. No audio frames — the
    /// probe never needs them.
    fn make_flac_with_tags(sample_rate: u32, total: u64, tags: &[(&str, &str)]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"fLaC");
        // STREAMINFO (type 0, not last, 34 bytes)
        v.extend_from_slice(&[0x00, 0x00, 0x00, 34]);
        v.extend_from_slice(&4096u16.to_be_bytes()); // min block
        v.extend_from_slice(&4096u16.to_be_bytes()); // max block
        v.extend_from_slice(&[0, 0, 0]); // min frame (unknown)
        v.extend_from_slice(&[0, 0, 0]); // max frame (unknown)
        // 64 bits: rate(20) | channels-1(3) | bps-1(5) | total(36)
        let packed: u64 = ((sample_rate as u64) << 44) | (0u64 << 41) | (7u64 << 36) | (total & 0xF_FFFF_FFFF);
        v.extend_from_slice(&packed.to_be_bytes());
        v.extend_from_slice(&[0u8; 16]); // md5
        // VORBIS_COMMENT (type 4, last)
        let mut body = Vec::new();
        let vendor = b"fc-test";
        body.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        body.extend_from_slice(vendor);
        body.extend_from_slice(&(tags.len() as u32).to_le_bytes());
        for (k, val) in tags {
            let entry = format!("{k}={val}");
            body.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            body.extend_from_slice(entry.as_bytes());
        }
        v.push(0x84);
        let len = body.len() as u32;
        v.extend_from_slice(&len.to_be_bytes()[1..4]);
        v.extend_from_slice(&body);
        v
    }

    #[test]
    fn vorbis_early_schema_khz_units_are_rescaled_to_on_disk() {
        // Early schema: RF_SAMPLE_RATE is the /1000 kHz header value, so
        // RF_TOTAL_SAMPLES is a /1000-unit count. The probe must rescale both
        // to on-disk units, or every cut planned from them is 1000× short.
        let flac = make_flac_with_tags(
            20_000,
            12_345, // bogus header total; the vorbis tag must beat it
            &[
                ("RF_TOTAL_SAMPLES", "88079600"),
                ("RF_SAMPLE_RATE", "20000"),
                ("DURATION_SECONDS", "4403.980000"),
            ],
        );
        let p = write_temp("fc_test_vorbis_early.flac", &flac);
        let r = probe(&p);
        assert!(r.ok, "{}", r.error);
        assert!(r.total_samples_from_vorbis);
        assert!(r.rate_from_vorbis);
        assert!(r.is_rf);
        // Real rate: 20000 kHz-value × 1000 = 20 MSPS.
        assert!((r.real_rate_hz - 20_000_000.0).abs() < 1e-6);
        // Total: 88,079,600 × 1000 on-disk samples.
        assert_eq!(r.total_samples, 88_079_600_000);
        // And the implied duration still matches DURATION_SECONDS.
        let dur = r.total_samples as f64 / r.real_rate_hz;
        assert!((dur - 4403.98).abs() < 1e-6);
    }

    #[test]
    fn vorbis_later_schema_real_hz_used_as_is() {
        let flac = make_flac_with_tags(
            20_000,
            12_345,
            &[
                ("RF_TOTAL_SAMPLES", "88079600000"),
                ("RF_SAMPLE_RATE", "20000000"),
                ("DURATION_SECONDS", "4403.980000"),
            ],
        );
        let p = write_temp("fc_test_vorbis_later.flac", &flac);
        let r = probe(&p);
        assert!(r.ok, "{}", r.error);
        assert!(r.total_samples_from_vorbis);
        assert!((r.real_rate_hz - 20_000_000.0).abs() < 1e-6);
        assert_eq!(r.total_samples, 88_079_600_000);
    }

    #[test]
    fn vorbis_later_schema_tag_stands_on_verbatim_12bit_payload() {
        // A true 12-bit RF capture whose verbatim payload sits a fraction of
        // a percent ABOVE the raw sample size (per-frame overhead: frame +
        // subframe headers, byte-alignment pad, CRC-16 — exactly what the
        // in-tree enc12 writer emits for predictor-defeating content). The
        // old Sanity-2 check tripped on `uncompressed < audio_bytes` alone
        // and falsely rescaled the tag ×1000 (40M → 40B: a phantom 33:20
        // duration that broke every cut plan). A genuine /1000-unit tag
        // lands ~970× under the payload for RF noise; 0.25% over must keep
        // the tag count as the on-disk count.
        let mut v = Vec::new();
        v.extend_from_slice(b"fLaC");
        v.extend_from_slice(&[0x00, 0x00, 0x00, 34]);
        v.extend_from_slice(&4096u16.to_be_bytes());
        v.extend_from_slice(&4096u16.to_be_bytes());
        v.extend_from_slice(&[0, 0, 0]);
        v.extend_from_slice(&[0, 0, 0]);
        // rate 20000 (kHz domain), mono, bps-1 = 11 (12-bit); STREAMINFO
        // total = 40_000 = the /1000 kHz-domain count the MISRC writer leaves
        // (the tag is the authoritative 1:1 on-disk count).
        let packed: u64 = (20_000u64 << 44) | (11u64 << 36) | 40_000;
        v.extend_from_slice(&packed.to_be_bytes());
        v.extend_from_slice(&[0u8; 16]);
        let tags = [
            ("RF_TOTAL_SAMPLES", "400000"),
            ("RF_SAMPLE_RATE", "20000000"),
            ("RF_SAMPLE_RATE_KHZ", "20000"),
        ];
        let mut body = Vec::new();
        let vendor = b"fc-test";
        body.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        body.extend_from_slice(vendor);
        body.extend_from_slice(&(tags.len() as u32).to_le_bytes());
        for (k, val) in tags {
            let entry = format!("{k}={val}");
            body.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            body.extend_from_slice(entry.as_bytes());
        }
        v.push(0x84); // VORBIS_COMMENT, last metadata block
        let len = body.len() as u32;
        v.extend_from_slice(&len.to_be_bytes()[1..4]);
        v.extend_from_slice(&body);
        // "Audio" payload: 400,000 12-bit samples = 600,000 B raw; the
        // verbatim payload sits ~0.25% over (mirroring the real 40M-sample
        // fixture: 60,000,000 raw → 60,124,782 B payload). Only the byte
        // COUNT matters to the probe (metadata-only read; the total is
        // known so no frame scan runs).
        v.extend(std::iter::repeat(0u8).take(601_500));
        let p = write_temp("fc_test_vorbis_verbatim12.flac", &v);
        let r = probe(&p);
        assert!(r.ok, "{}", r.error);
        assert!(r.is_rf);
        assert!(r.total_samples_from_vorbis);
        assert!((r.real_rate_hz - 20_000_000.0).abs() < 1e-6);
        assert_eq!(
            r.total_samples, 400_000,
            "verbatim framing overhead must not rescale the tag ×1000"
        );
        assert!(r.warnings.is_empty(), "no false rescale warning: {}", r.warnings);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn no_vorbis_tags_header_rate_x1000_rule_applies() {
        let flac = make_flac_with_tags(20_000, 200_000_000, &[]);
        let p = write_temp("fc_test_vorbis_none.flac", &flac);
        let r = probe(&p);
        assert!(r.ok, "{}", r.error);
        assert!(!r.total_samples_from_vorbis);
        assert!(!r.rate_from_vorbis);
        assert!(r.is_rf);
        assert!((r.real_rate_hz - 20_000_000.0).abs() < 1e-6);
        assert_eq!(r.total_samples, 200_000_000);
    }

    #[test]
    fn check_does_not_flag_a_wrap_on_12bit_verbatim_without_frame_sizes() {
        // 200_000 mono 12-bit samples stored verbatim = 300_000 B raw plus
        // per-frame overhead (~0.4%). With no frame-size stats the fallback
        // bound must use 1.5 B/sample; the old integer `bps/8` = 1 B/sample
        // bound (275_536 B) wrongly declared a 2^36 wrap.
        let (trust, corrected) =
            check_total_samples(200_000, 301_500, 4096, 4096, None, None, 1, 12);
        assert!(trust, "healthy 12-bit file must not be treated as wrapped");
        assert_eq!(corrected, None);
    }

    #[test]
    fn check_wrap_without_frame_sizes_returns_none_for_fallback() {
        // Frame-size stats unknown: precise recovery impossible → (false, None),
        // and the caller's fallback must supply the smallest plausible k.
        let declared: u64 = 49_528_274_364;
        let audio_bytes: u64 = 115_000_000_000;
        let (trust, corrected) =
            check_total_samples(declared, audio_bytes, 65535, 65535, None, None, 1, 8);
        assert!(!trust);
        assert_eq!(corrected, None);
    }

    // --- WAV / raw PCM / sniffing --------------------------------------

    /// Synthesize a PCM WAV: RIFF/WAVE + fmt (PCM) + data with `n_samples`
    /// frames. `data_len_override` simulates streaming writers (0/0xFFFFFFFF).
    fn make_wav(rate: u32, bits: u16, channels: u16, frames: usize) -> Vec<u8> {
        let frame_bytes = (bits / 8) as usize * channels as usize;
        let data_bytes = frames * frame_bytes;
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&((4 + 8 + 16 + 8 + data_bytes) as u32).to_le_bytes());
        v.extend_from_slice(b"WAVE");
        // fmt chunk (16 bytes, PCM)
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes()); // PCM
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&(rate * channels as u32 * (bits / 8) as u32).to_le_bytes());
        v.extend_from_slice(&((channels * (bits / 8)) as u16).to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());
        // data chunk
        v.extend_from_slice(b"data");
        v.extend_from_slice(&((frames * channels as usize * (bits / 8) as usize) as u32).to_le_bytes());
        v.extend(std::iter::repeat(0u8).take(frames * channels as usize * (bits / 8) as usize));
        v
    }

    #[test]
    fn wav_probe_48k_stereo_16bit() {
        let wav = make_wav(48_000, 16, 2, 1000);
        let p = write_temp("fc_test_wav_audio.wav", &wav);
        let r = probe(&p);
        assert!(r.ok, "{}", r.error);
        assert_eq!(r.format, InputFormat::Wav);
        assert_eq!(r.header_sample_rate, 48_000);
        assert_eq!(r.bits_per_sample, 16);
        assert_eq!(r.channels, 2);
        assert_eq!(r.total_samples, 1000);
        assert!(r.total_samples_known);
        assert!(!r.is_rf);
        assert_eq!(r.real_rate_hz, 48_000.0);
        assert!(r.audio_offset > 0); // points at the data chunk
    }

    #[test]
    fn wav_real_rate_rf_header_detected() {
        // cxadc wav writers that store the true MHz rate: is_rf, real rate
        // kept, warning added (SoX pins the input to the /1000 convention).
        let p = write_temp(
            "fc_test_wav_rf.wav",
            &make_wav(28_600_000, 8, 1, 1000),
        );
        let r = probe(&p);
        assert!(r.ok, "{}", r.error);
        assert!(r.is_rf);
        assert_eq!(r.real_rate_hz, 28_600_000.0);
        assert_eq!(r.bits_per_sample, 8);
        assert!(r.warnings.contains("/1000"), "got: {}", r.warnings);
    }

    #[test]
    fn rf64_and_bw64_wavs_probe_with_their_ds64_length() {
        // Long captures are saved as RF64 (or BW64): the real size is in the
        // ds64 chunk and the data chunk stores 0xFFFFFFFF. They used to be
        // refused as an "unsupported file type".
        for outer in [b"RF64", b"BW64"] {
            let mut wav = crate::wav::testwav::rf64_header(outer, 96_000, 24, 2, 6000);
            wav.extend_from_slice(&[0u8; 6000]);
            let p = crate::wav::testwav::temp_path(&format!(
                "fc_probe_{}",
                String::from_utf8_lossy(outer)
            ));
            std::fs::write(&p, &wav).unwrap();
            let r = probe(&p);
            let _ = std::fs::remove_file(&p);
            assert!(r.ok, "{}", r.error);
            assert_eq!(r.format, InputFormat::Wav);
            assert_eq!((r.header_sample_rate, r.bits_per_sample, r.channels), (96_000, 24, 2));
            assert_eq!(r.total_samples, 1000);
            assert!(r.total_samples_known);
            assert!(r.warnings.is_empty(), "got: {}", r.warnings);
        }
    }

    #[test]
    fn float_wav_is_refused_in_an_extensible_header_too() {
        // WAVE_FORMAT_EXTENSIBLE with the IEEE-float SubFormat used to pass
        // the probe (only the outer tag was checked) while a plain float
        // header was refused.
        let mut v = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        v.extend_from_slice(&40u32.to_le_bytes());
        v.extend_from_slice(&0xFFFEu16.to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&48_000u32.to_le_bytes());
        v.extend_from_slice(&(48_000u32 * 8).to_le_bytes());
        v.extend_from_slice(&8u16.to_le_bytes());
        v.extend_from_slice(&32u16.to_le_bytes());
        v.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        v.extend_from_slice(&32u16.to_le_bytes()); // valid bits
        v.extend_from_slice(&3u32.to_le_bytes()); // channel mask
        v.extend_from_slice(&3u16.to_le_bytes()); // SubFormat: IEEE float
        v.extend_from_slice(&[0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71]);
        v.extend_from_slice(b"data");
        v.extend_from_slice(&800u32.to_le_bytes());
        v.extend_from_slice(&[0u8; 800]);
        let p = write_temp("fc_test_wav_float_ext.wav", &v);
        let r = probe(&p);
        assert!(!r.ok);
        assert!(r.error.contains("not integer PCM"), "got: {}", r.error);
    }

    #[test]
    fn a_32_bit_wav_warns_that_flac_keeps_24_bits() {
        let p = write_temp("fc_test_wav_32.wav", &make_wav(48_000, 32, 2, 100));
        let r = probe(&p);
        assert!(r.ok, "{}", r.error);
        assert!(r.warnings.contains("24 bits"), "got: {}", r.warnings);
        let p = write_temp("fc_test_wav_24.wav", &make_wav(48_000, 24, 2, 100));
        assert!(probe(&p).warnings.is_empty());
    }

    #[test]
    fn wave64_probes_as_wav_whatever_the_extension() {
        for ext in ["w64", "wav", "dat"] {
            let mut wav = crate::wav::testwav::w64_header(48_000, 16, 2, 4000, 4000 + 24);
            wav.extend_from_slice(&[0u8; 4000]);
            let p = crate::wav::testwav::temp_path("fc_probe_w64").with_extension(ext);
            std::fs::write(&p, &wav).unwrap();
            let r = probe(&p);
            let _ = std::fs::remove_file(&p);
            assert!(r.ok, ".{ext}: {}", r.error);
            assert_eq!(r.format, InputFormat::Wav, ".{ext}");
            assert_eq!((r.header_sample_rate, r.bits_per_sample, r.channels), (48_000, 16, 2));
            assert_eq!(r.total_samples, 1000, ".{ext}");
            assert!(r.warnings.is_empty(), ".{ext}: {}", r.warnings);
        }
    }

    #[test]
    fn wav_with_an_unfinished_size_probes_to_the_end_of_the_file() {
        // 0 (never finalized) and 0xFFFFFFFF (piped): the audio is what
        // follows the header, and the probe says the header was not usable.
        for size in [0u32, u32::MAX] {
            let mut wav = crate::wav::testwav::riff_header(48_000, 16, 2, size);
            wav.extend_from_slice(&[0u8; 4000]);
            let p = crate::wav::testwav::temp_path(&format!("fc_probe_size_{size:x}"));
            std::fs::write(&p, &wav).unwrap();
            let r = probe(&p);
            let _ = std::fs::remove_file(&p);
            assert!(r.ok, "{}", r.error);
            assert_eq!(r.total_samples, 1000, "size {size:#x}");
            assert!(!r.warnings.is_empty(), "size {size:#x}: no warning");
        }
    }

    #[test]
    fn wav_past_4gib_probes_at_its_real_length_not_the_wrapped_one() {
        // 2^32 + 4,000,000 data bytes behind a header that says 4,000,000
        // (how SoX finishes such a file): 1,074,741,824 frames, not 1,000,000.
        let data_len: u64 = (1u64 << 32) + 4_000_000;
        let header = crate::wav::testwav::riff_header(48_000, 16, 2, 4_000_000);
        let p = crate::wav::testwav::temp_path("fc_probe_wrapped");
        crate::wav::testwav::write_sparse(&p, &header, header.len() as u64 + data_len, &[]);
        let r = probe(&p);
        let _ = std::fs::remove_file(&p);
        assert!(r.ok, "{}", r.error);
        assert_eq!(r.total_samples, data_len / 4);
        assert!(r.warnings.contains("wrapped past 4 GiB"), "got: {}", r.warnings);
    }

    #[test]
    fn raw_u8_with_msps_hint_probes_from_size() {
        // 40 000 bytes at 40 msps → exactly 40 000 u8 samples at 40 MHz real.
        let dir = std::env::temp_dir();
        let p = dir.join("fc_probe_8-bit_40msps.u8");
        std::fs::write(&p, vec![7u8; 40_000]).unwrap();
        let r = probe(&p);
        assert!(r.ok, "{}", r.error);
        assert_eq!(r.format, InputFormat::U8);
        assert_eq!(r.total_samples, 40_000);
        assert_eq!(r.real_rate_hz, 40_000_000.0);
        assert!(r.is_rf);
        assert_eq!(r.bits_per_sample, 8);
        assert_eq!(r.channels, 1);
        assert!(r.total_samples_known);
    }

    #[test]
    fn raw_without_rate_hint_is_a_hard_error() {
        // No header + no <n>msps hint → the rate is unknowable: hard error,
        // never a guess (a wrong rate silently corrupts every cut).
        let p = write_temp("fc_test_nohint.bin", &[0u8; 16]);
        let r = probe(&p);
        assert!(!r.ok);
        assert!(r.error.contains("msps"), "got: {}", r.error);
    }

    #[test]
    fn sniff_magic_beats_extension() {
        // An unknown extension carrying an fLaC marker must probe as FLAC.
        let flac = make_flac_with_tags(20_000, 200_000_000, &[]);
        let p = write_temp("fc_test_magic.xyz", &flac);
        let r = probe(&p);
        assert!(r.ok, "{}", r.error);
        assert_eq!(r.format, InputFormat::Flac);
        assert!((r.real_rate_hz - 20_000_000.0).abs() < 1e-6);
        assert_eq!(sniff_format(&p).unwrap(), InputFormat::Flac);
    }

    #[test]
    fn sniff_unknown_ext_without_magic_is_an_error() {
        let p = write_temp("fc_test_junk.unknownext", &[0u8; 64]);
        assert!(sniff_format(&p).is_err());
        let _ = std::fs::remove_file(&p);
    }

    // --- Ogg FLAC (.ldf) ------------------------------------------------

    #[test]
    fn ogg_flac_ldf_is_sniffed_by_content_and_probed_exactly() {
        // The real-world .ldf: Ogg-wrapped FLAC whose STREAMINFO total is 0
        // (piped ffmpeg). The probe must report the exact length from the
        // last page's granule, the /1000 RF rate, and 12-bit mono.
        let n = 300_000usize;
        let (p, _) = ogg::testutil::make_ogg_ldf("fc_probe_ogg_ldf", n, 40_000, 255, true, true);
        assert_eq!(sniff_format(&p).unwrap(), InputFormat::OggFlac);
        let r = probe(&p);
        assert!(r.ok, "{}", r.error);
        assert_eq!(r.format, InputFormat::OggFlac);
        assert_eq!(r.declared_total_samples, 0);
        assert_eq!(r.total_samples, n as u64);
        assert!(r.total_samples_known && r.total_samples_from_ogg);
        assert!(!r.total_samples_scanned && !r.total_samples_from_vorbis);
        assert_eq!(r.header_sample_rate, 40_000);
        assert!(r.is_rf);
        assert!((r.real_rate_hz - 40_000_000.0).abs() < 1e-6);
        assert_eq!(r.bits_per_sample, 12);
        assert_eq!(r.channels, 1);
        assert!(r.audio_offset > 0 && r.audio_offset < r.file_size);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn ogg_flac_extension_does_not_matter() {
        // .oga / .raw.oga / no extension: content wins over extension.
        let (p, _) = ogg::testutil::make_ogg_ldf("fc_probe_ogg_ext", 20_000, 20_000, 255, false, false);
        for ext in ["oga", "raw.oga", "ogg", "bin"] {
            let q = p.with_file_name(format!("fc_probe_ogg_ext.{ext}"));
            std::fs::copy(&p, &q).unwrap();
            assert_eq!(sniff_format(&q).unwrap(), InputFormat::OggFlac, "ext {ext}");
            let r = probe(&q);
            assert!(r.ok && r.total_samples == 20_000, "ext {ext}: {}", r.error);
            let _ = std::fs::remove_file(&q);
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn non_flac_ogg_and_other_dead_ends_get_actionable_errors() {
        // Ogg Vorbis: named, not a generic failure.
        let mut vorbis = b"OggS\0\x02".to_vec();
        vorbis.extend_from_slice(&[0u8; 20]); // granule/serial/seq/crc
        vorbis.push(1); // one segment
        vorbis.push(30);
        vorbis.extend_from_slice(b"\x01vorbis\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0");
        let p = write_temp("fc_test_vorbis.ogg", &vorbis);
        let e = sniff_format(&p).unwrap_err();
        assert!(e.contains("Vorbis") && e.contains("not Ogg FLAC"), "got: {e}");
        // .lds: now a supported packed-10-bit input — sniffs as Lds and
        // probes exactly (no more refusal).
        let p2 = write_temp("fc_test_tape.lds", &[0u8; 64]);
        assert_eq!(sniff_format(&p2).unwrap(), InputFormat::Lds);
        let r2 = probe(&p2);
        assert!(r2.ok, "{}", r2.error);
        assert_eq!(r2.format, InputFormat::Lds);
        assert_eq!(r2.total_samples, 48); // 64 bytes = 12 groups + 4 trailing
        // ID3v2-prefixed FLAC: explains the fix.
        let mut id3 = b"ID3\x04\0\0\0\0\0\0".to_vec();
        id3.extend_from_slice(b"fLaC\0\0\0\x22");
        let p3 = write_temp("fc_test_id3.flac", &id3);
        let e3 = sniff_format(&p3).unwrap_err();
        assert!(e3.contains("ID3v2"), "got: {e3}");
        // A .ldf with neither magic: precise first-bytes error from the probe.
        let p4 = write_temp("fc_test_bad.ldf", &[0xDE, 0xAD, 0xBE, 0xEF, 0, 0, 0, 0]);
        let r4 = probe(&p4);
        assert!(!r4.ok && r4.error.contains("de ad be ef"), "got: {}", r4.error);
        for q in [p, p2, p3, p4] {
            let _ = std::fs::remove_file(&q);
        }
    }

    // --- Packed .lds (DdD/ld-decode 10-bit) ------------------------------

    #[test]
    fn lds_probes_exact_with_the_40msps_format_rate() {
        // 12 whole groups + 3 trailing bytes: 48 samples. No <n>msps hint in
        // the name: the 40 MSPS ld-decode FORMAT rate is used silently (only
        // .lds captures exist at 40 MSPS — a trailing-byte warning is the only
        // diagnostic this probe emits here).
        let mut bytes = Vec::new();
        for g in 0..12u16 {
            bytes.extend_from_slice(&crate::lds::pack_group(&[
                ((g % 1024) as i32 - 512) as i16 * 64,
                0,
                -64,
                64,
            ]));
        }
        bytes.extend_from_slice(&[0xAB; 3]);
        let p = write_temp("fc_test_lds_probe.lds", &bytes);
        assert_eq!(sniff_format(&p).unwrap(), InputFormat::Lds);
        let r = probe(&p);
        assert!(r.ok, "{}", r.error);
        assert_eq!(r.format, InputFormat::Lds);
        assert_eq!(r.total_samples, 48);
        assert!(r.total_samples_known);
        assert_eq!(r.bits_per_sample, 10);
        assert_eq!(r.channels, 1);
        assert!(r.is_rf);
        assert!((r.real_rate_hz - 40_000_000.0).abs() < 1e-6);
        assert_eq!(r.header_sample_rate, 40_000);
        assert!(!r.warnings.contains("40 MSPS"), "{}", r.warnings);
        assert!(r.warnings.contains("dropping 3 trailing"), "{}", r.warnings);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn lds_msps_hint_pins_the_rate_without_warnings() {
        // An <n>msps hint in the name pins a non-default rate; group-aligned
        // size probes cleanly with no warnings at all.
        let mut bytes = Vec::new();
        for g in 0..5u16 {
            bytes.extend_from_slice(&crate::lds::pack_group(&[
                g as i16 * 64,
                0,
                0,
                0,
            ]));
        }
        let p = write_temp("fc_test_lds_20msps.lds", &bytes);
        let r = probe(&p);
        assert!(r.ok, "{}", r.error);
        assert!((r.real_rate_hz - 20_000_000.0).abs() < 1e-6);
        assert_eq!(r.header_sample_rate, 20_000);
        assert!(r.warnings.is_empty(), "{}", r.warnings);
        assert_eq!(r.total_samples, 20);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn sniff_raw_extensions_and_ldf() {
        // Extensions map to the right raw format without any file content.
        let cases = [
            ("tape.u8", InputFormat::U8),
            ("tape.r8", InputFormat::U8),
            ("tape.s8", InputFormat::S8),
            ("tape.u16", InputFormat::U16),
            ("tape.r16", InputFormat::U16),
            ("tape.s16", InputFormat::S16),
            // Reversed <bits><sign> naming (same formats).
            ("tape.8u", InputFormat::U8),
            ("tape.8s", InputFormat::S8),
            ("tape.16u", InputFormat::U16),
            ("tape.16s", InputFormat::S16),
            // Ambiguous-no-header extensions default to u8.
            ("tape.raw", InputFormat::U8),
            ("tape.bin", InputFormat::U8),
            ("tape.pcm", InputFormat::U8),
            ("tape.lds_ldf.ldf", InputFormat::Flac),
        ];
        for (name, want) in cases {
            let p = write_temp(name, b"");
            assert_eq!(sniff_format(&p).unwrap(), want, "ext: {name}");
            let _ = std::fs::remove_file(&p);
        }
    }

    // --- Unfinalized captures (STREAMINFO total = 0) ------------------------

    #[test]
    fn unknown_total_is_read_from_the_last_frame_exactly() {
        // A piped/streamed capture: the header total was never written. The
        // length comes from the last complete frame — exact, including the
        // short final frame — and the probe is not RF-tag or companion based.
        use crate::flacseek::testutil::{build, write_temp, Spec};
        let total = 700 * 4096 + 321;
        let mut spec = Spec::fixed(total, 4096);
        spec.declared = 0;
        let (bytes, _) = build(&spec);
        let p = write_temp("fc_probe_unfinalized", &bytes);
        let r = probe(&p);
        assert!(r.ok, "{}", r.error);
        assert_eq!(r.declared_total_samples, 0);
        assert!(r.total_samples_known);
        assert_eq!(r.total_samples, total);
        assert!(r.total_samples_scanned && !r.total_samples_from_companion);
        assert!(r.warnings.is_empty(), "{}", r.warnings);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn interrupted_capture_stops_at_the_last_complete_frame() {
        // Killed mid-write: the final frame is cut off. No decoder can read
        // it, so it must not be part of the cuttable length.
        use crate::flacseek::testutil::{build, write_temp, Spec};
        fn fill(i: u64) -> u8 {
            (i.wrapping_mul(2246822519) >> 5) as u8
        }
        let mut spec = Spec::fixed(120 * 4096, 4096);
        spec.declared = 0;
        spec.verbatim = Some(fill);
        let (bytes, offsets) = build(&spec);
        let p = write_temp("fc_probe_interrupted", &bytes[..offsets[119] as usize + 900]);
        let r = probe(&p);
        assert!(r.ok, "{}", r.error);
        assert_eq!(r.total_samples, 119 * 4096);
        assert!(r.total_samples_known && r.total_samples_scanned);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn header_only_probe_reports_the_header_and_leaves_unknown_unknown() {
        // The cutter's internal probe: same header facts, no length lookup.
        use crate::flacseek::testutil::{build, write_temp, Spec};
        let mut spec = Spec::fixed(50 * 4096, 4096);
        spec.declared = 0;
        let (bytes, _) = build(&spec);
        let p = write_temp("fc_probe_headers", &bytes);
        let h = probe_headers(&p);
        assert!(h.ok, "{}", h.error);
        assert_eq!(h.format, InputFormat::Flac);
        assert_eq!((h.header_sample_rate, h.bits_per_sample, h.channels), (20_000, 8, 1));
        assert!(h.is_rf && (h.real_rate_hz - 20_000_000.0).abs() < 1e-6);
        assert!(!h.total_samples_known && !h.total_samples_scanned);
        // A finalized file reads identically through both.
        let (bytes, _) = build(&Spec::fixed(50 * 4096, 4096));
        std::fs::write(&p, &bytes).unwrap();
        let (full, hdr) = (probe(&p), probe_headers(&p));
        assert_eq!(full.total_samples, 50 * 4096);
        assert_eq!(hdr.total_samples, full.total_samples);
        assert_eq!(hdr.total_samples_known, full.total_samples_known);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn wrapped_total_with_an_rf_tag_reports_the_real_length() {
        // > 2^36 samples: STREAMINFO holds the wrapped value, the RF tag the
        // real one. (Constant frames keep 70 billion samples to ~13 MB.)
        use crate::flacseek::testutil::{build, write_temp, Spec};
        let total: u64 = FLAC_TOTAL_SAMPLES_FIELD_MOD + 1_500_000_000;
        let mut spec = Spec::fixed(total, 65_535);
        spec.declared = total; // the builder masks it to 36 bits
        spec.comments = Some(vec![
            format!("RF_TOTAL_SAMPLES={total}"),
            "RF_SAMPLE_RATE=20000000".to_string(),
        ]);
        let (bytes, _) = build(&spec);
        let p = write_temp("fc_probe_wrapped", &bytes);
        let r = probe(&p);
        assert!(r.ok, "{}", r.error);
        assert_eq!(r.declared_total_samples, 1_500_000_000);
        assert_eq!(r.total_samples, total);
        assert!(r.total_samples_from_vorbis);
        // The frames agree with the tag.
        assert_eq!(crate::flacseek::tail_total(&p).unwrap(), total);
        let _ = std::fs::remove_file(&p);
    }
}
