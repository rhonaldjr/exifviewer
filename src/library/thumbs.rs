//! On-disk thumbnail cache, so the library grid appears instantly.
//!
//! Thumbnails are small JPEGs named after a hash of (path, size, mtime): a
//! changed photo gets a new thumbnail automatically, and the stale one is
//! eventually trimmed. Cached files are treated as untrusted (they live in
//! the user's cache folder): decoding is size-limited, and anything that
//! fails to decode is deleted and regenerated.

use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageReader, Limits, RgbaImage};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Longest side of cached thumbnails, in pixels.
pub const CACHE_THUMB_SIZE: u32 = 256;
/// Default limit for the whole cache.
pub const DEFAULT_MAX_BYTES: u64 = 500 * 1024 * 1024;
/// Cached files larger than this are not thumbnails we wrote.
const MAX_THUMB_FILE: u64 = 1024 * 1024;
const JPEG_QUALITY: u8 = 80;

pub struct ThumbCache {
    dir: PathBuf,
}

/// What a clear or trim removed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Removed {
    pub files: u64,
    pub bytes: u64,
}

impl ThumbCache {
    /// The cache in the user's cache folder (`~/.cache/snapinfo/thumbs`).
    pub fn open_default() -> Option<ThumbCache> {
        crate::paths::user_cache_dir().map(|d| ThumbCache::at(d.join("thumbs")))
    }

    pub fn at(dir: PathBuf) -> ThumbCache {
        ThumbCache { dir }
    }

    /// Cache file for a photo, identified by path, size and mtime.
    fn file_for(&self, path: &Path, size: u64, mtime: i64) -> PathBuf {
        let mut h = Sha256::new();
        h.update(path.as_os_str().as_encoded_bytes());
        h.update([0]);
        h.update(size.to_le_bytes());
        h.update(mtime.to_le_bytes());
        let hex: String = h.finalize()[..16]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        self.dir.join(&hex[..2]).join(format!("{hex}.jpg"))
    }

    /// The cached thumbnail, if present and valid.
    pub fn get(&self, path: &Path, size: u64, mtime: i64) -> Option<RgbaImage> {
        let file = self.file_for(path, size, mtime);
        let meta = fs::symlink_metadata(&file).ok()?;
        if !meta.is_file() || meta.len() > MAX_THUMB_FILE {
            let _ = fs::remove_file(&file);
            return None;
        }
        let data = fs::read(&file).ok()?;
        match decode(&data) {
            Some(img) => {
                // Mark as recently used, for trimming.
                if let Ok(f) = fs::File::options().write(true).open(&file) {
                    let _ = f.set_modified(SystemTime::now());
                }
                Some(img)
            }
            None => {
                let _ = fs::remove_file(&file);
                None
            }
        }
    }

    /// Store a thumbnail (downscaled to [`CACHE_THUMB_SIZE`] if needed).
    pub fn put(&self, path: &Path, size: u64, mtime: i64, img: &RgbaImage) -> Result<(), String> {
        let file = self.file_for(path, size, mtime);
        let dir = file.parent().ok_or("bad cache path")?;
        create_private_dir(&self.dir)?;
        create_private_dir(dir)?;
        let img = DynamicImage::ImageRgba8(img.clone());
        let img = if img.width().max(img.height()) > CACHE_THUMB_SIZE {
            img.thumbnail(CACHE_THUMB_SIZE, CACHE_THUMB_SIZE)
        } else {
            img
        };
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY)
            .encode_image(&img.to_rgb8())
            .map_err(|e| e.to_string())?;
        // Write to a temporary file, then rename: readers never see half a file.
        let tmp = dir.join(format!(
            ".tmp-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let mut f = private_file(&tmp)?;
        f.write_all(&jpeg).map_err(|e| e.to_string())?;
        drop(f);
        fs::rename(&tmp, &file).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            e.to_string()
        })
    }

    /// Remove the thumbnail of one photo version.
    #[allow(dead_code)] // used when clearing history (#21)
    pub fn remove(&self, path: &Path, size: u64, mtime: i64) {
        let _ = fs::remove_file(self.file_for(path, size, mtime));
    }

    /// Total size of the cache.
    #[allow(dead_code)] // used when clearing history (#21)
    pub fn usage(&self) -> Removed {
        let mut u = Removed::default();
        for (_, len, _) in self.entries() {
            u.files += 1;
            u.bytes += len;
        }
        u
    }

    /// Remove every cached thumbnail.
    #[allow(dead_code)] // used when clearing history (#21)
    pub fn clear(&self) -> Removed {
        let mut r = Removed::default();
        for (file, len, _) in self.entries() {
            if fs::remove_file(&file).is_ok() {
                r.files += 1;
                r.bytes += len;
            }
        }
        // Remove the now-empty shard folders (ignore anything else).
        if let Ok(rd) = fs::read_dir(&self.dir) {
            for e in rd.flatten() {
                let _ = fs::remove_dir(e.path());
            }
        }
        r
    }

    /// Remove the least recently used thumbnails until the cache is at most
    /// 90 % of `max_bytes`.
    pub fn trim(&self, max_bytes: u64) -> Removed {
        let mut entries = self.entries();
        let mut total: u64 = entries.iter().map(|e| e.1).sum();
        let mut r = Removed::default();
        if total <= max_bytes {
            return r;
        }
        let target = max_bytes / 10 * 9;
        entries.sort_by_key(|e| e.2);
        for (file, len, _) in entries {
            if total <= target {
                break;
            }
            if fs::remove_file(&file).is_ok() {
                total -= len;
                r.files += 1;
                r.bytes += len;
            }
        }
        r
    }

    /// (file, size, last used) of every cached thumbnail. Only our own
    /// layout is walked (`<2 hex>/<hex>.jpg`); links are not followed.
    fn entries(&self) -> Vec<(PathBuf, u64, SystemTime)> {
        let mut out = Vec::new();
        let Ok(shards) = fs::read_dir(&self.dir) else {
            return out;
        };
        for shard in shards.flatten() {
            let is_shard =
                shard.file_name().len() == 2 && shard.file_type().is_ok_and(|t| t.is_dir());
            if !is_shard {
                continue;
            }
            let Ok(files) = fs::read_dir(shard.path()) else {
                continue;
            };
            for f in files.flatten() {
                let Ok(meta) = f.metadata() else { continue };
                let name = f.file_name();
                let name = name.to_string_lossy();
                if meta.is_file() && (name.ends_with(".jpg") || name.starts_with(".tmp-")) {
                    let used = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    out.push((f.path(), meta.len(), used));
                }
            }
        }
        out
    }
}

fn decode(data: &[u8]) -> Option<RgbaImage> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(CACHE_THUMB_SIZE * 2);
    limits.max_image_height = Some(CACHE_THUMB_SIZE * 2);
    limits.max_alloc = Some(16 * 1024 * 1024);
    let mut reader = ImageReader::with_format(Cursor::new(data), image::ImageFormat::Jpeg);
    reader.limits(limits);
    reader.decode().ok().map(|i| i.to_rgba8())
}

fn create_private_dir(dir: &Path) -> Result<(), String> {
    if dir.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn private_file(path: &Path) -> Result<fs::File, String> {
    let mut opts = fs::File::options();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> ThumbCache {
        let dir =
            std::env::temp_dir().join(format!("snapinfo-thumbs-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        ThumbCache::at(dir)
    }

    fn img(w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_pixel(w, h, image::Rgba([10, 200, 30, 255]))
    }

    #[test]
    fn stores_downscaled_and_keys_on_mtime() {
        let c = scratch("key");
        let p = Path::new("/photos/a.raf");
        assert!(c.get(p, 10, 1).is_none());
        c.put(p, 10, 1, &img(1000, 500)).unwrap();
        let t = c.get(p, 10, 1).unwrap();
        assert_eq!((t.width(), t.height()), (256, 128));
        assert!(c.get(p, 10, 2).is_none(), "changed photo misses");
        assert!(c.get(Path::new("/photos/b.raf"), 10, 1).is_none());
        let _ = fs::remove_dir_all(&c.dir);
    }

    #[test]
    fn corrupt_or_oversized_files_are_dropped() {
        let c = scratch("corrupt");
        let p = Path::new("/x.jpg");
        c.put(p, 1, 1, &img(8, 8)).unwrap();
        let f = c.file_for(p, 1, 1);
        fs::write(&f, b"not a jpeg").unwrap();
        assert!(c.get(p, 1, 1).is_none());
        assert!(!f.exists(), "corrupt thumbnail deleted");
        // A huge (e.g. 30000 px) image planted in the cache is refused.
        let mut big = Vec::new();
        JpegEncoder::new(&mut big)
            .encode_image(&DynamicImage::ImageRgb8(image::RgbImage::new(2000, 8)))
            .unwrap();
        fs::write(&f, &big).unwrap();
        assert!(c.get(p, 1, 1).is_none());
        let _ = fs::remove_dir_all(&c.dir);
    }

    #[test]
    fn trim_removes_least_recently_used() {
        let c = scratch("trim");
        for i in 0..10 {
            c.put(Path::new(&format!("/p/{i}")), 1, 1, &img(200, 200))
                .unwrap();
            let f = c.file_for(Path::new(&format!("/p/{i}")), 1, 1);
            let t = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000 + i);
            fs::File::options()
                .write(true)
                .open(f)
                .unwrap()
                .set_modified(t)
                .unwrap();
        }
        let usage = c.usage();
        assert_eq!(usage.files, 10);
        let per = usage.bytes / 10;
        let r = c.trim(per * 5);
        assert!(r.files >= 5);
        // The newest survive, the oldest are gone.
        assert!(c.get(Path::new("/p/9"), 1, 1).is_some());
        assert!(c.get(Path::new("/p/0"), 1, 1).is_none());
        assert_eq!(c.trim(u64::MAX), Removed::default());
        let cleared = c.clear();
        assert_eq!(cleared.files, 10 - r.files);
        assert_eq!(c.usage(), Removed::default());
        let _ = fs::remove_dir_all(&c.dir);
    }

    #[cfg(unix)]
    #[test]
    fn cache_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let c = scratch("perm");
        c.put(Path::new("/a"), 1, 1, &img(4, 4)).unwrap();
        let f = c.file_for(Path::new("/a"), 1, 1);
        assert_eq!(
            fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&c.dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let _ = fs::remove_dir_all(&c.dir);
    }
}
