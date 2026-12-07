//! Editor for the TMDB addon's discover catalogs: a list of catalogs and a
//! form for each, with TMDB pickers for the ids its filters take. The option
//! is still stored as the JSON text the server parses and validates.

use std::collections::{HashMap, HashSet};

use dioxus::prelude::*;
use remux_sdks::remux::{
    GetTmdbGenres, GetTmdbNames, GetTmdbWatchProviders, SearchTmdb, TmdbEntity,
    TmdbMedia, TmdbNamedId,
};
use serde::{Deserialize, Serialize};

use crate::{
    components::{ErrorAlert, ToggleRow},
    state::{browser_metadata_country_code, AppState},
};

// ── Model ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Movie,
    Series,
}

impl Kind {
    fn media(self) -> TmdbMedia {
        match self {
            Self::Movie => TmdbMedia::Movie,
            Self::Series => TmdbMedia::Series,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Movie => "Movies",
            Self::Series => "Series",
        }
    }
}

/// Days of the year, `MM-DD`; `to` before `from` runs over the new year.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub from: String,
    pub to: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// One catalog as the server's `DiscoverCatalog` reads it. Fields without an
/// input here are kept as they are in `other`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Catalog {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_keywords: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub without_keywords: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_genres: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub without_genres: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_networks: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_companies: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_people: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_origin_country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_original_language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_watch_providers: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_watch_monetization_types: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_within_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_before_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vote_count_min: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vote_count_max: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vote_average_min: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_min: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_max: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pages: Option<u32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub library_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_empty_pages: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<Window>,
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

/// TMDB serves discover pages 1 to 500 only.
const TMDB_LAST_PAGE: u32 = 500;

impl Catalog {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            library_only: true,
            ..Default::default()
        }
    }

    /// Switches the kind and drops what the new kind does not take: the
    /// fields the server rejects on it, the genres (movie and series genres
    /// have their own ids) and a sort of the other kind.
    pub fn set_kind(&mut self, kind: Kind) {
        if kind == self.kind {
            return;
        }
        self.kind = kind;
        self.with_genres = None;
        self.without_genres = None;
        match kind {
            Kind::Movie => {
                self.with_networks = None;
                self.with_type = None;
            }
            Kind::Series => {
                self.with_people = None;
                self.region = None;
            }
        }
        if self
            .sort_by
            .as_deref()
            .is_some_and(|s| {
                sorts(Kind::Movie)
                    .iter()
                    .chain(sorts(Kind::Series))
                    .any(|(v, _)| *v == s)
            })
            && !self
                .sort_by
                .as_deref()
                .is_some_and(|s| {
                    sorts(kind)
                        .iter()
                        .any(|(v, _)| *v == s)
                })
        {
            self.sort_by = None;
        }
    }

    /// Trims the text fields and drops the empty ones.
    fn normalize(&mut self) {
        self.id = self
            .id
            .trim()
            .to_string();
        self.name = self
            .name
            .trim()
            .to_string();
        for field in [
            &mut self.with_keywords,
            &mut self.without_keywords,
            &mut self.with_genres,
            &mut self.without_genres,
            &mut self.with_networks,
            &mut self.with_type,
            &mut self.with_companies,
            &mut self.with_people,
            &mut self.with_origin_country,
            &mut self.with_original_language,
            &mut self.region,
            &mut self.watch_region,
            &mut self.with_watch_providers,
            &mut self.with_watch_monetization_types,
            &mut self.released_from,
            &mut self.released_to,
            &mut self.sort_by,
        ] {
            *field = field
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
        if !self.library_only {
            self.max_empty_pages = None;
        }
    }

    /// The checks the server makes on save, so most mistakes show here
    /// first; the server stays the judge.
    pub fn problem(&self, taken_ids: &[String]) -> Option<String> {
        if self
            .name
            .trim()
            .is_empty()
        {
            return Some("The catalog needs a name.".into());
        }
        let id = self
            .id
            .trim();
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Some("The id must be letters, digits, '-' or '_'.".into());
        }
        if taken_ids
            .iter()
            .any(|t| t == id)
        {
            return Some(format!("Another catalog already has the id '{id}'."));
        }
        for (field, min, max) in [
            ("vote count", self.vote_count_min, self.vote_count_max),
            ("runtime", self.runtime_min, self.runtime_max),
        ] {
            if let (Some(min), Some(max)) = (min, max) {
                if min > max {
                    return Some(format!("The minimum {field} is above the maximum."));
                }
            }
        }
        for (field, pages) in [
            ("Max pages", self.max_pages),
            ("Max empty pages", self.max_empty_pages),
        ] {
            if pages.is_some_and(|p| !(1..=TMDB_LAST_PAGE).contains(&p)) {
                return Some(format!("{field} must be 1 to {TMDB_LAST_PAGE}."));
            }
        }
        if self
            .cap
            .is_some_and(|c| c < 1)
        {
            return Some("The cap must be at least 1.".into());
        }
        for (field, ids) in [
            ("Keywords", &self.with_keywords),
            ("Excluded keywords", &self.without_keywords),
            ("Genres", &self.with_genres),
            ("Excluded genres", &self.without_genres),
            ("Companies", &self.with_companies),
            ("Networks", &self.with_networks),
            ("People", &self.with_people),
            ("Watch providers", &self.with_watch_providers),
        ] {
            if ids
                .as_deref()
                .is_some_and(|s| !is_id_list(s))
            {
                return Some(format!("{field} must be TMDB ids joined by ',' or '|'."));
            }
        }
        None
    }

    fn window_label(&self) -> String {
        self.window
            .as_ref()
            .map_or_else(|| "All year".to_string(), window_label)
    }
}

/// Whether TMDB reads `s` as a list of ids, mixed separators included.
fn is_id_list(s: &str) -> bool {
    s.split([',', '|'])
        .all(|p| {
            p.trim()
                .parse::<i64>()
                .is_ok()
        })
}

/// The catalogs in the option's value: JSON text, or an array when the
/// config was written by hand. A blank value has none.
pub fn parse_catalogs(
    value: Option<&serde_json::Value>,
) -> Result<Vec<Catalog>, String> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(vec![]),
        Some(serde_json::Value::String(s))
            if s.trim()
                .is_empty() =>
        {
            Ok(vec![])
        }
        Some(serde_json::Value::String(s)) => {
            serde_json::from_str(s).map_err(|e| e.to_string())
        }
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| e.to_string()),
    }
}

/// The option's value for `catalogs`, empty text for none.
pub fn catalogs_text(catalogs: &[Catalog]) -> String {
    if catalogs.is_empty() {
        return String::new();
    }
    serde_json::to_string_pretty(catalogs).unwrap_or_default()
}

/// An id made from a name: lower case letters and digits, `-` between words.
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-');
    if out.is_empty() {
        "catalog".to_string()
    } else {
        out.to_string()
    }
}

/// `base`, or `base-2`, `base-3`… when another catalog has it.
pub fn unique_id(base: &str, taken: &[String]) -> String {
    if !taken
        .iter()
        .any(|t| t == base)
    {
        return base.to_string();
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|id| !taken.contains(id))
        .unwrap_or_default()
}

/// A TMDB id list, `,` for all of, `|` for any of.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IdList {
    pub ids: Vec<i64>,
    pub any: bool,
}

impl IdList {
    /// `None` for text the picker cannot show as one list: mixed
    /// separators or something other than ids.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.is_empty() {
            return Some(Self::default());
        }
        let any = s.contains('|');
        if any && s.contains(',') {
            return None;
        }
        let ids = s
            .split([',', '|'])
            .map(|p| {
                p.trim()
                    .parse::<i64>()
                    .ok()
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self { ids, any })
    }

    pub fn format(&self) -> Option<String> {
        if self
            .ids
            .is_empty()
        {
            return None;
        }
        let sep = if self.any { "|" } else { "," };
        Some(
            self.ids
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(sep),
        )
    }
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Days in a month of a leap year: February 29 is a valid window end.
pub fn days_in_month(month: u32) -> u32 {
    match month {
        2 => 29,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

pub fn parse_month_day(s: &str) -> Option<(u32, u32)> {
    let (m, d) = s
        .trim()
        .split_once('-')?;
    let (m, d) = (
        m.parse()
            .ok()?,
        d.parse()
            .ok()?,
    );
    ((1..=12).contains(&m) && (1..=days_in_month(m)).contains(&d)).then_some((m, d))
}

pub fn month_day(month: u32, day: u32) -> String {
    format!("{month:02}-{day:02}")
}

pub fn window_label(w: &Window) -> String {
    let fmt = |s: &str| {
        parse_month_day(s).map_or_else(
            || s.to_string(),
            |(m, d)| format!("{} {d}", MONTHS[m as usize - 1]),
        )
    };
    let wraps = matches!(
        (parse_month_day(&w.from), parse_month_day(&w.to)),
        (Some(from), Some(to)) if to < from
    );
    format!(
        "{} – {}{}",
        fmt(&w.from),
        fmt(&w.to),
        if wraps { " (over the new year)" } else { "" }
    )
}

/// This month, first to last day, for a new window.
fn this_month_window() -> Window {
    let month = js_sys::Date::new_0().get_month() + 1;
    Window {
        from: month_day(month, 1),
        to: month_day(
            month,
            days_in_month(month).min(if month == 2 { 28 } else { 31 }),
        ),
    }
}

/// TMDB sorts a catalog can pick; unset means the first.
pub fn sorts(kind: Kind) -> &'static [(&'static str, &'static str)] {
    match kind {
        Kind::Movie => &[
            ("popularity.desc", "Most popular"),
            ("vote_average.desc", "Highest rated"),
            ("vote_count.desc", "Most votes"),
            ("primary_release_date.desc", "Newest"),
            ("primary_release_date.asc", "Oldest"),
            ("revenue.desc", "Highest revenue"),
            ("title.asc", "Title A–Z"),
        ],
        Kind::Series => &[
            ("popularity.desc", "Most popular"),
            ("vote_average.desc", "Highest rated"),
            ("vote_count.desc", "Most votes"),
            ("first_air_date.desc", "Newest"),
            ("first_air_date.asc", "Oldest"),
            ("name.asc", "Name A–Z"),
        ],
    }
}

/// TMDB show types (`with_type`).
const SHOW_TYPES: &[(i64, &str)] = &[
    (0, "Documentary"),
    (1, "News"),
    (2, "Miniseries"),
    (3, "Reality"),
    (4, "Scripted"),
    (5, "Talk Show"),
    (6, "Video"),
];

const MONETIZATION_TYPES: &[(&str, &str)] = &[
    ("flatrate", "Subscription"),
    ("free", "Free"),
    ("ads", "With ads"),
    ("rent", "Rent"),
    ("buy", "Buy"),
];

/// Common TMDB networks; TMDB has no network search, any other is added
/// by id.
const NETWORKS: &[(i64, &str)] = &[
    (213, "Netflix"),
    (1024, "Prime Video"),
    (2739, "Disney+"),
    (2552, "Apple TV"),
    (453, "Hulu"),
    (49, "HBO"),
    (3186, "HBO Max"),
    (4330, "Paramount+"),
    (3353, "Peacock"),
    (1112, "Crunchyroll"),
    (174, "AMC"),
    (88, "FX"),
    (67, "Showtime"),
    (318, "STARZ"),
    (2, "ABC"),
    (6, "NBC"),
    (16, "CBS"),
    (19, "FOX"),
    (71, "The CW"),
    (14, "PBS"),
    (30, "USA Network"),
    (41, "TNT"),
    (77, "Syfy"),
    (47, "Comedy Central"),
    (80, "Adult Swim"),
    (56, "Cartoon Network"),
    (13, "Nickelodeon"),
    (54, "Disney Channel"),
    (43, "National Geographic"),
    (64, "Discovery"),
    (65, "History"),
    (4, "BBC One"),
    (332, "BBC Two"),
    (9, "ITV1"),
    (26, "Channel 4"),
    (1063, "Sky Atlantic"),
    (31, "ZDF"),
    (308, "Das Erste"),
];

/// The options matching `query` (case-insensitive), chosen ones left out.
pub fn filter_options(
    all: impl IntoIterator<Item = (i64, String)>,
    query: &str,
    chosen: &[i64],
) -> Vec<(i64, String)> {
    let query = query
        .trim()
        .to_lowercase();
    all.into_iter()
        .filter(|(id, name)| {
            !chosen.contains(id)
                && (query.is_empty()
                    || name
                        .to_lowercase()
                        .contains(&query))
        })
        .take(50)
        .collect()
}

// ── Session caches ──────────────────────────────────────────────────────

/// Names of searched or looked up ids.
static NAMES: GlobalSignal<HashMap<(TmdbEntity, i64), String>> =
    Signal::global(HashMap::new);
/// Ids whose name was asked for, so each is asked once.
static REQUESTED: GlobalSignal<HashSet<(TmdbEntity, i64)>> =
    Signal::global(HashSet::new);
/// Genre and watch provider lists by [`Source::list_key`].
static LISTS: GlobalSignal<HashMap<String, Vec<TmdbNamedId>>> =
    Signal::global(HashMap::new);
static LOADING: GlobalSignal<HashSet<String>> = Signal::global(HashSet::new);

/// Where a picker finds its options.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// TMDB search by name.
    Search(TmdbEntity),
    /// [`NETWORKS`], or any network by id.
    Networks,
    Genres(TmdbMedia),
    /// The providers of one region, or of all.
    Providers(TmdbMedia, Option<String>),
    Fixed(&'static [(i64, &'static str)]),
}

impl Source {
    fn list_key(&self) -> Option<String> {
        match self {
            Self::Genres(media) => Some(format!("genres:{media}")),
            Self::Providers(media, region) => Some(format!(
                "providers:{media}:{}",
                region
                    .as_deref()
                    .unwrap_or_default()
            )),
            _ => None,
        }
    }

    /// The entity whose names are looked up one by one.
    fn entity(&self) -> Option<TmdbEntity> {
        match self {
            Self::Search(entity) => Some(*entity),
            Self::Networks => Some(TmdbEntity::Network),
            _ => None,
        }
    }

    fn label(
        &self,
        id: i64,
        names: &HashMap<(TmdbEntity, i64), String>,
        lists: &HashMap<String, Vec<TmdbNamedId>>,
    ) -> Option<String> {
        let fixed = |list: &[(i64, &str)]| {
            list.iter()
                .find(|(i, _)| *i == id)
                .map(|(_, n)| n.to_string())
        };
        match self {
            Self::Fixed(list) => fixed(list),
            Self::Networks => names
                .get(&(TmdbEntity::Network, id))
                .cloned()
                .or_else(|| fixed(NETWORKS)),
            Self::Search(entity) => names
                .get(&(*entity, id))
                .cloned(),
            Self::Genres(_) | Self::Providers(..) => self
                .list_key()
                .and_then(|k| lists.get(&k))
                .and_then(|l| {
                    l.iter()
                        .find(|n| n.id == id)
                })
                .map(|n| {
                    n.name
                        .clone()
                }),
        }
    }
}

/// A provider list region: two letters, else every region's providers.
fn provider_region(region: Option<&str>) -> Option<String> {
    region
        .map(str::trim)
        .filter(|r| {
            r.len() == 2
                && r.chars()
                    .all(|c| c.is_ascii_alphabetic())
        })
        .map(str::to_ascii_uppercase)
}

// ── Editor ──────────────────────────────────────────────────────────────

fn store(
    mut values: Signal<HashMap<String, serde_json::Value>>,
    option_id: &str,
    catalogs: &[Catalog],
) {
    values
        .write()
        .insert(
            option_id.to_string(),
            serde_json::Value::String(catalogs_text(catalogs)),
        );
}

/// The editor for one `discover-catalogs` option in the addon form.
#[component]
pub fn DiscoverCatalogsField(
    option_id: String,
    values: Signal<HashMap<String, serde_json::Value>>,
) -> Element {
    let parsed = parse_catalogs(
        values
            .read()
            .get(&option_id),
    );
    let mut json_mode = use_signal(|| parsed.is_err());
    let mut json_error: Signal<Option<String>> = use_signal(|| {
        parsed
            .clone()
            .err()
    });
    // The catalog being edited: its index (none for a new one) and a
    // counter that remounts the form for every edit.
    let mut editing: Signal<Option<(Option<usize>, u32)>> = use_signal(|| None);
    let mut edits = use_signal(|| 0u32);

    let raw_text = values
        .read()
        .get(&option_id)
        .map(|v| {
            v.as_str()
                .map_or_else(|| v.to_string(), str::to_string)
        })
        .unwrap_or_default();
    let id_json = option_id.clone();

    rsx! {
        div { class: "tab-group",
            button {
                r#type: "button",
                class: if !*json_mode.read() { "tab-btn active" } else { "tab-btn" },
                onclick: move |_| {
                    if !*json_mode.read() {
                        return;
                    }
                    match parse_catalogs(values.read().get(&option_id)) {
                        Ok(_) => {
                            json_error.set(None);
                            json_mode.set(false);
                        }
                        Err(e) => json_error.set(Some(e)),
                    }
                },
                "Catalogs"
            }
            button {
                r#type: "button",
                class: if *json_mode.read() { "tab-btn active" } else { "tab-btn" },
                onclick: move |_| {
                    editing.set(None);
                    json_mode.set(true);
                },
                "JSON (advanced)"
            }
        }
        if *json_mode.read() {
            textarea {
                class: "form-input",
                rows: 10,
                style: "font-family:var(--font-mono);font-size:.75rem",
                oninput: move |e| {
                    values.write().insert(id_json.clone(), serde_json::Value::String(e.value()));
                },
                "{raw_text}"
            }
            if let Some(e) = json_error.read().clone() {
                ErrorAlert { message: format!("Not valid catalog JSON: {e}") }
            }
        } else {
            match (parsed, *editing.read()) {
                (Err(_), _) => rsx! {},
                (Ok(catalogs), Some((index, edit))) => {
                    let initial = index
                        .and_then(|i| catalogs.get(i).cloned())
                        .unwrap_or_else(|| Catalog::new(Kind::Movie));
                    let taken: Vec<String> = catalogs
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| Some(*i) != index)
                        .map(|(_, c)| c.id.clone())
                        .collect();
                    let id_done = option_id.clone();
                    rsx! {
                        CatalogForm {
                            key: "{edit}",
                            initial,
                            taken_ids: taken,
                            is_new: index.is_none(),
                            on_done: move |catalog: Catalog| {
                                let mut catalogs = catalogs.clone();
                                match index {
                                    Some(i) if i < catalogs.len() => catalogs[i] = catalog,
                                    _ => catalogs.push(catalog),
                                }
                                store(values, &id_done, &catalogs);
                                editing.set(None);
                            },
                            on_cancel: move |_| editing.set(None),
                        }
                    }
                }
                (Ok(catalogs), None) => rsx! {
                    if catalogs.is_empty() {
                        div { class: "field-hint", "No discover catalogs yet." }
                    }
                    for (i, c) in catalogs.iter().enumerate() {
                        {
                            let remaining: Vec<Catalog> = catalogs
                                .iter()
                                .enumerate()
                                .filter(|(j, _)| *j != i)
                                .map(|(_, c)| c.clone())
                                .collect();
                            let id_delete = option_id.clone();
                            rsx! {
                                div {
                                    key: "{c.id}",
                                    style: "display:flex;gap:8px;align-items:center;padding:6px 0;border-bottom:1px solid var(--border)",
                                    div { style: "flex:1;min-width:0",
                                        div { style: "font-weight:600;font-size:.85rem", "{c.name}" }
                                        div { class: "field-hint",
                                            "{c.kind.label()} · {c.window_label()}"
                                            if c.library_only { " · library only" }
                                        }
                                    }
                                    button {
                                        r#type: "button",
                                        class: "btn btn-secondary btn-sm",
                                        onclick: move |_| {
                                            let n = *edits.peek() + 1;
                                            edits.set(n);
                                            editing.set(Some((Some(i), n)));
                                        },
                                        "Edit"
                                    }
                                    button {
                                        r#type: "button",
                                        class: "btn btn-ghost btn-sm",
                                        onclick: move |_| store(values, &id_delete, &remaining),
                                        "Delete"
                                    }
                                }
                            }
                        }
                    }
                    div { style: "margin-top:8px",
                        button {
                            r#type: "button",
                            class: "btn btn-secondary btn-sm",
                            onclick: move |_| {
                                let n = *edits.peek() + 1;
                                edits.set(n);
                                editing.set(Some((None, n)));
                            },
                            "+ Add catalog"
                        }
                    }
                },
            }
        }
    }
}

/// The form for one catalog: the common fields first, the rest under
/// Advanced, only the fields that fit the kind.
#[component]
fn CatalogForm(
    initial: Catalog,
    taken_ids: Vec<String>,
    is_new: bool,
    on_done: EventHandler<Catalog>,
    on_cancel: EventHandler,
) -> Element {
    let mut draft = use_signal(|| initial.clone());
    let mut id_follows_name = use_signal(|| is_new);
    let mut advanced = use_signal(|| false);
    let mut error: Signal<Option<String>> = use_signal(|| None);

    let d = draft
        .read()
        .clone();
    let kind = d.kind;
    let media = kind.media();
    let sort_options = sorts(kind);
    let current_sort = d
        .sort_by
        .clone()
        .unwrap_or_default();
    let custom_sort = !current_sort.is_empty()
        && !sort_options
            .iter()
            .any(|(v, _)| *v == current_sort);
    let region_hint = browser_metadata_country_code();
    let providers_source = Source::Providers(
        media,
        provider_region(
            d.watch_region
                .as_deref(),
        ),
    );
    let window = d
        .window
        .clone();
    let wraps = window.as_ref().is_some_and(|w| {
        matches!((parse_month_day(&w.from), parse_month_day(&w.to)), (Some(f), Some(t)) if t < f)
    });
    let taken_name = taken_ids.clone();
    let taken_done = taken_ids.clone();

    rsx! {
        div { style: "border:1px solid var(--border);border-radius:var(--radius-sm);padding:12px",
            div { class: "tab-group",
                for k in [Kind::Movie, Kind::Series] {
                    button {
                        r#type: "button",
                        class: if kind == k { "tab-btn active" } else { "tab-btn" },
                        onclick: move |_| draft.write().set_kind(k),
                        "{k.label()}"
                    }
                }
            }
            div { class: "form-group",
                label { class: "form-label", "Name" }
                input {
                    class: "form-input",
                    r#type: "text",
                    placeholder: "Christmas",
                    value: "{d.name}",
                    oninput: move |e| {
                        let name = e.value();
                        let mut d = draft.write();
                        if *id_follows_name.peek() {
                            d.id = unique_id(&slug(&name), &taken_name);
                        }
                        d.name = name;
                    },
                }
            }
            IdPicker {
                label: "Keywords",
                source: Source::Search(TmdbEntity::Keyword),
                value: d.with_keywords.clone(),
                default_any: true,
                on_change: move |v| draft.write().with_keywords = v,
            }
            IdPicker {
                label: "Genres",
                source: Source::Genres(media),
                value: d.with_genres.clone(),
                on_change: move |v| draft.write().with_genres = v,
            }
            div { class: "form-group",
                label { class: "form-label", "Sort" }
                select {
                    class: "form-input",
                    onchange: move |e| {
                        let v = e.value();
                        draft.write().sort_by = (v != sorts(kind)[0].0 && !v.is_empty()).then_some(v);
                    },
                    for (value , label) in sort_options.iter() {
                        option {
                            value: "{value}",
                            selected: current_sort == *value || (current_sort.is_empty() && *value == sort_options[0].0),
                            "{label}"
                        }
                    }
                    if custom_sort {
                        option { value: "{current_sort}", selected: true, "{current_sort}" }
                    }
                }
                if current_sort == "vote_average.desc" && d.vote_count_min.is_none() {
                    span { class: "field-hint",
                        "Rated sorts favour titles with few votes; set a minimum vote count under Advanced."
                    }
                }
            }
            ToggleRow {
                label: "Library only",
                description: Some("Keep only titles already in the library, never add new ones.".to_string()),
                checked: d.library_only,
                on_change: move |v| {
                    let mut d = draft.write();
                    d.library_only = v;
                    if !v {
                        d.max_empty_pages = None;
                    }
                },
            }
            ToggleRow {
                label: "Part of the year only",
                description: Some("Show the catalog only between two days of every year.".to_string()),
                checked: window.is_some(),
                on_change: move |v: bool| draft.write().window = v.then(this_month_window),
            }
            if let Some(w) = window {
                div { class: "form-group",
                    div { style: "display:flex;gap:12px;align-items:center;flex-wrap:wrap",
                        span { class: "form-label", style: "margin:0", "From" }
                        MonthDayPicker {
                            value: w.from.clone(),
                            on_change: move |v| {
                                if let Some(w) = draft.write().window.as_mut() {
                                    w.from = v;
                                }
                            },
                        }
                        span { class: "form-label", style: "margin:0", "to" }
                        MonthDayPicker {
                            value: w.to.clone(),
                            on_change: move |v| {
                                if let Some(w) = draft.write().window.as_mut() {
                                    w.to = v;
                                }
                            },
                        }
                    }
                    if wraps {
                        span { class: "field-hint", "Runs over the new year." }
                    }
                }
            }

            button {
                r#type: "button",
                class: "btn btn-ghost btn-sm",
                style: "margin:8px 0",
                onclick: move |_| advanced.toggle(),
                if *advanced.read() { "▾ Advanced" } else { "▸ Advanced" }
            }
            if *advanced.read() {
                IdPicker {
                    label: "Exclude keywords",
                    source: Source::Search(TmdbEntity::Keyword),
                    value: d.without_keywords.clone(),
                    default_any: true,
                    on_change: move |v| draft.write().without_keywords = v,
                }
                IdPicker {
                    label: "Exclude genres",
                    source: Source::Genres(media),
                    value: d.without_genres.clone(),
                    default_any: true,
                    on_change: move |v| draft.write().without_genres = v,
                }
                IdPicker {
                    label: "Companies",
                    source: Source::Search(TmdbEntity::Company),
                    value: d.with_companies.clone(),
                    default_any: true,
                    on_change: move |v| draft.write().with_companies = v,
                }
                if kind == Kind::Series {
                    IdPicker {
                        label: "Networks",
                        source: Source::Networks,
                        value: d.with_networks.clone(),
                        default_any: true,
                        hint: "Pick a common network, or type a TMDB network id.".to_string(),
                        on_change: move |v| draft.write().with_networks = v,
                    }
                    IdPicker {
                        label: "Show types",
                        source: Source::Fixed(SHOW_TYPES),
                        value: d.with_type.clone(),
                        default_any: true,
                        on_change: move |v| draft.write().with_type = v,
                    }
                } else {
                    IdPicker {
                        label: "People",
                        source: Source::Search(TmdbEntity::Person),
                        value: d.with_people.clone(),
                        on_change: move |v| draft.write().with_people = v,
                    }
                }
                div { class: "form-group",
                    label { class: "form-label", "Watch region" }
                    input {
                        class: "form-input",
                        r#type: "text",
                        maxlength: 2,
                        placeholder: "{region_hint}",
                        value: "{d.watch_region.clone().unwrap_or_default()}",
                        oninput: move |e| draft.write().watch_region = Some(e.value().to_ascii_uppercase()),
                    }
                    span { class: "field-hint", "Country the watch providers and monetization types refer to." }
                }
                IdPicker {
                    label: "Watch providers",
                    source: providers_source,
                    value: d.with_watch_providers.clone(),
                    default_any: true,
                    on_change: move |v: Option<String>| {
                        let mut d = draft.write();
                        if v.is_some() && d.watch_region.as_deref().is_none_or(|r| r.trim().is_empty()) {
                            let region = browser_metadata_country_code();
                            if !region.is_empty() {
                                d.watch_region = Some(region);
                            }
                        }
                        d.with_watch_providers = v;
                    },
                }
                MonetizationField {
                    value: d.with_watch_monetization_types.clone(),
                    on_change: move |v| draft.write().with_watch_monetization_types = v,
                }
                div { style: "display:grid;grid-template-columns:1fr 1fr;gap:0 12px",
                    TextField {
                        label: "Original language",
                        placeholder: "e.g. es",
                        value: d.with_original_language.clone(),
                        on_change: move |v| draft.write().with_original_language = v,
                    }
                    TextField {
                        label: "Origin country",
                        placeholder: "e.g. MX",
                        value: d.with_origin_country.clone(),
                        on_change: move |v| draft.write().with_origin_country = v,
                    }
                    if kind == Kind::Movie {
                        TextField {
                            label: "Release region",
                            placeholder: "e.g. MX",
                            value: d.region.clone(),
                            on_change: move |v| draft.write().region = v,
                        }
                        div {}
                    }
                    div { class: "form-group",
                        label { class: "form-label", "Released from" }
                        input {
                            class: "form-input",
                            r#type: "date",
                            value: "{d.released_from.clone().unwrap_or_default()}",
                            oninput: move |e| draft.write().released_from = Some(e.value()),
                        }
                    }
                    div { class: "form-group",
                        label { class: "form-label", "Released to" }
                        input {
                            class: "form-input",
                            r#type: "date",
                            value: "{d.released_to.clone().unwrap_or_default()}",
                            oninput: move |e| draft.write().released_to = Some(e.value()),
                        }
                    }
                    NumField {
                        label: "Released in the last … days",
                        initial: d.released_within_days.map(|v| v.to_string()),
                        on_change: move |v: String| draft.write().released_within_days = v.trim().parse().ok(),
                    }
                    NumField {
                        label: "Released more than … days ago",
                        initial: d.released_before_days.map(|v| v.to_string()),
                        on_change: move |v: String| draft.write().released_before_days = v.trim().parse().ok(),
                    }
                    NumField {
                        label: "Min vote count",
                        initial: d.vote_count_min.map(|v| v.to_string()),
                        on_change: move |v: String| draft.write().vote_count_min = v.trim().parse().ok(),
                    }
                    NumField {
                        label: "Max vote count",
                        initial: d.vote_count_max.map(|v| v.to_string()),
                        on_change: move |v: String| draft.write().vote_count_max = v.trim().parse().ok(),
                    }
                    NumField {
                        label: "Min vote average (0–10)",
                        initial: d.vote_average_min.map(|v| v.to_string()),
                        step: "0.1",
                        on_change: move |v: String| draft.write().vote_average_min = v.trim().parse().ok(),
                    }
                    div {}
                    NumField {
                        label: if kind == Kind::Series { "Min episode runtime (min)" } else { "Min runtime (min)" },
                        initial: d.runtime_min.map(|v| v.to_string()),
                        on_change: move |v: String| draft.write().runtime_min = v.trim().parse().ok(),
                    }
                    NumField {
                        label: if kind == Kind::Series { "Max episode runtime (min)" } else { "Max runtime (min)" },
                        initial: d.runtime_max.map(|v| v.to_string()),
                        on_change: move |v: String| draft.write().runtime_max = v.trim().parse().ok(),
                    }
                    NumField {
                        label: "Item cap",
                        initial: d.cap.map(|v| v.to_string()),
                        placeholder: "server default",
                        on_change: move |v: String| draft.write().cap = v.trim().parse().ok(),
                    }
                    NumField {
                        label: "Max TMDB pages (20 titles each)",
                        initial: d.max_pages.map(|v| v.to_string()),
                        placeholder: "{TMDB_LAST_PAGE}",
                        on_change: move |v: String| draft.write().max_pages = v.trim().parse().ok(),
                    }
                    if d.library_only {
                        NumField {
                            label: "Stop after … pages without a library match",
                            initial: d.max_empty_pages.map(|v| v.to_string()),
                            placeholder: "5",
                            on_change: move |v: String| draft.write().max_empty_pages = v.trim().parse().ok(),
                        }
                    }
                }
                div { class: "form-group",
                    label { class: "form-label", "Id" }
                    input {
                        class: "form-input",
                        r#type: "text",
                        value: "{d.id}",
                        oninput: move |e| {
                            id_follows_name.set(false);
                            draft.write().id = e.value();
                        },
                    }
                    span { class: "field-hint",
                        if is_new {
                            "Made from the name. A new id starts a new catalog."
                        } else {
                            "Changing the id starts a new catalog."
                        }
                    }
                }
            }

            if let Some(e) = error.read().clone() {
                ErrorAlert { message: e }
            }
            div { style: "display:flex;gap:8px;justify-content:flex-end;margin-top:8px",
                button {
                    r#type: "button",
                    class: "btn btn-ghost btn-sm",
                    onclick: move |_| on_cancel.call(()),
                    "Cancel"
                }
                button {
                    r#type: "button",
                    class: "btn btn-primary btn-sm",
                    onclick: move |_| {
                        let mut catalog = draft.read().clone();
                        catalog.normalize();
                        match catalog.problem(&taken_done) {
                            Some(p) => error.set(Some(p)),
                            None => on_done.call(catalog),
                        }
                    },
                    "Apply"
                }
            }
            span { class: "field-hint", "Apply the catalog, then save the addon." }
        }
    }
}

/// Month and day selects for one end of a yearly window.
#[component]
fn MonthDayPicker(value: String, on_change: EventHandler<String>) -> Element {
    let (month, day) = parse_month_day(&value).unwrap_or((1, 1));
    rsx! {
        select {
            class: "form-input",
            style: "width:auto",
            onchange: move |e| {
                if let Ok(m) = e.value().parse::<u32>() {
                    on_change.call(month_day(m, day.min(days_in_month(m))));
                }
            },
            for (i , name) in MONTHS.iter().enumerate() {
                option {
                    value: "{i + 1}",
                    selected: month == i as u32 + 1,
                    "{name}"
                }
            }
        }
        select {
            class: "form-input",
            style: "width:auto",
            onchange: move |e| {
                if let Ok(d) = e.value().parse::<u32>() {
                    on_change.call(month_day(month, d));
                }
            },
            for d in 1..=days_in_month(month) {
                option { value: "{d}", selected: day == d, "{d}" }
            }
        }
    }
}

#[component]
fn TextField(
    label: String,
    value: Option<String>,
    #[props(default)] placeholder: String,
    on_change: EventHandler<Option<String>>,
) -> Element {
    rsx! {
        div { class: "form-group",
            label { class: "form-label", "{label}" }
            input {
                class: "form-input",
                r#type: "text",
                placeholder: "{placeholder}",
                value: "{value.clone().unwrap_or_default()}",
                oninput: move |e| {
                    let v = e.value();
                    on_change.call((!v.trim().is_empty()).then_some(v));
                },
            }
        }
    }
}

/// A number input that keeps its own text, so a half typed number such as
/// `6.` is not rewritten while typing.
#[component]
fn NumField(
    label: String,
    initial: Option<String>,
    #[props(default)] placeholder: String,
    #[props(default = "1".to_string())] step: String,
    on_change: EventHandler<String>,
) -> Element {
    let mut text = use_signal(|| {
        initial
            .clone()
            .unwrap_or_default()
    });
    rsx! {
        div { class: "form-group",
            label { class: "form-label", "{label}" }
            input {
                class: "form-input",
                r#type: "number",
                min: "0",
                step: "{step}",
                placeholder: "{placeholder}",
                value: "{text}",
                oninput: move |e| {
                    text.set(e.value());
                    on_change.call(e.value());
                },
            }
        }
    }
}

/// TMDB monetization types, any of the checked ones.
#[component]
fn MonetizationField(
    value: Option<String>,
    on_change: EventHandler<Option<String>>,
) -> Element {
    let chosen: Vec<String> = value
        .as_deref()
        .unwrap_or_default()
        .split(['|', ','])
        .map(|s| {
            s.trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .collect();
    rsx! {
        div { class: "form-group",
            label { class: "form-label", "Monetization" }
            div { class: "check-row-group",
                for (key , label) in MONETIZATION_TYPES.iter() {
                    {
                        let chosen = chosen.clone();
                        let checked = chosen.iter().any(|c| c == key);
                        rsx! {
                            label { class: "check-row",
                                input {
                                    r#type: "checkbox",
                                    checked,
                                    onchange: move |_| {
                                        let mut next: Vec<String> = chosen.clone();
                                        if checked {
                                            next.retain(|c| c != key);
                                        } else {
                                            next.push(key.to_string());
                                        }
                                        on_change.call((!next.is_empty()).then(|| next.join("|")));
                                    },
                                }
                                "{label}"
                            }
                        }
                    }
                }
            }
        }
    }
}

// ── Picker ──────────────────────────────────────────────────────────────

/// Picks TMDB ids by name as chips, with an all of / any of toggle, and
/// writes them as a TMDB id list.
#[component]
pub fn IdPicker(
    label: String,
    source: Source,
    value: Option<String>,
    on_change: EventHandler<Option<String>>,
    /// Any of (`|`) for a new list instead of all of (`,`).
    #[props(default)]
    default_any: bool,
    #[props(default)] hint: Option<String>,
) -> Element {
    let app = use_context::<AppState>();
    let parsed = IdList::parse(
        value
            .as_deref()
            .unwrap_or_default(),
    );
    let mut any = use_signal(|| {
        parsed
            .as_ref()
            .filter(|l| {
                l.ids
                    .len()
                    > 1
            })
            .map_or(default_any, |l| l.any)
    });
    let mut text = use_signal(String::new);
    let mut results: Signal<Vec<TmdbNamedId>> = use_signal(Vec::new);
    let mut focused = use_signal(|| false);
    let mut generation = use_signal(|| 0u64);
    let mut error: Signal<Option<String>> = use_signal(|| None);

    // Names of the ids already chosen, each asked for once per session.
    let app_names = app.clone();
    let entity = source.entity();
    use_effect(use_reactive!(|value| {
        let Some(entity) = entity else { return };
        let Some(list) = IdList::parse(
            value
                .as_deref()
                .unwrap_or_default(),
        ) else {
            return;
        };
        let missing: Vec<i64> = {
            let names = NAMES.peek();
            let mut requested = REQUESTED.write();
            list.ids
                .into_iter()
                .filter(|id| {
                    !names.contains_key(&(entity, *id))
                        && !(entity == TmdbEntity::Network
                            && NETWORKS
                                .iter()
                                .any(|(n, _)| n == id))
                        && requested.insert((entity, *id))
                })
                .collect()
        };
        if missing.is_empty() {
            return;
        }
        let app = app_names.clone();
        spawn(async move {
            for chunk in missing.chunks(GetTmdbNames::MAX_IDS) {
                let ids = chunk
                    .iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                if let Ok(found) = app
                    .execute(GetTmdbNames { kind: entity, ids })
                    .await
                {
                    let mut names = NAMES.write();
                    for n in found {
                        names.insert((entity, n.id), n.name);
                    }
                }
            }
        });
    }));

    // Genre and provider lists, loaded once per session.
    let app_lists = app.clone();
    use_effect(use_reactive!(|source| {
        let Some(key) = source.list_key() else { return };
        if LISTS
            .peek()
            .contains_key(&key)
            || !LOADING
                .write()
                .insert(key.clone())
        {
            return;
        }
        let app = app_lists.clone();
        spawn(async move {
            let list = match source {
                Source::Genres(media) => {
                    app.execute(GetTmdbGenres { media })
                        .await
                }
                Source::Providers(media, watch_region) => {
                    app.execute(GetTmdbWatchProviders {
                        media,
                        watch_region,
                    })
                    .await
                }
                _ => return,
            };
            match list {
                Ok(list) => {
                    LISTS
                        .write()
                        .insert(key, list);
                }
                Err(e) => {
                    LOADING
                        .write()
                        .remove(&key);
                    error.set(Some(format!("TMDB list unavailable: {e}")));
                }
            }
        });
    }));

    let Some(list) = parsed else {
        // Not one list of ids: edit the text as it is.
        return rsx! {
            TextField {
                label,
                value,
                on_change: move |v| on_change.call(v),
            }
        };
    };

    let (chips, options): (Vec<(i64, String)>, Vec<(i64, String)>) = {
        let names = NAMES.read();
        let lists = LISTS.read();
        let chips = list
            .ids
            .iter()
            .map(|id| {
                (
                    *id,
                    source
                        .label(*id, &names, &lists)
                        .unwrap_or_else(|| format!("#{id}")),
                )
            })
            .collect();
        let query = text
            .read()
            .clone();
        let options = match &source {
            Source::Search(_) => filter_options(
                results
                    .read()
                    .iter()
                    .map(|n| {
                        (
                            n.id,
                            n.name
                                .clone(),
                        )
                    }),
                "",
                &list.ids,
            ),
            Source::Fixed(fixed) => filter_options(
                fixed
                    .iter()
                    .map(|(id, n)| (*id, n.to_string())),
                &query,
                &list.ids,
            ),
            Source::Networks => {
                let mut options = filter_options(
                    NETWORKS
                        .iter()
                        .map(|(id, n)| (*id, n.to_string())),
                    &query,
                    &list.ids,
                );
                if let Ok(id) = query
                    .trim()
                    .parse::<i64>()
                {
                    if !list
                        .ids
                        .contains(&id)
                        && !options
                            .iter()
                            .any(|(o, _)| *o == id)
                    {
                        let name = source
                            .label(id, &names, &lists)
                            .unwrap_or_else(|| format!("Network #{id}"));
                        options.insert(0, (id, name));
                    }
                }
                options
            }
            Source::Genres(_) | Source::Providers(..) => filter_options(
                source
                    .list_key()
                    .and_then(|k| lists.get(&k))
                    .into_iter()
                    .flatten()
                    .map(|n| {
                        (
                            n.id,
                            n.name
                                .clone(),
                        )
                    }),
                &query,
                &list.ids,
            ),
        };
        (chips, options)
    };
    let is_search = matches!(source, Source::Search(_));
    let placeholder = match &source {
        Source::Search(_) => "Search TMDB…",
        Source::Networks => "Pick a network or type its TMDB id…",
        _ => "Filter…",
    };
    let any_now = *any.read();
    let show_toggle = list
        .ids
        .len()
        > 1;
    let ids_toggle = list
        .ids
        .clone();
    let ids_toggle2 = list
        .ids
        .clone();
    let search_kind = match &source {
        Source::Search(e) => Some(*e),
        _ => None,
    };

    rsx! {
        div { class: "form-group",
            div { style: "display:flex;align-items:center;gap:8px",
                label { class: "form-label", style: "margin:0;flex:1", "{label}" }
                if show_toggle {
                    div { class: "tab-group", style: "margin:0;border:none",
                        button {
                            r#type: "button",
                            class: if !any_now { "tab-btn active" } else { "tab-btn" },
                            title: "Titles must match all of them",
                            onclick: move |_| {
                                any.set(false);
                                on_change.call(IdList { ids: ids_toggle.clone(), any: false }.format());
                            },
                            "All of"
                        }
                        button {
                            r#type: "button",
                            class: if any_now { "tab-btn active" } else { "tab-btn" },
                            title: "Titles may match any of them",
                            onclick: move |_| {
                                any.set(true);
                                on_change.call(IdList { ids: ids_toggle2.clone(), any: true }.format());
                            },
                            "Any of"
                        }
                    }
                }
            }
            div { style: "position:relative",
                div { class: "chip-input",
                    for (id , name) in chips.iter().cloned() {
                        {
                            let ids = list.ids.clone();
                            rsx! {
                                span { class: "chip", key: "{id}", title: "TMDB id {id}",
                                    span { class: "chip-label", "{name}" }
                                    button {
                                        r#type: "button",
                                        class: "chip-remove",
                                        aria_label: "Remove {name}",
                                        onclick: move |_| {
                                            let ids: Vec<i64> = ids.iter().copied().filter(|i| *i != id).collect();
                                            on_change.call(IdList { ids, any: any_now }.format());
                                        },
                                        "×"
                                    }
                                }
                            }
                        }
                    }
                    input {
                        r#type: "text",
                        class: "chip-text-input",
                        placeholder: "{placeholder}",
                        value: "{text}",
                        onfocus: move |_| focused.set(true),
                        onblur: move |_| focused.set(false),
                        oninput: {
                            let app = app.clone();
                            move |e: FormEvent| {
                                let q = e.value();
                                text.set(q.clone());
                                let Some(kind) = search_kind else { return };
                                let gen = *generation.peek() + 1;
                                generation.set(gen);
                                let app = app.clone();
                                spawn(async move {
                                    gloo_timers::future::TimeoutFuture::new(300).await;
                                    if *generation.peek() != gen {
                                        return;
                                    }
                                    if q.trim().is_empty() {
                                        results.set(vec![]);
                                        return;
                                    }
                                    match app.execute(SearchTmdb { kind, query: q }).await {
                                        Ok(found) if *generation.peek() == gen => {
                                            error.set(None);
                                            results.set(found);
                                        }
                                        Ok(_) => {}
                                        Err(e) => error.set(Some(format!("TMDB search failed: {e}"))),
                                    }
                                });
                            }
                        },
                    }
                }
                if *focused.read() && !options.is_empty() {
                    div { class: "chip-dropdown",
                        for (id , name) in options.into_iter() {
                            {
                                let ids = list.ids.clone();
                                let item_name = name.clone();
                                rsx! {
                                    div {
                                        class: "chip-dropdown-item",
                                        key: "{id}",
                                        onmousedown: move |e| {
                                            e.prevent_default();
                                            if let Some(entity) = entity {
                                                if !item_name.starts_with("Network #") {
                                                    NAMES.write().insert((entity, id), item_name.clone());
                                                }
                                            }
                                            let mut ids = ids.clone();
                                            ids.push(id);
                                            on_change.call(IdList { ids, any: any_now }.format());
                                            text.set(String::new());
                                            if is_search {
                                                results.set(vec![]);
                                            }
                                        },
                                        "{name}"
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Some(h) = hint {
                span { class: "field-hint", "{h}" }
            }
            if let Some(e) = error.read().clone() {
                span { class: "field-hint", style: "color:var(--error)", "{e}" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A catalog with every field the server reads.
    fn full() -> serde_json::Value {
        serde_json::json!({
            "id": "xmas", "name": "Christmas", "kind": "movie",
            "with_keywords": "207317|5570", "without_keywords": "9715",
            "with_genres": "10751,35", "without_genres": "27",
            "with_companies": "2", "with_people": "287",
            "with_origin_country": "MX", "with_original_language": "es",
            "region": "MX", "watch_region": "MX", "with_watch_providers": "8|337",
            "with_watch_monetization_types": "flatrate|free",
            "released_from": "2000-01-01", "released_to": "2025-12-31",
            "released_within_days": 3650, "released_before_days": 30,
            "sort_by": "vote_average.desc", "vote_count_min": 50, "vote_count_max": 800,
            "vote_average_min": 6.5, "runtime_min": 60, "runtime_max": 100,
            "cap": 40, "max_pages": 20, "library_only": true, "max_empty_pages": 3,
            "window": {"from": "12-01", "to": "12-26"},
        })
    }

    #[test]
    fn every_field_round_trips() {
        let text = serde_json::Value::String(serde_json::json!([full()]).to_string());
        let catalogs = parse_catalogs(Some(&text)).unwrap();
        assert!(
            catalogs[0]
                .other
                .is_empty(),
            "{:?}",
            catalogs[0].other
        );
        let back: serde_json::Value =
            serde_json::from_str(&catalogs_text(&catalogs)).unwrap();
        assert_eq!(back, serde_json::json!([full()]));
    }

    #[test]
    fn series_fields_and_unknown_fields_are_kept() {
        let value = serde_json::json!([{
            "id": "s", "name": "S", "kind": "series",
            "with_networks": "213|49", "with_type": "2", "future_field": [1],
        }]);
        let catalogs = parse_catalogs(Some(&value)).unwrap();
        assert_eq!(
            catalogs[0]
                .other
                .get("future_field"),
            Some(&serde_json::json!([1]))
        );
        let back: serde_json::Value =
            serde_json::from_str(&catalogs_text(&catalogs)).unwrap();
        assert_eq!(back, value);
    }

    #[test]
    fn blank_and_missing_values_have_no_catalogs() {
        assert_eq!(parse_catalogs(None).unwrap(), vec![]);
        assert_eq!(
            parse_catalogs(Some(&serde_json::json!("  "))).unwrap(),
            vec![]
        );
        assert!(parse_catalogs(Some(&serde_json::json!("[{"))).is_err());
        assert_eq!(catalogs_text(&[]), "");
    }

    #[test]
    fn defaults_are_left_out_of_the_text() {
        let mut c = Catalog::new(Kind::Series);
        c.id = "a".into();
        c.name = "A".into();
        c.library_only = false;
        let v: serde_json::Value = serde_json::from_str(&catalogs_text(&[c])).unwrap();
        assert_eq!(
            v,
            serde_json::json!([{"id": "a", "name": "A", "kind": "series"}])
        );
    }

    #[test]
    fn switching_kind_drops_what_the_kind_does_not_take() {
        let mut c: Catalog = serde_json::from_value(full()).unwrap();
        c.sort_by = Some("primary_release_date.desc".into());
        c.set_kind(Kind::Series);
        assert_eq!(c.kind, Kind::Series);
        assert_eq!(
            (
                c.with_people
                    .clone(),
                c.region
                    .clone()
            ),
            (None, None)
        );
        assert_eq!(
            (
                c.with_genres
                    .clone(),
                c.without_genres
                    .clone()
            ),
            (None, None)
        );
        assert_eq!(c.sort_by, None, "a movie only sort");
        assert_eq!(
            c.with_keywords
                .as_deref(),
            Some("207317|5570")
        );
        assert_eq!(
            c.watch_region
                .as_deref(),
            Some("MX")
        );

        c.with_networks = Some("213".into());
        c.with_type = Some("2".into());
        c.sort_by = Some("vote_average.desc".into());
        c.set_kind(Kind::Movie);
        assert_eq!(
            (
                c.with_networks
                    .clone(),
                c.with_type
                    .clone()
            ),
            (None, None)
        );
        assert_eq!(
            c.sort_by
                .as_deref(),
            Some("vote_average.desc"),
            "valid for both"
        );
    }

    #[test]
    fn id_lists_parse_and_format() {
        assert_eq!(IdList::parse(""), Some(IdList::default()));
        assert_eq!(
            IdList::parse(" 1, 2 "),
            Some(IdList {
                ids: vec![1, 2],
                any: false
            })
        );
        assert_eq!(
            IdList::parse("1|2"),
            Some(IdList {
                ids: vec![1, 2],
                any: true
            })
        );
        assert_eq!(IdList::parse("1,2|3"), None, "mixed separators");
        assert_eq!(IdList::parse("1,abc"), None);
        assert_eq!(
            IdList {
                ids: vec![1, 2],
                any: true
            }
            .format()
            .as_deref(),
            Some("1|2")
        );
        assert_eq!(
            IdList {
                ids: vec![1, 2],
                any: false
            }
            .format()
            .as_deref(),
            Some("1,2")
        );
        assert_eq!(
            IdList {
                ids: vec![],
                any: true
            }
            .format(),
            None
        );
    }

    #[test]
    fn windows_format_and_wrap() {
        assert_eq!(parse_month_day("12-01"), Some((12, 1)));
        assert_eq!(parse_month_day("02-29"), Some((2, 29)));
        assert_eq!(parse_month_day("02-30"), None);
        assert_eq!(parse_month_day("13-01"), None);
        assert_eq!(month_day(1, 6), "01-06");
        let w = |from: &str, to: &str| Window {
            from: from.into(),
            to: to.into(),
        };
        assert_eq!(window_label(&w("12-01", "12-26")), "Dec 1 – Dec 26");
        assert_eq!(
            window_label(&w("12-15", "01-06")),
            "Dec 15 – Jan 6 (over the new year)"
        );
        assert_eq!(Catalog::default().window_label(), "All year");
    }

    #[test]
    fn ids_come_from_names_and_stay_unique() {
        assert_eq!(slug("Día de Muertos!"), "d-a-de-muertos");
        assert_eq!(slug("  Christmas  Movies "), "christmas-movies");
        assert_eq!(slug("¡¿"), "catalog");
        let taken = vec!["christmas".to_string(), "christmas-2".to_string()];
        assert_eq!(unique_id("christmas", &taken), "christmas-3");
        assert_eq!(unique_id("easter", &taken), "easter");
    }

    #[test]
    fn problems_mirror_the_server_checks() {
        let ok: Catalog = serde_json::from_value(full()).unwrap();
        assert_eq!(ok.problem(&[]), None);
        let with = |f: fn(&mut Catalog)| {
            let mut c = ok.clone();
            f(&mut c);
            c.problem(&[])
        };
        assert!(with(|c| c.name = " ".into()).is_some());
        assert!(with(|c| c.id = "a b".into()).is_some());
        assert!(with(|c| c.vote_count_min = Some(900)).is_some());
        assert!(with(|c| c.max_pages = Some(501)).is_some());
        assert!(with(|c| c.cap = Some(0)).is_some());
        assert!(with(|c| c.with_keywords = Some("christmas".into())).is_some());
        assert!(
            with(|c| c.with_keywords = Some("1,2|3".into())).is_none(),
            "TMDB takes mixed lists"
        );
        assert!(
            ok.problem(&["xmas".to_string()])
                .is_some(),
            "duplicate id"
        );
    }

    #[test]
    fn normalize_trims_and_drops_empty_fields() {
        let mut c: Catalog = serde_json::from_value(full()).unwrap();
        c.with_original_language = Some("  ".into());
        c.region = Some(" mx ".into());
        c.library_only = false;
        c.normalize();
        assert_eq!(c.with_original_language, None);
        assert_eq!(
            c.region
                .as_deref(),
            Some("mx")
        );
        assert_eq!(c.max_empty_pages, None, "needs library_only");
    }

    #[test]
    fn options_filter_by_name_and_skip_chosen() {
        let all = NETWORKS
            .iter()
            .map(|(id, n)| (*id, n.to_string()));
        let found = filter_options(all, "hbo", &[49]);
        assert_eq!(found, vec![(3186, "HBO Max".to_string())]);
        assert_eq!(provider_region(Some(" mx")), Some("MX".into()));
        assert_eq!(provider_region(Some("M")), None);
    }
}
