//! Background thread owning the library database.
//!
//! The UI sends [`Op`]s and never waits: recording writes are grouped into
//! one transaction, commands (remove, clear, queries) run in order, and
//! results come back as [`Reply`]s through a callback.

#[cfg(test)]
use super::PhotoRecord;
use super::refresh::Summary;
use super::thumbs::ThumbCache;
use super::{
    Facets, Filter, FolderInfo, GridItem, Library, Opened, RecentItem, RecentKind, Sort, Stamp,
    Stats,
};
use crate::metadata::{self, Metadata};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, Sender, channel};

/// Recent entries of each kind sent to the UI.
pub const RECENT_SHOWN: usize = 10;
/// Most operations handled in one go.
const MAX_BATCH: usize = 256;

/// Work for the library thread.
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
    /// Remove photos from the library (not from disk) with their thumbnails.
    RemovePhotos(Vec<PathBuf>),
    /// Remove a folder and its photos from the library.
    RemoveFolder(PathBuf),
    /// Remove photos marked missing, in one folder (path, recursive) or
    /// everywhere.
    RemoveMissing(Option<(PathBuf, bool)>),
    Clear(Clear),
    /// Send the current [`Reply::Stats`].
    Stats,
    /// Send [`Reply::Folders`].
    ListFolders,
    /// Check library folders on a separate thread (see
    /// [`super::refresh`]), after the writes sent before it.
    Refresh {
        only: Option<Vec<PathBuf>>,
        index_new: bool,
        cancel: Arc<AtomicBool>,
    },
    /// Send [`Reply::Photos`] for a folder (path, recursive) or everything.
    ListPhotos {
        folder: Option<(PathBuf, bool)>,
        filter: Box<Filter>,
        sort: Sort,
        /// Echoed back, so stale answers can be ignored.
        token: u64,
    },
}

impl Op {
    /// Recording writes, which are grouped into one transaction.
    pub(super) fn is_write(&self) -> bool {
        match self {
            Op::Index { .. } | Op::Folder { .. } | Op::Recent { .. } => true,
            #[cfg(test)]
            Op::Photo(_) => true,
            _ => false,
        }
    }
}

/// What to clear.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Clear {
    pub recent: bool,
    pub library: bool,
    pub thumbnails: bool,
}

/// Results for the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// The recent lists changed.
    Recent {
        folders: Vec<RecentItem>,
        photos: Vec<RecentItem>,
    },
    Stats {
        stats: Stats,
        thumb_files: u64,
        thumb_bytes: u64,
    },
    Folders {
        folders: Vec<FolderInfo>,
        total: u64,
    },
    Photos {
        token: u64,
        items: Vec<GridItem>,
        facets: Box<Facets>,
    },
    /// Photos were added, changed or removed: lists may be out of date.
    Changed,
    /// Library refresh progress: folders done, total, current folder and
    /// photos indexed so far.
    RefreshProgress {
        done: usize,
        total: usize,
        current: PathBuf,
        indexed: u64,
    },
    RefreshDone(Summary),
    /// A finished command, for the status bar.
    Done(String),
    /// Something went wrong, for a warning in the status bar.
    Problem(String),
}

/// Handle to the library thread. Dropping it finishes pending work first.
pub struct Writer {
    tx: Option<Sender<Op>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

type ReplyFn = Arc<dyn Fn(Reply) + Send + Sync>;

impl Writer {
    #[cfg(test)]
    pub fn spawn(library: Library) -> Writer {
        Self::spawn_with(move || Ok(Opened::plain(library)), None, Arc::new(|_| {}))
    }

    #[cfg(test)]
    pub fn spawn_replying(
        library: Library,
        thumbs: Option<Arc<ThumbCache>>,
        reply: impl Fn(Reply) + Send + Sync + 'static,
    ) -> Writer {
        Self::spawn_with(move || Ok(Opened::plain(library)), thumbs, Arc::new(reply))
    }

    /// Open the default library on the library thread (its integrity check
    /// can take a moment). Problems and results arrive through `reply`.
    pub fn open_default(
        thumbs: Option<Arc<ThumbCache>>,
        reply: impl Fn(Reply) + Send + Sync + 'static,
    ) -> Writer {
        Self::spawn_with(
            || {
                let path = Library::default_path()
                    .ok_or_else(|| "could not find your home folder".to_owned())?;
                Library::open(&path)
            },
            thumbs,
            Arc::new(reply),
        )
    }

    fn spawn_with<F>(open: F, thumbs: Option<Arc<ThumbCache>>, reply: ReplyFn) -> Writer
    where
        F: FnOnce() -> Result<Opened, String> + Send + 'static,
    {
        let (tx, rx) = channel();
        let thread = std::thread::Builder::new()
            .name("snapinfo-library".into())
            .spawn(move || match open() {
                Ok(Opened { library, notice }) => {
                    if let Some(n) = notice {
                        reply(Reply::Problem(n));
                    }
                    let mut w = Worker {
                        library,
                        thumbs,
                        reply,
                    };
                    w.send_recent();
                    w.run(&rx);
                }
                Err(e) => reply(Reply::Problem(format!(
                    "The photo library is unavailable ({e}); opened photos won't be remembered."
                ))),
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

struct Worker {
    library: Library,
    thumbs: Option<Arc<ThumbCache>>,
    reply: ReplyFn,
}

impl Worker {
    fn run(&mut self, rx: &Receiver<Op>) {
        while let Ok(first) = rx.recv() {
            let mut ops = vec![first];
            while ops.len() < MAX_BATCH {
                match rx.try_recv() {
                    Ok(op) => ops.push(op),
                    Err(_) => break,
                }
            }
            self.handle(&ops);
        }
    }

    fn handle(&mut self, ops: &[Op]) {
        let mut recent_changed = false;
        let changed = ops.iter().any(|op| {
            matches!(
                op,
                Op::Index { .. }
                    | Op::Folder { .. }
                    | Op::RemovePhotos(_)
                    | Op::RemoveFolder(_)
                    | Op::RemoveMissing(_)
                    | Op::Clear(_)
            )
        });
        let mut writes: Vec<&Op> = Vec::new();
        for op in ops {
            recent_changed |= !matches!(
                op,
                Op::Index { .. }
                    | Op::Stats
                    | Op::ListFolders
                    | Op::ListPhotos { .. }
                    | Op::Refresh { .. }
            );
            if op.is_write() {
                writes.push(op);
                continue;
            }
            // Keep order: apply earlier writes before a command.
            self.flush(&mut writes);
            self.command(op);
        }
        self.flush(&mut writes);
        if recent_changed {
            self.send_recent();
        }
        if changed {
            (self.reply)(Reply::Changed);
        }
    }

    fn flush(&mut self, writes: &mut Vec<&Op>) {
        if writes.is_empty() {
            return;
        }
        // A failing write must not take the app down; the library is a cache.
        if let Err(e) = self.library.apply_batch(writes) {
            log::warn!("library: could not save {} change(s): {e}", writes.len());
        }
        writes.clear();
    }

    fn command(&mut self, op: &Op) {
        let result = match op {
            Op::RemovePhotos(paths) => self.library.remove_photos(paths).map(|removed| {
                let n = removed.len();
                self.drop_thumbs(&removed);
                format!(
                    "Removed {n} photo{} from the library. The files on disk are unchanged.",
                    plural(n as u64)
                )
            }),
            Op::RemoveFolder(path) => self.library.remove_folder(path).map(|removed| {
                self.drop_thumbs(&removed);
                format!(
                    "Removed {} and its {} photo{} from the library. The files on disk are unchanged.",
                    crate::limits::display_path(path),
                    removed.len(),
                    plural(removed.len() as u64)
                )
            }),
            Op::RemoveMissing(folder) => self
                .library
                .remove_missing(folder.as_ref().map(|(p, r)| (p.as_path(), *r)))
                .map(|removed| {
                    self.drop_thumbs(&removed);
                    format!(
                        "Removed {} missing photo{} from the library.",
                        removed.len(),
                        plural(removed.len() as u64)
                    )
                }),
            Op::ListFolders => self.library.folders().and_then(|folders| {
                let total = self.library.total_photos()?;
                (self.reply)(Reply::Folders { folders, total });
                Ok(String::new())
            }),
            Op::ListPhotos {
                folder,
                filter,
                sort,
                token,
            } => {
                let folder = folder.as_ref().map(|(p, r)| (p.as_path(), *r));
                self.library.filtered(folder, filter, *sort).and_then(|items| {
                    let facets = self.library.facets(folder, filter)?;
                    (self.reply)(Reply::Photos {
                        token: *token,
                        items,
                        facets: Box::new(facets),
                    });
                    Ok(String::new())
                })
            }
            Op::Clear(what) => self.clear(*what),
            Op::Refresh {
                only,
                index_new,
                cancel,
            } => {
                let reply = self.reply.clone();
                super::refresh::spawn(
                    only.clone(),
                    *index_new,
                    self.thumbs.clone(),
                    cancel.clone(),
                    move |r| reply(r),
                );
                Ok(String::new())
            }
            Op::Stats => self.library.stats().map(|stats| {
                let usage = self.thumbs.as_ref().map(|t| t.usage()).unwrap_or_default();
                (self.reply)(Reply::Stats {
                    stats,
                    thumb_files: usage.files,
                    thumb_bytes: usage.bytes,
                });
                String::new()
            }),
            _ => Ok(String::new()),
        };
        match result {
            Ok(msg) if msg.is_empty() => {}
            Ok(msg) => (self.reply)(Reply::Done(msg)),
            Err(e) => (self.reply)(Reply::Problem(format!(
                "The photo library could not be updated: {e}"
            ))),
        }
    }

    fn clear(&mut self, what: Clear) -> rusqlite::Result<String> {
        let mut parts = Vec::new();
        if what.library {
            let (photos, folders) = self.library.clear_library()?;
            parts.push(format!(
                "{photos} photo{} and {folders} folder{}",
                plural(photos),
                plural(folders)
            ));
        }
        if what.recent {
            let n = self.library.clear_recent()?;
            parts.push(format!("{n} recent item{}", plural(n)));
        }
        if what.thumbnails {
            let r = self.thumbs.as_ref().map(|t| t.clear()).unwrap_or_default();
            parts.push(format!(
                "{} thumbnail{} ({})",
                r.files,
                plural(r.files),
                metadata::human_size(r.bytes)
            ));
        }
        Ok(if parts.is_empty() {
            String::new()
        } else {
            format!("Cleared {}.", parts.join(", "))
        })
    }

    fn drop_thumbs(&self, removed: &[Stamp]) {
        if let Some(t) = &self.thumbs {
            for (path, size, mtime) in removed {
                t.remove(path, *size, *mtime);
            }
        }
    }

    fn send_recent(&self) {
        let lists = self
            .library
            .recent(RecentKind::Folder, RECENT_SHOWN)
            .and_then(|f| Ok((f, self.library.recent(RecentKind::Photo, RECENT_SHOWN)?)));
        match lists {
            Ok((folders, photos)) => (self.reply)(Reply::Recent { folders, photos }),
            Err(e) => log::warn!("library: could not read recent items: {e}"),
        }
    }
}

fn plural(n: u64) -> &'static str {
    if n == 1 { "" } else { "s" }
}
