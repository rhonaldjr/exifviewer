//! The photo library: a local SQLite database remembering every photo and
//! folder the user opened, with an index of the EXIF fields used for
//! filtering.
//!
//! The library is a cache of what is on disk. Losing it never loses photos,
//! so a damaged database is moved aside and replaced rather than repaired.
//! Writes happen on a background thread ([`Writer`]) so the UI never waits
//! on disk I/O.

mod record;
pub mod thumbs;

pub use record::{PhotoRecord, file_stamp};

use crate::metadata::Metadata;
use crate::paths;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{SystemTime, UNIX_EPOCH};

/// Current schema version, stored in `PRAGMA user_version`.
const SCHEMA_VERSION: i32 = 1;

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

pub struct Library {
    conn: Connection,
}

/// Result of opening the library: the library plus a message for the user
/// when something had to be recovered.
pub struct Opened {
    pub library: Library,
    pub notice: Option<String>,
}

/// Seconds since the Unix epoch.
fn now() -> i64 {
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
    #[cfg(test)]
    pub fn record(&mut self, rec: &PhotoRecord) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        record_in(&tx, rec)?;
        tx.commit()
    }

    /// Apply several writes in one transaction (much faster on disk).
    fn apply_batch(&mut self, ops: &[Op]) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        for op in ops {
            match op {
                #[cfg(test)]
                Op::Photo(rec) => record_in(&tx, rec)?,
                Op::Index { path, metadata } => {
                    if let Some(rec) = PhotoRecord::from_metadata(path, metadata) {
                        record_in(&tx, &rec)?;
                    }
                }
                Op::Folder { path, recursive } => folder_in(&tx, path, *recursive)?,
                Op::Recent { path, kind } => recent_in(&tx, path, *kind)?,
            }
        }
        tx.commit()
    }

    #[allow(dead_code)] // used by the history and library views (#21, #22)
    pub fn photo_count(&self) -> rusqlite::Result<u64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM photos", [], |r| r.get::<_, i64>(0))
            .map(|n| n as u64)
    }

    #[allow(dead_code)] // used by the history and library views (#21, #22)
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

/// A write for the background [`Writer`].
pub enum Op {
    /// Index a photo from metadata the viewer read; the file's size and
    /// date are looked up on the writer thread.
    Index {
        path: PathBuf,
        metadata: Box<Metadata>,
    },
    #[cfg(test)]
    Photo(Box<PhotoRecord>),
    Folder {
        path: PathBuf,
        recursive: bool,
    },
    Recent {
        path: PathBuf,
        kind: RecentKind,
    },
}

/// Most writes applied in one transaction.
const MAX_BATCH: usize = 256;

/// Background thread that owns a library connection and applies writes in
/// batches. Dropping the writer finishes pending writes, then stops.
pub struct Writer {
    tx: Option<Sender<Op>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Writer {
    #[cfg(test)]
    pub fn spawn(library: Library) -> Writer {
        Self::spawn_with(move || Some(library))
    }

    /// Open the default library on the writer thread (its integrity check
    /// can take a moment) and report problems through `notify`.
    pub fn open_default(notify: impl FnOnce(String) + Send + 'static) -> Writer {
        Self::spawn_with(move || {
            let opened = Library::default_path()
                .ok_or_else(|| "could not find your home folder".to_owned())
                .and_then(|p| Library::open(&p));
            match opened {
                Ok(Opened { library, notice }) => {
                    if let Some(n) = notice {
                        notify(n);
                    }
                    Some(library)
                }
                Err(e) => {
                    notify(format!(
                        "The photo library is unavailable ({e}); opened photos won't be remembered."
                    ));
                    None
                }
            }
        })
    }

    fn spawn_with(open: impl FnOnce() -> Option<Library> + Send + 'static) -> Writer {
        let (tx, rx) = channel();
        let thread = std::thread::Builder::new()
            .name("snapinfo-library".into())
            .spawn(move || {
                if let Some(library) = open() {
                    write_loop(library, &rx);
                }
            })
            .ok();
        Writer {
            tx: thread.is_some().then_some(tx),
            thread,
        }
    }

    pub fn send(&self, op: Op) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(op);
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn write_loop(mut library: Library, rx: &Receiver<Op>) {
    while let Ok(first) = rx.recv() {
        let mut ops = vec![first];
        while ops.len() < MAX_BATCH {
            match rx.try_recv() {
                Ok(op) => ops.push(op),
                Err(_) => break,
            }
        }
        // A failing write must not take the app down; the library is a cache.
        if let Err(e) = library.apply_batch(&ops) {
            log::warn!("library: could not save {} change(s): {e}", ops.len());
        }
    }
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
