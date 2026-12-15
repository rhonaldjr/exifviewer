//! Reading photo files from disk, reading only what is needed.
//!
//! A camera RAW file is mostly raw sensor data, which SnapInfo never uses:
//! metadata and the embedded preview JPEG usually sit in the first few MB
//! of a 50–200 MB file. For large RAW files [`read`] therefore loads the
//! file head, works out which byte ranges the metadata and preview parsers
//! will look at, and reads only those. The result is a buffer of the full
//! file length in which unread bytes are zero, so every parser works on it
//! unchanged (offsets stay valid, and the file size is still `len()`).
//! The buffer is zero-allocated, so unread parts take no memory.
//!
//! Whenever the plan cannot be trusted (unknown layout, no preview found,
//! too many or too large ranges, damaged structures) the rest of the file
//! is read as well, so the outcome is never worse than reading everything.

use crate::format::FileFormat;
use crate::io_gate::{Priority, Turn};
use crate::limits::LoadError;
use crate::preview::tiff;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;

/// Files smaller than this are read whole: planning would gain little.
const SPARSE_MIN: u64 = 16 * 1024 * 1024;
/// Bytes read first, to detect the format and start planning.
const HEAD: usize = 256 * 1024;
/// Reads are aligned to and merged at this granularity.
const ALIGN: usize = 64 * 1024;
/// Planning rounds before giving up and reading the rest.
const MAX_ROUNDS: usize = 8;
/// More separate ranges than this in one round means reading the rest.
const MAX_RANGES: usize = 256;
/// Bytes read per call, so progress and cancellation stay responsive.
const CHUNK: usize = 1024 * 1024;
/// CR3 boxes walked at most before the media data.
const MAX_BOXES: usize = 64;

/// Reads of at least this many bytes take turns on spinning disks (see
/// [`crate::io_gate`]).
const LARGE_READ: usize = 16 * 1024 * 1024;

/// What a read is doing, for progress display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Bytes read so far, and bytes that will be read in total (which
    /// grows while planning).
    Reading { done: u64, total: u64 },
    /// Waiting while the disk serves another large read.
    WaitingForDisk,
}

/// Progress callback; return `false` to cancel.
pub type Progress<'a> = &'a mut dyn FnMut(Status) -> bool;

/// No progress display and no cancellation.
pub fn quietly(_: Status) -> bool {
    true
}

/// Read `path`, refusing anything that is not a regular file or that is
/// larger than `limit`. Large RAW files are read sparsely (see the module
/// documentation); everything else is read whole. `priority` decides who
/// goes first when large reads share a spinning disk.
pub fn read(
    path: &Path,
    limit: u64,
    priority: Priority,
    progress: Progress,
) -> Result<Vec<u8>, LoadError> {
    let display = path.display().to_string();
    let io_err = |source| LoadError::Io {
        path: display.clone(),
        source,
    };
    let mut file = File::open(path).map_err(io_err)?;
    let meta = file.metadata().map_err(io_err)?;
    if !meta.is_file() {
        return Err(LoadError::NotAFile { path: display });
    }
    if meta.len() > limit {
        return Err(LoadError::TooLarge {
            path: display,
            size: meta.len(),
            limit,
        });
    }
    let len = usize::try_from(meta.len()).map_err(|_| LoadError::TooLarge {
        path: display.clone(),
        size: meta.len(),
        limit,
    })?;
    let ext = path.extension().and_then(|e| e.to_str());
    let tuning = (meta.len() >= SPARSE_MIN).then_some(Tuning::DEFAULT);
    let gate = Some((path, priority));
    match load(&mut file, len, ext, tuning, gate, progress) {
        Ok(buf) => Ok(buf),
        Err(Stop::Cancelled) => Err(LoadError::Cancelled),
        Err(Stop::Io(source)) => Err(LoadError::Io {
            path: display,
            source,
        }),
    }
}

/// How a sparse read is done (small values let tests use small files).
#[derive(Clone, Copy)]
struct Tuning {
    head: usize,
    align: usize,
    /// Read everything once the plan exceeds `len * share_pct / 100`.
    share_pct: usize,
}

impl Tuning {
    const DEFAULT: Tuning = Tuning {
        head: HEAD,
        align: ALIGN,
        share_pct: 50,
    };
}

/// Read `len` bytes of `src`: sparsely with `tuning`, else all of it.
fn load<R: Read + Seek>(
    src: &mut R,
    len: usize,
    ext: Option<&str>,
    tuning: Option<Tuning>,
    gate: Option<(&Path, Priority)>,
    progress: Progress,
) -> Result<Vec<u8>, Stop> {
    let mut reader = Reader {
        file: src,
        gate,
        buf: vec![0u8; len],
        have: Vec::new(),
        done: 0,
        progress,
    };
    match tuning {
        Some(t) => reader.sparse(ext, t)?,
        None => reader.fill(0..len)?,
    }
    Ok(reader.buf)
}

#[derive(Debug)]
enum Stop {
    Cancelled,
    Io(std::io::Error),
}

impl From<std::io::Error> for Stop {
    fn from(e: std::io::Error) -> Self {
        Stop::Io(e)
    }
}

struct Reader<'a, R> {
    file: &'a mut R,
    /// File path and priority, to take turns on spinning disks.
    gate: Option<(&'a Path, Priority)>,
    /// Full-length buffer; zero wherever nothing was read.
    buf: Vec<u8>,
    /// Loaded ranges, sorted and non-overlapping.
    have: Vec<Range<usize>>,
    done: u64,
    progress: Progress<'a>,
}

impl<R: Read + Seek> Reader<'_, R> {
    fn sparse(&mut self, ext: Option<&str>, t: Tuning) -> Result<(), Stop> {
        let len = self.buf.len();
        self.fill(0..t.head.min(len))?;
        let format = FileFormat::detect(&self.buf, ext);
        for _ in 0..MAX_ROUNDS {
            let Some(want) = plan(&self.buf, format) else {
                break;
            };
            let mut gaps = Vec::new();
            for r in &want {
                gaps.extend(self.missing(align(r, t.align, len)));
            }
            let gaps = merge(gaps);
            if gaps.is_empty() {
                if self.complete(format) {
                    return Ok(());
                }
                break;
            }
            let more: usize = gaps.iter().map(|g| g.len()).sum();
            // Reading most of the file anyway, or a scattered plan (seeks
            // cost more than reading through): read it all.
            let share = len / 100 * t.share_pct + len % 100 * t.share_pct / 100;
            if gaps.len() > MAX_RANGES || self.loaded() + more > share {
                break;
            }
            for g in gaps {
                self.fill(g)?;
            }
        }
        self.fill(0..len)
    }

    /// Whether the loaded data has everything the parsers need.
    fn complete(&self, format: FileFormat) -> bool {
        match format {
            FileFormat::Raf => crate::metadata::native::raf_embedded_jpeg(&self.buf).is_some(),
            FileFormat::Cr3 => {
                let end = self.have.first().map_or(0, |r| r.end);
                self.have.first().is_some_and(|r| r.start == 0)
                    && self.buf[..end].windows(4).any(|w| w == b"PRVW")
            }
            FileFormat::TiffRaw | FileFormat::Orf | FileFormat::Rw2 => {
                tiff::plan(&self.buf).has_preview
            }
            _ => false,
        }
    }

    fn loaded(&self) -> usize {
        self.have.iter().map(|r| r.len()).sum()
    }

    /// Parts of `want` not loaded yet.
    fn missing(&self, want: Range<usize>) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        let mut at = want.start;
        for h in &self.have {
            if h.end <= at {
                continue;
            }
            if h.start >= want.end {
                break;
            }
            if h.start > at {
                out.push(at..h.start);
            }
            at = at.max(h.end);
        }
        if at < want.end {
            out.push(at..want.end);
        }
        out
    }

    /// Read every not yet loaded byte of `range`.
    fn fill(&mut self, range: Range<usize>) -> Result<(), Stop> {
        let gaps = self.missing(range);
        let size: usize = gaps.iter().map(|g| g.len()).sum();
        let total = (self.loaded() + size) as u64;
        let progress = &mut self.progress;
        if !progress(Status::Reading {
            done: self.done,
            total,
        }) {
            return Err(Stop::Cancelled);
        }
        let mut wait = || progress(Status::WaitingForDisk);
        let mut turn = match self.gate {
            Some((path, priority)) if size >= LARGE_READ => {
                Turn::take(path, priority, &mut wait).ok_or(Stop::Cancelled)?
            }
            _ => None,
        };
        for g in gaps {
            self.file.seek(SeekFrom::Start(g.start as u64))?;
            let mut at = g.start;
            while at < g.end {
                let end = (at + CHUNK).min(g.end);
                self.file.read_exact(&mut self.buf[at..end])?;
                self.done += (end - at) as u64;
                at = end;
                let progress = &mut self.progress;
                if !progress(Status::Reading {
                    done: self.done,
                    total,
                }) {
                    return Err(Stop::Cancelled);
                }
                if let Some(t) = &mut turn
                    && !t.yield_to_foreground(&mut || progress(Status::WaitingForDisk))
                {
                    return Err(Stop::Cancelled);
                }
            }
            self.have.push(g);
            self.have = merge(std::mem::take(&mut self.have));
        }
        Ok(())
    }
}

/// Byte ranges the parsers need for this format, given what is loaded so
/// far (unloaded bytes are zero). `None`: no plan, read everything.
fn plan(data: &[u8], format: FileFormat) -> Option<Vec<Range<usize>>> {
    match format {
        FileFormat::Raf => raf_plan(data),
        FileFormat::Cr3 => cr3_plan(data),
        FileFormat::TiffRaw | FileFormat::Orf | FileFormat::Rw2 => {
            let p = tiff::plan(data);
            let mut want = p.meta;
            want.extend(p.images);
            Some(want)
        }
        _ => None,
    }
}

/// RAF: the header holds the offset and length of the embedded JPEG, which
/// carries both the EXIF metadata and the preview.
fn raf_plan(data: &[u8]) -> Option<Vec<Range<usize>>> {
    let be32 = |at: usize| -> Option<usize> {
        Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?) as usize)
    };
    let (off, len) = (be32(84)?, be32(88)?);
    let end = off.checked_add(len)?;
    (len > 0 && end <= data.len()).then(|| vec![0..92, off..end])
}

/// CR3: metadata (`moov`) and the preview (`uuid`/`PRVW`) come before the
/// media data (`mdat`); read everything up to it.
fn cr3_plan(data: &[u8]) -> Option<Vec<Range<usize>>> {
    let mut at = 0usize;
    for _ in 0..MAX_BOXES {
        let header = data.get(at..at.checked_add(16)?)?;
        let size = u32::from_be_bytes(header[0..4].try_into().ok()?) as usize;
        let kind = &header[4..8];
        if header[..8] == [0; 8] {
            // Not loaded yet: load this box header, then look again.
            return Some(std::iter::once(0..at + 16).collect());
        }
        if kind == b"mdat" {
            return Some(std::iter::once(0..at + 16).collect());
        }
        let size = match size {
            // 64-bit size follows the type.
            1 => usize::try_from(u64::from_be_bytes(header[8..16].try_into().ok()?)).ok()?,
            0 => return None,
            s => s,
        };
        if size < 8 {
            return None;
        }
        at = at.checked_add(size)?;
        if at >= data.len() {
            return None;
        }
    }
    None
}

/// Widen to the read granularity, within the file.
fn align(r: &Range<usize>, align: usize, len: usize) -> Range<usize> {
    let start = r.start / align * align;
    let end = r.end.div_ceil(align).saturating_mul(align).min(len);
    start.min(end)..end
}

/// Sort and join overlapping or touching ranges.
fn merge(mut v: Vec<Range<usize>>) -> Vec<Range<usize>> {
    v.retain(|r| !r.is_empty());
    v.sort_by_key(|r| r.start);
    let mut out: Vec<Range<usize>> = Vec::with_capacity(v.len());
    for r in v {
        match out.last_mut() {
            Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
            _ => out.push(r),
        }
    }
    out
}

/// Sparse-read in-memory `data` with tiny tuning, checking that every byte
/// is either the file's or zero (for the fuzz tests).
#[cfg(test)]
pub(crate) fn sparse_copy(data: &[u8], ext: Option<&str>) -> Vec<u8> {
    let t = Tuning {
        head: 16,
        align: 1,
        share_pct: 100,
    };
    let out = load(
        &mut std::io::Cursor::new(data),
        data.len(),
        ext,
        Some(t),
        None,
        &mut quietly,
    )
    .expect("reading from memory cannot fail");
    assert_eq!(out.len(), data.len());
    assert!(out.iter().zip(data).all(|(a, b)| a == b || *a == 0));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::native::{self, tests::*};
    use crate::preview::{self, Origin, Outcome};
    use std::io::{Cursor, Write};

    const MB: usize = 1024 * 1024;
    /// Stand-in for raw sensor data: never zero, so unread parts show.
    const RAW: u8 = 0xAB;

    fn real_jpeg() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(64, 48, image::Rgb([200, 120, 40]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Jpeg)
            .unwrap();
        out
    }

    /// Sparse read with production tuning; returns the data and bytes read.
    fn sparse(data: &[u8], ext: &str) -> (Vec<u8>, u64) {
        let mut read = 0;
        let out = load(
            &mut Cursor::new(data),
            data.len(),
            Some(ext),
            Some(Tuning::DEFAULT),
            None,
            &mut |s| {
                if let Status::Reading { done, .. } = s {
                    read = done;
                }
                true
            },
        )
        .unwrap();
        (out, read)
    }

    fn put(file: &mut [u8], at: usize, bytes: &[u8]) {
        file[at..at + bytes.len()].copy_from_slice(bytes);
    }

    /// RAF: header pointing at an EXIF-carrying JPEG 1 MB in, raw data after.
    fn raf() -> Vec<u8> {
        let mut jpeg = jpeg_with_exif(&tiff_blob(&sample_fields()));
        jpeg.truncate(jpeg.len() - 2);
        jpeg.extend_from_slice(&real_jpeg()[2..]);
        let mut file = vec![RAW; 40 * MB];
        put(&mut file, 0, b"FUJIFILMCCD-RAW 0201FF383501");
        put(&mut file, 84, &(MB as u32).to_be_bytes());
        put(&mut file, 88, &(jpeg.len() as u32).to_be_bytes());
        put(&mut file, MB, &jpeg);
        file
    }

    /// TIFF RAW: IFD0 -> SubIFD 3 MB in -> JPEG strip 5 MB in, plus a
    /// lossless-JPEG raw strip (which must not be read) 10 MB in.
    fn tiff_raw(with_preview: bool) -> Vec<u8> {
        let jpeg = real_jpeg();
        let mut lossless = b"\xFF\xD8\xFF\xC3\x00\x0B\x08\x00\x10\x00\x10\x01\x01\x11\x00".to_vec();
        lossless.resize(20 * MB, RAW);
        let mut file = vec![RAW; 40 * MB];
        let entry = |tag: u16, typ: u16, cnt: u32, val: u32| {
            let mut v = Vec::new();
            v.extend(tag.to_le_bytes());
            v.extend(typ.to_le_bytes());
            v.extend(cnt.to_le_bytes());
            v.extend(val.to_le_bytes());
            v
        };
        let mut ifd0 = b"II*\0\x08\0\0\0".to_vec();
        ifd0.extend(2u16.to_le_bytes());
        ifd0.extend(entry(0x014A, 4, 1, 3 * MB as u32));
        ifd0.extend(entry(0x0110, 2, 6, 64)); // Model, value at 64
        ifd0.extend(0u32.to_le_bytes());
        put(&mut file, 0, &ifd0);
        put(&mut file, 64, b"Test1\0");
        let mut sub = 2u16.to_le_bytes().to_vec();
        sub.extend(0u32.to_le_bytes()); // patched below
        let strip = |at: usize, len: usize| {
            let mut v = 3u16.to_le_bytes().to_vec();
            v.extend(entry(0x0103, 3, 1, 6));
            v.extend(entry(0x0111, 4, 1, at as u32));
            v.extend(entry(0x0117, 4, 1, len as u32));
            v.extend(0u32.to_le_bytes());
            v
        };
        // SubIFDs: two of them, 3 MB and 3 MB + 64.
        put(&mut file, 0x0A, &entry(0x014A, 4, 2, 256));
        put(&mut file, 256, &(3 * MB as u32).to_le_bytes());
        put(&mut file, 260, &(3 * MB as u32 + 64).to_le_bytes());
        put(&mut file, 3 * MB + 64, &strip(10 * MB, lossless.len()));
        put(&mut file, 10 * MB, &lossless);
        if with_preview {
            put(&mut file, 3 * MB, &strip(5 * MB, jpeg.len()));
            put(&mut file, 5 * MB, &jpeg);
        } else {
            put(&mut file, 3 * MB, &[0, 0, 0, 0, 0, 0]);
        }
        file
    }

    /// CR3: ftyp, moov with CMT1, uuid with PRVW, then 30 MB of mdat.
    fn cr3() -> Vec<u8> {
        let boxed = |name: &[u8; 4], payload: &[u8]| {
            let mut v = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
            v.extend_from_slice(name);
            v.extend_from_slice(payload);
            v
        };
        let mut file = boxed(b"ftyp", b"crx \0\0\0\x01crx isom");
        file.extend(boxed(
            b"moov",
            &boxed(b"CMT1", &tiff_blob(&sample_fields())),
        ));
        let mut prvw = vec![0u8; 8];
        prvw.extend(real_jpeg());
        file.extend(boxed(b"uuid", &boxed(b"PRVW", &prvw)));
        file.extend(boxed(b"mdat", &vec![RAW; 30 * MB]));
        file
    }

    fn assert_same_results(sparse: &[u8], full: &[u8], format: FileFormat) -> Vec<String> {
        let names = |d: &[u8]| {
            let out = native::read(d, format).unwrap();
            out.entries
                .iter()
                .map(|e| format!("{}={}", e.name, e.value))
                .collect::<Vec<_>>()
        };
        assert_eq!(names(sparse), names(full));
        assert!(!names(full).is_empty(), "sample should carry metadata");
        let Outcome::Ready(a) = preview::generate(sparse, format, 256) else {
            panic!("sparse data should have a preview");
        };
        let Outcome::Ready(b) = preview::generate(full, format, 256) else {
            panic!("full data should have a preview");
        };
        assert_eq!(a.origin, Origin::Embedded);
        assert_eq!(a.image, b.image);
        names(sparse)
    }

    #[test]
    fn raf_reads_header_and_preview_only() {
        let file = raf();
        let (data, read) = sparse(&file, "raf");
        assert!(read < 2 * MB as u64, "read {read} bytes");
        assert_eq!(data[30 * MB], 0, "raw data must not be read");
        assert_same_results(&data, &file, FileFormat::Raf);
    }

    #[test]
    fn tiff_raw_follows_ifds_and_skips_lossless_raw() {
        let file = tiff_raw(true);
        let (data, read) = sparse(&file, "nef");
        assert!(read < 2 * MB as u64, "read {read} bytes");
        assert_eq!(data[12 * MB], 0, "lossless raw strip must not be read");
        let names = assert_same_results(&data, &file, FileFormat::TiffRaw);
        assert!(names.iter().any(|n| n.contains("Test1")), "{names:?}");
        // The EXIF parser only gets the metadata part.
        let end = crate::preview::tiff::metadata_copy(&file).unwrap().len();
        assert!(end < 4 * MB, "metadata ends at {end}");
    }

    #[test]
    fn tiff_raw_without_preview_is_read_whole() {
        let file = tiff_raw(false);
        let (data, read) = sparse(&file, "nef");
        assert_eq!(read, file.len() as u64);
        assert!(data == file);
    }

    #[test]
    fn cr3_reads_up_to_media_data() {
        let file = cr3();
        let (data, read) = sparse(&file, "cr3");
        assert!(read < MB as u64, "read {read} bytes");
        assert_eq!(data[20 * MB], 0);
        assert_same_results(&data, &file, FileFormat::Cr3);
    }

    #[test]
    fn other_formats_are_read_whole() {
        let mut file = real_jpeg();
        file.resize(20 * MB, RAW);
        let (data, read) = sparse(&file, "jpg");
        assert_eq!(read, file.len() as u64);
        assert!(data == file);
    }

    #[test]
    fn damaged_plans_fall_back_to_whole_file() {
        let mut file = raf();
        put(&mut file, 88, &u32::MAX.to_be_bytes());
        let (data, _) = sparse(&file, "raf");
        assert!(data == file);
    }

    #[test]
    fn cancels_and_enforces_limits() {
        let file = raf();
        let r = load(
            &mut Cursor::new(&file),
            file.len(),
            None,
            None,
            None,
            &mut |s| !matches!(s, Status::Reading { done, .. } if done >= 3 * MB as u64),
        );
        assert!(matches!(r, Err(Stop::Cancelled)));

        let dir = std::env::temp_dir().join(format!("snapinfo-source-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.bin");
        std::fs::File::create(&p)
            .unwrap()
            .write_all(&[7u8; 100])
            .unwrap();
        assert_eq!(
            read(&p, 100, Priority::Foreground, &mut quietly).unwrap(),
            vec![7u8; 100]
        );
        assert!(matches!(
            read(&p, 99, Priority::Foreground, &mut quietly),
            Err(LoadError::TooLarge { .. })
        ));
        assert!(matches!(
            read(&dir, 99, Priority::Foreground, &mut quietly),
            Err(LoadError::NotAFile { .. }) | Err(LoadError::Io { .. })
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ranges_merge_and_align() {
        assert_eq!(
            merge(vec![5..9, 0..3, 3..4, 8..12, 20..20]),
            vec![0..4, 5..12]
        );
        assert_eq!(align(&(70_000..70_001), ALIGN, 100_000), 65_536..100_000);
    }
}
