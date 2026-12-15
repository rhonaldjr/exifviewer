//! Metadata model shared by all backends, and grouping of tags for display.

pub mod exiftool;
pub mod groups;
pub mod native;

use crate::format::FileFormat;
use crate::limits::sanitize;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::path::Path;

pub use groups::Group;

/// Which engine produced the metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// Built-in pure-Rust parser.
    #[default]
    Native,
    /// External ExifTool program (if installed).
    #[value(name = "exiftool")]
    ExifTool,
}

impl Backend {
    /// Library name and version, e.g. `kamadak-exif 0.6.1` / `ExifTool 13.69`.
    pub fn engine_name(self) -> String {
        match self {
            Backend::Native => native_engine_name(),
            Backend::ExifTool => exiftool::find()
                .map(|i| i.name())
                .unwrap_or_else(|| "ExifTool (not installed)".into()),
        }
    }
}

/// One metadata tag, ready for display.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    pub group: Group,
    /// Machine name of the tag, e.g. `ExposureTime`.
    pub name: String,
    /// Human friendly label, e.g. `Exposure time`.
    pub label: String,
    /// Human friendly value, e.g. `1/250 s`.
    pub value: String,
    /// Raw value when it differs from the friendly one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    /// Where the tag was found, e.g. `IFD0`, `ExifIFD`, `GPS`.
    pub source: String,
}

impl Entry {
    pub fn new(group: Group, name: &str, label: &str, value: String, source: &str) -> Self {
        Entry {
            group,
            name: name.to_owned(),
            label: label.to_owned(),
            value,
            raw: None,
            source: source.to_owned(),
        }
    }
}

/// All metadata read from one file.
#[derive(Debug, Clone, Serialize)]
pub struct Metadata {
    pub format: FileFormat,
    pub backend: Backend,
    /// Library and version that produced the metadata, e.g.
    /// `kamadak-exif 0.6.1` or `ExifTool 13.69`.
    pub engine: String,
    pub entries: Vec<Entry>,
    /// Non-fatal problems (e.g. a damaged IFD that was skipped).
    pub warnings: Vec<String>,
}

impl Metadata {
    /// Entries of one group, in display order.
    pub fn group(&self, group: Group) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(move |e| e.group == group)
    }

    /// Number of entries in a group.
    pub fn count(&self, group: Group) -> usize {
        self.group(group).count()
    }

    /// Look up a value by tag name.
    pub fn value(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.value.as_str())
    }

    /// Sort entries by group, then by importance within the group.
    /// Replace control and bidi characters in every text field.
    pub fn sanitize(&mut self) {
        fn fix(s: &mut String) {
            if let Cow::Owned(clean) = sanitize(s) {
                *s = clean;
            }
        }
        for e in &mut self.entries {
            fix(&mut e.name);
            fix(&mut e.label);
            fix(&mut e.value);
            fix(&mut e.source);
            if let Some(raw) = &mut e.raw {
                fix(raw);
            }
        }
        self.warnings.iter_mut().for_each(fix);
    }

    pub fn sort(&mut self) {
        self.entries
            .sort_by_key(|e| (e.group, groups::priority(e.group, &e.name)));
    }
}

/// Metadata as plain text, grouped like the metadata panel: the format of
/// `snapinfo --print` and of "Copy All Metadata".
pub fn to_text(path: &Path, md: &Metadata) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "== {} ==", crate::limits::display_path(path));
    let _ = writeln!(out, "Engine: {}", md.engine);
    for group in Group::ALL {
        let entries: Vec<_> = md.group(group).collect();
        if entries.is_empty() {
            continue;
        }
        let _ = writeln!(out, "[{}]", group.label());
        let width = entries
            .iter()
            .map(|e| e.label.chars().count())
            .max()
            .unwrap_or(0);
        for e in entries {
            let _ = writeln!(out, "  {:width$} : {}", e.label, e.value);
        }
    }
    for w in &md.warnings {
        let _ = writeln!(out, "  ! {w}");
    }
    out
}

/// Metadata as JSON, as written by `snapinfo --json` and "Export JSON".
pub fn to_json_value(path: &Path, md: &Metadata) -> serde_json::Value {
    serde_json::json!({
        "file": path.display().to_string(),
        "metadata": md,
    })
}

/// Basic facts about the file itself (always available, even without EXIF).
pub fn file_entries(path: &Path, data: &[u8], format: FileFormat) -> Vec<Entry> {
    let mut v = Vec::new();
    if let Some(name) = path.file_name() {
        v.push(Entry::new(
            Group::File,
            "FileName",
            "File name",
            name.to_string_lossy().into_owned(),
            "File",
        ));
    }
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        v.push(Entry::new(
            Group::File,
            "Directory",
            "Directory",
            dir.display().to_string(),
            "File",
        ));
    }
    v.push(Entry::new(
        Group::File,
        "FileSize",
        "File size",
        human_size(data.len() as u64),
        "File",
    ));
    v.push(Entry::new(
        Group::File,
        "FileType",
        "File type",
        format.name().to_owned(),
        "File",
    ));
    v
}

/// Format a byte count as `12.3 MB (12,345,678 bytes)`.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} bytes");
    }
    let mut v = bytes as f64;
    let mut unit = "";
    for u in UNITS {
        v /= 1000.0;
        unit = u;
        if v < 1000.0 {
            break;
        }
    }
    format!("{v:.1} {unit} ({} bytes)", thousands(bytes))
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Name and version of the built-in engine, e.g. `kamadak-exif 0.6.1`.
pub fn native_engine_name() -> String {
    format!("kamadak-exif {}", env!("SNAPINFO_KAMADAK_VERSION"))
}

/// Read metadata with the chosen backend. If ExifTool cannot be used, the
/// built-in parser is used instead and a warning explains why.
///
/// All text in the result is sanitized for display (see
/// [`crate::limits::sanitize`]), whichever backend produced it.
pub fn read(path: &Path, data: &[u8], backend: Backend) -> Metadata {
    let mut md = match backend {
        Backend::Native => read_native(path, data),
        Backend::ExifTool => exiftool::read(path, data).unwrap_or_else(|e| {
            let mut md = read_native(path, data);
            md.warnings.insert(
                0,
                format!("ExifTool could not be used ({e}); showing built-in results."),
            );
            md
        }),
    };
    md.sanitize();
    md
}

/// Read metadata from an in-memory file with the native backend.
pub fn read_native(path: &Path, data: &[u8]) -> Metadata {
    let ext = path.extension().and_then(|e| e.to_str());
    let format = FileFormat::detect(data, ext);
    let mut entries = file_entries(path, data, format);
    let mut warnings = Vec::new();
    match native::read(data, format) {
        Ok(out) => {
            entries.extend(out.entries);
            warnings.extend(out.warnings);
        }
        Err(e) => warnings.push(e),
    }
    let mut md = Metadata {
        format,
        backend: Backend::Native,
        engine: native_engine_name(),
        entries,
        warnings,
    };
    md.sort();
    md
}

#[cfg(test)]
mod tests {
    use super::*;
    use exif::{Tag, Value};
    use native::tests::{f, jpeg_with_exif, tiff_blob};

    #[test]
    fn read_sanitizes_hostile_text() {
        let fields = [
            f(
                Tag::Make,
                Value::Ascii(vec![b"Evil\x1b]0;pwned\x07".to_vec()]),
            ),
            f(
                Tag::Model,
                Value::Ascii(vec!["cam\u{202E}gpj.exe".as_bytes().to_vec()]),
            ),
        ];
        let jpeg = jpeg_with_exif(&tiff_blob(&fields));
        let md = read(Path::new("a\x1b[2Jb.jpg"), &jpeg, Backend::Native);
        for e in &md.entries {
            assert!(
                !e.value.chars().any(|c| c.is_control() || c == '\u{202E}'),
                "{}: {:?}",
                e.name,
                e.value
            );
        }
        assert_eq!(md.value("Make"), Some("Evil\u{FFFD}]0;pwned\u{FFFD}"));
        assert_eq!(md.value("FileName"), Some("a\u{FFFD}[2Jb.jpg"));
    }

    #[test]
    fn text_and_json_cover_every_group() {
        let tiff = tiff_blob(&[
            f(Tag::Model, Value::Ascii(vec![b"EC-1".to_vec()])),
            f(Tag::PhotographicSensitivity, Value::Short(vec![400])),
        ]);
        let path = Path::new("/photos/a.jpg");
        let md = read_native(path, &jpeg_with_exif(&tiff));
        let text = to_text(path, &md);
        assert!(text.starts_with("== /photos/a.jpg ==\nEngine: kamadak-exif"));
        assert!(text.contains("[Camera]\n  Camera model : EC-1\n"), "{text}");
        assert!(text.contains("[Exposure]") && text.contains(": 400"));
        assert!(text.contains("[File]"));
        let json = to_json_value(path, &md);
        assert_eq!(json["file"], "/photos/a.jpg");
        assert!(
            json["metadata"]["entries"]
                .as_array()
                .is_some_and(|e| e.len() >= 4)
        );
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human_size(999), "999 bytes");
        assert_eq!(human_size(1_500), "1.5 KB (1,500 bytes)");
        assert_eq!(human_size(25_123_456), "25.1 MB (25,123,456 bytes)");
    }
}
