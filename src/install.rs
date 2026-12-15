//! One-click ExifTool download (only on explicit user request).
//!
//! This is the only network access SnapInfo ever makes. Safety measures:
//! - fixed, pinned HTTPS URL (from packaging/versions.env), rustls TLS;
//! - download size cap and timeouts;
//! - the archive's SHA-256 must equal the value compiled into SnapInfo
//!   before anything is unpacked;
//! - extraction keeps only `exiftool`, `lib/**` and licence/readme files,
//!   rejects absolute paths, `..`, links and special files, and caps the
//!   unpacked size;
//! - files are written to a temporary directory and moved into place only
//!   when complete.

use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const URL: &str = env!("SNAPINFO_EXIFTOOL_URL");
pub const SHA256: &str = env!("SNAPINFO_EXIFTOOL_SHA256");
pub const VERSION: &str = env!("SNAPINFO_EXIFTOOL_VERSION");

/// Refuse downloads larger than this.
const MAX_DOWNLOAD: u64 = 64 * 1024 * 1024;
/// Refuse archives that unpack to more than this.
const MAX_UNPACKED: u64 = 256 * 1024 * 1024;

/// Download, verify and install ExifTool into `dest`. `progress` receives
/// (bytes downloaded, total if known). Returns the installed directory.
pub fn download_exiftool(
    dest: &Path,
    progress: &dyn Fn(u64, Option<u64>),
    cancel: &AtomicBool,
) -> Result<PathBuf, String> {
    // `ring` is deprecated only for lacking post-quantum key exchange; it
    // avoids aws-lc's C/CMake build, and the payload is SHA-256 pinned anyway.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_global(Some(Duration::from_secs(300)))
        .https_only(true)
        .user_agent(format!("SnapInfo/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let mut resp = agent
        .get(URL)
        .call()
        .map_err(|e| format!("Could not connect to download ExifTool: {e}"))?;
    let total = resp.body().content_length();
    if total.is_some_and(|t| t > MAX_DOWNLOAD) {
        return Err("The ExifTool download is unexpectedly large; stopped.".into());
    }
    let mut reader = resp.body_mut().with_config().limit(MAX_DOWNLOAD).reader();
    let mut archive = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err("Download cancelled.".into());
        }
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("Download interrupted: {e}"))?;
        if n == 0 {
            break;
        }
        archive.extend_from_slice(&buf[..n]);
        progress(archive.len() as u64, total);
    }
    verify_sha256(&archive, SHA256)?;
    install_archive(&archive, dest)
}

/// Check the archive against the pinned checksum.
pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<(), String> {
    let digest = Sha256::digest(bytes);
    let actual: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    if actual.eq_ignore_ascii_case(expected_hex) {
        Ok(())
    } else {
        Err(format!(
            "The downloaded file failed its integrity check (SHA-256 {actual} does not match \
             the expected {expected_hex}). Nothing was installed."
        ))
    }
}

/// Unpack a verified `.tar.gz` into `dest` (replacing it atomically).
pub fn install_archive(archive: &[u8], dest: &Path) -> Result<PathBuf, String> {
    let parent = dest.parent().ok_or("invalid install directory")?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    let tmp = parent.join(format!(".download-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir(&tmp).map_err(|e| format!("Could not create {}: {e}", tmp.display()))?;
    let result = unpack(archive, &tmp).and_then(|()| {
        if !tmp.join("exiftool").is_file() || !tmp.join("lib/Image/ExifTool.pm").is_file() {
            return Err("The archive does not contain ExifTool as expected.".into());
        }
        if dest.exists() {
            fs::remove_dir_all(dest).map_err(|e| format!("Could not replace old copy: {e}"))?;
        }
        fs::rename(&tmp, dest).map_err(|e| format!("Could not move ExifTool into place: {e}"))
    });
    if result.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    result.map(|()| dest.to_path_buf())
}

/// Decide where an archive entry goes; `None` to skip it.
/// The archive has one top-level directory (`exiftool-<ver>/`), stripped here.
fn target_path(entry_path: &Path) -> Result<Option<PathBuf>, String> {
    let mut parts = Vec::new();
    for c in entry_path.components() {
        match c {
            Component::Normal(p) => parts.push(p.to_owned()),
            Component::CurDir => {}
            _ => return Err(format!("Unsafe path in archive: {}", entry_path.display())),
        }
    }
    if parts.len() < 2 {
        return Ok(None); // the top-level directory itself
    }
    let rel: PathBuf = parts[1..].iter().collect();
    let first = parts[1].to_string_lossy();
    let keep = rel == Path::new("exiftool")
        || first == "lib"
        || matches!(first.as_ref(), "README" | "LICENSE" | "COPYING" | "Changes");
    Ok(keep.then_some(rel))
}

fn unpack(archive: &[u8], dir: &Path) -> Result<(), String> {
    let gz = flate2::read::GzDecoder::new(archive);
    let mut tar = tar::Archive::new(gz);
    let mut unpacked: u64 = 0;
    let entries = tar.entries().map_err(|e| format!("Corrupt archive: {e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("Corrupt archive: {e}"))?;
        let path = entry
            .path()
            .map_err(|e| format!("Corrupt archive: {e}"))?
            .into_owned();
        let Some(rel) = target_path(&path)? else {
            continue;
        };
        let out = dir.join(&rel);
        match entry.header().entry_type() {
            tar::EntryType::Directory => {
                fs::create_dir_all(&out).map_err(|e| e.to_string())?;
            }
            tar::EntryType::Regular => {
                unpacked = unpacked.saturating_add(entry.size());
                if unpacked > MAX_UNPACKED {
                    return Err("The archive unpacks to an unexpected size; stopped.".into());
                }
                if let Some(p) = out.parent() {
                    fs::create_dir_all(p).map_err(|e| e.to_string())?;
                }
                let mut f = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&out)
                    .map_err(|e| format!("Could not write {}: {e}", out.display()))?;
                std::io::copy(&mut (&mut entry).take(MAX_UNPACKED), &mut f)
                    .map_err(|e| format!("Could not write {}: {e}", out.display()))?;
                f.flush().map_err(|e| e.to_string())?;
                let mode = if rel == Path::new("exiftool") {
                    0o755
                } else {
                    0o644
                };
                set_mode(&out, mode)?;
            }
            // Links, devices, FIFOs... are never extracted.
            _ => continue,
        }
    }
    Ok(())
}

fn set_mode(p: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut b = tar::Builder::new(gz);
        for (path, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_entry_type(tar::EntryType::Regular);
            // Write the raw name to allow crafting hostile paths.
            let name = h.as_old_mut().name.as_mut();
            name[..path.len()].copy_from_slice(path.as_bytes());
            h.set_cksum();
            b.append(&h, *data).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap()
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("snapinfo-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn verifies_checksum() {
        let sha_abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(verify_sha256(b"abc", sha_abc).is_ok());
        assert!(verify_sha256(b"abd", sha_abc).is_err());
        assert_eq!(SHA256.len(), 64);
        assert!(URL.starts_with("https://"));
    }

    #[test]
    fn installs_only_expected_files() {
        let dir = tmpdir("install");
        let archive = tar_gz(&[
            ("exiftool-1/exiftool", b"#!/usr/bin/perl\n"),
            ("exiftool-1/lib/Image/ExifTool.pm", b"1;"),
            ("exiftool-1/t/test.t", b"skip me"),
            ("exiftool-1/README", b"readme"),
        ]);
        let dest = dir.join("exiftool/1");
        install_archive(&archive, &dest).unwrap();
        assert!(dest.join("exiftool").is_file());
        assert!(dest.join("lib/Image/ExifTool.pm").is_file());
        assert!(!dest.join("t").exists());
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dest.join("exiftool"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_path_traversal() {
        assert!(target_path(Path::new("exiftool-1/../../etc/passwd")).is_err());
        assert!(target_path(Path::new("/etc/passwd")).is_err());
        assert_eq!(target_path(Path::new("exiftool-1/t/x")).unwrap(), None);
        let dir = tmpdir("traversal");
        let archive = tar_gz(&[("exiftool-1/../evil", b"x")]);
        assert!(install_archive(&archive, &dir.join("exiftool/1")).is_err());
        assert!(!dir.join("exiftool/evil").exists());
        assert!(!dir.join("evil").exists());
        // Incomplete archive: nothing installed, temp dir cleaned up.
        let archive = tar_gz(&[("exiftool-1/README", b"x")]);
        assert!(install_archive(&archive, &dir.join("exiftool/1")).is_err());
        assert!(!dir.join("exiftool/1").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
