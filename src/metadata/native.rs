//! Native (pure Rust) metadata backend built on `kamadak-exif`.
//!
//! `kamadak-exif` handles TIFF, TIFF-based RAW, JPEG, PNG, WebP and HEIF.
//! A few RAW formats need help to locate their EXIF block:
//! - ORF / RW2 are TIFF with a non-standard magic number,
//! - RAF stores its EXIF inside an embedded JPEG,
//! - CR3 stores TIFF streams in `CMT1`..`CMT4` boxes.
//!
//! All offsets read from the file are bounds-checked.

use super::groups::{classify, label_override};
use super::{Entry, Group};
use crate::format::FileFormat;
use crate::limits::{MAX_VALUE_CHARS, truncate_chars};
use exif::{Context, Exif, Field, In, Reader, Tag, Value};
use std::io::Cursor;

/// Result of a native read.
#[derive(Debug, Default)]
pub struct NativeOutput {
    pub entries: Vec<Entry>,
    pub warnings: Vec<String>,
}

/// Explanation shown for macOS `._` files.
pub const APPLE_DOUBLE: &str = "This is a macOS metadata file (a \"._\" AppleDouble file \
     created when copying from a Mac), not a photo. The real photo has the same name \
     without the \"._\" prefix.";

/// Binary values longer than this are summarised instead of dumped as hex.
const MAX_BINARY_DISPLAY: usize = 64;
/// How far into a CR3 file to look for the metadata boxes.
const CR3_SEARCH_LIMIT: usize = 4 * 1024 * 1024;

/// Read EXIF metadata from an in-memory file.
pub fn read(data: &[u8], format: FileFormat) -> Result<NativeOutput, String> {
    let mut out = NativeOutput::default();
    let mut gps = Vec::new();
    match format {
        FileFormat::Unknown => return Err("Unrecognised file format".into()),
        FileFormat::AppleDouble => return Err(APPLE_DOUBLE.into()),
        FileFormat::Raf => {
            let jpeg = raf_embedded_jpeg(data).ok_or("RAF: embedded JPEG not found")?;
            if let Some(exif) = parse(Source::Container(jpeg), &mut out.warnings)? {
                collect(&exif, None, &mut out, &mut gps);
            }
        }
        FileFormat::Orf | FileFormat::Rw2 => {
            if data.len() < 8 {
                return Err("File is too short to be a RAW image".into());
            }
            let mut buf = tiff_metadata(data);
            // Replace the vendor magic with the standard TIFF magic number 42.
            if buf.starts_with(b"II") {
                buf[2..4].copy_from_slice(&[0x2A, 0x00]);
            } else {
                buf[2..4].copy_from_slice(&[0x00, 0x2A]);
            }
            if let Some(exif) = parse(Source::Tiff(buf), &mut out.warnings)? {
                collect(&exif, None, &mut out, &mut gps);
            }
        }
        FileFormat::Cr3 => read_cr3(data, &mut out, &mut gps)?,
        FileFormat::Tiff | FileFormat::TiffRaw => {
            if let Some(exif) = parse(Source::Tiff(tiff_metadata(data)), &mut out.warnings)? {
                collect(&exif, None, &mut out, &mut gps);
            }
        }
        _ => {
            if let Some(exif) = parse(Source::Container(data), &mut out.warnings)? {
                collect(&exif, None, &mut out, &mut gps);
            }
        }
    }
    out.entries.extend(gps_position(&gps));
    Ok(out)
}

/// The metadata of a TIFF-based file, for the EXIF parser (which needs an
/// owned buffer). The rest of a RAW file is image data, which may not even
/// have been read (see [`crate::source`]) and is left out of the copy.
fn tiff_metadata(data: &[u8]) -> Vec<u8> {
    crate::preview::tiff::metadata_copy(data).unwrap_or_else(|| data.to_vec())
}

enum Source<'a> {
    Container(&'a [u8]),
    Tiff(Vec<u8>),
}

/// Parse EXIF, keeping partial results and turning damage into warnings.
/// Returns `Ok(None)` if the file simply has no EXIF block.
fn parse(src: Source<'_>, warnings: &mut Vec<String>) -> Result<Option<Exif>, String> {
    let mut reader = Reader::new();
    reader.continue_on_error(true);
    let result = match src {
        Source::Container(bytes) => reader.read_from_container(&mut Cursor::new(bytes)),
        Source::Tiff(buf) => reader.read_raw(buf),
    };
    let result = result.or_else(|e| {
        e.distill_partial_result(|errors| {
            warnings.extend(
                errors
                    .iter()
                    .map(|e| format!("Damaged metadata skipped: {e}")),
            );
        })
    });
    match result {
        Ok(exif) => Ok(Some(exif)),
        Err(exif::Error::NotFound(_)) => {
            warnings.push("No EXIF metadata found in this file".into());
            Ok(None)
        }
        Err(e) => Err(format!("Could not read EXIF metadata: {e}")),
    }
}

/// CR3: TIFF streams live in CMT1 (IFD0), CMT2 (Exif IFD) and CMT4 (GPS IFD).
/// Each is a standalone TIFF whose tags sit in its IFD0, so they are
/// re-interpreted in the right context.
fn read_cr3(data: &[u8], out: &mut NativeOutput, gps: &mut Vec<Field>) -> Result<(), String> {
    let boxes = [
        (b"CMT1", None, "IFD0"),
        (b"CMT2", Some(Context::Exif), "ExifIFD"),
        (b"CMT4", Some(Context::Gps), "GPS"),
    ];
    let mut found = false;
    for (name, ctx, _) in boxes {
        let Some(payload) = find_box(data, name, CR3_SEARCH_LIMIT) else {
            continue;
        };
        if let Some(exif) = parse(Source::Tiff(payload.to_vec()), &mut out.warnings)? {
            found = true;
            collect(&exif, ctx, out, gps);
        }
    }
    if !found {
        out.warnings.push("CR3: no metadata boxes found".into());
    }
    Ok(())
}

/// Find an ISO-BMFF box by type and return its payload.
fn find_box<'a>(data: &'a [u8], name: &[u8; 4], limit: usize) -> Option<&'a [u8]> {
    let hay = &data[..data.len().min(limit)];
    let pos = hay.windows(4).position(|w| w == name)?;
    let size_at = pos.checked_sub(4)?;
    let size = u32::from_be_bytes(data.get(size_at..pos)?.try_into().ok()?) as usize;
    let end = size_at.checked_add(size)?;
    data.get(pos + 4..end)
}

/// RAF header: big-endian JPEG offset at byte 84 and length at byte 88.
pub fn raf_embedded_jpeg(data: &[u8]) -> Option<&[u8]> {
    let be32 = |at: usize| -> Option<usize> {
        Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?) as usize)
    };
    let off = be32(84)?;
    let len = be32(88)?;
    let jpeg = data.get(off..off.checked_add(len)?)?;
    jpeg.starts_with(b"\xFF\xD8").then_some(jpeg)
}

/// Convert all fields of `exif` to entries. When `remap` is set, tags found
/// in IFD0 are re-interpreted in that context (used for CR3).
fn collect(exif: &Exif, remap: Option<Context>, out: &mut NativeOutput, gps: &mut Vec<Field>) {
    for f in exif.fields() {
        let field = match remap {
            Some(ctx) if f.tag.context() == Context::Tiff => Field {
                tag: Tag(ctx, f.tag.number()),
                ifd_num: f.ifd_num,
                value: f.value.clone(),
            },
            _ => f.clone(),
        };
        let is_gps = field.tag.context() == Context::Gps;
        if is_gps {
            gps.push(field.clone());
        }
        // Units such as resolution units are looked up in the same Exif;
        // for re-mapped fields that lookup would be wrong, so skip it.
        let value = refine_value(&field).unwrap_or_else(|| {
            if remap.is_some() {
                format_value(&field, None)
            } else {
                format_value(&field, Some(exif))
            }
        });
        let name = field.tag.to_string();
        let label = label_override(&name)
            .or_else(|| field.tag.description())
            .unwrap_or(&name)
            .to_owned();
        let thumbnail = field.ifd_num == In::THUMBNAIL && field.tag.context() == Context::Tiff;
        let raw = raw_value(&field.value).filter(|r| *r != value);
        out.entries.push(Entry {
            group: classify(&name, is_gps, thumbnail),
            name,
            label,
            value,
            raw,
            source: source_name(&field),
        });
    }
}

fn source_name(f: &Field) -> String {
    match f.tag.context() {
        Context::Tiff => match f.ifd_num.index() {
            0 => "IFD0".into(),
            n => format!("IFD{n}"),
        },
        Context::Exif => "ExifIFD".into(),
        Context::Gps => "GPS".into(),
        Context::Interop => "InteropIFD".into(),
        _ => "Unknown".into(),
    }
}

/// Human friendly value of a field.
fn format_value(f: &Field, exif: Option<&Exif>) -> String {
    let s = match &f.value {
        Value::Ascii(parts) => parts
            .iter()
            .map(|p| {
                String::from_utf8_lossy(p)
                    .trim_end_matches(['\0', ' '])
                    .to_owned()
            })
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
        Value::Undefined(bytes, _) if f.tag == Tag::MakerNote => {
            format!(
                "{} bytes of manufacturer data (switch to the ExifTool backend to decode)",
                bytes.len()
            )
        }
        Value::Undefined(bytes, _) | Value::Byte(bytes) if bytes.len() > MAX_BINARY_DISPLAY => {
            format!("(binary data, {} bytes)", bytes.len())
        }
        _ => match exif {
            Some(exif) => f.display_value().with_unit(exif).to_string(),
            None => f.display_value().with_unit(()).to_string(),
        },
    };
    truncate_chars(&s, MAX_VALUE_CHARS)
}

/// Photographer-friendly values for tags whose standard rendering is
/// technical (APEX units, EXIF date syntax, orientation wording).
fn refine_value(f: &Field) -> Option<String> {
    let first_f64 = || match &f.value {
        Value::Rational(v) => v.first().map(|r| r.to_f64()),
        Value::SRational(v) => v.first().map(|r| r.to_f64()),
        _ => None,
    };
    let s = match f.tag {
        Tag::MaxApertureValue | Tag::ApertureValue => {
            let apex = first_f64()?;
            let fnum = 2f64.powf(apex / 2.0);
            if !fnum.is_finite() {
                return None;
            }
            format!("f/{} ({apex:.2} EV)", trim_float(fnum, 1))
        }
        Tag::ShutterSpeedValue => {
            let apex = first_f64()?;
            let secs = 2f64.powf(-apex);
            if !secs.is_finite() || secs <= 0.0 {
                return None;
            }
            let shown = if secs < 1.0 {
                format!("1/{}", (1.0 / secs).round())
            } else {
                trim_float(secs, 1)
            };
            format!("{shown} s ({apex:.2} EV)")
        }
        Tag::LensSpecification => lens_specification(&f.value)?,
        Tag::Orientation => {
            let o = f.value.get_uint(0)?;
            match o {
                1 => "Normal",
                2 => "Mirror horizontal",
                3 => "Rotate 180°",
                4 => "Mirror vertical",
                5 => "Mirror horizontal and rotate 270° CW",
                6 => "Rotate 90° CW",
                7 => "Mirror horizontal and rotate 90° CW",
                8 => "Rotate 270° CW",
                _ => return None,
            }
            .to_owned()
        }
        Tag::DateTime | Tag::DateTimeOriginal | Tag::DateTimeDigitized => {
            let Value::Ascii(parts) = &f.value else {
                return None;
            };
            let raw = String::from_utf8_lossy(parts.first()?);
            let raw = raw.trim_end_matches(['\0', ' ']);
            // "YYYY:MM:DD HH:MM:SS" -> "YYYY-MM-DD HH:MM:SS"
            let b = raw.as_bytes();
            if b.len() >= 10 && b[..10].is_ascii() && b[4] == b':' && b[7] == b':' {
                format!("{}-{}-{}{}", &raw[..4], &raw[5..7], &raw[8..10], &raw[10..])
            } else {
                raw.to_owned()
            }
        }
        _ => return None,
    };
    Some(s)
}

/// Format with at most `digits` decimals, dropping trailing zeros.
/// LensSpecification: shortest and longest focal length, then the widest
/// aperture at each. Unknown values are stored as 0/0 and left out.
/// Gives "16–55 mm f/2.8", "56 mm f/1.2" or "18–55 mm f/3.5–5.6".
fn lens_specification(value: &Value) -> Option<String> {
    let Value::Rational(v) = value else {
        return None;
    };
    if v.len() != 4 {
        return None;
    }
    let get = |i: usize| {
        let r = v[i];
        (r.denom != 0 && r.num != 0)
            .then(|| r.to_f64())
            .filter(|x| x.is_finite() && *x > 0.0)
    };
    let span = |a: Option<f64>, b: Option<f64>, digits: usize| match (a, b) {
        (Some(a), Some(b)) if trim_float(a, digits) != trim_float(b, digits) => Some(format!(
            "{}–{}",
            trim_float(a, digits),
            trim_float(b, digits)
        )),
        (Some(x), _) | (None, Some(x)) => Some(trim_float(x, digits)),
        (None, None) => None,
    };
    let focal = span(get(0), get(1), 1).map(|s| format!("{s} mm"));
    let aperture = span(get(2), get(3), 1).map(|s| format!("f/{s}"));
    match (focal, aperture) {
        (Some(f), Some(a)) => Some(format!("{f} {a}")),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn trim_float(v: f64, digits: usize) -> String {
    let s = format!("{v:.digits$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    }
}

/// Plain numeric representation, used to show the raw value next to a
/// decoded one (e.g. `Manual` / raw `1`).
fn raw_value(v: &Value) -> Option<String> {
    fn join<T: ToString>(it: impl Iterator<Item = T>) -> String {
        it.take(16)
            .map(|x| x.to_string())
            .collect::<Vec<_>>()
            .join(" ")
    }
    Some(match v {
        Value::Short(x) => join(x.iter()),
        Value::Long(x) => join(x.iter()),
        Value::SShort(x) => join(x.iter()),
        Value::SLong(x) => join(x.iter()),
        Value::Rational(x) => join(x.iter().map(|r| format!("{}/{}", r.num, r.denom))),
        Value::SRational(x) => join(x.iter().map(|r| format!("{}/{}", r.num, r.denom))),
        _ => return None,
    })
}

/// Derived GPS position in decimal degrees, e.g. `51.500700, -0.124600`.
fn gps_position(gps: &[Field]) -> Option<Entry> {
    let get = |tag: Tag| gps.iter().find(|f| f.tag == tag).map(|f| &f.value);
    let coord = |val: Option<&Value>, reference: Option<&Value>, neg: u8| -> Option<f64> {
        let Value::Rational(parts) = val? else {
            return None;
        };
        let deg = parts.first()?.to_f64();
        let min = parts.get(1).map_or(0.0, |r| r.to_f64());
        let sec = parts.get(2).map_or(0.0, |r| r.to_f64());
        let mut d = deg + min / 60.0 + sec / 3600.0;
        if let Some(Value::Ascii(r)) = reference
            && r.first().and_then(|s| s.first()) == Some(&neg)
        {
            d = -d;
        }
        d.is_finite().then_some(d)
    };
    let lat = coord(get(Tag::GPSLatitude), get(Tag::GPSLatitudeRef), b'S')?;
    let lon = coord(get(Tag::GPSLongitude), get(Tag::GPSLongitudeRef), b'W')?;
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return None;
    }
    Some(Entry::new(
        Group::Gps,
        "GPSPosition",
        "Position (decimal degrees)",
        format!("{lat:.6}, {lon:.6}"),
        "Computed",
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use exif::Rational;
    use exif::experimental::Writer;

    /// Build a TIFF-format EXIF blob from fields.
    pub fn tiff_blob(fields: &[Field]) -> Vec<u8> {
        let mut w = Writer::new();
        for f in fields {
            w.push_field(f);
        }
        let mut buf = Cursor::new(Vec::new());
        w.write(&mut buf, false).unwrap();
        buf.into_inner()
    }

    /// Wrap a TIFF EXIF blob into a minimal JPEG (SOI, APP1, EOI).
    pub fn jpeg_with_exif(tiff: &[u8]) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8, 0xFF, 0xE1];
        let len = (tiff.len() + 8) as u16;
        v.extend_from_slice(&len.to_be_bytes());
        v.extend_from_slice(b"Exif\0\0");
        v.extend_from_slice(tiff);
        v.extend_from_slice(&[0xFF, 0xD9]);
        v
    }

    pub fn f(tag: Tag, value: Value) -> Field {
        Field {
            tag,
            ifd_num: In::PRIMARY,
            value,
        }
    }

    fn r(num: u32, denom: u32) -> Rational {
        Rational { num, denom }
    }

    pub fn sample_fields() -> Vec<Field> {
        vec![
            f(Tag::Make, Value::Ascii(vec![b"Canon".to_vec()])),
            f(Tag::Model, Value::Ascii(vec![b"Canon EOS R5".to_vec()])),
            f(
                Tag::LensModel,
                Value::Ascii(vec![b"RF24-70mm F2.8 L IS USM".to_vec()]),
            ),
            f(Tag::ExposureTime, Value::Rational(vec![r(1, 250)])),
            f(Tag::FNumber, Value::Rational(vec![r(28, 10)])),
            f(Tag::PhotographicSensitivity, Value::Short(vec![400])),
            f(Tag::FocalLength, Value::Rational(vec![r(50, 1)])),
            f(Tag::ExposureProgram, Value::Short(vec![1])),
            f(
                Tag::DateTimeOriginal,
                Value::Ascii(vec![b"2026:01:02 03:04:05".to_vec()]),
            ),
            f(Tag::GPSLatitudeRef, Value::Ascii(vec![b"N".to_vec()])),
            f(
                Tag::GPSLatitude,
                Value::Rational(vec![r(51, 1), r(30, 1), r(0, 1)]),
            ),
            f(Tag::GPSLongitudeRef, Value::Ascii(vec![b"W".to_vec()])),
            f(
                Tag::GPSLongitude,
                Value::Rational(vec![r(0, 1), r(7, 1), r(30, 1)]),
            ),
        ]
    }

    #[test]
    fn reads_and_groups_jpeg_exif() {
        let jpeg = jpeg_with_exif(&tiff_blob(&sample_fields()));
        let out = read(&jpeg, FileFormat::Jpeg).unwrap();
        let get = |n: &str| out.entries.iter().find(|e| e.name == n).unwrap();
        assert_eq!(get("Make").value, "Canon");
        assert_eq!(get("Make").group, Group::Camera);
        assert_eq!(get("Model").label, "Camera model");
        assert_eq!(get("LensModel").group, Group::Lens);
        assert_eq!(get("ExposureTime").value, "1/250 s");
        assert_eq!(get("FNumber").value, "f/2.8");
        assert_eq!(get("FNumber").label, "Aperture");
        assert_eq!(get("FocalLength").value, "50 mm");
        assert_eq!(get("ExposureProgram").value, "manual");
        assert_eq!(get("ExposureProgram").raw.as_deref(), Some("1"));
        assert_eq!(get("PhotographicSensitivity").group, Group::Exposure);
        assert_eq!(get("DateTimeOriginal").group, Group::DateTime);
        assert_eq!(get("GPSPosition").value, "51.500000, -0.125000");
        assert_eq!(get("DateTimeOriginal").value, "2026-01-02 03:04:05");
    }

    #[test]
    fn refines_apex_and_orientation() {
        let v = |tag, value| refine_value(&f(tag, value)).unwrap();
        assert_eq!(
            v(Tag::MaxApertureValue, Value::Rational(vec![r(5, 1)])),
            "f/5.7 (5.00 EV)"
        );
        assert_eq!(
            v(
                Tag::ShutterSpeedValue,
                Value::SRational(vec![exif::SRational {
                    num: 733,
                    denom: 100
                }])
            ),
            "1/161 s (7.33 EV)"
        );
        assert_eq!(v(Tag::Orientation, Value::Short(vec![6])), "Rotate 90° CW");
        let lens = |a: [(u32, u32); 4]| {
            let rs = a.iter().map(|&(n, d)| r(n, d)).collect();
            refine_value(&f(Tag::LensSpecification, Value::Rational(rs)))
        };
        let root8 = (2_828_427, 1_000_000);
        assert_eq!(
            lens([(16, 1), (55, 1), root8, root8]).unwrap(),
            "16–55 mm f/2.8"
        );
        assert_eq!(
            lens([(56, 1), (56, 1), (12, 10), (12, 10)]).unwrap(),
            "56 mm f/1.2"
        );
        assert_eq!(
            lens([(18, 1), (55, 1), (35, 10), (56, 10)]).unwrap(),
            "18–55 mm f/3.5–5.6"
        );
        assert_eq!(lens([(50, 1), (50, 1), (0, 0), (0, 0)]).unwrap(), "50 mm");
        assert!(lens([(0, 0), (0, 0), (0, 0), (0, 0)]).is_none());
        assert!(refine_value(&f(Tag::Orientation, Value::Short(vec![9]))).is_none());
    }

    #[test]
    fn reads_tiff_variants_with_patched_magic() {
        let mut tiff = tiff_blob(&sample_fields());
        // Little endian writer output: turn "II*\0" into Panasonic "IIU\0".
        assert!(tiff.starts_with(b"II*\0") || tiff.starts_with(b"MM\0*"));
        if tiff.starts_with(b"II") {
            tiff[2] = b'U';
        } else {
            tiff[3] = b'U';
        }
        let out = read(&tiff, FileFormat::Rw2).unwrap();
        assert!(out.entries.iter().any(|e| e.name == "Model"));
    }

    #[test]
    fn reads_raf_embedded_jpeg() {
        let jpeg = jpeg_with_exif(&tiff_blob(&sample_fields()));
        let mut raf = b"FUJIFILMCCD-RAW 0201FF383501".to_vec();
        raf.resize(100, 0);
        raf[84..88].copy_from_slice(&100u32.to_be_bytes());
        raf[88..92].copy_from_slice(&(jpeg.len() as u32).to_be_bytes());
        raf.extend_from_slice(&jpeg);
        let out = read(&raf, FileFormat::Raf).unwrap();
        assert!(out.entries.iter().any(|e| e.value == "Canon EOS R5"));
        // A truncated header must fail cleanly.
        assert!(read(&raf[..90], FileFormat::Raf).is_err());
    }

    #[test]
    fn reads_cr3_boxes() {
        let cmt1 = tiff_blob(&[f(Tag::Model, Value::Ascii(vec![b"EOS R6".to_vec()]))]);
        // CMT2 holds Exif-IFD tags in its IFD0; the writer needs them in the
        // TIFF context, so write ExposureTime's number as a TIFF-context tag.
        let cmt2 = tiff_blob(&[f(
            Tag(Context::Tiff, 0x829a),
            Value::Rational(vec![r(1, 100)]),
        )]);
        let mut file = b"\0\0\0\x18ftypcrx \0\0\0\x01crx isom".to_vec();
        for (name, payload) in [(b"CMT1", &cmt1), (b"CMT2", &cmt2)] {
            file.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
            file.extend_from_slice(name);
            file.extend_from_slice(payload);
        }
        let out = read(&file, FileFormat::Cr3).unwrap();
        let exp = out
            .entries
            .iter()
            .find(|e| e.name == "ExposureTime")
            .unwrap();
        assert_eq!(exp.value, "1/100 s");
        assert_eq!(exp.group, Group::Exposure);
        assert!(out.entries.iter().any(|e| e.value == "EOS R6"));
    }

    #[test]
    fn missing_exif_is_a_warning_not_an_error() {
        let out = read(b"\xFF\xD8\xFF\xD9", FileFormat::Jpeg).unwrap();
        assert!(out.entries.is_empty());
        assert_eq!(out.warnings.len(), 1);
    }

    #[test]
    fn regressions_found_by_fuzzing() {
        // Too short for the RAW magic patch.
        assert!(read(b"II", FileFormat::Rw2).is_err());
        assert!(read(b"", FileFormat::Orf).is_err());
        // Multi-byte UTF-8 where the date separators are expected.
        let fields = [f(
            Tag::DateTimeOriginal,
            Value::Ascii(vec!["20é:01:02 03:04:05".as_bytes().to_vec()]),
        )];
        let out = read(&jpeg_with_exif(&tiff_blob(&fields)), FileFormat::Jpeg).unwrap();
        assert!(out.entries.iter().any(|e| e.name == "DateTimeOriginal"));
    }

    #[test]
    fn garbage_never_panics() {
        let jpeg = jpeg_with_exif(&tiff_blob(&sample_fields()));
        for cut in 0..jpeg.len() {
            let _ = read(&jpeg[..cut], FileFormat::Jpeg);
        }
        let mut x: u32 = 0x1234_5678;
        for _ in 0..200 {
            let mut data = b"II*\0\x08\0\0\0".to_vec();
            for _ in 0..256 {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                data.push(x as u8);
            }
            for fmt in [
                FileFormat::Tiff,
                FileFormat::Rw2,
                FileFormat::Cr3,
                FileFormat::Raf,
            ] {
                let _ = read(&data, fmt);
            }
        }
    }
}
