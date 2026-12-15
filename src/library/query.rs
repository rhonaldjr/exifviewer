//! Reading the library for the library view.

use super::{Library, Stamp, path_str};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Most photos listed at once in the grid.
pub const MAX_LISTED: usize = 100_000;

/// Order of the library grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Sort {
    /// Newest first; photos without a date last.
    #[default]
    DateTaken,
    Name,
    /// Most recently added first.
    DateAdded,
}

impl Sort {
    pub const ALL: [Sort; 3] = [Sort::DateTaken, Sort::Name, Sort::DateAdded];

    pub fn label(self) -> &'static str {
        match self {
            Sort::DateTaken => "Date taken",
            Sort::Name => "Name",
            Sort::DateAdded => "Date added",
        }
    }
}

/// A photo in the grid.
#[derive(Debug, Clone, PartialEq)]
pub struct GridItem {
    pub path: PathBuf,
    pub size: u64,
    pub mtime: i64,
    pub missing: bool,
    pub date_taken: Option<String>,
}

/// A library folder in the sidebar.
#[derive(Debug, Clone, PartialEq)]
pub struct FolderInfo {
    pub path: PathBuf,
    pub recursive: bool,
    pub photos: u64,
    pub missing_photos: u64,
    /// The folder itself is gone (moved, deleted or on a detached drive).
    pub missing: bool,
}

/// SQL condition selecting photos of a folder (?1 = path, ?2 = path + "/").
const IN_FOLDER: &str = "(folder = ?1 OR (?3 AND substr(folder, 1, length(?2)) = ?2))";

fn prefix(p: &str) -> String {
    format!("{}/", p.trim_end_matches('/'))
}

impl Library {
    /// Library folders, sorted by path, with photo counts.
    pub fn folders(&self) -> rusqlite::Result<Vec<FolderInfo>> {
        let rows: Vec<(String, bool)> = {
            let mut st = self
                .conn
                .prepare_cached("SELECT path, recursive FROM folders ORDER BY path")?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut count = self.conn.prepare_cached(&format!(
            "SELECT COUNT(*), COALESCE(SUM(missing), 0) FROM photos WHERE {IN_FOLDER}"
        ))?;
        rows.into_iter()
            .map(|(path, recursive)| {
                let (photos, missing_photos): (i64, i64) = count
                    .query_row(params![path, prefix(&path), recursive], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?;
                let path = PathBuf::from(path);
                Ok(FolderInfo {
                    missing: !path.is_dir(),
                    path,
                    recursive,
                    photos: photos as u64,
                    missing_photos: missing_photos as u64,
                })
            })
            .collect()
    }

    /// Photos of one folder (with subfolders if it was added that way) or
    /// of the whole library, in the requested order.
    pub fn photos(
        &self,
        folder: Option<(&Path, bool)>,
        sort: Sort,
    ) -> rusqlite::Result<Vec<GridItem>> {
        let order = match sort {
            Sort::DateTaken => "date_taken IS NULL, date_taken DESC, path",
            Sort::Name | Sort::DateAdded => "added DESC, path",
        };
        let (where_, p, recursive) = match folder.and_then(|(f, r)| Some((path_str(f)?, r))) {
            Some((p, r)) => (IN_FOLDER, p.to_owned(), r),
            None => ("1", String::new(), false),
        };
        let sql = format!(
            "SELECT path, size, mtime, missing, date_taken FROM photos
             WHERE {where_} ORDER BY {order} LIMIT {MAX_LISTED}"
        );
        let mut st = self.conn.prepare_cached(&sql)?;
        let map = |r: &rusqlite::Row| {
            Ok(GridItem {
                path: PathBuf::from(r.get::<_, String>(0)?),
                size: r.get::<_, i64>(1)? as u64,
                mtime: r.get(2)?,
                missing: r.get(3)?,
                date_taken: r.get(4)?,
            })
        };
        let mut items: Vec<GridItem> = if folder.is_some() {
            st.query_map(params![p, prefix(&p), recursive], map)?
                .collect::<rusqlite::Result<_>>()?
        } else {
            st.query_map([], map)?.collect::<rusqlite::Result<_>>()?
        };
        if sort == Sort::Name {
            let key = |i: &GridItem| {
                i.path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_lowercase())
                    .unwrap_or_default()
            };
            items.sort_by_cached_key(key);
        }
        Ok(items)
    }

    /// Remove photos marked missing (in one folder, or everywhere).
    pub fn remove_missing(
        &mut self,
        folder: Option<(&Path, bool)>,
    ) -> rusqlite::Result<Vec<Stamp>> {
        let paths: Vec<PathBuf> = self
            .photos(folder, Sort::DateAdded)?
            .into_iter()
            .filter(|i| i.missing)
            .map(|i| i.path)
            .collect();
        self.remove_photos(&paths)
    }

    /// Number of photos in the whole library.
    pub fn total_photos(&self) -> rusqlite::Result<u64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM photos", [], |r| r.get::<_, i64>(0))
            .map(|n| n as u64)
    }
}
