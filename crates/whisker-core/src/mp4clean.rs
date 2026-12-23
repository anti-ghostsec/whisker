//! Metadata removal for MP4-family files (MP4, MOV, M4A, M4V, 3GP) that
//! needs no copy of the file: what describes the media (the `moov` box) is
//! small, so it's read and cleaned in memory, and the media itself is read
//! straight from the original as it's sent, with the parts that belong to
//! dropped tracks read as zeros. Nothing is written anywhere, so a 2 GB
//! video leaves no cleaned copy on the disk (and needs no ffmpeg).
//!
//! Everything keeps its size and place, so the pictures and sound are
//! byte for byte where the file says they are. What's taken out:
//! - every box not known to be needed (`udta`, `meta`, `uuid`, `XMP_`,
//!   Microsoft's `Xtra` and anything else) becomes `free`, filled with zeros;
//! - the creation and change times in `mvhd`, `tkhd` and `mdhd`;
//! - the handler names (a phone's or app's name for its tracks);
//! - tracks that are neither pictures, sound nor subtitles (phones keep
//!   location, sensor readings and camera data in them), with their data;
//! - for sound (`!video`), every track but the sound.
//!
//! Fragmented files (`moof`) aren't handled: `None`, and ffmpeg is used.

use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;

/// Biggest `moov` read into memory (a long video's is a few MB).
const MAX_MOOV: u64 = 64 << 20;

/// What a cleaned file is made of, in order.
#[derive(Debug, Clone, PartialEq)]
enum Piece {
    /// Bytes made here (cleaned boxes, renamed headers).
    Mem(Vec<u8>),
    /// Bytes of the original, from `at`.
    Copy { at: u64, len: u64 },
    Zero(u64),
}

/// How to read a cleaned copy of a file without making one.
#[derive(Debug, Clone)]
pub struct Plan {
    pieces: Vec<Piece>,
    len: u64,
}

impl Plan {
    /// The cleaned file's length: the original's.
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The cleaned file, read from `src` (the original) front to back.
    pub fn reader<S: Read + Seek>(self: std::sync::Arc<Self>, src: S) -> Reader<S> {
        Reader { plan: self, src, piece: 0, done: 0, sought: false }
    }

    /// The cleaned file, whole, from the original in memory.
    pub fn apply(&self, src: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(self.len as usize);
        std::sync::Arc::new(self.clone()).reader(io::Cursor::new(src)).read_to_end(&mut out)?;
        Ok(out)
    }
}

/// [`Plan::reader`].
pub struct Reader<S> {
    plan: std::sync::Arc<Plan>,
    src: S,
    piece: usize,
    /// How much of the current piece has been read.
    done: u64,
    /// Whether `src` is at the current piece's place.
    sought: bool,
}

impl<S: Read + Seek> Read for Reader<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let Some(piece) = self.plan.pieces.get(self.piece) else { return Ok(0) };
            let size = match piece {
                Piece::Mem(b) => b.len() as u64,
                Piece::Copy { len, .. } | Piece::Zero(len) => *len,
            };
            if self.done >= size || buf.is_empty() {
                if buf.is_empty() {
                    return Ok(0);
                }
                self.piece += 1;
                self.done = 0;
                self.sought = false;
                continue;
            }
            let n = (size - self.done).min(buf.len() as u64) as usize;
            match piece {
                Piece::Mem(b) => buf[..n].copy_from_slice(&b[self.done as usize..self.done as usize + n]),
                Piece::Zero(_) => buf[..n].fill(0),
                Piece::Copy { at, .. } => {
                    if !self.sought {
                        self.src.seek(SeekFrom::Start(at + self.done))?;
                        self.sought = true;
                    }
                    let got = self.src.read(&mut buf[..n])?;
                    if got == 0 {
                        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the file got shorter"));
                    }
                    self.done += got as u64;
                    return Ok(got);
                }
            }
            self.done += n as u64;
            return Ok(n);
        }
    }
}

/// A box at the top level of the file.
struct TopBox {
    kind: [u8; 4],
    at: u64,
    head: u64,
    size: u64,
}

/// Whether the file's name says it's one of the MP4 family.
pub fn handles(ext: &str) -> bool {
    matches!(ext, "mp4" | "m4v" | "mov" | "qt" | "m4a" | "3gp" | "3gpp" | "3g2")
}

/// Plans the cleaning of the file read from `src` (`video`: pictures are
/// kept, else only sound). `None` when it isn't an MP4-family file this
/// can clean.
pub fn plan<S: Read + Seek>(src: &mut S, video: bool) -> Option<Plan> {
    let len = src.seek(SeekFrom::End(0)).ok()?;
    let mut boxes = Vec::new();
    let mut at = 0u64;
    while at < len {
        if len - at < 8 {
            return None;
        }
        let mut head = [0u8; 16];
        src.seek(SeekFrom::Start(at)).ok()?;
        src.read_exact(&mut head[..8]).ok()?;
        let kind: [u8; 4] = head[4..8].try_into().unwrap();
        let (hl, size) = match u32::from_be_bytes(head[..4].try_into().unwrap()) {
            0 => (8, len - at),
            1 => {
                src.read_exact(&mut head[8..]).ok()?;
                (16, u64::from_be_bytes(head[8..].try_into().unwrap()))
            }
            n => (8, u64::from(n)),
        };
        if size < hl || size > len - at {
            return None;
        }
        boxes.push(TopBox { kind, at, head: hl, size });
        at += size;
    }
    if boxes.iter().any(|b| &b.kind == b"moof") || boxes.iter().filter(|b| &b.kind == b"moov").count() != 1 {
        return None;
    }
    if !boxes.iter().any(|b| &b.kind == b"mdat") {
        return None;
    }
    // Not some other file that happens to parse as boxes.
    if !matches!(&boxes[0].kind, b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide") {
        return None;
    }
    let moov = boxes.iter().find(|b| &b.kind == b"moov")?;
    if moov.size > MAX_MOOV {
        return None;
    }
    let mut m = vec![0u8; moov.size as usize];
    src.seek(SeekFrom::Start(moov.at)).ok()?;
    src.read_exact(&mut m).ok()?;
    let mut clean = Clean { video, zero: Vec::new(), kept: Kept::default() };
    clean.moov(&mut m[moov.head as usize..])?;
    if !(if video { clean.kept.video } else { clean.kept.sound }) {
        return None;
    }
    let mut zero = clean.zero;
    zero.sort_by_key(|r| r.start);

    let mut pieces = Vec::new();
    for b in &boxes {
        match &b.kind {
            b"moov" => pieces.push(Piece::Mem(std::mem::take(&mut m))),
            b"ftyp" if b.size <= 4096 => {
                let mut f = vec![0u8; b.size as usize];
                src.seek(SeekFrom::Start(b.at)).ok()?;
                src.read_exact(&mut f).ok()?;
                pieces.push(Piece::Mem(f));
            }
            b"mdat" => {
                let mut h = vec![0u8; b.head as usize];
                src.seek(SeekFrom::Start(b.at)).ok()?;
                src.read_exact(&mut h).ok()?;
                pieces.push(Piece::Mem(h));
                let (start, end) = (b.at + b.head, b.at + b.size);
                let mut pos = start;
                for r in zero.iter().filter(|r| r.end > start && r.start < end) {
                    let (s, e) = (r.start.max(pos), r.end.min(end));
                    if s > pos {
                        pieces.push(Piece::Copy { at: pos, len: s - pos });
                    }
                    if e > s {
                        pieces.push(Piece::Zero(e - s));
                        pos = e;
                    }
                }
                if end > pos {
                    pieces.push(Piece::Copy { at: pos, len: end - pos });
                }
            }
            // Anything else (free space, which can hold what an editor
            // left behind; `uuid`, XMP, Microsoft's `Xtra`, `udta`...):
            // free, and zeros.
            _ => {
                let mut h = vec![0u8; b.head as usize];
                src.seek(SeekFrom::Start(b.at)).ok()?;
                src.read_exact(&mut h).ok()?;
                h[4..8].copy_from_slice(b"free");
                pieces.push(Piece::Mem(h));
                pieces.push(Piece::Zero(b.size - b.head));
            }
        }
    }
    Some(Plan { pieces, len })
}

#[derive(Default)]
struct Kept {
    video: bool,
    sound: bool,
}

struct Clean {
    video: bool,
    /// Parts of the file (the media of dropped tracks) read as zeros.
    zero: Vec<Range<u64>>,
    kept: Kept,
}

/// The boxes inside `data` (a box's body): (kind, where its body starts,
/// where it ends). `None` if they don't fit.
/// A box inside another: its kind, where it starts, where its body starts
/// and where it ends.
type Child = ([u8; 4], usize, usize, usize);

fn children(data: &[u8]) -> Option<Vec<Child>> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < data.len() {
        if data.len() - at < 8 {
            // Some writers pad with a few zero bytes.
            return data[at..].iter().all(|&b| b == 0).then_some(out);
        }
        let left = (data.len() - at) as u64;
        let (hl, size) = match u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) {
            0 => (8u64, left),
            1 if left >= 16 => (16, u64::from_be_bytes(data[at + 8..at + 16].try_into().unwrap())),
            1 => return None,
            n => (8, u64::from(n)),
        };
        if size < hl || size > left {
            return None;
        }
        let kind: [u8; 4] = data[at + 4..at + 8].try_into().unwrap();
        out.push((kind, at, at + hl as usize, at + size as usize));
        at += size as usize;
    }
    Some(out)
}

/// Turns the box at `at..end` (body from `body`) into zeros named `free`.
fn free(data: &mut [u8], at: usize, body: usize, end: usize) {
    data[at + 4..at + 8].copy_from_slice(b"free");
    data[body..end].fill(0);
}

/// Zeros the two times after a full box's version and flags.
fn zero_times(body: &mut [u8]) {
    if body.is_empty() {
        return;
    }
    let times = if body[0] == 1 { 4..20 } else { 4..12 };
    if body.len() >= times.end {
        body[times].fill(0);
    }
}

/// Zeros a handler box's name (after version, flags, its two codes and
/// reserved space), keeping its size.
fn zero_handler_name(body: &mut [u8]) {
    if body.len() > 24 {
        body[24..].fill(0);
    }
}

impl Clean {
    fn moov(&mut self, data: &mut [u8]) -> Option<()> {
        for (kind, at, body, end) in children(data)? {
            match &kind {
                b"mvhd" => zero_times(&mut data[body..end]),
                b"trak" => self.trak(data, at, body, end)?,
                b"mvex" | b"iods" => {}
                _ => free(data, at, body, end),
            }
        }
        Some(())
    }

    fn trak(&mut self, data: &mut [u8], at: usize, body: usize, end: usize) -> Option<()> {
        let handler = handler_of(&data[body..end]);
        let keep = match handler.as_ref() {
            Some(b"vide") => self.video,
            Some(b"soun") => true,
            Some(b"sbtl" | b"subt") => self.video,
            _ => false,
        };
        if !keep {
            // Its media goes too; if it can't be found, nothing is promised.
            let ranges = chunks_of(&data[body..end])?;
            self.zero.extend(ranges);
            free(data, at, body, end);
            return Some(());
        }
        match handler.as_ref().map(|h| &h[..]) {
            Some(b"vide") => self.kept.video = true,
            Some(b"soun") => self.kept.sound = true,
            _ => {}
        }
        let t = &mut data[body..end];
        for (kind, at, body, end) in children(t)? {
            match &kind {
                b"tkhd" => zero_times(&mut t[body..end]),
                b"mdia" => Self::mdia(&mut t[body..end])?,
                b"edts" | b"tref" => {}
                _ => free(t, at, body, end),
            }
        }
        Some(())
    }

    fn mdia(data: &mut [u8]) -> Option<()> {
        for (kind, at, body, end) in children(data)? {
            match &kind {
                b"mdhd" => zero_times(&mut data[body..end]),
                b"hdlr" => zero_handler_name(&mut data[body..end]),
                b"minf" => {
                    let m = &mut data[body..end];
                    for (kind, at, body, end) in children(m)? {
                        match &kind {
                            b"hdlr" => zero_handler_name(&mut m[body..end]),
                            b"vmhd" | b"smhd" | b"nmhd" | b"sthd" | b"gmhd" | b"dinf" | b"stbl" => {}
                            _ => free(m, at, body, end),
                        }
                    }
                }
                _ => free(data, at, body, end),
            }
        }
        Some(())
    }
}

/// A track's handler type (`vide`, `soun`, `meta`...), from `mdia/hdlr`.
fn handler_of(trak: &[u8]) -> Option<[u8; 4]> {
    let mdia = find(trak, b"mdia")?;
    let hdlr = find(mdia, b"hdlr")?;
    hdlr.get(8..12)?.try_into().ok()
}

/// The body of the first box called `kind` in `data`.
fn find<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    children(data)?.into_iter().find(|c| &c.0 == kind).map(|(_, _, body, end)| &data[body..end])
}

/// Where a track's media is in the file: each chunk's place and length,
/// from its sample table.
fn chunks_of(trak: &[u8]) -> Option<Vec<Range<u64>>> {
    let stbl = find(find(find(trak, b"mdia")?, b"minf")?, b"stbl")?;
    let be32 = |b: &[u8], at: usize| -> Option<u32> { Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?)) };
    let be64 = |b: &[u8], at: usize| -> Option<u64> { Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?)) };
    // Chunk places.
    let offsets: Vec<u64> = if let Some(b) = find(stbl, b"stco") {
        let n = be32(b, 4)? as usize;
        (0..n).map(|i| be32(b, 8 + i * 4).map(u64::from)).collect::<Option<_>>()?
    } else if let Some(b) = find(stbl, b"co64") {
        let n = be32(b, 4)? as usize;
        (0..n).map(|i| be64(b, 8 + i * 8)).collect::<Option<_>>()?
    } else {
        return Some(Vec::new());
    };
    // Sample sizes. One size for all is only a number and a count, and the
    // count is whatever the file says: never made into a list of its own (a
    // tiny file could ask for tens of gigabytes).
    let mut same: Option<(u64, usize)> = None;
    let sizes: Vec<u64> = if let Some(b) = find(stbl, b"stsz") {
        let (fixed, n) = (be32(b, 4)?, be32(b, 8)? as usize);
        if fixed != 0 {
            same = Some((u64::from(fixed), n));
            Vec::new()
        } else {
            (0..n).map(|i| be32(b, 12 + i * 4).map(u64::from)).collect::<Option<_>>()?
        }
    } else {
        let b = find(stbl, b"stz2")?;
        let (field, n) = (*b.get(7)?, be32(b, 8)? as usize);
        match field {
            16 => (0..n).map(|i| Some(u64::from(u16::from_be_bytes(b.get(12 + i * 2..14 + i * 2)?.try_into().ok()?)))).collect::<Option<_>>()?,
            8 => (0..n).map(|i| b.get(12 + i).map(|&v| u64::from(v))).collect::<Option<_>>()?,
            4 => (0..n).map(|i| b.get(12 + i / 2).map(|&v| u64::from(if i % 2 == 0 { v >> 4 } else { v & 15 }))).collect::<Option<_>>()?,
            _ => return None,
        }
    };
    // Samples per chunk: runs from a first chunk (counting from 1).
    let stsc = find(stbl, b"stsc")?;
    let runs: Vec<(u64, u64)> = (0..be32(stsc, 4)? as usize)
        .map(|i| Some((u64::from(be32(stsc, 8 + i * 12)?), u64::from(be32(stsc, 12 + i * 12)?))))
        .collect::<Option<_>>()?;
    let mut out = Vec::with_capacity(offsets.len());
    let mut sample = 0usize;
    for (i, &at) in offsets.iter().enumerate() {
        let chunk = i as u64 + 1;
        let per = runs.iter().rev().find(|(first, _)| *first <= chunk).map(|r| r.1)?;
        let end = sample.checked_add(per as usize)?;
        let len: u64 = match same {
            Some((size, n)) if end <= n => size.checked_mul(per)?,
            Some(_) => return None,
            None => sizes.get(sample..end)?.iter().sum(),
        };
        sample = end;
        if len > 0 {
            out.push(at..at.checked_add(len)?);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = vec![0, 0, 0, 0];
        b.extend_from_slice(body);
        bx(kind, &b)
    }

    fn hdlr(kind: &[u8; 4], name: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; 4];
        b.extend_from_slice(kind);
        b.extend_from_slice(&[0; 12]);
        b.extend_from_slice(name);
        full(b"hdlr", &b)
    }

    /// A track of `handler` whose one chunk is `len` bytes at `at`.
    fn trak(handler: &[u8; 4], at: u32, len: u32) -> Vec<u8> {
        let stco = full(b"stco", &[1u32.to_be_bytes(), at.to_be_bytes()].concat());
        let stsz = full(b"stsz", &[0u32.to_be_bytes(), 1u32.to_be_bytes(), len.to_be_bytes()].concat());
        let stsc = full(b"stsc", &[1u32.to_be_bytes(), 1u32.to_be_bytes(), 1u32.to_be_bytes(), 1u32.to_be_bytes()].concat());
        let stbl = bx(b"stbl", &[stsc, stsz, stco].concat());
        let minf = bx(b"minf", &stbl);
        let mdhd = full(b"mdhd", &[&[0xAA; 8][..], &[0; 12]].concat());
        let mdia = bx(b"mdia", &[mdhd, hdlr(handler, b"SECRET-PHONE\0"), minf].concat());
        let tkhd = full(b"tkhd", &[&[0xAA; 8][..], &[0; 72]].concat());
        let udta = bx(b"udta", b"SECRET-TRACK");
        bx(b"trak", &[tkhd, mdia, udta].concat())
    }

    /// ftyp, mdat (picture, sound, place), moov at the end.
    fn sample() -> Vec<u8> {
        let ftyp = bx(b"ftyp", b"isom\0\0\0\0isom");
        let media_at = (ftyp.len() + 8) as u32;
        let mdat = bx(b"mdat", &[&b"PICTURE!"[..], b"SOUND!!!", b"+48.8582"].concat());
        let place = bx(b"uuid", b"SECRET-XMP-at-the-top");
        let meta = bx(b"meta", b"SECRET-LOCATION");
        let moov = bx(
            b"moov",
            &[full(b"mvhd", &[&[0xAA; 8][..], &[0; 88]].concat()), trak(b"vide", media_at, 8), trak(b"soun", media_at + 8, 8), trak(b"meta", media_at + 16, 8), meta].concat(),
        );
        [ftyp, mdat, place, moov].concat()
    }

    fn has(h: &[u8], n: &[u8]) -> bool {
        h.windows(n.len()).any(|w| w == n)
    }

    #[test]
    fn cleans_in_place_without_a_copy() {
        let src = sample();
        let plan = plan(&mut io::Cursor::new(&src), true).expect("an mp4");
        let out = plan.apply(&src).unwrap();
        assert_eq!(out.len(), src.len(), "nothing moves");
        for gone in [&b"SECRET-TRACK"[..], b"SECRET-PHONE", b"SECRET-XMP", b"SECRET-LOCATION", b"+48.8582", &[0xAA; 8]] {
            assert!(!has(&out, gone), "{} left in", String::from_utf8_lossy(gone));
        }
        assert!(has(&out, b"PICTURE!") && has(&out, b"SOUND!!!"));
        // Still a file of boxes, the same ones in the same places.
        let again = plan_of(&out, true);
        assert_eq!(again.len(), out.len() as u64);
    }

    fn plan_of(b: &[u8], video: bool) -> Plan {
        plan(&mut io::Cursor::new(b), video).unwrap()
    }

    #[test]
    fn sound_keeps_only_the_sound() {
        let src = sample();
        let out = plan_of(&src, false).apply(&src).unwrap();
        assert!(has(&out, b"SOUND!!!") && !has(&out, b"PICTURE!"));
    }

    #[test]
    fn other_files_are_left_to_ffmpeg() {
        assert!(plan(&mut io::Cursor::new(b"not a video at all, no"), true).is_none());
        let frag = [bx(b"ftyp", b"isom"), bx(b"moov", &full(b"mvhd", &[0; 96])), bx(b"moof", b""), bx(b"mdat", b"x")].concat();
        assert!(plan(&mut io::Cursor::new(&frag), true).is_none());
        // A video without its picture isn't the video.
        let src = sample();
        let no_pic = String::from_utf8_lossy(&src).replace("vide", "abcd").into_bytes();
        if no_pic.len() == src.len() {
            assert!(plan(&mut io::Cursor::new(&no_pic), true).is_none());
        }
    }

    /// One size for every sample, and a count of them the file makes up.
    #[test]
    fn a_made_up_sample_count_costs_nothing() {
        let track = |size: u32, count: u32, per: u32| {
            let stco = full(b"stco", &[1u32.to_be_bytes(), 40u32.to_be_bytes()].concat());
            let stsz = full(b"stsz", &[size.to_be_bytes(), count.to_be_bytes()].concat());
            let stsc = full(b"stsc", &[1u32, 1, per, 1].map(u32::to_be_bytes).concat());
            bx(b"mdia", &bx(b"minf", &bx(b"stbl", &[stsc, stsz, stco].concat())))
        };
        assert_eq!(chunks_of(&track(4, u32::MAX, 2)), Some(vec![40..48]));
        // A chunk can't hold more samples than there are.
        assert_eq!(chunks_of(&track(4, 1, 2)), None);
    }

    #[test]
    fn reads_in_small_pieces_like_in_one() {
        let src = sample();
        let plan = plan_of(&src, true);
        let whole = plan.apply(&src).unwrap();
        let mut r = std::sync::Arc::new(plan).reader(io::Cursor::new(&src));
        let mut got = Vec::new();
        let mut buf = [0u8; 3];
        loop {
            let n = r.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, whole);
    }
}
