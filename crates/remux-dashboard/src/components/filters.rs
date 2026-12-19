use super::form::Switch;
use crate::state::AppState;
use dioxus::prelude::*;
use remux_sdks::remux::{
    FilterGroup, FilterMatchMode, FilterRule, ForYouDimension, GetAddonCatalogs,
    GetCertificationSuggestions, GetCountrySuggestions, GetLanguageSuggestions,
    GetLocalSuggestions, GetParentalRatings, GetTagSuggestions, ListAddons, NumericOp,
    ParentalRating, RecentSeedKind, SetOp,
};
use uuid::Uuid;

fn rule_values(rule: &FilterRule) -> Vec<String> {
    match rule {
        FilterRule::Genre { values, .. }
        | FilterRule::Certification { values, .. }
        | FilterRule::Tag { values, .. }
        | FilterRule::CollectionTag { values, .. }
        | FilterRule::Studio { values, .. }
        | FilterRule::Country { values, .. }
        | FilterRule::OriginalLanguage { values, .. }
        | FilterRule::SeriesStatus { values, .. }
        | FilterRule::Person { values, .. } => values.clone(),
        FilterRule::Catalog { catalog_ids, .. } => catalog_ids
            .iter()
            .map(|id| id.to_string())
            .collect(),
        FilterRule::CollectionMember { collection_ids, .. } => collection_ids
            .iter()
            .map(|id| id.to_string())
            .collect(),
        FilterRule::CollectionId { ids, .. } => ids
            .iter()
            .map(|id| id.to_string())
            .collect(),
        FilterRule::MediaKind { values, .. } => values.clone(),
        FilterRule::Favorite { .. } => vec![],
        FilterRule::Watchlist { .. } => vec![],
        FilterRule::Played { .. } => vec![],
        FilterRule::Upcoming { .. } => vec![],
        FilterRule::ForYou { .. } => vec![],
        FilterRule::RecentSeed { .. } => vec![],
        _ => vec![],
    }
}

fn is_set_field(key: &str) -> bool {
    matches!(
        key,
        "genre"
            | "certification"
            | "tag"
            | "collection_tag"
            | "studio"
            | "country"
            | "original_language"
            | "person"
    )
}

async fn fetch_suggestions(
    client: &AppState,
    field: &str,
    query: &str,
) -> Vec<(String, String)> {
    match field {
        "genre" | "studio" | "person" => {
            let kind = match field {
                "genre" => "Genre",
                "studio" => "Studio",
                _ => "Person",
            };
            match client
                .execute(GetLocalSuggestions {
                    kind: kind.into(),
                    search_term: query.into(),
                })
                .await
            {
                Ok(r) => r
                    .items
                    .into_iter()
                    .filter_map(|i| i.name)
                    .map(|n| (n.clone(), n))
                    .collect(),
                Err(_) => vec![],
            }
        }
        "tag" | "collection_tag" => match client
            .execute(GetTagSuggestions {
                search_term: query.into(),
            })
            .await
        {
            Ok(tags) => tags
                .into_iter()
                .map(|t| (t.clone(), t))
                .collect(),
            Err(_) => vec![],
        },
        "certification" => match client
            .execute(GetCertificationSuggestions {
                search_term: query.into(),
            })
            .await
        {
            Ok(v) => v
                .into_iter()
                .map(|s| (s.clone(), s))
                .collect(),
            Err(_) => vec![],
        },
        "country" => match client
            .execute(GetCountrySuggestions {
                search_term: query.into(),
            })
            .await
        {
            Ok(names) => names
                .into_iter()
                .map(|n| (n.clone(), n))
                .collect(),
            Err(_) => vec![],
        },
        "original_language" => match client
            .execute(GetLanguageSuggestions {
                search_term: query.into(),
            })
            .await
        {
            Ok(langs) => langs
                .into_iter()
                .map(|l| (l.clone(), l))
                .collect(),
            Err(_) => vec![],
        },
        "catalog" => {
            let Ok(addons) = client
                .execute(ListAddons)
                .await
            else {
                return vec![];
            };
            let q_lower = query.to_lowercase();
            let mut results = vec![];
            for addon in addons {
                if !addon.enabled {
                    continue;
                }
                let Ok(catalogs) = client
                    .execute(GetAddonCatalogs { id: addon.id })
                    .await
                else {
                    continue;
                };
                for cat in catalogs {
                    if !cat.enabled {
                        continue;
                    }
                    let Some(cid) = cat.collection_id else {
                        continue;
                    };
                    let label = format!("{} — {}", addon.name, cat.name);
                    if label
                        .to_lowercase()
                        .contains(&q_lower)
                    {
                        results.push((label, cid.to_string()));
                    }
                }
            }
            results
        }
        "collection_id" | "collection_member" => {
            let q_lower = query.to_lowercase();
            match client
                .execute(remux_sdks::remux::GetItems(
                    remux_sdks::remux::GetItemsQuery {
                        include_item_types: Some(vec![
                            remux_sdks::remux::MediaType::BoxSet,
                        ]),
                        include_childless: Some(true),
                        sort_by: Some(vec![remux_sdks::remux::ItemSortBy::SortName]),
                        sort_order: Some(vec![remux_sdks::remux::SortOrder::Ascending]),
                        ..Default::default()
                    },
                ))
                .await
            {
                Ok(r) => r
                    .items
                    .into_iter()
                    .filter(|item| {
                        // Group containers ("collection of collections") don't
                        // belong in a collection-id list. Promoted status is
                        // irrelevant here — a collection being featured on the
                        // homepage doesn't stop it from being a valid filter
                        // target — see #412.
                        item.collection_type
                            .as_ref()
                            != Some(&remux_sdks::remux::CollectionType::Boxsets)
                    })
                    .filter(|item| {
                        item.name
                            .as_deref()
                            .unwrap_or("")
                            .to_lowercase()
                            .contains(&q_lower)
                    })
                    .filter_map(|item| {
                        item.name
                            .map(|n| {
                                (
                                    n,
                                    item.id
                                        .to_string(),
                                )
                            })
                    })
                    .collect(),
                Err(_) => vec![],
            }
        }
        _ => vec![],
    }
}

/// `ForYou` dimensions as (value, label), in menu order.
const FOR_YOU_DIMENSIONS: [(&str, &str); 6] = [
    ("genre", "By genre"),
    ("actor", "By actor"),
    ("director", "By director"),
    ("writer", "By writer"),
    ("studio", "By studio"),
    ("mixed", "Mixed"),
];

fn for_you_dimension_str(d: &ForYouDimension) -> &'static str {
    match d {
        ForYouDimension::Genre => "genre",
        ForYouDimension::Actor => "actor",
        ForYouDimension::Director => "director",
        ForYouDimension::Writer => "writer",
        ForYouDimension::Studio => "studio",
        ForYouDimension::Mixed => "mixed",
    }
}

fn parse_for_you_dimension(s: &str) -> ForYouDimension {
    match s {
        "actor" => ForYouDimension::Actor,
        "director" => ForYouDimension::Director,
        "writer" => ForYouDimension::Writer,
        "studio" => ForYouDimension::Studio,
        "mixed" => ForYouDimension::Mixed,
        _ => ForYouDimension::Genre,
    }
}

/// `RecentSeed` kinds as (value, label), in menu order.
const RECENT_SEED_KINDS: [(&str, &str); 6] = [
    ("title", "Recent title"),
    ("genre", "Recent genre"),
    ("actor", "Recent actor"),
    ("director", "Recent director"),
    ("writer", "Recent writer"),
    ("studio", "Recent studio"),
];

fn recent_seed_kind_str(k: &RecentSeedKind) -> &'static str {
    match k {
        RecentSeedKind::Title => "title",
        RecentSeedKind::Genre => "genre",
        RecentSeedKind::Actor => "actor",
        RecentSeedKind::Director => "director",
        RecentSeedKind::Writer => "writer",
        RecentSeedKind::Studio => "studio",
    }
}

fn parse_recent_seed_kind(s: &str) -> RecentSeedKind {
    match s {
        "genre" => RecentSeedKind::Genre,
        "actor" => RecentSeedKind::Actor,
        "director" => RecentSeedKind::Director,
        "writer" => RecentSeedKind::Writer,
        "studio" => RecentSeedKind::Studio,
        _ => RecentSeedKind::Title,
    }
}

fn field_label(key: &str) -> &'static str {
    match key {
        "genre" => "Genre",
        "year" => "Year",
        "rating_audience" => "Audience Rating",
        "rating_critic" => "Critic Rating",
        "parental_rating" => "Max Parental Rating",
        "runtime" => "Runtime (minutes)",
        "popularity" => "Popularity",
        "date_added" => "Added (days ago)",
        "series_status" => "Series Status",
        "season_count" => "Seasons",
        "certification" => "Certification",
        "tag" => "Tag",
        "studio" => "Studio",
        "has_trailer" => "Has Trailer",
        "country" => "Country",
        "original_language" => "Original Language",
        "person" => "Person",
        "catalog" => "Catalog",
        "collection_id" => "Collection",
        "collection_tag" => "Collection Tag",
        "collection_member" => "Collection",
        "favorite" => "Favorite",
        "watchlist" => "Watchlist",
        "in_progress" => "In Progress",
        "played" => "Played",
        "upcoming" => "Upcoming",
        "for_you" => "For You",
        "recent_seed" => "Recent Seed",
        "media_kind" => "Media Kind",
        _ => "",
    }
}

fn ops_for_field(field_key: &str) -> Vec<(&'static str, &'static str)> {
    match field_key {
        "year" | "rating_audience" | "rating_critic" | "runtime" | "popularity"
        | "date_added" | "season_count" => vec![
            ("eq", "is"),
            ("not_eq", "is not"),
            ("gt", ">"),
            ("gte", ">="),
            ("lt", "<"),
            ("lte", "<="),
        ],
        "parental_rating" | "has_trailer" | "favorite" | "watchlist" | "played"
        | "upcoming" | "for_you" | "recent_seed" => {
            vec![]
        }
        _ => vec![("is", "is"), ("is_not", "is not")],
    }
}

fn value_placeholder(field_key: &str) -> &'static str {
    match field_key {
        "year" => "2020",
        "rating_audience" | "rating_critic" => "7.5",
        "runtime" => "90",
        "popularity" => "50",
        "date_added" => "30",
        "season_count" => "1",
        "parental_rating" => "13",
        "certification" => "PG-13",
        "country" => "United States of America",
        "original_language" => "en",
        _ => "Action, Horror",
    }
}

fn rule_to_raw(rule: &FilterRule) -> (String, String, String) {
    match rule {
        FilterRule::Catalog { op, catalog_ids } => {
            let val = catalog_ids
                .iter()
                .filter(|id| !id.is_nil())
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            ("catalog".into(), set_op_str(op), val)
        }
        FilterRule::Year { op, value } => {
            ("year".into(), num_op_str(op), value.to_string())
        }
        FilterRule::RatingAudience { op, value } => {
            ("rating_audience".into(), num_op_str(op), value.to_string())
        }
        FilterRule::RatingCritic { op, value } => {
            ("rating_critic".into(), num_op_str(op), value.to_string())
        }
        FilterRule::ParentalRating { op, value } => {
            ("parental_rating".into(), num_op_str(op), value.to_string())
        }
        FilterRule::Runtime { op, value } => {
            ("runtime".into(), num_op_str(op), value.to_string())
        }
        FilterRule::Popularity { op, value } => {
            ("popularity".into(), num_op_str(op), value.to_string())
        }
        FilterRule::DateAdded { op, value } => {
            ("date_added".into(), num_op_str(op), value.to_string())
        }
        FilterRule::SeriesStatus { op, values } => {
            ("series_status".into(), set_op_str(op), values.join(", "))
        }
        FilterRule::SeasonCount { op, value } => {
            ("season_count".into(), num_op_str(op), value.to_string())
        }
        FilterRule::Genre { op, values } => {
            ("genre".into(), set_op_str(op), values.join(", "))
        }
        FilterRule::Certification { op, values } => {
            ("certification".into(), set_op_str(op), values.join(", "))
        }
        FilterRule::Tag { op, values } => {
            ("tag".into(), set_op_str(op), values.join(", "))
        }
        FilterRule::CollectionTag { op, values } => {
            ("collection_tag".into(), set_op_str(op), values.join(", "))
        }
        FilterRule::Studio { op, values } => {
            ("studio".into(), set_op_str(op), values.join(", "))
        }
        FilterRule::Country { op, values } => {
            ("country".into(), set_op_str(op), values.join(", "))
        }
        FilterRule::OriginalLanguage { op, values } => (
            "original_language".into(),
            set_op_str(op),
            values.join(", "),
        ),
        FilterRule::Person { op, values } => {
            ("person".into(), set_op_str(op), values.join(", "))
        }
        FilterRule::HasTrailer { value } => {
            ("has_trailer".into(), String::new(), value.to_string())
        }
        FilterRule::GroupContainer { value } => {
            ("group_container".into(), String::new(), value.to_string())
        }
        FilterRule::CollectionMember { op, collection_ids } => {
            let val = collection_ids
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            ("collection_member".into(), set_op_str(op), val)
        }
        FilterRule::CollectionId { op, ids } => {
            let val = ids
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            ("collection_id".into(), set_op_str(op), val)
        }
        FilterRule::MediaKind { op, values } => {
            ("media_kind".into(), set_op_str(op), values.join(", "))
        }
        FilterRule::Favorite { value } => {
            ("favorite".into(), String::new(), value.to_string())
        }
        FilterRule::Watchlist { value } => {
            ("watchlist".into(), String::new(), value.to_string())
        }
        FilterRule::InProgress { value } => {
            ("in_progress".into(), String::new(), value.to_string())
        }
        FilterRule::Played { value } => {
            ("played".into(), String::new(), value.to_string())
        }
        FilterRule::Upcoming { value } => {
            ("upcoming".into(), String::new(), value.to_string())
        }
        FilterRule::ForYou { dimension, .. } => (
            "for_you".into(),
            String::new(),
            for_you_dimension_str(dimension).into(),
        ),
        FilterRule::RecentSeed { seed, .. } => (
            "recent_seed".into(),
            String::new(),
            recent_seed_kind_str(seed).into(),
        ),
    }
}

fn num_op_str(op: &NumericOp) -> String {
    match op {
        NumericOp::Eq => "eq",
        NumericOp::NotEq => "not_eq",
        NumericOp::Gt => "gt",
        NumericOp::Lt => "lt",
        NumericOp::Gte => "gte",
        NumericOp::Lte => "lte",
    }
    .into()
}

fn set_op_str(op: &SetOp) -> String {
    match op {
        SetOp::Is | SetOp::In => "is",
        SetOp::IsNot | SetOp::NotIn => "is_not",
    }
    .into()
}

fn raw_to_rule(field: &str, op: &str, value_str: &str) -> FilterRule {
    let set_op = match op {
        "is_not" => SetOp::NotIn,
        _ => SetOp::In,
    };
    let num_op = match op {
        "not_eq" => NumericOp::NotEq,
        "gt" => NumericOp::Gt,
        "lt" => NumericOp::Lt,
        "gte" => NumericOp::Gte,
        "lte" => NumericOp::Lte,
        _ => NumericOp::Eq,
    };
    let set_values = || -> Vec<String> {
        value_str
            .split(',')
            .map(|s| {
                s.trim()
                    .to_string()
            })
            .filter(|s| !s.is_empty())
            .collect()
    };

    match field {
        "year" => FilterRule::Year {
            op: num_op,
            value: value_str
                .parse()
                .unwrap_or(0),
        },
        "rating_audience" => FilterRule::RatingAudience {
            op: num_op,
            value: value_str
                .parse()
                .unwrap_or(0.0),
        },
        "rating_critic" => FilterRule::RatingCritic {
            op: num_op,
            value: value_str
                .parse()
                .unwrap_or(0.0),
        },
        "parental_rating" => FilterRule::ParentalRating {
            op: NumericOp::Lt,
            value: value_str
                .parse()
                .unwrap_or(0),
        },
        "runtime" => FilterRule::Runtime {
            op: num_op,
            value: value_str
                .parse()
                .unwrap_or(0),
        },
        "popularity" => FilterRule::Popularity {
            op: num_op,
            value: value_str
                .parse()
                .unwrap_or(0.0),
        },
        "date_added" => FilterRule::DateAdded {
            op: num_op,
            value: value_str
                .parse()
                .unwrap_or(0),
        },
        "series_status" => FilterRule::SeriesStatus {
            op: set_op,
            values: set_values(),
        },
        "season_count" => FilterRule::SeasonCount {
            op: num_op,
            value: value_str
                .parse()
                .unwrap_or(0),
        },
        "certification" => FilterRule::Certification {
            op: set_op,
            values: set_values(),
        },
        "tag" => FilterRule::Tag {
            op: set_op,
            values: set_values(),
        },
        "collection_tag" => FilterRule::CollectionTag {
            op: set_op,
            values: set_values(),
        },
        "studio" => FilterRule::Studio {
            op: set_op,
            values: set_values(),
        },
        "country" => FilterRule::Country {
            op: set_op,
            values: set_values(),
        },
        "original_language" => FilterRule::OriginalLanguage {
            op: set_op,
            values: set_values(),
        },
        "person" => FilterRule::Person {
            op: set_op,
            values: set_values(),
        },
        "has_trailer" => FilterRule::HasTrailer {
            value: value_str == "true",
        },
        "catalog" => FilterRule::Catalog {
            op: set_op,
            catalog_ids: value_str
                .split(',')
                .filter_map(|s| Uuid::parse_str(s.trim()).ok())
                .collect(),
        },
        "collection_id" => FilterRule::CollectionId {
            op: set_op,
            ids: value_str
                .split(',')
                .filter_map(|s| Uuid::parse_str(s.trim()).ok())
                .collect(),
        },
        "collection_member" => FilterRule::CollectionMember {
            op: set_op,
            collection_ids: value_str
                .split(',')
                .filter_map(|s| Uuid::parse_str(s.trim()).ok())
                .collect(),
        },
        "media_kind" => FilterRule::MediaKind {
            op: set_op,
            values: set_values(),
        },
        "favorite" => FilterRule::Favorite {
            value: value_str == "true",
        },
        "watchlist" => FilterRule::Watchlist {
            value: value_str == "true",
        },
        "in_progress" => FilterRule::InProgress {
            value: value_str == "true",
        },
        "played" => FilterRule::Played {
            value: value_str == "true",
        },
        "upcoming" => FilterRule::Upcoming {
            value: value_str == "true",
        },
        "for_you" => FilterRule::ForYou {
            dimension: parse_for_you_dimension(value_str),
            seeds: None,
            window_days: None,
            top_attributes: None,
            max_share: None,
            min_overlap: None,
            limit: None,
            fill_with_genres: None,
        },
        "recent_seed" => FilterRule::RecentSeed {
            seed: parse_recent_seed_kind(value_str),
            index: None,
            of_title: None,
            name: None,
            window_days: None,
            min_overlap: None,
            limit: None,
            fill_with_partial_matches: None,
        },
        _ => FilterRule::Genre {
            op: set_op,
            values: set_values(),
        },
    }
}

#[component]
pub fn TagChipInput(tags: Signal<Vec<String>>) -> Element {
    let app_state = use_context::<AppState>();
    let mut input_text: Signal<String> = use_signal(String::new);
    let mut suggestions: Signal<Vec<String>> = use_signal(Vec::new);
    let mut show_dropdown = use_signal(|| false);

    let client_fetch = app_state.clone();
    use_effect(move || {
        let q = input_text
            .read()
            .clone();
        let client = client_fetch.clone();
        spawn(async move {
            if q.is_empty() {
                suggestions.set(vec![]);
                show_dropdown.set(false);
                return;
            }
            match client
                .execute(GetTagSuggestions { search_term: q })
                .await
            {
                Ok(v) => {
                    show_dropdown.set(!v.is_empty());
                    suggestions.set(v);
                }
                Err(_) => {}
            }
        });
    });

    let mut add_tag = move |tag: String| {
        let tag = tag
            .trim()
            .to_string();
        if !tag.is_empty()
            && !tags
                .read()
                .contains(&tag)
        {
            tags.write()
                .push(tag);
        }
        input_text.set(String::new());
        suggestions.set(vec![]);
        show_dropdown.set(false);
    };

    rsx! {
        div { style: "position:relative",
            div { class: "chip-input",
                for (ci, chip) in tags.read().clone().into_iter().enumerate() {
                    span { class: "chip", key: "{ci}",
                        "{chip}"
                        button {
                            r#type: "button",
                            class: "chip-remove",
                            onclick: move |_| { tags.write().remove(ci); },
                            "×"
                        }
                    }
                }
                input {
                    r#type: "text",
                    class: "chip-text-input",
                    placeholder: if tags.read().is_empty() { "add tag…" } else { "" },
                    value: "{input_text}",
                    oninput: move |e| input_text.set(e.value()),
                    onkeydown: move |e| {
                        let key = e.key().to_string();
                        let text = input_text.read().replace(',', "").trim().to_string();
                        if (key == "Enter" || key == ",") && !text.is_empty() {
                            e.prevent_default();
                            add_tag(text);
                        } else if key == "Backspace" && input_text.read().is_empty() {
                            tags.write().pop();
                        }
                    },
                }
            }
            if *show_dropdown.read() {
                div { class: "autocomplete-dropdown",
                    for (si, suggestion) in suggestions.read().clone().into_iter().enumerate() {
                        div {
                            class: "autocomplete-item",
                            key: "{si}",
                            onmousedown: move |e| {
                                e.prevent_default();
                                add_tag(suggestion.clone());
                            },
                            "{suggestion}"
                        }
                    }
                }
            }
        }
    }
}

#[component]
pub fn ChipInput(
    field_key: String,
    op_val: String,
    values: Vec<String>,
    idx: usize,
    rules: Signal<Vec<FilterRule>>,
    /// A signal of (display_label, value) pairs for looking up human-readable chip labels.
    /// ChipInput subscribes to this signal directly, so it re-renders when the data loads.
    #[props(default)]
    value_labels: Option<Signal<Vec<(String, String)>>>,
) -> Element {
    let app_state = use_context::<AppState>();
    let mut input_text: Signal<String> = use_signal(String::new);
    let mut suggestions: Signal<Vec<(String, String)>> = use_signal(Vec::new);
    let mut show_dropdown = use_signal(|| false);
    let mut label_cache: Signal<std::collections::HashMap<String, String>> =
        use_signal(std::collections::HashMap::new);

    let fk_fetch = field_key.clone();
    let client_fetch = app_state.clone();
    use_effect(move || {
        let q = input_text
            .read()
            .clone();
        let fk = fk_fetch.clone();
        let client = client_fetch.clone();
        spawn(async move {
            if q.is_empty() {
                suggestions.set(vec![]);
                show_dropdown.set(false);
                return;
            }
            let result = fetch_suggestions(&client, &fk, &q).await;
            show_dropdown.set(!result.is_empty());
            suggestions.set(result);
        });
    });

    // Build display map before rsx! so subscriptions are tracked at component scope.
    // 1. Start with externally-provided labels (signal read → ChipInput subscribes directly).
    // 2. Extend with label_cache (dropdown selections override external labels).
    let chip_labels = {
        let mut m: std::collections::HashMap<String, String> =
            if let Some(vl) = value_labels {
                // (label, value) pairs — invert to (value, label) for lookup
                vl.read()
                    .iter()
                    .map(|(label, value)| (value.clone(), label.clone()))
                    .collect()
            } else {
                std::collections::HashMap::new()
            };
        m.extend(
            label_cache
                .read()
                .clone(),
        );
        m
    };

    rsx! {
        div { style: "position:relative;flex:2 1 130px;min-width:130px",
            div { class: "chip-input",
                for (ci, chip) in values.iter().enumerate() {
                    {
                        let chip_display = chip_labels.get(chip).cloned().unwrap_or(chip.clone());
                        let mut v = values.clone();
                        let fk = field_key.clone();
                        let op = op_val.clone();
                        rsx! {
                            span { class: "chip", key: "{ci}",
                                span { class: "chip-label", title: "{chip_display}", "{chip_display}" }
                                button {
                                    r#type: "button",
                                    class: "chip-remove",
                                    onclick: move |_| {
                                        v.remove(ci);
                                        if let Some(row) = rules.write().get_mut(idx) {
                                            *row = raw_to_rule(&fk, &op, &v.join(", "));
                                        }
                                    },
                                    "×"
                                }
                            }
                        }
                    }
                }
                {
                    let fk_kd = field_key.clone();
                    let op_kd = op_val.clone();
                    let vals_kd = values.clone();
                    rsx! {
                        input {
                            r#type: "text",
                            class: "chip-text-input",
                            placeholder: if values.is_empty() { "type to search…" } else { "" },
                            value: "{input_text}",
                            oninput: move |e| input_text.set(e.value()),
                            onkeydown: move |e| {
                                let key = e.key().to_string();
                                let text = input_text.read().replace(',', "");
                                let text = text.trim().to_string();
                                if (key == "Enter" || key == ",") && !text.is_empty() {
                                    e.prevent_default();
                                    let mut v = vals_kd.clone();
                                    if !v.contains(&text) { v.push(text); }
                                    if let Some(row) = rules.write().get_mut(idx) {
                                        *row = raw_to_rule(&fk_kd, &op_kd, &v.join(", "));
                                    }
                                    input_text.set(String::new());
                                    suggestions.set(vec![]);
                                    show_dropdown.set(false);
                                } else if key == "Backspace" && input_text.read().is_empty() {
                                    let mut v = vals_kd.clone();
                                    if !v.is_empty() {
                                        v.pop();
                                        if let Some(row) = rules.write().get_mut(idx) {
                                            *row = raw_to_rule(&fk_kd, &op_kd, &v.join(", "));
                                        }
                                    }
                                }
                            },
                            onblur: move |_| show_dropdown.set(false),
                            onfocus: move |_| {
                                if !suggestions.read().is_empty() { show_dropdown.set(true); }
                            },
                        }
                    }
                }
            }
            if *show_dropdown.read() {
                div {
                    class: "chip-dropdown",
                    onmousedown: |e| e.prevent_default(),
                    for (label, value) in suggestions.read().clone() {
                        {
                            let mut v = values.clone();
                            let fk = field_key.clone();
                            let op = op_val.clone();
                            rsx! {
                                div {
                                    class: "chip-dropdown-item",
                                    key: "{value}",
                                    onmousedown: move |_| {
                                        label_cache.write().insert(value.clone(), label.clone());
                                        if !v.contains(&value) { v.push(value.clone()); }
                                        if let Some(row) = rules.write().get_mut(idx) {
                                            *row = raw_to_rule(&fk, &op, &v.join(", "));
                                        }
                                        input_text.set(String::new());
                                        suggestions.set(vec![]);
                                        show_dropdown.set(false);
                                    },
                                    "{label}"
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
pub fn FilterRuleRow(
    idx: usize,
    rule: FilterRule,
    rules: Signal<Vec<FilterRule>>,
    #[props(default)] allowed_fields: Vec<&'static str>,
    #[props(default)] hidden_fields: Vec<&'static str>,
) -> Element {
    let app_state = use_context::<AppState>();
    let (field_val, op_val, value_val) = rule_to_raw(&rule);
    let is_collection_id =
        field_val == "collection_id" || field_val == "collection_member";
    let client_for_ratings = app_state.clone();
    let client_for_catalogs = app_state.clone();
    let client_for_collections = app_state.clone();
    let mut parental_ratings: Signal<Vec<ParentalRating>> = use_signal(Vec::new);
    use_effect(move || {
        let client = client_for_ratings.clone();
        spawn(async move {
            if let Ok(ratings) = client
                .execute(GetParentalRatings)
                .await
            {
                parental_ratings.set(ratings);
            }
        });
    });

    let mut catalog_options: Signal<Vec<(String, String)>> = use_signal(Vec::new);
    use_effect(move || {
        let client = client_for_catalogs.clone();
        spawn(async move {
            let Ok(addons) = client
                .execute(ListAddons)
                .await
            else {
                return;
            };
            let mut options = vec![];
            for addon in addons {
                let Ok(catalogs) = client
                    .execute(GetAddonCatalogs { id: addon.id })
                    .await
                else {
                    continue;
                };
                for cat in catalogs {
                    if let Some(cid) = cat.collection_id {
                        let disabled = !addon.enabled || !cat.enabled;
                        let label = if disabled {
                            format!("{} — {} (disabled)", addon.name, cat.name)
                        } else {
                            format!("{} — {}", addon.name, cat.name)
                        };
                        options.push((label, cid.to_string()));
                    }
                }
            }
            catalog_options.set(options);
        });
    });

    // Eagerly fetch every collection's name so chips for an already-saved
    // rule (a raw UUID with no label yet in the search-driven label_cache)
    // render as a name immediately instead of a bare UUID. Only fetched for
    // rows that actually need it — otherwise every rule row in the editor
    // would fire this same request redundantly.
    let mut collection_options: Signal<Vec<(String, String)>> = use_signal(Vec::new);
    use_effect(move || {
        if !is_collection_id {
            return;
        }
        let client = client_for_collections.clone();
        spawn(async move {
            let Ok(r) = client
                .execute(remux_sdks::remux::GetItems(
                    remux_sdks::remux::GetItemsQuery {
                        include_item_types: Some(vec![
                            remux_sdks::remux::MediaType::BoxSet,
                        ]),
                        include_childless: Some(true),
                        ..Default::default()
                    },
                ))
                .await
            else {
                return;
            };
            let options = r
                .items
                .into_iter()
                // Group containers ("collection of collections") aren't
                // selectable collection targets — same exclusion as the
                // search picker in fetch_suggestions.
                .filter(|item| {
                    item.collection_type
                        .as_ref()
                        != Some(&remux_sdks::remux::CollectionType::Boxsets)
                })
                .filter_map(|item| {
                    item.name
                        .map(|n| {
                            (
                                n,
                                item.id
                                    .to_string(),
                            )
                        })
                })
                .collect();
            collection_options.set(options);
        });
    });

    let ops = ops_for_field(&field_val);
    let is_trailer = field_val == "has_trailer";
    let is_parental_rating = field_val == "parental_rating";
    let is_catalog = field_val == "catalog";
    // Yes/No fields: one rule per field, no operator.
    let boolean_field = ["favorite", "watchlist", "in_progress", "played", "upcoming"]
        .into_iter()
        .find(|field| *field == field_val);
    let is_media_kind = field_val == "media_kind";
    let hide_operator = is_trailer
        || is_parental_rating
        || boolean_field.is_some()
        || field_val == "for_you"
        || field_val == "recent_seed";

    let fv1 = field_val.clone();
    let fv2 = field_val.clone();
    let ov1 = op_val.clone();
    let vv1 = value_val.clone();
    let vv2 = value_val.clone();

    let grouped_ratings: Vec<(i32, String)> = {
        let ratings = parental_ratings.read();
        let mut groups: Vec<(i32, i32, String)> = vec![];
        for rating in ratings
            .iter()
            .filter(|r| {
                r.value
                    .is_some()
            })
        {
            let score = rating
                .value
                .unwrap();
            let sub = rating
                .rating_score
                .as_ref()
                .and_then(|s| s.sub_score)
                .unwrap_or(0);
            if let Some(last) = groups.last_mut() {
                if last.0 == score && last.1 == sub {
                    last.2
                        .push('/');
                    last.2
                        .push_str(&rating.name);
                    continue;
                }
            }
            groups.push((
                score,
                sub,
                rating
                    .name
                    .clone(),
            ));
        }
        groups
            .into_iter()
            .map(|(score, _, label)| (score, label))
            .collect()
    };

    let current_field = field_val.clone();
    let show_field = move |key: &'static str| {
        (allowed_fields.is_empty() || allowed_fields.contains(&key))
            // A hidden field stays selectable on a rule that already uses it,
            // so an old rule doesn't silently show as another field.
            && (!hidden_fields.contains(&key) || current_field == key)
    };

    let field_style = if hide_operator {
        "flex:1 1 100%;min-width:110px"
    } else {
        "flex:1 1 110px;min-width:110px"
    };
    rsx! {
        div { style: "display:flex;align-items:flex-start;gap:6px;flex-wrap:wrap",
            select {
                class: "select-input",
                style: "{field_style}",
                value: "{field_val}",
                onchange: move |e| {
                    let new_field = e.value();
                    let default_op = ops_for_field(&new_field).first().map(|(v, _)| *v).unwrap_or("");
                    if let Some(row) = rules.write().get_mut(idx) {
                        *row = raw_to_rule(&new_field, default_op, "");
                    }
                },
                if show_field("genre")           { option { value: "genre",            selected: field_val == "genre",            { field_label("genre") } } }
                if show_field("year")            { option { value: "year",             selected: field_val == "year",             { field_label("year") } } }
                if show_field("rating_audience") { option { value: "rating_audience",  selected: field_val == "rating_audience",  { field_label("rating_audience") } } }
                if show_field("rating_critic")   { option { value: "rating_critic",    selected: field_val == "rating_critic",    { field_label("rating_critic") } } }
                if show_field("parental_rating") { option { value: "parental_rating",  selected: field_val == "parental_rating",  { field_label("parental_rating") } } }
                if show_field("runtime")         { option { value: "runtime",          selected: field_val == "runtime",          { field_label("runtime") } } }
                if show_field("popularity")      { option { value: "popularity",       selected: field_val == "popularity",       { field_label("popularity") } } }
                if show_field("date_added")      { option { value: "date_added",       selected: field_val == "date_added",       { field_label("date_added") } } }
                if show_field("series_status")   { option { value: "series_status",    selected: field_val == "series_status",    { field_label("series_status") } } }
                if show_field("season_count")    { option { value: "season_count",     selected: field_val == "season_count",     { field_label("season_count") } } }
                if show_field("tag")             { option { value: "tag",              selected: field_val == "tag",              { field_label("tag") } } }
                if show_field("studio")          { option { value: "studio",           selected: field_val == "studio",           { field_label("studio") } } }
                if show_field("has_trailer")     { option { value: "has_trailer",      selected: field_val == "has_trailer",      { field_label("has_trailer") } } }
                if show_field("country")         { option { value: "country",          selected: field_val == "country",          { field_label("country") } } }
                if show_field("original_language") { option { value: "original_language", selected: field_val == "original_language", { field_label("original_language") } } }
                if show_field("person")          { option { value: "person",           selected: field_val == "person",           { field_label("person") } } }
                if show_field("catalog")         { option { value: "catalog",          selected: field_val == "catalog",          { field_label("catalog") } } }
                // "collection_id" matches a *collection's own id* — used both to pick
                // which collections belong in a group container, and (server-side, as
                // the one deliberate exception to "policy filters don't touch container
                // queries") to hide specific collections from a user's browse views.
                // It never filters content items, so a hidden collection's members
                // stay visible everywhere else they'd otherwise appear.
                if show_field("collection_id")   { option { value: "collection_id",    selected: field_val == "collection_id",    { field_label("collection_id") } } }
                // "collection_tag" is the same, matching a collection by its own tags.
                if show_field("collection_tag")  { option { value: "collection_tag",   selected: field_val == "collection_tag",   { field_label("collection_tag") } } }
                if show_field("favorite")        { option { value: "favorite",         selected: field_val == "favorite",         { field_label("favorite") } } }
                if show_field("watchlist")       { option { value: "watchlist",        selected: field_val == "watchlist",        { field_label("watchlist") } } }
                if show_field("in_progress")     { option { value: "in_progress",      selected: field_val == "in_progress",      { field_label("in_progress") } } }
                if show_field("played")         { option { value: "played",          selected: field_val == "played",          { field_label("played") } } }
                if show_field("upcoming")        { option { value: "upcoming",         selected: field_val == "upcoming",         { field_label("upcoming") } } }
                if show_field("for_you")         { option { value: "for_you",          selected: field_val == "for_you",          { field_label("for_you") } } }
                if show_field("recent_seed")     { option { value: "recent_seed",      selected: field_val == "recent_seed",      { field_label("recent_seed") } } }
                if show_field("media_kind")      { option { value: "media_kind",       selected: field_val == "media_kind",       { field_label("media_kind") } } }
            }
            if !hide_operator {
                select {
                    class: "select-input",
                    style: "flex:1 1 80px;min-width:80px",
                    value: "{op_val}",
                    onchange: move |e| {
                        if let Some(row) = rules.write().get_mut(idx) {
                            *row = raw_to_rule(&fv1, &e.value(), &vv1);
                        }
                    },
                    for (op_v, op_l) in ops.iter() {
                        option { value: *op_v, selected: op_val == *op_v, "{op_l}" }
                    }
                }
            }
            if is_media_kind {
                div {
                    style: "flex:2 1 130px;min-width:130px;display:flex;flex-wrap:wrap;gap:8px;align-items:center",
                    {
                        let sel: Vec<String> = vv2
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        // Compute checked state eagerly so sel can be dropped before closures.
                        let kinds: Vec<(&str, &str, bool)> = [
                            ("movie", "Movie"),
                            ("series", "Series"),
                            ("music", "Music"),
                            ("live_tv", "Live TV"),
                        ]
                        .iter()
                        .map(|(kv, kl)| (*kv, *kl, sel.contains(&kv.to_string())))
                        .collect();
                        drop(sel);
                        kinds
                            .into_iter()
                            .enumerate()
                            .map(|(ki, (kv, kl, is_checked))| {
                                let kv = kv.to_string();
                                let fv = fv2.clone();
                                let ov = ov1.clone();
                                let vv = vv2.clone();
                                rsx! {
                                    div {
                                        key: "{ki}",
                                        style: "display:flex;align-items:center;gap:4px;white-space:nowrap",
                                        Switch {
                                            checked: is_checked,
                                            on_change: move |v| {
                                                let mut vals: Vec<String> = vv
                                                    .split(',')
                                                    .map(|s| s.trim().to_string())
                                                    .filter(|s| !s.is_empty())
                                                    .collect();
                                                if v {
                                                    if !vals.contains(&kv) {
                                                        vals.push(kv.clone());
                                                    }
                                                } else {
                                                    vals.retain(|val| val != &kv);
                                                }
                                                if let Some(row) = rules.write().get_mut(idx) {
                                                    *row = raw_to_rule(&fv, &ov, &vals.join(", "));
                                                }
                                            },
                                        }
                                        "{kl}"
                                    }
                                }
                            })
                    }
                }
            } else if is_catalog {
                ChipInput {
                    field_key: "catalog".to_string(),
                    op_val: op_val.clone(),
                    values: rule_values(&rule),
                    idx,
                    rules,
                    value_labels: Some(catalog_options),
                }
            } else if is_collection_id {
                ChipInput {
                    field_key: field_val.clone(),
                    op_val: op_val.clone(),
                    values: rule_values(&rule),
                    idx,
                    rules,
                    value_labels: Some(collection_options),
                }
            } else if field_val == "for_you" {
                select {
                    class: "select-input",
                    style: "flex:2 1 130px;min-width:130px",
                    value: "{value_val}",
                    onchange: move |e| {
                        if let Some(row) = rules.write().get_mut(idx) {
                            // Keep any tuning set in the rule's JSON.
                            if let FilterRule::ForYou { dimension, .. } = row {
                                *dimension = parse_for_you_dimension(&e.value());
                            } else {
                                *row = raw_to_rule("for_you", "", &e.value());
                            }
                        }
                    },
                    for (dv, dl) in FOR_YOU_DIMENSIONS {
                        option { value: dv, selected: value_val == dv, "{dl}" }
                    }
                }
                if let FilterRule::ForYou { dimension: ForYouDimension::Mixed, fill_with_genres, .. } = &rule {
                    select {
                        class: "select-input",
                        style: "flex:2 1 130px;min-width:130px",
                        title: "When few titles share a person with what was watched, top the row up with titles in the same genres, after the person matches",
                        value: if fill_with_genres.unwrap_or(false) { "true" } else { "false" },
                        onchange: move |e| {
                            if let Some(FilterRule::ForYou { fill_with_genres, .. }) = rules.write().get_mut(idx) {
                                *fill_with_genres = (e.value() == "true").then_some(true);
                            }
                        },
                        option { value: "false", selected: !fill_with_genres.unwrap_or(false), "Fill with genres: no" }
                        option { value: "true", selected: fill_with_genres.unwrap_or(false), "Fill with genres: yes" }
                    }
                }
            } else if let FilterRule::RecentSeed { index, of_title, name, .. } = &rule {
                select {
                    class: "select-input",
                    style: "flex:2 1 130px;min-width:130px",
                    value: "{value_val}",
                    onchange: move |e| {
                        if let Some(FilterRule::RecentSeed { seed, .. }) = rules.write().get_mut(idx) {
                            *seed = parse_recent_seed_kind(&e.value());
                        }
                    },
                    for (kv, kl) in RECENT_SEED_KINDS {
                        option { value: kv, selected: value_val == kv, "{kl}" }
                    }
                }
                input {
                    class: "field-input",
                    style: "flex:0 1 70px;min-width:60px",
                    r#type: "number",
                    min: "1",
                    title: "Which seed, from 1 (with a play set: which of its people, in billing order)",
                    value: "{index.unwrap_or(1)}",
                    oninput: move |e| {
                        if let Some(FilterRule::RecentSeed { index, .. }) = rules.write().get_mut(idx) {
                            *index = e.value().parse().ok().filter(|n| *n > 1);
                        }
                    },
                }
                if value_val != "title" {
                    input {
                        class: "field-input",
                        style: "flex:0 1 90px;min-width:80px",
                        r#type: "number",
                        min: "1",
                        placeholder: "Of play",
                        title: "Take the seed from this recent play, from 1 (empty: the whole recent taste)",
                        value: "{of_title.map(|n| n.to_string()).unwrap_or_default()}",
                        oninput: move |e| {
                            if let Some(FilterRule::RecentSeed { of_title, .. }) = rules.write().get_mut(idx) {
                                *of_title = e.value().parse().ok().filter(|n| *n >= 1);
                            }
                        },
                    }
                }
                input {
                    class: "field-input",
                    style: "flex:2 1 160px;min-width:130px",
                    r#type: "text",
                    placeholder: "Row name, e.g. Because you watched {{seed}}",
                    value: "{name.clone().unwrap_or_default()}",
                    oninput: move |e| {
                        if let Some(FilterRule::RecentSeed { name, .. }) = rules.write().get_mut(idx) {
                            let v = e.value();
                            *name = (!v.trim().is_empty()).then_some(v);
                        }
                    },
                }
                if let FilterRule::RecentSeed { seed: RecentSeedKind::Title, fill_with_partial_matches, .. } = &rule {
                    select {
                        class: "select-input",
                        style: "flex:2 1 130px;min-width:130px",
                        title: "When few titles share enough with the watched title, top the row up with titles sharing one attribute, after the full matches",
                        value: if fill_with_partial_matches.unwrap_or(false) { "true" } else { "false" },
                        onchange: move |e| {
                            if let Some(FilterRule::RecentSeed { fill_with_partial_matches, .. }) = rules.write().get_mut(idx) {
                                *fill_with_partial_matches = (e.value() == "true").then_some(true);
                            }
                        },
                        option { value: "false", selected: !fill_with_partial_matches.unwrap_or(false), "Fill with partial matches: no" }
                        option { value: "true", selected: fill_with_partial_matches.unwrap_or(false), "Fill with partial matches: yes" }
                    }
                }
            } else if let Some(field) = boolean_field {
                select {
                    class: "select-input",
                    style: "flex:2 1 130px;min-width:130px",
                    value: "{value_val}",
                    onchange: move |e| {
                        if let Some(row) = rules.write().get_mut(idx) {
                            *row = raw_to_rule(field, "", &e.value());
                        }
                    },
                    option { value: "true",  selected: value_val == "true",  "Yes" }
                    option { value: "false", selected: value_val == "false", "No" }
                }
            } else if is_trailer {
                select {
                    class: "select-input",
                    style: "flex:2 1 130px;min-width:130px",
                    value: "{value_val}",
                    onchange: move |e| {
                        if let Some(row) = rules.write().get_mut(idx) {
                            *row = raw_to_rule("has_trailer", "", &e.value());
                        }
                    },
                    option { value: "true",  selected: value_val == "true",  "Yes" }
                    option { value: "false", selected: value_val == "false", "No" }
                }
            } else if is_parental_rating {
                select {
                    class: "select-input",
                    style: "flex:2 1 130px;min-width:130px",
                    value: "{value_val}",
                    onchange: move |e| {
                        if let Some(row) = rules.write().get_mut(idx) {
                            *row = raw_to_rule(&fv2, "lt", &e.value());
                        }
                    },
                    option { value: "", selected: value_val.is_empty(), disabled: true, "Select rating" }
                    for (score, label) in grouped_ratings {
                        option {
                            value: "{score}",
                            selected: value_val == score.to_string(),
                            "{label}"
                        }
                    }
                }
            } else if field_val == "series_status" {
                select {
                    class: "select-input",
                    style: "flex:2 1 130px;min-width:130px",
                    value: "{value_val}",
                    onchange: move |e| {
                        if let Some(row) = rules.write().get_mut(idx) {
                            *row = raw_to_rule("series_status", &ov1, &e.value());
                        }
                    },
                    option { value: "", selected: value_val.is_empty(), disabled: true, "Select status" }
                    option { value: "continuing", selected: value_val == "continuing", "Continuing" }
                    option { value: "ended", selected: value_val == "ended", "Ended" }
                    option { value: "unreleased", selected: value_val == "unreleased", "Unreleased" }
                }
            } else if is_set_field(&field_val) {
                ChipInput {
                    field_key: field_val.clone(),
                    op_val: op_val.clone(),
                    values: rule_values(&rule),
                    idx,
                    rules,
                }
            } else {
                input {
                    class: "field-input",
                    style: "flex:2 1 130px;min-width:130px",
                    r#type: "text",
                    placeholder: value_placeholder(&fv2),
                    value: "{vv2}",
                    oninput: move |e| {
                        if let Some(row) = rules.write().get_mut(idx) {
                            *row = raw_to_rule(&fv2, &ov1, &e.value());
                        }
                    },
                }
            }
            button {
                r#type: "button",
                class: "btn btn-ghost",
                style: "padding:4px 8px;color:var(--text-muted)",
                onclick: move |_| {
                    let mut r = rules.write();
                    if idx < r.len() {
                        r.remove(idx);
                    }
                },
                "✕"
            }
        }
    }
}

#[component]
fn FilterGroupRow(
    group_idx: usize,
    group: FilterGroup,
    groups: Signal<Vec<FilterGroup>>,
    #[props(default)] allowed_fields: Vec<&'static str>,
    #[props(default)] hidden_fields: Vec<&'static str>,
) -> Element {
    let default_new_rule = if let Some(&first) = allowed_fields.first() {
        let default_op = ops_for_field(first)
            .first()
            .map(|(v, _)| *v)
            .unwrap_or("");
        raw_to_rule(first, default_op, "")
    } else {
        FilterRule::Genre {
            op: SetOp::In,
            values: vec![],
        }
    };
    let can_delete = groups
        .read()
        .len()
        > 1;

    // Proxy signals so FilterRuleRow can mutate the group's rules via the groups signal.
    let mut rules: Signal<Vec<FilterRule>> = {
        let g = group.clone();
        use_signal(move || {
            g.rules
                .clone()
        })
    };
    let mut group_match: Signal<FilterMatchMode> = {
        let m = group
            .match_mode
            .clone();
        use_signal(move || m)
    };

    // Sync local signals back into the parent `groups` signal when they change.
    use_effect(move || {
        let r = rules
            .read()
            .clone();
        let m = group_match
            .read()
            .clone();
        let mut gs = groups.write();
        if let Some(g) = gs.get_mut(group_idx) {
            g.rules = r;
            g.match_mode = m;
        }
    });

    rsx! {
        div {
            style: "border:1px solid var(--border);border-radius:6px;padding:10px 12px;background:var(--bg-alt, var(--bg));display:flex;flex-direction:column;gap:6px",

            // Group header: match mode selector + remove button
            div { style: "display:flex;align-items:center;justify-content:space-between",
                div { style: "display:flex;align-items:center;gap:6px",
                    span { style: "font-size:0.75rem;color:var(--text-muted);text-transform:uppercase;letter-spacing:.04em", "Match" }
                    select {
                        class: "select-input",
                        style: "padding:2px 6px;font-size:0.8rem",
                        value: if *group_match.read() == FilterMatchMode::All { "all" } else { "any" },
                        onchange: move |e| {
                            group_match.set(if e.value() == "any" { FilterMatchMode::Any } else { FilterMatchMode::All });
                        },
                        option { value: "all", "All (AND)" }
                        option { value: "any", "Any (OR)" }
                    }
                }
                if can_delete {
                    button {
                        r#type: "button",
                        class: "btn btn-ghost",
                        style: "font-size:0.75rem;color:var(--text-muted);padding:2px 6px",
                        onclick: move |_| {
                            groups.write().remove(group_idx);
                        },
                        "✕ Remove group"
                    }
                }
            }

            // Rules inside this group
            div { style: "display:flex;flex-direction:column;gap:0",
                for (idx, rule) in rules.read().iter().enumerate() {
                    div { key: "{idx}",
                        if idx > 0 {
                            div { style: "height:1px;background:var(--border);margin:6px 0;opacity:0.5" }
                        }
                        FilterRuleRow {
                            idx,
                            rule: rule.clone(),
                            rules,
                            allowed_fields: allowed_fields.clone(),
                            hidden_fields: hidden_fields.clone(),
                        }
                    }
                }
            }

            button {
                r#type: "button",
                class: "btn btn-ghost",
                style: "font-size:0.82rem;align-self:flex-start;margin-top:2px",
                onclick: move |_| {
                    rules.write().push(default_new_rule.clone());
                },
                "+ Add rule"
            }
        }
    }
}

#[component]
pub fn FilterRuleEditor(
    match_mode: Signal<FilterMatchMode>,
    groups: Signal<Vec<FilterGroup>>,
    #[props(default)] allowed_fields: Vec<&'static str>,
    #[props(default)] hidden_fields: Vec<&'static str>,
    #[props(default = "Media Filters")] title: &'static str,
) -> Element {
    let has_multiple = groups
        .read()
        .len()
        > 1;
    rsx! {
        div {
            style: "background:var(--bg);border:1px solid var(--border);border-left:3px solid var(--info);border-radius:8px;padding:12px 14px",

            // Header: title + group combiner (only shown when >1 group)
            div { style: "display:flex;align-items:center;justify-content:space-between;margin-bottom:10px",
                label { class: "field-label", style: "margin:0", "{title}" }
                if has_multiple {
                    div { style: "display:flex;align-items:center;gap:6px",
                        span { style: "font-size:0.8rem;color:var(--text-muted)", "Combine groups" }
                        select {
                            class: "select-input",
                            style: "padding:2px 6px;font-size:0.8rem",
                            value: if *match_mode.read() == FilterMatchMode::All { "all" } else { "any" },
                            onchange: move |e| {
                                match_mode.set(if e.value() == "any" { FilterMatchMode::Any } else { FilterMatchMode::All });
                            },
                            option { value: "all", "AND" }
                            option { value: "any", "OR" }
                        }
                    }
                }
            }

            // Groups
            div { style: "display:flex;flex-direction:column;gap:8px",
                for (idx, group) in groups.read().iter().cloned().enumerate() {
                    FilterGroupRow {
                        key: "{idx}",
                        group_idx: idx,
                        group,
                        groups,
                        allowed_fields: allowed_fields.clone(),
                        hidden_fields: hidden_fields.clone(),
                    }
                }
            }

            button {
                r#type: "button",
                class: "btn btn-ghost",
                style: "margin-top:10px;font-size:0.85rem",
                onclick: move |_| {
                    groups.write().push(FilterGroup::default());
                },
                "+ Add group"
            }
        }
    }
}

/// A flat list of collection rules ("collection is / is not ..."). Unlike media
/// filters these never touch media items. For a user policy the server reads
/// every collection rule regardless of grouping, so one flat list is enough.
/// `fields` lists the rule fields offered; the first is used for a new rule.
#[component]
pub fn CollectionRuleEditor(
    rules: Signal<Vec<FilterRule>>,
    hint: &'static str,
    #[props(default = vec!["collection_id"])] fields: Vec<&'static str>,
) -> Element {
    let new_field = fields
        .first()
        .copied()
        .unwrap_or("collection_id");
    let default_op = ops_for_field("collection_id")
        .first()
        .map(|(v, _)| *v)
        .unwrap_or("");
    rsx! {
        div {
            style: "background:var(--bg);border:1px solid var(--border);border-left:3px solid var(--info);border-radius:8px;padding:12px 14px",
            label { class: "field-label", style: "margin:0 0 4px", "Collection Filters" }
            p { class: "field-hint", style: "margin:0 0 10px", "{hint}" }
            div { style: "display:flex;flex-direction:column;gap:0",
                for (idx, rule) in rules.read().iter().enumerate() {
                    div { key: "{idx}",
                        if idx > 0 {
                            div { style: "height:1px;background:var(--border);margin:6px 0;opacity:0.5" }
                        }
                        FilterRuleRow {
                            idx,
                            rule: rule.clone(),
                            rules,
                            allowed_fields: fields.clone(),
                        }
                    }
                }
            }
            button {
                r#type: "button",
                class: "btn btn-ghost",
                style: "font-size:0.82rem;margin-top:6px",
                onclick: move |_| {
                    rules.write().push(raw_to_rule(new_field, default_op, ""));
                },
                "+ Add rule"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn for_you_dimensions_round_trip_through_the_menu() {
        for (value, _) in FOR_YOU_DIMENSIONS {
            assert_eq!(
                for_you_dimension_str(&parse_for_you_dimension(value)),
                value
            );
        }
        assert_eq!(parse_for_you_dimension("mixed"), ForYouDimension::Mixed);
        assert_eq!(parse_for_you_dimension("unknown"), ForYouDimension::Genre);
    }
}
