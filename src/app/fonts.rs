//! Chinese, Japanese and Korean text: egui's built-in fonts have no CJK
//! glyphs, so the first time such text is shown a system CJK font (e.g.
//! Noto Sans CJK) is loaded in the background and added as a fallback.
//! Without one, text keeps showing as before (empty boxes), with no error.

use crate::metadata::exiftool::run_limited;
use eframe::egui::{
    Context, FontData, FontFamily,
    epaint::text::{FontInsert, FontPriority, InsertFontFamily},
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Largest font file loaded (Noto Sans CJK collections are about 20 MB).
const MAX_FONT_BYTES: u64 = 64 * 1024 * 1024;

/// Loads a CJK font once, on first need.
pub struct CjkFont {
    ctx: Context,
    requested: AtomicBool,
}

impl CjkFont {
    pub fn new(ctx: Context) -> Self {
        Self {
            ctx,
            requested: AtomicBool::new(false),
        }
    }

    /// Make sure CJK glyphs can be shown if `text` needs them.
    pub fn ensure_for(&self, text: &str) {
        if !needs_cjk(text) || self.requested.swap(true, Ordering::Relaxed) {
            return;
        }
        let ctx = self.ctx.clone();
        std::thread::spawn(move || match load() {
            Some((data, path)) => {
                log::info!("CJK font: {}", path.display());
                let families = [FontFamily::Proportional, FontFamily::Monospace]
                    .into_iter()
                    .map(|family| InsertFontFamily {
                        family,
                        priority: FontPriority::Lowest,
                    })
                    .collect();
                ctx.add_font(FontInsert::new("system-cjk", data, families));
                ctx.request_repaint();
            }
            None => log::info!("no CJK font found; CJK text cannot be shown"),
        });
    }
}

/// Whether `text` has characters from CJK scripts.
pub fn needs_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(c as u32,
            0x1100..=0x11FF        // Hangul Jamo
            | 0x2E80..=0x2FDF      // CJK radicals
            | 0x3000..=0x30FF      // CJK punctuation, Hiragana, Katakana
            | 0x3130..=0x318F      // Hangul compatibility Jamo
            | 0x31F0..=0x31FF      // Katakana extensions
            | 0x3400..=0x4DBF      // CJK extension A
            | 0x4E00..=0x9FFF      // CJK unified ideographs
            | 0xAC00..=0xD7AF      // Hangul syllables
            | 0xF900..=0xFAFF      // CJK compatibility ideographs
            | 0xFF00..=0xFFEF      // Half- and full-width forms
            | 0x20000..=0x3134F    // CJK extensions B–G
        )
    })
}

/// The best available CJK font, read and checked.
fn load() -> Option<(FontData, PathBuf)> {
    candidates().into_iter().find_map(|(path, index)| {
        let len = std::fs::metadata(&path).ok()?.len();
        if len > MAX_FONT_BYTES {
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        looks_like_font(&bytes).then(|| {
            let mut data = FontData::from_owned(bytes);
            data.index = index;
            (data, path)
        })
    })
}

/// TrueType, OpenType or font collection signature.
fn looks_like_font(b: &[u8]) -> bool {
    matches!(b.get(..4), Some(b"ttcf" | b"OTTO" | b"true" | [0, 1, 0, 0]))
}

/// Font files (and face index) that cover CJK, best first.
#[cfg(not(target_os = "macos"))]
fn candidates() -> Vec<(PathBuf, u32)> {
    let mut found = Vec::new();
    // fontconfig knows every installed font on Linux desktops.
    for lang in ["ja", "zh-cn", "ko"] {
        let mut cmd = std::process::Command::new("fc-list");
        cmd.args(["-f", "%{file}|%{index}|%{family}|%{style}\\n"])
            .arg(format!(":lang={lang}"));
        if let Ok(out) = run_limited(cmd, Duration::from_secs(5), 1024 * 1024) {
            found.extend(
                String::from_utf8_lossy(&out)
                    .lines()
                    .filter_map(parse_fc_line),
            );
        }
    }
    // Without fontconfig: well-known locations of common CJK fonts.
    let dirs = ["/usr/share/fonts", "/usr/local/share/fonts"]
        .map(PathBuf::from)
        .into_iter()
        .chain(crate::paths::home().map(|h| h.join(".local/share/fonts")));
    for dir in dirs {
        for name in KNOWN_FONTS {
            found.extend(find_file(&dir, name, 4).map(|p| (p, 0, name.to_string(), String::new())));
        }
    }
    found.sort_by_key(|(path, _, family, style)| rank(path, family, style));
    found.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
    found.into_iter().map(|(p, i, ..)| (p, i)).collect()
}

/// Fonts shipped with macOS that cover CJK.
#[cfg(target_os = "macos")]
fn candidates() -> Vec<(PathBuf, u32)> {
    [
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/AppleSDGothicNeo.ttc",
    ]
    .into_iter()
    .map(|p| (PathBuf::from(p), 0))
    .filter(|(p, _)| p.is_file())
    .collect()
}

#[cfg(not(target_os = "macos"))]
const KNOWN_FONTS: [&str; 5] = [
    "NotoSansCJK-Regular.ttc",
    "NotoSansCJKjp-Regular.otf",
    "wqy-microhei.ttc",
    "wqy-zenhei.ttc",
    "DroidSansFallbackFull.ttf",
];

/// `file|index|family|style` from `fc-list`.
#[cfg(not(target_os = "macos"))]
fn parse_fc_line(line: &str) -> Option<(PathBuf, u32, String, String)> {
    let mut it = line.splitn(4, '|');
    let path = PathBuf::from(it.next()?);
    let index = it.next()?.parse().ok()?;
    let family = it.next().unwrap_or_default().to_owned();
    let style = it.next().unwrap_or_default().to_owned();
    path.is_absolute().then_some((path, index, family, style))
}

/// Lower is better: a sans-serif covering all three languages (Noto Sans
/// CJK) in a regular weight first.
#[cfg(not(target_os = "macos"))]
fn rank(path: &Path, family: &str, style: &str) -> (u8, u8) {
    let name = format!("{family} {}", path.display()).to_lowercase();
    let font = if name.contains("noto sans cjk") || name.contains("notosanscjk") {
        0
    } else if name.contains("source han sans") || name.contains("sourcehansans") {
        1
    } else if name.contains("serif") || name.contains("mono") {
        4
    } else if name.contains("sans") || name.contains("hei") || name.contains("gothic") {
        2
    } else {
        3
    };
    let style = style.to_lowercase();
    let regular = name.contains("regular") || style.contains("regular") || style == "book";
    let weight = if regular {
        0
    } else if style.contains("medium") || name.contains("medium") {
        1
    } else {
        2
    };
    (font, weight)
}

/// Search `dir` (bounded depth) for a file called `name`.
#[cfg(not(target_os = "macos"))]
fn find_file(dir: &Path, name: &str, depth: usize) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for e in entries.flatten().take(10_000) {
        let path = e.path();
        if e.file_name() == name {
            return Some(path);
        }
        if depth > 0 && e.file_type().is_ok_and(|t| t.is_dir()) {
            subdirs.push(path);
        }
    }
    subdirs
        .into_iter()
        .find_map(|d| find_file(&d, name, depth - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_cjk_text() {
        assert!(needs_cjk("富士山の写真"));
        assert!(needs_cjk("서울"));
        assert!(needs_cjk("Photo 北京"));
        assert!(!needs_cjk("Café Zürich – f/2.8 · 1/250 s"));
        assert!(!needs_cjk(""));
    }

    #[test]
    fn recognises_font_files() {
        assert!(looks_like_font(b"ttcf\0\x02\0\0"));
        assert!(looks_like_font(b"\0\x01\0\0rest"));
        assert!(!looks_like_font(b"<html>"));
        assert!(!looks_like_font(b"tt"));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn prefers_regular_noto_sans_cjk() {
        let line = |s: &str| parse_fc_line(s).unwrap();
        let mut fonts = [
            line("/f/NotoSerifCJK-Regular.ttc|0|Noto Serif CJK JP|Regular"),
            line("/f/NotoSansCJK-Bold.ttc|0|Noto Sans CJK JP|Bold"),
            line("/f/uming.ttc|0|AR PL UMing TW|Light"),
            line("/f/NotoSansCJK-Regular.ttc|1|Noto Sans CJK KR|Regular"),
        ];
        fonts.sort_by_key(|(p, _, f, s)| rank(p, f, s));
        assert_eq!(fonts[0].0, Path::new("/f/NotoSansCJK-Regular.ttc"));
        assert!(parse_fc_line("relative.ttf|0|X|Y").is_none());
        assert!(parse_fc_line("/a.ttf|x|X|Y").is_none());
    }
}
