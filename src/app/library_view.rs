//! The library view: every photo SnapInfo has seen, by folder, as a
//! thumbnail grid. Opening a photo hands the grid's photos, in the grid's
//! order, to the viewer and slideshow.

use super::gridthumbs::GridThumbs;
use super::{SnapInfoApp, count_of, display_path, sanitize};
use crate::library::{self, FolderInfo, GridItem, Op, Sort};
use eframe::egui::{
    self, Color32, Context, FontId, Key, Modifiers, RichText, Sense, TextureHandle, TextureOptions,
    Ui, Vec2,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Grid textures kept in memory; those not drawn recently are freed above it.
const MAX_TEXTURES: usize = 500;
/// Smallest interval between automatic re-listings while indexing.
const RELIST_INTERVAL: Duration = Duration::from_millis(800);
const GAP: f32 = 8.0;
const LABEL_H: f32 = 18.0;

pub struct LibraryView {
    pub active: bool,
    /// Selected folder (path, recursive); `None` = all photos.
    folder: Option<(PathBuf, bool)>,
    folders: Vec<FolderInfo>,
    total: u64,
    items: Vec<GridItem>,
    /// The first listing has arrived.
    listed: bool,
    token: u64,
    dirty: bool,
    last_list: Instant,
    selected: HashSet<PathBuf>,
    cursor: Option<usize>,
    anchor: Option<usize>,
    columns: usize,
    scroll_to_cursor: bool,
    scroll: (f32, f32),
    textures: HashMap<PathBuf, (TextureHandle, u64)>,
    requested: HashSet<PathBuf>,
    no_thumb: HashSet<PathBuf>,
    frame: u64,
    /// Refresh in progress: (folders done, total, current folder, indexed).
    refresh: Option<(usize, usize, PathBuf, u64)>,
    refresh_cancel: Arc<AtomicBool>,
    thumbs: GridThumbs,
    pub filters: super::library_filters::FilterUi,
}

impl LibraryView {
    pub fn new(thumbs: GridThumbs) -> LibraryView {
        LibraryView {
            active: false,
            folder: None,
            folders: Vec::new(),
            total: 0,
            items: Vec::new(),
            listed: false,
            token: 0,
            dirty: false,
            last_list: Instant::now(),
            selected: HashSet::new(),
            cursor: None,
            anchor: None,
            columns: 1,
            scroll_to_cursor: false,
            scroll: (0.0, 0.0),
            textures: HashMap::new(),
            requested: HashSet::new(),
            no_thumb: HashSet::new(),
            frame: 0,
            refresh: None,
            refresh_cancel: Arc::default(),
            thumbs,
            filters: Default::default(),
        }
    }

    pub fn set_cache(&self, cache: Option<Arc<library::thumbs::ThumbCache>>) {
        self.thumbs.set_cache(cache);
    }

    /// A grid thumbnail arrived from the workers.
    pub fn thumb_ready(&mut self, ctx: &Context, path: PathBuf, image: Option<egui::ColorImage>) {
        self.requested.remove(&path);
        match image {
            Some(img) => {
                let tex = ctx.load_texture(
                    format!("grid-{}", path.display()),
                    img,
                    TextureOptions::LINEAR,
                );
                self.textures.insert(path, (tex, self.frame));
                self.evict();
            }
            None => {
                self.no_thumb.insert(path);
            }
        }
    }

    /// Free textures of cells that scrolled out of view long ago.
    fn evict(&mut self) {
        if self.textures.len() <= MAX_TEXTURES {
            return;
        }
        let mut by_age: Vec<(u64, PathBuf)> = self
            .textures
            .iter()
            .filter(|(_, (_, f))| *f + 2 < self.frame)
            .map(|(p, (_, f))| (*f, p.clone()))
            .collect();
        by_age.sort();
        for (_, p) in by_age
            .into_iter()
            .take(self.textures.len() - MAX_TEXTURES * 4 / 5)
        {
            self.textures.remove(&p);
        }
    }

    /// Refreshing, listing or loading visible thumbnails.
    pub fn busy(&self) -> bool {
        self.refresh.is_some()
            || (self.active && (!self.listed || self.dirty || !self.requested.is_empty()))
    }

    fn missing_count(&self) -> usize {
        self.items.iter().filter(|i| i.missing).count()
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        self.items
            .iter()
            .filter(|i| self.selected.contains(&i.path))
            .map(|i| i.path.clone())
            .collect()
    }
}

impl SnapInfoApp {
    /// Switch between the viewer and the library.
    pub(super) fn show_library(&mut self, on: bool) {
        self.lib.active = on;
        self.settings.library_active = on;
        if on {
            self.playing = false;
            self.list_library();
        }
    }

    /// Ask the library thread for the folder list and the grid contents.
    pub(super) fn list_library(&mut self) {
        self.lib.token += 1;
        self.lib.dirty = false;
        self.lib.last_list = Instant::now();
        self.library_cmd(Op::ListFolders);
        self.library_cmd(Op::ListPhotos {
            folder: self.lib.folder.clone(),
            filter: Box::new(self.settings.library_filter.clone()),
            sort: self.settings.library_sort,
            token: self.lib.token,
        });
    }

    /// Re-list when the library changed, at most every [`RELIST_INTERVAL`].
    pub(super) fn relist_if_needed(&mut self, ctx: &Context) {
        if self.lib.active && self.lib.dirty {
            if self.lib.last_list.elapsed() >= RELIST_INTERVAL {
                self.list_library();
            } else {
                ctx.request_repaint_after(RELIST_INTERVAL);
            }
        }
    }

    /// Check library folders in the background. `only`: just these folders;
    /// `index_new`: also read new and changed photos.
    pub(super) fn start_refresh(&mut self, only: Option<Vec<PathBuf>>, index_new: bool) {
        if !self.settings.remember_photos {
            return;
        }
        if only.is_none() {
            // A full refresh replaces any running one.
            self.lib.refresh_cancel.store(true, Ordering::Relaxed);
            self.lib.refresh = Some((0, 0, PathBuf::new(), 0));
        }
        let cancel = Arc::new(AtomicBool::new(false));
        if only.is_none() {
            self.lib.refresh_cancel = cancel.clone();
        }
        self.library_cmd(Op::Refresh {
            only,
            index_new,
            cancel,
        });
    }

    /// The filter changed: start from the top and list again.
    pub(super) fn lib_filter_changed(&mut self) {
        self.lib.selected.clear();
        self.lib.cursor = None;
        self.lib.anchor = None;
        self.lib.thumbs.clear();
        self.lib.requested.clear();
        self.list_library();
    }

    pub(super) fn lib_refreshing(&self) -> bool {
        self.lib.refresh.is_some()
    }

    pub(super) fn cancel_refresh(&mut self) {
        self.lib.refresh_cancel.store(true, Ordering::Relaxed);
    }

    /// Library replies about listings and refreshes; others return `Some`.
    pub(super) fn library_view_reply(&mut self, reply: library::Reply) -> Option<library::Reply> {
        use library::Reply;
        match reply {
            Reply::Folders { folders, total } => {
                for f in &folders {
                    self.cjk.ensure_for(&f.path.to_string_lossy());
                }
                self.lib.folders = folders;
                self.lib.total = total;
                // The selected folder was removed: show everything.
                if let Some((f, _)) = &self.lib.folder
                    && !self.lib.folders.iter().any(|x| &x.path == f)
                {
                    self.lib.folder = None;
                    self.list_library();
                }
            }
            Reply::Photos {
                token,
                items,
                facets,
            } => {
                if token == self.lib.token {
                    let names = items.iter().map(|i| i.path.to_string_lossy());
                    let models = facets.cameras.iter().chain(&facets.lenses);
                    for text in names.chain(models.map(|(m, _)| m.as_str().into())) {
                        self.cjk.ensure_for(&text);
                    }
                    self.lib.items = items;
                    self.lib.filters.facets = *facets;
                    self.lib.listed = true;
                    let paths: HashSet<&PathBuf> = self.lib.items.iter().map(|i| &i.path).collect();
                    self.lib.selected.retain(|p| paths.contains(p));
                    let n = self.lib.items.len();
                    self.lib.cursor = self.lib.cursor.filter(|&c| c < n);
                    self.lib.anchor = self.lib.anchor.filter(|&c| c < n);
                }
            }
            Reply::Changed => self.lib.dirty = true,
            Reply::RefreshProgress {
                done,
                total,
                current,
                indexed,
            } => {
                if self.lib.refresh.is_some() {
                    self.lib.refresh = Some((done, total, current, indexed));
                }
            }
            Reply::RefreshDone(sum) => {
                let full = self.lib.refresh.take().is_some();
                // Re-indexed photos may have a preview now.
                if sum.new + sum.updated > 0 {
                    self.lib.no_thumb.clear();
                }
                if sum.cancelled {
                    if full {
                        self.info("Library check cancelled.");
                    }
                } else if sum.new + sum.updated + sum.missing > 0 {
                    let mut parts = Vec::new();
                    if sum.new > 0 {
                        parts.push(new_photos(sum.new));
                    }
                    if sum.updated > 0 {
                        parts.push(format!("{} updated", sum.updated));
                    }
                    if sum.missing > 0 {
                        parts.push(format!("{} missing", sum.missing));
                    }
                    self.info(format!("Library updated: {}.", parts.join(", ")));
                } else if full && self.lib.active {
                    self.info("Library is up to date.");
                }
            }
            other => return Some(other),
        }
        None
    }

    /// Status bar while the library is shown. Returns false to fall back to
    /// the normal status bar.
    pub(super) fn library_status(&mut self, ui: &mut Ui) -> bool {
        let Some((done, total, current, indexed)) = self.lib.refresh.clone() else {
            return false;
        };
        let mut cancel = false;
        ui.horizontal(|ui| {
            ui.add(egui::Spinner::new());
            let name = current
                .file_name()
                .map(|n| sanitize(&n.to_string_lossy()).into_owned())
                .unwrap_or_default();
            if total == 0 {
                ui.label("Checking library…");
            } else {
                ui.label(format!(
                    "Checking library… folder {} of {total}{}",
                    (done + 1).min(total),
                    if name.is_empty() {
                        String::new()
                    } else {
                        format!(": {name}")
                    }
                ))
                .on_hover_text(display_path(&current));
                ui.add(
                    egui::ProgressBar::new(done as f32 / total as f32)
                        .desired_width(160.0)
                        .show_percentage(),
                );
                if indexed > 0 {
                    ui.label(format!("{} added or updated", count_of(indexed, "photo")));
                }
            }
            cancel = ui
                .button("Cancel")
                .on_hover_text("Stop checking; what was found so far is kept (Esc)")
                .clicked();
        });
        if cancel {
            self.cancel_refresh();
        }
        true
    }

    /// Library part of the toolbar: sort, thumbnail size, refresh, counts.
    pub(super) fn library_toolbar(&mut self, ui: &mut Ui) {
        let before = self.settings.library_sort;
        egui::ComboBox::from_id_salt("library-sort")
            .width(110.0)
            .selected_text(format!("Sort: {}", self.settings.library_sort.label()))
            .show_ui(ui, |ui| {
                for s in Sort::ALL {
                    ui.selectable_value(&mut self.settings.library_sort, s, s.label());
                }
            })
            .response
            .on_hover_text("Order of the photos");
        if self.settings.library_sort != before {
            self.list_library();
        }
        ui.add(
            egui::Slider::new(&mut self.settings.library_thumb, 96.0..=256.0)
                .show_value(false)
                .text("Size"),
        )
        .on_hover_text("Thumbnail size");
        let refreshing = self.lib.refresh.is_some();
        if ui
            .add_enabled(
                !refreshing && self.settings.remember_photos,
                egui::Button::new("⟳ Refresh"),
            )
            .on_hover_text("Look for new, changed and missing photos in the library folders (F5)")
            .on_disabled_hover_text(if refreshing {
                "Already checking the library"
            } else {
                "Recording is off (File ▸ Remember Opened Photos)"
            })
            .clicked()
        {
            self.start_refresh(None, true);
        }
        ui.separator();
        let n = self.lib.items.len() as u64;
        let mut text = if self.settings.library_filter.is_empty() {
            count_of(n, "photo")
        } else {
            format!(
                "{n} of {}",
                count_of(self.lib.filters.facets.in_folder, "photo")
            )
        };
        let missing = self.lib.missing_count();
        if missing > 0 {
            text.push_str(&format!(" · {missing} missing"));
        }
        if !self.lib.selected.is_empty() {
            text.push_str(&format!(" · {} selected", self.lib.selected.len()));
        }
        ui.label(RichText::new(text).strong());
    }

    /// Left sidebar: all photos and the library folders.
    pub(super) fn library_sidebar(&mut self, ui: &mut Ui) {
        ui.add_space(6.0);
        ui.label(RichText::new("Library").heading());
        ui.add_space(4.0);
        let mut pick: Option<Option<(PathBuf, bool)>> = None;
        let mut action: Option<Op> = None;
        let mut refresh_one = None;
        if ui
            .add(
                egui::Button::selectable(self.lib.folder.is_none(), "All photos")
                    .right_text(RichText::new(self.lib.total.to_string()).weak())
                    .min_size(Vec2::new(ui.available_width(), 0.0)),
            )
            .on_hover_text("Every photo SnapInfo remembers")
            .clicked()
        {
            pick = Some(None);
        }
        ui.add_space(6.0);
        if !self.lib.folders.is_empty() {
            ui.weak("Folders");
        }
        egui::ScrollArea::vertical()
            .id_salt("library-folders")
            .auto_shrink(false)
            .show(ui, |ui| {
                for f in &self.lib.folders {
                    let name = f
                        .path
                        .file_name()
                        .map_or_else(|| display_path(&f.path), |n| {
                            sanitize(&n.to_string_lossy()).into_owned()
                        });
                    let mut text = RichText::new(format!(
                        "🗁 {name}{}",
                        if f.missing { " (missing)" } else { "" }
                    ));
                    if f.missing {
                        text = text.weak();
                    }
                    let selected = self.lib.folder.as_ref().is_some_and(|(p, _)| p == &f.path);
                    let mut hover = format!(
                        "{}\n{}{}",
                        display_path(&f.path),
                        count_of(f.photos, "photo"),
                        if f.recursive { ", including subfolders" } else { "" }
                    );
                    if f.missing_photos > 0 {
                        hover.push_str(&format!("\n{} missing", f.missing_photos));
                    }
                    if f.missing {
                        hover.push_str(
                            "\nFolder not found: it may have been moved or deleted, \
                             or it is on a drive that isn't connected.",
                        );
                    }
                    // Count on the right, so long names don't hide it.
                    let resp = ui
                        .add(
                            egui::Button::selectable(selected, text)
                                .right_text(RichText::new(f.photos.to_string()).weak())
                                .truncate()
                                .min_size(Vec2::new(ui.available_width(), 0.0)),
                        )
                        .on_hover_text(hover);
                    if resp.clicked() {
                        pick = Some(Some((f.path.clone(), f.recursive)));
                    }
                    resp.context_menu(|ui| {
                        if ui.button("Refresh This Folder").clicked() {
                            refresh_one = Some(f.path.clone());
                        }
                        if f.missing_photos > 0
                            && ui
                                .button(format!("Remove {} Missing Photos", f.missing_photos))
                                .on_hover_text("Forget photos that are no longer in this folder")
                                .clicked()
                        {
                            action = Some(Op::RemoveMissing(Some((f.path.clone(), f.recursive))));
                        }
                        if ui
                            .button("Remove Folder from Library")
                            .on_hover_text(
                                "SnapInfo forgets this folder and its photos. Nothing on disk changes.",
                            )
                            .clicked()
                        {
                            action = Some(Op::RemoveFolder(f.path.clone()));
                        }
                    });
                }
            });
        if let Some(folder) = pick {
            if folder != self.lib.folder {
                self.lib.folder = folder;
                self.lib.selected.clear();
                self.lib.cursor = None;
                self.lib.anchor = None;
                self.lib.scroll_to_cursor = false;
                self.lib.thumbs.clear();
                self.lib.requested.clear();
                self.lib.listed = false;
            }
            self.list_library();
        }
        if let Some(op) = action {
            self.library_cmd(op);
        }
        if let Some(path) = refresh_one {
            self.start_refresh(Some(vec![path]), true);
            self.info("Checking the folder…");
        }
    }

    /// The thumbnail grid.
    pub(super) fn library_grid(&mut self, ui: &mut Ui) {
        self.lib.frame += 1;
        let rect = ui.available_rect_before_wrap();
        if !self.lib.listed {
            super::centered(ui, rect, |ui| {
                ui.add(egui::Spinner::new().size(32.0));
                ui.label("Loading library…");
            });
            return;
        }
        if self.lib.total > 0 {
            self.library_filter_bar(ui);
        }
        let rect = ui.available_rect_before_wrap();
        if self.lib.items.is_empty() && !self.settings.library_filter.is_empty() {
            let mut clear = false;
            super::centered(ui, rect, |ui| {
                ui.label(RichText::new("No photos match these filters").heading());
                ui.label("Remove a filter above, or clear them all.");
                ui.add_space(8.0);
                clear = ui.button("Clear Filters").clicked();
            });
            if clear {
                self.settings.library_filter = library::Filter::default();
                self.lib.filters.search.clear();
                self.lib_filter_changed();
            }
            return;
        }
        if self.lib.items.is_empty() {
            let (mut open, mut folder) = (false, false);
            let all = self.lib.folder.is_none();
            let remember = self.settings.remember_photos;
            super::centered(ui, rect, |ui| {
                if all {
                    ui.label(RichText::new("Your library is empty").heading());
                    ui.label("Open photos or a folder and they appear here.");
                    if !remember {
                        ui.weak("Recording is off (File ▸ Remember Opened Photos).");
                    }
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        open = ui.button("🖼 Open Photos…").clicked();
                        folder = ui.button("🗁 Open Folder…").clicked();
                    });
                } else {
                    ui.label(RichText::new("No photos in this folder").heading());
                    ui.label("Click Refresh to look for new photos.");
                }
            });
            if open {
                self.open_dialog(false);
            }
            if folder {
                self.open_dialog(true);
            }
            return;
        }

        let wanted = self.settings.library_thumb.clamp(96.0, 256.0);
        let n = self.lib.items.len();
        let width = ui.available_width() - 12.0; // room for the scroll bar
        let cols = (((width + GAP) / (wanted + GAP)).floor() as usize).max(1);
        // Stretch cells to use the full width.
        let cell = ((width - GAP * (cols - 1) as f32) / cols as f32).max(48.0);
        self.lib.columns = cols;
        let rows = n.div_ceil(cols);
        let row_h = cell + LABEL_H;
        let mut area = egui::ScrollArea::vertical()
            .id_salt("library-grid")
            .auto_shrink(false);
        if std::mem::take(&mut self.lib.scroll_to_cursor)
            && let Some(c) = self.lib.cursor
        {
            let (offset, height) = self.lib.scroll;
            let top = (c / cols) as f32 * (row_h + GAP);
            let bottom = top + row_h + GAP;
            if top < offset {
                area = area.vertical_scroll_offset(top);
            } else if bottom > offset + height {
                area = area.vertical_scroll_offset(bottom - height);
            }
        }
        let mut clicked: Option<(usize, Modifiers)> = None;
        let mut open: Option<usize> = None;
        let mut menu: Option<MenuAction> = None;
        let out = area.show_rows(ui, row_h, rows, |ui, range| {
            ui.spacing_mut().item_spacing = Vec2::splat(GAP);
            for row in range {
                ui.horizontal(|ui| {
                    for col in 0..cols {
                        let idx = row * cols + col;
                        if idx >= n {
                            break;
                        }
                        let resp = self.grid_cell(ui, idx, cell);
                        if resp.double_clicked() {
                            open = Some(idx);
                        } else if resp.clicked() {
                            clicked = Some((idx, ui.input(|i| i.modifiers)));
                        }
                        if resp.secondary_clicked()
                            && !self.lib.selected.contains(&self.lib.items[idx].path)
                        {
                            clicked = Some((idx, Modifiers::NONE));
                        }
                        resp.context_menu(|ui| {
                            let sel = self.lib.selected.len().max(1);
                            if ui.button("Open").clicked() {
                                menu = Some(MenuAction::Open(idx));
                            }
                            let label = if sel > 1 {
                                format!("Remove {sel} Photos from Library")
                            } else {
                                "Remove from Library".to_owned()
                            };
                            if ui
                                .button(label)
                                .on_hover_text(
                                    "SnapInfo forgets these photos. The files on disk are not changed. (Delete)",
                                )
                                .clicked()
                            {
                                menu = Some(MenuAction::Remove);
                            }
                            let missing = self.lib.missing_count();
                            if missing > 0
                                && ui
                                    .button(format!("Remove All {missing} Missing Photos"))
                                    .clicked()
                            {
                                menu = Some(MenuAction::RemoveMissing);
                            }
                        });
                    }
                });
            }
        });
        self.lib.scroll = (out.state.clamped_offset().y, out.inner_rect.height());
        if let Some((idx, m)) = clicked {
            self.select(idx, m);
        }
        if let Some(idx) = open {
            self.open_from_library(idx);
        }
        match menu {
            Some(MenuAction::Open(idx)) => self.open_from_library(idx),
            Some(MenuAction::Remove) => self.remove_selected(),
            Some(MenuAction::RemoveMissing) => {
                self.library_cmd(Op::RemoveMissing(self.lib.folder.clone()));
            }
            None => {}
        }
    }

    fn grid_cell(&mut self, ui: &mut Ui, idx: usize, cell: f32) -> egui::Response {
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(cell, cell + LABEL_H), Sense::click());
        let item = &self.lib.items[idx];
        let selected = self.lib.selected.contains(&item.path);
        let is_cursor = self.lib.cursor == Some(idx);
        let visuals = ui.visuals().clone();
        let image_rect = egui::Rect::from_min_size(rect.min, Vec2::splat(cell));
        let painter = ui.painter_at(rect);
        painter.rect_filled(image_rect, 4.0, visuals.extreme_bg_color);

        // Thumbnail, or why there is none.
        let frame = self.lib.frame;
        if let Some((tex, used)) = self.lib.textures.get_mut(&item.path) {
            *used = frame;
            let size = super::fit(tex.resolution_vec2(), image_rect.shrink(4.0).size());
            let r = egui::Rect::from_center_size(image_rect.center(), size);
            let tint = if item.missing {
                Color32::from_white_alpha(90)
            } else {
                Color32::WHITE
            };
            painter.image(
                tex.id(),
                r,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                tint,
            );
        } else {
            // Missing photos may still have a cached thumbnail.
            let text = if self.lib.no_thumb.contains(&item.path) {
                if item.missing { "" } else { "No preview" }
            } else {
                if !self.lib.requested.contains(&item.path) {
                    self.lib.requested.insert(item.path.clone());
                    self.lib
                        .thumbs
                        .request((item.path.clone(), item.size, item.mtime));
                }
                "…"
            };
            painter.text(
                image_rect.center(),
                egui::Align2::CENTER_CENTER,
                text,
                FontId::proportional(12.0),
                visuals.weak_text_color(),
            );
        }
        if item.missing {
            painter.text(
                image_rect.center_bottom() - Vec2::new(0.0, 8.0),
                egui::Align2::CENTER_BOTTOM,
                "Missing",
                FontId::proportional(12.0),
                visuals.warn_fg_color,
            );
        }
        if selected || is_cursor {
            let stroke = if selected {
                egui::Stroke::new(3.0, visuals.selection.bg_fill)
            } else {
                egui::Stroke::new(1.0, visuals.widgets.hovered.fg_stroke.color)
            };
            painter.rect_stroke(image_rect, 4.0, stroke, egui::StrokeKind::Inside);
        } else if resp.hovered() {
            painter.rect_stroke(
                image_rect,
                4.0,
                visuals.widgets.hovered.bg_stroke,
                egui::StrokeKind::Inside,
            );
        }
        let name = item
            .path
            .file_name()
            .map(|n| sanitize(&n.to_string_lossy()).into_owned())
            .unwrap_or_default();
        let label_rect = egui::Rect::from_min_size(
            rect.min + Vec2::new(0.0, cell + 2.0),
            Vec2::new(cell, LABEL_H - 2.0),
        );
        let mut text = RichText::new(&name).small();
        if item.missing {
            text = text.weak();
        }
        ui.put(
            label_rect,
            egui::Label::new(text).truncate().selectable(false),
        );
        let mut hover = format!("{name}\n{}", display_path(&item.path));
        if let Some(d) = &item.date_taken {
            hover.push_str(&format!("\nTaken {d}"));
        }
        if item.missing {
            hover.push_str("\nNot found: it may have been moved, renamed or deleted.");
        } else {
            hover.push_str("\nDouble-click to open");
        }
        resp.on_hover_text(hover)
    }

    /// Click selection: plain, Ctrl (toggle) or Shift (range).
    fn select(&mut self, idx: usize, m: Modifiers) {
        let path = self.lib.items[idx].path.clone();
        if m.shift {
            let anchor = self.lib.anchor.unwrap_or(idx);
            let (a, b) = (anchor.min(idx), anchor.max(idx));
            if !m.command {
                self.lib.selected.clear();
            }
            for i in a..=b {
                self.lib.selected.insert(self.lib.items[i].path.clone());
            }
        } else if m.command {
            if !self.lib.selected.remove(&path) {
                self.lib.selected.insert(path);
            }
            self.lib.anchor = Some(idx);
        } else {
            self.lib.selected.clear();
            self.lib.selected.insert(path);
            self.lib.anchor = Some(idx);
        }
        self.lib.cursor = Some(idx);
    }

    fn remove_selected(&mut self) {
        let paths = self.lib.selected_paths();
        if !paths.is_empty() {
            self.lib.selected.clear();
            self.remove_from_library(paths);
        }
    }

    /// Open the grid's photos in the viewer, starting at `idx`.
    fn open_from_library(&mut self, idx: usize) {
        let Some(item) = self.lib.items.get(idx) else {
            return;
        };
        if item.missing {
            self.warn(format!(
                "{} was not found. It may have been moved, renamed or deleted; \
                 click Refresh to update the library.",
                display_path(&item.path)
            ));
            return;
        }
        let target = item.path.clone();
        let paths: Vec<PathBuf> = self
            .lib
            .items
            .iter()
            .filter(|i| !i.missing)
            .map(|i| i.path.clone())
            .collect();
        let start = paths.iter().position(|p| *p == target).unwrap_or(0);
        self.clear_all();
        self.show_library(false);
        self.add_photos_at(paths, start);
    }

    /// Keyboard in the library: arrows, Home/End, Enter, Delete, Ctrl+A, Esc.
    pub(super) fn library_keys(&mut self, ctx: &Context) {
        let n = self.lib.items.len();
        let cols = self.lib.columns.max(1);
        let (moves, enter, delete, all, esc) = ctx.input_mut(|i| {
            let mut moves: Vec<(isize, bool)> = Vec::new();
            for (key, step) in [
                (Key::ArrowLeft, -1),
                (Key::ArrowRight, 1),
                (Key::ArrowUp, -(cols as isize)),
                (Key::ArrowDown, cols as isize),
                (Key::PageUp, -(cols as isize) * 4),
                (Key::PageDown, cols as isize * 4),
                (Key::Home, isize::MIN),
                (Key::End, isize::MAX),
            ] {
                if i.consume_key(Modifiers::SHIFT, key) {
                    moves.push((step, true));
                }
                if i.consume_key(Modifiers::NONE, key) {
                    moves.push((step, false));
                }
            }
            (
                moves,
                i.consume_key(Modifiers::NONE, Key::Enter),
                i.consume_key(Modifiers::NONE, Key::Delete),
                i.consume_shortcut(&egui::KeyboardShortcut::new(Modifiers::COMMAND, Key::A)),
                i.consume_key(Modifiers::NONE, Key::Escape),
            )
        });
        if n == 0 {
            return;
        }
        for (step, shift) in moves {
            let cur = self.lib.cursor.unwrap_or(0) as isize;
            let next = match step {
                isize::MIN => 0,
                isize::MAX => n as isize - 1,
                s => (cur + s).clamp(0, n as isize - 1),
            } as usize;
            let m = if shift {
                Modifiers::SHIFT
            } else {
                Modifiers::NONE
            };
            self.select(next, m);
            self.lib.scroll_to_cursor = true;
        }
        if enter && let Some(c) = self.lib.cursor {
            self.open_from_library(c);
        }
        if delete {
            self.remove_selected();
        }
        if all {
            self.lib.selected = self.lib.items.iter().map(|i| i.path.clone()).collect();
        }
        if esc {
            if self.lib.refresh.is_some() {
                self.cancel_refresh();
            } else {
                self.lib.selected.clear();
            }
        }
    }
}

/// "1 new photo", "2,000 new photos".
fn new_photos(n: u64) -> String {
    let c = count_of(n, "photo");
    match c.split_once(' ') {
        Some((num, noun)) => format!("{num} new {noun}"),
        None => c,
    }
}

enum MenuAction {
    Open(usize),
    Remove,
    RemoveMissing,
}
