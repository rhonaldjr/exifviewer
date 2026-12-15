//! Bounded TIFF/IFD walker that locates embedded JPEG previews in camera
//! RAW files (CR2, NEF, ARW, DNG, PEF, ORF, RW2, ...).
//!
//! Defensive by design: every offset is bounds-checked, IFDs are visited at
//! most once (loop detection), and the number of IFDs and entries walked is
//! capped, so a crafted file cannot cause excessive work or out-of-bounds reads.
//!
//! The walker can also record every byte range it looks at ([`plan`]). That
//! tells the file reader which parts of a large RAW file are needed for
//! metadata and previews, so the rest (the raw sensor data) is never read.

use std::cell::RefCell;
use std::collections::HashSet;
use std::ops::Range;

/// Maximum number of IFDs visited in one file.
const MAX_IFDS: usize = 64;
/// Maximum entries read from one IFD.
const MAX_ENTRIES: usize = 1024;
/// Maximum SubIFD pointers followed from one tag.
const MAX_SUBIFDS: usize = 16;

const TAG_COMPRESSION: u16 = 0x0103;
const TAG_STRIP_OFFSETS: u16 = 0x0111;
const TAG_STRIP_BYTE_COUNTS: u16 = 0x0117;
const TAG_SUB_IFDS: u16 = 0x014A;
const TAG_JPEG_OFFSET: u16 = 0x0201;
const TAG_JPEG_LENGTH: u16 = 0x0202;
const TAG_EXIF_IFD: u16 = 0x8769;
const TAG_GPS_IFD: u16 = 0x8825;
const TAG_INTEROP_IFD: u16 = 0xA005;
const TAG_RW2_JPG_FROM_RAW: u16 = 0x002E;
const TAG_WIDTH: u16 = 0x0100;
const TAG_HEIGHT: u16 = 0x0101;
const TAG_BITS_PER_SAMPLE: u16 = 0x0102;
const TAG_PHOTOMETRIC: u16 = 0x0106;
const TAG_SAMPLES_PER_PIXEL: u16 = 0x0115;
const TAG_PLANAR: u16 = 0x011C;
/// Largest uncompressed RGB image accepted as a fallback preview.
const MAX_RGB_BYTES: usize = 64 * 1024 * 1024;

/// An uncompressed 8-bit RGB image stored in strips (e.g. the thumbnail in
/// IFD0 of a DNG that has no JPEG preview).
#[derive(Debug, Clone, PartialEq)]
pub struct RgbImageRef {
    pub width: u32,
    pub height: u32,
    pub strips: Vec<Range<usize>>,
}

impl RgbImageRef {
    /// Copy the pixels out of the file; `None` if the strips do not add up.
    pub fn pixels(&self, data: &[u8]) -> Option<Vec<u8>> {
        let need = (self.width as usize)
            .checked_mul(self.height as usize)?
            .checked_mul(3)?;
        let mut out = Vec::with_capacity(need);
        for r in &self.strips {
            out.extend_from_slice(data.get(r.clone())?);
            if out.len() >= need {
                break;
            }
        }
        (out.len() >= need).then(|| {
            out.truncate(need);
            out
        })
    }
}

/// Everything the walker found.
#[derive(Default)]
struct Found {
    jpegs: Vec<Range<usize>>,
    rgb: Vec<RgbImageRef>,
}

/// The file as the walker sees it. When recording, every range read or
/// referenced is logged: metadata (IFD tables and tag values, which the
/// EXIF parser reads too) separately from image data (previews, strips).
struct Bytes<'a> {
    data: &'a [u8],
    log: Option<RefCell<Log>>,
}

#[derive(Default)]
struct Log {
    meta: Vec<Range<usize>>,
    images: Vec<Range<usize>>,
}

impl<'a> Bytes<'a> {
    fn plain(data: &'a [u8]) -> Self {
        Self { data, log: None }
    }
    fn recording(data: &'a [u8]) -> Self {
        Self {
            data,
            log: Some(RefCell::default()),
        }
    }
    fn len(&self) -> usize {
        self.data.len()
    }
    /// Read metadata bytes (logged).
    fn get(&self, r: Range<usize>) -> Option<&'a [u8]> {
        self.note(r.clone(), false);
        self.data.get(r)
    }
    /// Log a range that will be needed, clipped to the file.
    fn note(&self, r: Range<usize>, image: bool) {
        if let Some(log) = &self.log {
            let r = r.start.min(self.len())..r.end.min(self.len());
            if r.is_empty() {
                return;
            }
            let mut log = log.borrow_mut();
            if image {
                log.images.push(r);
            } else {
                log.meta.push(r);
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Endian {
    little: bool,
}

impl Endian {
    fn u16(self, d: &Bytes, at: usize) -> Option<u16> {
        let b: [u8; 2] = d.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if self.little {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    }
    fn u32(self, d: &Bytes, at: usize) -> Option<u32> {
        let b: [u8; 4] = d.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if self.little {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    }
}

/// Size in bytes of one value of a TIFF field type.
fn type_size(t: u16) -> Option<usize> {
    Some(match t {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 => 8,
        _ => return None,
    })
}

struct IfdEntry {
    tag: u16,
    typ: u16,
    count: u32,
    /// Absolute offset of the value bytes (inline or pointed to).
    value_at: usize,
}

impl IfdEntry {
    /// Read the n-th value as an unsigned integer (SHORT, LONG or IFD types).
    fn uint(&self, e: Endian, d: &Bytes, n: usize) -> Option<u32> {
        match self.typ {
            3 => e
                .u16(d, self.value_at.checked_add(n.checked_mul(2)?)?)
                .map(u32::from),
            4 | 13 => e.u32(d, self.value_at.checked_add(n.checked_mul(4)?)?),
            _ => None,
        }
    }
}

/// Return byte ranges of all JPEG streams referenced from the TIFF structure,
/// largest first. Each range starts with the JPEG SOI marker.
pub fn embedded_jpegs(data: &[u8]) -> Vec<Range<usize>> {
    let mut jpegs = walk(&Bytes::plain(data)).jpegs;
    jpegs.sort_by_key(|r| std::cmp::Reverse(r.len()));
    jpegs.dedup();
    jpegs
}

/// Uncompressed 8-bit RGB images in the TIFF structure, largest first.
pub fn embedded_rgb(data: &[u8]) -> Vec<RgbImageRef> {
    let mut rgb = walk(&Bytes::plain(data)).rgb;
    rgb.sort_by_key(|r| std::cmp::Reverse(r.width as u64 * r.height as u64));
    rgb
}

/// What a walk over (possibly partly loaded) file data needs and found.
pub struct Plan {
    /// IFD tables and tag values: everything an EXIF parser reads.
    pub meta: Vec<Range<usize>>,
    /// Candidate preview images (JPEG streams, RGB strips).
    pub images: Vec<Range<usize>>,
    /// Whether a usable preview was found in the data as given.
    pub has_preview: bool,
}

/// Walk `data` and record every range the walker and the EXIF parser need.
///
/// Bytes that have not been loaded yet must be zero: a zero IFD count or
/// offset ends that branch of the walk, and its first bytes are recorded,
/// so walking again after loading them goes one level deeper. Repeating
/// until nothing new is needed loads exactly the metadata and previews.
pub fn plan(data: &[u8]) -> Plan {
    let bytes = Bytes::recording(data);
    let found = walk(&bytes);
    let log = bytes.log.map(RefCell::into_inner).unwrap_or_default();
    Plan {
        meta: log.meta,
        images: log.images,
        has_preview: !found.jpegs.is_empty() || !found.rgb.is_empty(),
    }
}

/// A copy of `data` holding only its metadata (IFD tables and tag values)
/// at their original offsets, zero elsewhere, up to the last metadata
/// byte. The zeroed buffer is allocated lazily by the system, so only the
/// metadata takes memory, even when the IFDs sit at the end of a large file.
pub fn metadata_copy(data: &[u8]) -> Option<Vec<u8>> {
    let meta = plan(data).meta;
    let end = meta.iter().map(|r| r.end).max()?.min(data.len());
    if end < 8 {
        return None;
    }
    let mut out = vec![0u8; end];
    for r in meta {
        let r = r.start.min(end)..r.end.min(end);
        out[r.clone()].copy_from_slice(&data[r]);
    }
    Some(out)
}

fn walk(data: &Bytes) -> Found {
    let mut found = Found::default();
    let little = match data.get(0..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return found,
    };
    let e = Endian { little };
    // Magic number is ignored: ORF ("RO"/"RS") and RW2 ("U") vary it.
    data.note(0..8, false);
    let Some(first) = e.u32(data, 4) else {
        return found;
    };

    let mut queue = vec![first as usize];
    let mut visited = HashSet::new();
    while let Some(off) = queue.pop() {
        if off < 8 || visited.len() >= MAX_IFDS || !visited.insert(off) {
            continue;
        }
        let Some(count) = e.u16(data, off) else {
            continue;
        };
        let count = (count as usize).min(MAX_ENTRIES);
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let at = off + 2 + i * 12;
            let (Some(tag), Some(typ), Some(cnt)) =
                (e.u16(data, at), e.u16(data, at + 2), e.u32(data, at + 4))
            else {
                break;
            };
            let Some(size) = type_size(typ).and_then(|s| s.checked_mul(cnt as usize)) else {
                continue;
            };
            let value_at = if size <= 4 {
                at + 8
            } else {
                match e.u32(data, at + 8) {
                    Some(p) => p as usize,
                    None => continue,
                }
            };
            data.note(value_at..value_at.saturating_add(size), false);
            entries.push(IfdEntry {
                tag,
                typ,
                count: cnt,
                value_at,
            });
        }
        if let Some(next) = e.u32(data, off + 2 + count * 12) {
            queue.push(next as usize);
        }

        let get = |tag: u16| entries.iter().find(|x| x.tag == tag);
        let first_uint = |tag: u16| get(tag).and_then(|x| x.uint(e, data, 0));

        // JPEGInterchangeFormat / JPEGInterchangeFormatLength
        if let (Some(o), Some(l)) = (first_uint(TAG_JPEG_OFFSET), first_uint(TAG_JPEG_LENGTH)) {
            push_jpeg(&mut found.jpegs, data, o as usize, l as usize);
        }
        // A single JPEG-compressed strip (old-style 6 or new-style 7).
        if matches!(first_uint(TAG_COMPRESSION), Some(6 | 7))
            && let (Some(so), Some(sc)) = (get(TAG_STRIP_OFFSETS), get(TAG_STRIP_BYTE_COUNTS))
            && so.count == 1
            && sc.count == 1
            && let (Some(o), Some(l)) = (so.uint(e, data, 0), sc.uint(e, data, 0))
        {
            push_jpeg(&mut found.jpegs, data, o as usize, l as usize);
        }
        // Uncompressed, chunky 8-bit RGB.
        if let Some(img) = rgb_image(&entries, e, data) {
            found.rgb.push(img);
        }
        // Panasonic RW2: an entire JPEG stored as an UNDEFINED value.
        if let Some(x) = get(TAG_RW2_JPG_FROM_RAW)
            && x.typ == 7
        {
            push_jpeg(&mut found.jpegs, data, x.value_at, x.count as usize);
        }
        if let Some(x) = get(TAG_SUB_IFDS) {
            for n in 0..(x.count as usize).min(MAX_SUBIFDS) {
                if let Some(p) = x.uint(e, data, n) {
                    queue.push(p as usize);
                }
            }
        }
        // Exif, GPS and Interoperability IFDs hold no images, but the EXIF
        // parser reads them, so a plan must include them.
        for tag in [TAG_EXIF_IFD, TAG_GPS_IFD, TAG_INTEROP_IFD] {
            if let Some(p) = first_uint(tag) {
                queue.push(p as usize);
            }
        }
    }
    found
}

fn rgb_image(entries: &[IfdEntry], e: Endian, data: &Bytes) -> Option<RgbImageRef> {
    let get = |tag: u16| entries.iter().find(|x| x.tag == tag);
    let first = |tag: u16| get(tag).and_then(|x| x.uint(e, data, 0));
    if first(TAG_COMPRESSION) != Some(1)
        || first(TAG_PHOTOMETRIC) != Some(2)
        || first(TAG_SAMPLES_PER_PIXEL) != Some(3)
        || first(TAG_PLANAR).is_some_and(|p| p != 1)
    {
        return None;
    }
    let bps = get(TAG_BITS_PER_SAMPLE)?;
    if !(0..bps.count.min(3) as usize).all(|i| bps.uint(e, data, i) == Some(8)) {
        return None;
    }
    let (width, height) = (first(TAG_WIDTH)?, first(TAG_HEIGHT)?);
    let bytes = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(3)?;
    if width == 0 || height == 0 || bytes > MAX_RGB_BYTES {
        return None;
    }
    let (so, sc) = (get(TAG_STRIP_OFFSETS)?, get(TAG_STRIP_BYTE_COUNTS)?);
    let n = (so.count as usize).min(sc.count as usize).min(MAX_ENTRIES);
    let mut strips = Vec::with_capacity(n);
    let mut total = 0usize;
    for i in 0..n {
        let off = so.uint(e, data, i)? as usize;
        let len = sc.uint(e, data, i)? as usize;
        let end = off.checked_add(len)?;
        if end > data.len() {
            return None;
        }
        strips.push(off..end);
        total = total.checked_add(len)?;
    }
    if total < bytes {
        return None;
    }
    for s in &strips {
        data.note(s.clone(), true);
    }
    Some(RgbImageRef {
        width,
        height,
        strips,
    })
}

fn push_jpeg(found: &mut Vec<Range<usize>>, data: &Bytes, off: usize, len: usize) {
    let Some(end) = off.checked_add(len) else {
        return;
    };
    if len <= 4 || end > data.len() {
        return;
    }
    // The stream's head tells whether it is a preview at all; it is needed
    // whether or not it is loaded yet, as the checks only pass once it is.
    let head = off..end.min(off + JPEG_HEAD);
    data.note(head.clone(), true);
    let head = &data.data[head];
    if !head.starts_with(b"\xFF\xD8") || jpeg_frame(head) == Some(Frame::Unsupported) {
        return;
    }
    data.note(off..end, true);
    found.push(off..end);
}

/// Bytes of a JPEG stream inspected to find its frame type.
const JPEG_HEAD: usize = 64 * 1024;

#[derive(Debug, PartialEq)]
enum Frame {
    /// Baseline or progressive: decodable.
    Supported,
    /// Lossless, hierarchical or arithmetic-coded: raw sensor data in many
    /// RAW files (e.g. CR2), which image decoders cannot show.
    Unsupported,
}

/// Frame type of a JPEG stream from its first segments, if found there.
fn jpeg_frame(head: &[u8]) -> Option<Frame> {
    let mut pos = 2usize;
    for _ in 0..64 {
        let m = head.get(pos..pos + 4)?;
        if m[0] != 0xFF {
            return None;
        }
        match m[1] {
            0xC0..=0xC2 => return Some(Frame::Supported),
            0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => return Some(Frame::Unsupported),
            0xDA | 0xD9 => return None,
            _ => {}
        }
        pos = pos.checked_add(2 + u16::from_be_bytes([m[2], m[3]]) as usize)?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Little-endian TIFF with IFD0 -> (JPEGInterchangeFormat) and a SubIFD
    /// holding a bigger JPEG strip.
    fn sample() -> Vec<u8> {
        let small = b"\xFF\xD8small\xFF\xD9".to_vec();
        let big = b"\xFF\xD8a much bigger jpeg\xFF\xD9".to_vec();
        let mut d = b"II*\0\x08\0\0\0".to_vec();
        // IFD0 at 8: 3 entries
        let ifd0 = 8usize;
        let ifd0_len = 2 + 3 * 12 + 4;
        let sub = ifd0 + ifd0_len;
        let sub_len = 2 + 3 * 12 + 4;
        let small_at = sub + sub_len;
        let big_at = small_at + small.len();
        let entry = |tag: u16, typ: u16, cnt: u32, val: u32| {
            let mut v = Vec::new();
            v.extend(tag.to_le_bytes());
            v.extend(typ.to_le_bytes());
            v.extend(cnt.to_le_bytes());
            v.extend(val.to_le_bytes());
            v
        };
        d.extend(3u16.to_le_bytes());
        d.extend(entry(TAG_SUB_IFDS, 4, 1, sub as u32));
        d.extend(entry(TAG_JPEG_OFFSET, 4, 1, small_at as u32));
        d.extend(entry(TAG_JPEG_LENGTH, 4, 1, small.len() as u32));
        d.extend(0u32.to_le_bytes());
        d.extend(3u16.to_le_bytes());
        d.extend(entry(TAG_COMPRESSION, 3, 1, 6));
        d.extend(entry(TAG_STRIP_OFFSETS, 4, 1, big_at as u32));
        d.extend(entry(TAG_STRIP_BYTE_COUNTS, 4, 1, big.len() as u32));
        d.extend(0u32.to_le_bytes());
        d.extend(&small);
        d.extend(&big);
        d
    }

    #[test]
    fn finds_jpegs_largest_first() {
        let d = sample();
        let found = embedded_jpegs(&d);
        assert_eq!(found.len(), 2);
        assert!(d[found[0].clone()].ends_with(b"bigger jpeg\xFF\xD9"));
        assert!(d[found[1].clone()].starts_with(b"\xFF\xD8small"));
    }

    #[test]
    fn finds_uncompressed_rgb_thumbnail() {
        // 2x1 RGB image in one strip, little endian.
        let mut d = b"II*\0\x08\0\0\0".to_vec();
        let entry = |tag: u16, typ: u16, cnt: u32, val: u32| {
            let mut v = Vec::new();
            v.extend(tag.to_le_bytes());
            v.extend(typ.to_le_bytes());
            v.extend(cnt.to_le_bytes());
            v.extend(val.to_le_bytes());
            v
        };
        let n = 8u16;
        let pixels_at = 8 + 2 + n as u32 * 12 + 4;
        d.extend(n.to_le_bytes());
        d.extend(entry(TAG_WIDTH, 3, 1, 2));
        d.extend(entry(TAG_HEIGHT, 3, 1, 1));
        d.extend(entry(TAG_BITS_PER_SAMPLE, 3, 1, 8));
        d.extend(entry(TAG_COMPRESSION, 3, 1, 1));
        d.extend(entry(TAG_PHOTOMETRIC, 3, 1, 2));
        d.extend(entry(TAG_STRIP_OFFSETS, 4, 1, pixels_at));
        d.extend(entry(TAG_SAMPLES_PER_PIXEL, 3, 1, 3));
        d.extend(entry(TAG_STRIP_BYTE_COUNTS, 4, 1, 6));
        d.extend(0u32.to_le_bytes());
        d.extend([1, 2, 3, 4, 5, 6]);
        let rgb = embedded_rgb(&d);
        assert_eq!(rgb.len(), 1);
        assert_eq!((rgb[0].width, rgb[0].height), (2, 1));
        assert_eq!(rgb[0].pixels(&d).unwrap(), vec![1, 2, 3, 4, 5, 6]);
        // Strip running past the end of the file is rejected.
        let short = &d[..d.len() - 1];
        assert!(embedded_rgb(short).is_empty());
    }

    #[test]
    fn survives_loops_and_truncation() {
        // IFD whose "next IFD" points to itself.
        let mut d = b"II*\0\x08\0\0\0\x00\x00\x08\0\0\0".to_vec();
        assert!(embedded_jpegs(&d).is_empty());
        d.truncate(10);
        assert!(embedded_jpegs(&d).is_empty());
        let s = sample();
        for cut in 0..s.len() {
            let _ = embedded_jpegs(&s[..cut]);
        }
        // Out-of-range pointers.
        let mut bad = sample();
        let n = bad.len();
        bad[4..8].copy_from_slice(&(u32::MAX).to_le_bytes());
        assert!(embedded_jpegs(&bad).is_empty());
        assert_eq!(bad.len(), n);
    }
}
