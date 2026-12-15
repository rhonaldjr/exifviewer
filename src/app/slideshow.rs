//! Slideshow presentation: the countdown badge and the dissolve between
//! photos.

use super::{Slot, SnapInfoApp, fit};
use eframe::egui::{self, Color32, FontId, Pos2, Rect, Sense, Stroke, TextureHandle, Ui, Vec2};
use std::f32::consts::TAU;
use std::time::{Duration, Instant};

/// Length of the dissolve between photos.
const FADE: Duration = Duration::from_millis(350);
/// How long "Paused" stays on screen after pausing.
const PAUSED_SHOWN: Duration = Duration::from_millis(1500);
/// Badge radius and distance from the photo area's corner.
const RADIUS: f32 = 26.0;
const MARGIN: f32 = 16.0;
/// Redraw rate of the countdown ring while playing.
const RING_FRAME: Duration = Duration::from_millis(50);

/// A dissolve from the previous photo to the current one.
pub(super) struct Fade {
    from: TextureHandle,
    /// Set when the new photo is first drawn, so loading time is not part
    /// of the effect.
    started: Option<Instant>,
}

impl SnapInfoApp {
    /// Called before the current photo changes: during a slideshow with
    /// transitions on, remember the shown photo to dissolve from.
    pub(super) fn prepare_fade(&mut self, next: usize) {
        self.fade = None;
        if !self.playing || !self.settings.slideshow_fade || next == self.current {
            return;
        }
        if let Some(Slot::Ready { tex, .. }) = self.photos.get(self.current).map(|p| &p.preview) {
            self.fade = Some(Fade {
                from: tex.clone(),
                started: None,
            });
        }
    }

    /// Countdown to the next photo while playing, or a short-lived "Paused"
    /// after pausing, in the top-right corner of the photo area. Clicking
    /// the badge plays or pauses.
    pub(super) fn slideshow_badge(&mut self, ui: &mut Ui, area: Rect) {
        let paused_for = self.paused_at.map(|t| t.elapsed());
        let paused_visible = paused_for.is_some_and(|d| d < PAUSED_SHOWN);
        if !self.playing && !paused_visible {
            self.paused_at = None;
            return;
        }
        let center = Pos2::new(area.right() - MARGIN - RADIUS, area.top() + MARGIN + RADIUS);
        let badge = Rect::from_center_size(center, Vec2::splat(RADIUS * 2.0));
        let resp = ui.interact(badge, egui::Id::unique("slideshow-badge"), Sense::click());
        let painter = ui.painter_at(area);

        if self.playing {
            let interval = self.interval();
            let left = interval.saturating_sub(self.slide_elapsed());
            let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
            let share = left.as_secs_f32() / interval.as_secs_f32();
            painter.circle_filled(center, RADIUS, Color32::from_black_alpha(150));
            painter.circle_stroke(
                center,
                RADIUS - 4.0,
                Stroke::new(2.5, Color32::from_white_alpha(45)),
            );
            ring(&painter, center, RADIUS - 4.0, share);
            painter.text(
                center,
                egui::Align2::CENTER_CENTER,
                secs.max(1).to_string(),
                FontId::proportional(24.0),
                Color32::from_white_alpha(235),
            );
            let tip = format!(
                "Next photo in {} — click or press Space to pause",
                plural_secs(secs.max(1))
            );
            if resp.on_hover_text(tip).clicked() {
                self.toggle_play();
            }
            ui.ctx().request_repaint_after(RING_FRAME);
        } else {
            // Fade out over the last third of the time shown.
            let d = paused_for.unwrap_or_default().as_secs_f32();
            let end = PAUSED_SHOWN.as_secs_f32();
            let a = ((end - d) / (end / 3.0)).clamp(0.0, 1.0);
            painter.circle_filled(
                center,
                RADIUS,
                Color32::from_black_alpha(150).gamma_multiply(a),
            );
            let bar = Vec2::new(5.0, 18.0);
            for dx in [-5.5, 5.5] {
                painter.rect_filled(
                    Rect::from_center_size(center + Vec2::new(dx, 0.0), bar),
                    1.5,
                    Color32::from_white_alpha(235).gamma_multiply(a),
                );
            }
            if resp
                .on_hover_text("Slideshow paused — click or press Space to play")
                .clicked()
            {
                self.toggle_play();
            }
            ui.ctx().request_repaint_after(RING_FRAME);
        }
    }

    pub(super) fn interval(&self) -> Duration {
        Duration::from_secs(self.settings.slideshow_secs.max(1) as u64)
    }

    /// Time the current photo has been on screen.
    pub(super) fn slide_elapsed(&self) -> Duration {
        self.last_advance.elapsed()
    }
}

/// Draw `tex` fitted into `area` (never enlarged), dissolving in from the
/// previous photo while a fade runs.
pub(super) fn paint_photo(ui: &Ui, area: Rect, tex: &TextureHandle, fade: &mut Option<Fade>) {
    let mut a = 1.0;
    if let Some(f) = fade {
        let started = *f.started.get_or_insert_with(Instant::now);
        let t = started.elapsed().as_secs_f32() / FADE.as_secs_f32();
        if t < 1.0 {
            // Smoothstep: starts and ends gently.
            a = t * t * (3.0 - 2.0 * t);
            ui.ctx().request_repaint();
        }
    }
    let painter = ui.painter();
    let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    let new_rect = photo_rect(ui, area, tex);
    match fade {
        Some(f) if a < 1.0 => {
            // Where the new photo covers the old one, the old stays opaque
            // underneath: a true crossfade with no dip towards the
            // background. Only a differently shaped old photo fades out.
            let old_rect = photo_rect(ui, area, &f.from);
            let covered = new_rect.expand(0.5).contains_rect(old_rect);
            let old = if covered {
                Color32::WHITE
            } else {
                Color32::WHITE.gamma_multiply(1.0 - a)
            };
            painter.image(f.from.id(), old_rect, uv, old);
        }
        _ => *fade = None,
    }
    painter.image(tex.id(), new_rect, uv, Color32::WHITE.gamma_multiply(a));
}

/// Where a texture is drawn: centred, fitted, at most its natural size.
fn photo_rect(ui: &Ui, area: Rect, tex: &TextureHandle) -> Rect {
    let natural = tex.resolution_vec2() / ui.ctx().pixels_per_point();
    let mut size = fit(natural, area.size());
    if size.x > natural.x {
        size = natural;
    }
    Rect::from_center_size(area.center(), size)
}

/// Arc for the time left, clockwise from 12 o'clock.
fn ring(painter: &egui::Painter, center: Pos2, r: f32, share: f32) {
    let share = share.clamp(0.0, 1.0);
    if share <= 0.0 {
        return;
    }
    let steps = ((64.0 * share).ceil() as usize).max(2);
    let points: Vec<Pos2> = (0..=steps)
        .map(|i| {
            let angle = -TAU / 4.0 + TAU * share * i as f32 / steps as f32;
            center + r * Vec2::angled(angle)
        })
        .collect();
    painter.add(egui::Shape::line(
        points,
        Stroke::new(2.5, Color32::from_white_alpha(225)),
    ));
}

fn plural_secs(n: u64) -> String {
    if n == 1 {
        "1 second".into()
    } else {
        format!("{n} seconds")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seconds_wording() {
        assert_eq!(plural_secs(1), "1 second");
        assert_eq!(plural_secs(5), "5 seconds");
    }
}
