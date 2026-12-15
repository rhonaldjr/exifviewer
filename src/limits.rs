//! Resource limits applied to untrusted input files.

use std::path::Path;

/// Largest file SnapInfo will load. Camera RAW files are typically
/// 20–250 MB, but stitched panoramas (TIFF/DNG) can exceed 600 MB.
pub const MAX_FILE_SIZE: u64 = 2 * 1024 * 1024 * 1024;

/// Longest value string kept for display; longer binary blobs are summarised.
pub const MAX_VALUE_CHARS: usize = 512;

/// Errors raised while loading a file.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("{path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{path}: file is too large ({size} bytes; limit is {limit} bytes)")]
    TooLarge { path: String, size: u64, limit: u64 },
    #[error("{path}: not a regular file")]
    NotAFile { path: String },
    #[error("cancelled")]
    Cancelled,
}

/// Make untrusted text safe to show in the GUI or print to a terminal.
///
/// Line breaks and tabs become spaces; other control characters (which
/// could carry terminal escape sequences) and Unicode bidirectional
/// controls (which can disguise text, e.g. `photo<RLO>gpj.exe`) become
/// U+FFFD so their presence stays visible.
pub fn sanitize(s: &str) -> std::borrow::Cow<'_, str> {
    let bad = |c: char| {
        c.is_control()
            || matches!(c, '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
    };
    if !s.chars().any(bad) {
        return std::borrow::Cow::Borrowed(s);
    }
    s.chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            c if bad(c) => '\u{FFFD}',
            c => c,
        })
        .collect::<String>()
        .into()
}

/// A path as safe display text.
pub fn display_path(path: &Path) -> String {
    sanitize(&path.display().to_string()).into_owned()
}

/// Shorten a string to at most `max` characters, marking the cut.
pub fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((idx, _)) => format!(
            "{}… ({} more characters)",
            &s[..idx],
            s[idx..].chars().count()
        ),
        None => s.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_on_char_boundary() {
        assert_eq!(truncate_chars("abc", 5), "abc");
        assert_eq!(sanitize("plain é"), "plain é");
        assert_eq!(sanitize("a\nb\tc"), "a b c");
        assert_eq!(sanitize("x\u{1b}[31my"), "x\u{FFFD}[31my");
        assert_eq!(sanitize("photo\u{202E}gpj.exe"), "photo\u{FFFD}gpj.exe");
        assert_eq!(sanitize("\u{9b}2J"), "\u{FFFD}2J");
        assert_eq!(truncate_chars("ééé", 1), "é… (2 more characters)");
    }
}
