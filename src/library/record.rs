//! Turning metadata from either engine into a normalized library record.

use crate::metadata::{Group, Metadata};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// One photo as stored in the library index.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PhotoRecord {
    pub path: PathBuf,
    pub size: u64,
    /// Modification time, seconds since the Unix epoch.
    pub mtime: i64,
    pub format: String,
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens: Option<String>,
    /// `YYYY-MM-DD HH:MM:SS`, so text order is date order.
    pub date_taken: Option<String>,
    pub iso: Option<f64>,
    /// f-number, e.g. 2.8.
    pub aperture: Option<f64>,
    /// Exposure time in seconds, e.g. 0.004 for 1/250 s.
    pub shutter: Option<f64>,
    /// Focal length in millimetres.
    pub focal_length: Option<f64>,
    /// (tag name, value) pairs for text search.
    pub tags: Vec<(String, String)>,
}

/// Size and modification time of a file, as stored in the library.
pub fn file_stamp(path: &Path) -> Option<(u64, i64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    Some((meta.len(), mtime))
}

impl PhotoRecord {
    /// Build a record from metadata read by either engine. Returns `None`
    /// if the file can no longer be found.
    pub fn from_metadata(path: &Path, md: &Metadata) -> Option<PhotoRecord> {
        let (size, mtime) = file_stamp(path)?;
        Some(Self::build(path, size, mtime, md))
    }

    pub fn build(path: &Path, size: u64, mtime: i64, md: &Metadata) -> PhotoRecord {
        // Prefer the raw (unformatted) value where the engine provides one.
        let get = |names: &[&str]| {
            names.iter().find_map(|n| {
                md.entries
                    .iter()
                    .find(|e| e.name == *n && e.group != Group::Thumbnail)
                    .map(|e| e.raw.clone().unwrap_or_else(|| e.value.clone()))
            })
        };
        let text = |names: &[&str]| {
            get(names)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let number = |names: &[&str], range: std::ops::RangeInclusive<f64>| {
            get(names)
                .and_then(|v| parse_number(&v))
                .filter(|n| range.contains(n))
        };
        let tags = md
            .entries
            .iter()
            .filter(|e| !matches!(e.group, Group::Thumbnail | Group::File))
            .map(|e| (e.name.clone(), e.value.clone()))
            .collect();
        PhotoRecord {
            path: path.to_path_buf(),
            size,
            mtime,
            format: md.format.name().to_owned(),
            make: text(&["Make"]),
            model: text(&["Model"]),
            lens: text(&["LensModel", "Lens"]),
            date_taken: text(&["DateTimeOriginal", "CreateDate", "DateTimeDigitized"])
                .and_then(|d| normalize_date(&d)),
            iso: number(
                &["PhotographicSensitivity", "ISO", "ISOSpeedRatings"],
                1.0..=10_000_000.0,
            ),
            aperture: number(&["FNumber", "Aperture"], 0.5..=1024.0),
            shutter: number(&["ExposureTime", "ShutterSpeed"], 1e-6..=86_400.0),
            focal_length: number(&["FocalLength"], 0.1..=10_000.0),
            tags,
        }
    }
}

/// Parse the leading number of a value: `"10/1250"`, `"f/2.8"`, `"1/250 s"`,
/// `"50.0 mm"`, `"ISO 400"`, `"100 0"`.
pub fn parse_number(s: &str) -> Option<f64> {
    let s = s.trim();
    let s = s
        .strip_prefix("f/")
        .or_else(|| s.strip_prefix("ISO "))
        .unwrap_or(s)
        .trim_start();
    let token: String = s
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | '/'))
        .collect();
    let n = match token.split_once('/') {
        Some((a, b)) => {
            let (a, b): (f64, f64) = (a.parse().ok()?, b.parse().ok()?);
            if b == 0.0 {
                return None;
            }
            a / b
        }
        None => token.parse().ok()?,
    };
    n.is_finite().then_some(n)
}

/// Normalize `2024:03:01 10:00:00`, `2024-03-01 10:00:00+01:00` and similar
/// to `2024-03-01 10:00:00`. Returns `None` for anything not date-like.
pub fn normalize_date(s: &str) -> Option<String> {
    let b = s.trim().as_bytes();
    if b.len() < 10 || !b[..10].is_ascii() {
        return None;
    }
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    if !(digits(0..4) && digits(5..7) && digits(8..10)) || !matches!(b[4], b':' | b'-') {
        return None;
    }
    let date = format!(
        "{}-{}-{}",
        &s.trim()[..4],
        &s.trim()[5..7],
        &s.trim()[8..10]
    );
    if date.starts_with("0000") {
        return None;
    }
    let time = (b.len() >= 19 && b[10] == b' ' && b[11..19].is_ascii() && digits(11..13))
        .then(|| &s.trim()[11..19])
        .filter(|t| t.as_bytes()[2] == b':' && t.as_bytes()[5] == b':')
        .unwrap_or("00:00:00");
    Some(format!("{date} {time}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_numbers_from_both_engines() {
        assert_eq!(parse_number("10/1250"), Some(0.008));
        assert_eq!(parse_number("1/125"), Some(0.008));
        assert_eq!(parse_number("f/2.8"), Some(2.8));
        assert_eq!(parse_number("4.0"), Some(4.0));
        assert_eq!(parse_number("100.0 mm"), Some(100.0));
        assert_eq!(parse_number("ISO 400"), Some(400.0));
        assert_eq!(parse_number("100 0"), Some(100.0));
        assert_eq!(parse_number("1/0"), None);
        assert_eq!(parse_number("inf"), None);
        assert_eq!(parse_number(""), None);
    }

    #[test]
    fn normalizes_dates() {
        let want = Some("2020-06-01 19:20:38".to_owned());
        assert_eq!(normalize_date("2020:06:01 19:20:38"), want);
        assert_eq!(normalize_date("2020-06-01 19:20:38"), want);
        assert_eq!(normalize_date("2020:06:01 19:20:38+02:00"), want);
        assert_eq!(
            normalize_date("2020:06:01"),
            Some("2020-06-01 00:00:00".into())
        );
        assert_eq!(normalize_date("0000:00:00 00:00:00"), None);
        assert_eq!(normalize_date("yesterday"), None);
        assert_eq!(normalize_date("20é:01:02 03:04:05"), None);
    }
}
