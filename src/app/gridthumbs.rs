//! Thumbnails for the library grid.
//!
//! A small worker pool, separate from the viewer's loader so browsing the
//! library never delays the photo being viewed. Requests are served newest
//! first (the cells on screen now), and the queue is capped so scrolling
//! through thousands of photos doesn't build up stale work.

use super::loader::Event;
use crate::format::FileFormat;
use crate::library::thumbs::{CACHE_THUMB_SIZE, ThumbCache};
use crate::limits::MAX_FILE_SIZE;
use crate::preview::{self, Outcome};
use eframe::egui::{self, ColorImage};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};

/// Requests kept; older ones are dropped (they have scrolled away).
const MAX_QUEUE: usize = 256;
const WORKERS: usize = 2;

/// A grid photo to make a thumbnail for: path, size, mtime.
pub type Request = (PathBuf, u64, i64);

#[derive(Default)]
struct State {
    queue: Vec<Request>,
    cache: Option<Arc<ThumbCache>>,
}

pub struct GridThumbs {
    shared: Arc<(Mutex<State>, Condvar)>,
}

impl GridThumbs {
    pub fn new(tx: Sender<Event>, ctx: egui::Context) -> GridThumbs {
        let shared: Arc<(Mutex<State>, Condvar)> = Arc::default();
        for i in 0..WORKERS {
            let shared = shared.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            let _ = std::thread::Builder::new()
                .name(format!("snapinfo-grid-{i}"))
                .spawn(move || worker(&shared, &tx, &ctx));
        }
        GridThumbs { shared }
    }

    /// Use (or stop using) the on-disk cache.
    pub fn set_cache(&self, cache: Option<Arc<ThumbCache>>) {
        self.lock().cache = cache;
    }

    pub fn request(&self, req: Request) {
        let mut st = self.lock();
        if st.queue.len() >= MAX_QUEUE {
            st.queue.remove(0);
        }
        st.queue.push(req);
        self.shared.1.notify_one();
    }

    /// Drop queued requests (e.g. another folder was selected).
    pub fn clear(&self) {
        self.lock().queue.clear();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.shared.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn worker(shared: &(Mutex<State>, Condvar), tx: &Sender<Event>, ctx: &egui::Context) {
    loop {
        let (req, cache) = {
            let mut st = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(req) = st.queue.pop() {
                    break (req, st.cache.clone());
                }
                st = shared.1.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        };
        let image = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            make(&req, cache.as_deref())
        }))
        .ok()
        .flatten()
        .map(|img| {
            ColorImage::from_rgba_unmultiplied(
                [img.width() as usize, img.height() as usize],
                img.as_raw(),
            )
        });
        let _ = tx.send(Event::GridThumb { path: req.0, image });
        ctx.request_repaint();
    }
}

/// From the cache, or made from the photo (and then cached).
fn make((path, size, mtime): &Request, cache: Option<&ThumbCache>) -> Option<image::RgbaImage> {
    if let Some(img) = cache.and_then(|c| c.get(path, *size, *mtime)) {
        return Some(img);
    }
    let data = crate::source::read(
        path,
        MAX_FILE_SIZE,
        crate::io_gate::Priority::Background,
        &mut crate::source::quietly,
    )
    .ok()?;
    let format = FileFormat::detect(&data, path.extension().and_then(|e| e.to_str()));
    let Outcome::Ready(p) = preview::thumbnail(&data, format, CACHE_THUMB_SIZE) else {
        return None;
    };
    if let Some(c) = cache {
        // Keyed by the stamp the library knows; a changed file is re-indexed
        // by the next refresh and gets a new key then.
        let _ = c.put(path, *size, *mtime, &p.image);
    }
    let img = p.image;
    Some(if img.width().max(img.height()) > CACHE_THUMB_SIZE {
        image::DynamicImage::ImageRgba8(img)
            .thumbnail(CACHE_THUMB_SIZE, CACHE_THUMB_SIZE)
            .to_rgba8()
    } else {
        img
    })
}
