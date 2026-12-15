//! Background loading: folder scanning, file reading with byte progress,
//! metadata extraction, thumbnails and previews.
//!
//! Work runs on a small worker pool so the UI never blocks. Every job is
//! wrapped in `catch_unwind`: a file that triggers a bug in a parser fails
//! on its own and never takes the application down.

use crate::format::FileFormat;
use crate::io_gate::Priority;
use crate::library::{
    self,
    thumbs::{CACHE_THUMB_SIZE, ThumbCache},
};
use crate::limits::{LoadError, MAX_FILE_SIZE};
use crate::metadata::{self, Backend, Metadata};
use crate::preview::{self, Origin, Outcome};
use crate::source::Status;
use eframe::egui::{self, ColorImage};
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub type PhotoId = u64;

/// Longest side of filmstrip thumbnails, in pixels.
pub const THUMB_SIZE: u32 = 160;
/// Longest side of slide previews, in pixels.
pub const PREVIEW_SIZE: u32 = 2560;
/// Maximum number of photos taken from one folder scan.
pub const MAX_FOLDER_FILES: usize = 5000;
/// Maximum folder depth followed when subfolders are included.
pub const MAX_SCAN_DEPTH: usize = 16;

/// File extensions offered in dialogs and picked up from folders.
pub use crate::format::{SUPPORTED_EXTENSIONS, is_supported};

/// A decoded preview ready to upload as a texture.
pub struct PreviewImage {
    pub image: ColorImage,
    pub source_size: (u32, u32),
    pub origin: Origin,
}

pub enum PreviewResult {
    Ready(PreviewImage),
    Unavailable(String),
}

/// Messages from the workers to the UI.
pub enum Event {
    /// Bytes of a file read so far.
    /// Waiting while the (spinning) disk serves another large read.
    WaitingForDisk {
        id: PhotoId,
    },
    Progress {
        id: PhotoId,
        done: u64,
        total: u64,
    },
    /// Reading finished; now parsing metadata / decoding.
    Analyzing {
        id: PhotoId,
    },
    Analyzed {
        id: PhotoId,
        metadata: Box<Metadata>,
        thumb: Option<ColorImage>,
    },
    Preview {
        id: PhotoId,
        result: PreviewResult,
    },
    Failed {
        id: PhotoId,
        error: String,
    },
    ScanProgress {
        dir: PathBuf,
        found: usize,
    },
    ScanDone(ScanResult),
    /// Files or folders chosen in a dialog.
    Picked(Vec<PathBuf>),
    /// A message for the status bar.
    Status(String),
    /// A library grid thumbnail (`None`: no preview could be made).
    GridThumb {
        path: PathBuf,
        image: Option<ColorImage>,
    },
    /// News from the photo library thread.
    Library(library::Reply),
    /// ExifTool download progress (bytes, total if known).
    DownloadProgress(u64, Option<u64>),
    /// ExifTool download finished: engine name, or an error message.
    DownloadDone(Result<String, String>),
}

pub struct ScanResult {
    pub dirs: Vec<PathBuf>,
    /// Whether subfolders were included.
    pub recursive: bool,
    pub files: Vec<PathBuf>,
    pub skipped: usize,
    pub truncated: bool,
    pub errors: Vec<String>,
}

enum JobKind {
    /// Metadata + thumbnail (+ preview if `with_preview`).
    Analyze {
        backend: Backend,
        with_preview: bool,
    },
    Preview,
}

struct Job {
    id: PhotoId,
    path: PathBuf,
    kind: JobKind,
    generation: u64,
    /// For the photo on screen: its large reads go first on hard drives.
    urgent: bool,
    /// A preview prepared ahead: queued after urgent work, before the rest.
    soon: bool,
}

/// How soon a preview is needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// The photo on screen: ahead of everything.
    Now,
    /// Prepared ahead (the next photos): after `Now`, before other work
    /// such as reading the metadata of the rest of a large folder.
    Soon,
}

struct Shared {
    queue: Mutex<VecDeque<Job>>,
    ready: Condvar,
    generation: AtomicU64,
    /// On-disk thumbnail cache, when the library is enabled.
    thumbs: Mutex<Option<Arc<ThumbCache>>>,
}

/// Handle to the worker pool.
pub struct Loader {
    shared: Arc<Shared>,
    tx: Sender<Event>,
    ctx: egui::Context,
}

impl Loader {
    pub fn new(ctx: egui::Context, tx: Sender<Event>) -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            generation: AtomicU64::new(0),
            thumbs: Mutex::new(None),
        });
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, 4);
        for i in 0..workers {
            let shared = shared.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            std::thread::Builder::new()
                .name(format!("snapinfo-worker-{i}"))
                .spawn(move || worker(&shared, &tx, &ctx))
                .expect("failed to start worker thread");
        }
        Loader { shared, tx, ctx }
    }

    /// Use (or stop using) the on-disk thumbnail cache.
    pub fn set_thumb_cache(&self, cache: Option<Arc<ThumbCache>>) {
        *self.shared.thumbs.lock().unwrap_or_else(|e| e.into_inner()) = cache;
    }

    /// Sender for helper threads (dialogs, exports).
    pub fn sender(&self) -> (Sender<Event>, egui::Context) {
        (self.tx.clone(), self.ctx.clone())
    }

    fn push(&self, mut job: Job, urgent: bool) {
        job.urgent = urgent;
        let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        if urgent {
            q.push_front(job);
        } else {
            q.push_back(job);
        }
        self.shared.ready.notify_one();
    }

    fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::SeqCst)
    }

    /// Queue metadata + thumbnail extraction.
    pub fn analyze(&self, id: PhotoId, path: PathBuf, backend: Backend, current: bool) {
        let job = Job {
            id,
            path,
            kind: JobKind::Analyze {
                backend,
                with_preview: current,
            },
            generation: self.generation(),
            urgent: false,
            soon: false,
        };
        self.push(job, current);
    }

    /// Queue a full-size preview.
    pub fn preview(&self, id: PhotoId, path: PathBuf, need: Need) {
        let job = Job {
            id,
            path,
            kind: JobKind::Preview,
            generation: self.generation(),
            urgent: false,
            soon: false,
        };
        match need {
            Need::Now => self.push(job, true),
            Need::Soon => {
                let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                // In the order asked, after urgent and earlier "soon" jobs.
                let at = q
                    .iter()
                    .position(|j| !j.urgent && !j.soon)
                    .unwrap_or(q.len());
                q.insert(at, Job { soon: true, ..job });
                self.shared.ready.notify_one();
            }
        }
    }

    /// Drop all queued work and make running jobs stop at the next checkpoint.
    pub fn cancel_all(&self) {
        self.shared.generation.fetch_add(1, Ordering::SeqCst);
        self.shared
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Download and install ExifTool on a helper thread.
    pub fn download_exiftool(&self, cancel: Arc<std::sync::atomic::AtomicBool>) {
        let (tx, ctx) = self.sender();
        std::thread::spawn(move || {
            let send = |ev| {
                let _ = tx.send(ev);
                ctx.request_repaint();
            };
            let result = catch_unwind(AssertUnwindSafe(|| {
                let dest = metadata::exiftool::download_dir()
                    .ok_or("Could not find your home folder to install ExifTool into.")?;
                let progress = |done, total| send(Event::DownloadProgress(done, total));
                crate::install::download_exiftool(&dest, &progress, &cancel)?;
                match metadata::exiftool::refresh() {
                    Some(install) => Ok(install.name()),
                    None => {
                        let _ = std::fs::remove_dir_all(&dest);
                        Err("ExifTool was downloaded but could not be started. \
                             Check that Perl works (`perl -v`)."
                            .to_string())
                    }
                }
            }))
            .unwrap_or_else(|_| Err("Internal error while installing ExifTool.".into()));
            send(Event::DownloadDone(result));
        });
    }

    /// Scan folders for supported photos on a helper thread.
    pub fn scan(&self, dirs: Vec<PathBuf>, recursive: bool) {
        let (tx, ctx) = self.sender();
        std::thread::spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| scan_dirs(&dirs, recursive, &tx, &ctx)))
                .unwrap_or_else(|_| ScanResult {
                    dirs: dirs.clone(),
                    recursive,
                    files: Vec::new(),
                    skipped: 0,
                    truncated: false,
                    errors: vec!["Internal error while scanning the folder".into()],
                });
            let _ = tx.send(Event::ScanDone(result));
            ctx.request_repaint();
        });
    }
}

/// Collect supported photos from `dirs`. With `recursive`, subfolders are
/// included up to [`MAX_SCAN_DEPTH`]; symbolic links to folders and hidden
/// folders are never followed, so link loops cannot trap the scan.
fn scan_dirs(
    dirs: &[PathBuf],
    recursive: bool,
    tx: &Sender<Event>,
    ctx: &egui::Context,
) -> ScanResult {
    let mut res = ScanResult {
        dirs: dirs.to_vec(),
        recursive,
        files: Vec::new(),
        skipped: 0,
        truncated: false,
        errors: Vec::new(),
    };
    let mut last_report = Instant::now();
    let mut stack: Vec<(PathBuf, usize)> = dirs.iter().rev().map(|d| (d.clone(), 0)).collect();
    while let Some((dir, depth)) = stack.pop() {
        if res.truncated {
            break;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                res.errors.push(format!(
                    "Could not open folder {}: {e}",
                    crate::limits::display_path(&dir)
                ));
                continue;
            }
        };
        let mut found = Vec::new();
        let mut subdirs = Vec::new();
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if ft.is_dir() {
                if recursive && depth < MAX_SCAN_DEPTH {
                    subdirs.push(path);
                }
                continue;
            }
            // Regular files, or symlinks that point at regular files.
            if !(ft.is_file() || (ft.is_symlink() && path.is_file())) {
                continue;
            }
            if !is_supported(&path) {
                res.skipped += 1;
                continue;
            }
            if res.files.len() + found.len() >= MAX_FOLDER_FILES {
                res.truncated = true;
                break;
            }
            found.push(path);
            if last_report.elapsed() > Duration::from_millis(100) {
                last_report = Instant::now();
                let _ = tx.send(Event::ScanProgress {
                    dir: dir.clone(),
                    found: res.files.len() + found.len(),
                });
                ctx.request_repaint();
            }
        }
        let key = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().to_lowercase());
        found.sort_by_key(key);
        res.files.extend(found);
        subdirs.sort_by_key(key);
        stack.extend(subdirs.into_iter().rev().map(|d| (d, depth + 1)));
    }
    res
}

fn worker(shared: &Shared, tx: &Sender<Event>, ctx: &egui::Context) {
    loop {
        let job = {
            let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = q.pop_front() {
                    break job;
                }
                q = shared.ready.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        let current = || shared.generation.load(Ordering::SeqCst) == job.generation;
        if !current() {
            continue;
        }
        let id = job.id;
        let send = |ev: Event| {
            if current() {
                let _ = tx.send(ev);
                ctx.request_repaint();
            }
        };
        let thumbs = shared
            .thumbs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            run_job(&job, thumbs.as_deref(), &send, &current)
        }));
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(error)) => send(Event::Failed { id, error }),
            Err(_) => send(Event::Failed {
                id,
                error: "SnapInfo hit an internal error while reading this file. \
                        Other photos are not affected."
                    .into(),
            }),
        }
    }
}

/// Files above this size are processed one at a time: each needs roughly
/// twice its size in memory while parsing, so several in parallel could
/// exhaust RAM.
const LARGE_FILE: u64 = 256 * 1024 * 1024;
static LARGE_FILE_GATE: Mutex<()> = Mutex::new(());

fn run_job(
    job: &Job,
    thumbs: Option<&ThumbCache>,
    send: &dyn Fn(Event),
    current: &dyn Fn() -> bool,
) -> Result<(), String> {
    let large = std::fs::metadata(&job.path).is_ok_and(|m| m.len() > LARGE_FILE);
    let _gate = large.then(|| LARGE_FILE_GATE.lock().unwrap_or_else(|e| e.into_inner()));
    if !current() {
        return Ok(());
    }
    let priority = if job.urgent {
        Priority::Foreground
    } else {
        Priority::Background
    };
    let data = read_with_progress(&job.path, job.id, priority, send, current)?;
    if !current() {
        return Ok(());
    }
    send(Event::Analyzing { id: job.id });
    let ext = job.path.extension().and_then(|e| e.to_str());
    let format = FileFormat::detect(&data, ext);
    match job.kind {
        JobKind::Analyze {
            backend,
            with_preview,
        } => {
            let md = metadata::read(&job.path, &data, backend);
            let thumb =
                filmstrip_thumb(&job.path, &data, format, thumbs).map(|img| to_color_image(&img));
            send(Event::Analyzed {
                id: job.id,
                metadata: Box::new(md),
                thumb,
            });
            if with_preview && current() {
                send(Event::Preview {
                    id: job.id,
                    result: make_preview(&data, format),
                });
            }
        }
        JobKind::Preview => send(Event::Preview {
            id: job.id,
            result: make_preview(&data, format),
        }),
    }
    Ok(())
}

/// Thumbnail for the filmstrip, taken from (or saved to) the disk cache
/// when it is enabled.
fn filmstrip_thumb(
    path: &Path,
    data: &[u8],
    format: FileFormat,
    cache: Option<&ThumbCache>,
) -> Option<image::RgbaImage> {
    let stamp = cache.and_then(|_| library::file_stamp(path));
    let (Some(cache), Some((size, mtime))) = (cache, stamp) else {
        return match preview::thumbnail(data, format, THUMB_SIZE) {
            Outcome::Ready(p) => Some(p.image),
            Outcome::Unavailable(_) => None,
        };
    };
    let big = match cache.get(path, size, mtime) {
        Some(img) => img,
        None => {
            let Outcome::Ready(p) = preview::thumbnail(data, format, CACHE_THUMB_SIZE) else {
                return None;
            };
            if let Err(e) = cache.put(path, size, mtime, &p.image) {
                log::warn!("thumbnail cache: {e}");
            }
            p.image
        }
    };
    Some(if big.width().max(big.height()) > THUMB_SIZE {
        image::DynamicImage::ImageRgba8(big)
            .thumbnail(THUMB_SIZE, THUMB_SIZE)
            .to_rgba8()
    } else {
        big
    })
}

fn make_preview(data: &[u8], format: FileFormat) -> PreviewResult {
    match preview::generate(data, format, PREVIEW_SIZE) {
        Outcome::Ready(p) => PreviewResult::Ready(PreviewImage {
            image: to_color_image(&p.image),
            source_size: p.source_size,
            origin: p.origin,
        }),
        Outcome::Unavailable(why) => PreviewResult::Unavailable(why),
    }
}

fn to_color_image(img: &image::RgbaImage) -> ColorImage {
    ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw())
}

/// Read a file in chunks, reporting progress, within the size limit.
fn read_with_progress(
    path: &Path,
    id: PhotoId,
    priority: Priority,
    send: &dyn Fn(Event),
    current: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    let display = crate::limits::display_path(path);
    let mut last: Option<Instant> = None;
    let mut waiting = false;
    let mut progress = |status: Status| {
        if !current() {
            return false;
        }
        match status {
            Status::WaitingForDisk => {
                if !waiting {
                    waiting = true;
                    send(Event::WaitingForDisk { id });
                }
            }
            Status::Reading { done, total } => {
                let resumed = std::mem::take(&mut waiting);
                if resumed || last.is_none_or(|t| t.elapsed() > Duration::from_millis(40)) {
                    last = Some(Instant::now());
                    send(Event::Progress { id, done, total });
                }
            }
        }
        true
    };
    crate::source::read(path, MAX_FILE_SIZE, priority, &mut progress).map_err(|e| match e {
        LoadError::Io { source, .. } => friendly_io(&display, &source),
        LoadError::NotAFile { .. } => format!("{display} is not a regular file."),
        LoadError::TooLarge { size, limit, .. } => format!(
            "This file is {}, larger than the {} SnapInfo opens. \
             The limit protects your system from runaway memory use.",
            metadata::human_size(size),
            metadata::human_size(limit)
        ),
        LoadError::Cancelled => "Cancelled".into(),
    })
}

fn friendly_io(path: &str, e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        NotFound => format!("{path} no longer exists. It may have been moved or deleted."),
        PermissionDenied => {
            format!("You do not have permission to read {path}. Check the file's permissions.")
        }
        _ => format!("Could not read {path}: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_extensions() {
        assert!(is_supported(Path::new("a/B.JPG")));
        assert!(is_supported(Path::new("x.cr3")));
        assert!(!is_supported(Path::new("notes.txt")));
        assert!(!is_supported(Path::new("noext")));
    }

    #[test]
    fn scans_folder_and_skips_hidden_and_unsupported() {
        let dir = std::env::temp_dir().join(format!("snapinfo-scan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["b.jpg", "a.NEF", ".hidden.jpg", "readme.txt"] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let (tx, _rx) = std::sync::mpsc::channel();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/c.png"), b"x").unwrap();
        std::os::unix::fs::symlink(&dir, dir.join("loop")).unwrap();
        let ctx = egui::Context::default();
        let flat = scan_dirs(std::slice::from_ref(&dir), false, &tx, &ctx);
        assert_eq!(flat.files.len(), 2);
        let res = scan_dirs(std::slice::from_ref(&dir), true, &tx, &ctx);
        let names: Vec<_> = res
            .files
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        // Subfolder included once; the symlink loop is not followed.
        assert_eq!(names, vec!["a.NEF", "b.jpg", "c.png"]);
        assert_eq!(res.skipped, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
