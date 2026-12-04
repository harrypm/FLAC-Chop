//! Sample-accurate frame location inside a native FLAC, by bisecting the file.
//!
//! FLAC frames are self-describing: every frame header carries its own frame
//! number (fixed-blocksize streams) or first-sample number (variable), guarded
//! by a CRC-8, and the whole frame ends in a CRC-16. So the frame that holds a
//! given sample can be found with ~30 small reads on a 100 GB capture, without
//! decoding anything and WITHOUT trusting STREAMINFO's `total_samples` — which
//! is exactly the field RF captures get wrong:
//!
//!  - it is only 36 bits wide, so every capture longer than 2^36 samples
//!    (57 min at 20 MSPS, 28.6 min at 40 MSPS) stores a wrapped value;
//!  - piped / interrupted writers leave it at 0;
//!  - the MISRC writer stores the count / 1000.
//!
//! SoX (libFLAC) refuses to seek past the declared total, so before this
//! module every cut that started past the wrap point produced a header-only
//! file, and every cut straddling it came up short. And claxon cannot seek at
//! all, so every cut of a true 12-bit capture decoded the file from sample 0
//! (a snippet one hour into a 40 MSPS tape decoded 144 billion samples first).
//!
//! Three consumers:
//!  - [`stream_from`] — the bytes of the file from the frame holding `target`
//!    on, behind a clean synthesized header (STREAMINFO total = unknown). SoX
//!    reads that from stdin for cuts the declared total would block; claxon
//!    reads it for 12-bit cuts.
//!  - [`tail_total`] — the exact stream length from the LAST complete frame:
//!    the instant replacement for scanning every frame header of an
//!    unfinalized capture (a whole-file read) just to learn its duration.
//!  - [`locate`] — the primitive both are built on.
//!
//! Robustness: a `0xFFF8` sync pattern inside compressed data is common, and
//! one that also passes the header CRC-8 turns up every few megabytes of RF
//! noise. A frame is therefore only accepted when its header fields agree
//! with STREAMINFO AND the next sequentially-numbered frame header follows at
//! a distance where this frame's CRC-16 checks out (or the frame runs exactly
//! to EOF with a valid CRC-16). A chance match of all of that is ~2^-40.

use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use crate::probe::{parse_frame_header, MAX_HEADER_LEN};

/// CRC-16 (polynomial x^16 + x^15 + x^2 + 1 = 0x8005, init 0) — the FLAC
/// frame footer checksum.
const CRC16_TABLE: [u16; 256] = make_crc16_table();

const fn make_crc16_table() -> [u16; 256] {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u16) << 8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000 != 0 { (c << 1) ^ 0x8005 } else { c << 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

#[inline]
fn crc16_update(mut c: u16, data: &[u8]) -> u16 {
    for &b in data {
        c = (c << 8) ^ CRC16_TABLE[((c >> 8) as u8 ^ b) as usize];
    }
    c
}

/// The stream facts the locator needs, read straight from the metadata chain.
#[derive(Debug, Clone)]
pub struct Geometry {
    /// Byte offset of the first audio frame.
    pub audio_offset: u64,
    pub file_size: u64,
    /// The raw 34-byte STREAMINFO body.
    pub streaminfo: [u8; 34],
    /// The first VORBIS_COMMENT block's payload, if the file has one (carried
    /// into the synthesized header so a piped cut keeps the source's tags,
    /// exactly like a cut SoX reads from the file).
    pub vorbis_comment: Option<Vec<u8>>,
    pub min_block: u32,
    pub max_block: u32,
    /// STREAMINFO max frame size in bytes (0 = unknown).
    pub max_frame: u32,
    pub sample_rate: u32,
    pub channels: u32,
    pub bits_per_sample: u32,
}

impl Geometry {
    /// A standalone stream header for the frames from a located frame on:
    /// `fLaC` + STREAMINFO with `total_samples` = 0 (unknown — the one value
    /// a decoder never trips over) and the MD5 cleared (it covers the whole
    /// original stream, not a tail of it) + the source's Vorbis comments.
    pub fn stream_header(&self) -> Vec<u8> {
        let mut si = self.streaminfo;
        let packed = u64::from_be_bytes([
            si[10], si[11], si[12], si[13], si[14], si[15], si[16], si[17],
        ]) & !((1u64 << 36) - 1);
        si[10..18].copy_from_slice(&packed.to_be_bytes());
        for b in &mut si[18..34] {
            *b = 0;
        }
        let mut out = b"fLaC".to_vec();
        let vc = self.vorbis_comment.as_deref().filter(|v| v.len() < (1 << 24));
        out.extend_from_slice(&[if vc.is_some() { 0x00 } else { 0x80 }, 0, 0, 34]);
        out.extend_from_slice(&si);
        if let Some(v) = vc {
            out.extend_from_slice(&[
                0x84,
                (v.len() >> 16) as u8,
                (v.len() >> 8) as u8,
                v.len() as u8,
            ]);
            out.extend_from_slice(v);
        }
        out
    }
}

/// Where a located frame starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameLoc {
    /// Byte offset of the frame in the file.
    pub offset: u64,
    /// Index (0-based, counted from the file's first frame) of the frame's
    /// first sample. Always <= the requested target.
    pub first_sample: u64,
    /// Samples in the frame.
    pub block: u32,
}

/// Parse the metadata chain: STREAMINFO (must be the first block), the first
/// VORBIS_COMMENT, and the offset of the first audio frame.
pub fn read_geometry(f: &mut File) -> Result<Geometry, String> {
    let file_size = f.metadata().map_err(|e| format!("stat failed: {e}"))?.len();
    f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).map_err(|e| e.to_string())?;
    if &magic != b"fLaC" {
        return Err("not a native FLAC stream (missing fLaC marker)".to_string());
    }
    let mut streaminfo: Option<[u8; 34]> = None;
    let mut vorbis_comment: Option<Vec<u8>> = None;
    let mut first = true;
    loop {
        let mut hdr = [0u8; 4];
        f.read_exact(&mut hdr)
            .map_err(|e| format!("truncated FLAC metadata: {e}"))?;
        let is_last = hdr[0] & 0x80 != 0;
        let kind = hdr[0] & 0x7f;
        let len = u64::from(u32::from_be_bytes([0, hdr[1], hdr[2], hdr[3]]));
        if first {
            if kind != 0 || len != 34 {
                return Err("the first FLAC metadata block is not a STREAMINFO".to_string());
            }
            let mut body = [0u8; 34];
            f.read_exact(&mut body)
                .map_err(|e| format!("truncated STREAMINFO: {e}"))?;
            streaminfo = Some(body);
            first = false;
        } else if kind == 4 && vorbis_comment.is_none() {
            let mut body = vec![0u8; len as usize];
            f.read_exact(&mut body)
                .map_err(|e| format!("truncated VORBIS_COMMENT: {e}"))?;
            vorbis_comment = Some(body);
        } else {
            f.seek(SeekFrom::Current(len as i64))
                .map_err(|e| e.to_string())?;
        }
        if is_last {
            break;
        }
    }
    let audio_offset = f.stream_position().map_err(|e| e.to_string())?;
    let si = streaminfo.ok_or("FLAC stream has no STREAMINFO")?;
    let packed = u64::from_be_bytes([
        si[10], si[11], si[12], si[13], si[14], si[15], si[16], si[17],
    ]);
    Ok(Geometry {
        audio_offset,
        file_size,
        streaminfo: si,
        vorbis_comment,
        min_block: u32::from(u16::from_be_bytes([si[0], si[1]])),
        max_block: u32::from(u16::from_be_bytes([si[2], si[3]])),
        max_frame: u32::from_be_bytes([0, si[7], si[8], si[9]]),
        sample_rate: (packed >> 44) as u32,
        channels: ((packed >> 41) & 0x7) as u32 + 1,
        bits_per_sample: ((packed >> 36) & 0x1f) as u32 + 1,
    })
}

/// One confirmed frame.
#[derive(Debug, Clone, Copy)]
struct Frame {
    offset: u64,
    /// Offset just past the frame (the next frame's start, or EOF).
    end: u64,
    /// The header's frame number (fixed-blocksize) or first-sample number
    /// (variable-blocksize).
    number: u64,
    variable: bool,
    block: u32,
}

/// A sliding in-memory view of the file: `get(off, len)` returns the bytes
/// from `off` (up to `len`, fewer at EOF), reading only what is not already
/// buffered. Sequential frame walks and the bisect's scattered probes both
/// stay cheap — nothing is ever read twice in a row.
struct Win<'a> {
    f: &'a mut File,
    size: u64,
    base: u64,
    buf: Vec<u8>,
}

impl<'a> Win<'a> {
    const CHUNK: usize = 256 * 1024;
    /// Buffered bytes kept behind the read position before they are dropped.
    const KEEP: usize = 4 << 20;

    fn new(f: &'a mut File, size: u64) -> Self {
        Self { f, size, base: 0, buf: Vec::new() }
    }

    fn get(&mut self, off: u64, len: usize) -> Result<&[u8], String> {
        if off >= self.size {
            return Ok(&[]);
        }
        let buffered_end = self.base + self.buf.len() as u64;
        if off < self.base || off > buffered_end {
            // Not contiguous with the buffer: start over at `off`.
            self.base = off;
            self.buf.clear();
        } else if (off - self.base) as usize > Self::KEEP {
            // A long forward walk: drop the stale prefix.
            self.buf.drain(..(off - self.base) as usize);
            self.base = off;
        }
        let want_end = off.saturating_add(len as u64).min(self.size);
        let mut have_end = self.base + self.buf.len() as u64;
        if have_end < want_end {
            let need = (want_end - have_end) as usize;
            let grow = need.max(Self::CHUNK).min((self.size - have_end) as usize);
            self.f
                .seek(SeekFrom::Start(have_end))
                .map_err(|e| format!("seek failed: {e}"))?;
            let old = self.buf.len();
            self.buf.resize(old + grow, 0);
            let mut got = 0usize;
            while got < grow {
                let n = self
                    .f
                    .read(&mut self.buf[old + got..])
                    .map_err(|e| format!("read failed: {e}"))?;
                if n == 0 {
                    break; // the file shrank under us: serve what exists
                }
                got += n;
            }
            self.buf.truncate(old + got);
            have_end = self.base + self.buf.len() as u64;
        }
        let start = (off - self.base) as usize;
        let end = (want_end.min(have_end) - self.base) as usize;
        Ok(&self.buf[start..end.max(start)])
    }
}

/// Do the header's channel-assignment and sample-size codes agree with
/// STREAMINFO? (`parse_frame_header` already validated the encodings and the
/// CRC-8; this rejects headers that are well-formed but belong to no frame of
/// THIS stream — the cheap half of the false-sync defence.)
fn header_matches_stream(w: &[u8], g: &Geometry) -> bool {
    if w.len() < 4 {
        return false;
    }
    let chan = w[3] >> 4;
    let channels = if chan <= 7 { u32::from(chan) + 1 } else { 2 };
    if channels != g.channels {
        return false;
    }
    let bps = match (w[3] & 0x0E) >> 1 {
        0b000 => g.bits_per_sample, // "get from STREAMINFO"
        0b001 => 8,
        0b010 => 12,
        0b100 => 16,
        0b101 => 20,
        0b110 => 24,
        _ => return false,
    };
    bps == g.bits_per_sample
}

/// Upper bound on a frame's byte length: the verbatim worst case (every
/// subframe stored raw, +1 bit for a side channel) plus header/footer slack,
/// or STREAMINFO's own max frame size when that is larger.
fn max_frame_len(g: &Geometry, block: u32) -> usize {
    let per_channel = 2 + (u64::from(block) * (u64::from(g.bits_per_sample) + 1) + 7) / 8;
    let verbatim = 16 + u64::from(g.channels) * per_channel + 2;
    (verbatim.max(u64::from(g.max_frame)) + 64) as usize
}

/// Confirm a frame that starts exactly at `off`: a valid header for this
/// stream (optionally with the expected number), followed — at a distance
/// where this frame's CRC-16 checks out — by the next sequential frame header,
/// or running exactly to EOF with a valid CRC-16.
fn confirm_at(
    win: &mut Win<'_>,
    g: &Geometry,
    off: u64,
    expect: Option<(u64, bool)>,
) -> Result<Option<Frame>, String> {
    let size = win.size;
    let (block, hlen, number, variable) = {
        let head = win.get(off, MAX_HEADER_LEN)?;
        match parse_frame_header(head) {
            Some((bs, hlen, number, variable)) if header_matches_stream(head, g) => {
                (u32::from(bs), hlen, number, variable)
            }
            _ => return Ok(None),
        }
    };
    if let Some((n, v)) = expect {
        if number != n || variable != v {
            return Ok(None);
        }
    }
    let next_number = if variable { number + u64::from(block) } else { number + 1 };
    let bound = max_frame_len(g, block);
    let data = win.get(off, bound + MAX_HEADER_LEN + 2)?;
    let at_eof = off + data.len() as u64 >= size;

    // The CRC-16 runs incrementally as the scan advances: each candidate end
    // only extends it, so a frame is checksummed once however many candidate
    // ends it holds.
    let mut crc = 0u16;
    let mut crc_pos = 0usize;
    // The smallest possible frame is header + one subframe byte + CRC-16.
    let mut q = hlen + 3;
    while q + 2 <= data.len() && q <= bound {
        if data[q] == 0xFF && (data[q + 1] & 0xFE) == 0xF8 {
            if let Some((_, _, n2, v2)) = parse_frame_header(&data[q..]) {
                if v2 == variable && n2 == next_number && header_matches_stream(&data[q..], g) {
                    crc = crc16_update(crc, &data[crc_pos..q - 2]);
                    crc_pos = q - 2;
                    if crc == u16::from_be_bytes([data[q - 2], data[q - 1]]) {
                        return Ok(Some(Frame {
                            offset: off,
                            end: off + q as u64,
                            number,
                            variable,
                            block,
                        }));
                    }
                }
            }
        }
        q += 1;
    }
    // No following header. Away from the end of the file that means a false
    // sync (or a damaged stream); within one frame of EOF it is the LAST frame
    // of the file, which has no successor to vouch for it.
    if at_eof && data.len() >= hlen + 3 {
        let last = Frame { offset: off, end: size, number, variable, block };
        // The clean case: the frame runs exactly to EOF.
        if data.len() <= bound + 2 {
            let body_end = data.len() - 2;
            if crc16_update(crc, &data[crc_pos..body_end])
                == u16::from_be_bytes([data[body_end], data[body_end + 1]])
            {
                return Ok(Some(last));
            }
        }
        // Otherwise something trails it (an appended tag, padding, junk).
        // Where the frame ends is then only knowable by decoding it, which
        // also checks its CRC-16: a frame that decodes is real, a truncated
        // one (an interrupted capture) is not.
        if decodes_as_one_frame(data, block) {
            return Ok(Some(last));
        }
    }
    Ok(None)
}

/// True when `data` starts with one complete, CRC-valid FLAC frame of `block`
/// samples (whatever follows it).
fn decodes_as_one_frame(data: &[u8], block: u32) -> bool {
    let input = claxon::input::BufferedReader::new(Cursor::new(data));
    let mut frames = claxon::frame::FrameReader::new(input);
    matches!(frames.read_next_or_eof(Vec::new()), Ok(Some(b)) if b.duration() == block)
}

/// The first confirmed frame that starts in `[from, limit)`.
fn find_at_or_after(
    win: &mut Win<'_>,
    g: &Geometry,
    from: u64,
    limit: u64,
) -> Result<Option<Frame>, String> {
    let size = win.size;
    let limit = limit.min(size);
    let mut pos = from;
    let mut cands: Vec<usize> = Vec::new();
    while pos < limit {
        cands.clear();
        let step;
        {
            let chunk = win.get(pos, Win::CHUNK + MAX_HEADER_LEN)?;
            if chunk.len() < 2 {
                return Ok(None);
            }
            let at_eof = pos + chunk.len() as u64 >= size;
            // Leave a header's worth of bytes for the next round unless this
            // is the end of the file (a header split across two reads would
            // otherwise be judged on a truncated view).
            let scan = if at_eof {
                chunk.len() - 1
            } else {
                chunk.len().saturating_sub(MAX_HEADER_LEN).max(1)
            };
            let scan = scan.min((limit - pos) as usize);
            for i in 0..scan {
                if chunk[i] == 0xFF
                    && (chunk[i + 1] & 0xFE) == 0xF8
                    && parse_frame_header(&chunk[i..]).is_some()
                    && header_matches_stream(&chunk[i..], g)
                {
                    cands.push(i);
                }
            }
            step = scan;
        }
        for &i in &cands {
            if let Some(fr) = confirm_at(win, g, pos + i as u64, None)? {
                return Ok(Some(fr));
            }
        }
        pos += step as u64;
    }
    Ok(None)
}

/// Below this byte span the bisect hands over to a frame-by-frame walk.
const LINEAR_SPAN: u64 = 1 << 20;

/// The shared front half of [`locate`] / [`tail_total`]: geometry, the first
/// frame, and the stream's sample-position function.
struct Stream<'a> {
    g: Geometry,
    win: Win<'a>,
    first: Frame,
    /// Nominal block size of a fixed-blocksize stream (frame number -> sample).
    fixed_block: u64,
    /// Header sample position of the file's first frame (0 for a whole
    /// stream; non-zero for a file that was cut out of one frame-for-frame).
    base: u64,
}

impl<'a> Stream<'a> {
    fn open(f: &'a mut File) -> Result<Self, String> {
        let g = read_geometry(f)?;
        if g.audio_offset >= g.file_size {
            return Err("the FLAC holds no audio frames".to_string());
        }
        let mut win = Win::new(f, g.file_size);
        let first = confirm_at(&mut win, &g, g.audio_offset, None)?
            .ok_or("no valid FLAC frame at the start of the audio data")?;
        // A fixed-blocksize stream numbers its frames; the sample position is
        // number x the stream's block size (STREAMINFO min == max), or the
        // first frame's own size when STREAMINFO does not pin one.
        let fixed_block = if g.min_block == g.max_block && g.min_block > 0 {
            u64::from(g.min_block)
        } else {
            u64::from(first.block)
        };
        let mut s = Self { g, win, first, fixed_block, base: 0 };
        s.base = s.header_pos(&first);
        Ok(s)
    }

    fn header_pos(&self, fr: &Frame) -> u64 {
        if fr.variable {
            fr.number
        } else {
            fr.number.saturating_mul(self.fixed_block)
        }
    }

    /// Sample index of a frame's first sample, counted from the file's first
    /// frame. Err when the numbering runs backwards (not one coherent stream).
    fn rel(&self, fr: &Frame) -> Result<u64, String> {
        self.header_pos(fr).checked_sub(self.base).ok_or_else(|| {
            format!(
                "FLAC frame numbering runs backwards at byte {} (not a single coherent stream)",
                fr.offset
            )
        })
    }

    fn next(&mut self, cur: &Frame) -> Result<Option<Frame>, String> {
        if cur.end >= self.g.file_size {
            return Ok(None);
        }
        let expect = if cur.variable {
            cur.number + u64::from(cur.block)
        } else {
            cur.number + 1
        };
        confirm_at(&mut self.win, &self.g, cur.end, Some((expect, cur.variable)))
    }
}

/// Find the frame holding sample `target` (0-based, counted from the file's
/// first frame). Err when `target` lies past the last complete frame or the
/// stream cannot be walked.
pub fn locate(path: &Path, target: u64) -> Result<(Geometry, FrameLoc), String> {
    let mut f = File::open(path).map_err(|e| format!("open failed: {e}"))?;
    let mut s = Stream::open(&mut f)?;
    let mut lo = s.first;
    let mut hi_off = s.g.file_size;
    while hi_off - lo.offset > LINEAR_SPAN {
        let mid = lo.offset + (hi_off - lo.offset) / 2;
        match find_at_or_after(&mut s.win, &s.g, mid, hi_off)? {
            // Every frame starting at or after `mid` starts at or after this
            // one, so when it is past the target the upper half is out.
            Some(fr) if s.rel(&fr)? <= target => lo = fr,
            _ => hi_off = mid,
        }
    }
    let mut cur = lo;
    loop {
        let first_sample = s.rel(&cur)?;
        if target < first_sample + u64::from(cur.block) {
            let loc = FrameLoc { offset: cur.offset, first_sample, block: cur.block };
            return Ok((s.g, loc));
        }
        match s.next(&cur)? {
            Some(n) => cur = n,
            None => {
                return Err(format!(
                    "sample {target} is past the end of the stream ({} samples in complete frames)",
                    first_sample + u64::from(cur.block)
                ))
            }
        }
    }
}

/// The exact number of samples in the file's complete frames, from the LAST
/// one's header — ~30 small reads instead of walking every frame header of
/// the file. A trailing partial frame (an interrupted capture) is not counted:
/// no decoder can read it, so counting it would plan cuts past the playable
/// end.
pub fn tail_total(path: &Path) -> Result<u64, String> {
    let mut f = File::open(path).map_err(|e| format!("open failed: {e}"))?;
    let mut s = Stream::open(&mut f)?;
    let mut lo = s.first;
    let mut hi_off = s.g.file_size;
    while hi_off - lo.offset > LINEAR_SPAN {
        let mid = lo.offset + (hi_off - lo.offset) / 2;
        match find_at_or_after(&mut s.win, &s.g, mid, hi_off)? {
            Some(fr) => {
                // The positions must rise with the offsets, or this is not
                // one coherent stream and the tail says nothing about the sum.
                if s.rel(&fr)? < s.rel(&lo)? {
                    return Err(format!(
                        "FLAC frame numbering is not monotonic near byte {}",
                        fr.offset
                    ));
                }
                lo = fr;
            }
            None => hi_off = mid,
        }
    }
    let mut cur = lo;
    while let Some(n) = s.next(&cur)? {
        cur = n;
    }
    Ok(s.rel(&cur)? + u64::from(cur.block))
}

/// The file's audio from the frame holding `target` on, behind a clean
/// synthesized header ([`Geometry::stream_header`]): a complete, standalone
/// FLAC byte stream any decoder reads front to back.
pub type FrameStream = std::io::Chain<Cursor<Vec<u8>>, BufReader<File>>;

/// Open [`FrameStream`] at the frame holding `target`. The caller skips
/// `target - loc.first_sample` samples (always less than one block) to land
/// exactly on `target`.
pub fn stream_from(path: &Path, target: u64) -> Result<(FrameStream, FrameLoc, Geometry), String> {
    let (g, loc) = locate(path, target)?;
    let mut f = File::open(path).map_err(|e| format!("open failed: {e}"))?;
    f.seek(SeekFrom::Start(loc.offset))
        .map_err(|e| format!("seek failed: {e}"))?;
    let stream = Cursor::new(g.stream_header()).chain(BufReader::with_capacity(1 << 20, f));
    Ok((stream, loc, g))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod testutil {
    //! Synthetic native-FLAC builder: 8-bit mono frames whose sample values
    //! are a known function of the sample index, so any cut can be checked
    //! sample-for-sample. Constant subframes make a stream of billions of
    //! samples a few megabytes (the only way to test the 2^36 wrap for real);
    //! verbatim subframes carry arbitrary bytes (false-sync torture).
    use super::*;

    const CRC8_TABLE: [u8; 256] = make_crc8_table();
    const fn make_crc8_table() -> [u8; 256] {
        let mut t = [0u8; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u8;
            let mut k = 0;
            while k < 8 {
                c = if c & 0x80 != 0 { (c << 1) ^ 0x07 } else { c << 1 };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    }
    fn crc8(data: &[u8]) -> u8 {
        let mut c = 0u8;
        for &b in data {
            c = CRC8_TABLE[(c ^ b) as usize];
        }
        c
    }

    fn push_utf8(out: &mut Vec<u8>, n: u64) {
        if n < 0x80 {
            out.push(n as u8);
            return;
        }
        let bits = 64 - n.leading_zeros();
        let size: usize = match bits {
            0..=11 => 2,
            12..=16 => 3,
            17..=21 => 4,
            22..=26 => 5,
            27..=31 => 6,
            _ => 7,
        };
        let first: u8 = match size {
            2 => 0xC0,
            3 => 0xE0,
            4 => 0xF0,
            5 => 0xF8,
            6 => 0xFC,
            _ => 0xFE,
        };
        out.push(first | (n >> (6 * (size - 1))) as u8);
        for k in (0..size - 1).rev() {
            out.push(0x80 | ((n >> (6 * k)) & 0x3F) as u8);
        }
    }

    /// The value every sample of constant frame `frame` holds.
    pub fn frame_value(frame: u64) -> i32 {
        (frame % 251) as i32 - 125
    }

    /// What to build.
    #[derive(Clone)]
    pub struct Spec {
        /// Samples in the stream.
        pub total: u64,
        /// Block size (fixed streams) / the cycle of sizes (variable).
        pub blocks: Vec<u32>,
        /// Variable-blocksize stream (sample numbers in the headers).
        pub variable: bool,
        /// Header (kHz-convention) sample rate.
        pub rate: u32,
        /// STREAMINFO total_samples to declare (masked to 36 bits).
        pub declared: u64,
        /// Frame number of the first frame (a file cut out of a stream).
        pub first_number: u64,
        /// Vorbis comments ("KEY=value"); None = no VORBIS_COMMENT block.
        pub comments: Option<Vec<String>>,
        /// Verbatim subframes carrying `fill(sample_index)` instead of
        /// constant ones.
        pub verbatim: Option<fn(u64) -> u8>,
    }

    impl Spec {
        pub fn fixed(total: u64, block: u32) -> Self {
            Self {
                total,
                blocks: vec![block],
                variable: false,
                rate: 20_000,
                declared: total,
                first_number: 0,
                comments: None,
                verbatim: None,
            }
        }
    }

    /// Build the stream. Returns (bytes, frame start offsets).
    pub fn build(spec: &Spec) -> (Vec<u8>, Vec<u64>) {
        let mut out = b"fLaC".to_vec();
        let mut si = [0u8; 34];
        let (minb, maxb) = (
            *spec.blocks.iter().min().unwrap(),
            *spec.blocks.iter().max().unwrap(),
        );
        si[0..2].copy_from_slice(&(minb as u16).to_be_bytes());
        si[2..4].copy_from_slice(&(maxb as u16).to_be_bytes());
        let packed: u64 = (u64::from(spec.rate) << 44)
            | (7u64 << 36) // mono, 8 bits per sample
            | (spec.declared & ((1u64 << 36) - 1));
        si[10..18].copy_from_slice(&packed.to_be_bytes());
        out.extend_from_slice(&[if spec.comments.is_some() { 0x00 } else { 0x80 }, 0, 0, 34]);
        out.extend_from_slice(&si);
        if let Some(comments) = &spec.comments {
            let mut vc = Vec::new();
            vc.extend_from_slice(&5u32.to_le_bytes());
            vc.extend_from_slice(b"synth");
            vc.extend_from_slice(&(comments.len() as u32).to_le_bytes());
            for c in comments {
                vc.extend_from_slice(&(c.len() as u32).to_le_bytes());
                vc.extend_from_slice(c.as_bytes());
            }
            out.extend_from_slice(&[0x84, (vc.len() >> 16) as u8, (vc.len() >> 8) as u8, vc.len() as u8]);
            out.extend_from_slice(&vc);
        }
        let mut offsets = Vec::new();
        let mut done = 0u64;
        let mut idx = 0u64;
        let mut fr = Vec::new();
        while done < spec.total {
            let nominal = u64::from(spec.blocks[(idx % spec.blocks.len() as u64) as usize]);
            let this = nominal.min(spec.total - done);
            offsets.push(out.len() as u64);
            fr.clear();
            fr.extend_from_slice(&[0xFF, if spec.variable { 0xF9 } else { 0xF8 }]);
            fr.push(0x70); // block size: 16-bit (size - 1) follows; rate from STREAMINFO
            fr.push(0x02); // mono, 8 bits per sample
            push_utf8(&mut fr, if spec.variable { done } else { spec.first_number + idx });
            fr.extend_from_slice(&((this - 1) as u16).to_be_bytes());
            let h = crc8(&fr);
            fr.push(h);
            match spec.verbatim {
                Some(fill) => {
                    fr.push(0x02); // verbatim subframe, no wasted bits
                    for k in 0..this {
                        fr.push(fill(done + k));
                    }
                }
                None => {
                    fr.push(0x00); // constant subframe, no wasted bits
                    fr.push(frame_value(idx) as i8 as u8);
                }
            }
            let c = crc16_update(0, &fr);
            fr.extend_from_slice(&c.to_be_bytes());
            out.extend_from_slice(&fr);
            done += this;
            idx += 1;
        }
        (out, offsets)
    }

    /// Write `bytes` to a uniquely-named temp file.
    pub fn write_temp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("{name}-{}.flac", std::process::id()));
        std::fs::write(&p, bytes).unwrap();
        p
    }

    /// Expected sample values of `[start, start + len)` for a fixed-blocksize
    /// constant-frame stream.
    pub fn expected_constant(start: u64, len: u64, block: u32) -> Vec<i32> {
        (start..start + len)
            .map(|i| frame_value(i / u64::from(block)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;

    #[test]
    fn locates_every_kind_of_position_in_a_fixed_stream() {
        // 300 frames of 4096 + a short last frame; far more than LINEAR_SPAN
        // would need, so shrink nothing: the bisect + walk both run.
        let block = 4096u32;
        let total = 300 * 4096 + 1234;
        let (bytes, offsets) = build(&Spec::fixed(total, block));
        let p = write_temp("fc_seek_fixed", &bytes);
        for target in [
            0u64,
            1,
            4095,
            4096,
            4097,
            150 * 4096 + 7,
            299 * 4096 + 4095,
            300 * 4096,
            total - 1,
        ] {
            let (_, loc) = locate(&p, target).unwrap();
            let frame = target / u64::from(block);
            assert_eq!(loc.first_sample, frame * u64::from(block), "target {target}");
            assert_eq!(loc.offset, offsets[frame as usize], "target {target}");
            assert!(target < loc.first_sample + u64::from(loc.block));
        }
        // The short last frame reports its real size.
        let (_, last) = locate(&p, total - 1).unwrap();
        assert_eq!(last.block, 1234);
        // One past the end is an error, not a clamp.
        let e = locate(&p, total).unwrap_err();
        assert!(e.contains("past the end"), "got: {e}");
        assert_eq!(tail_total(&p).unwrap(), total);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn bisects_a_stream_longer_than_the_linear_span() {
        // Verbatim frames make the file big enough (5 MiB) for the bisect to
        // run for real. The fill deliberately embeds fake sync patterns.
        fn fill(i: u64) -> u8 {
            match i % 97 {
                0 => 0xFF,
                1 => 0xF8,
                _ => (i.wrapping_mul(2654435761) >> 7) as u8,
            }
        }
        let block = 4096u32;
        let total = 1300 * 4096 + 17;
        let mut spec = Spec::fixed(total, block);
        spec.verbatim = Some(fill);
        let (bytes, offsets) = build(&spec);
        assert!(bytes.len() as u64 > 4 * LINEAR_SPAN);
        let p = write_temp("fc_seek_bisect", &bytes);
        for target in [0u64, 4096 * 650 + 3, 4096 * 1299 + 4000, total - 1, 4096 * 37] {
            let (_, loc) = locate(&p, target).unwrap();
            let frame = (target / u64::from(block)) as usize;
            assert_eq!(loc.offset, offsets[frame], "target {target}");
            assert_eq!(loc.first_sample, frame as u64 * u64::from(block));
        }
        assert_eq!(tail_total(&p).unwrap(), total);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn a_fake_next_header_inside_a_frame_cannot_end_it_early() {
        // Frame 1's payload contains a byte-perfect copy of frame 2's real
        // header (valid CRC-8, the right sequential number). Only the CRC-16
        // tells the fake end from the real one.
        let block = 4096u32;
        let total = 6 * 4096;
        let (plain, offsets) = build(&Spec::fixed(total, block));
        let hdr2: Vec<u8> = plain[offsets[2] as usize..offsets[2] as usize + 8].to_vec();
        static FAKE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        let _ = FAKE.set(hdr2);
        fn fill(i: u64) -> u8 {
            let fake = FAKE.get().unwrap();
            let k = i.wrapping_sub(4096 + 1000); // 1000 bytes into frame 1
            if (k as usize) < fake.len() {
                fake[k as usize]
            } else {
                (i % 200) as u8
            }
        }
        let mut spec = Spec::fixed(total, block);
        spec.verbatim = Some(fill);
        let (bytes, offs) = build(&spec);
        let p = write_temp("fc_seek_fakehdr", &bytes);
        for frame in 0..6u64 {
            let (_, loc) = locate(&p, frame * 4096 + 5).unwrap();
            assert_eq!(loc.offset, offs[frame as usize], "frame {frame}");
        }
        assert_eq!(tail_total(&p).unwrap(), total);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn variable_blocksize_streams_use_their_sample_numbers() {
        let mut spec = Spec::fixed(0, 0);
        spec.blocks = vec![4096, 1152, 2304, 576];
        spec.variable = true;
        spec.total = 500 * (4096 + 1152 + 2304 + 576) + 99;
        spec.declared = spec.total;
        let (bytes, offsets) = build(&spec);
        let p = write_temp("fc_seek_var", &bytes);
        // Rebuild the frame start samples the way the builder laid them out.
        let mut starts = Vec::new();
        let (mut s, mut i) = (0u64, 0usize);
        while s < spec.total {
            starts.push(s);
            s += u64::from(spec.blocks[i % 4]).min(spec.total - s);
            i += 1;
        }
        for target in [0u64, 4096, 4096 + 1151, 123_456, spec.total / 2, spec.total - 1] {
            let (_, loc) = locate(&p, target).unwrap();
            let idx = starts.partition_point(|&st| st <= target) - 1;
            assert_eq!(loc.first_sample, starts[idx], "target {target}");
            assert_eq!(loc.offset, offsets[idx], "target {target}");
        }
        assert_eq!(tail_total(&p).unwrap(), spec.total);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn a_file_cut_out_of_a_stream_counts_from_its_own_first_frame() {
        // Frames numbered from 5000 (a frame-for-frame excerpt): positions
        // are relative to the file, not to the stream it came from.
        let block = 4096u32;
        let mut spec = Spec::fixed(40 * 4096 + 5, block);
        spec.first_number = 5000;
        let (bytes, offsets) = build(&spec);
        let p = write_temp("fc_seek_midstream", &bytes);
        let (_, loc) = locate(&p, 4096 * 17 + 9).unwrap();
        assert_eq!(loc.first_sample, 4096 * 17);
        assert_eq!(loc.offset, offsets[17]);
        assert_eq!(tail_total(&p).unwrap(), spec.total);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn tail_total_ignores_a_truncated_last_frame_and_trailing_junk() {
        let block = 4096u32;
        fn fill(i: u64) -> u8 {
            (i.wrapping_mul(40503) >> 3) as u8
        }
        let mut spec = Spec::fixed(50 * 4096, block);
        spec.verbatim = Some(fill);
        let (bytes, offsets) = build(&spec);
        // An interrupted capture: the last frame is cut off mid-payload.
        let cut = offsets[49] as usize + 1500;
        let p = write_temp("fc_seek_trunc", &bytes[..cut]);
        assert_eq!(tail_total(&p).unwrap(), 49 * 4096);
        // The truncated frame cannot be located either.
        assert!(locate(&p, 49 * 4096 + 1).is_err());
        let (_, loc) = locate(&p, 49 * 4096 - 1).unwrap();
        assert_eq!(loc.first_sample, 48 * 4096);
        let _ = std::fs::remove_file(&p);
        // Junk appended after a complete stream is not a frame.
        let mut junk = bytes.clone();
        junk.extend_from_slice(&[0xFF, 0xF8, 0x70, 0x02, 0x00, 0x12, 0x34, 0x56, 0x78]);
        let p = write_temp("fc_seek_junk", &junk);
        assert_eq!(tail_total(&p).unwrap(), 50 * 4096);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn stream_from_decodes_exactly_from_the_located_frame() {
        // claxon reads the synthesized stream and yields the right samples —
        // with a STREAMINFO total that is wrapped nonsense in the source.
        let block = 4096u32;
        let total = 200 * 4096 + 77;
        let mut spec = Spec::fixed(total, block);
        spec.declared = 12_345; // a lie; the located stream must not care
        spec.comments = Some(vec!["PROJECT=seek".to_string()]);
        let (bytes, _) = build(&spec);
        let p = write_temp("fc_seek_stream", &bytes);
        for (start, len) in [(0u64, 10u64), (4096 * 123 + 4000, 5000), (total - 9, 9)] {
            let (stream, loc, geom) = stream_from(&p, start).unwrap();
            assert!(geom.vorbis_comment.is_some());
            let mut reader = claxon::FlacReader::new(stream).unwrap();
            assert_eq!(reader.streaminfo().samples, None, "total must read as unknown");
            let got: Vec<i32> = reader
                .samples()
                .skip((start - loc.first_sample) as usize)
                .take(len as usize)
                .map(|s| s.unwrap())
                .collect();
            assert_eq!(got, expected_constant(start, len, block), "start {start}");
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn non_flac_and_frameless_files_are_clean_errors() {
        let p = std::env::temp_dir().join(format!("fc_seek_notflac-{}.bin", std::process::id()));
        std::fs::write(&p, b"RIFFxxxxWAVE").unwrap();
        assert!(locate(&p, 0).unwrap_err().contains("fLaC"));
        assert!(tail_total(&p).is_err());
        // Header only, no frames.
        let (bytes, offsets) = build(&Spec::fixed(4096, 4096));
        std::fs::write(&p, &bytes[..offsets[0] as usize]).unwrap();
        assert!(locate(&p, 0).unwrap_err().contains("no audio frames"));
        let _ = std::fs::remove_file(&p);
    }
}
