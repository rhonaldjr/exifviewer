//! File format detection by magic bytes (never trusting the extension alone).

use serde::Serialize;

/// Container formats SnapInfo understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum FileFormat {
    Jpeg,
    Png,
    Tiff,
    WebP,
    Gif,
    Bmp,
    Heif,
    /// TIFF-based camera RAW (CR2, NEF, ARW, DNG, PEF, SRW, ...).
    TiffRaw,
    /// Olympus ORF (TIFF with a non-standard magic number).
    Orf,
    /// Panasonic RW2 / RAW (TIFF with a non-standard magic number).
    Rw2,
    /// Fujifilm RAF.
    Raf,
    /// Canon CR3 (ISO base media file format).
    Cr3,
    /// macOS AppleDouble `._name` resource-fork file (not a photo).
    AppleDouble,
    Unknown,
}

const RAW_EXTENSIONS: &[&str] = &[
    "cr2", "nef", "nrw", "arw", "srf", "sr2", "dng", "pef", "srw", "3fr", "erf", "kdc", "dcr",
    "mos", "mef", "iiq", "rwl", "x3f",
];

impl FileFormat {
    /// Detect the format from the first bytes of the file. `extension` is
    /// only used to tell a plain TIFF from a TIFF-based RAW file.
    pub fn detect(data: &[u8], extension: Option<&str>) -> Self {
        let ext = extension.map(str::to_ascii_lowercase);
        let starts = |m: &[u8]| data.starts_with(m);
        if starts(b"\x00\x05\x16\x07") || starts(b"\x00\x05\x16\x00") {
            FileFormat::AppleDouble
        } else if starts(b"\xFF\xD8\xFF") {
            FileFormat::Jpeg
        } else if starts(b"\x89PNG\r\n\x1a\n") {
            FileFormat::Png
        } else if starts(b"FUJIFILMCCD-RAW") {
            FileFormat::Raf
        } else if starts(b"IIRO") || starts(b"IIRS") || starts(b"MMOR") {
            FileFormat::Orf
        } else if starts(b"IIU\0") {
            FileFormat::Rw2
        } else if starts(b"II*\0") || starts(b"MM\0*") {
            let canon = data.get(8..10) == Some(b"CR");
            if canon || ext.as_deref().is_some_and(|e| RAW_EXTENSIONS.contains(&e)) {
                FileFormat::TiffRaw
            } else {
                FileFormat::Tiff
            }
        } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
            FileFormat::WebP
        } else if starts(b"GIF87a") || starts(b"GIF89a") {
            FileFormat::Gif
        } else if starts(b"BM") && ext.as_deref() == Some("bmp") {
            FileFormat::Bmp
        } else if data.get(4..8) == Some(b"ftyp") {
            match data.get(8..12) {
                Some(b"crx ") => FileFormat::Cr3,
                Some(b"heic" | b"heix" | b"mif1" | b"msf1" | b"heif" | b"avif" | b"hevc") => {
                    FileFormat::Heif
                }
                _ => FileFormat::Unknown,
            }
        } else {
            FileFormat::Unknown
        }
    }

    /// Whether this is a camera RAW format.
    pub fn is_raw(self) -> bool {
        matches!(
            self,
            FileFormat::TiffRaw
                | FileFormat::Orf
                | FileFormat::Rw2
                | FileFormat::Raf
                | FileFormat::Cr3
        )
    }

    /// Human readable name.
    pub fn name(self) -> &'static str {
        match self {
            FileFormat::Jpeg => "JPEG",
            FileFormat::Png => "PNG",
            FileFormat::Tiff => "TIFF",
            FileFormat::WebP => "WebP",
            FileFormat::Gif => "GIF",
            FileFormat::Bmp => "BMP",
            FileFormat::Heif => "HEIF",
            FileFormat::TiffRaw => "Camera RAW (TIFF based)",
            FileFormat::Orf => "Olympus RAW (ORF)",
            FileFormat::Rw2 => "Panasonic RAW (RW2)",
            FileFormat::Raf => "Fujifilm RAW (RAF)",
            FileFormat::Cr3 => "Canon RAW (CR3)",
            FileFormat::AppleDouble => "macOS metadata file (AppleDouble)",
            FileFormat::Unknown => "Unknown",
        }
    }
}

/// File extensions SnapInfo opens (lower case).
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "jpe", "png", "tif", "tiff", "webp", "gif", "bmp", "heic", "heif", "avif",
    "cr2", "cr3", "nef", "nrw", "arw", "srf", "sr2", "dng", "raf", "orf", "rw2", "raw", "rwl",
    "pef", "srw", "3fr", "erf", "kdc", "dcr", "mos", "mef", "iiq", "x3f",
];

/// Whether a path has a supported photo extension.
pub fn is_supported(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| SUPPORTED_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_common_formats() {
        assert_eq!(
            FileFormat::detect(b"\xFF\xD8\xFF\xE1", None),
            FileFormat::Jpeg
        );
        assert_eq!(
            FileFormat::detect(b"\x89PNG\r\n\x1a\n....", None),
            FileFormat::Png
        );
        assert_eq!(
            FileFormat::detect(b"II*\0\x08\0\0\0", Some("tif")),
            FileFormat::Tiff
        );
        assert_eq!(
            FileFormat::detect(b"II*\0\x08\0\0\0", Some("NEF")),
            FileFormat::TiffRaw
        );
        assert_eq!(
            FileFormat::detect(b"II*\0\x10\0\0\0CR\x02\0", Some("bin")),
            FileFormat::TiffRaw
        );
        assert_eq!(
            FileFormat::detect(b"FUJIFILMCCD-RAW 0201", None),
            FileFormat::Raf
        );
        assert_eq!(
            FileFormat::detect(b"\0\0\0\x18ftypcrx \0\0\0\x01", None),
            FileFormat::Cr3
        );
        assert_eq!(FileFormat::detect(b"IIU\0", None), FileFormat::Rw2);
        assert_eq!(
            FileFormat::detect(b"\x00\x05\x16\x07\x00\x02\x00\x00Mac ", Some("RAF")),
            FileFormat::AppleDouble
        );
        assert_eq!(FileFormat::detect(b"", None), FileFormat::Unknown);
        assert_eq!(FileFormat::detect(b"BM", Some("txt")), FileFormat::Unknown);
    }
}
