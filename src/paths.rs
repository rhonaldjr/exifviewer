//! Platform-specific locations. Keep everything OS-dependent here so a macOS
//! port (issue #13) only has to extend these functions.

use std::path::PathBuf;

/// Per-user data directory for SnapInfo (e.g. `~/.local/share/snapinfo`).
pub fn user_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        home().map(|h| h.join("Library/Application Support/SnapInfo"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        // XDG Base Directory spec: ignore relative values.
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| home().map(|h| h.join(".local/share")))
            .map(|d| d.join("snapinfo"))
    }
}

/// Per-user cache directory for SnapInfo (e.g. `~/.cache/snapinfo`).
/// Everything in it can be regenerated.
pub fn user_cache_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        home().map(|h| h.join("Library/Caches/SnapInfo"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| home().map(|h| h.join(".cache")))
            .map(|d| d.join("snapinfo"))
    }
}

pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Directory holding the ExifTool + Perl bundle shipped with the packages,
/// resolved from the location of the running executable (never from the
/// current directory).
pub fn bundle_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let bin = exe.parent()?;
    #[cfg(target_os = "macos")]
    {
        // SnapInfo.app/Contents/MacOS/snapinfo -> Contents/Resources
        Some(bin.parent()?.join("Resources"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        // /usr/bin/snapinfo -> /usr/lib/snapinfo (also inside an AppImage)
        Some(bin.parent()?.join("lib/snapinfo"))
    }
}
