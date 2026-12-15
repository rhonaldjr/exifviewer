//! Library filters (camera, lens, date taken, exposure, text) and the
//! counts shown next to each choice.
//!
//! Choices within one filter combine with OR, filters with AND. Each
//! filter's counts are computed with all *other* filters applied, so they
//! say how many photos picking that value would give (faceted search).

use super::query::{GridItem, IN_FOLDER, Sort, prefix};
use super::{Library, path_str};
use rusqlite::types::Value;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The library filter. An empty filter matches everything.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Filter {
    /// Camera models; `""` matches photos without one ("Unknown").
    pub cameras: BTreeSet<String>,
    /// Lens models; `""` matches photos without one.
    pub lenses: BTreeSet<String>,
    /// Inclusive date range, `YYYY-MM-DD`.
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    /// Only photos without a date taken.
    pub no_date: bool,
    pub iso: Range,
    pub aperture: Range,
    pub shutter: Range,
    pub focal: Range,
    /// Matches any tag name or value, or the file name.
    pub text: String,
}

/// Inclusive numeric range; `None` ends are open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Range {
    pub min: Option<f64>,
    pub max: Option<f64>,
}

impl Filter {
    pub fn is_empty(&self) -> bool {
        *self == Filter::default()
    }

    pub fn has_date(&self) -> bool {
        self.date_from.is_some() || self.date_to.is_some() || self.no_date
    }
}

/// One numeric exposure field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Iso,
    Aperture,
    Shutter,
    Focal,
}

impl Field {
    pub const ALL: [Field; 4] = [Field::Iso, Field::Aperture, Field::Shutter, Field::Focal];

    /// SQL expression, rounded the way values are shown.
    fn expr(self) -> &'static str {
        match self {
            Field::Iso => "round(iso)",
            Field::Aperture => "round(aperture, 1)",
            Field::Shutter => "shutter",
            Field::Focal => "round(focal_length)",
        }
    }

    pub fn range(self, f: &Filter) -> Range {
        match self {
            Field::Iso => f.iso,
            Field::Aperture => f.aperture,
            Field::Shutter => f.shutter,
            Field::Focal => f.focal,
        }
    }

    pub fn range_mut(self, f: &mut Filter) -> &mut Range {
        match self {
            Field::Iso => &mut f.iso,
            Field::Aperture => &mut f.aperture,
            Field::Shutter => &mut f.shutter,
            Field::Focal => &mut f.focal,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Field::Iso => "ISO",
            Field::Aperture => "Aperture",
            Field::Shutter => "Shutter",
            Field::Focal => "Focal length",
        }
    }

    /// Photographer notation: `ISO 400`, `f/2.8`, `1/250 s`, `50 mm`.
    pub fn format(self, v: f64) -> String {
        match self {
            Field::Iso => format!("ISO {v:.0}"),
            Field::Aperture => format!("f/{}", trim(v, 1)),
            Field::Shutter => shutter(v),
            Field::Focal => format!("{v:.0} mm"),
        }
    }
}

fn trim(v: f64, digits: usize) -> String {
    let s = format!("{v:.digits$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    }
}

/// `1/250 s`, `0.5 s`, `30 s`.
pub fn shutter(secs: f64) -> String {
    if secs > 0.0 && secs < 0.4 {
        format!("1/{} s", (1.0 / secs).round())
    } else {
        format!("{} s", trim(secs, 1))
    }
}

/// Which filter to leave out when counting (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Skip {
    None,
    Camera,
    Lens,
    Date,
    Exposure(Field),
}

/// (year, photos, [(month 1-12, photos)]).
pub type YearCount = (i32, u64, Vec<(u32, u64)>);

/// Counts for the filter choices.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Facets {
    /// (model or "" for unknown, photos), most photos first.
    pub cameras: Vec<(String, u64)>,
    pub lenses: Vec<(String, u64)>,
    /// (year, photos, [(month 1-12, photos)]), newest first.
    pub years: Vec<YearCount>,
    pub no_date: u64,
    /// Distinct values with counts, ascending, for ISO/aperture/shutter/focal.
    pub exposure: Vec<(Field, Vec<(f64, u64)>)>,
    /// Photos matching the whole filter, and in the folder without filters.
    pub matching: u64,
    pub in_folder: u64,
}

/// Most distinct values listed per facet.
const MAX_FACET_VALUES: usize = 500;

struct Sql {
    clauses: Vec<String>,
    params: Vec<Value>,
}

impl Sql {
    fn where_(&self) -> String {
        if self.clauses.is_empty() {
            "1".into()
        } else {
            self.clauses.join(" AND ")
        }
    }
}

fn conditions(folder: Option<(&Path, bool)>, f: &Filter, skip: Skip) -> Sql {
    let mut sql = Sql {
        clauses: Vec::new(),
        params: Vec::new(),
    };
    if let Some((p, recursive)) = folder.and_then(|(p, r)| Some((path_str(p)?, r))) {
        sql.clauses.push(
            IN_FOLDER
                .replace("?1", "?")
                .replace("?2", "?")
                .replace("?3", "?"),
        );
        // Placeholders in IN_FOLDER order: ?1, ?3, ?2, ?2.
        let pre = prefix(p);
        sql.params.extend([
            Value::Text(p.to_owned()),
            Value::Integer(i64::from(recursive)),
            Value::Text(pre.clone()),
            Value::Text(pre),
        ]);
    }
    let mut set = |col: &str, values: &BTreeSet<String>| {
        if values.is_empty() {
            return;
        }
        let marks = vec!["?"; values.len()].join(", ");
        sql.clauses
            .push(format!("COALESCE({col}, '') IN ({marks})"));
        sql.params
            .extend(values.iter().map(|v| Value::Text(v.clone())));
    };
    if skip != Skip::Camera {
        set("model", &f.cameras);
    }
    if skip != Skip::Lens {
        set("lens", &f.lenses);
    }
    if skip != Skip::Date {
        if f.no_date {
            sql.clauses.push("date_taken IS NULL".into());
        }
        if let Some(d) = f.date_from.as_deref().filter(|d| valid_date(d)) {
            sql.clauses.push("date_taken >= ?".into());
            sql.params.push(Value::Text(format!("{d} 00:00:00")));
        }
        if let Some(d) = f.date_to.as_deref().filter(|d| valid_date(d)) {
            sql.clauses.push("date_taken <= ?".into());
            sql.params.push(Value::Text(format!("{d} 23:59:59")));
        }
    }
    for field in Field::ALL {
        if skip == Skip::Exposure(field) {
            continue;
        }
        let r = field.range(f);
        // Small tolerance: values are compared as shown (rounded).
        if let Some(min) = r.min {
            sql.clauses.push(format!("{} >= ?", field.expr()));
            sql.params.push(Value::Real(min - 1e-9));
        }
        if let Some(max) = r.max {
            sql.clauses.push(format!("{} <= ?", field.expr()));
            sql.params.push(Value::Real(max + 1e-9));
        }
    }
    let text = f.text.trim();
    if !text.is_empty() {
        let like = format!("%{}%", escape_like(text));
        sql.clauses.push(
            "(path LIKE ? ESCAPE '\\' OR EXISTS (SELECT 1 FROM tags t WHERE t.photo_id = photos.id \
             AND (t.value LIKE ? ESCAPE '\\' OR t.name LIKE ? ESCAPE '\\')))"
                .into(),
        );
        sql.params.extend([
            Value::Text(like.clone()),
            Value::Text(like.clone()),
            Value::Text(like),
        ]);
    }
    sql
}

/// `YYYY-MM-DD` with plausible numbers.
pub fn valid_date(d: &str) -> bool {
    let b = d.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
        && (1..=12).contains(&d[5..7].parse::<u32>().unwrap_or(0))
        && (1..=31).contains(&d[8..10].parse::<u32>().unwrap_or(0))
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars().take(200) {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

impl Library {
    /// Photos matching `filter` in a folder (or everywhere), sorted.
    pub fn filtered(
        &self,
        folder: Option<(&Path, bool)>,
        filter: &Filter,
        sort: Sort,
    ) -> rusqlite::Result<Vec<GridItem>> {
        let sql = conditions(folder, filter, Skip::None);
        let order = match sort {
            Sort::DateTaken => "date_taken IS NULL, date_taken DESC, path",
            Sort::Name | Sort::DateAdded => "added DESC, path",
        };
        let q = format!(
            "SELECT path, size, mtime, missing, date_taken FROM photos
             WHERE {} ORDER BY {order} LIMIT {}",
            sql.where_(),
            super::query::MAX_LISTED
        );
        let mut st = self.conn.prepare_cached(&q)?;
        let mut items: Vec<GridItem> = st
            .query_map(rusqlite::params_from_iter(sql.params.iter()), |r| {
                Ok(GridItem {
                    path: PathBuf::from(r.get::<_, String>(0)?),
                    size: r.get::<_, i64>(1)? as u64,
                    mtime: r.get(2)?,
                    missing: r.get(3)?,
                    date_taken: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        if sort == Sort::Name {
            items.sort_by_cached_key(|i| {
                i.path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_lowercase())
                    .unwrap_or_default()
            });
        }
        Ok(items)
    }

    /// Counts for every filter choice, given the rest of the filter.
    pub fn facets(&self, folder: Option<(&Path, bool)>, f: &Filter) -> rusqlite::Result<Facets> {
        let count = |sql: &Sql| -> rusqlite::Result<u64> {
            self.conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM photos WHERE {}", sql.where_()),
                    rusqlite::params_from_iter(sql.params.iter()),
                    |r| r.get::<_, i64>(0),
                )
                .map(|n| n as u64)
        };
        let grouped = |expr: &str, skip: Skip, extra: &str, order: &str| {
            let sql = conditions(folder, f, skip);
            let q = format!(
                "SELECT {expr} AS v, COUNT(*) FROM photos WHERE {} {extra}
                 GROUP BY v ORDER BY {order} LIMIT {MAX_FACET_VALUES}",
                sql.where_()
            );
            let mut st = self.conn.prepare(&q)?;
            st.query_map(rusqlite::params_from_iter(sql.params.iter()), |r| {
                Ok((r.get::<_, Value>(0)?, r.get::<_, i64>(1)? as u64))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        };
        let text = |v: Value| match v {
            Value::Text(s) => s,
            _ => String::new(),
        };
        let mut facets = Facets {
            matching: count(&conditions(folder, f, Skip::None))?,
            in_folder: count(&conditions(folder, &Filter::default(), Skip::None))?,
            ..Default::default()
        };
        facets.cameras = grouped("COALESCE(model, '')", Skip::Camera, "", "2 DESC, 1")?
            .into_iter()
            .map(|(v, n)| (text(v), n))
            .collect();
        facets.lenses = grouped("COALESCE(lens, '')", Skip::Lens, "", "2 DESC, 1")?
            .into_iter()
            .map(|(v, n)| (text(v), n))
            .collect();
        let months = grouped(
            "substr(date_taken, 1, 7)",
            Skip::Date,
            "AND date_taken IS NOT NULL",
            "1 DESC",
        )?;
        for (v, n) in months {
            let ym = text(v);
            let (Some(y), Some(m)) = (
                ym.get(..4).and_then(|y| y.parse::<i32>().ok()),
                ym.get(5..7).and_then(|m| m.parse::<u32>().ok()),
            ) else {
                continue;
            };
            match facets.years.last_mut() {
                Some((year, total, list)) if *year == y => {
                    *total += n;
                    list.push((m, n));
                }
                _ => facets.years.push((y, n, vec![(m, n)])),
            }
        }
        let mut no_date = conditions(folder, f, Skip::Date);
        no_date.clauses.push("date_taken IS NULL".into());
        facets.no_date = count(&no_date)?;
        for field in Field::ALL {
            let values = grouped(
                field.expr(),
                Skip::Exposure(field),
                &format!("AND {} IS NOT NULL", field.expr()),
                "1",
            )?
            .into_iter()
            .filter_map(|(v, n)| match v {
                Value::Real(x) => Some((x, n)),
                Value::Integer(x) => Some((x as f64, n)),
                _ => None,
            })
            .collect();
            facets.exposure.push((field, values));
        }
        Ok(facets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::library::PhotoRecord;
    use std::path::PathBuf;

    #[allow(clippy::too_many_arguments)]
    fn photo(
        lib: &mut Library,
        path: &str,
        model: Option<&str>,
        lens: Option<&str>,
        date: Option<&str>,
        iso: f64,
        aperture: f64,
        shutter: f64,
        tags: &[(&str, &str)],
    ) {
        lib.record(&PhotoRecord {
            path: PathBuf::from(path),
            size: 1,
            mtime: 1,
            format: "JPEG".into(),
            make: None,
            model: model.map(Into::into),
            lens: lens.map(Into::into),
            date_taken: date.map(Into::into),
            iso: Some(iso),
            aperture: Some(aperture),
            shutter: Some(shutter),
            focal_length: Some(50.0),
            tags: tags
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect(),
        })
        .unwrap();
    }

    fn sample() -> Library {
        let mut lib = Library::in_memory();
        let l = &mut lib;
        photo(
            l,
            "/a/1.jpg",
            Some("X-T3"),
            Some("XF56"),
            Some("2024-03-05 10:00:00"),
            160.0,
            1.2,
            0.004,
            &[("Software", "Capture One")],
        );
        photo(
            l,
            "/a/2.jpg",
            Some("X-T3"),
            Some("XF23"),
            Some("2024-07-01 10:00:00"),
            800.0,
            2.0,
            0.01,
            &[("FilmMode", "Velvia")],
        );
        photo(
            l,
            "/a/3.jpg",
            Some("GFX100S"),
            Some("GF45-100"),
            Some("2023-12-31 23:59:59"),
            100.0,
            8.0,
            0.5,
            &[],
        );
        photo(
            l,
            "/b/4.jpg",
            None,
            None,
            None,
            3200.0,
            2.8,
            0.004,
            &[("Comment", "50% off_sale")],
        );
        lib
    }

    fn names(items: Vec<GridItem>) -> Vec<String> {
        let mut v: Vec<String> = items
            .iter()
            .map(|i| i.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn run(lib: &Library, f: &Filter) -> Vec<String> {
        names(lib.filtered(None, f, Sort::Name).unwrap())
    }

    #[test]
    fn each_filter_type() {
        let lib = sample();
        let mut f = Filter::default();
        assert_eq!(run(&lib, &f).len(), 4);

        f.cameras.insert("X-T3".into());
        assert_eq!(run(&lib, &f), ["1.jpg", "2.jpg"]);
        f.cameras.insert(String::new()); // Unknown
        assert_eq!(run(&lib, &f), ["1.jpg", "2.jpg", "4.jpg"]);

        let mut f = Filter::default();
        f.lenses.insert(String::new());
        assert_eq!(run(&lib, &f), ["4.jpg"]);

        let mut f = Filter {
            date_from: Some("2024-01-01".into()),
            date_to: Some("2024-03-31".into()),
            ..Default::default()
        };
        assert_eq!(run(&lib, &f), ["1.jpg"]);
        f.date_from = Some("2023-12-31".into());
        f.date_to = Some("2023-12-31".into());
        assert_eq!(run(&lib, &f), ["3.jpg"], "to-date is inclusive");
        let f = Filter {
            no_date: true,
            ..Default::default()
        };
        assert_eq!(run(&lib, &f), ["4.jpg"]);

        let f = Filter {
            iso: Range {
                min: Some(160.0),
                max: Some(800.0),
            },
            ..Default::default()
        };
        assert_eq!(run(&lib, &f), ["1.jpg", "2.jpg"]);
        let f = Filter {
            aperture: Range {
                min: None,
                max: Some(2.0),
            },
            ..Default::default()
        };
        assert_eq!(run(&lib, &f), ["1.jpg", "2.jpg"]);
        let f = Filter {
            shutter: Range {
                min: Some(0.004),
                max: Some(0.004),
            },
            ..Default::default()
        };
        assert_eq!(run(&lib, &f), ["1.jpg", "4.jpg"]);

        for (text, want) in [
            ("velvia", vec!["2.jpg"]),
            ("capture", vec!["1.jpg"]),
            ("software", vec!["1.jpg"]),
            ("3.jpg", vec!["3.jpg"]),
            ("50%", vec!["4.jpg"]),
            ("_", vec!["4.jpg"]),
            ("%", vec!["4.jpg"]),
            ("nothing like this", vec![]),
        ] {
            let f = Filter {
                text: text.into(),
                ..Default::default()
            };
            assert_eq!(run(&lib, &f), want, "search {text:?}");
        }
    }

    #[test]
    fn filters_combine_and_facets_count_the_others() {
        let lib = sample();
        let mut f = Filter::default();
        f.cameras.insert("X-T3".into());
        f.iso.min = Some(200.0);
        assert_eq!(run(&lib, &f), ["2.jpg"]);

        let fac = lib.facets(None, &f).unwrap();
        assert_eq!((fac.matching, fac.in_folder), (1, 4));
        // Camera counts ignore the camera filter but apply ISO >= 200.
        assert!(fac.cameras.contains(&("X-T3".into(), 1)));
        assert!(fac.cameras.contains(&(String::new(), 1)));
        assert!(!fac.cameras.iter().any(|(c, _)| c == "GFX100S"));
        // ISO values ignore the ISO filter but apply the camera filter.
        let iso = &fac
            .exposure
            .iter()
            .find(|(x, _)| *x == Field::Iso)
            .unwrap()
            .1;
        assert_eq!(iso, &vec![(160.0, 1), (800.0, 1)]);
        assert_eq!(fac.years.len(), 1);
        assert_eq!(fac.years[0].0, 2024);
        assert_eq!(fac.years[0].2, vec![(7, 1)]);

        let all = lib.facets(None, &Filter::default()).unwrap();
        assert_eq!(all.no_date, 1);
        assert_eq!(
            all.years.iter().map(|y| y.0).collect::<Vec<_>>(),
            [2024, 2023]
        );
        // Folder restriction applies to everything.
        let b = lib
            .facets(Some((Path::new("/b"), false)), &Filter::default())
            .unwrap();
        assert_eq!((b.matching, b.in_folder), (1, 1));
    }

    #[test]
    fn filtering_5000_photos_is_quick() {
        let mut lib = Library::in_memory();
        let tags: Vec<(String, String)> = (0..200)
            .map(|i| (format!("Tag{i}"), format!("value {i}")))
            .collect();
        for i in 0..5000 {
            lib.record(&PhotoRecord {
                path: PathBuf::from(format!("/lib/{}/{i}.raf", i % 50)),
                size: 1,
                mtime: 1,
                format: "RAF".into(),
                model: Some(format!("Cam {}", i % 7)),
                lens: Some(format!("Lens {}", i % 13)),
                date_taken: Some(format!(
                    "20{:02}-{:02}-01 10:00:00",
                    10 + i % 15,
                    1 + i % 12
                )),
                iso: Some(f64::from(100 * (1 + i % 32))),
                aperture: Some(1.4 + f64::from(i % 10)),
                shutter: Some(1.0 / f64::from(1 + i % 4000)),
                focal_length: Some(f64::from(10 + i % 300)),
                tags: tags.clone(),
                ..Default::default()
            })
            .unwrap();
        }
        let mut f = Filter::default();
        f.cameras.insert("Cam 3".into());
        f.iso.min = Some(400.0);
        f.text = "value 19".into();
        let t = std::time::Instant::now();
        let items = lib.filtered(None, &f, Sort::DateTaken).unwrap();
        let facets = lib.facets(None, &f).unwrap();
        let took = t.elapsed();
        assert!(!items.is_empty());
        assert_eq!(facets.matching as usize, items.len());
        eprintln!("filter + facets over 5000 photos / 1M tags: {took:?}");
        // Generous for unoptimized test builds; release is far quicker.
        assert!(took < std::time::Duration::from_secs(5), "{took:?}");
    }

    #[test]
    fn formats_like_a_photographer() {
        assert_eq!(Field::Iso.format(400.0), "ISO 400");
        assert_eq!(Field::Aperture.format(2.8), "f/2.8");
        assert_eq!(Field::Aperture.format(8.0), "f/8");
        assert_eq!(Field::Shutter.format(0.004), "1/250 s");
        assert_eq!(Field::Shutter.format(0.5), "0.5 s");
        assert_eq!(Field::Shutter.format(30.0), "30 s");
        assert_eq!(Field::Focal.format(50.0), "50 mm");
    }

    #[test]
    fn validates_dates_and_escapes_like() {
        assert!(valid_date("2024-03-01"));
        assert!(!valid_date("2024-13-01"));
        assert!(!valid_date("2024-3-1"));
        assert!(!valid_date("'; DROP--"));
        assert_eq!(escape_like("50%_a\\b"), "50\\%\\_a\\\\b");
    }
}
