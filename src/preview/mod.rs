//! Preview generation for standard images and camera RAW files.
//!
//! - JPEG, PNG, TIFF, WebP, GIF and BMP are decoded with the `image` crate
//!   under explicit decoder limits.
//! - RAW files show the largest *embedded* JPEG preview that decodes
//!   (cameras store a full-size or near full-size JPEG in the file).
//! - If nothing can be produced the caller gets [`Outcome::Unavailable`]
//!   with a plain-language reason, shown as "No preview available".

pub mod tiff;

use crate::format::FileFormat;
use crate::metadata::native;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage};
use std::io::Cursor;
use std::ops::Range;

/// Largest image dimension accepted by the decoders.
const MAX_DIMENSION: u32 = 32_768;
/// Largest allocation a single decode may make.
const MAX_DECODE_ALLOC: u64 = 1024 * 1024 * 1024;
/// How many embedded JPEG candidates are tried at most.
const MAX_CANDIDATES: usize = 8;
/// How far into an unknown file the last-resort JPEG scan looks.
const SCAN_LIMIT: usize = 64 * 1024 * 1024;

/// A ready-to-display preview.
pub struct Preview {
    /// Downscaled, correctly oriented RGBA image.
    pub image: RgbaImage,
    /// Size of the decoded source image before downscaling (after orientation).
    pub source_size: (u32, u32),
    /// Where the preview came from, for the status line.
    pub origin: Origin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The image itself was decoded.
    Decoded,
    /// An embedded JPEG preview (RAW files).
    Embedded,
    /// A small uncompressed thumbnail: the only image data available.
    LowResThumbnail,
}

/// Result of preview generation.
pub enum Outcome {
    Ready(Preview),
    /// No preview could be produced; the string explains why.
    Unavailable(String),
}

/// Build a preview no larger than `max_dim` pixels on its longest side.
pub fn generate(data: &[u8], format: FileFormat, max_dim: u32) -> Outcome {
    let direct = match format {
        FileFormat::Jpeg => Some(ImageFormat::Jpeg),
        FileFormat::Png => Some(ImageFormat::Png),
        FileFormat::Tiff => Some(ImageFormat::Tiff),
        FileFormat::WebP => Some(ImageFormat::WebP),
        FileFormat::Gif => Some(ImageFormat::Gif),
        FileFormat::Bmp => Some(ImageFormat::Bmp),
        _ => None,
    };
    let mut last_error = None;
    if let Some(fmt) = direct {
        match decode(data, fmt) {
            Ok((img, orient)) => return finish(img, orient, max_dim, Origin::Decoded),
            Err(e) => last_error = Some(e),
        }
    }

    // RAW files, and standard files that failed to decode (e.g. an exotic
    // TIFF that still carries a JPEG thumbnail): try embedded JPEGs.
    let candidates = embedded_candidates(data, format);
    let hint = orientation_hint(data, format);
    for range in candidates.into_iter().take(MAX_CANDIDATES) {
        match decode(&data[range], ImageFormat::Jpeg) {
            Ok((img, own)) => {
                // Embedded previews are usually stored unrotated; the RAW's
                // own orientation tag applies unless the JPEG has one.
                let orient = if own != Orientation::NoTransforms {
                    own
                } else {
                    hint.unwrap_or(Orientation::NoTransforms)
                };
                return finish(img, orient, max_dim, Origin::Embedded);
            }
            Err(e) => last_error = Some(e),
        }
    }

    // Last resort: an uncompressed RGB thumbnail (e.g. Lightroom panorama
    // DNGs carry only a 160×120 one besides the linear raw data).
    if matches!(
        format,
        FileFormat::Tiff | FileFormat::TiffRaw | FileFormat::Orf | FileFormat::Rw2
    ) && let Some(img) = rgb_thumbnail(data)
    {
        let hint = orientation_hint(data, format).unwrap_or(Orientation::NoTransforms);
        return finish(img, hint, max_dim, Origin::LowResThumbnail);
    }

    Outcome::Unavailable(match (format, last_error) {
        (FileFormat::Heif, _) => "HEIF/HEIC images cannot be previewed yet.".into(),
        (FileFormat::Unknown, _) => "This file type is not recognised as an image.".into(),
        (FileFormat::AppleDouble, _) => native::APPLE_DOUBLE.into(),
        (f, None) if f.is_raw() => "This RAW file does not contain an embedded preview.".into(),
        (_, None) => "No image data was found in this file.".into(),
        (_, Some(e)) => format!("The image data could not be decoded ({e})."),
    })
}

/// Build a small thumbnail quickly. Prefers the smallest embedded JPEG that
/// is still at least half of `size` (EXIF thumbnails, RAW previews) and
/// falls back to decoding the whole image.
pub fn thumbnail(data: &[u8], format: FileFormat, size: u32) -> Outcome {
    let mut candidates = match format {
        FileFormat::Jpeg => jpeg_exif_tiff(data)
            .map(|base| {
                tiff::embedded_jpegs(&data[base..])
                    .into_iter()
                    .map(|r| r.start + base..r.end + base)
                    .collect()
            })
            .unwrap_or_default(),
        _ => embedded_candidates(data, format),
    };
    candidates.sort_by_key(|r| r.len());
    if !candidates.is_empty() {
        let hint = orientation_hint(data, format).unwrap_or(Orientation::NoTransforms);
        for range in candidates.into_iter().take(MAX_CANDIDATES) {
            if let Ok((img, own)) = decode(&data[range], ImageFormat::Jpeg)
                && img.width().max(img.height()) >= size / 2
            {
                let orient = if own != Orientation::NoTransforms {
                    own
                } else {
                    hint
                };
                return finish(img, orient, size, Origin::Embedded);
            }
        }
    }
    generate(data, format, size)
}

/// Offset of the TIFF header inside a JPEG's APP1 "Exif" segment.
fn jpeg_exif_tiff(data: &[u8]) -> Option<usize> {
    let mut pos = 2usize;
    for _ in 0..64 {
        let marker = data.get(pos..pos + 2)?;
        if marker[0] != 0xFF {
            return None;
        }
        // Start of scan or end of image: no more metadata segments.
        if matches!(marker[1], 0xDA | 0xD9) {
            return None;
        }
        let len = u16::from_be_bytes(data.get(pos + 2..pos + 4)?.try_into().ok()?) as usize;
        if marker[1] == 0xE1 && data.get(pos + 4..pos + 10) == Some(b"Exif\0\0") {
            return Some(pos + 10);
        }
        pos = pos.checked_add(2 + len)?;
    }
    None
}

fn rgb_thumbnail(data: &[u8]) -> Option<DynamicImage> {
    tiff::embedded_rgb(data).into_iter().find_map(|r| {
        let px = r.pixels(data)?;
        image::RgbImage::from_raw(r.width, r.height, px).map(DynamicImage::ImageRgb8)
    })
}

fn limits() -> Limits {
    let mut l = Limits::default();
    l.max_image_width = Some(MAX_DIMENSION);
    l.max_image_height = Some(MAX_DIMENSION);
    l.max_alloc = Some(MAX_DECODE_ALLOC);
    l
}

/// Decode with limits, returning the image and its own EXIF orientation.
fn decode(bytes: &[u8], fmt: ImageFormat) -> Result<(DynamicImage, Orientation), String> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), fmt);
    reader.limits(limits());
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let orient = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let img = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    Ok((img, orient))
}

fn finish(mut img: DynamicImage, orient: Orientation, max_dim: u32, origin: Origin) -> Outcome {
    img.apply_orientation(orient);
    let source_size = (img.width(), img.height());
    if img.width() > max_dim || img.height() > max_dim {
        img = img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle);
    }
    Outcome::Ready(Preview {
        image: img.into_rgba8(),
        source_size,
        origin,
    })
}

/// Embedded JPEG streams, best candidates first.
fn embedded_candidates(data: &[u8], format: FileFormat) -> Vec<Range<usize>> {
    let mut c = Vec::new();
    match format {
        FileFormat::Raf => {
            if let Some(jpeg) = native::raf_embedded_jpeg(data) {
                let start = jpeg.as_ptr() as usize - data.as_ptr() as usize;
                c.push(start..start + jpeg.len());
            }
        }
        FileFormat::Cr3 => c.extend(cr3_preview(data)),
        FileFormat::Tiff | FileFormat::TiffRaw | FileFormat::Orf | FileFormat::Rw2 => {
            c.extend(tiff::embedded_jpegs(data));
        }
        _ => {}
    }
    if c.is_empty() && format.is_raw() {
        c.extend(scan_for_jpegs(data));
    }
    c
}

/// CR3 stores a ~1620×1080 JPEG in the `PRVW` box inside a `uuid` box.
fn cr3_preview(data: &[u8]) -> Option<Range<usize>> {
    let hay = &data[..data.len().min(SCAN_LIMIT)];
    let pos = hay.windows(4).position(|w| w == b"PRVW")?;
    let size_at = pos.checked_sub(4)?;
    let size = u32::from_be_bytes(data.get(size_at..pos)?.try_into().ok()?) as usize;
    let end = size_at.checked_add(size)?.min(data.len());
    let body = data.get(pos + 4..end)?;
    let soi = body.windows(3).position(|w| w == b"\xFF\xD8\xFF")?;
    let start = pos + 4 + soi;
    Some(start..end)
}

/// Last resort for unknown RAW layouts: JPEG SOI markers in the file,
/// each candidate running to the next marker or the end of the file.
fn scan_for_jpegs(data: &[u8]) -> Vec<Range<usize>> {
    let hay = &data[..data.len().min(SCAN_LIMIT)];
    let starts: Vec<usize> = hay
        .windows(3)
        .enumerate()
        .filter(|(_, w)| *w == b"\xFF\xD8\xFF")
        .map(|(i, _)| i)
        .take(MAX_CANDIDATES)
        .collect();
    let mut out: Vec<Range<usize>> = starts
        .iter()
        .enumerate()
        .map(|(n, &s)| s..starts.get(n + 1).copied().unwrap_or(data.len()))
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.len()));
    out
}

/// Orientation of the RAW file itself (IFD0), used for embedded previews.
fn orientation_hint(data: &[u8], format: FileFormat) -> Option<Orientation> {
    let out = native::read(data, format).ok()?;
    let e = out
        .entries
        .iter()
        .find(|e| e.name == "Orientation" && e.source == "IFD0")?;
    let n: u8 = e.raw.as_deref().unwrap_or(&e.value).trim().parse().ok()?;
    Orientation::from_exif(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;

    fn jpeg(w: u32, h: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, image::Rgba([200, 10, 10, 255]));
        let mut out = Vec::new();
        JpegEncoder::new(&mut out)
            .encode_image(&DynamicImage::ImageRgba8(img).to_rgb8())
            .unwrap();
        out
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, image::Rgba([0, 0, 255, 128]));
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn decodes_and_downscales() {
        let Outcome::Ready(p) = generate(&jpeg(400, 200), FileFormat::Jpeg, 100) else {
            panic!("expected preview");
        };
        assert_eq!(p.source_size, (400, 200));
        assert_eq!(p.image.dimensions(), (100, 50));
        assert_eq!(p.origin, Origin::Decoded);
        assert!(matches!(
            generate(&png(10, 10), FileFormat::Png, 100),
            Outcome::Ready(_)
        ));
    }

    #[test]
    fn raf_uses_embedded_jpeg() {
        let j = jpeg(64, 48);
        let mut raf = b"FUJIFILMCCD-RAW 0201FF383501".to_vec();
        raf.resize(100, 0);
        raf[84..88].copy_from_slice(&100u32.to_be_bytes());
        raf[88..92].copy_from_slice(&(j.len() as u32).to_be_bytes());
        raf.extend_from_slice(&j);
        let Outcome::Ready(p) = generate(&raf, FileFormat::Raf, 1000) else {
            panic!("expected preview");
        };
        assert_eq!(p.origin, Origin::Embedded);
        assert_eq!(p.source_size, (64, 48));
    }

    #[test]
    fn unknown_raw_layout_uses_marker_scan() {
        let mut data = b"IIRO\xFF\xFF\xFF\xFF garbage".to_vec();
        data.extend(jpeg(32, 16));
        let Outcome::Ready(p) = generate(&data, FileFormat::Orf, 1000) else {
            panic!("expected preview");
        };
        assert_eq!(p.source_size, (32, 16));
    }

    #[test]
    fn explains_missing_preview() {
        let Outcome::Unavailable(why) = generate(b"IIU\0\x08\0\0\0", FileFormat::Rw2, 100) else {
            panic!("expected unavailable");
        };
        assert!(
            why.contains("does not contain an embedded preview"),
            "{why}"
        );
        let Outcome::Unavailable(why) = generate(b"\xFF\xD8\xFF\xE0junk", FileFormat::Jpeg, 100)
        else {
            panic!("expected unavailable");
        };
        assert!(why.contains("could not be decoded"), "{why}");
        assert!(matches!(
            generate(b"\0\0\0\x18ftypheic", FileFormat::Heif, 100),
            Outcome::Unavailable(_)
        ));
    }

    #[test]
    fn thumbnail_prefers_small_embedded_jpeg() {
        // RAF whose embedded JPEG is small: thumbnail must come from it.
        let j = jpeg(120, 80);
        let mut raf = b"FUJIFILMCCD-RAW 0201FF383501".to_vec();
        raf.resize(100, 0);
        raf[84..88].copy_from_slice(&100u32.to_be_bytes());
        raf[88..92].copy_from_slice(&(j.len() as u32).to_be_bytes());
        raf.extend_from_slice(&j);
        let Outcome::Ready(p) = thumbnail(&raf, FileFormat::Raf, 100) else {
            panic!("expected thumbnail");
        };
        assert_eq!(p.image.dimensions(), (100, 67));
        // Plain JPEG without EXIF falls back to a full decode.
        let Outcome::Ready(p) = thumbnail(&jpeg(300, 300), FileFormat::Jpeg, 100) else {
            panic!("expected thumbnail");
        };
        assert_eq!(p.origin, Origin::Decoded);
        assert_eq!(
            jpeg_exif_tiff(b"\xFF\xD8\xFF\xE1\x00\x10Exif\0\0II*\0"),
            Some(12)
        );
        assert_eq!(jpeg_exif_tiff(b"\xFF\xD8\xFF\xE1\xFF"), None);
    }

    #[test]
    fn truncated_images_never_panic() {
        let j = jpeg(50, 50);
        for cut in (0..j.len()).step_by(7) {
            let _ = generate(&j[..cut], FileFormat::Jpeg, 64);
        }
        let p = png(20, 20);
        for cut in (0..p.len()).step_by(5) {
            let _ = generate(&p[..cut], FileFormat::Png, 64);
        }
    }
}
