//! Bringing the library up to date with the folders on disk.
//!
//! Runs on its own thread with its own database connection (the database
//! is in WAL mode), so the viewer and the library view keep working.
//! New and changed photos are indexed; photos that disappeared are marked
//! missing (never removed automatically: they may be on a detached drive).

use super::thumbs::{CACHE_THUMB_SIZE, ThumbCache};
use super::{Library, PhotoRecord, file_stamp, path_str};
use crate::format::{FileFormat, is_supported};
use crate::limits::MAX_FILE_SIZE;
use crate::{metadata, preview};
use rusqlite::params;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Deepest subfolder level visited.
const MAX_DEPTH: usize = 16;
/// Most photos visited per library folder.
const MAX_FILES_PER_FOLDER: usize = 50_000;

/// What a refresh found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    pub folders: usize,
    pub new: u64,
    pub updated: u64,
    pub missing: u64,
    pub cancelled: bool,
}

/// Progress: (folders done, folders total, current folder, photos
/// indexed so far).
pub type Progress<'a> = &'a dyn Fn(usize, usize, &Path, u64);

pub struct Options<'a> {
    /// Only these folders (e.g. one the user just opened); `None` = all,
    /// plus single photos that are not in any library folder.
    pub only: Option<Vec<PathBuf>>,
    /// Read and index new or changed photos. Off when the viewer is
    /// already reading them (just opened), to avoid reading them twice.
    pub index_new: bool,
    pub thumbs: Option<&'a ThumbCache>,
    pub cancel: &'a AtomicBool,
}

pub fn refresh(lib: &mut Library, opts: &Options, progress: Progress) -> rusqlite::Result<Summary> {
    let mut sum = Summary::default();
    let mut folders = lib.folders()?;
    if let Some(only) = &opts.only {
        folders.retain(|f| only.contains(&f.path));
    }
    sum.folders = folders.len();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for (i, folder) in folders.iter().enumerate() {
        if opts.cancel.load(Ordering::Relaxed) {
            sum.cancelled = true;
            return Ok(sum);
        }
        progress(i, folders.len(), &folder.path, sum.new + sum.updated);
        let known: HashMap<PathBuf, (u64, i64, bool)> = lib
            .photos(
                Some((&folder.path, folder.recursive)),
                super::Sort::DateAdded,
            )?
            .into_iter()
            .map(|g| (g.path, (g.size, g.mtime, g.missing)))
            .collect();
        if !folder.path.is_dir() {
            // Whole folder gone (or drive not mounted): mark, don't delete.
            for (path, (_, _, missing)) in &known {
                if !missing {
                    set_missing(lib, path, true)?;
                    sum.missing += 1;
                }
                seen.insert(path.clone());
            }
            continue;
        }
        for file in list(&folder.path, folder.recursive) {
            if opts.cancel.load(Ordering::Relaxed) {
                sum.cancelled = true;
                return Ok(sum);
            }
            seen.insert(file.clone());
            let Some((size, mtime)) = file_stamp(&file) else {
                continue;
            };
            let known_file = known.get(&file).copied();
            let unchanged = known_file.is_some_and(|(s, m, _)| s == size && m == mtime);
            if opts.index_new && !unchanged {
                // New or changed: (re-)index. Recording clears "missing".
                if index(lib, &file, opts.thumbs)? {
                    if known_file.is_some() {
                        sum.updated += 1;
                    } else {
                        sum.new += 1;
                    }
                    progress(i, folders.len(), &folder.path, sum.new + sum.updated);
                }
            } else if known_file.is_some_and(|(_, _, missing)| missing) {
                set_missing(lib, &file, false)?;
            }
        }
        for (path, (_, _, missing)) in &known {
            if !seen.contains(path) && !missing {
                set_missing(lib, path, true)?;
                sum.missing += 1;
            }
        }
        lib.conn.execute(
            "UPDATE folders SET last_scanned = ?2 WHERE path = ?1",
            params![path_str(&folder.path), super::now()],
        )?;
    }
    if opts.only.is_none() {
        // Single photos opened outside any library folder.
        for item in lib.photos(None, super::Sort::DateAdded)? {
            if seen.contains(&item.path) {
                continue;
            }
            let exists = item.path.is_file();
            if exists == item.missing {
                set_missing(lib, &item.path, !exists)?;
                if !exists {
                    sum.missing += 1;
                }
            }
        }
    }
    progress(
        folders.len(),
        folders.len(),
        Path::new(""),
        sum.new + sum.updated,
    );
    Ok(sum)
}

fn set_missing(lib: &Library, path: &Path, missing: bool) -> rusqlite::Result<()> {
    if let Some(p) = path_str(path) {
        lib.conn.execute(
            "UPDATE photos SET missing = ?2 WHERE path = ?1",
            params![p, missing],
        )?;
    }
    Ok(())
}

/// Read a photo, record it and cache its thumbnail. A file that can't be
/// read is skipped (it may be in use or unreadable); parser bugs are
/// contained.
fn index(lib: &mut Library, path: &Path, thumbs: Option<&ThumbCache>) -> rusqlite::Result<bool> {
    let Ok(data) = crate::source::read(
        path,
        MAX_FILE_SIZE,
        crate::io_gate::Priority::Background,
        &mut crate::source::quietly,
    ) else {
        return Ok(false);
    };
    let Some((size, mtime)) = file_stamp(path) else {
        return Ok(false);
    };
    let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let md = metadata::read(path, &data, metadata::Backend::Native);
        if let Some(cache) = thumbs
            && cache.get(path, size, mtime).is_none()
        {
            let format = FileFormat::detect(&data, path.extension().and_then(|e| e.to_str()));
            if let preview::Outcome::Ready(p) = preview::thumbnail(&data, format, CACHE_THUMB_SIZE)
            {
                let _ = cache.put(path, size, mtime, &p.image);
            }
        }
        PhotoRecord::build(path, size, mtime, &md)
    }));
    match built {
        Ok(rec) => {
            lib.record(&rec)?;
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

/// Supported photos in a folder (and its subfolders if `recursive`).
/// Hidden entries and links to folders are skipped, like the folder scan.
pub fn list(dir: &Path, recursive: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((d, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            if out.len() >= MAX_FILES_PER_FOLDER {
                return out;
            }
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            let path = e.path();
            if ft.is_dir() {
                if recursive && depth < MAX_DEPTH {
                    stack.push((path, depth + 1));
                }
            } else if ft.is_file() && is_supported(&path) {
                out.push(path);
            }
        }
    }
    out
}

/// Run a refresh of the default library on a new thread, with its own
/// database connection. Progress and the result arrive through `reply`.
pub fn spawn(
    only: Option<Vec<PathBuf>>,
    index_new: bool,
    thumbs: Option<std::sync::Arc<ThumbCache>>,
    cancel: std::sync::Arc<AtomicBool>,
    reply: impl Fn(super::Reply) + Send + 'static,
) {
    use super::Reply;
    let _ = std::thread::Builder::new()
        .name("snapinfo-refresh".into())
        .spawn(move || {
            let Some(mut lib) = Library::default_path()
                .and_then(|p| Library::open(&p).ok())
                .map(|o| o.library)
            else {
                return;
            };
            let opts = Options {
                only,
                index_new,
                thumbs: thumbs.as_deref(),
                cancel: &cancel,
            };
            // Report at most ~6 times a second, and let lists refresh every
            // 2 s so new photos appear while a big folder is indexed.
            let last = std::cell::Cell::new(None::<Instant>);
            let last_change = std::cell::Cell::new(Instant::now());
            let progress = |done, total, current: &Path, indexed| {
                if last
                    .get()
                    .is_some_and(|t: Instant| t.elapsed() < Duration::from_millis(150))
                {
                    return;
                }
                last.set(Some(Instant::now()));
                reply(Reply::RefreshProgress {
                    done,
                    total,
                    current: current.to_path_buf(),
                    indexed,
                });
                if indexed > 0 && last_change.get().elapsed() > Duration::from_secs(2) {
                    last_change.set(Instant::now());
                    reply(Reply::Changed);
                }
            };
            match refresh(&mut lib, &opts, &progress) {
                Ok(sum) => {
                    if sum.new + sum.updated + sum.missing > 0 {
                        reply(Reply::Changed);
                    }
                    reply(Reply::RefreshDone(sum));
                }
                Err(e) => reply(Reply::Problem(format!(
                    "The library could not be checked: {e}"
                ))),
            }
        });
}
