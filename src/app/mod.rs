//! The SnapInfo desktop GUI (egui / eframe).
//!
//! Design follows Nielsen's 10 usability heuristics; see
//! `.claude/skills/snapinfo-ui-design/SKILL.md` for the rules applied here.

mod copy;
mod fonts;
mod gridthumbs;
mod library_filters;
mod library_view;
mod loader;
mod slideshow;

use eframe::egui;

use crate::library::{self, Op, RecentItem, RecentKind, thumbs::ThumbCache};
use crate::limits::sanitize;
use crate::metadata::{self, Backend, Entry, Group, Metadata, exiftool};
use crate::preview::Origin;
use egui::{
    Align, Align2, Color32, Context, FontId, Id, Key, KeyboardShortcut, Modifiers, RichText, Sense,
    TextureHandle, TextureOptions, Ui, Vec2,
};
use loader::{Event, Loader, Need, PhotoId, PreviewResult, SUPPORTED_EXTENSIONS};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

/// Wayland app id / desktop file name.
pub const APP_ID: &str = "io.github.rhonaldjr.SnapInfo";

/// Start the GUI with optional files/folders to open.
pub fn run(paths: Vec<PathBuf>, backend: Option<Backend>) -> eframe::Result {
    let viewport = egui::ViewportBuilder::default()
        .with_title("SnapInfo")
        .with_app_id(APP_ID)
        .with_inner_size([1280.0, 820.0])
        .with_min_inner_size([720.0, 480.0])
        .with_drag_and_drop(true)
        .with_icon(std::sync::Arc::new(app_icon()));
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "SnapInfo",
        options,
        Box::new(move |cc| Ok(Box::new(SnapInfoApp::new(cc, paths, backend)))),
    )
}

fn app_icon() -> egui::IconData {
    let png = include_bytes!("../../assets/snapinfo-256.png");
    match image::load_from_memory_with_format(png, image::ImageFormat::Png) {
        Ok(img) => {
            let img = img.into_rgba8();
            egui::IconData {
                width: img.width(),
                height: img.height(),
                rgba: img.into_raw(),
            }
        }
        Err(_) => egui::IconData::default(),
    }
}

// ---------------------------------------------------------------------------
// State

/// Which metadata view is selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
enum Tab {
    #[default]
    CameraLens,
    Group(Group),
    All,
}

impl Tab {
    fn label(self) -> &'static str {
        match self {
            Tab::CameraLens => "Camera & Lens",
            Tab::Group(g) => g.label(),
            Tab::All => "All",
        }
    }
}

const TABS: &[Tab] = &[
    Tab::CameraLens,
    Tab::Group(Group::Exposure),
    Tab::Group(Group::DateTime),
    Tab::Group(Group::Image),
    Tab::Group(Group::Gps),
    Tab::Group(Group::Description),
    Tab::Group(Group::MakerNotes),
    Tab::Group(Group::Thumbnail),
    Tab::Group(Group::File),
    Tab::Group(Group::Other),
    Tab::All,
];

/// Previews prepared ahead of the current photo, in the viewing direction.
/// With previews up to 2560 px, the window of current + ahead + behind
/// photos stays under about 200 MB of image memory.
const PREPARE_AHEAD: usize = 5;
/// Previews kept behind the current photo (the nearest is also loaded).
const KEEP_BEHIND: usize = 2;

/// Preferences remembered between sessions.
#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    backend: Backend,
    last_dir: Option<PathBuf>,
    tab: Tab,
    show_filmstrip: bool,
    slideshow_secs: u32,
    /// Dissolve between photos during a slideshow.
    slideshow_fade: bool,
    include_subfolders: bool,
    /// Record opened photos and folders in the library (off = private).
    remember_photos: bool,
    library_active: bool,
    library_sort: library::Sort,
    /// Library grid cell size in pixels.
    library_thumb: f32,
    library_filter: library::Filter,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            backend: Backend::Native,
            last_dir: None,
            tab: Tab::CameraLens,
            show_filmstrip: true,
            slideshow_secs: 5,
            slideshow_fade: true,
            include_subfolders: false,
            remember_photos: true,
            library_active: false,
            library_sort: library::Sort::DateTaken,
            library_thumb: 150.0,
            library_filter: library::Filter::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Stage {
    Queued,
    WaitingForDisk,
    Reading { done: u64, total: u64 },
    Analyzing,
    Ready,
    Cancelled,
    Failed(String),
}

impl Stage {
    fn pending(&self) -> bool {
        matches!(
            self,
            Stage::Queued | Stage::WaitingForDisk | Stage::Reading { .. } | Stage::Analyzing
        )
    }
    fn describe(&self) -> String {
        match self {
            Stage::Queued => "Waiting to load…".into(),
            Stage::WaitingForDisk => "Waiting for disk…".into(),
            Stage::Reading { done, total } => {
                format!("Reading {} of {}…", short_size(*done), short_size(*total))
            }
            Stage::Analyzing => "Reading metadata…".into(),
            Stage::Ready => "Ready".into(),
            Stage::Cancelled => "Loading cancelled".into(),
            Stage::Failed(e) => e.clone(),
        }
    }
}

enum Slot {
    Empty,
    Loading,
    Ready {
        tex: TextureHandle,
        source_size: (u32, u32),
        origin: Origin,
    },
    Unavailable(String),
}

struct Photo {
    id: PhotoId,
    path: PathBuf,
    name: String,
    stage: Stage,
    metadata: Option<Metadata>,
    thumb: Option<TextureHandle>,
    preview: Slot,
    /// Byte progress of the job currently reading this file.
    progress: Option<(u64, u64)>,
}

struct Scanning {
    label: String,
    found: usize,
    /// Folder being scanned right now (subfolder scans).
    current: Option<PathBuf>,
}

enum Severity {
    Info,
    Warning,
}

struct StatusMsg {
    text: String,
    severity: Severity,
    at: Instant,
}

enum Modal {
    None,
    Help,
    About,
    ExifToolSetup,
    ClearHistory,
}

/// Choices in the "Clear History & Library" dialog.
#[derive(Default)]
struct ClearDialog {
    recent: bool,
    library: bool,
    thumbnails: bool,
    settings: bool,
    /// Library counts and thumbnail usage (files, bytes), once known.
    stats: Option<(library::Stats, u64, u64)>,
    /// Give Cancel the keyboard focus when the dialog opens.
    focus_cancel: bool,
}

/// State of the ExifTool setup dialog.
enum Setup {
    Intro,
    Downloading { done: u64, total: Option<u64> },
    Failed(String),
}

pub struct SnapInfoApp {
    settings: Settings,
    photos: Vec<Photo>,
    current: usize,
    next_id: PhotoId,
    loader: Loader,
    events: Receiver<Event>,
    scanning: Option<Scanning>,
    /// Photos added in the current loading batch (for overall progress).
    batch_total: usize,
    status: Option<StatusMsg>,
    filter: String,
    focus_filter: bool,
    playing: bool,
    /// When the current photo appeared (the slideshow countdown starts then).
    last_advance: Instant,
    /// When the slideshow was last paused, for the brief "Paused" badge.
    paused_at: Option<Instant>,
    fade: Option<slideshow::Fade>,
    /// Viewing direction (1 forward, -1 back): previews are prepared ahead.
    direction: isize,
    /// System CJK font, loaded when such text first appears.
    cjk: fonts::CjkFont,
    dialog_open: bool,
    modal: Modal,
    exiftool_available: bool,
    setup: Setup,
    download_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Library + version of the active engine, e.g. `kamadak-exif 0.6.1`.
    engine_name: String,
    scroll_filmstrip: bool,
    /// Background writer for the photo library; `None` when the user turned
    /// "Remember opened photos" off.
    library: Option<library::Writer>,
    /// On-disk thumbnail cache (also used while recording is off, to clear it).
    thumbs: Option<Arc<ThumbCache>>,
    recent_folders: Vec<RecentItem>,
    recent_photos: Vec<RecentItem>,
    clear_dialog: ClearDialog,
    lib: library_view::LibraryView,
    /// Sends events to ourselves from background threads.
    events_tx: Sender<Event>,
    /// Debug aid: `SNAPINFO_SCREENSHOT=/path.png` saves a screenshot once
    /// loading has finished, then quits.
    screenshot: Option<(PathBuf, Instant, bool)>,
}

impl SnapInfoApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        paths: Vec<PathBuf>,
        backend: Option<Backend>,
    ) -> Self {
        let mut settings: Settings = cc
            .storage
            .and_then(|s| eframe::get_value(s, eframe::APP_KEY))
            .unwrap_or_default();
        let exiftool_available = exiftool::available();
        if let Some(b) = backend {
            settings.backend = b;
        }
        // ExifTool requested but missing: use the built-in engine and, if the
        // user asked for ExifTool explicitly, offer to set it up.
        let offer_setup = backend == Some(Backend::ExifTool) && !exiftool_available;
        if settings.backend == Backend::ExifTool && !exiftool_available {
            settings.backend = Backend::Native;
        }
        let (tx, rx) = channel();
        let events_tx = tx.clone();
        let loader = Loader::new(cc.egui_ctx.clone(), tx);
        let mut app = SnapInfoApp {
            settings,
            photos: Vec::new(),
            current: 0,
            next_id: 1,
            loader,
            events: rx,
            scanning: None,
            batch_total: 0,
            status: None,
            filter: String::new(),
            focus_filter: false,
            playing: false,
            last_advance: Instant::now(),
            paused_at: None,
            fade: None,
            direction: 1,
            cjk: fonts::CjkFont::new(cc.egui_ctx.clone()),
            dialog_open: false,
            modal: Modal::None,
            exiftool_available,
            setup: Setup::Intro,
            download_cancel: Default::default(),
            engine_name: String::new(),
            scroll_filmstrip: false,
            library: None,
            thumbs: None,
            recent_folders: Vec::new(),
            recent_photos: Vec::new(),
            clear_dialog: ClearDialog::default(),
            lib: library_view::LibraryView::new(gridthumbs::GridThumbs::new(
                events_tx.clone(),
                cc.egui_ctx.clone(),
            )),
            events_tx,
            screenshot: std::env::var_os("SNAPINFO_SCREENSHOT")
                .map(|p| (PathBuf::from(p), Instant::now(), false)),
        };
        app.engine_name = app.settings.backend.engine_name();
        app.start_library(&cc.egui_ctx);
        app.set_remember(app.settings.remember_photos);
        app.lib.filters.search = app.settings.library_filter.text.clone();
        if paths.is_empty() && app.settings.library_active {
            app.show_library(true);
        }
        if offer_setup {
            app.modal = Modal::ExifToolSetup;
        }
        if !paths.is_empty() {
            app.open_paths(paths);
        }
        app
    }

    // -- opening ------------------------------------------------------------

    /// Open files and folders: files are added directly, folders scanned.
    fn open_paths(&mut self, paths: Vec<PathBuf>) {
        // Recent items and the library must not depend on the folder
        // SnapInfo was started from (`snapinfo photo.jpg` in a terminal).
        let paths: Vec<PathBuf> = paths
            .into_iter()
            .map(|p| std::path::absolute(&p).unwrap_or(p))
            .collect();
        if self.lib.active {
            self.show_library(false);
        }
        let (dirs, files): (Vec<_>, Vec<_>) = paths.into_iter().partition(|p| p.is_dir());
        if let Some(dir) = dirs.first().cloned().or_else(|| {
            files
                .first()
                .and_then(|f| f.parent().map(Path::to_path_buf))
        }) {
            self.settings.last_dir = Some(dir);
        }
        if !dirs.is_empty() {
            let label = if dirs.len() == 1 {
                display_path(&dirs[0])
            } else {
                format!("{} folders", dirs.len())
            };
            self.scanning = Some(Scanning {
                label,
                found: 0,
                current: None,
            });
            self.loader.scan(dirs, self.settings.include_subfolders);
        }
        if !files.is_empty() {
            // Only real files go into the recent list.
            for f in files.iter().filter(|f| f.is_file()) {
                self.record(Op::Recent {
                    path: f.clone(),
                    kind: RecentKind::Photo,
                });
            }
            self.add_photos(files);
        }
    }

    // -- library ------------------------------------------------------------

    /// Start the library thread and the thumbnail cache. Both run even when
    /// recording is off, so stored history can still be shown and cleared.
    fn start_library(&mut self, ctx: &egui::Context) {
        self.thumbs = ThumbCache::open_default().map(Arc::new);
        if let Some(cache) = self.thumbs.clone() {
            // Keep the cache within its size limit, off the UI thread.
            std::thread::spawn(move || {
                let r = cache.trim(library::thumbs::DEFAULT_MAX_BYTES);
                if r.files > 0 {
                    log::info!("thumbnail cache: trimmed {} files", r.files);
                }
            });
        }
        let tx = self.events_tx.clone();
        let ctx = ctx.clone();
        self.library = Some(library::Writer::open_default(
            self.thumbs.clone(),
            move |reply| {
                let _ = tx.send(Event::Library(reply));
                ctx.request_repaint();
            },
        ));
        // Bring the library up to date in the background.
        self.start_refresh(None, true);
    }

    /// Turn recording into the photo library on or off.
    fn set_remember(&mut self, on: bool) {
        self.settings.remember_photos = on;
        let cache = if on { self.thumbs.clone() } else { None };
        self.loader.set_thumb_cache(cache.clone());
        self.lib.set_cache(cache);
    }

    /// Send a recording write, unless the user turned recording off.
    fn record(&self, op: Op) {
        if self.settings.remember_photos {
            self.library_cmd(op);
        }
    }

    /// Send a command (remove, clear, query) to the library thread.
    fn library_cmd(&self, op: Op) {
        if let Some(lib) = &self.library {
            lib.send(op);
        }
    }

    /// Open an item from the recent list, explaining if it has gone.
    fn open_recent(&mut self, item: &RecentItem) {
        if item.path.exists() {
            self.open_paths(vec![item.path.clone()]);
        } else {
            self.warn(format!(
                "{} no longer exists. It may have been moved, renamed or deleted. \
                 Right-click it on the start screen to remove it from the list.",
                display_path(&item.path)
            ));
        }
    }

    fn handle_library_reply(&mut self, reply: library::Reply) {
        let Some(reply) = self.library_view_reply(reply) else {
            return;
        };
        match reply {
            library::Reply::Recent { folders, photos } => {
                self.recent_folders = folders;
                self.recent_photos = photos;
            }
            library::Reply::Stats {
                stats,
                thumb_files,
                thumb_bytes,
            } => self.clear_dialog.stats = Some((stats, thumb_files, thumb_bytes)),
            library::Reply::Done(msg) => self.info(msg),
            library::Reply::Problem(msg) => self.warn(msg),
            _ => {}
        }
    }

    /// Remove photos from the library (never from disk).
    fn remove_from_library(&mut self, paths: Vec<PathBuf>) {
        self.library_cmd(Op::RemovePhotos(paths));
    }

    fn open_clear_dialog(&mut self) {
        self.clear_dialog = ClearDialog {
            recent: true,
            focus_cancel: true,
            ..Default::default()
        };
        self.library_cmd(Op::Stats);
        self.modal = Modal::ClearHistory;
    }

    fn apply_clear(&mut self, ctx: &egui::Context) {
        let d = &self.clear_dialog;
        let what = library::Clear {
            recent: d.recent,
            library: d.library,
            thumbnails: d.thumbnails,
        };
        let reset = d.settings;
        if what != library::Clear::default() {
            self.library_cmd(Op::Clear(what));
        }
        if reset {
            self.settings = Settings::default();
            self.engine_name = self.settings.backend.engine_name();
            self.set_remember(self.settings.remember_photos);
            // Panel sizes and other remembered layout.
            ctx.memory_mut(|m| *m = Default::default());
            if what == library::Clear::default() {
                self.info("Settings were reset to their defaults.");
            }
        }
        self.modal = Modal::None;
    }

    /// Add photos and show the one at `start` (of `files`).
    fn add_photos_at(&mut self, files: Vec<PathBuf>, start: usize) {
        let first = self.photos.len();
        self.add_photos(files);
        if start > 0 && first + start < self.photos.len() {
            self.go_to(first + start);
        }
    }

    fn add_photos(&mut self, files: Vec<PathBuf>) {
        let mut first_new = None;
        let mut added = 0;
        for path in files {
            if self.photos.iter().any(|p| p.path == path) {
                continue;
            }
            let id = self.next_id;
            self.next_id += 1;
            let name = path
                .file_name()
                .map(|n| sanitize(&n.to_string_lossy()).into_owned())
                .unwrap_or_else(|| display_path(&path));
            let idx = self.photos.len();
            let becomes_current = first_new.is_none();
            if becomes_current {
                first_new = Some(idx);
            }
            self.loader
                .analyze(id, path.clone(), self.settings.backend, becomes_current);
            self.photos.push(Photo {
                id,
                path,
                name,
                stage: Stage::Queued,
                metadata: None,
                thumb: None,
                preview: if becomes_current {
                    Slot::Loading
                } else {
                    Slot::Empty
                },
                progress: None,
            });
            added += 1;
        }
        if self.pending_count() == added {
            self.batch_total = 0;
        }
        self.batch_total += added;
        match first_new {
            Some(idx) => self.go_to(idx),
            None => self.info("Those photos are already open."),
        }
    }

    fn open_dialog(&mut self, folder: bool) {
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let (tx, ctx) = self.loader.sender();
        let dir = self.settings.last_dir.clone();
        std::thread::spawn(move || {
            let mut d = rfd::FileDialog::new();
            if let Some(dir) = dir {
                d = d.set_directory(dir);
            }
            let picked = if folder {
                d.set_title("Open folders of photos").pick_folders()
            } else {
                d.set_title("Open photos")
                    .add_filter("Photos (JPEG, PNG, TIFF, RAW…)", SUPPORTED_EXTENSIONS)
                    .pick_files()
            };
            let _ = tx.send(Event::Picked(picked.unwrap_or_default()));
            ctx.request_repaint();
        });
    }

    fn export_json(&mut self) {
        let Some(photo) = self.photos.get(self.current) else {
            return;
        };
        let Some(md) = &photo.metadata else {
            self.warn("Metadata for this photo is still loading.");
            return;
        };
        let json = match serde_json::to_string_pretty(&metadata::to_json_value(&photo.path, md)) {
            Ok(j) => j,
            Err(e) => {
                self.warn(format!("Could not export: {e}"));
                return;
            }
        };
        let stem = photo
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "metadata".into());
        let dir = photo.path.parent().map(Path::to_path_buf);
        let (tx, ctx) = self.loader.sender();
        std::thread::spawn(move || {
            let mut d = rfd::FileDialog::new()
                .set_title("Export metadata as JSON")
                .set_file_name(format!("{stem}.json"))
                .add_filter("JSON", &["json"]);
            if let Some(dir) = dir {
                d = d.set_directory(dir);
            }
            if let Some(out) = d.save_file() {
                let msg = match std::fs::write(&out, json) {
                    Ok(()) => format!("Metadata exported to {}", out.display()),
                    Err(e) => format!("Could not write {}: {e}", out.display()),
                };
                let _ = tx.send(Event::Status(msg));
                ctx.request_repaint();
            }
        });
    }

    // -- navigation & previews ----------------------------------------------

    /// Show photo `idx`; the viewing direction follows the jump.
    fn go_to(&mut self, idx: usize) {
        if idx != self.current {
            self.direction = if idx > self.current { 1 } else { -1 };
        }
        self.show(idx);
    }

    fn show(&mut self, idx: usize) {
        if self.photos.is_empty() {
            self.current = 0;
            return;
        }
        let idx = idx.min(self.photos.len() - 1);
        self.prepare_fade(idx);
        self.current = idx;
        self.last_advance = Instant::now();
        self.scroll_filmstrip = true;
        self.ensure_previews();
    }

    fn step(&mut self, delta: isize) {
        let n = self.photos.len();
        if n < 2 {
            return;
        }
        let idx = (self.current as isize + delta).rem_euclid(n as isize) as usize;
        // Stepping past the end wraps around, but still goes forward.
        self.direction = delta.signum();
        self.show(idx);
    }

    /// Photos whose previews are kept, in the order they are wanted: the
    /// current one, the next ones in the viewing direction (wrapping around
    /// like the slideshow), then the ones just behind.
    fn preview_window(&self) -> Vec<usize> {
        preview_window(self.current, self.photos.len(), self.direction)
    }

    /// Load previews for the preview window, nearest first; free the rest.
    fn ensure_previews(&mut self) {
        let window = self.preview_window();
        for (i, p) in self.photos.iter_mut().enumerate() {
            if !window.contains(&i) && !matches!(p.preview, Slot::Empty) {
                p.preview = Slot::Empty;
            }
        }
        // The furthest one behind is only kept, not loaded.
        let load = window.len().min(1 + PREPARE_AHEAD + KEEP_BEHIND - 1);
        for (n, &idx) in window.iter().take(load).enumerate() {
            if let Some(p) = self.photos.get_mut(idx)
                && matches!(p.preview, Slot::Empty)
                && !matches!(p.stage, Stage::Failed(_) | Stage::Cancelled)
            {
                p.preview = Slot::Loading;
                let need = if n == 0 { Need::Now } else { Need::Soon };
                self.loader.preview(p.id, p.path.clone(), need);
            }
        }
    }

    fn close_current(&mut self) {
        self.close_at(self.current);
    }

    /// Close one photo of the set (it stays in the library).
    fn close_at(&mut self, idx: usize) {
        if idx >= self.photos.len() {
            return;
        }
        self.photos.remove(idx);
        if self.photos.is_empty() {
            self.clear_all();
            return;
        }
        if idx < self.current {
            self.current -= 1;
        }
        self.go_to(self.current.min(self.photos.len() - 1));
    }

    fn clear_all(&mut self) {
        self.loader.cancel_all();
        self.photos.clear();
        self.current = 0;
        self.scanning = None;
        self.playing = false;
        self.batch_total = 0;
    }

    fn cancel_loading(&mut self) {
        self.loader.cancel_all();
        let mut n = 0;
        for p in &mut self.photos {
            if p.stage.pending() {
                p.stage = Stage::Cancelled;
                p.progress = None;
                n += 1;
            }
            if matches!(p.preview, Slot::Loading) {
                p.preview = Slot::Empty;
            }
        }
        let scan = self.scanning.take().is_some();
        self.batch_total = 0;
        if n > 0 || scan {
            self.info(format!(
                "Loading cancelled. {n} photo(s) not loaded — select one and press \"Load\" to retry."
            ));
        }
    }

    fn retry(&mut self, idx: usize) {
        let backend = self.settings.backend;
        if let Some(p) = self.photos.get_mut(idx) {
            p.stage = Stage::Queued;
            p.preview = Slot::Loading;
            self.loader.analyze(p.id, p.path.clone(), backend, true);
            self.batch_total += 1;
        }
    }

    fn set_backend(&mut self, backend: Backend) {
        if backend == self.settings.backend {
            return;
        }
        self.settings.backend = backend;
        self.engine_name = backend.engine_name();
        self.loader.cancel_all();
        self.batch_total = self.photos.len();
        for (i, p) in self.photos.iter_mut().enumerate() {
            p.stage = Stage::Queued;
            let current = i == self.current;
            if current {
                p.preview = Slot::Loading;
            } else if matches!(p.preview, Slot::Loading) {
                p.preview = Slot::Empty;
            }
            self.loader.analyze(p.id, p.path.clone(), backend, current);
        }
        self.info(format!(
            "Reading metadata again with {}…",
            backend.engine_name()
        ));
    }

    fn pending_count(&self) -> usize {
        self.photos.iter().filter(|p| p.stage.pending()).count()
    }

    fn is_busy(&self) -> bool {
        self.scanning.is_some() || self.pending_count() > 0
    }

    fn info(&mut self, text: impl Into<String>) {
        self.status = Some(StatusMsg {
            text: text.into(),
            severity: Severity::Info,
            at: Instant::now(),
        });
    }

    fn warn(&mut self, text: impl Into<String>) {
        self.status = Some(StatusMsg {
            text: text.into(),
            severity: Severity::Warning,
            at: Instant::now(),
        });
    }

    // -- events ---------------------------------------------------------------

    fn handle_events(&mut self, ctx: &Context) {
        while let Ok(ev) = self.events.try_recv() {
            match ev {
                Event::Picked(paths) => {
                    self.dialog_open = false;
                    if !paths.is_empty() {
                        self.open_paths(paths);
                    }
                }
                Event::Status(msg) => self.info(msg),
                Event::Library(reply) => self.handle_library_reply(reply),
                Event::GridThumb { path, image } => self.lib.thumb_ready(ctx, path, image),
                Event::DownloadProgress(done, total) => {
                    if matches!(self.setup, Setup::Downloading { .. }) {
                        self.setup = Setup::Downloading { done, total };
                    }
                }
                Event::DownloadDone(result) => match result {
                    Ok(name) => {
                        self.exiftool_available = true;
                        self.modal = Modal::None;
                        self.setup = Setup::Intro;
                        self.set_backend(Backend::ExifTool);
                        self.info(format!("{name} is installed and now in use."));
                    }
                    Err(e) => self.setup = Setup::Failed(e),
                },
                Event::ScanProgress { dir, found } => {
                    if let Some(s) = &mut self.scanning {
                        s.found = found;
                        s.current = Some(dir);
                    }
                }
                Event::ScanDone(res) => {
                    // Ignore results of a scan the user cancelled.
                    if self.scanning.take().is_none() {
                        continue;
                    }
                    let n = res.files.len();
                    let where_ = if res.dirs.len() == 1 {
                        res.dirs[0]
                            .file_name()
                            .map(|d| sanitize(&d.to_string_lossy()).into_owned())
                            .unwrap_or_else(|| display_path(&res.dirs[0]))
                    } else {
                        format!("{} folders", res.dirs.len())
                    };
                    if let Some(err) = res.errors.first() {
                        self.warn(err.clone());
                    } else if n == 0 {
                        self.warn(format!(
                            "No supported photos found in {where_} ({} other files skipped).{}",
                            res.skipped,
                            if self.settings.include_subfolders {
                                ""
                            } else {
                                " Tick \"Include subfolders\" to look deeper."
                            }
                        ));
                    } else if res.truncated {
                        self.warn(format!(
                            "{where_} has more than {} photos; only the first {} were opened.",
                            loader::MAX_FOLDER_FILES,
                            loader::MAX_FOLDER_FILES
                        ));
                    } else {
                        self.info(format!(
                            "Found {n} photo(s) in {where_}{}.",
                            if res.skipped > 0 {
                                format!(" ({} other files skipped)", res.skipped)
                            } else {
                                String::new()
                            }
                        ));
                    }
                    // Folders that could not be read are not remembered.
                    let readable = res.errors.is_empty() || !res.files.is_empty();
                    if readable {
                        for dir in &res.dirs {
                            self.record(Op::Folder {
                                path: dir.clone(),
                                recursive: res.recursive,
                            });
                        }
                        // Notice photos deleted from these folders since last
                        // time; the viewer is reading the current ones anyway.
                        self.start_refresh(Some(res.dirs.clone()), false);
                    }
                    self.add_photos(res.files);
                }
                Event::Progress { id, done, total } => {
                    if let Some(p) = self.photo_mut(id) {
                        p.progress = Some((done, total));
                        if matches!(
                            p.stage,
                            Stage::Queued | Stage::WaitingForDisk | Stage::Reading { .. }
                        ) {
                            p.stage = Stage::Reading { done, total };
                        }
                    }
                }
                Event::WaitingForDisk { id } => {
                    if let Some(p) = self.photo_mut(id)
                        && matches!(p.stage, Stage::Queued | Stage::Reading { .. })
                    {
                        p.stage = Stage::WaitingForDisk;
                    }
                }
                Event::Analyzing { id } => {
                    if let Some(p) = self.photo_mut(id) {
                        p.progress = None;
                        if p.stage.pending() {
                            p.stage = Stage::Analyzing;
                        }
                    }
                }
                Event::Analyzed {
                    id,
                    metadata,
                    thumb,
                } => {
                    for e in &metadata.entries {
                        self.cjk.ensure_for(&e.value);
                    }
                    if let Some(p) = self.photos.iter().find(|p| p.id == id) {
                        self.cjk.ensure_for(&p.path.to_string_lossy());
                        self.record(Op::Index {
                            path: p.path.clone(),
                            metadata: metadata.clone(),
                        });
                    }
                    if let Some(p) = self.photo_mut(id) {
                        p.metadata = Some(*metadata);
                        p.stage = Stage::Ready;
                        if let Some(img) = thumb {
                            p.thumb = Some(ctx.load_texture(
                                format!("thumb-{id}"),
                                img,
                                TextureOptions::LINEAR,
                            ));
                        }
                    }
                }
                Event::Preview { id, result } => {
                    let Some(idx) = self.photos.iter().position(|p| p.id == id) else {
                        continue;
                    };
                    let wanted = self.preview_window().contains(&idx);
                    let p = &mut self.photos[idx];
                    if !wanted || !matches!(p.preview, Slot::Loading) {
                        continue;
                    }
                    p.progress = None;
                    p.preview = match result {
                        PreviewResult::Ready(img) => Slot::Ready {
                            tex: ctx.load_texture(
                                format!("preview-{id}"),
                                img.image,
                                TextureOptions::LINEAR,
                            ),
                            source_size: img.source_size,
                            origin: img.origin,
                        },
                        PreviewResult::Unavailable(why) => Slot::Unavailable(why),
                    };
                }
                Event::Failed { id, error } => {
                    if let Some(p) = self.photo_mut(id) {
                        p.progress = None;
                        if p.stage.pending() {
                            p.stage = Stage::Failed(error.clone());
                        }
                        if matches!(p.preview, Slot::Loading) {
                            p.preview = Slot::Unavailable(error);
                        }
                    }
                }
            }
        }
        if self.pending_count() == 0 && self.scanning.is_none() {
            self.batch_total = 0;
        }
    }

    fn photo_mut(&mut self, id: PhotoId) -> Option<&mut Photo> {
        self.photos.iter_mut().find(|p| p.id == id)
    }

    // -- input --------------------------------------------------------------

    fn handle_keys(&mut self, ctx: &Context) {
        let sc = |m, k| KeyboardShortcut::new(m, k);
        let cmd_shift = Modifiers::COMMAND | Modifiers::SHIFT;
        let (toggle_lib, refresh) = ctx.input_mut(|i| {
            (
                i.consume_shortcut(&sc(Modifiers::COMMAND, Key::L)),
                i.consume_key(Modifiers::NONE, Key::F5),
            )
        });
        if toggle_lib {
            self.show_library(!self.lib.active);
        }
        if refresh && self.settings.remember_photos && !self.lib_refreshing() {
            self.start_refresh(None, true);
        }
        let copy_all = ctx.input_mut(|i| i.consume_shortcut(&sc(cmd_shift, Key::C)));
        if copy_all && !self.lib.active {
            self.copy_metadata(ctx, self.current, copy::CopyAs::Text);
        }
        let (open_folder, open, find, close, quit, export, help) = ctx.input_mut(|i| {
            (
                i.consume_shortcut(&sc(cmd_shift, Key::O)),
                i.consume_shortcut(&sc(Modifiers::COMMAND, Key::O)),
                i.consume_shortcut(&sc(Modifiers::COMMAND, Key::F)),
                i.consume_shortcut(&sc(Modifiers::COMMAND, Key::W)),
                i.consume_shortcut(&sc(Modifiers::COMMAND, Key::Q)),
                i.consume_shortcut(&sc(Modifiers::COMMAND, Key::E)),
                i.consume_key(Modifiers::NONE, Key::F1),
            )
        });
        if open_folder {
            self.open_dialog(true);
        } else if open {
            self.open_dialog(false);
        }
        if find {
            if self.lib.active {
                self.lib.filters.focus_search = true;
            } else {
                self.focus_filter = true;
            }
        }
        if close {
            self.close_current();
        }
        if quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if export {
            self.export_json();
        }
        if help {
            self.modal = Modal::Help;
        }
        let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F11)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
        }
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        if self.lib.active {
            self.library_keys(ctx);
            return;
        }
        let (left, right, home, end, space, esc) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::ArrowLeft)
                    || i.consume_key(Modifiers::NONE, Key::PageUp),
                i.consume_key(Modifiers::NONE, Key::ArrowRight)
                    || i.consume_key(Modifiers::NONE, Key::PageDown),
                i.consume_key(Modifiers::NONE, Key::Home),
                i.consume_key(Modifiers::NONE, Key::End),
                i.consume_key(Modifiers::NONE, Key::Space),
                i.consume_key(Modifiers::NONE, Key::Escape),
            )
        });
        if left {
            self.step(-1);
        }
        if right {
            self.step(1);
        }
        if home {
            self.go_to(0);
        }
        if end {
            self.go_to(self.photos.len().saturating_sub(1));
        }
        if space {
            self.toggle_play();
        }
        if esc {
            if fullscreen {
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            } else if self.playing {
                self.toggle_play();
            } else if self.is_busy() {
                self.cancel_loading();
            }
        }
    }

    fn toggle_play(&mut self) {
        if self.photos.len() < 2 {
            self.info("Open two or more photos to play a slideshow.");
            return;
        }
        self.playing = !self.playing;
        self.paused_at = (!self.playing).then(Instant::now);
        self.last_advance = Instant::now();
    }

    fn handle_drops(&mut self, ctx: &Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        if !dropped.is_empty() {
            self.open_paths(dropped);
        }
    }

    fn tick_slideshow(&mut self, ctx: &Context) {
        if !self.playing || self.photos.len() < 2 {
            self.playing = false;
            return;
        }
        let interval = self.interval();
        // The countdown starts once the current photo is on screen, so a
        // slow load does not cut its time short.
        let shown = !matches!(
            self.photos.get(self.current).map(|p| &p.preview),
            Some(Slot::Loading | Slot::Empty)
        );
        if !shown {
            self.last_advance = Instant::now();
        }
        let elapsed = self.slide_elapsed();
        if shown && elapsed >= interval {
            self.step(1);
        } else {
            ctx.request_repaint_after(
                interval
                    .saturating_sub(elapsed)
                    .max(Duration::from_millis(100)),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// UI

impl eframe::App for SnapInfoApp {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, eframe::APP_KEY, &self.settings);
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_events(&ctx);
        self.handle_drops(&ctx);
        self.handle_keys(&ctx);
        self.tick_slideshow(&ctx);
        if self.is_busy() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));

        if !fullscreen {
            egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui));
        }
        egui::Panel::top("toolbar").show(ui, |ui| self.toolbar(ui, fullscreen));
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        self.relist_if_needed(&ctx);
        if self.lib.active {
            egui::Panel::left("library-folders")
                .resizable(true)
                .default_size(220.0)
                .size_range(160.0..=420.0)
                .show(ui, |ui| self.library_sidebar(ui));
            egui::CentralPanel::default().show(ui, |ui| self.library_grid(ui));
            self.drop_overlay(&ctx);
            self.modals(&ctx);
            self.debug_screenshot(&ctx);
            return;
        }
        if self.photos.len() > 1 && self.settings.show_filmstrip {
            egui::Panel::bottom("filmstrip")
                .resizable(false)
                .show(ui, |ui| self.filmstrip(ui));
        }
        if !self.photos.is_empty() {
            let max = (ctx.content_rect().width() * 0.55).max(320.0);
            egui::Panel::right("metadata")
                .resizable(true)
                .default_size(420.0)
                .size_range(300.0..=max)
                .show(ui, |ui| self.metadata_panel(ui));
        }
        egui::CentralPanel::default().show(ui, |ui| self.central(ui));

        self.drop_overlay(&ctx);
        self.modals(&ctx);
        self.debug_screenshot(&ctx);
    }
}

impl SnapInfoApp {
    fn menu_bar(&mut self, ui: &mut Ui) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui
                    .add(egui::Button::new("Open Photos…").shortcut_text("Ctrl+O"))
                    .clicked()
                {
                    self.open_dialog(false);
                }
                if ui
                    .add(egui::Button::new("Open Folder…").shortcut_text("Ctrl+Shift+O"))
                    .clicked()
                {
                    self.open_dialog(true);
                }
                ui.checkbox(
                    &mut self.settings.include_subfolders,
                    "Include Subfolders When Opening Folders",
                );
                ui.menu_button("Open Recent", |ui| self.recent_menu(ui));
                ui.separator();
                let has = !self.photos.is_empty();
                if ui
                    .add_enabled(
                        has,
                        egui::Button::new("Export Metadata as JSON…").shortcut_text("Ctrl+E"),
                    )
                    .clicked()
                {
                    self.export_json();
                }
                ui.separator();
                if ui
                    .add_enabled(
                        has,
                        egui::Button::new("Close Photo").shortcut_text("Ctrl+W"),
                    )
                    .clicked()
                {
                    self.close_current();
                }
                if ui
                    .add_enabled(has, egui::Button::new("Close All"))
                    .clicked()
                {
                    self.clear_all();
                }
                ui.separator();
                if ui.button("Clear History & Library…").clicked() {
                    self.open_clear_dialog();
                }
                let mut remember = self.settings.remember_photos;
                if ui
                    .checkbox(&mut remember, "Remember Opened Photos")
                    .on_hover_text(
                        "Keep a private list of the photos and folders you open, with their \
                         camera, lens, date and exposure, for browsing and filtering later. \
                         Stored only on this computer. Turn off to stop recording; nothing \
                         already stored is deleted.",
                    )
                    .changed()
                {
                    self.set_remember(remember);
                    self.info(if remember {
                        "Opened photos will be remembered."
                    } else {
                        "Opened photos are no longer remembered."
                    });
                }
                ui.separator();
                if ui
                    .add(egui::Button::new("Quit").shortcut_text("Ctrl+Q"))
                    .clicked()
                {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("View", |ui| {
                let lib = self.lib.active;
                if ui
                    .add(egui::Button::selectable(!lib, "Viewer").shortcut_text("Ctrl+L"))
                    .clicked()
                {
                    self.show_library(false);
                }
                if ui
                    .add(egui::Button::selectable(lib, "Library").shortcut_text("Ctrl+L"))
                    .clicked()
                {
                    self.show_library(true);
                }
                if ui
                    .add_enabled(
                        self.settings.remember_photos && !self.lib_refreshing(),
                        egui::Button::new("Refresh Library").shortcut_text("F5"),
                    )
                    .clicked()
                {
                    self.start_refresh(None, true);
                }
                ui.separator();
                let many = self.photos.len() > 1;
                let play = if self.playing {
                    "Pause Slideshow"
                } else {
                    "Play Slideshow"
                };
                if ui
                    .add_enabled(many, egui::Button::new(play).shortcut_text("Space"))
                    .clicked()
                {
                    self.toggle_play();
                }
                ui.checkbox(&mut self.settings.slideshow_fade, "Slideshow Transitions")
                    .on_hover_text("Dissolve gently from one photo to the next during a slideshow");
                if ui
                    .add(egui::Button::new("Fullscreen").shortcut_text("F11"))
                    .clicked()
                {
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
                }
                ui.checkbox(&mut self.settings.show_filmstrip, "Show Filmstrip");
                ui.separator();
                if ui
                    .add(egui::Button::new("Find Tag…").shortcut_text("Ctrl+F"))
                    .clicked()
                {
                    self.focus_filter = true;
                }
            });
            ui.menu_button("Metadata", |ui| {
                let has = self
                    .photos
                    .get(self.current)
                    .is_some_and(|p| p.metadata.is_some());
                if ui
                    .add_enabled(
                        has,
                        egui::Button::new("Copy All Metadata").shortcut_text("Ctrl+Shift+C"),
                    )
                    .on_hover_text("Copy every tag of this photo as text, grouped like the panel")
                    .clicked()
                {
                    self.copy_metadata(ui.ctx(), self.current, copy::CopyAs::Text);
                }
                if ui
                    .add_enabled(has, egui::Button::new("Copy as JSON"))
                    .on_hover_text("Copy every tag of this photo as JSON")
                    .clicked()
                {
                    self.copy_metadata(ui.ctx(), self.current, copy::CopyAs::Json);
                }
                ui.separator();
                self.backend_choices(ui);
            });
            ui.menu_button("Help", |ui| {
                if ui
                    .add(egui::Button::new("Keyboard Shortcuts").shortcut_text("F1"))
                    .clicked()
                {
                    self.modal = Modal::Help;
                }
                if ui.button("About SnapInfo").clicked() {
                    self.modal = Modal::About;
                }
            });
        });
    }

    fn backend_choices(&mut self, ui: &mut Ui) {
        let current = self.settings.backend;
        let native = format!("{} (built-in)", metadata::native_engine_name());
        if ui
            .radio(current == Backend::Native, native)
            .on_hover_text("Fast, memory-safe Rust parser for standard EXIF, GPS and TIFF tags.")
            .clicked()
        {
            self.set_backend(Backend::Native);
            ui.close();
        }
        let et_label = if self.exiftool_available {
            format!("{} (maker notes)", Backend::ExifTool.engine_name())
        } else {
            "ExifTool (maker notes) — set up…".to_owned()
        };
        let hover = if self.exiftool_available {
            "Uses ExifTool to also decode manufacturer maker notes (lens IDs, shutter count, focus…)."
        } else {
            "ExifTool is not available yet. Click to set it up."
        };
        if ui
            .radio(current == Backend::ExifTool, et_label)
            .on_hover_text(hover)
            .clicked()
        {
            self.choose_exiftool();
            ui.close();
        }
    }

    /// Switch to ExifTool, or explain how to get it first.
    fn choose_exiftool(&mut self) {
        if self.exiftool_available {
            self.set_backend(Backend::ExifTool);
        } else {
            self.setup = Setup::Intro;
            self.modal = Modal::ExifToolSetup;
        }
    }

    fn toolbar(&mut self, ui: &mut Ui, fullscreen: bool) {
        ui.horizontal(|ui| {
            let lib = self.lib.active;
            if ui
                .selectable_label(!lib, "Viewer")
                .on_hover_text("The open photos, one at a time (Ctrl+L)")
                .clicked()
                && lib
            {
                self.show_library(false);
            }
            if ui
                .selectable_label(lib, "Library")
                .on_hover_text("Every photo SnapInfo remembers (Ctrl+L)")
                .clicked()
                && !lib
            {
                self.show_library(true);
            }
            ui.separator();
            if ui
                .button("🖼 Open…")
                .on_hover_text("Open photos (Ctrl+O)")
                .clicked()
            {
                self.open_dialog(false);
            }
            if ui
                .button("🗁 Folder…")
                .on_hover_text("Open every photo in a folder (Ctrl+Shift+O)")
                .clicked()
            {
                self.open_dialog(true);
            }
            if self.lib.active {
                self.library_toolbar(ui);
            } else {
                ui.checkbox(&mut self.settings.include_subfolders, "Include subfolders")
                    .on_hover_text("When opening a folder, also open photos in its subfolders");
                ui.separator();
                let many = self.photos.len() > 1;
                if ui
                    .add_enabled(many, egui::Button::new("⏴"))
                    .on_hover_text("Previous photo (←)")
                    .clicked()
                {
                    self.step(-1);
                }
                let play = if self.playing {
                    "⏸ Pause"
                } else {
                    "▶ Play"
                };
                if ui
                    .add_enabled(many, egui::Button::new(play))
                    .on_hover_text("Play or pause the slideshow (Space)")
                    .clicked()
                {
                    self.toggle_play();
                }
                if ui
                    .add_enabled(many, egui::Button::new("⏵"))
                    .on_hover_text("Next photo (→)")
                    .clicked()
                {
                    self.step(1);
                }
                egui::ComboBox::from_id_salt("interval")
                    .width(60.0)
                    .selected_text(format!("{} s", self.settings.slideshow_secs))
                    .show_ui(ui, |ui| {
                        for s in [2, 3, 5, 10, 20, 30] {
                            ui.selectable_value(
                                &mut self.settings.slideshow_secs,
                                s,
                                format!("{s} s"),
                            );
                        }
                    })
                    .response
                    .on_hover_text("Time each slide is shown");
                if !self.photos.is_empty() {
                    ui.separator();
                    ui.label(
                        RichText::new(format!("{} / {}", self.current + 1, self.photos.len()))
                            .strong(),
                    )
                    .on_hover_text("Position in the slideshow");
                }
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let fs = if fullscreen {
                    "🗗 Exit Fullscreen"
                } else {
                    "⛶ Fullscreen"
                };
                if ui
                    .button(fs)
                    .on_hover_text("Toggle fullscreen (F11)")
                    .clicked()
                {
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
                }
                ui.separator();
                let label = format!("Engine: {}", self.engine_name);
                ui.menu_button(label, |ui| self.backend_choices(ui))
                    .response
                    .on_hover_text("Choose how metadata is read");
            });
        });
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        if self.lib.active && self.library_status(ui) {
            return;
        }
        ui.horizontal(|ui| {
            if let Some(s) = &self.scanning {
                ui.add(egui::Spinner::new());
                let place = s
                    .current
                    .as_ref()
                    .map_or_else(|| s.label.clone(), |d| display_path(d));
                ui.label(format!("Scanning {place}… {} photo(s) found", s.found));
            } else if self.batch_total > 0 && self.pending_count() > 0 {
                let pending = self.pending_count();
                let done = self.batch_total.saturating_sub(pending);
                let frac = done as f32 / self.batch_total.max(1) as f32;
                ui.add(
                    egui::ProgressBar::new(frac)
                        .desired_width(220.0)
                        .show_percentage()
                        .animate(true),
                );
                ui.label(format!("Loading photos: {done} of {}", self.batch_total));
            } else if let Some(msg) = &self.status {
                let color = match msg.severity {
                    Severity::Info => ui.visuals().text_color(),
                    Severity::Warning => ui.visuals().warn_fg_color,
                };
                let icon = match msg.severity {
                    Severity::Info => "ℹ",
                    Severity::Warning => "⚠",
                };
                ui.colored_label(color, format!("{icon} {}", msg.text));
                if msg.at.elapsed() > Duration::from_secs(12) {
                    self.status = None;
                }
            } else if let Some(p) = self.photos.get(self.current) {
                let mut line = display_path(&p.path);
                if let Slot::Ready {
                    source_size,
                    origin,
                    ..
                } = &p.preview
                {
                    let kind = match origin {
                        Origin::Decoded => "image",
                        Origin::Embedded => "embedded preview",
                        Origin::LowResThumbnail => "low-resolution embedded thumbnail",
                    };
                    line.push_str(&format!(
                        "  ·  showing {kind} {}×{}",
                        source_size.0, source_size.1
                    ));
                }
                ui.weak(line);
            } else {
                ui.weak("Open photos or a folder to begin. Press F1 for keyboard shortcuts.");
            }
            if self.is_busy() {
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .button("Cancel")
                        .on_hover_text("Stop loading (Esc). Photos already loaded stay open.")
                        .clicked()
                    {
                        self.cancel_loading();
                    }
                });
            }
        });
    }

    fn filmstrip(&mut self, ui: &mut Ui) {
        let mut clicked = None;
        let mut close = None;
        let mut forget = None;
        let mut copy_md = None;
        let thumb = Vec2::new(96.0, 72.0);
        let scroll = std::mem::take(&mut self.scroll_filmstrip);
        egui::ScrollArea::horizontal()
            .id_salt("filmstrip")
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (i, p) in self.photos.iter().enumerate() {
                        let selected = i == self.current;
                        let (rect, resp) =
                            ui.allocate_exact_size(thumb + Vec2::splat(6.0), Sense::click());
                        let painter = ui.painter_at(rect);
                        let visuals = ui.visuals();
                        painter.rect_filled(rect, 4.0, visuals.extreme_bg_color);
                        if selected {
                            painter.rect_stroke(
                                rect,
                                4.0,
                                egui::Stroke::new(2.5, visuals.selection.bg_fill),
                                egui::StrokeKind::Inside,
                            );
                        }
                        let inner = rect.shrink(3.0);
                        match (&p.thumb, &p.stage) {
                            (Some(tex), _) => {
                                let size = fit(tex.resolution_vec2(), inner.size());
                                let r = egui::Rect::from_center_size(inner.center(), size);
                                painter.image(
                                    tex.id(),
                                    r,
                                    egui::Rect::from_min_max(
                                        egui::pos2(0.0, 0.0),
                                        egui::pos2(1.0, 1.0),
                                    ),
                                    Color32::WHITE,
                                );
                            }
                            (None, Stage::Failed(_)) => {
                                painter.text(
                                    inner.center(),
                                    Align2::CENTER_CENTER,
                                    "⚠",
                                    FontId::proportional(22.0),
                                    visuals.warn_fg_color,
                                );
                            }
                            (None, s) if s.pending() => {
                                let progress = match s {
                                    Stage::Reading { done, total } if *total > 0 => {
                                        format!("{}%", done * 100 / total)
                                    }
                                    _ => "…".into(),
                                };
                                painter.text(
                                    inner.center(),
                                    Align2::CENTER_CENTER,
                                    progress,
                                    FontId::proportional(14.0),
                                    visuals.weak_text_color(),
                                );
                            }
                            _ => {
                                painter.text(
                                    inner.center(),
                                    Align2::CENTER_CENTER,
                                    "No preview",
                                    FontId::proportional(11.0),
                                    visuals.weak_text_color(),
                                );
                            }
                        }
                        let resp =
                            resp.on_hover_text(format!("{}\n{}", p.name, p.stage.describe()));
                        if resp.clicked() {
                            clicked = Some(i);
                        }
                        resp.context_menu(|ui| {
                            if ui
                                .add_enabled(
                                    p.metadata.is_some(),
                                    egui::Button::new("Copy Metadata"),
                                )
                                .on_hover_text("Copy every tag of this photo as text")
                                .clicked()
                            {
                                copy_md = Some(i);
                            }
                            if ui.button("Close Photo").clicked() {
                                close = Some(i);
                            }
                            if ui
                                .button("Remove from Library")
                                .on_hover_text(
                                    "SnapInfo forgets this photo. It stays open now, \
                                     and the file on disk is not changed.",
                                )
                                .clicked()
                            {
                                forget = Some(p.path.clone());
                            }
                        });
                        if selected && scroll {
                            resp.scroll_to_me(Some(Align::Center));
                        }
                    }
                });
            });
        if let Some(i) = clicked {
            self.go_to(i);
        }
        if let Some(i) = copy_md {
            let ctx = ui.ctx().clone();
            self.copy_metadata(&ctx, i, copy::CopyAs::Text);
        }
        if let Some(i) = close {
            self.close_at(i);
        }
        if let Some(path) = forget {
            self.remove_from_library(vec![path]);
        }
    }

    fn central(&mut self, ui: &mut Ui) {
        if self.photos.is_empty() {
            self.welcome(ui);
            return;
        }
        let idx = self.current;
        let many = self.photos.len() > 1;
        let rect = ui.available_rect_before_wrap();
        let mut retry = false;
        {
            let p = &self.photos[idx];
            match &p.preview {
                Slot::Ready { tex, .. } => slideshow::paint_photo(ui, rect, tex, &mut self.fade),
                Slot::Loading | Slot::Empty => {
                    // Not ready: show the loading state, not a late dissolve.
                    self.fade = None;
                    centered(ui, rect, |ui| {
                        ui.add(egui::Spinner::new().size(36.0));
                        ui.add_space(8.0);
                        match (p.progress, &p.stage) {
                            (_, Stage::WaitingForDisk) => {
                                ui.label(format!("Waiting for disk… {}", p.name));
                                ui.weak("Another large file is being read from this hard drive.");
                            }
                            (Some((done, total)), _) if total > 8 * 1024 * 1024 => {
                                ui.label(format!("Reading {}…", p.name));
                                ui.add(
                                    egui::ProgressBar::new(done as f32 / total as f32)
                                        .desired_width(320.0)
                                        .text(format!(
                                            "{} of {}",
                                            short_size(done),
                                            short_size(total)
                                        )),
                                );
                            }
                            (_, Stage::Cancelled) => {
                                ui.label("Loading of this photo was cancelled.");
                                retry = ui.button("Load").clicked();
                            }
                            _ => {
                                ui.label("Loading preview…");
                            }
                        }
                    });
                }
                Slot::Unavailable(why) => {
                    let failed = matches!(p.stage, Stage::Failed(_));
                    centered(ui, rect, |ui| {
                        ui.label(RichText::new(if failed { "⚠" } else { "🖼" }).size(48.0));
                        ui.label(
                            RichText::new(if failed {
                                "Could not open this photo"
                            } else {
                                "No preview available"
                            })
                            .heading(),
                        );
                        ui.add(egui::Label::new(RichText::new(why).weak()).wrap());
                        if !failed {
                            ui.weak("The metadata is still shown on the right.");
                        } else {
                            retry = ui.button("Try Again").clicked();
                        }
                    });
                }
            }
        }
        if retry {
            self.retry(idx);
        }
        if many {
            self.nav_arrows(ui, rect);
        }
        self.slideshow_badge(ui, rect);
    }

    /// Large previous/next buttons over the preview edges.
    fn nav_arrows(&mut self, ui: &mut Ui, rect: egui::Rect) {
        let hovered = ui.rect_contains_pointer(rect);
        if !hovered {
            return;
        }
        let size = Vec2::new(44.0, 64.0);
        let left =
            egui::Rect::from_center_size(egui::pos2(rect.left() + 32.0, rect.center().y), size);
        let right =
            egui::Rect::from_center_size(egui::pos2(rect.right() - 32.0, rect.center().y), size);
        let arrow = |t: &str| {
            egui::Button::new(RichText::new(t).size(28.0))
                .fill(Color32::from_black_alpha(110))
                .corner_radius(8.0)
        };
        if ui
            .put(left, arrow("⏴"))
            .on_hover_text("Previous photo (←)")
            .clicked()
        {
            self.step(-1);
        }
        if ui
            .put(right, arrow("⏵"))
            .on_hover_text("Next photo (→)")
            .clicked()
        {
            self.step(1);
        }
    }

    fn welcome(&mut self, ui: &mut Ui) {
        let rect = ui.available_rect_before_wrap();
        if let Some(s) = &self.scanning {
            let label = format!(
                "Scanning {}…",
                s.current.as_ref().and_then(|d| d.file_name()).map_or_else(
                    || s.label.clone(),
                    |n| sanitize(&n.to_string_lossy()).into_owned()
                )
            );
            let found = format!("{} photo(s) found so far", s.found);
            let mut cancel = false;
            centered(ui, rect, |ui| {
                ui.add(egui::Spinner::new().size(36.0));
                ui.label(RichText::new(label).heading());
                ui.label(found);
                cancel = ui.button("Cancel").clicked();
            });
            if cancel {
                self.cancel_loading();
            }
            return;
        }
        let mut open = false;
        let mut folder = false;
        let mut open_item = None;
        let mut remove_item = None;
        // Newest first, folders and photos together.
        let mut recent: Vec<&RecentItem> = self
            .recent_folders
            .iter()
            .chain(&self.recent_photos)
            .collect();
        recent.sort_by_key(|r| std::cmp::Reverse(r.opened));
        recent.truncate(8);
        let lift = 90.0
            + if recent.is_empty() {
                0.0
            } else {
                30.0 + 11.0 * recent.len() as f32
            };
        centered_lifted(ui, rect, lift, |ui| {
            ui.label(RichText::new("SnapInfo").size(34.0).strong());
            ui.label("See the preview and EXIF details of your photos.");
            ui.add_space(16.0);
            let row = Vec2::new(ui.available_width(), 32.0);
            let mid = egui::Layout::left_to_right(Align::Center).with_main_align(Align::Center);
            ui.allocate_ui_with_layout(row, mid, |ui| {
                open = ui
                    .add(egui::Button::new(
                        RichText::new("🖼 Open Photos…").size(16.0),
                    ))
                    .on_hover_text("Ctrl+O")
                    .clicked();
                folder = ui
                    .add(egui::Button::new(
                        RichText::new("🗁 Open Folder…").size(16.0),
                    ))
                    .on_hover_text("Ctrl+Shift+O")
                    .clicked();
            });
            ui.checkbox(&mut self.settings.include_subfolders, "Include subfolders")
                .on_hover_text("When opening a folder, also open photos in its subfolders");
            ui.add_space(10.0);
            ui.weak("…or drag photos or folders into this window.");
            ui.add_space(18.0);
            ui.weak("JPEG · PNG · TIFF · WebP · HEIF · RAW (CR2, CR3, NEF, ARW, DNG, RAF, ORF, RW2, PEF…)");
            if !recent.is_empty() {
                ui.add_space(22.0);
                ui.label(RichText::new("Recent").strong());
                ui.add_space(2.0);
                for item in &recent {
                    let resp = recent_button(ui, item, true);
                    if resp.clicked() {
                        open_item = Some((*item).clone());
                    }
                    resp.context_menu(|ui| {
                        if ui.button("Open").clicked() {
                            open_item = Some((*item).clone());
                        }
                        let (label, tip) = match item.kind {
                            RecentKind::Folder => (
                                "Remove Folder from Library",
                                "SnapInfo forgets this folder and its photos. Nothing on disk changes.",
                            ),
                            RecentKind::Photo => (
                                "Remove from Library",
                                "SnapInfo forgets this photo. The file on disk is not changed.",
                            ),
                        };
                        if ui.button(label).on_hover_text(tip).clicked() {
                            remove_item = Some((*item).clone());
                        }
                    });
                }
                ui.weak("Right-click an item to remove it.");
            }
        });
        if let Some(item) = open_item {
            self.open_recent(&item);
        }
        if let Some(item) = remove_item {
            match item.kind {
                RecentKind::Folder => self.library_cmd(Op::RemoveFolder(item.path)),
                RecentKind::Photo => self.remove_from_library(vec![item.path]),
            }
        }
        if open {
            self.open_dialog(false);
        }
        if folder {
            self.open_dialog(true);
        }
    }

    fn metadata_panel(&mut self, ui: &mut Ui) {
        let idx = self.current;
        let Some(p) = self.photos.get(idx) else {
            return;
        };
        ui.add_space(6.0);
        ui.add(egui::Label::new(RichText::new(&p.name).heading()).truncate())
            .on_hover_text(display_path(&p.path));

        let Some(md) = &p.metadata else {
            let desc = p.stage.describe();
            let failed = matches!(p.stage, Stage::Failed(_));
            let cancelled = p.stage == Stage::Cancelled;
            let mut retry = false;
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                if failed {
                    ui.colored_label(ui.visuals().warn_fg_color, "⚠ Could not read metadata");
                    ui.add(egui::Label::new(desc).wrap());
                    retry = ui.button("Try Again").clicked();
                } else if cancelled {
                    ui.label("Loading was cancelled.");
                    retry = ui.button("Load").clicked();
                } else {
                    ui.add(egui::Spinner::new());
                    ui.label(desc);
                }
            });
            if retry {
                self.retry(idx);
            }
            return;
        };

        // At-a-glance summary: camera, lens, exposure triangle.
        let camera = camera_line(md);
        let lens = first_value(md, &["LensModel", "LensID", "Lens", "LensType"]);
        let exposure = exposure_line(md);
        if let Some(c) = camera {
            ui.label(RichText::new(format!("📷 {c}")).strong());
        }
        if let Some(l) = lens {
            ui.label(format!("◎ {l}"));
        }
        if let Some(e) = exposure {
            ui.label(RichText::new(e).monospace());
        }
        ui.add_space(4.0);
        ui.separator();

        // Group tabs with counts.
        let mut tab = self.settings.tab;
        ui.horizontal_wrapped(|ui| {
            for &t in TABS {
                let n = tab_count(md, t);
                if n == 0 && t != Tab::CameraLens && t != tab {
                    continue;
                }
                ui.selectable_value(&mut tab, t, format!("{} ({n})", t.label()))
                    .on_hover_text(tab_help(t));
            }
        });
        self.settings.tab = tab;

        // Filter. The clear button is laid out first so the text box takes
        // exactly the remaining width (otherwise the panel creeps wider).
        let row = Vec2::new(ui.available_width(), ui.spacing().interact_size.y);
        ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add_enabled(!self.filter.is_empty(), egui::Button::new("✖"))
                .on_hover_text("Clear filter (Esc)")
                .clicked()
            {
                self.filter.clear();
            }
            let id = Id::unique("tag-filter");
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.filter)
                    .id(id)
                    .hint_text("🔍 Filter all tags (Ctrl+F)")
                    .desired_width(ui.available_width()),
            );
            if std::mem::take(&mut self.focus_filter) {
                resp.request_focus();
            }
            if resp.has_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
                self.filter.clear();
            }
        });
        ui.separator();

        let filter = self.filter.trim().to_lowercase();
        let entries: Vec<&Entry> = if !filter.is_empty() {
            md.entries
                .iter()
                .filter(|e| {
                    e.label.to_lowercase().contains(&filter)
                        || e.name.to_lowercase().contains(&filter)
                        || e.value.to_lowercase().contains(&filter)
                })
                .collect()
        } else {
            match tab {
                Tab::CameraLens => md
                    .group(Group::Camera)
                    .chain(md.group(Group::Lens))
                    .collect(),
                Tab::Group(g) => md.group(g).collect(),
                Tab::All => md.entries.iter().collect(),
            }
        };
        let show_groups = !filter.is_empty() || matches!(tab, Tab::All | Tab::CameraLens);
        let mut copied = None;
        let mut copy_all = false;
        let mut copy_every: Option<copy::CopyAs> = None;
        let mut export = false;

        ui.weak(format!("Read with {}", md.engine)).on_hover_text(
            "The library that produced this metadata. Change it in the Metadata menu.",
        );
        ui.horizontal(|ui| {
            ui.weak(format!("{} tag(s)", entries.len()));
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                export = ui
                    .small_button("Export JSON…")
                    .on_hover_text("Save all metadata of this photo as JSON (Ctrl+E)")
                    .clicked();
                ui.menu_button("📋 Copy", |ui| {
                    copy_all = ui
                        .button(format!("Shown Tags ({})", entries.len()))
                        .on_hover_text("Copy the tags listed below as text")
                        .clicked();
                    if ui
                        .add(egui::Button::new("All Metadata").shortcut_text("Ctrl+Shift+C"))
                        .on_hover_text("Copy every tag of this photo, grouped like the panel")
                        .clicked()
                    {
                        copy_every = Some(copy::CopyAs::Text);
                    }
                    if ui
                        .button("All as JSON")
                        .on_hover_text("Copy every tag of this photo as JSON")
                        .clicked()
                    {
                        copy_every = Some(copy::CopyAs::Json);
                    }
                })
                .response
                .on_hover_text("Copy metadata to the clipboard");
            });
        });

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if entries.is_empty() {
                    ui.add_space(12.0);
                    ui.weak(if filter.is_empty() {
                        match tab {
                            Tab::CameraLens => {
                                "This photo has no camera or lens information. \
                                 Editing software often removes it."
                            }
                            _ => "No tags in this group.",
                        }
                    } else {
                        "No tags match the filter."
                    });
                }
                let mut last_group = None;
                egui::Grid::new("tags")
                    .num_columns(2)
                    .striped(true)
                    .spacing([12.0, 6.0])
                    .min_col_width(150.0)
                    .show(ui, |ui| {
                        for e in &entries {
                            if show_groups && last_group != Some(e.group) {
                                last_group = Some(e.group);
                                ui.label(RichText::new(e.group.label()).strong());
                                ui.end_row();
                            }
                            let mut tip = format!("Tag: {}\nSource: {}", e.name, e.source);
                            if let Some(raw) = &e.raw {
                                tip.push_str(&format!("\nRaw value: {raw}"));
                            }
                            ui.add(egui::Label::new(RichText::new(&e.label).weak()).wrap())
                                .on_hover_text(tip);
                            let v = ui
                                .add(egui::Label::new(&e.value).wrap().sense(Sense::click()))
                                .on_hover_text("Click to copy, right-click for more");
                            if v.clicked() {
                                copied = Some((e.label.clone(), e.value.clone()));
                            }
                            v.context_menu(|ui| {
                                if ui.button("Copy Value").clicked() {
                                    copied = Some((e.label.clone(), e.value.clone()));
                                }
                                if ui.button("Copy Name and Value").clicked() {
                                    copied = Some((
                                        e.label.clone(),
                                        format!("{}: {}", e.label, e.value),
                                    ));
                                }
                            });
                            ui.end_row();
                        }
                    });
                if !md.warnings.is_empty() {
                    ui.add_space(10.0);
                    egui::CollapsingHeader::new(format!("⚠ {} note(s)", md.warnings.len()))
                        .default_open(false)
                        .show(ui, |ui| {
                            for w in &md.warnings {
                                ui.add(egui::Label::new(w).wrap());
                            }
                        });
                }
            });

        let ctx = ui.ctx().clone();
        if copy_all {
            let text: String = entries
                .iter()
                .map(|e| format!("{}: {}\n", e.label, e.value))
                .collect();
            ctx.copy_text(text);
            self.info(format!("Copied {} tag(s) to the clipboard.", entries.len()));
        }
        if let Some((label, value)) = copied {
            ctx.copy_text(value);
            self.info(format!("Copied \"{label}\" to the clipboard."));
        }
        if let Some(how) = copy_every {
            self.copy_metadata(&ctx, self.current, how);
        }
        if export {
            self.export_json();
        }
    }

    fn debug_screenshot(&mut self, ctx: &Context) {
        let Some((path, started, requested)) = &mut self.screenshot else {
            return;
        };
        let settled = started.elapsed() > Duration::from_secs(2)
            && self.scanning.is_none()
            && !self
                .photos
                .iter()
                .any(|p| p.stage.pending() || matches!(p.preview, Slot::Loading))
            && !self.lib.busy();
        if !*requested && (settled || started.elapsed() > Duration::from_secs(30)) {
            *requested = true;
            let path = path.clone();
            let ctx2 = ctx.clone();
            let cb = egui::ScreenshotCallback::new(move |img| {
                let [w, h] = img.resolution();
                let rgba: Vec<u8> = img.pixels().iter().flat_map(|c| c.to_array()).collect();
                if let Some(buf) = image::RgbaImage::from_raw(w as u32, h as u32, rgba) {
                    let _ = buf.save(&path);
                }
                ctx2.send_viewport_cmd(egui::ViewportCommand::Close);
                ctx2.request_repaint();
            });
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(cb));
        }
        ctx.request_repaint_after(Duration::from_millis(200));
    }

    fn drop_overlay(&self, ctx: &Context) {
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if !hovering {
            return;
        }
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            Id::unique("drop-overlay"),
        ));
        let rect = ctx.content_rect();
        painter.rect_filled(rect, 0.0, Color32::from_black_alpha(170));
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            "Drop photos or folders to open them",
            FontId::proportional(26.0),
            Color32::WHITE,
        );
    }

    fn modals(&mut self, ctx: &Context) {
        let mut close = false;
        match self.modal {
            Modal::None | Modal::ExifToolSetup | Modal::ClearHistory => {}
            Modal::Help => {
                let r = egui::Modal::new(Id::unique("help")).show(ctx, |ui| {
                    ui.heading("Keyboard shortcuts");
                    ui.add_space(6.0);
                    egui::Grid::new("keys").striped(true).show(ui, |ui| {
                        for (k, what) in [
                            ("Ctrl+O", "Open photos"),
                            ("Ctrl+Shift+O", "Open a folder"),
                            ("← / →", "Previous / next photo"),
                            ("Home / End", "First / last photo"),
                            ("Space", "Play / pause slideshow"),
                            ("F11", "Fullscreen"),
                            ("Esc", "Leave fullscreen, stop slideshow or cancel loading"),
                            ("Ctrl+L", "Switch between viewer and library"),
                            ("F5", "Refresh the library"),
                            ("Enter / Delete", "Library: open / remove selected photos"),
                            ("Ctrl+F", "Filter tags"),
                            ("Ctrl+Shift+C", "Copy all metadata"),
                            ("Ctrl+E", "Export metadata as JSON"),
                            ("Ctrl+W", "Close photo"),
                            ("Ctrl+Q", "Quit"),
                            ("F1", "This help"),
                        ] {
                            ui.label(RichText::new(k).monospace().strong());
                            ui.label(what);
                            ui.end_row();
                        }
                    });
                    ui.add_space(6.0);
                    ui.weak("Tip: click any value to copy it. Hover a tag name for details.");
                    ui.add_space(6.0);
                    close = ui.button("Close").clicked();
                });
                close |= r.should_close();
            }
            Modal::About => {
                let et = self.exiftool_available;
                let r = egui::Modal::new(Id::unique("about")).show(ctx, |ui| {
                    ui.heading(format!("SnapInfo {}", env!("CARGO_PKG_VERSION")));
                    ui.label("A simple, fast and secure photo metadata viewer for Linux.");
                    ui.add_space(6.0);
                    ui.label(format!(
                        "Built-in engine: {}",
                        metadata::native_engine_name()
                    ));
                    ui.label(match exiftool::find() {
                        Some(i) if et => format!("ExifTool: {} ({})", i.version, i.kind.label()),
                        _ => "ExifTool: not set up (optional)".into(),
                    });
                    ui.label("SnapInfo never modifies your photos and never uses the network.");
                    ui.hyperlink_to("Project page", env!("CARGO_PKG_REPOSITORY"));
                    ui.weak("MIT License © 2026 Akrogoniaios Technologies Corp.");
                    ui.add_space(6.0);
                    close = ui.button("Close").clicked();
                });
                close |= r.should_close();
            }
        }
        if matches!(self.modal, Modal::ExifToolSetup) {
            close |= self.setup_modal(ctx);
        }
        if matches!(self.modal, Modal::ClearHistory) {
            close |= self.clear_modal(ctx);
        }
        if close {
            self.modal = Modal::None;
        }
    }

    /// Items of File ▸ Open Recent.
    fn recent_menu(&mut self, ui: &mut Ui) {
        ui.set_min_width(260.0);
        if self.recent_folders.is_empty() && self.recent_photos.is_empty() {
            ui.weak(if self.settings.remember_photos {
                "Nothing opened yet"
            } else {
                "Recording is off (File ▸ Remember Opened Photos)"
            });
            return;
        }
        let mut open = None;
        for (title, items) in [
            ("Folders", &self.recent_folders),
            ("Photos", &self.recent_photos),
        ] {
            if items.is_empty() {
                continue;
            }
            ui.weak(title);
            for item in items {
                if recent_button(ui, item, false).clicked() {
                    open = Some(item.clone());
                }
            }
            ui.separator();
        }
        if ui.button("Clear Recent List").clicked() {
            self.library_cmd(Op::Clear(library::Clear {
                recent: true,
                ..Default::default()
            }));
        }
        if let Some(item) = open {
            self.open_recent(&item);
        }
    }

    /// "Clear History & Library" dialog. Returns true to close it.
    fn clear_modal(&mut self, ctx: &Context) -> bool {
        let mut close = false;
        let mut apply = false;
        let d = &mut self.clear_dialog;
        let r = egui::Modal::new(Id::unique("clear-history")).show(ctx, |ui| {
            ui.set_max_width(460.0);
            ui.heading("Clear History & Library");
            ui.label("Choose what SnapInfo should forget. Your photo files are never changed or deleted.");
            ui.add_space(8.0);
            let stats = d.stats;
            let count = |f: &dyn Fn(&(library::Stats, u64, u64)) -> String| {
                stats.as_ref().map_or_else(|| "Counting…".to_owned(), f)
            };
            let option = |ui: &mut Ui, on: &mut bool, title: &str, detail: String| {
                ui.checkbox(on, RichText::new(title).strong());
                ui.indent(title, |ui| ui.weak(detail));
                ui.add_space(4.0);
            };
            option(
                ui,
                &mut d.recent,
                "Recent list",
                count(&|(s, _, _)| format!("{} opened recently", count_of(s.recent, "item"))),
            );
            option(
                ui,
                &mut d.library,
                "Photo library",
                count(&|(s, _, _)| {
                    format!(
                        "{} from {}, with their camera, lens, date and exposure details",
                        count_of(s.photos, "photo"),
                        count_of(s.folders, "folder")
                    )
                }),
            );
            option(
                ui,
                &mut d.thumbnails,
                "Cached thumbnails",
                count(&|(_, files, bytes)| {
                    format!("{} using {}", count_of(*files, "thumbnail"), short_size(*bytes))
                }),
            );
            option(
                ui,
                &mut d.settings,
                "Settings",
                "Engine, layout, slideshow and other preferences return to their defaults".into(),
            );
            ui.add_space(4.0);
            let any = d.recent || d.library || d.thumbnails || d.settings;
            ui.label(RichText::new("This can't be undone.").color(ui.visuals().warn_fg_color));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let cancel = ui.button("Cancel");
                if std::mem::take(&mut d.focus_cancel) {
                    cancel.request_focus();
                }
                close = cancel.clicked();
                apply = ui
                    .add_enabled(any, egui::Button::new("Clear Selected"))
                    .on_disabled_hover_text("Tick at least one item to clear")
                    .clicked();
            });
        });
        if apply {
            self.apply_clear(ctx);
            return true;
        }
        close || r.should_close()
    }

    /// Dialog offering to download ExifTool. Returns true to close it.
    fn setup_modal(&mut self, ctx: &Context) -> bool {
        let mut close = false;
        let mut start = false;
        let mut cancel = false;
        let perl = exiftool::system_perl().is_some();
        let dir = exiftool::download_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| "your data folder".into());
        let r = egui::Modal::new(Id::unique("exiftool-setup")).show(ctx, |ui| {
            ui.set_max_width(520.0);
            ui.heading("Use ExifTool for maker notes");
            ui.add_space(4.0);
            ui.label(
                "ExifTool decodes manufacturer-specific details such as lens IDs, shutter \
                 count and focus points. It is not available on this computer yet.",
            );
            ui.add_space(8.0);
            match &self.setup {
                Setup::Intro if !perl => {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        "⚠ ExifTool needs Perl, which was not found on this system.",
                    );
                    ui.label("Install Perl, then try again:");
                    for cmd in [
                        "sudo apt install perl        # Debian, Ubuntu, Pop!_OS, Mint",
                        "sudo dnf install perl        # Fedora, RHEL",
                        "sudo zypper install perl     # openSUSE",
                    ] {
                        ui.label(RichText::new(cmd).monospace());
                    }
                    ui.weak(
                        "Tip: the SnapInfo .deb, .rpm and AppImage packages from the Releases \
                         page already include ExifTool and Perl.",
                    );
                    ui.add_space(8.0);
                    close = ui.button("Close").clicked();
                }
                Setup::Intro => {
                    ui.label(format!(
                        "SnapInfo can download ExifTool {} (about 9 MB) from \
                         github.com/exiftool/exiftool, check it against a built-in SHA-256 \
                         fingerprint, and install it for your user only in:",
                        crate::install::VERSION
                    ));
                    ui.label(RichText::new(&dir).monospace());
                    ui.weak("This is the only time SnapInfo connects to the internet.");
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        start = ui.button("Download and Install").clicked();
                        close = ui.button("Not Now").clicked();
                    });
                }
                Setup::Downloading { done, total } => {
                    let (frac, text) = match total {
                        Some(t) if *t > 0 => (
                            *done as f32 / *t as f32,
                            format!("{} of {}", short_size(*done), short_size(*t)),
                        ),
                        _ => (0.0, format!("{} downloaded", short_size(*done))),
                    };
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new());
                        ui.label("Downloading and verifying ExifTool…");
                    });
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .text(text)
                            .animate(true)
                            .desired_width(480.0),
                    );
                    ui.add_space(8.0);
                    cancel = ui.button("Cancel").clicked();
                }
                Setup::Failed(err) => {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        "⚠ ExifTool could not be installed",
                    );
                    ui.add(egui::Label::new(err.as_str()).wrap());
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        start = ui.button("Try Again").clicked();
                        close = ui.button("Close").clicked();
                    });
                }
            }
        });
        let downloading = matches!(self.setup, Setup::Downloading { .. });
        if start {
            self.download_cancel = Default::default();
            self.setup = Setup::Downloading {
                done: 0,
                total: None,
            };
            self.loader.download_exiftool(self.download_cancel.clone());
        }
        if cancel || (downloading && r.should_close()) {
            self.download_cancel
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.setup = Setup::Intro;
            self.info("ExifTool download cancelled. The built-in engine is still in use.");
            return true;
        }
        close || (!downloading && r.should_close())
    }
}

// ---------------------------------------------------------------------------
// Helpers

/// A recent-list entry: icon and name, dimmed with "(missing)" when gone;
/// the tooltip shows the full path and when it was opened.
fn recent_button(ui: &mut Ui, item: &RecentItem, flat: bool) -> egui::Response {
    let icon = match item.kind {
        RecentKind::Folder => "🗁",
        RecentKind::Photo => "🖼",
    };
    let name = item.path.file_name().map_or_else(
        || display_path(&item.path),
        |n| sanitize(&n.to_string_lossy()).into_owned(),
    );
    let mut text = RichText::new(if item.exists {
        format!("{icon} {name}")
    } else {
        format!("{icon} {name} (missing)")
    });
    if !item.exists {
        text = text.weak();
    }
    let hover = format!(
        "{}\nOpened {}{}",
        display_path(&item.path),
        when(item.opened, library::now()),
        if item.exists {
            ""
        } else {
            "\nNot found: it may have been moved, renamed or deleted."
        }
    );
    ui.add(egui::Button::new(text).frame(!flat))
        .on_hover_text(hover)
}

/// "just now", "5 minutes ago", "yesterday", "3 days ago" or "on 2024-03-01".
fn when(then: i64, now: i64) -> String {
    let secs = (now - then).max(0);
    let plural = |n: i64, unit: &str| format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" });
    match secs {
        0..60 => "just now".into(),
        60..3600 => plural(secs / 60, "minute"),
        3600..86_400 => plural(secs / 3600, "hour"),
        86_400..172_800 => "yesterday".into(),
        172_800..604_800 => plural(secs / 86_400, "day"),
        _ => {
            // Civil date from days since 1970-01-01 (UTC).
            let z = then.div_euclid(86_400) + 719_468;
            let era = z.div_euclid(146_097);
            let doe = z - era * 146_097;
            let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = doy - (153 * mp + 2) / 5 + 1;
            let m = if mp < 10 { mp + 3 } else { mp - 9 };
            let y = yoe + era * 400 + i64::from(m <= 2);
            format!("on {y:04}-{m:02}-{d:02}")
        }
    }
}

/// See [`SnapInfoApp::preview_window`]: photos `n`, current `current`.
fn preview_window(current: usize, n: usize, direction: isize) -> Vec<usize> {
    if n == 0 {
        return Vec::new();
    }
    let at = |offset: isize| (current as isize + offset).rem_euclid(n as isize) as usize;
    let dir = if direction < 0 { -1 } else { 1 };
    let mut out = vec![current.min(n - 1)];
    let offsets = (1..=PREPARE_AHEAD as isize)
        .map(|k| k * dir)
        .chain((1..=KEEP_BEHIND as isize).map(|k| -k * dir));
    for i in offsets.map(at) {
        if !out.contains(&i) {
            out.push(i);
        }
    }
    out
}

fn centered(ui: &mut Ui, rect: egui::Rect, add: impl FnOnce(&mut Ui)) {
    centered_lifted(ui, rect, 90.0, add);
}

/// Like [`centered`], for content about `2 * lift` pixels tall.
fn centered_lifted(ui: &mut Ui, rect: egui::Rect, lift: f32, add: impl FnOnce(&mut Ui)) {
    let width = rect.width().min(460.0);
    let inner = egui::Rect::from_center_size(rect.center(), Vec2::new(width, rect.height()));
    ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
        ui.with_layout(egui::Layout::top_down(Align::Center), |ui| {
            ui.add_space((rect.height() / 2.0 - lift).max(8.0));
            add(ui);
        });
    });
}

/// Scale `size` to fit inside `bounds`, keeping its aspect ratio.
fn fit(size: Vec2, bounds: Vec2) -> Vec2 {
    if size.x <= 0.0 || size.y <= 0.0 {
        return Vec2::ZERO;
    }
    let s = (bounds.x / size.x).min(bounds.y / size.y);
    size * s
}

/// "1 photo", "9 photos", "1,240 photos".
/// A path for display in the window: safe to show, with the home folder
/// written as `~` like file managers do (shorter, and screenshots do not
/// show the user name).
fn display_path(path: &Path) -> String {
    static HOME: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(crate::paths::home);
    tilde(path, home.as_deref())
}

fn tilde(path: &Path, home: Option<&Path>) -> String {
    let shown = match home.and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    };
    sanitize(&shown).into_owned()
}

fn count_of(n: u64, noun: &str) -> String {
    let digits = n.to_string();
    let mut grouped = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(c);
    }
    format!("{grouped} {noun}{}", if n == 1 { "" } else { "s" })
}

fn short_size(bytes: u64) -> String {
    const MB: f64 = 1_000_000.0;
    if bytes >= 1_000_000 {
        format!("{:.0} MB", bytes as f64 / MB)
    } else {
        format!("{:.0} KB", bytes as f64 / 1000.0)
    }
}

fn first_value<'a>(md: &'a Metadata, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .find_map(|n| md.value(n))
        .filter(|v| !v.trim().is_empty())
}

fn camera_line(md: &Metadata) -> Option<String> {
    let make = md.value("Make").unwrap_or("").trim();
    let model = md.value("Model").unwrap_or("").trim();
    match (make.is_empty(), model.is_empty()) {
        (true, true) => None,
        (false, true) => Some(make.to_owned()),
        (true, false) => Some(model.to_owned()),
        // Avoid "Canon Canon EOS R5".
        (false, false) if model.to_lowercase().starts_with(&make.to_lowercase()) => {
            Some(model.to_owned())
        }
        (false, false) => Some(format!("{make} {model}")),
    }
}

fn exposure_line(md: &Metadata) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(t) = first_value(md, &["ExposureTime"]) {
        parts.push(if t.ends_with('s') {
            t.to_owned()
        } else {
            format!("{t} s")
        });
    }
    if let Some(f) = first_value(md, &["FNumber"]) {
        parts.push(if f.starts_with('f') {
            f.to_owned()
        } else {
            format!("f/{f}")
        });
    }
    if let Some(iso) = first_value(md, &["PhotographicSensitivity", "ISO"]) {
        parts.push(format!("ISO {iso}"));
    }
    if let Some(fl) = first_value(md, &["FocalLength"]) {
        parts.push(fl.to_owned());
    }
    (!parts.is_empty()).then(|| parts.join("  ·  "))
}

fn tab_count(md: &Metadata, t: Tab) -> usize {
    match t {
        Tab::CameraLens => md.count(Group::Camera) + md.count(Group::Lens),
        Tab::Group(g) => md.count(g),
        Tab::All => md.entries.len(),
    }
}

fn tab_help(t: Tab) -> &'static str {
    match t {
        Tab::CameraLens => "Camera body and lens used for this photo",
        Tab::Group(Group::Exposure) => "Shutter speed, aperture, ISO, flash and other settings",
        Tab::Group(Group::DateTime) => "When the photo was taken and edited",
        Tab::Group(Group::Image) => "Dimensions, orientation, color space and format details",
        Tab::Group(Group::Gps) => "Location where the photo was taken",
        Tab::Group(Group::Description) => "Title, artist, copyright and comments",
        Tab::Group(Group::MakerNotes) => "Manufacturer-specific data (best with ExifTool)",
        Tab::Group(Group::Thumbnail) => "The small preview image stored in the file",
        Tab::Group(Group::File) => "File name, size and type",
        Tab::Group(_) => "Other tags",
        Tab::All => "Every tag in the file",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::FileFormat;

    fn md(pairs: &[(&str, &str)]) -> Metadata {
        Metadata {
            format: FileFormat::Jpeg,
            backend: Backend::Native,
            engine: "test".into(),
            entries: pairs
                .iter()
                .map(|(n, v)| Entry::new(Group::Other, n, n, (*v).into(), "test"))
                .collect(),
            warnings: vec![],
        }
    }

    #[test]
    fn counts_read_naturally() {
        assert_eq!(count_of(1, "folder"), "1 folder");
        assert_eq!(count_of(0, "photo"), "0 photos");
        assert_eq!(count_of(1240, "photo"), "1,240 photos");
        assert_eq!(count_of(1_000_000, "item"), "1,000,000 items");
    }

    #[test]
    fn relative_times() {
        let now = 1_800_000_000;
        assert_eq!(when(now - 5, now), "just now");
        assert_eq!(when(now - 60, now), "1 minute ago");
        assert_eq!(when(now - 7200, now), "2 hours ago");
        assert_eq!(when(now - 90_000, now), "yesterday");
        assert_eq!(when(now - 3 * 86_400, now), "3 days ago");
        assert_eq!(when(1_709_251_200, now), "on 2024-03-01");
        assert_eq!(when(now + 50, now), "just now");
    }

    #[test]
    fn summary_lines() {
        let m = md(&[
            ("Make", "Canon"),
            ("Model", "Canon EOS R5"),
            ("ExposureTime", "1/250 s"),
            ("FNumber", "f/2.8"),
            ("PhotographicSensitivity", "400"),
            ("FocalLength", "50 mm"),
        ]);
        assert_eq!(camera_line(&m).as_deref(), Some("Canon EOS R5"));
        assert_eq!(
            exposure_line(&m).as_deref(),
            Some("1/250 s  ·  f/2.8  ·  ISO 400  ·  50 mm")
        );
        // ExifTool style values.
        let m = md(&[
            ("Make", "FUJIFILM"),
            ("Model", "GFX100S"),
            ("ExposureTime", "1/160"),
            ("FNumber", "8.0"),
            ("ISO", "100"),
        ]);
        assert_eq!(camera_line(&m).as_deref(), Some("FUJIFILM GFX100S"));
        assert_eq!(
            exposure_line(&m).as_deref(),
            Some("1/160 s  ·  f/8.0  ·  ISO 100")
        );
        assert_eq!(camera_line(&md(&[])), None);
    }

    #[test]
    fn home_folder_is_shown_as_tilde() {
        let home = Some(Path::new("/home/alex"));
        assert_eq!(
            tilde(Path::new("/home/alex/Pictures/a.jpg"), home),
            "~/Pictures/a.jpg"
        );
        assert_eq!(tilde(Path::new("/home/alex"), home), "~");
        assert_eq!(
            tilde(Path::new("/home/alexandra/x"), home),
            "/home/alexandra/x"
        );
        assert_eq!(
            tilde(Path::new("/media/disk/b.raf"), home),
            "/media/disk/b.raf"
        );
        assert_eq!(
            tilde(Path::new("/media/a\u{202E}b"), None),
            "/media/a\u{FFFD}b"
        );
    }

    #[test]
    fn previews_are_prepared_ahead_in_viewing_direction() {
        assert_eq!(preview_window(3, 20, 1), [3, 4, 5, 6, 7, 8, 2, 1]);
        assert_eq!(preview_window(3, 20, -1), [3, 2, 1, 0, 19, 18, 4, 5]);
        // The last photo prepares the first ones (the slideshow wraps).
        assert_eq!(preview_window(9, 10, 1), [9, 0, 1, 2, 3, 4, 8, 7]);
        // Small sets: each photo once.
        assert_eq!(preview_window(0, 3, 1), [0, 1, 2]);
        assert_eq!(preview_window(0, 1, 1), [0]);
        assert!(preview_window(0, 0, 1).is_empty());
    }

    #[test]
    fn fit_keeps_aspect() {
        assert_eq!(
            fit(Vec2::new(400.0, 200.0), Vec2::new(100.0, 100.0)),
            Vec2::new(100.0, 50.0)
        );
        assert_eq!(fit(Vec2::ZERO, Vec2::new(1.0, 1.0)), Vec2::ZERO);
    }
}
