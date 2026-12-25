//! Catalogs an admin defines as a TMDB discover query (the TMDB addon's
//! `discover_catalogs` option), and the yearly window any catalog can be in
//! season for. Shared by the server, which imports them, and the dashboard,
//! which edits them, so both read and check them the same way.

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fmt, str::FromStr};

/// Addon config key holding the discover catalog definitions.
pub const DISCOVER_CATALOGS_KEY: &str = "discover_catalogs";
/// Local catalog id prefix of a discover catalog, so a definition can never
/// shadow a built-in catalog.
pub const DISCOVER_ID_PREFIX: &str = "discover:";
/// TMDB serves discover pages 1 to 500 only.
pub const TMDB_LAST_PAGE: u32 = 500;
/// A library-only catalog stops paging after this many pages in a row
/// without a library match, unless set per catalog.
pub const DEFAULT_MAX_EMPTY_PAGES: u32 = 5;

/// A day of the year as month and day, written `MM-DD`. February 29 is
/// allowed; in other years a window that ends on it ends on February 28.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct MonthDay {
    month: u32,
    day: u32,
}

impl MonthDay {
    /// `None` for a day that is in no year (`02-30`, `13-01`).
    pub fn new(month: u32, day: u32) -> Option<Self> {
        // 2000 is a leap year, so February 29 is valid here.
        NaiveDate::from_ymd_opt(2000, month, day)?;
        Some(Self { month, day })
    }

    pub fn of(date: NaiveDate) -> Self {
        Self {
            month: date.month(),
            day: date.day(),
        }
    }

    pub fn month(&self) -> u32 {
        self.month
    }

    pub fn day(&self) -> u32 {
        self.day
    }
}

impl FromStr for MonthDay {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || format!("'{s}' is not a day of the year (MM-DD)");
        let (month, day) = s
            .trim()
            .split_once('-')
            .ok_or_else(invalid)?;
        let month: u32 = month
            .parse()
            .map_err(|_| invalid())?;
        let day: u32 = day
            .parse()
            .map_err(|_| invalid())?;
        Self::new(month, day).ok_or_else(invalid)
    }
}

impl TryFrom<String> for MonthDay {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl fmt::Display for MonthDay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}-{:02}", self.month, self.day)
    }
}

impl From<MonthDay> for String {
    fn from(d: MonthDay) -> Self {
        d.to_string()
    }
}

/// The days of every year from `from` to `to`, both included. A window whose
/// `to` comes before its `from` runs over the new year (`12-15` to `01-06`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct YearlyWindow {
    pub from: MonthDay,
    pub to: MonthDay,
}

impl YearlyWindow {
    pub fn contains(&self, date: NaiveDate) -> bool {
        let day = MonthDay::of(date);
        if self.from <= self.to {
            self.from <= day && day <= self.to
        } else {
            day >= self.from || day <= self.to
        }
    }

    /// Whether the window runs over the new year.
    pub fn wraps(&self) -> bool {
        self.to < self.from
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiscoverKind {
    #[default]
    Movie,
    Series,
}

/// One catalog defined as a TMDB discover query. List filters take TMDB's
/// own syntax: `,` for all of, `|` for any of (`"182804|244147"`). Its item
/// cap and yearly window are catalog settings, like any other catalog's.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoverCatalog {
    /// Stable id; changing it starts a new catalog.
    pub id: String,
    pub name: String,
    pub kind: DiscoverKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_keywords: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub without_keywords: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_genres: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub without_genres: Option<String>,
    /// Series only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_networks: Option<String>,
    /// Series only: TMDB show types, `0` Documentary, `1` News, `2`
    /// Miniseries, `3` Reality, `4` Scripted, `5` Talk Show, `6` Video.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_companies: Option<String>,
    /// Movies only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_people: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_origin_country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_original_language: Option<String>,
    /// Movies only: release dates (and popularity) of this country.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Country whose streaming offers `with_watch_providers` and
    /// `with_watch_monetization_types` refer to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_watch_providers: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_watch_monetization_types: Option<String>,
    /// First release (movies) or first air date (series) on or after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_from: Option<NaiveDate>,
    /// First release or first air date on or before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_to: Option<NaiveDate>,
    /// Released in the last N days, counted from each refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_within_days: Option<u32>,
    /// Released more than N days ago, counted from each refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_before_days: Option<u32>,
    /// TMDB sort, `popularity.desc` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vote_count_min: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vote_count_max: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vote_average_min: Option<f32>,
    /// Runtime in minutes (series: episode runtime).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_min: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_max: Option<u32>,
    /// Most TMDB pages (20 titles each) one refresh reads, all 500 when
    /// unset. Paging stops earlier once the catalog's cap is reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pages: Option<u32>,
    /// Keep only titles already in the library, never add new ones.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub library_only: bool,
    /// With `library_only`: stop after this many pages in a row without a
    /// library match (default 5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_empty_pages: Option<u32>,
}

/// Reads the definitions from the option's value: JSON text (as the
/// dashboard stores it) or an array. A blank value has none. Every
/// definition is checked, so a mistake is reported instead of a catalog
/// silently going missing.
pub fn parse_discover_catalogs(
    value: Option<&serde_json::Value>,
) -> Result<Vec<DiscoverCatalog>, String> {
    let catalogs: Vec<DiscoverCatalog> = match value {
        None | Some(serde_json::Value::Null) => return Ok(vec![]),
        Some(serde_json::Value::String(s))
            if s.trim()
                .is_empty() =>
        {
            return Ok(vec![]);
        }
        Some(serde_json::Value::String(s)) => {
            serde_json::from_str(s).map_err(|e| e.to_string())?
        }
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| e.to_string())?,
    };
    let mut ids = HashSet::new();
    for c in &catalogs {
        c.check()?;
        if !ids.insert(c.id.as_str()) {
            return Err(format!("discover catalog id '{}' is used twice", c.id));
        }
    }
    Ok(catalogs)
}

/// The option's value for `catalogs`: JSON text, empty for none.
pub fn discover_catalogs_text(catalogs: &[DiscoverCatalog]) -> String {
    if catalogs.is_empty() {
        return String::new();
    }
    serde_json::to_string_pretty(catalogs).unwrap_or_default()
}

/// Whether TMDB reads `s` as a list of ids, `,` and `|` both allowed.
pub fn is_tmdb_id_list(s: &str) -> bool {
    s.split([',', '|'])
        .all(|p| {
            p.trim()
                .parse::<i64>()
                .is_ok()
        })
}

impl DiscoverCatalog {
    /// What is wrong with the definition, if anything.
    pub fn check(&self) -> Result<(), String> {
        let id = &self.id;
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(format!(
                "discover catalog id '{id}' must be letters, digits, '-' or '_'"
            ));
        }
        if self
            .name
            .trim()
            .is_empty()
        {
            return Err(format!("discover catalog '{id}' needs a name"));
        }
        let wrong_kind = match self.kind {
            DiscoverKind::Movie => [
                (
                    "with_networks",
                    self.with_networks
                        .is_some(),
                ),
                (
                    "with_type",
                    self.with_type
                        .is_some(),
                ),
            ]
            .into_iter()
            .find(|(_, set)| *set)
            .map(|(field, _)| format!("{field} is for series only")),
            DiscoverKind::Series => [
                (
                    "with_people",
                    self.with_people
                        .is_some(),
                ),
                (
                    "region",
                    self.region
                        .is_some(),
                ),
            ]
            .into_iter()
            .find(|(_, set)| *set)
            .map(|(field, _)| format!("{field} is for movies only")),
        };
        if let Some(problem) = wrong_kind {
            return Err(format!("discover catalog '{id}': {problem}"));
        }
        for (field, ids) in [
            ("with_keywords", &self.with_keywords),
            ("without_keywords", &self.without_keywords),
            ("with_genres", &self.with_genres),
            ("without_genres", &self.without_genres),
            ("with_networks", &self.with_networks),
            ("with_type", &self.with_type),
            ("with_companies", &self.with_companies),
            ("with_people", &self.with_people),
            ("with_watch_providers", &self.with_watch_providers),
        ] {
            if ids
                .as_deref()
                .is_some_and(|s| !is_tmdb_id_list(s))
            {
                return Err(format!(
                    "discover catalog '{id}': {field} must be TMDB ids joined by ',' or '|'"
                ));
            }
        }
        if let Some(pages) = self.max_pages
            && !(1..=TMDB_LAST_PAGE).contains(&pages)
        {
            return Err(format!(
                "discover catalog '{id}': max_pages must be 1 to {TMDB_LAST_PAGE}"
            ));
        }
        if let Some(pages) = self.max_empty_pages {
            if !self.library_only {
                return Err(format!(
                    "discover catalog '{id}': max_empty_pages needs library_only"
                ));
            }
            if !(1..=TMDB_LAST_PAGE).contains(&pages) {
                return Err(format!(
                    "discover catalog '{id}': max_empty_pages must be 1 to {TMDB_LAST_PAGE}"
                ));
            }
        }
        for (field, min, max) in [
            ("vote_count", self.vote_count_min, self.vote_count_max),
            ("runtime", self.runtime_min, self.runtime_max),
        ] {
            if let (Some(min), Some(max)) = (min, max)
                && min > max
            {
                return Err(format!(
                    "discover catalog '{id}': {field}_min is above {field}_max"
                ));
            }
        }
        if let Some(sort) = &self.sort_by
            && !sort
                .rsplit_once('.')
                .is_some_and(|(field, dir)| {
                    !field.is_empty()
                        && field
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c == '_')
                        && matches!(dir, "asc" | "desc")
                })
        {
            return Err(format!(
                "discover catalog '{id}': sort_by '{sort}' is not a TMDB sort (field.asc|desc)"
            ));
        }
        Ok(())
    }

    /// The catalog's local id within the addon.
    pub fn local_id(&self) -> String {
        format!("{DISCOVER_ID_PREFIX}{}", self.id)
    }

    pub fn max_pages(&self) -> u32 {
        self.max_pages
            .unwrap_or(TMDB_LAST_PAGE)
    }

    pub fn max_empty_pages(&self) -> u32 {
        self.max_empty_pages
            .unwrap_or(DEFAULT_MAX_EMPTY_PAGES)
    }

    /// The TMDB request, without the page. `today` anchors
    /// `released_within_days` and `released_before_days`.
    pub fn query(&self, today: NaiveDate) -> crate::tmdb::DiscoverQuery {
        let date = |d: NaiveDate| {
            d.format("%Y-%m-%d")
                .to_string()
        };
        let from = self
            .released_within_days
            .map(|days| today - chrono::Days::new(days.into()))
            .max(self.released_from)
            .map(date);
        let to = match (
            self.released_before_days
                .map(|days| today - chrono::Days::new(days.into())),
            self.released_to,
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
        .map(date);
        let mut q = crate::tmdb::DiscoverQuery {
            sort_by: Some(
                self.sort_by
                    .clone()
                    .unwrap_or_else(|| "popularity.desc".into()),
            ),
            with_keywords: self
                .with_keywords
                .clone(),
            without_keywords: self
                .without_keywords
                .clone(),
            with_genres: self
                .with_genres
                .clone(),
            without_genres: self
                .without_genres
                .clone(),
            with_networks: self
                .with_networks
                .clone(),
            with_type: self
                .with_type
                .clone(),
            with_companies: self
                .with_companies
                .clone(),
            with_people: self
                .with_people
                .clone(),
            with_origin_country: self
                .with_origin_country
                .clone(),
            with_original_language: self
                .with_original_language
                .clone(),
            region: self
                .region
                .clone(),
            watch_region: self
                .watch_region
                .clone(),
            with_watch_providers: self
                .with_watch_providers
                .clone(),
            with_watch_monetization_types: self
                .with_watch_monetization_types
                .clone(),
            vote_count_gte: self.vote_count_min,
            vote_count_lte: self.vote_count_max,
            vote_average_gte: self.vote_average_min,
            with_runtime_gte: self.runtime_min,
            with_runtime_lte: self.runtime_max,
            ..Default::default()
        };
        match self.kind {
            DiscoverKind::Movie => {
                q.primary_release_date_gte = from;
                q.primary_release_date_lte = to;
            }
            DiscoverKind::Series => {
                q.first_air_date_gte = from;
                q.first_air_date_lte = to;
            }
        }
        q
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(from: &str, to: &str) -> YearlyWindow {
        YearlyWindow {
            from: from
                .parse()
                .unwrap(),
            to: to
                .parse()
                .unwrap(),
        }
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn window_within_one_year_includes_both_ends() {
        let christmas = window("12-01", "12-26");
        assert!(!christmas.contains(day(2026, 11, 30)));
        assert!(christmas.contains(day(2026, 12, 1)));
        assert!(christmas.contains(day(2026, 12, 26)));
        assert!(!christmas.contains(day(2026, 12, 27)));
        assert!(!christmas.contains(day(2027, 7, 4)));
        assert!(!christmas.wraps());
    }

    #[test]
    fn window_that_wraps_the_year_end_covers_december_and_january() {
        let holidays = window("12-15", "01-06");
        assert!(holidays.wraps());
        assert!(holidays.contains(day(2026, 12, 15)));
        assert!(holidays.contains(day(2026, 12, 31)));
        assert!(holidays.contains(day(2027, 1, 1)));
        assert!(holidays.contains(day(2027, 1, 6)));
        assert!(!holidays.contains(day(2027, 1, 7)));
        assert!(!holidays.contains(day(2026, 12, 14)));
        assert!(!holidays.contains(day(2026, 6, 1)));
    }

    #[test]
    fn single_day_window_and_leap_day() {
        let valentines = window("02-14", "02-14");
        assert!(valentines.contains(day(2027, 2, 14)));
        assert!(!valentines.contains(day(2027, 2, 15)));
        let to_leap_day = window("02-20", "02-29");
        assert!(to_leap_day.contains(day(2027, 2, 28)));
        assert!(to_leap_day.contains(day(2028, 2, 29)));
        assert!(!to_leap_day.contains(day(2027, 3, 1)));
    }

    #[test]
    fn month_day_parses_and_rejects() {
        assert_eq!(
            "1-5"
                .parse::<MonthDay>()
                .unwrap()
                .to_string(),
            "01-05"
        );
        for bad in ["13-01", "02-30", "00-10", "12", "ab-cd", "04-31"] {
            assert!(
                bad.parse::<MonthDay>()
                    .is_err(),
                "{bad} must not parse"
            );
        }
        let w: YearlyWindow =
            serde_json::from_value(serde_json::json!({"from": "10-01", "to": "11-02"}))
                .unwrap();
        assert_eq!(w, window("10-01", "11-02"));
        assert!(
            serde_json::from_value::<YearlyWindow>(
                serde_json::json!({"from": "10-41", "to": "11-02"})
            )
            .is_err()
        );
    }

    #[test]
    fn definitions_parse_from_text_or_an_array_and_are_checked() {
        let one = serde_json::json!([{"id": "xmas", "name": "Christmas", "kind": "movie",
                                      "with_keywords": "207317", "library_only": true}]);
        let parsed = parse_discover_catalogs(Some(&one)).unwrap();
        assert_eq!(parsed[0].local_id(), "discover:xmas");
        let text = serde_json::Value::String(discover_catalogs_text(&parsed));
        assert_eq!(parse_discover_catalogs(Some(&text)).unwrap(), parsed);
        assert!(
            parse_discover_catalogs(Some(&serde_json::Value::String(" ".into())))
                .unwrap()
                .is_empty()
        );

        for bad in [
            serde_json::json!([{"id": "a b", "name": "x", "kind": "movie"}]),
            serde_json::json!([{"id": "a", "name": " ", "kind": "movie"}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie", "with_networks": "213"}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "series", "with_people": "1"}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie", "with_keywords": "xmas"}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie",
                                "vote_count_min": 900, "vote_count_max": 30}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie", "max_pages": 501}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie", "max_empty_pages": 3}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie", "sort_by": "popularity"}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie", "cap": 10}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie"},
                               {"id": "a", "name": "y", "kind": "series"}]),
        ] {
            assert!(
                parse_discover_catalogs(Some(&bad)).is_err(),
                "{bad} must be rejected"
            );
        }
    }
}
