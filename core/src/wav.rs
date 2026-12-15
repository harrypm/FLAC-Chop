//! One reader for PCM WAV headers — plain `RIFF`, `RF64`, `BW64` and Sony
//! Wave64 (`.w64`) — shared by the probe, the cutter, the verifier and the
//! companion-duration lookup.
//!
//! Why there is one: there used to be three, each accepting only `RIFF` and
//! each trusting the 32-bit `data` size, and a WAV is the one capture format
//! here whose header cannot describe a long recording. 4 GiB is 3 min 34 s
//! of 8-bit 20 MSPS RF, or 4 h 08 m of 48 kHz 24-bit stereo. What a writer
//! does when it runs past that decides what the header says:
//!
//!  - **RF64 / BW64** (EBU Tech 3306, ITU-R BS.2088): the outer id is `RF64`
//!    or `BW64`, the 32-bit sizes read 0xFFFFFFFF, and a `ds64` chunk holds
//!    the real 64-bit sizes. The probe rejected these outright ("unsupported
//!    file type (extension .wav)") although the bundled SoX reads them.
//!  - **A wrapped size** — what SoX 14.4.2 writes: the true size modulo 2^32.
//!    A 4.8 GB capture of 6 h 56 m declared 505 MB. The probe showed 43.8
//!    minutes without a word, a "whole file" conversion kept exactly that
//!    much, and the verifier — reading the same header — answered
//!    `verify: PASS … safe to delete the source`.
//!  - **0xFFFFFFFF** — what ffmpeg writes by default: "unknown". Read to the
//!    end of the file here, but SoX's own reader stops one frame short of
//!    4 GiB, so the cut came up short.
//!  - **0** — a writer that never got to finalize. Read to the end of the
//!    file here; SoX reads nothing at all from the start of such a file.
//!
//!  - **Sony Wave64** (`.w64`, what Sound Forge, Vegas and `ffmpeg -f w64`
//!    write for long recordings): the same `fmt `/`data` chunks, but every id
//!    is a 16-byte GUID and every size is 64-bit (and counts its own 24-byte
//!    header). The bundled SoX has no reader for it at all.
//!
//! [`read_info`] works out the real data span for all of them and says how it
//! got there. [`WavInfo::sox_reads_same_span`] tells the cutter whether SoX's
//! own WAV reader would deliver that same span; when it would not, the cutter
//! feeds SoX the samples itself, straight from the data chunk.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// 2^32: the modulus a 32-bit size field wraps at.
const WRAP: u64 = 1 << 32;

/// How [`WavInfo::data_len`] was arrived at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeFrom {
    /// The 32-bit `data` size of a plain RIFF file (never more than the file
    /// holds: a size past the end is clamped).
    Header,
    /// The 64-bit size in an RF64/BW64 `ds64` chunk.
    Ds64,
    /// The header gives no usable size (0, 0xFFFFFFFF, or a value that cannot
    /// be right for the file): everything from the data chunk to the end of
    /// the file.
    EndOfFile,
    /// The 32-bit size had wrapped past 4 GiB; the real size was recovered
    /// from the file length.
    Unwrapped,
}

/// The facts of a WAV header.
#[derive(Debug, Clone)]
pub struct WavInfo {
    /// The container is RF64 or BW64 (64-bit sizes in a `ds64` chunk).
    pub rf64: bool,
    /// The container is Sony Wave64 (GUID chunk ids, 64-bit sizes).
    pub w64: bool,
    /// The `fmt ` format tag as stored (0x0001 PCM, 0xFFFE extensible, …).
    pub format_tag: u16,
    /// The effective format: `format_tag`, or for WAVE_FORMAT_EXTENSIBLE the
    /// first two bytes of the SubFormat GUID (1 = integer PCM, 3 = float).
    pub pcm_tag: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub bits: u16,
    /// File offset of the first sample byte.
    pub data_offset: u64,
    /// Bytes of sample data, as far as the file really holds them.
    pub data_len: u64,
    /// The 32-bit size stored in the `data` chunk header.
    pub declared_data_len: u64,
    /// The `fmt ` chunk comes after the `data` chunk (legal, rare). SoX
    /// refuses such a file ("Could not find data chunk").
    pub fmt_after_data: bool,
    pub size_from: SizeFrom,
    /// Set when `data_len` is not simply what the header says: what was
    /// wrong and what was used instead (shown to the user as a warning).
    pub size_note: Option<String>,
}

impl WavInfo {
    /// Bytes per frame (one sample for every channel).
    pub fn frame_bytes(&self) -> u64 {
        u64::from(self.channels) * (u64::from(self.bits) / 8)
    }

    /// Whole frames in the data span.
    pub fn frames(&self) -> u64 {
        match self.frame_bytes() {
            0 => 0,
            fb => self.data_len / fb,
        }
    }

    /// Would SoX's own WAV reader, given this file, deliver exactly the span
    /// [`data_len`](Self::data_len) describes? True only for a plain RIFF
    /// file whose `data` size is usable as stored. For everything else — an
    /// RF64/BW64 or Wave64 container, a wrapped size, 0, 0xFFFFFFFF — the
    /// cutter feeds
    /// SoX the samples itself instead of depending on what a given SoX build
    /// makes of the header (measured on 14.4.2: a wrapped size ends the audio
    /// at the wrapped length, 0xFFFFFFFF ends it one frame short of 4 GiB,
    /// and 0 yields nothing for a cut that starts at 0).
    pub fn sox_reads_same_span(&self) -> bool {
        !self.rf64 && !self.w64 && !self.fmt_after_data && self.size_from == SizeFrom::Header
    }

    /// What the container is called, for messages.
    pub fn container_name(&self) -> &'static str {
        if self.w64 {
            "Wave64"
        } else if self.rf64 {
            "RF64/BW64"
        } else {
            "WAV"
        }
    }
}

/// The Wave64 `riff` GUID that opens a `.w64` file.
const W64_RIFF: [u8; 16] = [
    b'r', b'i', b'f', b'f', 0x2E, 0x91, 0xCF, 0x11, 0xA5, 0xD6, 0x28, 0xDB, 0x04, 0xC1, 0x00,
    0x00,
];
/// The last 12 bytes of every other Wave64 GUID (`wave`, `fmt `, `data`, …):
/// the first four are the familiar RIFF id.
const W64_GUID_TAIL: [u8; 12] = [
    0xF3, 0xAC, 0xD3, 0x11, 0x8C, 0xD1, 0x00, 0xC0, 0x4F, 0x8E, 0xDB, 0x8A,
];
/// Bytes of a Wave64 chunk header (16-byte GUID + 64-bit size), which the
/// stored chunk size includes.
const W64_CHUNK_HEADER: u64 = 24;

/// Does `magic` (the first 40+ bytes of a file) open a Sony Wave64 file?
pub fn is_w64_magic(magic: &[u8]) -> bool {
    magic.len() >= 40
        && magic[..16] == W64_RIFF
        && &magic[24..28] == b"wave"
        && magic[28..40] == W64_GUID_TAIL
}

/// Does `magic` (the first 40+ bytes of a file; 12 are enough for the RIFF
/// forms) open a WAVE container this module reads: `RIFF`, `RF64` or `BW64`
/// with the `WAVE` form type, or Sony Wave64?
pub fn is_wave_magic(magic: &[u8]) -> bool {
    (magic.len() >= 12
        && matches!(&magic[..4], b"RIFF" | b"RF64" | b"BW64")
        && &magic[8..12] == b"WAVE")
        || is_w64_magic(magic)
}

/// (format_tag, pcm_tag, channels, rate, bits) from the first `n` bytes of a
/// `fmt ` chunk body (the same layout in RIFF and Wave64).
fn parse_fmt(buf: &[u8], n: usize) -> Result<(u16, u16, u16, u32, u16), String> {
    if n < 16 {
        return Err("WAV fmt chunk is too short".to_string());
    }
    let format_tag = u16::from_le_bytes([buf[0], buf[1]]);
    // WAVE_FORMAT_EXTENSIBLE (what SoX and most tools write for 24-bit and
    // multichannel files): the real format is the first two bytes of the
    // SubFormat GUID.
    let pcm_tag = if format_tag == 0xFFFE && n >= 26 {
        u16::from_le_bytes([buf[24], buf[25]])
    } else {
        format_tag
    };
    Ok((
        format_tag,
        pcm_tag,
        u16::from_le_bytes([buf[2], buf[3]]),
        le32(&buf[4..8]),
        u16::from_le_bytes([buf[14], buf[15]]),
    ))
}

/// [`read_info`] for a Sony Wave64 file: chunks are a 16-byte GUID and a
/// 64-bit size that counts the 24-byte chunk header, padded to 8 bytes.
fn read_w64(f: &mut File, file_size: u64) -> Result<WavInfo, String> {
    let mut fmt: Option<(u16, u16, u16, u32, u16)> = None;
    // (offset of the first sample byte, the stored chunk size)
    let mut data: Option<(u64, u64)> = None;
    let mut pos: u64 = 40;
    while pos + W64_CHUNK_HEADER <= file_size && (fmt.is_none() || data.is_none()) {
        let mut hdr = [0u8; 24];
        if read_at(f, pos, &mut hdr)? < 24 {
            break;
        }
        let size = le64(&hdr[16..24]);
        let body = pos + W64_CHUNK_HEADER;
        let ours = hdr[4..16] == W64_GUID_TAIL;
        match &hdr[..4] {
            b"fmt " if ours => {
                let mut buf = [0u8; 40];
                let want = size.saturating_sub(W64_CHUNK_HEADER).min(buf.len() as u64) as usize;
                let n = read_at(f, body, &mut buf[..want])?;
                fmt = Some(parse_fmt(&buf, n)?);
            }
            b"data" if ours => {
                data = Some((body, size));
                if fmt.is_some() {
                    break;
                }
            }
            _ => {}
        }
        // A size that does not even cover its own header (0: never
        // finalized) leaves nowhere to walk to.
        if size < W64_CHUNK_HEADER {
            break;
        }
        pos = match pos.checked_add(size).and_then(|p| p.checked_add(7)) {
            Some(p) => p & !7,
            None => break,
        };
    }

    let (format_tag, pcm_tag, channels, sample_rate, bits) =
        fmt.ok_or_else(|| "Wave64: no fmt chunk (not a PCM WAV)".to_string())?;
    let (data_offset, size) = data.ok_or_else(|| "Wave64: no data chunk".to_string())?;
    let to_eof = file_size.saturating_sub(data_offset);
    let declared = size.saturating_sub(W64_CHUNK_HEADER);
    let (data_len, size_from, size_note) = if size < W64_CHUNK_HEADER {
        (
            to_eof,
            SizeFrom::EndOfFile,
            Some("Wave64 header carries no data size (an unfinalized capture) — using everything up to the end of the file".to_string()),
        )
    } else if declared > to_eof {
        (
            to_eof,
            SizeFrom::Header,
            Some(format!(
                "Wave64 header declares {declared} bytes of audio but the file holds only {to_eof} (a truncated file) — using what is there"
            )),
        )
    } else {
        (declared, SizeFrom::Header, None)
    };
    Ok(WavInfo {
        rf64: false,
        w64: true,
        format_tag,
        pcm_tag,
        channels,
        sample_rate,
        bits,
        data_offset,
        data_len,
        declared_data_len: declared,
        fmt_after_data: false,
        size_from,
        size_note,
    })
}

/// The 64-bit sizes of an RF64/BW64 `ds64` chunk.
#[derive(Default)]
struct Ds64 {
    data_size: u64,
    /// (chunk id, 64-bit size) for other chunks stored with 0xFFFFFFFF.
    table: Vec<([u8; 4], u64)>,
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn le64(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

/// Read up to `buf.len()` bytes at `pos`; returns how many were there.
fn read_at(f: &mut File, pos: u64, buf: &mut [u8]) -> Result<usize, String> {
    f.seek(SeekFrom::Start(pos))
        .map_err(|e| format!("seek failed: {e}"))?;
    let mut got = 0;
    while got < buf.len() {
        match f.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read failed: {e}")),
        }
    }
    Ok(got)
}

/// Is there a believable chunk header at `pos` — four printable ASCII id
/// bytes and a size that fits in the `remaining` bytes of the file? Used to
/// tell "the audio ends here and tagging chunks follow" from "this is still
/// audio".
fn plausible_chunk_at(f: &mut File, pos: u64, remaining: u64) -> bool {
    if remaining < 8 {
        return false;
    }
    let mut hdr = [0u8; 8];
    match read_at(f, pos, &mut hdr) {
        Ok(8) => {}
        _ => return false,
    }
    hdr[..4].iter().all(|b| (0x20..=0x7E).contains(b))
        && u64::from(le32(&hdr[4..])) <= remaining - 8
}

/// Chunk ids tools append after the audio (tags, cue points, broadcast and
/// editor metadata).
const TRAILING_CHUNK_IDS: [&[u8; 4]; 24] = [
    b"LIST", b"list", b"id3 ", b"ID3 ", b"bext", b"iXML", b"axml", b"chna", b"cue ", b"smpl",
    b"inst", b"acid", b"PEAK", b"fact", b"JUNK", b"junk", b"PAD ", b"FLLR", b"_PMX", b"cart",
    b"DISP", b"levl", b"MD5 ", b"afsp",
];

/// For a WAV whose header gives no data size: where do trailing tag chunks
/// start, if there are any? Looks through the last MiB for a known chunk id
/// (on a word boundary from the start of the data) from which a chain of
/// chunk headers runs EXACTLY to the end of the file. Sample data that
/// happens to contain such an id does not also chain to the last byte, so
/// audio is not mistaken for tags.
fn trailing_chunks_start(f: &mut File, data_offset: u64, file_size: u64) -> Option<u64> {
    const WINDOW: u64 = 1 << 20;
    let from = data_offset.max(file_size.saturating_sub(WINDOW));
    // Keep the search on the data's word grid.
    let from = from + ((from - data_offset) & 1);
    if file_size < from + 8 {
        return None;
    }
    let mut buf = vec![0u8; (file_size - from) as usize];
    if read_at(f, from, &mut buf).ok()? != buf.len() {
        return None;
    }
    let end = buf.len();
    let chain_reaches_end = |start: usize| {
        let mut p = start;
        loop {
            if p == end {
                return true;
            }
            if p + 8 > end || !buf[p..p + 4].iter().all(|b| (0x20..=0x7E).contains(b)) {
                return false;
            }
            let size = le32(&buf[p + 4..p + 8]) as usize;
            let body_end = match (p + 8).checked_add(size) {
                Some(e) if e <= end => e,
                _ => return false,
            };
            // The last chunk's pad byte is often left off.
            p = if body_end == end { end } else { body_end + (size & 1) };
        }
    };
    (0..end - 8)
        .step_by(2)
        .find(|&i| {
            TRAILING_CHUNK_IDS.iter().any(|id| buf[i..i + 4] == id[..]) && chain_reaches_end(i)
        })
        .map(|i| from + i as u64)
}

/// Parse the WAV header of `path`: walk the chunks (skipping `JUNK`, `LIST`,
/// `bext` and anything else, honouring the odd-size pad byte) to `fmt ` and
/// `data`, and work out how much sample data the file really holds.
///
/// Only chunk headers and the `fmt `/`ds64` bodies are read, so a 100 GB
/// file costs the same as a small one.
///
/// Errors when the file is not a WAVE container or has no `fmt `/`data`
/// chunk. Whether the format is one the caller can use (integer PCM, a
/// supported bit depth) is the caller's check.
pub fn read_info(path: &Path) -> Result<WavInfo, String> {
    let file_size = std::fs::metadata(path)
        .map_err(|e| format!("stat failed: {e}"))?
        .len();
    let mut f = File::open(path).map_err(|e| format!("open failed: {e}"))?;
    let mut outer = [0u8; 40];
    let got = read_at(&mut f, 0, &mut outer)?;
    if !is_wave_magic(&outer[..got]) {
        return Err("not a RIFF/WAVE file".to_string());
    }
    if is_w64_magic(&outer[..got]) {
        return read_w64(&mut f, file_size);
    }
    let rf64 = &outer[..4] != b"RIFF";

    let mut ds64: Option<Ds64> = None;
    // (format_tag, pcm_tag, channels, rate, bits)
    let mut fmt: Option<(u16, u16, u16, u32, u16)> = None;
    // (offset of the first sample byte, the stored 32-bit size)
    let mut data: Option<(u64, u32)> = None;
    let mut fmt_after_data = false;
    let mut pos: u64 = 12;
    while pos + 8 <= file_size && (fmt.is_none() || data.is_none()) {
        let mut hdr = [0u8; 8];
        if read_at(&mut f, pos, &mut hdr)? < 8 {
            break;
        }
        let id = [hdr[0], hdr[1], hdr[2], hdr[3]];
        let size32 = le32(&hdr[4..]);
        let body = pos + 8;
        // The chunk's real length: RF64 stores 0xFFFFFFFF and keeps the
        // 64-bit value in ds64 (a table entry for anything but `data`).
        let mut len = u64::from(size32);
        if rf64 && size32 == u32::MAX {
            if let Some(d) = &ds64 {
                if let Some((_, l)) = d.table.iter().find(|(tid, _)| *tid == id) {
                    len = *l;
                }
            }
        }
        match &id {
            b"ds64" if rf64 => {
                // riffSize(8) dataSize(8) sampleCount(8) tableLength(4),
                // then tableLength entries of id(4) + size(8).
                let mut buf = [0u8; 28];
                if len >= 28 && read_at(&mut f, body, &mut buf)? == 28 {
                    let mut d = Ds64 {
                        data_size: le64(&buf[8..16]),
                        table: Vec::new(),
                    };
                    let entries = u64::from(le32(&buf[24..28])).min(64);
                    for i in 0..entries {
                        let mut e = [0u8; 12];
                        if 28 + (i + 1) * 12 > len
                            || read_at(&mut f, body + 28 + i * 12, &mut e)? < 12
                        {
                            break;
                        }
                        d.table.push(([e[0], e[1], e[2], e[3]], le64(&e[4..12])));
                    }
                    ds64 = Some(d);
                }
            }
            b"fmt " => {
                let mut buf = [0u8; 40];
                let want = (len.min(buf.len() as u64)) as usize;
                let n = read_at(&mut f, body, &mut buf[..want])?;
                fmt = Some(parse_fmt(&buf, n)?);
            }
            b"data" => {
                data = Some((body, size32));
                fmt_after_data = fmt.is_none();
                // The size is worked out below; nothing can be walked past a
                // data chunk whose length is the open question.
                if fmt.is_some() {
                    break;
                }
                // `fmt ` after `data` (rare, legal): only reachable when the
                // stored size can be believed.
                if size32 == 0 || size32 == u32::MAX {
                    break;
                }
            }
            _ => {}
        }
        // Chunks are word-aligned (an odd length carries a pad byte).
        pos = match body.checked_add(len).and_then(|p| p.checked_add(len & 1)) {
            Some(p) => p,
            None => break,
        };
    }

    let (format_tag, pcm_tag, channels, sample_rate, bits) =
        fmt.ok_or_else(|| "WAV: no fmt chunk (not a PCM WAV)".to_string())?;
    let (data_offset, size32) = data.ok_or_else(|| "WAV: no data chunk".to_string())?;
    let declared = u64::from(size32);
    let to_eof = file_size.saturating_sub(data_offset);

    let (data_len, size_from, size_note) = if rf64 {
        let ds_size = ds64.as_ref().map_or(0, |d| d.data_size);
        if size32 != u32::MAX && size32 != 0 {
            // A small RF64 file may store the real 32-bit size.
            (declared.min(to_eof), SizeFrom::Ds64, None)
        } else if ds_size == 0 && to_eof == 0 {
            // Really empty: nothing follows the header and it says so.
            (0, SizeFrom::Ds64, None)
        } else if ds_size == 0 {
            (
                to_eof,
                SizeFrom::EndOfFile,
                Some("RF64 WAV carries no data size (an unfinalized capture) — using everything up to the end of the file".to_string()),
            )
        } else if ds_size > to_eof {
            (
                to_eof,
                SizeFrom::Ds64,
                Some(format!(
                    "RF64 WAV declares {ds_size} bytes of audio but the file holds only {to_eof} (a truncated file) — using what is there"
                )),
            )
        } else {
            (ds_size, SizeFrom::Ds64, None)
        }
    } else if size32 == 0 && to_eof == 0 {
        // Really empty: nothing follows the header and it says so.
        (0, SizeFrom::Header, None)
    } else if size32 == 0 || size32 == u32::MAX {
        // Streaming writers store 0 or 0xFFFFFFFF (they could not seek back
        // to fill the size in): the data runs to the end of the file.
        (
            to_eof,
            SizeFrom::EndOfFile,
            Some(format!(
                "WAV header carries no data size ({}) — using everything up to the end of the file",
                if size32 == 0 {
                    "0: an unfinalized capture"
                } else {
                    "0xFFFFFFFF: a streamed file, or one past 4 GiB"
                }
            )),
        )
    } else if file_size > u64::from(u32::MAX) + 8 {
        // A plain RIFF file cannot be larger than 4 GiB + 8 bytes: its own
        // size field is 32-bit. This one is, so the header was written by
        // something that kept going. The usual outcome (SoX) is a size that
        // wrapped: the real one is `declared + k * 2^32`, with the audio
        // ending at the end of the file or at a trailing tag chunk.
        let k = (to_eof.saturating_sub(declared)) / WRAP;
        let candidate = declared + k * WRAP;
        let rest = to_eof - candidate;
        // A chunk after the audio starts on a word boundary.
        let pad = candidate & 1;
        let chunk_follows = rest > pad
            && plausible_chunk_at(&mut f, data_offset + candidate + pad, rest - pad);
        if k >= 1 && (rest == 0 || chunk_follows) {
            (
                candidate,
                SizeFrom::Unwrapped,
                Some(format!(
                    "WAV header declares {declared} bytes of audio but the file holds {candidate}: the 32-bit size wrapped past 4 GiB — using the real length"
                )),
            )
        } else {
            (
                to_eof,
                SizeFrom::EndOfFile,
                Some(format!(
                    "WAV header declares {declared} bytes of audio, which cannot be right for a {file_size}-byte file — using everything up to the end of the file"
                )),
            )
        }
    } else if declared > to_eof {
        // An ordinary WAV that was cut short (an interrupted copy): never
        // trust a size past the end of the file, and say so.
        (
            to_eof,
            SizeFrom::Header,
            Some(format!(
                "WAV header declares {declared} bytes of audio but the file holds only {to_eof} (a truncated file) — using what is there"
            )),
        )
    } else {
        (declared, SizeFrom::Header, None)
    };

    // "To the end of the file" is right for a capture that was never
    // finalized, but a writer that could not seek back may still have
    // appended its tag chunks: those are not audio.
    let tags = match size_from {
        SizeFrom::EndOfFile => trailing_chunks_start(&mut f, data_offset, file_size),
        _ => None,
    };
    let (data_len, size_note) = match tags {
        Some(tags) => (
            tags - data_offset,
            size_note.map(|n| {
                n.replace(
                    "using everything up to the end of the file",
                    "using everything up to the tag chunks at the end of the file",
                )
            }),
        ),
        None => (data_len, size_note),
    };

    Ok(WavInfo {
        rf64,
        w64: false,
        format_tag,
        pcm_tag,
        channels,
        sample_rate,
        bits,
        data_offset,
        data_len,
        declared_data_len: declared,
        fmt_after_data,
        size_from,
        size_note,
    })
}

/// Test support: write WAV headers of every kind this module reads.
#[cfg(test)]
pub(crate) mod testwav {
    use std::io::{Seek, SeekFrom, Write};
    use std::path::{Path, PathBuf};

    /// A 16-byte PCM `fmt ` chunk.
    pub fn fmt_chunk(rate: u32, bits: u16, channels: u16) -> Vec<u8> {
        let block = channels * (bits / 8);
        let mut v = b"fmt ".to_vec();
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&(rate * u32::from(block)).to_le_bytes());
        v.extend_from_slice(&block.to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());
        v
    }

    /// A plain RIFF header ending in a `data` chunk header that stores
    /// `data_size32` (the sample bytes are the caller's to append).
    pub fn riff_header(rate: u32, bits: u16, channels: u16, data_size32: u32) -> Vec<u8> {
        let mut v = b"RIFF".to_vec();
        v.extend_from_slice(&data_size32.wrapping_add(36).to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(&fmt_chunk(rate, bits, channels));
        v.extend_from_slice(b"data");
        v.extend_from_slice(&data_size32.to_le_bytes());
        v
    }

    /// An RF64 (or BW64) header: `ds64` with `data_size64`, then `fmt `, then
    /// a `data` chunk header storing 0xFFFFFFFF.
    pub fn rf64_header(
        outer: &[u8; 4],
        rate: u32,
        bits: u16,
        channels: u16,
        data_size64: u64,
    ) -> Vec<u8> {
        let mut v = outer.to_vec();
        v.extend_from_slice(&u32::MAX.to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"ds64");
        v.extend_from_slice(&28u32.to_le_bytes());
        v.extend_from_slice(&(data_size64 + 72).to_le_bytes()); // riff size
        v.extend_from_slice(&data_size64.to_le_bytes());
        let frames = data_size64 / u64::from(channels * (bits / 8)).max(1);
        v.extend_from_slice(&frames.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes()); // table length
        v.extend_from_slice(&fmt_chunk(rate, bits, channels));
        v.extend_from_slice(b"data");
        v.extend_from_slice(&u32::MAX.to_le_bytes());
        v
    }

    /// A Sony Wave64 header ending in a `data` chunk header for
    /// `data_len` sample bytes (`stored_data_size` is what the chunk says:
    /// normally `data_len + 24`).
    pub fn w64_header(rate: u32, bits: u16, channels: u16, data_len: u64, stored_data_size: u64) -> Vec<u8> {
        const TAIL: [u8; 12] = [
            0xF3, 0xAC, 0xD3, 0x11, 0x8C, 0xD1, 0x00, 0xC0, 0x4F, 0x8E, 0xDB, 0x8A,
        ];
        let mut v = b"riff".to_vec();
        v.extend_from_slice(&[0x2E, 0x91, 0xCF, 0x11, 0xA5, 0xD6, 0x28, 0xDB, 0x04, 0xC1, 0x00, 0x00]);
        v.extend_from_slice(&(104 + data_len).to_le_bytes()); // whole file
        v.extend_from_slice(b"wave");
        v.extend_from_slice(&TAIL);
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&TAIL);
        v.extend_from_slice(&(24u64 + 16).to_le_bytes());
        v.extend_from_slice(&fmt_chunk(rate, bits, channels)[8..]);
        v.extend_from_slice(b"data");
        v.extend_from_slice(&TAIL);
        v.extend_from_slice(&stored_data_size.to_le_bytes());
        v
    }

    pub fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("{name}-{}.wav", std::process::id()))
    }

    /// Flag `f` as a sparse file. Unix filesystems (and APFS) make a hole
    /// out of any length set past the data; NTFS allocates and zero-fills
    /// the whole gap unless the file carries this flag first.
    #[cfg(windows)]
    fn mark_sparse(f: &std::fs::File) {
        use std::os::windows::io::AsRawHandle;
        #[link(name = "kernel32")]
        extern "system" {
            fn DeviceIoControl(
                device: *mut std::ffi::c_void,
                control_code: u32,
                in_buffer: *mut std::ffi::c_void,
                in_size: u32,
                out_buffer: *mut std::ffi::c_void,
                out_size: u32,
                bytes_returned: *mut u32,
                overlapped: *mut std::ffi::c_void,
            ) -> i32;
        }
        const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
        let mut returned = 0u32;
        // SAFETY: a valid open file handle, no buffers, synchronous call.
        let ok = unsafe {
            DeviceIoControl(
                f.as_raw_handle() as *mut std::ffi::c_void,
                FSCTL_SET_SPARSE,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        assert!(ok != 0, "could not flag the test file sparse: {}", std::io::Error::last_os_error());
    }
    #[cfg(not(windows))]
    fn mark_sparse(_f: &std::fs::File) {}

    /// Write `header`, then make the file `total_len` bytes long WITHOUT
    /// writing the gap: a sparse file, so a "5 GB" WAV costs a few bytes of
    /// disk and no time. `tail` is written at the very end (trailing chunks).
    pub fn write_sparse(path: &Path, header: &[u8], total_len: u64, tail: &[u8]) {
        let mut f = std::fs::File::create(path).unwrap();
        mark_sparse(&f);
        f.write_all(header).unwrap();
        f.set_len(total_len).unwrap();
        if !tail.is_empty() {
            f.seek(SeekFrom::Start(total_len - tail.len() as u64)).unwrap();
            f.write_all(tail).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testwav::*;
    use super::*;

    /// 16-bit stereo: 4 bytes per frame.
    const FB: u64 = 4;
    /// A data size past 4 GiB: 1,200,000,000 frames (6 h 56 m at 48 kHz).
    const BIG: u64 = 4_800_000_000;

    fn cleanup(p: &Path) {
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn plain_wav_is_read_as_before() {
        let p = temp_path("fc_wav_plain");
        let mut bytes = riff_header(48_000, 16, 2, 4000);
        bytes.extend(std::iter::repeat(0u8).take(4000));
        std::fs::write(&p, &bytes).unwrap();
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert!(!w.rf64);
        assert_eq!((w.sample_rate, w.bits, w.channels), (48_000, 16, 2));
        assert_eq!((w.data_offset, w.data_len), (44, 4000));
        assert_eq!(w.size_from, SizeFrom::Header);
        assert_eq!(w.frames(), 1000);
        assert!(w.size_note.is_none());
        assert!(w.sox_reads_same_span());
    }

    #[test]
    fn plain_wav_size_past_eof_is_clamped() {
        // A truncated copy: the header promises more than the file holds.
        let p = temp_path("fc_wav_trunc");
        let mut bytes = riff_header(48_000, 16, 2, 4000);
        bytes.extend(std::iter::repeat(0u8).take(1000));
        std::fs::write(&p, &bytes).unwrap();
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!(w.data_len, 1000);
        assert_eq!(w.size_from, SizeFrom::Header);
        assert!(w.sox_reads_same_span());
        assert!(w.size_note.as_deref().unwrap().contains("truncated"));
    }

    #[test]
    fn trailing_chunk_of_a_small_wav_is_not_audio() {
        // data (4000 bytes) followed by a LIST chunk: an ordinary tagged WAV.
        let p = temp_path("fc_wav_tail");
        let mut bytes = riff_header(48_000, 16, 2, 4000);
        bytes.extend(std::iter::repeat(0u8).take(4000));
        bytes.extend_from_slice(b"LIST");
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(b"INFO");
        std::fs::write(&p, &bytes).unwrap();
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!(w.data_len, 4000);
        assert_eq!(w.size_from, SizeFrom::Header);
    }

    #[test]
    fn unfinalized_sizes_run_to_eof() {
        for (size32, name) in [(0u32, "fc_wav_zero"), (u32::MAX, "fc_wav_ffff")] {
            let p = temp_path(name);
            let mut bytes = riff_header(48_000, 16, 2, size32);
            bytes.extend(std::iter::repeat(0u8).take(4000));
            std::fs::write(&p, &bytes).unwrap();
            let w = read_info(&p).unwrap();
            cleanup(&p);
            assert_eq!(w.data_len, 4000, "size field {size32:#x}");
            assert_eq!(w.size_from, SizeFrom::EndOfFile);
            assert!(w.size_note.is_some());
            // SoX's own reader does not deliver this span: 0 reads nothing
            // from the start, 0xFFFFFFFF stops one frame short of 4 GiB.
            assert!(!w.sox_reads_same_span());
        }
    }

    #[test]
    fn rf64_reads_the_ds64_size() {
        for outer in [b"RF64", b"BW64"] {
            let p = temp_path("fc_wav_rf64_small");
            let mut bytes = rf64_header(outer, 48_000, 16, 2, 4000);
            bytes.extend(std::iter::repeat(0u8).take(4000));
            std::fs::write(&p, &bytes).unwrap();
            let w = read_info(&p).unwrap();
            cleanup(&p);
            assert!(w.rf64);
            assert_eq!((w.data_offset, w.data_len), (80, 4000));
            assert_eq!(w.size_from, SizeFrom::Ds64);
            assert!(w.size_note.is_none());
            assert!(!w.sox_reads_same_span());
        }
    }

    #[test]
    fn rf64_past_4gib_reads_the_whole_capture() {
        let p = temp_path("fc_wav_rf64_big");
        let hdr = rf64_header(b"RF64", 48_000, 16, 2, BIG);
        write_sparse(&p, &hdr, hdr.len() as u64 + BIG, &[]);
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!(w.data_len, BIG);
        assert_eq!(w.frames(), BIG / FB);
        assert_eq!(w.size_from, SizeFrom::Ds64);
        assert!(w.size_note.is_none());
    }

    #[test]
    fn rf64_trailing_chunk_is_not_audio() {
        // ds64 says where the audio ends; an `axml`/`LIST` after it is not it.
        let p = temp_path("fc_wav_rf64_tail");
        let hdr = rf64_header(b"RF64", 48_000, 16, 2, BIG);
        let mut tail = b"LIST".to_vec();
        tail.extend_from_slice(&4u32.to_le_bytes());
        tail.extend_from_slice(b"INFO");
        write_sparse(&p, &hdr, hdr.len() as u64 + BIG + tail.len() as u64, &tail);
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!(w.data_len, BIG);
    }

    #[test]
    fn rf64_truncated_file_is_clamped_and_says_so() {
        let p = temp_path("fc_wav_rf64_trunc");
        let hdr = rf64_header(b"RF64", 48_000, 16, 2, BIG);
        write_sparse(&p, &hdr, hdr.len() as u64 + 1_000_000, &[]);
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!(w.data_len, 1_000_000);
        assert!(w.size_note.as_deref().unwrap().contains("truncated"));
    }

    #[test]
    fn wrapped_size_is_recovered_from_the_file_length() {
        // What SoX writes for a 4.8 GB WAV: the size modulo 2^32. The old
        // reader believed it and called a 6 h 56 m capture 43.8 minutes.
        let p = temp_path("fc_wav_wrap");
        let hdr = riff_header(48_000, 16, 2, (BIG % WRAP) as u32);
        write_sparse(&p, &hdr, hdr.len() as u64 + BIG, &[]);
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!(w.declared_data_len, 505_032_704);
        assert_eq!(w.data_len, BIG);
        assert_eq!(w.frames(), 1_200_000_000);
        assert_eq!(w.size_from, SizeFrom::Unwrapped);
        assert!(w.size_note.as_deref().unwrap().contains("wrapped past 4 GiB"));
        assert!(!w.sox_reads_same_span());
    }

    #[test]
    fn wrapped_twice_is_recovered_too() {
        // Past 8 GiB the size has wrapped twice.
        let big = 2 * WRAP + 1_000_000;
        let p = temp_path("fc_wav_wrap2");
        let hdr = riff_header(48_000, 16, 2, 1_000_000);
        write_sparse(&p, &hdr, hdr.len() as u64 + big, &[]);
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!(w.data_len, big);
        assert_eq!(w.size_from, SizeFrom::Unwrapped);
    }

    #[test]
    fn wrapped_size_with_a_trailing_chunk_stops_at_the_chunk() {
        let p = temp_path("fc_wav_wrap_tail");
        let hdr = riff_header(48_000, 16, 2, (BIG % WRAP) as u32);
        let mut tail = b"LIST".to_vec();
        tail.extend_from_slice(&4u32.to_le_bytes());
        tail.extend_from_slice(b"INFO");
        write_sparse(&p, &hdr, hdr.len() as u64 + BIG + tail.len() as u64, &tail);
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!(w.data_len, BIG);
        assert_eq!(w.size_from, SizeFrom::Unwrapped);
    }

    #[test]
    fn oversized_file_with_an_unexplained_size_runs_to_eof() {
        // SoX's placeholder (0x7FFFF000) left by a capture that was killed
        // before the header was rewritten: no multiple of 2^32 explains the
        // file length, so all the audio there is gets used, with a warning.
        let p = temp_path("fc_wav_placeholder");
        let hdr = riff_header(48_000, 16, 2, 0x7FFF_F000);
        write_sparse(&p, &hdr, hdr.len() as u64 + BIG, &[]);
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!(w.data_len, BIG);
        assert_eq!(w.size_from, SizeFrom::EndOfFile);
        assert!(w.size_note.as_deref().unwrap().contains("cannot be right"));
    }

    #[test]
    fn extensible_format_resolves_to_its_subformat() {
        let p = temp_path("fc_wav_ext");
        let mut v = b"RIFF\0\0\0\0WAVE".to_vec();
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&40u32.to_le_bytes());
        v.extend_from_slice(&0xFFFEu16.to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&48_000u32.to_le_bytes());
        v.extend_from_slice(&(48_000u32 * 6).to_le_bytes());
        v.extend_from_slice(&6u16.to_le_bytes());
        v.extend_from_slice(&24u16.to_le_bytes());
        v.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        v.extend_from_slice(&24u16.to_le_bytes()); // valid bits
        v.extend_from_slice(&3u32.to_le_bytes()); // channel mask
        v.extend_from_slice(&1u16.to_le_bytes()); // SubFormat: PCM
        v.extend_from_slice(&[0u8; 14]);
        v.extend_from_slice(b"data");
        v.extend_from_slice(&600u32.to_le_bytes());
        v.extend(std::iter::repeat(0u8).take(600));
        std::fs::write(&p, &v).unwrap();
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!((w.format_tag, w.pcm_tag), (0xFFFE, 1));
        assert_eq!(w.frames(), 100);
    }

    #[test]
    fn non_wave_files_are_rejected() {
        let p = temp_path("fc_wav_not");
        std::fs::write(&p, b"FORM....AIFF").unwrap();
        assert!(read_info(&p).is_err());
        cleanup(&p);
        assert!(is_wave_magic(b"RF64\xff\xff\xff\xffWAVE"));
        assert!(is_wave_magic(b"BW64\xff\xff\xff\xffWAVE"));
        assert!(!is_wave_magic(b"RIFF\0\0\0\0AVI "));
    }

    #[test]
    fn tag_chunks_after_an_unsized_data_chunk_are_not_audio() {
        // A writer that could not seek back (size 0 or 0xFFFFFFFF) but still
        // appended its tags: the audio ends where the chunk chain to the end
        // of the file begins, not at the end of the file.
        let mut list = b"LIST".to_vec();
        list.extend_from_slice(&12u32.to_le_bytes());
        list.extend_from_slice(b"INFOISFT\0\0\0\0");
        let mut id3 = b"id3 ".to_vec();
        id3.extend_from_slice(&5u32.to_le_bytes());
        id3.extend_from_slice(b"ID3\x04\0"); // odd size, pad byte left off
        for size in [0u32, u32::MAX] {
            let p = temp_path(&format!("fc_wav_unsized_tags_{size:x}"));
            let mut bytes = riff_header(48_000, 16, 2, size);
            bytes.extend((0..4000u32).map(|i| (i * 31) as u8));
            bytes.extend_from_slice(&list);
            bytes.extend_from_slice(&id3);
            std::fs::write(&p, &bytes).unwrap();
            let w = read_info(&p).unwrap();
            cleanup(&p);
            assert_eq!(w.data_len, 4000, "size {size:#x}");
            assert_eq!(w.size_from, SizeFrom::EndOfFile);
            assert!(w.size_note.as_deref().unwrap().contains("tag chunks"), "{:?}", w.size_note);
        }

        // Audio that merely contains a chunk id is still audio.
        let p = temp_path("fc_wav_unsized_fake_tag");
        let mut bytes = riff_header(48_000, 16, 2, 0);
        bytes.extend_from_slice(&[0u8; 1000]);
        bytes.extend_from_slice(b"LIST\x10\0\0\0");
        bytes.extend_from_slice(&[7u8; 2992]);
        std::fs::write(&p, &bytes).unwrap();
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!(w.data_len, 4000);
        assert!(w.size_note.as_deref().unwrap().contains("end of the file"));
    }

    #[test]
    fn fmt_after_data_is_read_and_flagged() {
        // Legal, rare, and SoX refuses it ("Could not find data chunk"): the
        // cutter feeds such a file itself.
        let p = temp_path("fc_wav_data_first");
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(4u32 + 8 + 4000 + 24).to_le_bytes());
        bytes.extend_from_slice(b"WAVEdata");
        bytes.extend_from_slice(&4000u32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 4000]);
        bytes.extend_from_slice(&fmt_chunk(48_000, 16, 2));
        std::fs::write(&p, &bytes).unwrap();
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!((w.data_offset, w.data_len, w.frames()), (20, 4000, 1000));
        assert!(w.fmt_after_data);
        assert!(!w.sox_reads_same_span());
        assert!(w.size_note.is_none());
    }

    #[test]
    fn an_empty_wav_is_not_called_unfinalized() {
        let p = temp_path("fc_wav_empty");
        std::fs::write(&p, riff_header(48_000, 16, 2, 0)).unwrap();
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!(w.data_len, 0);
        assert_eq!(w.size_from, SizeFrom::Header);
        assert!(w.size_note.is_none());
    }

    #[test]
    fn wave64_is_read_with_its_64_bit_size() {
        // Sony Wave64: GUID chunk ids, 64-bit sizes that count the 24-byte
        // chunk header. It was an "unsupported file type".
        let p = temp_path("fc_wav_w64");
        let mut bytes = w64_header(96_000, 24, 2, 6000, 6000 + 24);
        assert!(is_wave_magic(&bytes) && is_w64_magic(&bytes));
        let data_offset = bytes.len() as u64;
        bytes.extend_from_slice(&[0u8; 6000]);
        std::fs::write(&p, &bytes).unwrap();
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert!(w.w64 && !w.rf64);
        assert_eq!((w.pcm_tag, w.channels, w.sample_rate, w.bits), (1, 2, 96_000, 24));
        assert_eq!((w.data_offset, w.data_len), (data_offset, 6000));
        assert_eq!(w.frames(), 1000);
        assert_eq!(w.size_from, SizeFrom::Header);
        assert!(w.size_note.is_none());
        // SoX has no Wave64 reader: the cutter feeds it.
        assert!(!w.sox_reads_same_span());
    }

    #[test]
    fn wave64_past_4gib_reads_the_whole_capture() {
        let p = temp_path("fc_wav_w64_big");
        let hdr = w64_header(48_000, 16, 2, BIG, BIG + 24);
        write_sparse(&p, &hdr, hdr.len() as u64 + BIG, &[]);
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!(w.frames(), 1_200_000_000);
        assert!(w.size_note.is_none());
    }

    #[test]
    fn wave64_trailing_chunk_is_not_audio() {
        // The data chunk is padded to 8 bytes and another chunk follows.
        let p = temp_path("fc_wav_w64_tail");
        let mut bytes = w64_header(48_000, 16, 1, 1002, 1002 + 24);
        bytes.extend_from_slice(&[0u8; 1002]);
        bytes.extend_from_slice(&[0u8; 6]); // pad to 8
        bytes.extend_from_slice(b"list");
        bytes.extend_from_slice(&[0xF3, 0xAC, 0xD3, 0x11, 0x8C, 0xD1, 0x00, 0xC0, 0x4F, 0x8E, 0xDB, 0x8A]);
        bytes.extend_from_slice(&(24u64 + 8).to_le_bytes());
        bytes.extend_from_slice(&[0x41u8; 8]);
        std::fs::write(&p, &bytes).unwrap();
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!(w.data_len, 1002);
        assert_eq!(w.frames(), 501);
    }

    #[test]
    fn wave64_unfinalized_and_truncated_sizes_say_so() {
        // Never finalized: the data chunk size is 0.
        let p = temp_path("fc_wav_w64_zero");
        let mut bytes = w64_header(48_000, 16, 2, 0, 0);
        bytes.extend_from_slice(&[0u8; 4000]);
        std::fs::write(&p, &bytes).unwrap();
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!(w.frames(), 1000);
        assert_eq!(w.size_from, SizeFrom::EndOfFile);
        assert!(w.size_note.as_deref().unwrap().contains("unfinalized"));

        // Cut short: the header promises more than the file holds.
        let p = temp_path("fc_wav_w64_trunc");
        let mut bytes = w64_header(48_000, 16, 2, 8000, 8000 + 24);
        bytes.extend_from_slice(&[0u8; 4000]);
        std::fs::write(&p, &bytes).unwrap();
        let w = read_info(&p).unwrap();
        cleanup(&p);
        assert_eq!(w.frames(), 1000);
        assert!(w.size_note.as_deref().unwrap().contains("truncated"));
    }
}
