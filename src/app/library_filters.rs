//! Filter bar of the library view: search, camera, lens, date taken and
//! exposure, with counts for every choice and the active filters shown as
//! removable chips.

use super::{SnapInfoApp, count_of};
use crate::library::{Facets, Field, Filter, Range, valid_date};
use eframe::egui::{self, RichText, Ui};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

/// Pause in typing before the search runs.
const SEARCH_DELAY: Duration = Duration::from_millis(300);

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Undoes one active filter.
type ChipAction = Box<dyn FnOnce(&mut Filter)>;

/// Filter-bar state that is not part of the saved filter.
#[derive(Default)]
pub struct FilterUi {
    pub facets: Facets,
    /// Text in the search box (applied after [`SEARCH_DELAY`]).
    pub search: String,
    pub search_edited: Option<Instant>,
    pub focus_search: bool,
    /// Custom date range being typed.
    pub from: String,
    pub to: String,
}

fn unknown(v: &str) -> &str {
    if v.is_empty() { "Unknown" } else { v }
}

impl SnapInfoApp {
    /// The filter bar above the grid. Re-lists the library when the filter
    /// changes.
    pub(super) fn library_filter_bar(&mut self, ui: &mut Ui) {
        let before = self.settings.library_filter.clone();
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            self.search_box(ui);
            let f = &mut self.settings.library_filter;
            let facets = &self.lib.filters.facets;
            value_menu(ui, "Camera", &mut f.cameras, &facets.cameras);
            value_menu(ui, "Lens", &mut f.lenses, &facets.lenses);
            self.date_menu(ui);
            self.exposure_menu(ui);
            let f = &mut self.settings.library_filter;
            if ui
                .add_enabled(!f.is_empty(), egui::Button::new("Clear Filters"))
                .on_hover_text("Show all photos again")
                .clicked()
            {
                *f = Filter::default();
                self.lib.filters.search.clear();
            }
        });
        self.filter_chips(ui);
        // Run the search once typing pauses.
        if let Some(t) = self.lib.filters.search_edited {
            if t.elapsed() >= SEARCH_DELAY {
                self.lib.filters.search_edited = None;
                self.settings.library_filter.text = self.lib.filters.search.trim().to_owned();
            } else {
                ui.ctx().request_repaint_after(SEARCH_DELAY);
            }
        }
        if self.settings.library_filter != before {
            self.lib_filter_changed();
        }
        ui.add_space(2.0);
    }

    fn search_box(&mut self, ui: &mut Ui) {
        let resp = ui.add(
            egui::TextEdit::singleline(&mut self.lib.filters.search)
                .hint_text("🔍 Search tags and file names (Ctrl+F)")
                .desired_width(240.0),
        );
        if std::mem::take(&mut self.lib.filters.focus_search) {
            resp.request_focus();
        }
        if resp.changed() {
            self.lib.filters.search_edited = Some(Instant::now());
        }
        resp.on_hover_text("Finds photos whose tags or file name contain this text, e.g. \"Velvia\" or \"Capture One\"");
    }

    fn date_menu(&mut self, ui: &mut Ui) {
        let f = &mut self.settings.library_filter;
        let FilterUi {
            facets, from, to, ..
        } = &mut self.lib.filters;
        let label = if f.has_date() {
            "Date taken ●"
        } else {
            "Date taken"
        };
        let mut pick: Option<(Option<String>, Option<String>, bool)> = None;
        ui.menu_button(label, |ui| {
            ui.set_min_width(220.0);
            if facets.years.is_empty() && facets.no_date == 0 {
                ui.weak("No dates in these photos");
            }
            for (year, n, months) in &facets.years {
                ui.menu_button(format!("{year}  ({})", count_of(*n, "photo")), |ui| {
                    if ui.button(format!("All of {year}")).clicked() {
                        pick = Some((
                            Some(format!("{year}-01-01")),
                            Some(format!("{year}-12-31")),
                            false,
                        ));
                    }
                    ui.separator();
                    for (m, n) in months {
                        let name = MONTHS[(*m as usize).clamp(1, 12) - 1];
                        if ui.button(format!("{name}  ({n})")).clicked() {
                            pick = Some((
                                Some(format!("{year}-{m:02}-01")),
                                Some(format!("{year}-{m:02}-{:02}", days_in(*year, *m))),
                                false,
                            ));
                        }
                    }
                });
            }
            if facets.no_date > 0
                && ui
                    .button(format!("No date  ({})", facets.no_date))
                    .on_hover_text("Photos without a date taken")
                    .clicked()
            {
                pick = Some((None, None, true));
            }
            ui.separator();
            ui.label("Custom range (YYYY-MM-DD)");
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(from)
                        .hint_text("from")
                        .desired_width(90.0),
                );
                ui.add(
                    egui::TextEdit::singleline(to)
                        .hint_text("to")
                        .desired_width(90.0),
                );
            });
            let from_ok = from.trim().is_empty() || valid_date(from.trim());
            let to_ok = to.trim().is_empty() || valid_date(to.trim());
            if !from_ok || !to_ok {
                ui.colored_label(ui.visuals().warn_fg_color, "Use the form 2024-03-31");
            }
            if ui
                .add_enabled(from_ok && to_ok, egui::Button::new("Apply Range"))
                .clicked()
            {
                let v = |s: &str| Some(s.trim().to_owned()).filter(|s| !s.is_empty());
                pick = Some((v(from), v(to), false));
            }
            if f.has_date() && ui.button("Any Date").clicked() {
                pick = Some((None, None, false));
            }
        })
        .response
        .on_hover_text("Filter by when the photos were taken");
        if let Some((start, end, none)) = pick {
            *from = start.clone().unwrap_or_default();
            *to = end.clone().unwrap_or_default();
            f.date_from = start;
            f.date_to = end;
            f.no_date = none;
        }
    }

    fn exposure_menu(&mut self, ui: &mut Ui) {
        let f = &mut self.settings.library_filter;
        let facets = &self.lib.filters.facets;
        let active = Field::ALL.iter().any(|x| x.range(f) != Range::default());
        let set = Field::ALL
            .iter()
            .filter(|x| x.range(f) != Range::default())
            .count();
        let label = if set > 0 {
            format!("Exposure ({set})")
        } else {
            "Exposure".to_owned()
        };
        ui.menu_button(label, |ui| {
            egui::Grid::new("exposure-filter")
                .num_columns(3)
                .spacing([8.0, 6.0])
                .show(ui, |ui| {
                    for (field, values) in &facets.exposure {
                        ui.label(field.label());
                        let r = field.range_mut(f);
                        bound_combo(ui, *field, "from", &mut r.min, values);
                        bound_combo(ui, *field, "to", &mut r.max, values);
                        ui.end_row();
                    }
                });
            if active && ui.button("Any Exposure").clicked() {
                for field in Field::ALL {
                    *field.range_mut(f) = Range::default();
                }
            }
        })
        .response
        .on_hover_text("Filter by ISO, aperture, shutter speed and focal length");
    }

    /// Active filters as chips; clicking one removes it.
    fn filter_chips(&mut self, ui: &mut Ui) {
        let f = &mut self.settings.library_filter;
        if f.is_empty() {
            return;
        }
        let mut remove: Option<ChipAction> = None;
        ui.horizontal_wrapped(|ui| {
            let mut chip = |ui: &mut Ui, text: String, action: ChipAction| {
                if ui
                    .add(egui::Button::new(
                        RichText::new(format!("{text}  ×")).small(),
                    ))
                    .on_hover_text("Remove this filter")
                    .clicked()
                {
                    remove = Some(action);
                }
            };
            if !f.text.is_empty() {
                chip(
                    ui,
                    format!("Search: {}", f.text),
                    Box::new(|f| f.text.clear()),
                );
            }
            for c in &f.cameras {
                let v = c.clone();
                chip(
                    ui,
                    format!("Camera: {}", unknown(c)),
                    Box::new(move |f| {
                        f.cameras.remove(&v);
                    }),
                );
            }
            for l in &f.lenses {
                let v = l.clone();
                chip(
                    ui,
                    format!("Lens: {}", unknown(l)),
                    Box::new(move |f| {
                        f.lenses.remove(&v);
                    }),
                );
            }
            if f.has_date() {
                let text = if f.no_date {
                    "Taken: no date".to_owned()
                } else {
                    format!(
                        "Taken: {} – {}",
                        f.date_from.as_deref().unwrap_or("…"),
                        f.date_to.as_deref().unwrap_or("…")
                    )
                };
                chip(
                    ui,
                    text,
                    Box::new(|f| {
                        f.date_from = None;
                        f.date_to = None;
                        f.no_date = false;
                    }),
                );
            }
            for field in Field::ALL {
                let r = field.range(f);
                if r == Range::default() {
                    continue;
                }
                let text = match (r.min, r.max) {
                    (Some(a), Some(b)) if a == b => field.format(a),
                    (Some(a), Some(b)) => format!("{} – {}", field.format(a), field.format(b)),
                    (Some(a), None) => format!("{} or more", field.format(a)),
                    (None, Some(b)) => format!("up to {}", field.format(b)),
                    (None, None) => continue,
                };
                chip(
                    ui,
                    text,
                    Box::new(move |f| *field.range_mut(f) = Range::default()),
                );
            }
            let fac = &self.lib.filters.facets;
            ui.label(
                RichText::new(format!(
                    "{} of {}",
                    fac.matching,
                    count_of(fac.in_folder, "photo")
                ))
                .weak(),
            );
        });
        if let Some(action) = remove {
            action(&mut self.settings.library_filter);
            if self.settings.library_filter.text.is_empty() {
                self.lib.filters.search.clear();
            }
        }
    }
}

/// Checkbox list of values with counts; selected values stay listed even
/// when the other filters leave no photos for them.
fn value_menu(ui: &mut Ui, title: &str, selected: &mut BTreeSet<String>, values: &[(String, u64)]) {
    let label = if selected.is_empty() {
        title.to_owned()
    } else {
        format!("{title} ({})", selected.len())
    };
    ui.menu_button(label, |ui| {
        ui.set_min_width(240.0);
        let mut list: Vec<(String, u64)> = values.to_vec();
        for s in selected.iter() {
            if !list.iter().any(|(v, _)| v == s) {
                list.push((s.clone(), 0));
            }
        }
        if list.is_empty() {
            ui.weak("No values in these photos");
        }
        egui::ScrollArea::vertical()
            .max_height(320.0)
            .show(ui, |ui| {
                for (v, n) in list {
                    let mut on = selected.contains(&v);
                    let text = format!("{}  ({n})", unknown(&v));
                    let mut resp = ui.checkbox(&mut on, text);
                    if v.is_empty() {
                        resp = resp.on_hover_text(format!(
                            "Photos without {} information",
                            title.to_lowercase()
                        ));
                    }
                    if resp.changed() {
                        if on {
                            selected.insert(v);
                        } else {
                            selected.remove(&v);
                        }
                    }
                }
            });
        if !selected.is_empty() && ui.button(format!("Any {title}")).clicked() {
            selected.clear();
        }
    })
    .response
    .on_hover_text(format!(
        "Show only photos from the chosen {}s",
        title.to_lowercase()
    ));
}

/// "from" / "to" choice among the values present, or "Any".
fn bound_combo(
    ui: &mut Ui,
    field: Field,
    which: &str,
    bound: &mut Option<f64>,
    values: &[(f64, u64)],
) {
    let text = bound.map_or_else(|| format!("Any ({which})"), |v| field.format(v));
    egui::ComboBox::from_id_salt((field.label(), which))
        .width(110.0)
        .selected_text(text)
        .show_ui(ui, |ui| {
            ui.selectable_value(bound, None, "Any");
            for (v, n) in values {
                ui.selectable_value(bound, Some(*v), format!("{}  ({n})", field.format(*v)));
            }
        });
}

fn days_in(year: i32, month: u32) -> u32 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 31,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn month_lengths() {
        assert_eq!(days_in(2024, 2), 29);
        assert_eq!(days_in(2023, 2), 28);
        assert_eq!(days_in(1900, 2), 28);
        assert_eq!(days_in(2000, 2), 29);
        assert_eq!(days_in(2024, 4), 30);
        assert_eq!(days_in(2024, 12), 31);
    }
}
