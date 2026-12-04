//! Bit-perfect conversion verification (the pre-deletion safety net).
//!
//! Converting a tag-less capture (packed `.lds`, WAV, raw PCM) to FLAC is the
//! workflow that frees the source for deletion — the FLAC *replaces* the raw
//! capture. Before any source file is deleted, the output must be proven to
//! decode back to EXACTLY the source samples. This module provides that proof:
//! it decodes the output FLAC (claxon) and compares every sample of the cut
//! window against the source read through the same native input path the
//! conversion itself used (`.lds` group unpack with the `(value - 512) * 64`
//! scaling, the WAV data chunk at its fmt bit depth, raw u8/s8/u16/s16 with
//! SoX's width/sign semantics). Both whole-file conversions and partial cuts
//! verify (`skip(start)` + `take(length)` over the source stream).
//!
//! Only *plain* conversions can be bit-perfect: when output processing is
//! requested (a rate change or a bit-depth change), the samples are
//! intentionally transformed and there is nothing to compare against — those
//! conversions report an explicit skip instead, so the user knows the output
//! was NOT proven and the source must be kept. FLAC and Ogg FLAC sources are
//! lossless cuts by construction and are not verified at all.
//!
//! The verdict is surfaced through the chop result's stderr notes channel:
//! `verify: PASS (N samples, bit-perfect) — safe to delete the source`, or a
//! loud `warning: verify: FAILED ...` (the GUI pops the warnings). FLAC-Chop
//! itself never deletes sources; the PASS note is the green light for the
//! user's own deletion workflow.

use std::path::Path;

use crate::probe::InputFormat;

/// Outcome of a bit-perfect conversion verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// Every decoded output sample equals the corresponding source sample.
    /// `samples` is the compared sample count.
    Pass { samples: u64 },
    /// The decoded stream differs from the source: the first differing value
    /// pair, a decode error, or a length mismatch.
    Fail { samples: u64, reason: String },
    /// The source cannot be compared bit-perfectly (e.g. a non-integer-PCM
    /// WAV); the caller reports a skip so the user keeps the source.
    Unsupported(String),
}

/// The open source stream, or an explicit unsupported-skip.
enum Source {
    Samples(Box<dyn Iterator<Item = Result<i32, String>> + Send>),
    Unsupported(String),
}

/// WAV fmt/data facts from a compact RIFF walk (integer-PCM check included).
struct WavFacts {
    /// The fmt chunk's audio format (1 = integer PCM).
    audio_format: u16,
    channels: u16,
    bits: u16,
    data_offset: u64,
    data_len: u64,
}

fn wav_facts(path: &Path) -> Result<WavFacts, String> {
    use std::io::{Read, Seek, SeekFrom};
    let file_size = std::fs::metadata(path)
        .map_err(|e| format!("stat failed: {e}"))?
        .len();
    let mut f = std::fs::File::open(path).map_err(|e| format!("open failed: {e}"))?;
    let mut riff = [0u8; 12];
    f.read_exact(&mut riff).map_err(|e| format!("read failed: {e}"))?;
    if &riff[..4] != b"RIFF" {
        return Err("not a RIFF/WAV file (missing RIFF marker)".to_string());
    }
    if &riff[8..12] != b"WAVE" {
        return Err("not a RIFF/WAV file (missing WAVE marker)".to_string());
    }
    let mut facts: Option<WavFacts> = None;
    let mut data: Option<(u64, u64)> = None; // (offset, len)
    // Walk the chunks by ABSOLUTE position. (The first version read the fmt
    // fields and then skipped the chunk length again from where that left it
    // — 16 bytes into the next chunk — so it stepped over the `data` header
    // of every ordinary WAV and no WAV conversion could ever be verified:
    // each one ended with "verify: could not run: WAV has no data chunk".)
    let mut pos: u64 = 12;
    while pos + 8 <= file_size && (facts.is_none() || data.is_none()) {
        let mut hdr = [0u8; 8];
        f.seek(SeekFrom::Start(pos))
            .map_err(|e| format!("seek failed: {e}"))?;
        f.read_exact(&mut hdr).map_err(|e| format!("read failed: {e}"))?;
        let chunk_len = u64::from(u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]));
        let body = pos + 8;
        if &hdr[..4] == b"fmt " {
            let mut buf = [0u8; 40];
            let n = (chunk_len as usize).min(buf.len());
            f.read_exact(&mut buf[..n])
                .map_err(|e| format!("read failed: {e}"))?;
            if n < 16 {
                return Err("WAV fmt chunk is too short".to_string());
            }
            let mut audio_format = u16::from_le_bytes([buf[0], buf[1]]);
            // WAVE_FORMAT_EXTENSIBLE (what SoX and most tools write for
            // 24-bit and multichannel files): the real format is the first
            // two bytes of the SubFormat GUID.
            if audio_format == 0xFFFE && n >= 26 {
                audio_format = u16::from_le_bytes([buf[24], buf[25]]);
            }
            facts = Some(WavFacts {
                audio_format,
                channels: u16::from_le_bytes([buf[2], buf[3]]),
                bits: u16::from_le_bytes([buf[14], buf[15]]),
                data_offset: 0,
                data_len: 0,
            });
        } else if &hdr[..4] == b"data" {
            // Streaming writers store 0 or 0xFFFFFFFF as the data size (they
            // could not seek back): the data then runs to the end of the
            // file. Never trust a size past EOF either.
            let to_eof = file_size.saturating_sub(body);
            let real_len = if chunk_len == 0 || chunk_len == u64::from(u32::MAX) {
                to_eof
            } else {
                chunk_len.min(to_eof)
            };
            data = Some((body, real_len));
        }
        // Chunks are word-aligned (odd lengths carry a pad byte).
        pos = body + chunk_len + (chunk_len & 1);
    }
    let mut facts = facts.ok_or_else(|| "WAV has no fmt chunk".to_string())?;
    let (data_offset, data_len) = data.ok_or_else(|| "WAV has no data chunk".to_string())?;
    facts.data_offset = data_offset;
    facts.data_len = data_len;
    Ok(facts)
}

/// A chunked byte-to-sample reader: reads from `start_offset`, converts every
/// `step` bytes with `convert` (SoX's width/sign semantics), and yields the
/// interleaved samples in order. `byte_budget` (the data chunk size for WAV)
/// bounds the usable bytes (a trailing partial frame is dropped, like SoX).
fn sample_iter(
    path: &Path,
    start_offset: u64,
    byte_budget: Option<u64>,
    step: usize,
    convert: fn(&[u8]) -> i32,
) -> Result<Box<dyn Iterator<Item = Result<i32, String>> + Send>, String> {
    use std::io::{BufReader, Read, Seek, SeekFrom};
    let mut src = std::fs::File::open(path).map_err(|e| format!("open failed: {e}"))?;
    src.seek(SeekFrom::Start(start_offset))
        .map_err(|e| format!("seek failed: {e}"))?;
    let mut src = BufReader::with_capacity(1 << 20, src);
    let mut remaining = byte_budget;
    let mut buf = vec![0u8; 1 << 16];
    let mut pending: std::collections::VecDeque<i32> = std::collections::VecDeque::new();
    Ok(Box::new(std::iter::from_fn(move || {
        loop {
            if let Some(v) = pending.pop_front() {
                return Some(Ok(v));
            }
            // How many whole frames fit in this read?
            let want = match remaining {
                Some(r) if r == 0 => return None,
                Some(r) => r.min(buf.len() as u64) as usize,
                None => buf.len(),
            };
            match src.read(&mut buf[..want]) {
                Ok(0) => return None, // EOF
                Ok(n) => {
                    if let Some(r) = &mut remaining {
                        *r -= n as u64;
                    }
                    let whole = n / step;
                    if whole == 0 {
                        continue; // trailing partial frame: dropped
                    }
                    for i in 0..whole {
                        pending.push_back(convert(&buf[i * step..i * step + step]));
                    }
                }
                Err(e) => return Some(Err(format!("read failed: {e}"))),
            }
        }
    })))
}

/// SoX's raw/WAV sample semantics at each integer width (what SoX reads a
/// byte sequence as, and therefore what a bit-perfect output decodes to).
fn conv_u8(b: &[u8]) -> i32 {
    i32::from(b[0]) - 128 // unsigned, centre 128
}
fn conv_s8(b: &[u8]) -> i32 {
    i32::from(b[0] as i8)
}
fn conv_u16(b: &[u8]) -> i32 {
    i32::from(u16::from_le_bytes([b[0], b[1]])) - 32768
}
fn conv_s16(b: &[u8]) -> i32 {
    i32::from(i16::from_le_bytes([b[0], b[1]]))
}
fn conv_s24(b: &[u8]) -> i32 {
    let v = u32::from(b[0]) | (u32::from(b[1]) << 8) | (u32::from(b[2]) << 16);
    ((v << 8) as i32) >> 8 // sign-extend 24 -> 32
}
fn conv_s32(b: &[u8]) -> i32 {
    i32::from_le_bytes([b[0], b[1], b[2], b[3]])
}
/// 8-bit sources feeding a 16-bit output (the GPU .lds-packed path — or any
/// 16-bit encode) compare at the standard exact ×256 scaling: (b-128)*256
/// / s*256 are exactly what the 16-bit container holds.
fn conv_u8_x256(b: &[u8]) -> i32 {
    (i32::from(b[0]) - 128) * 256
}
fn conv_s8_x256(b: &[u8]) -> i32 {
    i32::from(b[0] as i8) * 256
}

/// Open the source capture's sample stream in input order, as the conversion
/// reads it. `out_bits` is the OUTPUT FLAC's bits-per-sample (from its
/// STREAMINFO): an 8-bit source feeding an 8-bit output (the SoX path)
/// compares at its native depth; feeding a 16-bit output (the GPU
/// .lds-packed path, or any 16-bit encode) compares at the exact ×256
/// scaling the 16-bit container holds — both bit-perfect at their depth.
/// Errors on a malformed container; returns [`Source::Unsupported`] when the
/// format cannot be compared bit-perfectly.
fn open_source(path: &Path, fmt: InputFormat, out_bits: u16) -> Result<Source, String> {
    match fmt {
        InputFormat::Lds => {
            let file_size = std::fs::metadata(path)
                .map_err(|e| format!("stat failed: {e}"))?
                .len();
            // Whole packing groups only — the conversion path drops a
            // trailing partial group too (total from whole groups).
            let (total, _trailing) = crate::lds::total_samples(file_size);
            let mut src = std::fs::File::open(path).map_err(|e| format!("open failed: {e}"))?;
            use std::io::{BufReader, Seek, SeekFrom};
            src.seek(SeekFrom::Start(0))
                .map_err(|e| format!("seek failed: {e}"))?;
            let mut src = BufReader::with_capacity(8 * 1024 * 1024, src);
            let mut group = [0u8; 5];
            let mut remaining = total;
            let mut pending: std::collections::VecDeque<i32> = std::collections::VecDeque::new();
            Ok(Source::Samples(Box::new(std::iter::from_fn(move || {
                loop {
                    if let Some(v) = pending.pop_front() {
                        return Some(Ok(v));
                    }
                    if remaining == 0 {
                        return None;
                    }
                    match crate::lds::read_exact_group(&mut src, &mut group) {
                        Ok(()) => {}
                        Err(e) => return Some(Err(e)),
                    }
                    remaining -= 4.min(remaining);
                    for s in crate::lds::unpack_group(&group) {
                        pending.push_back(i32::from(s));
                    }
                }
            }))))
        }
        InputFormat::Wav => {
            let facts = wav_facts(path)?;
            if facts.audio_format != 1 {
                return Ok(Source::Unsupported(format!(
                    "WAV audio format {} is not integer PCM (bit-perfect comparison undefined)",
                    facts.audio_format
                )));
            }
            let (step, convert): (usize, fn(&[u8]) -> i32) = match facts.bits {
                8 => (1, conv_u8),
                16 => (2, conv_s16),
                24 => (3, conv_s24),
                32 => (4, conv_s32),
                other => {
                    return Ok(Source::Unsupported(format!(
                        "WAV bit depth {other} is not a SoX-verified integer depth"
                    )))
                }
            };
            let _ = facts.channels; // interleaved order either way
            Ok(Source::Samples(sample_iter(
                path,
                facts.data_offset,
                Some(facts.data_len),
                step,
                convert,
            )?))
        }
        InputFormat::U8 => {
            let convert = if out_bits >= 16 { conv_u8_x256 } else { conv_u8 };
            Ok(Source::Samples(sample_iter(path, 0, None, 1, convert)?))
        }
        InputFormat::S8 => {
            let convert = if out_bits >= 16 { conv_s8_x256 } else { conv_s8 };
            Ok(Source::Samples(sample_iter(path, 0, None, 1, convert)?))
        }
        InputFormat::U16 => Ok(Source::Samples(sample_iter(
            path, 0, None, 2, conv_u16,
        )?)),
        InputFormat::S16 => Ok(Source::Samples(sample_iter(
            path, 0, None, 2, conv_s16,
        )?)),
        // FLAC-family sources: lossless cuts by construction — the caller
        // never asks to verify those (an explicit internal guard).
        InputFormat::Flac | InputFormat::OggFlac => Err(
            "FLAC-family sources are not verified (lossless cuts by construction)".to_string(),
        ),
    }
}

/// Verify that the output FLAC at `out_path` decodes to EXACTLY the source
/// capture's cut window `[start, start + length)` (a length clamped at the
/// source end, like the cutter, verifies too: both streams simply end at
/// the same sample). `fmt` is the source's probed format.
pub fn verify_conversion(
    in_path: &Path,
    out_path: &Path,
    fmt: InputFormat,
    start: u64,
    length: u64,
) -> Result<VerifyOutcome, String> {
    let mut reader = claxon::FlacReader::open(out_path)
        .map_err(|e| format!("output FLAC unreadable: {e}"))?;
    let out_bits = reader.streaminfo().bits_per_sample as u16;
    let source = match open_source(in_path, fmt, out_bits)? {
        Source::Samples(it) => it,
        Source::Unsupported(reason) => return Ok(VerifyOutcome::Unsupported(reason)),
    };
    // `start`/`length` count inter-channel samples (frames), the unit of the
    // cut itself; both streams yield INTERLEAVED samples. For a stereo WAV
    // the window is therefore twice as many values, starting twice as far in
    // — skipping and taking the bare counts compared the wrong half of the
    // file and called every stereo cut a FAILED verify.
    let channels = u64::from(reader.streaminfo().channels.max(1));
    let mut decoded = reader.samples();
    let mut count: u64 = 0;
    let skip = start.checked_mul(channels).ok_or("start out of range")?;
    let take = length.checked_mul(channels).ok_or("length out of range")?;
    let mut source = source.skip(usize::try_from(skip).map_err(|_| "start out of range")?);
    let take = usize::try_from(take).map_err(|_| "length out of range")?;
    let mut left: u64 = 0;
    let mut iter = source.by_ref().take(take);
    loop {
        // The source window is `length` samples (or everything past `start`
        // when the source is shorter — the cutter clamps the same way).
        let s = match iter.next() {
            Some(v) => v?,
            None => break,
        };
        left += 1;
        match decoded.next() {
            Some(Ok(d)) => {
                if d != s {
                    return Ok(VerifyOutcome::Fail {
                        samples: count / channels,
                        reason: if channels > 1 {
                            format!(
                                "sample {} (channel {}) differs: source {s}, output {d}",
                                count / channels,
                                count % channels
                            )
                        } else {
                            format!("sample {count} differs: source {s}, output {d}")
                        },
                    });
                }
                count += 1;
            }
            Some(Err(e)) => {
                return Ok(VerifyOutcome::Fail {
                    samples: count / channels,
                    reason: format!("output decode failed at sample {}: {e}", count / channels),
                });
            }
            None => {
                return Ok(VerifyOutcome::Fail {
                    samples: count / channels,
                    reason: format!(
                        "output decoded fewer samples ({}) than the cut window ({} expected so far)",
                        count / channels,
                        left.div_ceil(channels)
                    ),
                });
            }
        }
    }
    if let Some(first_extra) = decoded.next() {
        return Ok(VerifyOutcome::Fail {
            samples: count / channels,
            reason: match first_extra {
                Ok(d) => format!(
                    "output decoded MORE samples than the cut window (extra sample {} = {d})",
                    count / channels
                ),
                Err(e) => format!("output decode failed after sample {}: {e}", count / channels),
            },
        });
    }
    Ok(VerifyOutcome::Pass { samples: count / channels })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flac_family_sources_error_not_panic() {
        let r = verify_conversion(
            Path::new("/nonexistent.lds"),
            Path::new("/nonexistent.flac"),
            InputFormat::Flac,
            0,
            1,
        );
        assert!(r.is_err());
    }

    /// Build a WAV: `fmt ` (PCM or EXTENSIBLE), optional extra chunk, `data`.
    fn make_wav(
        name: &str,
        bits: u16,
        channels: u16,
        extensible: bool,
        odd_list_chunk: bool,
        streamed_size: bool,
        pcm: &[u8],
    ) -> std::path::PathBuf {
        let mut w = b"RIFF\0\0\0\0WAVE".to_vec();
        let block = channels * (bits / 8);
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&(if extensible { 0xFFFEu16 } else { 1 }).to_le_bytes());
        fmt.extend_from_slice(&channels.to_le_bytes());
        fmt.extend_from_slice(&48_000u32.to_le_bytes());
        fmt.extend_from_slice(&(48_000u32 * u32::from(block)).to_le_bytes());
        fmt.extend_from_slice(&block.to_le_bytes());
        fmt.extend_from_slice(&bits.to_le_bytes());
        if extensible {
            fmt.extend_from_slice(&22u16.to_le_bytes()); // cbSize
            fmt.extend_from_slice(&bits.to_le_bytes()); // valid bits
            fmt.extend_from_slice(&0u32.to_le_bytes()); // channel mask
            fmt.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71]);
        }
        w.extend_from_slice(b"fmt ");
        w.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        w.extend_from_slice(&fmt);
        if odd_list_chunk {
            w.extend_from_slice(b"LIST");
            w.extend_from_slice(&5u32.to_le_bytes());
            w.extend_from_slice(b"INFOx\0"); // 5 bytes + the pad byte
        }
        w.extend_from_slice(b"data");
        let declared = if streamed_size { u32::MAX } else { pcm.len() as u32 };
        w.extend_from_slice(&declared.to_le_bytes());
        w.extend_from_slice(pcm);
        let p = std::env::temp_dir().join(format!("{name}-{}.wav", std::process::id()));
        std::fs::write(&p, &w).unwrap();
        p
    }

    #[test]
    fn wav_facts_finds_the_data_chunk_of_ordinary_wavs() {
        // The plain canonical layout (fmt, then data) — the one every WAV
        // has, and the one the walker used to step over.
        let pcm: Vec<u8> = (0..400u32).flat_map(|i| (i as i16).to_le_bytes()).collect();
        let p = make_wav("fc_verify_wav_plain", 16, 2, false, false, false, &pcm);
        let f = wav_facts(&p).unwrap();
        assert_eq!((f.audio_format, f.channels, f.bits), (1, 2, 16));
        assert_eq!((f.data_offset, f.data_len), (44, 800));
        let _ = std::fs::remove_file(&p);

        // An odd-length chunk between fmt and data (its pad byte counts).
        let p = make_wav("fc_verify_wav_list", 16, 1, false, true, false, &pcm);
        let f = wav_facts(&p).unwrap();
        assert_eq!((f.data_offset, f.data_len), (44 + 8 + 6, 800));
        let _ = std::fs::remove_file(&p);

        // A streaming writer's 0xFFFFFFFF data size runs to EOF.
        let p = make_wav("fc_verify_wav_stream", 16, 1, false, false, true, &pcm);
        assert_eq!(wav_facts(&p).unwrap().data_len, 800);
        let _ = std::fs::remove_file(&p);

        // WAVE_FORMAT_EXTENSIBLE PCM (24-bit, as SoX writes it) is PCM.
        let pcm24: Vec<u8> = (0..300u32).flat_map(|i| [(i & 0xFF) as u8, 0x12, 0x7F]).collect();
        let p = make_wav("fc_verify_wav_ext", 24, 1, true, false, false, &pcm24);
        let f = wav_facts(&p).unwrap();
        assert_eq!((f.audio_format, f.bits, f.data_len), (1, 24, 900));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn wav_source_stream_yields_the_data_chunk_samples() {
        // The comparison side of a WAV verify: the samples of the data chunk,
        // in order, at SoX's semantics — from a given start sample.
        let vals: Vec<i16> = (0..1000).map(|i| ((i * 37) % 2000 - 1000) as i16).collect();
        let pcm: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        let p = make_wav("fc_verify_wav_src", 16, 1, false, true, false, &pcm);
        match open_source(&p, InputFormat::Wav, 16).unwrap() {
            Source::Samples(it) => {
                let got: Vec<i32> = it.map(|s| s.unwrap()).collect();
                let want: Vec<i32> = vals.iter().map(|&v| i32::from(v)).collect();
                assert_eq!(got, want);
            }
            Source::Unsupported(why) => panic!("unsupported: {why}"),
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn missing_source_files_error_cleanly() {
        for fmt in [
            InputFormat::Lds,
            InputFormat::Wav,
            InputFormat::U8,
            InputFormat::S16,
        ] {
            let r = verify_conversion(
                Path::new("/nonexistent-source-file"),
                Path::new("/nonexistent-output-file"),
                fmt,
                0,
                1,
            );
            assert!(r.is_err(), "{fmt:?}");
        }
    }
}
