//! The TMDB addon's custom catalogs, defined as TMDB discover queries: the
//! form for one, opened from the addon's catalog table, with TMDB pickers for
//! the ids its filters take, and the yearly window editor every catalog row
//! uses. The definition and its checks are the SDK's, shared with the server.

use std::collections::{HashMap, HashSet};

use dioxus::prelude::*;
use remux_sdks::remux::{
    DiscoverCatalog, DiscoverKind, GetTmdbGenres, GetTmdbNames, GetTmdbWatchProviders,
    MonthDay, SearchTmdb, TmdbEntity, TmdbMedia, TmdbNamedId, YearlyWindow,
    DEFAULT_MAX_EMPTY_PAGES, TMDB_LAST_PAGE,
};

use crate::{
    components::{ErrorAlert, ToggleRow},
    state::{browser_metadata_country_code, AppState},
};

// ── Model ───────────────────────────────────────────────────────────────

pub fn kind_media(kind: DiscoverKind) -> TmdbMedia {
    match kind {
        DiscoverKind::Movie => TmdbMedia::Movie,
        DiscoverKind::Series => TmdbMedia::Series,
    }
}

pub fn kind_label(kind: DiscoverKind) -> &'static str {
    match kind {
        DiscoverKind::Movie => "Movies",
        DiscoverKind::Series => "Series",
    }
}

/// A date for a date input, `YYYY-MM-DD`.
fn date_text(d: Option<impl std::fmt::Display>) -> String {
    d.map(|d| d.to_string())
        .unwrap_or_default()
}

/// A new catalog: library only until switched off, so adding one never
/// fills the library with stubs by surprise.
pub fn new_catalog(kind: DiscoverKind) -> DiscoverCatalog {
    DiscoverCatalog {
        kind,
        library_only: true,
        ..Default::default()
    }
}

/// Switches the kind and drops what the new kind does not take: the fields
/// the other kind only accepts, the genres (movie and series genres have
/// their own ids) and a sort of the other kind.
pub fn set_kind(c: &mut DiscoverCatalog, kind: DiscoverKind) {
    if kind == c.kind {
        return;
    }
    c.kind = kind;
    c.with_genres = None;
    c.without_genres = None;
    match kind {
        DiscoverKind::Movie => {
            c.with_networks = None;
            c.with_type = None;
        }
        DiscoverKind::Series => {
            c.with_people = None;
            c.region = None;
        }
    }
    let fits = |k: DiscoverKind, s: &str| {
        sorts(k)
            .iter()
            .any(|(v, _)| *v == s)
    };
    if c.sort_by
        .as_deref()
        .is_some_and(|s| {
            (fits(DiscoverKind::Movie, s) || fits(DiscoverKind::Series, s))
                && !fits(kind, s)
        })
    {
        c.sort_by = None;
    }
}

/// Trims the text fields and drops the empty ones.
pub fn normalize(c: &mut DiscoverCatalog) {
    c.id =
        c.id.trim()
            .to_string();
    c.name = c
        .name
        .trim()
        .to_string();
    for field in [
        &mut c.with_keywords,
        &mut c.without_keywords,
        &mut c.with_genres,
        &mut c.without_genres,
        &mut c.with_networks,
        &mut c.with_type,
        &mut c.with_companies,
        &mut c.with_people,
        &mut c.with_origin_country,
        &mut c.with_original_language,
        &mut c.region,
        &mut c.watch_region,
        &mut c.with_watch_providers,
        &mut c.with_watch_monetization_types,
        &mut c.sort_by,
    ] {
        *field = field
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }
    if !c.library_only {
        c.max_empty_pages = None;
    }
}

/// What keeps the catalog from being saved: the server's own checks, and an
/// id another catalog of the addon already has.
pub fn problem(c: &DiscoverCatalog, taken_ids: &[String]) -> Option<String> {
    if taken_ids
        .iter()
        .any(|t| *t == c.id)
    {
        return Some(format!("Another catalog already has the id '{}'.", c.id));
    }
    c.check()
        .err()
}

/// One line about a catalog for its row: kind and library only.
pub fn summary(c: &DiscoverCatalog) -> String {
    let mut out = kind_label(c.kind).to_string();
    if c.library_only {
        out.push_str(" · library only");
    }
    out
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

fn month_day_label(d: MonthDay) -> String {
    format!("{} {}", MONTHS[d.month() as usize - 1], d.day())
}

/// "All year", or the window's days, noting one that runs over the new year.
pub fn window_label(w: Option<&YearlyWindow>) -> String {
    match w {
        None => "All year".to_string(),
        Some(w) => format!(
            "{} – {}{}",
            month_day_label(w.from),
            month_day_label(w.to),
            if w.wraps() {
                " (over the new year)"
            } else {
                ""
            }
        ),
    }
}

/// This month, first to last day, for a new window.
fn this_month_window() -> YearlyWindow {
    let month = js_sys::Date::new_0().get_month() + 1;
    let first = MonthDay::new(month, 1).unwrap_or(MonthDay::new(1, 1).unwrap());
    let last = MonthDay::new(
        month,
        days_in_month(month).min(if month == 2 { 28 } else { 31 }),
    )
    .unwrap_or(first);
    YearlyWindow {
        from: first,
        to: last,
    }
}

/// TMDB sorts a catalog can pick; unset means the first.
pub fn sorts(kind: DiscoverKind) -> &'static [(&'static str, &'static str)] {
    match kind {
        DiscoverKind::Movie => &[
            ("popularity.desc", "Most popular"),
            ("vote_average.desc", "Highest rated"),
            ("vote_count.desc", "Most votes"),
            ("primary_release_date.desc", "Newest"),
            ("primary_release_date.asc", "Oldest"),
            ("revenue.desc", "Highest revenue"),
            ("title.asc", "Title A–Z"),
        ],
        DiscoverKind::Series => &[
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

// ── Dialogs ─────────────────────────────────────────────────────────────

/// Adds or edits one custom catalog: the common fields first, the rest
/// under Advanced, only the fields that fit the kind. Its cap and yearly
/// window are set in the catalog table, like any other catalog's.
#[component]
pub fn DiscoverCatalogModal(
    /// `None` adds a new catalog.
    initial: Option<DiscoverCatalog>,
    /// The ids of the addon's other custom catalogs.
    taken_ids: Vec<String>,
    on_done: EventHandler<DiscoverCatalog>,
    on_cancel: EventHandler,
) -> Element {
    let is_new = initial.is_none();
    let mut draft = use_signal(|| {
        initial
            .clone()
            .unwrap_or_else(|| new_catalog(DiscoverKind::Movie))
    });
    let mut id_follows_name = use_signal(|| is_new);
    let mut advanced = use_signal(|| false);
    let mut error: Signal<Option<String>> = use_signal(|| None);

    let d = draft
        .read()
        .clone();
    let kind = d.kind;
    let media = kind_media(kind);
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
    let taken_name = taken_ids.clone();
    let taken_done = taken_ids.clone();

    rsx! {
        div { class: "modal-backdrop",
            div { class: "modal modal--wide", onclick: move |e| e.stop_propagation(),
                div { class: "modal-header",
                    span { class: "modal-title",
                        if is_new { "Add catalog" } else { "Edit catalog" }
                    }
                }
                div { class: "modal-body",
                    div { class: "tab-group",
                        for k in [DiscoverKind::Movie, DiscoverKind::Series] {
                            button {
                                r#type: "button",
                                class: if kind == k { "tab-btn active" } else { "tab-btn" },
                                onclick: move |_| set_kind(&mut draft.write(), k),
                                "{kind_label(k)}"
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

                    button {
                        r#type: "button",
                        class: "btn btn-ghost btn-sm",
                        style: "align-self:flex-start",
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
                        if kind == DiscoverKind::Series {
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
                            if kind == DiscoverKind::Movie {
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
                                    value: "{date_text(d.released_from)}",
                                    oninput: move |e| draft.write().released_from = e.value().parse().ok(),
                                }
                            }
                            div { class: "form-group",
                                label { class: "form-label", "Released to" }
                                input {
                                    class: "form-input",
                                    r#type: "date",
                                    value: "{date_text(d.released_to)}",
                                    oninput: move |e| draft.write().released_to = e.value().parse().ok(),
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
                                label: if kind == DiscoverKind::Series { "Min episode runtime (min)" } else { "Min runtime (min)" },
                                initial: d.runtime_min.map(|v| v.to_string()),
                                on_change: move |v: String| draft.write().runtime_min = v.trim().parse().ok(),
                            }
                            NumField {
                                label: if kind == DiscoverKind::Series { "Max episode runtime (min)" } else { "Max runtime (min)" },
                                initial: d.runtime_max.map(|v| v.to_string()),
                                on_change: move |v: String| draft.write().runtime_max = v.trim().parse().ok(),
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
                                    placeholder: "{DEFAULT_MAX_EMPTY_PAGES}",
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
                }
                div { class: "modal-footer",
                    button {
                        r#type: "button",
                        class: "btn btn-ghost",
                        onclick: move |_| on_cancel.call(()),
                        "Cancel"
                    }
                    button {
                        r#type: "button",
                        class: "btn btn-primary",
                        onclick: move |_| {
                            let mut catalog = draft.read().clone();
                            normalize(&mut catalog);
                            match problem(&catalog, &taken_done) {
                                Some(p) => error.set(Some(p)),
                                None => on_done.call(catalog),
                            }
                        },
                        if is_new { "Add" } else { "Apply" }
                    }
                }
            }
        }
    }
}

/// Sets the days of the year a catalog is in season, or all year.
#[component]
pub fn WindowModal(
    name: String,
    initial: Option<YearlyWindow>,
    on_done: EventHandler<Option<YearlyWindow>>,
    on_cancel: EventHandler,
) -> Element {
    let mut window = use_signal(|| initial);
    let current = *window.read();
    rsx! {
        div { class: "modal-backdrop",
            div { class: "modal", onclick: move |e| e.stop_propagation(),
                div { class: "modal-header",
                    span { class: "modal-title", "In season · {name}" }
                }
                div { class: "modal-body",
                    ToggleRow {
                        label: "Part of the year only",
                        description: Some("Outside these days the catalog is not imported and its collections are empty and hidden.".to_string()),
                        checked: current.is_some(),
                        on_change: move |v: bool| window.set(v.then(this_month_window)),
                    }
                    if let Some(w) = current {
                        div { class: "form-group",
                            div { style: "display:flex;gap:12px;align-items:center;flex-wrap:wrap",
                                span { class: "form-label", style: "margin:0", "From" }
                                MonthDayPicker {
                                    value: w.from,
                                    on_change: move |v| {
                                        if let Some(w) = window.write().as_mut() {
                                            w.from = v;
                                        }
                                    },
                                }
                                span { class: "form-label", style: "margin:0", "to" }
                                MonthDayPicker {
                                    value: w.to,
                                    on_change: move |v| {
                                        if let Some(w) = window.write().as_mut() {
                                            w.to = v;
                                        }
                                    },
                                }
                            }
                            if w.wraps() {
                                span { class: "field-hint", "Runs over the new year." }
                            }
                        }
                    }
                }
                div { class: "modal-footer",
                    button {
                        r#type: "button",
                        class: "btn btn-ghost",
                        onclick: move |_| on_cancel.call(()),
                        "Cancel"
                    }
                    button {
                        r#type: "button",
                        class: "btn btn-primary",
                        onclick: move |_| on_done.call(*window.read()),
                        "Apply"
                    }
                }
            }
        }
    }
}

/// Month and day selects for one end of a yearly window.
#[component]
fn MonthDayPicker(value: MonthDay, on_change: EventHandler<MonthDay>) -> Element {
    let (month, day) = (value.month(), value.day());
    rsx! {
        select {
            class: "form-input",
            style: "width:auto",
            onchange: move |e| {
                if let Some(d) = e
                    .value()
                    .parse::<u32>()
                    .ok()
                    .and_then(|m| MonthDay::new(m, day.min(days_in_month(m))))
                {
                    on_change.call(d);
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
                if let Some(d) = e
                    .value()
                    .parse::<u32>()
                    .ok()
                    .and_then(|d| MonthDay::new(month, d))
                {
                    on_change.call(d);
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

    fn full() -> DiscoverCatalog {
        serde_json::from_value(serde_json::json!({
            "id": "xmas", "name": "Christmas", "kind": "movie",
            "with_keywords": "207317|5570", "without_keywords": "9715",
            "with_genres": "10751,35", "without_genres": "27",
            "with_companies": "2", "with_people": "287",
            "with_origin_country": "MX", "with_original_language": "es",
            "region": "MX", "watch_region": "MX", "with_watch_providers": "8|337",
            "with_watch_monetization_types": "flatrate|free",
            "sort_by": "primary_release_date.desc", "library_only": true, "max_empty_pages": 3,
        }))
        .unwrap()
    }

    #[test]
    fn switching_kind_drops_what_the_kind_does_not_take() {
        let mut c = full();
        set_kind(&mut c, DiscoverKind::Series);
        assert_eq!(c.kind, DiscoverKind::Series);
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
        assert_eq!(c.check(), Ok(()));

        c.with_networks = Some("213".into());
        c.with_type = Some("2".into());
        c.sort_by = Some("vote_average.desc".into());
        set_kind(&mut c, DiscoverKind::Movie);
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
    fn problems_are_the_server_checks_plus_a_taken_id() {
        let ok = full();
        assert_eq!(problem(&ok, &[]), None);
        assert!(
            problem(&ok, &["xmas".to_string()]).is_some(),
            "duplicate id"
        );
        let mut bad = ok.clone();
        bad.with_keywords = Some("christmas".into());
        assert!(problem(&bad, &[]).is_some());
    }

    #[test]
    fn normalize_trims_and_drops_empty_fields() {
        let mut c = full();
        c.with_original_language = Some("  ".into());
        c.region = Some(" mx ".into());
        c.library_only = false;
        normalize(&mut c);
        assert_eq!(c.with_original_language, None);
        assert_eq!(
            c.region
                .as_deref(),
            Some("mx")
        );
        assert_eq!(c.max_empty_pages, None, "needs library_only");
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
                ids: vec![],
                any: true
            }
            .format(),
            None
        );
    }

    #[test]
    fn windows_are_labelled() {
        let w = |from: &str, to: &str| YearlyWindow {
            from: from
                .parse()
                .unwrap(),
            to: to
                .parse()
                .unwrap(),
        };
        assert_eq!(window_label(None), "All year");
        assert_eq!(window_label(Some(&w("12-01", "12-26"))), "Dec 1 – Dec 26");
        assert_eq!(
            window_label(Some(&w("12-15", "01-06"))),
            "Dec 15 – Jan 6 (over the new year)"
        );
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
