//! Bounded TIFF/IFD walker that locates embedded JPEG previews in camera
//! RAW files (CR2, NEF, ARW, DNG, PEF, ORF, RW2, ...).
//!
//! Defensive by design: every offset is bounds-checked, IFDs are visited at
//! most once (loop detection), and the number of IFDs and entries walked is
//! capped, so a crafted file cannot cause excessive work or out-of-bounds reads.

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
const TAG_RW2_JPG_FROM_RAW: u16 = 0x002E;

#[derive(Clone, Copy)]
struct Endian {
    little: bool,
}

impl Endian {
    fn u16(self, d: &[u8], at: usize) -> Option<u16> {
        let b: [u8; 2] = d.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if self.little {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    }
    fn u32(self, d: &[u8], at: usize) -> Option<u32> {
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
    fn uint(&self, e: Endian, d: &[u8], n: usize) -> Option<u32> {
        match self.typ {
            3 => e.u16(d, self.value_at + n * 2).map(u32::from),
            4 | 13 => e.u32(d, self.value_at + n * 4),
            _ => None,
        }
    }
}

/// Return byte ranges of all JPEG streams referenced from the TIFF structure,
/// largest first. Each range starts with the JPEG SOI marker.
pub fn embedded_jpegs(data: &[u8]) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let little = match data.get(0..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return found,
    };
    let e = Endian { little };
    // Magic number is ignored: ORF ("RO"/"RS") and RW2 ("U") vary it.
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
            push_jpeg(&mut found, data, o as usize, l as usize);
        }
        // A single JPEG-compressed strip (old-style 6 or new-style 7).
        if matches!(first_uint(TAG_COMPRESSION), Some(6 | 7))
            && let (Some(so), Some(sc)) = (get(TAG_STRIP_OFFSETS), get(TAG_STRIP_BYTE_COUNTS))
            && so.count == 1
            && sc.count == 1
            && let (Some(o), Some(l)) = (so.uint(e, data, 0), sc.uint(e, data, 0))
        {
            push_jpeg(&mut found, data, o as usize, l as usize);
        }
        // Panasonic RW2: an entire JPEG stored as an UNDEFINED value.
        if let Some(x) = get(TAG_RW2_JPG_FROM_RAW)
            && x.typ == 7
        {
            push_jpeg(&mut found, data, x.value_at, x.count as usize);
        }
        if let Some(x) = get(TAG_SUB_IFDS) {
            for n in 0..(x.count as usize).min(MAX_SUBIFDS) {
                if let Some(p) = x.uint(e, data, n) {
                    queue.push(p as usize);
                }
            }
        }
        if let Some(p) = first_uint(TAG_EXIF_IFD) {
            queue.push(p as usize);
        }
    }
    found.sort_by_key(|r| std::cmp::Reverse(r.len()));
    found.dedup();
    found
}

fn push_jpeg(found: &mut Vec<Range<usize>>, data: &[u8], off: usize, len: usize) {
    let Some(end) = off.checked_add(len) else {
        return;
    };
    if len > 4 && end <= data.len() && data[off..].starts_with(b"\xFF\xD8") {
        found.push(off..end);
    }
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
