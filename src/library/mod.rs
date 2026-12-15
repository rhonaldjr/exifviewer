//! The photo library: a local SQLite database remembering every photo and
//! folder the user opened, with an index of the EXIF fields used for
//! filtering.
//!
//! The library is a cache of what is on disk. Losing it never loses photos,
//! so a damaged database is moved aside and replaced rather than repaired.
//! Writes happen on a background thread ([`Writer`]) so the UI never waits
//! on disk I/O.

mod filter;
mod query;
mod record;
pub mod refresh;
pub mod thumbs;
mod writer;

pub use filter::{Facets, Field, Filter, Range, valid_date};
pub use query::{FolderInfo, GridItem, Sort};
pub use record::{PhotoRecord, file_stamp};
pub use writer::{Clear, Op, Reply, Writer};

use crate::paths;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Current schema version, stored in `PRAGMA user_version`.
const SCHEMA_VERSION: i32 = 1;

/// Recent entries kept per kind.
pub const MAX_RECENT: usize = 50;

/// Most tags stored per photo for text search.
pub const MAX_TAGS_PER_PHOTO: usize = 400;

const SCHEMA_V1: &str = "
CREATE TABLE folders (
    id           INTEGER PRIMARY KEY,
    path         TEXT NOT NULL UNIQUE,
    recursive    INTEGER NOT NULL DEFAULT 0,
    added        INTEGER NOT NULL,
    last_opened  INTEGER NOT NULL,
    last_scanned INTEGER
);
CREATE TABLE photos (
    id           INTEGER PRIMARY KEY,
    path         TEXT NOT NULL UNIQUE,
    folder       TEXT NOT NULL,
    size         INTEGER NOT NULL,
    mtime        INTEGER NOT NULL,
    format       TEXT NOT NULL,
    added        INTEGER NOT NULL,
    indexed      INTEGER NOT NULL,
    missing      INTEGER NOT NULL DEFAULT 0,
    make         TEXT,
    model        TEXT,
    lens         TEXT,
    date_taken   TEXT,
    iso          REAL,
    aperture     REAL,
    shutter      REAL,
    focal_length REAL
);
CREATE INDEX photos_folder ON photos(folder);
CREATE INDEX photos_model ON photos(model);
CREATE INDEX photos_lens ON photos(lens);
CREATE INDEX photos_date ON photos(date_taken);
CREATE TABLE tags (
    photo_id INTEGER NOT NULL REFERENCES photos(id) ON DELETE CASCADE,
    name     TEXT NOT NULL,
    value    TEXT NOT NULL
);
CREATE INDEX tags_photo ON tags(photo_id);
CREATE TABLE recent (
    path   TEXT NOT NULL,
    kind   TEXT NOT NULL CHECK (kind IN ('photo', 'folder')),
    opened INTEGER NOT NULL,
    PRIMARY KEY (path, kind)
);
";

/// What kind of item a recent entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecentKind {
    Photo,
    Folder,
}

impl RecentKind {
    fn as_str(self) -> &'static str {
        match self {
            RecentKind::Photo => "photo",
            RecentKind::Folder => "folder",
        }
    }
}

/// A photo version: path, size and mtime (identifies its thumbnail).
pub type Stamp = (PathBuf, u64, i64);

/// An entry of the recent list.
#[derive(Debug, Clone, PartialEq)]
pub struct RecentItem {
    pub path: PathBuf,
    pub kind: RecentKind,
    /// Seconds since the Unix epoch.
    pub opened: i64,
    /// Whether the file or folder still exists.
    pub exists: bool,
}

/// How much the library holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub photos: u64,
    pub folders: u64,
    pub recent: u64,
}

pub struct Library {
    conn: Connection,
}

/// Result of opening the library: the library plus a message for the user
/// when something had to be recovered.
pub struct Opened {
    pub library: Library,
    pub notice: Option<String>,
}

impl Opened {
    #[cfg(test)]
    fn plain(library: Library) -> Opened {
        Opened {
            library,
            notice: None,
        }
    }
}

/// Seconds since the Unix epoch.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Paths are stored as UTF-8 text; others are not recorded.
fn path_str(path: &Path) -> Option<&str> {
    path.to_str()
}

impl Library {
    /// Location of the library database.
    pub fn default_path() -> Option<PathBuf> {
        paths::user_data_dir().map(|d| d.join("library.db"))
    }

    /// Open (or create) the library at `path`. A database that is damaged
    /// or was written by a newer SnapInfo is moved aside and replaced.
    pub fn open(path: &Path) -> Result<Opened, String> {
        if let Some(dir) = path.parent() {
            create_private_dir(dir)?;
        }
        match Self::open_existing(path) {
            Ok(library) => Ok(Opened {
                library,
                notice: None,
            }),
            Err(why) if path.exists() => {
                let aside = path.with_extension(format!("db.broken-{}", now()));
                std::fs::rename(path, &aside).map_err(|e| {
                    format!("The photo library could not be opened ({why}) or moved aside: {e}")
                })?;
                for ext in ["db-wal", "db-shm"] {
                    let _ = std::fs::remove_file(path.with_extension(ext));
                }
                log::warn!("library: {why}; moved to {}", aside.display());
                let library = Self::open_existing(path)?;
                Ok(Opened {
                    library,
                    notice: Some(format!(
                        "The photo library could not be read ({why}), so a new one was started. \
                         Your photos are not affected."
                    )),
                })
            }
            Err(why) => Err(why),
        }
    }

    fn open_existing(path: &Path) -> Result<Library, String> {
        let conn = Connection::open(path).map_err(|e| e.to_string())?;
        set_private(path);
        let library = Library::setup(conn)?;
        Ok(library)
    }

    /// An in-memory library, for tests.
    #[cfg(test)]
    pub fn in_memory() -> Library {
        Library::setup(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn setup(conn: Connection) -> Result<Library, String> {
        let err = |e: rusqlite::Error| e.to_string();
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(err)?;
        conn.pragma_update(None, "foreign_keys", true)
            .map_err(err)?;
        // WAL lets the UI read while the writer thread writes.
        let _: String = conn
            .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
            .map_err(err)?;
        let check: String = conn
            .query_row("PRAGMA quick_check", [], |r| r.get(0))
            .map_err(err)?;
        if check != "ok" {
            return Err(format!("database check failed: {check}"));
        }
        let version: i32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(err)?;
        if version > SCHEMA_VERSION {
            return Err(format!(
                "it was created by a newer SnapInfo (format {version}, this version reads {SCHEMA_VERSION})"
            ));
        }
        if version < 1 {
            conn.execute_batch(&format!(
                "BEGIN; {SCHEMA_V1} PRAGMA user_version = 1; COMMIT;"
            ))
            .map_err(err)?;
        }
        // Future migrations: `if version < 2 { ... }`.
        Ok(Library { conn })
    }

    /// Record a folder the user opened.
    #[cfg(test)]
    pub fn add_folder(&self, path: &Path, recursive: bool) -> rusqlite::Result<()> {
        folder_in(&self.conn, path, recursive)
    }

    /// Note an item in the recent list.
    #[cfg(test)]
    pub fn add_recent(&self, path: &Path, kind: RecentKind) -> rusqlite::Result<()> {
        recent_in(&self.conn, path, kind)
    }

    /// Whether a photo must be (re-)indexed: unknown, or changed on disk.
    #[allow(dead_code)] // used by the library refresh (#22)
    pub fn needs_index(&self, path: &Path, size: u64, mtime: i64) -> rusqlite::Result<bool> {
        let Some(p) = path_str(path) else {
            return Ok(false);
        };
        let row: Option<(i64, i64)> = self
            .conn
            .query_row("SELECT size, mtime FROM photos WHERE path = ?1", [p], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        Ok(row != Some((size as i64, mtime)))
    }

    /// Insert or update a photo and its search tags.
    pub fn record(&mut self, rec: &PhotoRecord) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        record_in(&tx, rec)?;
        tx.commit()
    }

    /// The most recently opened items of one kind, newest first.
    pub fn recent(&self, kind: RecentKind, limit: usize) -> rusqlite::Result<Vec<RecentItem>> {
        let mut st = self.conn.prepare_cached(
            "SELECT path, opened FROM recent WHERE kind = ?1 ORDER BY opened DESC LIMIT ?2",
        )?;
        let rows = st.query_map(params![kind.as_str(), limit as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        rows.map(|r| {
            r.map(|(path, opened)| {
                let path = PathBuf::from(path);
                RecentItem {
                    exists: path.exists(),
                    path,
                    kind,
                    opened,
                }
            })
        })
        .collect()
    }

    /// Counts shown in the "Clear History & Library" dialog.
    pub fn stats(&self) -> rusqlite::Result<Stats> {
        let count = |sql: &str| {
            self.conn
                .query_row(sql, [], |r| r.get::<_, i64>(0))
                .map(|n| n as u64)
        };
        Ok(Stats {
            photos: count("SELECT COUNT(*) FROM photos")?,
            folders: count("SELECT COUNT(*) FROM folders")?,
            recent: count("SELECT COUNT(*) FROM recent")?,
        })
    }

    /// Remove photos from the library (never from disk). Returns the
    /// (path, size, mtime) of each removed photo, to drop its thumbnail.
    pub fn remove_photos(&mut self, paths: &[PathBuf]) -> rusqlite::Result<Vec<Stamp>> {
        let tx = self.conn.transaction()?;
        let mut removed = Vec::new();
        for path in paths {
            let Some(p) = path_str(path) else { continue };
            let row: Option<(i64, i64)> = tx
                .query_row(
                    "DELETE FROM photos WHERE path = ?1 RETURNING size, mtime",
                    [p],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            tx.execute("DELETE FROM recent WHERE path = ?1 AND kind = 'photo'", [p])?;
            if let Some((size, mtime)) = row {
                removed.push((path.clone(), size as u64, mtime));
            }
        }
        tx.commit()?;
        Ok(removed)
    }

    /// Remove a folder, its photos (including those in subfolders) and its
    /// recent entry from the library.
    pub fn remove_folder(&mut self, path: &Path) -> rusqlite::Result<Vec<Stamp>> {
        let Some(p) = path_str(path) else {
            return Ok(Vec::new());
        };
        let prefix = format!("{}/", p.trim_end_matches('/'));
        let tx = self.conn.transaction()?;
        let removed = {
            let mut st = tx.prepare(
                "DELETE FROM photos WHERE folder = ?1 OR substr(folder, 1, length(?2)) = ?2
                 RETURNING path, size, mtime",
            )?;
            let rows = st.query_map(params![p, prefix], |r| {
                Ok((
                    PathBuf::from(r.get::<_, String>(0)?),
                    r.get::<_, i64>(1)? as u64,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for path in &removed {
            if let Some(ps) = path_str(&path.0) {
                tx.execute("DELETE FROM recent WHERE path = ?1", [ps])?;
            }
        }
        tx.execute("DELETE FROM folders WHERE path = ?1", [p])?;
        tx.execute(
            "DELETE FROM recent WHERE path = ?1 AND kind = 'folder'",
            [p],
        )?;
        tx.commit()?;
        Ok(removed)
    }

    /// Forget the recent list. Returns the number of entries removed.
    pub fn clear_recent(&self) -> rusqlite::Result<u64> {
        self.conn
            .execute("DELETE FROM recent", [])
            .map(|n| n as u64)
    }

    /// Forget every photo and folder. Returns (photos, folders) removed.
    pub fn clear_library(&mut self) -> rusqlite::Result<(u64, u64)> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM tags", [])?;
        let photos = tx.execute("DELETE FROM photos", [])? as u64;
        let folders = tx.execute("DELETE FROM folders", [])? as u64;
        tx.commit()?;
        // Give the space back; the database is small, so this is quick.
        let _ = self.conn.execute_batch("VACUUM");
        Ok((photos, folders))
    }

    /// Apply several writes in one transaction (much faster on disk).
    fn apply_batch(&mut self, ops: &[&Op]) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        for op in ops {
            match op {
                #[cfg(test)]
                Op::Photo(rec) => record_in(&tx, rec)?,
                op if !op.is_write() => {}
                Op::Index { path, metadata } => {
                    if let Some(rec) = PhotoRecord::from_metadata(path, metadata) {
                        record_in(&tx, &rec)?;
                    }
                }
                Op::Folder { path, recursive } => folder_in(&tx, path, *recursive)?,
                Op::Recent { path, kind } => recent_in(&tx, path, *kind)?,
                _ => {}
            }
        }
        tx.commit()
    }

    #[cfg(test)]
    pub fn photo_count(&self) -> rusqlite::Result<u64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM photos", [], |r| r.get::<_, i64>(0))
            .map(|n| n as u64)
    }

    #[cfg(test)]
    pub fn folder_count(&self) -> rusqlite::Result<u64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM folders", [], |r| r.get::<_, i64>(0))
            .map(|n| n as u64)
    }
}

fn folder_in(conn: &Connection, path: &Path, recursive: bool) -> rusqlite::Result<()> {
    let Some(p) = path_str(path) else {
        return Ok(());
    };
    let t = now();
    conn.execute(
        "INSERT INTO folders (path, recursive, added, last_opened, last_scanned)
         VALUES (?1, ?2, ?3, ?3, ?3)
         ON CONFLICT(path) DO UPDATE SET
            recursive = MAX(recursive, excluded.recursive),
            last_opened = excluded.last_opened,
            last_scanned = excluded.last_scanned",
        params![p, recursive, t],
    )?;
    recent_in(conn, path, RecentKind::Folder)
}

fn recent_in(conn: &Connection, path: &Path, kind: RecentKind) -> rusqlite::Result<()> {
    let Some(p) = path_str(path) else {
        return Ok(());
    };
    conn.execute(
        "INSERT INTO recent (path, kind, opened) VALUES (?1, ?2, ?3)
         ON CONFLICT(path, kind) DO UPDATE SET opened = excluded.opened",
        params![p, kind.as_str(), now()],
    )?;
    // Keep the list short: only the newest entries are ever shown.
    conn.execute(
        "DELETE FROM recent WHERE kind = ?1 AND path NOT IN
            (SELECT path FROM recent WHERE kind = ?1 ORDER BY opened DESC LIMIT ?2)",
        params![kind.as_str(), MAX_RECENT as i64],
    )?;
    Ok(())
}

fn record_in(conn: &Connection, rec: &PhotoRecord) -> rusqlite::Result<()> {
    let (Some(path), Some(folder)) = (path_str(&rec.path), rec.path.parent().and_then(path_str))
    else {
        return Ok(());
    };
    let t = now();
    let id: i64 = conn.query_row(
        "INSERT INTO photos (path, folder, size, mtime, format, added, indexed, missing,
                             make, model, lens, date_taken, iso, aperture, shutter, focal_length)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, 0, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
         ON CONFLICT(path) DO UPDATE SET
            size = excluded.size, mtime = excluded.mtime, format = excluded.format,
            indexed = excluded.indexed, missing = 0,
            make = excluded.make, model = excluded.model, lens = excluded.lens,
            date_taken = excluded.date_taken, iso = excluded.iso,
            aperture = excluded.aperture, shutter = excluded.shutter,
            focal_length = excluded.focal_length
         RETURNING id",
        params![
            path,
            folder,
            rec.size as i64,
            rec.mtime,
            rec.format,
            t,
            rec.make,
            rec.model,
            rec.lens,
            rec.date_taken,
            rec.iso,
            rec.aperture,
            rec.shutter,
            rec.focal_length
        ],
        |r| r.get(0),
    )?;
    conn.execute("DELETE FROM tags WHERE photo_id = ?1", [id])?;
    let mut ins =
        conn.prepare_cached("INSERT INTO tags (photo_id, name, value) VALUES (?1, ?2, ?3)")?;
    for (name, value) in rec.tags.iter().take(MAX_TAGS_PER_PHOTO) {
        ins.execute(params![id, name, value])?;
    }
    Ok(())
}

fn create_private_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// The library reveals which photos a user looked at: keep it private.
fn set_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for p in [
            path.to_path_buf(),
            path.with_extension("db-wal"),
            path.with_extension("db-shm"),
        ] {
            if p.exists() {
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::native::tests::{jpeg_with_exif, sample_fields, tiff_blob};
    use crate::metadata::{self, Backend};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "snapinfo-lib-{}-{name}-{}",
            std::process::id(),
            now()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_record(path: &Path) -> PhotoRecord {
        let jpeg = jpeg_with_exif(&tiff_blob(&sample_fields()));
        let md = metadata::read(path, &jpeg, Backend::Native);
        PhotoRecord::build(path, jpeg.len() as u64, 1_700_000_000, &md)
    }

    #[test]
    fn record_extracts_index_fields() {
        let rec = sample_record(Path::new("/photos/a.jpg"));
        assert_eq!(rec.make.as_deref(), Some("Canon"));
        assert_eq!(rec.model.as_deref(), Some("Canon EOS R5"));
        assert_eq!(rec.lens.as_deref(), Some("RF24-70mm F2.8 L IS USM"));
        assert_eq!(rec.date_taken.as_deref(), Some("2026-01-02 03:04:05"));
        assert_eq!(rec.iso, Some(400.0));
        assert_eq!(rec.aperture, Some(2.8));
        assert_eq!(rec.shutter, Some(0.004));
        assert_eq!(rec.focal_length, Some(50.0));
        assert!(rec.tags.iter().any(|(n, _)| n == "Model"));
        assert!(rec.tags.iter().all(|(n, _)| n != "FileName"));
    }

    #[test]
    fn insert_update_and_skip_unchanged() {
        let mut lib = Library::in_memory();
        let path = Path::new("/photos/a.jpg");
        let mut rec = sample_record(path);
        assert!(lib.needs_index(path, rec.size, rec.mtime).unwrap());
        lib.record(&rec).unwrap();
        assert!(!lib.needs_index(path, rec.size, rec.mtime).unwrap());
        assert!(lib.needs_index(path, rec.size, rec.mtime + 1).unwrap());

        rec.model = Some("Other".into());
        rec.tags.truncate(2);
        lib.record(&rec).unwrap();
        assert_eq!(lib.photo_count().unwrap(), 1);
        let (model, tags): (String, i64) = lib
            .conn
            .query_row(
                "SELECT model, (SELECT COUNT(*) FROM tags) FROM photos",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((model.as_str(), tags), ("Other", 2));
    }

    #[test]
    fn caps_tags_per_photo() {
        let mut lib = Library::in_memory();
        let mut rec = sample_record(Path::new("/p/b.jpg"));
        rec.tags = (0..1000).map(|i| (format!("T{i}"), "v".into())).collect();
        lib.record(&rec).unwrap();
        let n: i64 = lib
            .conn
            .query_row("SELECT COUNT(*) FROM tags", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n as usize, MAX_TAGS_PER_PHOTO);
    }

    #[test]
    fn folders_and_recent() {
        let lib = Library::in_memory();
        lib.add_folder(Path::new("/photos/2024"), false).unwrap();
        lib.add_folder(Path::new("/photos/2024"), true).unwrap();
        lib.add_folder(Path::new("/photos/2024"), false).unwrap();
        lib.add_recent(Path::new("/photos/x.jpg"), RecentKind::Photo)
            .unwrap();
        assert_eq!(lib.folder_count().unwrap(), 1);
        let recursive: bool = lib
            .conn
            .query_row("SELECT recursive FROM folders", [], |r| r.get(0))
            .unwrap();
        assert!(recursive, "once scanned with subfolders, stays so");
        let recent: i64 = lib
            .conn
            .query_row("SELECT COUNT(*) FROM recent", [], |r| r.get(0))
            .unwrap();
        assert_eq!(recent, 2);
    }

    fn rec_at(path: &str) -> PhotoRecord {
        let mut rec = sample_record(Path::new(path));
        rec.path = PathBuf::from(path);
        rec
    }

    #[test]
    fn remove_folder_only_matches_whole_path_segments() {
        let mut lib = Library::in_memory();
        for p in [
            "/photos/2024/a.jpg",
            "/photos/2024/trip/b.jpg",
            "/photos/2024-old/c.jpg",
            "/photos/2024_%/d.jpg",
        ] {
            lib.record(&rec_at(p)).unwrap();
        }
        lib.add_folder(Path::new("/photos/2024"), true).unwrap();
        lib.add_recent(Path::new("/photos/2024/trip/b.jpg"), RecentKind::Photo)
            .unwrap();
        let removed = lib.remove_folder(Path::new("/photos/2024")).unwrap();
        let mut gone: Vec<_> = removed.iter().map(|r| r.0.display().to_string()).collect();
        gone.sort();
        assert_eq!(gone, ["/photos/2024/a.jpg", "/photos/2024/trip/b.jpg"]);
        let st = lib.stats().unwrap();
        assert_eq!((st.photos, st.folders, st.recent), (2, 0, 0));
        let tags: i64 = lib
            .conn
            .query_row(
                "SELECT COUNT(*) FROM tags WHERE photo_id NOT IN (SELECT id FROM photos)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tags, 0, "tags of removed photos are deleted too");
    }

    #[test]
    fn remove_photos_clear_and_recent() {
        let mut lib = Library::in_memory();
        lib.record(&rec_at("/p/a.jpg")).unwrap();
        lib.record(&rec_at("/p/b.jpg")).unwrap();
        lib.add_recent(Path::new("/p/a.jpg"), RecentKind::Photo)
            .unwrap();
        let removed = lib
            .remove_photos(&[PathBuf::from("/p/a.jpg"), PathBuf::from("/p/none.jpg")])
            .unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(lib.stats().unwrap().recent, 0);

        for i in 0..(MAX_RECENT + 20) {
            lib.add_recent(Path::new(&format!("/p/{i}.jpg")), RecentKind::Photo)
                .unwrap();
        }
        assert_eq!(lib.stats().unwrap().recent as usize, MAX_RECENT);
        let shown = lib.recent(RecentKind::Photo, 10).unwrap();
        assert_eq!(shown.len(), 10);
        assert!(shown.iter().all(|r| !r.exists));

        assert_eq!(lib.clear_library().unwrap(), (1, 0));
        assert_eq!(lib.clear_recent().unwrap() as usize, MAX_RECENT);
        assert_eq!(lib.stats().unwrap(), Stats::default());
    }

    #[test]
    fn writer_replies_in_order() {
        use std::sync::mpsc::channel;
        let (tx, rx) = channel();
        let writer = Writer::spawn_replying(Library::in_memory(), None, move |r| {
            let _ = tx.send(r);
        });
        writer.send(Op::Photo(Box::new(rec_at("/p/a.jpg"))));
        writer.send(Op::Recent {
            path: "/p/a.jpg".into(),
            kind: RecentKind::Photo,
        });
        writer.send(Op::Stats);
        writer.send(Op::RemovePhotos(vec!["/p/a.jpg".into()]));
        writer.send(Op::Clear(Clear {
            recent: true,
            library: true,
            thumbnails: false,
        }));
        drop(writer);
        let replies: Vec<Reply> = rx.iter().collect();
        // Initial recent list, then the stats taken after the writes.
        assert!(matches!(replies[0], Reply::Recent { .. }));
        let stats = replies.iter().find_map(|r| match r {
            Reply::Stats { stats, .. } => Some(*stats),
            _ => None,
        });
        assert_eq!(stats.map(|s| (s.photos, s.recent)), Some((1, 1)));
        let done: Vec<&str> = replies
            .iter()
            .filter_map(|r| match r {
                Reply::Done(m) => Some(m.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            done[0].starts_with("Removed 1 photo from the library"),
            "{done:?}"
        );
        assert_eq!(done[1], "Cleared 0 photos and 0 folders, 0 recent items.");
        assert_eq!(replies.last(), Some(&Reply::Changed));
        match replies
            .iter()
            .rev()
            .find(|r| matches!(r, Reply::Recent { .. }))
        {
            Some(Reply::Recent { folders, photos }) => {
                assert!(folders.is_empty() && photos.is_empty());
            }
            other => panic!("expected a final recent list, got {other:?}"),
        }
    }

    #[test]
    fn grid_and_folder_queries() {
        let mut lib = Library::in_memory();
        let mut a = rec_at("/lib/2024/b.jpg");
        a.date_taken = Some("2024-05-01 10:00:00".into());
        let mut b = rec_at("/lib/2024/sub/a.jpg");
        b.date_taken = Some("2024-06-01 10:00:00".into());
        let mut c = rec_at("/lib/2024/c.jpg");
        c.date_taken = None;
        for r in [&a, &b, &c] {
            lib.record(r).unwrap();
        }
        lib.add_folder(Path::new("/lib/2024"), false).unwrap();
        let names = |items: Vec<GridItem>| -> Vec<String> {
            items
                .iter()
                .map(|i| i.path.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(
            names(lib.photos(None, Sort::DateTaken).unwrap()),
            ["a.jpg", "b.jpg", "c.jpg"],
            "newest first, undated last"
        );
        assert_eq!(
            names(lib.photos(None, Sort::Name).unwrap()),
            ["a.jpg", "b.jpg", "c.jpg"]
        );
        let top = lib
            .photos(Some((Path::new("/lib/2024"), false)), Sort::Name)
            .unwrap();
        assert_eq!(names(top), ["b.jpg", "c.jpg"]);
        let all = lib
            .photos(Some((Path::new("/lib/2024"), true)), Sort::Name)
            .unwrap();
        assert_eq!(all.len(), 3);
        let folders = lib.folders().unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].photos, 2);
        assert!(folders[0].missing, "/lib/2024 does not exist here");
    }

    fn write_jpeg(path: &Path, model: &str) {
        use crate::metadata::native::tests::f;
        use exif::{Tag, Value};
        // A real 32x24 image with the EXIF segment spliced in after SOI.
        let exif = jpeg_with_exif(&tiff_blob(&[f(
            Tag::Model,
            Value::Ascii(vec![model.as_bytes().to_vec()]),
        )]));
        let mut image = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut image)
            .encode_image(&image::RgbImage::new(32, 24))
            .unwrap();
        let mut jpeg = image[..2].to_vec();
        jpeg.extend_from_slice(&exif[2..exif.len() - 2]);
        jpeg.extend_from_slice(&image[2..]);
        std::fs::write(path, jpeg).unwrap();
    }

    #[test]
    fn refresh_finds_new_changed_and_missing_photos() {
        use refresh::{Options, Summary, refresh};
        use std::sync::atomic::AtomicBool;
        let dir = scratch("refresh");
        let photos = dir.join("photos");
        std::fs::create_dir_all(photos.join("sub")).unwrap();
        std::fs::create_dir_all(photos.join(".hidden")).unwrap();
        for n in ["a.jpg", "b.JPG", "sub/c.jpg", ".hidden/x.jpg"] {
            write_jpeg(&photos.join(n), "Cam");
        }
        std::fs::write(photos.join("notes.txt"), "x").unwrap();
        let mut lib = Library::open(&dir.join("library.db")).unwrap().library;
        lib.add_folder(&photos, true).unwrap();
        let cancel = AtomicBool::new(false);
        let thumbs = thumbs::ThumbCache::at(dir.join("thumbs"));
        let opts = Options {
            only: None,
            index_new: true,
            thumbs: Some(&thumbs),
            cancel: &cancel,
        };
        let run = |lib: &mut Library| refresh(lib, &opts, &|_, _, _, _| {}).unwrap();

        let s = run(&mut lib);
        assert_eq!(
            (s.new, s.updated, s.missing),
            (3, 0, 0),
            "hidden and txt skipped"
        );
        assert_eq!(lib.stats().unwrap().photos, 3);
        assert_eq!(thumbs.usage().files, 3, "thumbnails cached while indexing");
        assert_eq!(
            run(&mut lib),
            Summary {
                folders: 1,
                ..Default::default()
            }
        );

        // Changed content and date: re-indexed.
        write_jpeg(&photos.join("a.jpg"), "Other camera model");
        let t = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(photos.join("a.jpg"))
            .unwrap()
            .set_modified(t)
            .unwrap();
        assert_eq!(run(&mut lib).updated, 1);

        // Deleted: marked missing, not removed. Back again: not missing.
        let c = photos.join("sub/c.jpg");
        let saved = std::fs::read(&c).unwrap();
        std::fs::remove_file(&c).unwrap();
        assert_eq!(run(&mut lib).missing, 1);
        assert_eq!(lib.stats().unwrap().photos, 3);
        std::fs::write(&c, &saved).unwrap();
        let s = run(&mut lib);
        assert_eq!(s.missing, 0);
        assert!(
            lib.photos(None, Sort::Name)
                .unwrap()
                .iter()
                .all(|i| !i.missing)
                || s.updated == 1
        );

        // Whole folder gone (e.g. drive unplugged): everything missing.
        let moved = dir.join("moved");
        std::fs::rename(&photos, &moved).unwrap();
        assert_eq!(run(&mut lib).missing, 3);
        assert!(lib.folders().unwrap()[0].missing);
        let removed = lib.remove_missing(None).unwrap();
        assert_eq!(removed.len(), 3);

        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(run(&mut lib).cancelled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hostile_text_is_stored_sanitized() {
        use crate::metadata::native::tests::f;
        use exif::{Tag, Value};
        let jpeg = jpeg_with_exif(&tiff_blob(&[f(
            Tag::Model,
            Value::Ascii(vec![b"X\x1b[2J\xe2\x80\xaeY".to_vec()]),
        )]));
        let md = metadata::read(Path::new("/p/c.jpg"), &jpeg, Backend::Native);
        let rec = PhotoRecord::build(Path::new("/p/c.jpg"), 1, 1, &md);
        let model = rec.model.unwrap();
        assert!(!model.chars().any(|c| c.is_control() || c == '\u{202E}'));
    }

    #[test]
    fn recovers_from_corrupt_database() {
        let dir = scratch("corrupt");
        let db = dir.join("library.db");
        std::fs::write(&db, b"this is not a database, just junk bytes......").unwrap();
        let opened = Library::open(&db).unwrap();
        assert!(opened.notice.is_some());
        assert_eq!(opened.library.photo_count().unwrap(), 0);
        let aside = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains("broken"));
        assert!(aside, "damaged file kept for inspection");
        drop(opened);
        // Reopening the fresh library works without a notice.
        assert!(Library::open(&db).unwrap().notice.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_newer_schema_without_destroying_it() {
        let dir = scratch("newer");
        let db = dir.join("library.db");
        Connection::open(&db)
            .unwrap()
            .execute_batch("PRAGMA user_version = 99;")
            .unwrap();
        let opened = Library::open(&db).unwrap();
        assert!(opened.notice.unwrap().contains("newer SnapInfo"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn database_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("perm");
        let db = dir.join("sub").join("library.db");
        let opened = Library::open(&db).unwrap();
        opened.library.add_folder(Path::new("/x"), false).unwrap();
        let mode = std::fs::metadata(&db).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dmode = std::fs::metadata(db.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dmode, 0o700);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_applies_batches_and_flushes_on_drop() {
        let dir = scratch("writer");
        let db = dir.join("library.db");
        let writer = Writer::spawn(Library::open(&db).unwrap().library);
        for i in 0..600 {
            let mut rec = sample_record(Path::new("/p/x.jpg"));
            rec.path = PathBuf::from(format!("/p/{i}.jpg"));
            writer.send(Op::Photo(Box::new(rec)));
        }
        writer.send(Op::Folder {
            path: "/p".into(),
            recursive: false,
        });
        drop(writer);
        let lib = Library::open(&db).unwrap().library;
        assert_eq!(lib.photo_count().unwrap(), 600);
        assert_eq!(lib.folder_count().unwrap(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
