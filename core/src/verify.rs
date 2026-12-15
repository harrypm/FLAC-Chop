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
    /// `samples` is the compared sample count. `whole_source` says whether
    /// that was ALL of the source (the window started at 0 and nothing was
    /// left after it): only then is the output a replacement for it. A PASS
    /// on a partial cut proves the cut, not that the source can go.
    Pass { samples: u64, whole_source: bool },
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

/// The shared WAV reader's facts ([`crate::wav::read_info`]): the same data
/// span the probe and the cutter use, so a capture past 4 GiB is compared in
/// full. (Each of the three used to carry its own header walk, and all three
/// believed a wrapped 32-bit size — which is how a conversion that kept 43
/// minutes of a 7-hour WAV was verified as a PASS.)
fn wav_facts(path: &Path) -> Result<WavFacts, String> {
    let w = crate::wav::read_info(path)?;
    Ok(WavFacts {
        audio_format: w.pcm_tag,
        channels: w.channels,
        bits: w.bits,
        data_offset: w.data_offset,
        data_len: w.data_len,
    })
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
    // Bytes at the front of `buf` that belong to a sample the last read cut
    // in two. They used to be thrown away: a read is 65536 bytes, which is
    // not a multiple of 3, so every 24-bit WAV longer than one read lost a
    // byte there, compared garbage from then on, and was reported as a
    // FAILED verify although the output was right.
    let mut carry = 0usize;
    let mut pending: std::collections::VecDeque<i32> = std::collections::VecDeque::new();
    Ok(Box::new(std::iter::from_fn(move || {
        loop {
            if let Some(v) = pending.pop_front() {
                return Some(Ok(v));
            }
            let room = buf.len() - carry;
            let want = match remaining {
                Some(r) if r == 0 => return None, // a trailing partial sample is dropped
                Some(r) => r.min(room as u64) as usize,
                None => room,
            };
            match src.read(&mut buf[carry..carry + want]) {
                Ok(0) => return None, // EOF (a trailing partial sample is dropped)
                Ok(n) => {
                    if let Some(r) = &mut remaining {
                        *r -= n as u64;
                    }
                    let have = carry + n;
                    let whole = have / step;
                    for i in 0..whole {
                        pending.push_back(convert(&buf[i * step..i * step + step]));
                    }
                    carry = have - whole * step;
                    buf.copy_within(whole * step..have, 0);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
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
///
/// The stream starts `skip` (interleaved) samples in, reached by SEEKING:
/// the samples before a cut are no part of the comparison, and reading
/// through them made verifying a short cut at the end of a 7-hour capture
/// cost a pass over the whole file.
fn open_source(path: &Path, fmt: InputFormat, out_bits: u16, skip: u64) -> Result<Source, String> {
    // A fixed-width source: `skip` samples are `skip * step` bytes.
    let raw = |step: usize, convert: fn(&[u8]) -> i32| -> Result<Source, String> {
        let offset = skip.checked_mul(step as u64).ok_or("start out of range")?;
        Ok(Source::Samples(sample_iter(path, offset, None, step, convert)?))
    };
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
            // Seek to the packing group that holds sample `skip` (4 samples
            // per 5 bytes); the 0..=3 samples before it in that group are
            // dropped below.
            let first_group = skip.min(total) / 4;
            src.seek(SeekFrom::Start(first_group * 5))
                .map_err(|e| format!("seek failed: {e}"))?;
            let mut src = BufReader::with_capacity(8 * 1024 * 1024, src);
            let mut group = [0u8; 5];
            let mut remaining = total - first_group * 4;
            let lead = usize::try_from(skip - first_group * 4).unwrap_or(usize::MAX);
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
            }).skip(lead))))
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
            // SoX's FLAC writer stores at most 24 bits: a 32-bit WAV comes
            // out reduced, which is not a mismatch to hunt for but a known
            // loss to name.
            if facts.bits > out_bits {
                return Ok(Source::Unsupported(format!(
                    "a {}-bit WAV is stored as {out_bits}-bit FLAC (the most SoX's FLAC writer holds), so the low bits of every sample were dropped",
                    facts.bits
                )));
            }
            // Whole frames only: a file cut off mid-frame leaves a few bytes
            // that are no part of any cut (the cutter drops them too), and
            // they must not make a whole-file conversion look partial.
            let frame_bytes = u64::from(facts.channels.max(1)) * step as u64;
            let audio = facts.data_len / frame_bytes * frame_bytes;
            let skipped = skip.saturating_mul(step as u64).min(audio);
            Ok(Source::Samples(sample_iter(
                path,
                facts.data_offset + skipped,
                Some(audio - skipped),
                step,
                convert,
            )?))
        }
        InputFormat::U8 => raw(1, if out_bits >= 16 { conv_u8_x256 } else { conv_u8 }),
        InputFormat::S8 => raw(1, if out_bits >= 16 { conv_s8_x256 } else { conv_s8 }),
        InputFormat::U16 => raw(2, conv_u16),
        InputFormat::S16 => raw(2, conv_s16),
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
    // Opened AT the cut (a seek), not read up to it.
    let mut source = match open_source(in_path, fmt, out_bits, skip)? {
        Source::Samples(it) => it,
        Source::Unsupported(reason) => return Ok(VerifyOutcome::Unsupported(reason)),
    };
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
    // Anything left in the source after the window means the output is a
    // cut OF it, not a copy of all of it.
    let whole_source = start == 0 && source.next().is_none();
    Ok(VerifyOutcome::Pass { samples: count / channels, whole_source })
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
        match open_source(&p, InputFormat::Wav, 16, 0).unwrap() {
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
    fn a_source_opened_mid_file_starts_on_the_requested_sample() {
        // WAV: skip counts interleaved samples from the start of the data.
        let vals: Vec<i16> = (0..1000).map(|i| ((i * 37) % 2000 - 1000) as i16).collect();
        let pcm: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        let p = make_wav("fc_verify_wav_skip", 16, 2, false, true, false, &pcm);
        for skip in [0u64, 1, 2, 333, 998, 1000, 5000] {
            match open_source(&p, InputFormat::Wav, 16, skip).unwrap() {
                Source::Samples(it) => {
                    let got: Vec<i32> = it.map(|s| s.unwrap()).collect();
                    let want: Vec<i32> =
                        vals.iter().skip(skip as usize).map(|&v| i32::from(v)).collect();
                    assert_eq!(got, want, "skip {skip}");
                }
                Source::Unsupported(why) => panic!("unsupported: {why}"),
            }
        }
        let _ = std::fs::remove_file(&p);

        // Packed .lds: four samples per five bytes, so a start that is not
        // on a group boundary seeks to its group and drops the leading ones.
        let p = std::env::temp_dir().join(format!("fc_verify_lds_skip-{}.lds", std::process::id()));
        let bytes: Vec<u8> = (0..250u32).map(|i| (i * 53 % 251) as u8).collect(); // 50 groups
        std::fs::write(&p, &bytes).unwrap();
        let all: Vec<i32> = match open_source(&p, InputFormat::Lds, 16, 0).unwrap() {
            Source::Samples(it) => it.map(|s| s.unwrap()).collect(),
            Source::Unsupported(why) => panic!("unsupported: {why}"),
        };
        assert_eq!(all.len(), 200);
        for skip in [1u64, 2, 3, 4, 5, 63, 199, 200, 900] {
            match open_source(&p, InputFormat::Lds, 16, skip).unwrap() {
                Source::Samples(it) => {
                    let got: Vec<i32> = it.map(|s| s.unwrap()).collect();
                    assert_eq!(got, all[(skip as usize).min(200)..], "skip {skip}");
                }
                Source::Unsupported(why) => panic!("unsupported: {why}"),
            }
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn samples_split_across_two_reads_are_kept_whole() {
        // 24-bit samples do not divide the 65536-byte read: the byte left
        // over at the end of each read belongs to the next sample. It was
        // dropped, so every 24-bit WAV longer than 64 KiB compared garbage
        // from sample 21845 on and "FAILED" its verify.
        let n = 60_000usize;
        let vals: Vec<i32> = (0..n as i32).map(|i| (i * 7919) % 8_000_000 - 4_000_000).collect();
        let pcm: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()[..3].to_vec()).collect();
        let p = make_wav("fc_verify_wav_24_long", 24, 2, true, false, false, &pcm);
        match open_source(&p, InputFormat::Wav, 24, 0).unwrap() {
            Source::Samples(it) => {
                let got: Vec<i32> = it.map(|s| s.unwrap()).collect();
                assert_eq!(got.len(), vals.len());
                assert!(got == vals, "first difference at {:?}", got.iter().zip(&vals).position(|(a, b)| a != b));
            }
            Source::Unsupported(why) => panic!("unsupported: {why}"),
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn a_source_wider_than_the_output_is_a_named_skip_and_a_cut_off_frame_is_ignored() {
        // 32-bit WAV into SoX's 24-bit FLAC: a known loss, not a mismatch.
        let pcm: Vec<u8> = (0..400i32).flat_map(|i| (i * 1_000_003).to_le_bytes()).collect();
        let p = make_wav("fc_verify_wav_32", 32, 1, true, false, false, &pcm);
        match open_source(&p, InputFormat::Wav, 24, 0).unwrap() {
            Source::Unsupported(why) => assert!(why.contains("32-bit WAV"), "{why}"),
            Source::Samples(_) => panic!("a 32-bit source was compared against a 24-bit output"),
        }
        let _ = std::fs::remove_file(&p);

        // A stereo file cut off mid-frame: the odd sample is no part of the
        // audio (and must not make a whole-file conversion look partial).
        let pcm: Vec<u8> = (0..401i16).flat_map(|i| i.to_le_bytes()).collect();
        let p = make_wav("fc_verify_wav_midframe", 16, 2, false, false, true, &pcm);
        match open_source(&p, InputFormat::Wav, 16, 0).unwrap() {
            Source::Samples(it) => assert_eq!(it.count(), 400),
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
