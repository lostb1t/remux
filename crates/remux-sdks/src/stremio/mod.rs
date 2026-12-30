use crate::{CachedEndpoint, Endpoint, RestClient};

use anyhow::Result;
//use chrono::{DateTime, Utc};
use chrono::{DateTime, Duration, Utc};
use remux_utils as utils;
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use serde_with::skip_serializing_none;
use std::{collections::HashMap, str::FromStr};
use url::Url;
use uuid::Uuid;

#[derive(
    //  Default,
    //   strum_macros::EnumString,
    strum_macros::Display,
    Debug,
    Clone,
    PartialEq,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[derive(::schemars::JsonSchema)]
pub enum MediaType {
    Movie,
    Series,
    Tv,
    Channel,
    Events,

    // custom
    Album,
    Artist,
    Track,
    #[strum(to_string = "{0}")]
    #[serde(untagged)]
    Other(String),
}

#[derive(
    strum_macros::Display,
    strum_macros::EnumString,
    Default,
    Debug,
    Clone,
    PartialEq,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "lowercase")]
pub enum ResourceType {
    #[serde(alias = "streams")]
    #[default]
    Stream,
    Subtitles,
    Catalog,
    Meta,
    #[strum(to_string = "addon_catalog")]
    AddonCatalog,
    /// Tells the addon what a user plays, instead of asking it for something.
    Player,
    /// As `Player`, for what a user marks as watched or adds to their library.
    Library,

    // custom
    /// The addon's own endpoints, from the manifest's `remux` block.
    Api,
    Search,
    Lyrics,
    Segment,
    Metrics,
    Tracking,

    #[strum(to_string = "{0}")]
    #[serde(untagged)]
    Other(String),
}

impl ResourceType {
    /// Whether this resource tells the addon what users watch.
    pub fn shares_activity(&self) -> bool {
        matches!(self, Self::Player | Self::Library)
    }

    /// Whether this gives an addon something of the users, so that an admin has
    /// to switch it on.
    pub fn needs_consent(&self) -> bool {
        self.shares_activity() || matches!(self, Self::Api)
    }
}

#[derive(Debug, Clone)]
pub struct ManifestEndpoint;

impl Endpoint for ManifestEndpoint {
    type Output = Manifest;

    fn path(&self) -> String {
        "/manifest.json".into()
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    pub resources: Vec<Resource>,
    pub types: Vec<String>,
    #[serde(default)]
    pub catalogs: Vec<Catalog>,
    pub id_prefixes: Option<Vec<String>>,
    pub logo: Option<String>,
    pub behavior_hints: Option<ManifestBehaviorHints>,
    #[serde(default, deserialize_with = "deserialize_remux_block")]
    pub remux: Option<ManifestRemux>,
}

/// What an addon adds for Remux, in the `remux` block of a Stremio or Eclipse
/// manifest.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ManifestRemux {
    /// The addon has endpoints of its own, below `/api`.
    #[serde(default)]
    pub api: bool,
}

/// A block that isn't what Remux expects doesn't cost the rest of the manifest.
pub fn deserialize_remux_block<'de, D>(
    deserializer: D,
) -> Result<Option<ManifestRemux>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|v| serde_json::from_value(v).ok()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestBehaviorHints {
    #[serde(default)]
    pub epg_provider: bool,
}

impl Manifest {
    pub fn get_catalog(&self, id: &str, kind: &String) -> Option<Catalog> {
        self.catalogs
            .iter()
            .find(|c| &c.kind == kind && c.id == id)
            .cloned()
    }

    pub fn get_search_catalog(&self, kind: &String) -> Option<Catalog> {
        self.catalogs
            .iter()
            .find(|c| {
                &c.kind == kind
                    && c.extra
                        .iter()
                        .any(|e| e.name == "search")
            })
            .cloned()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Resource {
    #[serde(deserialize_with = "deserialize_simple")]
    Simple(ResourceType),
    Detailed(ResourceRef),
}

fn deserialize_simple<'de, D>(d: D) -> Result<ResourceType, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Only accept a string for the Simple variant. A name this server does not
    // know is kept as `Other`, like the detailed form does: a manifest listing
    // a resource of its own must still be readable.
    let s = String::deserialize(d)?;
    Ok(ResourceType::from_str(&s).unwrap_or(ResourceType::Other(s)))
}

impl Resource {
    pub fn resource_type(&self) -> ResourceType {
        match self {
            Resource::Simple(s) => s.clone(),
            Resource::Detailed(r) => r
                .name
                .clone(),
        }
    }

    /// Converts into a `ResourceRef`, promoting a Simple resource to one with
    /// empty types and no idPrefixes.
    pub fn into_ref(self) -> ResourceRef {
        match self {
            Resource::Simple(name) => ResourceRef {
                name,
                types: vec![],
                id_prefixes: None,
            },
            Resource::Detailed(r) => r,
        }
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceRef {
    #[serde(default)]
    pub name: ResourceType,
    pub types: Vec<String>,
    pub id_prefixes: Option<Vec<String>>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Catalog {
    pub id: String,
    // this is a string because there isnt a fixed definition. Could be anythinf
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub extra: Vec<ExtraProp>,
}

impl Catalog {}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtraProp {
    pub name: String,
    #[serde(default)]
    pub is_required: bool,
    #[serde(default, deserialize_with = "deserialize_options_skip_nulls")]
    pub options: Option<Vec<String>>,
}

fn deserialize_options_skip_nulls<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt: Option<Vec<Option<String>>> = Option::deserialize(deserializer)?;
    Ok(opt.map(|v| {
        v.into_iter()
            .flatten()
            .collect()
    }))
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize)]
pub struct CatalogEndpoint {
    #[serde(skip)]
    pub kind: String,
    #[serde(skip)]
    pub id: String,

    pub search: Option<String>,
    pub genre: Option<String>,
    pub skip: Option<u32>,
    //pub extra: Option<HashMap<String, String>>,
}

impl Endpoint for CatalogEndpoint {
    type Output = CatalogResponse;

    fn path(&self) -> String {
        let mut ep = format!("/catalog/{}/{}", self.kind, self.id);

        let mut extras = Vec::new();
        if let Some(skip) = self.skip {
            extras.push(format!("skip={}", skip));
        }
        if let Some(search) = &self.search {
            extras.push(format!("search={}", search));
        }
        if let Some(genre) = &self.genre {
            extras.push(format!("genre={}", genre));
        }

        if !extras.is_empty() {
            ep.push('/');
            ep.push_str(&extras.join("&"));
        }

        ep.push_str(".json");
        ep
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogResponse {
    pub metas: Vec<Meta>,
}

#[derive(Debug, Clone)]
pub struct GuideEndpoint {
    pub catalog_id: String,
    pub date: chrono::NaiveDate,
    pub skip: Option<usize>,
}

impl Endpoint for GuideEndpoint {
    type Output = GuideResponse;

    fn path(&self) -> String {
        let mut path = format!("/catalog/tv/{}/date={}", self.catalog_id, self.date);
        if let Some(skip) = self.skip {
            path.push_str(&format!("&skip={skip}"));
        }
        path.push_str(".json");
        path
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuideResponse {
    pub metas_detailed: Vec<GuideChannel>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuideChannel {
    pub id: String,
    #[serde(default)]
    pub videos: Vec<GuideProgram>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuideProgram {
    pub id: String,
    pub title: Option<String>,
    pub name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_guide_time")]
    pub start_time: Option<DateTime<Utc>>,
    #[serde(default, deserialize_with = "deserialize_guide_time")]
    pub end_time: Option<DateTime<Utc>>,
    pub overview: Option<String>,
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub genres: Vec<String>,
}

fn deserialize_guide_time<'de, D>(de: D) -> Result<Option<DateTime<Utc>>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<serde_json::Value>::deserialize(de)?
        .and_then(|value| serde_json::from_value(value).ok()))
}

// #[skip_serializing_none]
#[derive(Debug, Clone)]
pub struct MetaEndpoint {
    pub media_type: MediaType,
    pub id: String,
    pub season: Option<i64>,
    pub episode: Option<i64>,
}

impl Endpoint for MetaEndpoint {
    type Output = MetaResponse;

    fn path(&self) -> String {
        let mut id = self
            .id
            .clone();
        if self
            .season
            .is_some()
            || self
                .episode
                .is_some()
        {
            id = format!(
                "{}:{}:{}",
                id,
                self.season
                    .unwrap_or(0),
                self.episode
                    .unwrap_or(0)
            );
        }
        format!("/meta/{}/{}.json", self.media_type, id)
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetaResponse {
    /// Absent (or null) when the addon does not know the id: Cinemeta answers
    /// 200 `{}` for those, and others (AniSync) 200 `{"meta":{}}`.
    #[serde(default, deserialize_with = "deserialize_meta")]
    pub meta: Option<Meta>,
}

/// A `meta` that is null or an empty object means "unknown id", not a
/// malformed response.
fn deserialize_meta<'de, D>(deserializer: D) -> Result<Option<Meta>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Object(map)) if map.is_empty() => Ok(None),
        Some(value) => serde_json::from_value(value)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

/// `/subtitles/{type}/{id}/{extraArgs}.json`. The optional `filename` and
/// `videoSize` extras let addons match the subtitle to the exact release being
/// played; without them an addon can only return a list for the title.
#[derive(Debug, Clone)]
pub struct SubtitlesEndpoint {
    pub media_type: MediaType,
    pub imdb_id: String,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub filename: Option<String>,
    pub video_size: Option<i64>,
    pub video_hash: Option<String>,
}

impl Endpoint for SubtitlesEndpoint {
    type Output = SubtitlesResponse;

    fn path(&self) -> String {
        let id = match (self.season, self.episode) {
            (Some(s), Some(e)) => format!("{}:{}:{}", self.imdb_id, s, e),
            _ => self
                .imdb_id
                .clone(),
        };
        let mut extras = Vec::new();
        if let Some(hash) = self
            .video_hash
            .as_deref()
            .filter(|h| !h.is_empty())
        {
            extras.push(format!("videoHash={}", urlencoding::encode(hash)));
        }
        if let Some(size) = self.video_size {
            extras.push(format!("videoSize={size}"));
        }
        if let Some(name) = self
            .filename
            .as_deref()
            .filter(|name| !name.is_empty())
        {
            extras.push(format!("filename={}", urlencoding::encode(name)));
        }
        if extras.is_empty() {
            format!("/subtitles/{}/{}.json", self.media_type, id)
        } else {
            format!(
                "/subtitles/{}/{}/{}.json",
                self.media_type,
                id,
                extras.join("&")
            )
        }
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitlesResponse {
    pub subtitles: Vec<Subtitle>,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subtitle {
    pub id: String,
    pub url: String,
    pub sub_encoding: Option<String>,
    pub lang: Option<String>,
    pub subtitle_file_name: Option<String>,
    pub movie_release_name: Option<String>,
    pub title: Option<String>,
    #[serde(rename = "from_trusted")]
    pub from_trusted: Option<bool>,
    #[serde(rename = "ai_translated")]
    pub ai_translated: Option<bool>,
}

/// A legacy `trailers` entry: `{source, type}` with `source` a YouTube id.
/// Stremio also accepts a YouTube stream (`{ytId}`) here.
#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Trailer {
    pub source: Option<String>,
    pub yt_id: Option<String>,
    pub name: Option<String>,
    pub title: Option<String>,
    pub lang: Option<String>,
    pub r#type: Option<String>,
}

/// A `trailerStreams` entry: a stream, of which a YouTube id or a URL plays
/// as a trailer.
#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrailerStream {
    pub yt_id: Option<String>,
    pub url: Option<String>,
    pub name: Option<String>,
    pub title: Option<String>,
}

/// A `links` entry. Stremio's are `{name, category, url}`; Trailerio sends
/// `{trailers, provider}` with `trailers` a direct video URL.
#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Link {
    pub name: Option<String>,
    pub category: Option<String>,
    pub url: Option<String>,
    pub trailers: Option<String>,
    pub provider: Option<String>,
}

/// Where a trailer plays from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrailerSource {
    YouTube(String),
    Url(String),
}

/// A trailer a meta lists, read the way stremio-core reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaTrailer {
    pub source: TrailerSource,
    pub name: Option<String>,
}

impl TrailerStream {
    fn to_trailer(&self) -> Option<MetaTrailer> {
        let source = match (non_empty(&self.yt_id), non_empty(&self.url)) {
            (Some(id), _) => TrailerSource::YouTube(id),
            (None, Some(url)) => TrailerSource::Url(url),
            (None, None) => return None,
        };
        Some(MetaTrailer {
            source,
            name: non_empty(&self.name).or_else(|| non_empty(&self.title)),
        })
    }
}

fn non_empty(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// A list whose malformed entries are dropped instead of failing the whole
/// meta: trailers are a nice-to-have, never a reason to lose an item.
fn deserialize_lenient_list<'de, D, T>(de: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    Ok(match Option::<serde_json::Value>::deserialize(de)? {
        Some(serde_json::Value::Array(items)) => Some(
            items
                .into_iter()
                .filter_map(|item| serde_json::from_value(item).ok())
                .collect(),
        ),
        _ => None,
    })
}

/// The trailers in `trailer_streams`, or, without it, in the legacy
/// `trailers` (only those of type `Trailer`, as stremio-core does).
fn read_trailers(
    trailer_streams: Option<&[TrailerStream]>,
    legacy: Option<&[Trailer]>,
) -> Vec<MetaTrailer> {
    if let Some(streams) = trailer_streams {
        return streams
            .iter()
            .filter_map(TrailerStream::to_trailer)
            .collect();
    }
    legacy
        .unwrap_or_default()
        .iter()
        .filter(|t| {
            t.r#type
                .as_deref()
                .is_none_or(|kind| kind.eq_ignore_ascii_case("trailer"))
        })
        .filter_map(|t| {
            Some(MetaTrailer {
                source: TrailerSource::YouTube(
                    non_empty(&t.source).or_else(|| non_empty(&t.yt_id))?,
                ),
                name: non_empty(&t.name).or_else(|| non_empty(&t.title)),
            })
        })
        .collect()
}

#[derive(
    //   strum_macros::EnumString,
    strum_macros::Display,
    Debug,
    Clone,
    Default,
    PartialEq,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "PascalCase")]
#[strum(serialize_all = "lowercase")]
#[derive(::schemars::JsonSchema)]
pub enum Status {
    Upcoming,
    Planned,
    Continuing,
    Ended,
    Canceled,
    #[serde(rename = "Returning Series")]
    ReturningSeries,
    #[serde(rename = "In Production")]
    InProduction,
    Running,
    #[default]
    #[serde(other)]
    Other,
}

/// Parsed representation of the Stremio `releaseInfo` field.
///
/// The raw value may be an integer (`2016`) or a string (`"2016"`, `"2016-"`,
/// `"2016-2025"`). An integer or bare year string means we only know the start
/// year. A trailing dash means the series is ongoing. A closed range means it
/// has ended.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub enum ReleaseInfo {
    /// Only a start year is known (e.g. `2016` or `"2016"`).
    Year(i32),
    /// Series is ongoing (e.g. `"2016-"`).
    Ongoing { start: i32 },
    /// Series has ended (e.g. `"2016-2025"`).
    Ended { start: i32, end: i32 },
    /// A live TV listing that is on air now (`"LIVE"`), sent by addons that
    /// give no `released` time.
    Live,
    /// A listing's start time, sent by addons that give no `released` time
    /// (e.g. `"29 Nov 2026 · 10:30 UTC"` or an RFC 3339 timestamp).
    StartsAt(DateTime<Utc>),
}

impl ReleaseInfo {
    /// Start or release year carried by this `releaseInfo` entry, if valid.
    pub fn start_year(&self) -> Option<i32> {
        let year = match self {
            ReleaseInfo::Year(y)
            | ReleaseInfo::Ongoing { start: y }
            | ReleaseInfo::Ended { start: y, .. } => Some(*y),
            ReleaseInfo::StartsAt(dt) => Some(chrono::Datelike::year(dt)),
            ReleaseInfo::Live => None,
        };
        // Deserializing non-numeric strings (e.g. "", "TBA", "-2023") produces 0 via unwrap_or(0).
        year.filter(|&y| y > 0)
    }

    pub fn end_year(&self) -> Option<i32> {
        match self {
            ReleaseInfo::Ended { end, .. } => Some(*end),
            _ => None,
        }
    }
}

/// A start time written as text: RFC 3339, or a day, month name, year and
/// UTC time with any separator between date and time
/// (`"29 Nov 2026 · 10:30 UTC"`).
fn parse_release_datetime(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    let words: Vec<&str> = s
        .split(|c: char| c.is_whitespace() || c == '·' || c == ',' || c == '|')
        .filter(|w| !w.is_empty())
        .collect();
    let [day, month, year, time, rest @ ..] = words.as_slice() else {
        return None;
    };
    if !matches!(rest, [] | ["UTC"] | ["GMT"] | ["Z"]) {
        return None;
    }
    chrono::NaiveDateTime::parse_from_str(
        &format!("{day} {month} {year} {time}"),
        "%d %b %Y %H:%M",
    )
    .ok()
    .map(|dt| dt.and_utc())
}

impl<'de> serde::Deserialize<'de> for ReleaseInfo {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Int(i32),
            Str(String),
        }

        let raw = Raw::deserialize(de)?;
        let s = match raw {
            Raw::Int(n) => return Ok(ReleaseInfo::Year(n)),
            Raw::Str(s) => s,
        };

        if s.trim()
            .eq_ignore_ascii_case("live")
        {
            return Ok(ReleaseInfo::Live);
        }
        if let Some(start) = parse_release_datetime(&s) {
            return Ok(ReleaseInfo::StartsAt(start));
        }

        // Normalize en dash (U+2013) and em dash (U+2014) to ASCII hyphen.
        let s = s
            .replace('\u{2013}', "-")
            .replace('\u{2014}', "-");
        if let Some((left, right)) = s.split_once('-') {
            let start = left
                .trim()
                .parse::<i32>()
                .unwrap_or(0);
            let right = right.trim();
            if right.is_empty() {
                Ok(ReleaseInfo::Ongoing { start })
            } else if let Ok(end) = right.parse::<i32>() {
                Ok(ReleaseInfo::Ended { start, end })
            } else {
                Ok(ReleaseInfo::Year(start))
            }
        } else {
            let year = s
                .trim()
                .parse::<i32>()
                .unwrap_or(0);
            Ok(ReleaseInfo::Year(year))
        }
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    // #[serde(alias = "imdb_id", alias = "imdbId")]
    #[serde(rename = "imdb_id")]
    pub imdb_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_option_string_or_array")]
    pub country: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_option_string_or_array")]
    pub director: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "deserialize_option_string_or_array",
        alias = "actors"
    )]
    pub cast: Option<Vec<String>>,
    #[serde(
        default,
        rename = "writer",
        alias = "writers",
        deserialize_with = "deserialize_option_string_or_array"
    )]
    pub writer: Option<Vec<String>>,
    pub description: Option<String>,
    #[serde(default, deserialize_with = "deserialize_option_string_or_array")]
    pub genre: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_option_number_from_string"
    )]
    pub imdb_rating: Option<f64>,
    pub name: Option<String>,
    pub title: Option<String>,
    pub status: Option<Status>,
    pub released: Option<DateTime<Utc>>,
    pub slug: Option<String>,
    #[serde(rename = "type")]
    pub media_type: MediaType,
    pub certification: Option<String>,
    //#[serde(deserialize_with = "deserialize_string_from_number")]
    //pub year: String,
    pub moviedb_id: Option<u64>,

    /// Legacy trailers; see [`Meta::trailers`].
    #[serde(default, deserialize_with = "deserialize_lenient_list")]
    pub trailers: Option<Vec<Trailer>>,
    #[serde(default, deserialize_with = "deserialize_lenient_list")]
    pub trailer_streams: Option<Vec<TrailerStream>>,
    #[serde(default, deserialize_with = "deserialize_lenient_list")]
    pub links: Option<Vec<Link>>,

    pub background: Option<String>,
    pub logo: Option<String>,
    pub poster: Option<String>,
    pub thumbnail: Option<String>,

    pub awards: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_option_number_from_string"
    )]
    pub popularity: Option<f64>,
    pub id: String,
    #[serde(default, deserialize_with = "deserialize_option_string_or_array")]
    pub genres: Option<Vec<String>>,
    // pub season_posters: Option<Vec<String>>,
    pub release_info: Option<ReleaseInfo>,
    #[serde(default, deserialize_with = "deserialize_opt_duration_empty_ok")]
    pub runtime: Option<Duration>,

    // #[serde(rename = "videos")]
    pub videos: Option<Vec<Episode>>,
    #[serde(
        default,
        rename = "app_extras",
        deserialize_with = "deserialize_app_extras"
    )]
    pub app_extras: Option<AppExtras>,
}

impl Meta {
    /// The meta's trailers: `trailerStreams`, or the legacy `trailers` without
    /// it, followed by the direct videos Trailerio lists in `links`.
    pub fn trailers(&self) -> Vec<MetaTrailer> {
        let mut trailers = read_trailers(
            self.trailer_streams
                .as_deref(),
            self.trailers
                .as_deref(),
        );
        trailers.extend(
            self.links
                .iter()
                .flatten()
                .filter_map(|link| {
                    Some(MetaTrailer {
                        source: TrailerSource::Url(non_empty(&link.trailers)?),
                        name: non_empty(&link.provider),
                    })
                }),
        );
        trailers
    }

    /// Fetch the full meta from AIO and replace `self` with it.
    /// Catalog responses are often partial (missing `imdb_id` etc.); calling
    /// this upgrades the item to complete metadata before DB conversion.
    pub async fn resolve(&mut self, client: &RestClient) -> Result<()> {
        let response = client
            .execute(
                MetaEndpoint {
                    media_type: self
                        .media_type
                        .clone(),
                    id: self
                        .id
                        .clone(),
                    season: None,
                    episode: None,
                }
                .with_cache(std::time::Duration::from_secs(3600)),
            )
            .await?;
        // The addon does not know this id: keep the partial item as is.
        if let Some(meta) = response.meta {
            *self = meta;
        }
        Ok(())
    }

    pub fn get_name(&self) -> Option<String> {
        self.name
            .clone()
            .or_else(|| {
                self.title
                    .clone()
            })
    }

    pub fn is_error(&self) -> bool {
        let name = self
            .get_name()
            .unwrap_or_default();
        name.starts_with("[✗]") || name.starts_with("[❌]") || name.starts_with("[X]")
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppExtras {
    #[serde(default, deserialize_with = "deserialize_option_cast_members")]
    pub cast: Option<Vec<CastMember>>,
    #[serde(default, deserialize_with = "deserialize_option_cast_members")]
    pub directors: Option<Vec<CastMember>>,
    #[serde(default, deserialize_with = "deserialize_option_cast_members")]
    pub writers: Option<Vec<CastMember>>,
    pub season_posters: Option<Vec<Option<String>>>,
    pub certification: Option<String>,
    pub release_dates: Option<ReleaseDates>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseDates {
    pub results: Vec<ReleaseDateCountry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseDateCountry {
    pub iso_3166_1: String,
    pub release_dates: Vec<ReleaseDateEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseDateEntry {
    pub release_date: DateTime<Utc>,
    #[serde(rename = "type")]
    pub release_type: u8,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CastMember {
    pub name: Option<String>,
    pub character: Option<String>,
    pub photo: Option<String>,
}

//use std::time::Duration;

fn deserialize_app_extras<'de, D>(de: D) -> Result<Option<AppExtras>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<serde_json::Value>::deserialize(de)?;
    match raw {
        None => Ok(None),
        Some(v) => Ok(serde_json::from_value(v).ok()),
    }
}

/// Accepts either a JSON string or an array of strings.
/// A bare string becomes a single-element Vec; null or missing becomes None.
fn deserialize_option_string_or_array<'de, D>(
    de: D,
) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr {
        S(String),
        V(Vec<String>),
    }
    Ok(Option::<Repr>::deserialize(de)?.map(|r| match r {
        Repr::S(s) => vec![s],
        Repr::V(v) => v,
    }))
}

pub fn deserialize_option_cast_members<'de, D>(
    de: D,
) -> Result<Option<Vec<CastMember>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Item {
        S(String),
        O(CastMember),
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr {
        Single(Item),
        Array(Vec<Item>),
    }

    Ok(Option::<Repr>::deserialize(de)?.map(|r| match r {
        Repr::Single(Item::S(s)) => vec![CastMember {
            name: Some(s),
            character: None,
            photo: None,
        }],
        Repr::Single(Item::O(o)) => vec![o],
        Repr::Array(arr) => arr
            .into_iter()
            .map(|item| match item {
                Item::S(s) => CastMember {
                    name: Some(s),
                    character: None,
                    photo: None,
                },
                Item::O(o) => o,
            })
            .collect(),
    }))
}

fn deserialize_opt_duration_empty_ok<'de, D>(
    de: D,
) -> Result<Option<Duration>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(de)?;
    match opt {
        None => Ok(None),
        Some(s) => {
            let t = s.trim();
            if t.is_empty() {
                Ok(None)
            } else {
                match parse_duration_lossy(t) {
                    Ok(std_duration) => Ok(Some(
                        Duration::from_std(std_duration).map_err(D::Error::custom)?,
                    )),
                    // Some addons (e.g. fankai) put a status string like "En cours"
                    // in the runtime field instead of a duration. Don't fail the
                    // whole catalog over one unparseable runtime.
                    Err(_) => Ok(None),
                }
            }
        }
    }
}

fn parse_duration_lossy(input: &str) -> Result<std::time::Duration, String> {
    if let Ok(duration) = duration_str::parse(input) {
        return Ok(duration);
    }

    // Some AIO/Stremio catalogs emit malformed values like "31S min".
    // Normalize the known bad form and retry so one bad runtime does not
    // fail the entire page fetch.
    let normalized = input
        .replace("S min", " min")
        .replace("s min", " min")
        .replace("S mins", " mins")
        .replace("s mins", " mins");

    duration_str::parse(&normalized).map_err(|e| e.to_string())
}

impl Meta {
    pub fn is_series(&self) -> bool {
        self.media_type == MediaType::Series
    }

    pub fn get_season_numbers(&self) -> Vec<i64> {
        // dbg!(&self);
        if let Some(episodes) = self
            .videos
            .as_ref()
        {
            let mut seasons: Vec<i64> = episodes
                .iter()
                .filter_map(|e| e.season)
                .collect();
            seasons.sort_unstable();
            seasons.dedup();
            seasons
        } else {
            vec![]
        }
    }

    pub fn get_episode_by_id(&self, id: String) -> Option<&Episode> {
        if let Some(episodes) = &self.videos {
            episodes
                .into_iter()
                .find(|e| e.id == id)
        } else {
            None
        }
    }

    pub fn get_episodes(&self, season_idx: i64) -> Vec<Episode> {
        self.videos
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter(|e| {
                e.season
                    .map_or(false, |s| s == season_idx)
            })
            .collect()
    }

    pub fn get_season_poster(&self, idx: i64) -> Option<String> {
        self.app_extras
            .as_ref()
            .and_then(|extras| {
                extras
                    .season_posters
                    .as_ref()
            })
            .and_then(|posters| {
                posters
                    .get(idx as usize)
                    .cloned()
            })
            .flatten()
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Episode {
    pub id: String,
    /// The episode's own TVDB id, which Cinemeta carries per video and TMDB's
    /// season listing does not. The only episode-level id most providers can
    /// be matched on.
    ///
    /// Named against `rename_all`, which would otherwise look for `tvdbId`.
    #[serde(rename = "tvdb_id", alias = "tvdbId")]
    pub tvdb_id: Option<i64>,
    pub title: Option<String>,
    pub name: Option<String>,
    pub released: Option<DateTime<Utc>>,
    pub thumbnail: Option<String>,
    pub episode: Option<i64>,
    pub season: Option<i64>,
    pub overview: Option<String>,
    pub number: Option<i64>,
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_option_number_from_string"
    )]
    pub rating: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_duration_empty_ok")]
    pub runtime: Option<Duration>,
    pub directors: Option<Vec<String>>,
    pub writers: Option<Vec<String>>,
    pub cast: Option<Vec<CastMember>>,
    #[serde(default, deserialize_with = "deserialize_lenient_list")]
    pub trailer_streams: Option<Vec<TrailerStream>>,
}
impl Episode {
    pub fn trailers(&self) -> Vec<MetaTrailer> {
        read_trailers(
            self.trailer_streams
                .as_deref(),
            None,
        )
    }

    pub fn get_name(&self) -> Option<String> {
        self.name
            .clone()
            .or_else(|| {
                self.title
                    .clone()
            })
    }
}

/// Standard Stremio streams endpoint: `GET /stream/{type}/{id}.json`
#[derive(Debug, Clone)]
pub struct StreamEndpoint {
    pub kind: MediaType,
    pub id: String,
}

impl Endpoint for StreamEndpoint {
    type Output = StreamsResponse;

    fn path(&self) -> String {
        format!("/stream/{}/{}.json", self.kind, self.id)
    }

    fn headers(&self) -> http::HeaderMap {
        let mut map = http::HeaderMap::new();
        map.insert(
            http::header::USER_AGENT,
            http::HeaderValue::from_static("AIOStreams/1.0"),
        );
        map
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamsResponse {
    #[serde(default)]
    pub streams: Vec<Stream>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stream {
    pub info_hash: Option<String>,
    pub url: Option<String>,
    pub nzb_url: Option<String>,
    pub rar_urls: Option<Vec<String>>,
    pub seven_zip_urls: Option<Vec<String>>,
    pub tar_urls: Option<Vec<String>>,
    pub tgz_urls: Option<Vec<String>>,
    pub seeders: Option<i64>,
    pub age: Option<i64>,
    pub sources: Option<Vec<String>>,
    pub yt_id: Option<String>,
    pub external_url: Option<String>,
    pub file_idx: Option<i64>,
    #[serde(default)]
    pub proxied: bool,
    pub filename: Option<String>,
    pub folder_name: Option<String>,
    // pub size: i64,
    //pub folder_size: Option<i64>,
    pub message: Option<String>,
    #[serde(default)]
    pub library: bool,
    pub addon: Option<String>,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    pub indexer: Option<String>,
    pub duration: Option<i64>,
    pub size: Option<i64>,
    pub video_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtitles: Vec<Subtitle>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub country_whitelist: Vec<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub request_headers: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub response_headers: HashMap<String, String>,
    pub parsed_file: Option<ParsedFile>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub behavior_hints: Option<BehaviorHints>,
    pub stream_data: Option<StreamData>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BehaviorHints {
    pub filename: Option<String>,
    pub binge_group: Option<String>,
    /// Optional cache availability hint for non-AIOStreams addons.
    pub cached: Option<bool>,
    pub not_web_ready: Option<bool>,
    pub video_size: Option<i64>,
    pub video_hash: Option<String>,
    pub media_info: Option<crate::remuxdb::MediaInfo>,
    /// Stremio's `proxyHeaders`: headers a proxy should send when fetching
    /// this stream's URL, and headers to forward from its response.
    pub proxy_headers: Option<ProxyHeaders>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyHeaders {
    #[serde(default)]
    pub request: HashMap<String, String>,
    #[serde(default)]
    pub response: HashMap<String, String>,
}

/// AIOStreams extension: torrent sub-object within `streamData`.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamDataTorrent {
    pub info_hash: Option<String>,
    pub seeders: Option<i64>,
    pub file_idx: Option<i32>,
    pub private: Option<bool>,
}

/// AIOStreams extension: service sub-object within `streamData`.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamDataService {
    pub id: Option<String>,
    pub cached: Option<bool>,
}

/// AIOStreams extension: what the add-on parsed from the release name, within
/// `streamData`. Only the fields remux uses are read.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamDataParsedFile {
    /// Audio languages by English name ("English", "Latino", "Multi", ...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub languages: Vec<String>,
}

/// AIOStreams extension: rich source metadata returned when `User-Agent: AIOStreams/...` is sent.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamData {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub indexer: Option<String>,
    pub size: Option<i64>,
    pub nzb_url: Option<String>,
    pub torrent: Option<StreamDataTorrent>,
    pub addon: Option<String>,
    pub filename: Option<String>,
    pub service: Option<StreamDataService>,
    pub parsed_file: Option<StreamDataParsedFile>,
}

impl Stream {
    /// Audio languages the add-on reports for this release, as ISO 639-2/B
    /// codes, deduplicated in the order given. "Multi" / "Dual Audio" are kept
    /// as `mul` (the release has more audio than listed); other labels that are
    /// not a language ("Dubbed", ...) and unknown names are left out.
    pub fn audio_languages(&self) -> Vec<String> {
        let mut codes: Vec<String> = Vec::new();
        let names = self
            .stream_data
            .as_ref()
            .and_then(|data| {
                data.parsed_file
                    .as_ref()
            })
            .map(|parsed| {
                parsed
                    .languages
                    .as_slice()
            })
            .unwrap_or_default();
        for name in names {
            if let Some(code) = crate::remux::language_code_from_name(name) {
                if !codes
                    .iter()
                    .any(|c| c == code)
                {
                    codes.push(code.to_string());
                }
            }
        }
        codes
    }

    /// Prefer the service-specific AIOStreams status when both hints exist.
    pub fn cached_status(&self) -> Option<bool> {
        self.stream_data
            .as_ref()
            .and_then(|data| {
                data.service
                    .as_ref()
            })
            .and_then(|service| service.cached)
            .or_else(|| {
                self.behavior_hints
                    .as_ref()
                    .and_then(|hints| hints.cached)
            })
    }

    pub fn info_hash(&self) -> Option<&str> {
        self.info_hash
            .as_deref()
    }

    pub fn is_torrent(&self) -> bool {
        self.info_hash
            .is_some()
    }

    pub fn is_valid(&self) -> bool {
        if self
            .info_hash
            .is_some()
        {
            return true;
        }

        let url = match &self.url {
            Some(u) => u,
            None => return false,
        };

        if url
            .trim()
            .is_empty()
        {
            return false;
        }

        let parsed = match Url::parse(url) {
            Ok(u) => u,
            Err(_) => return false,
        };

        let path = parsed.path();

        !(path == "/" || path.is_empty())
    }

    pub fn id(&self) -> String {
        self.info_hash()
            .unwrap()
            .to_string()
    }

    pub fn get_guid(&self) -> Uuid {
        let key = if let Some(hash) = self.info_hash() {
            hash.to_string()
        } else if let Some(filename) = &self.filename {
            format!(
                "{}{}",
                filename,
                self.size
                    .unwrap_or_default()
            )
        } else {
            self.url
                .clone()
                .unwrap()
        };

        utils::get_stable_uuid(key)
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedFile {
    pub title: Option<String>,
    pub year: Option<String>,

    pub resolution: Option<String>,
    pub quality: Option<String>,
    pub encode: Option<String>,

    pub release_group: Option<String>,
    pub edition: Option<String>,

    pub remastered: Option<bool>,
    pub repack: Option<bool>,
    pub uncensored: Option<bool>,
    pub unrated: Option<bool>,
    pub upscaled: Option<bool>,

    pub container: Option<String>,
    pub extension: Option<String>,

    pub visual_tags: Vec<String>,
    pub audio_tags: Vec<String>,
    pub audio_channels: Vec<String>,

    pub languages: Vec<String>,

    #[serde(default)]
    pub season_pack: bool,
}

pub fn client(base: &str) -> Result<RestClient, url::ParseError> {
    Ok(RestClient::new(base)?
        .with_retry(crate::ExponentialBackoff::builder().build_with_max_retries(3)))
}

#[cfg(test)]
mod tests {
    #[test]
    fn unknown_ids_are_an_empty_meta_not_an_error() {
        for body in [r#"{}"#, r#"{"meta":null}"#, r#"{"meta":{}}"#] {
            let response: MetaResponse = serde_json::from_str(body).unwrap();
            assert!(
                response
                    .meta
                    .is_none(),
                "{body}"
            );
        }
        assert!(
            serde_json::from_str::<MetaResponse>(r#"{"meta":{"id":"x"}}"#).is_err()
        );
    }

    use super::{
        Endpoint, Episode, MediaType, Meta, MetaResponse, MetaTrailer, ReleaseInfo,
        Stream, SubtitlesEndpoint, TrailerSource, parse_duration_lossy,
    };
    use std::time::Duration;

    fn meta(extra: serde_json::Value) -> Meta {
        let mut body = serde_json::json!({"id": "tt1375666", "type": "movie", "name": "Inception"});
        body.as_object_mut()
            .unwrap()
            .extend(
                extra
                    .as_object()
                    .unwrap()
                    .clone(),
            );
        serde_json::from_value(body).unwrap()
    }

    fn youtube(id: &str, name: Option<&str>) -> MetaTrailer {
        MetaTrailer {
            source: TrailerSource::YouTube(id.into()),
            name: name.map(Into::into),
        }
    }

    #[test]
    fn trailer_streams_replace_the_legacy_trailers() {
        // Cinemeta sends both; stremio-core reads only `trailerStreams` then.
        let meta = meta(serde_json::json!({
            "trailers": [{"source": "old", "type": "Trailer"}],
            "trailerStreams": [
                {"title": "Inception", "ytId": "cdx31ak4KbQ"},
                {"url": "https://cdn.example/trailer.mp4", "name": "1080p"},
                {"title": "neither a ytId nor a url"}
            ]
        }));
        assert_eq!(
            meta.trailers(),
            [
                youtube("cdx31ak4KbQ", Some("Inception")),
                MetaTrailer {
                    source: TrailerSource::Url(
                        "https://cdn.example/trailer.mp4".into()
                    ),
                    name: Some("1080p".into()),
                },
            ]
        );
    }

    #[test]
    fn legacy_trailers_keep_only_trailers() {
        let meta = meta(serde_json::json!({
            "trailers": [
                {"source": "a", "type": "Trailer"},
                {"source": "b", "type": "Clip"},
                {"ytId": "c"}
            ]
        }));
        assert_eq!(meta.trailers(), [youtube("a", None), youtube("c", None)]);
    }

    #[test]
    fn trailerio_links_are_direct_trailers() {
        let meta = meta(serde_json::json!({
            "links": [
                {"name": "8.8", "category": "imdb", "url": "https://imdb.com/title/tt1375666"},
                {"trailers": "https://video.fandango.com/inception.mp4", "provider": "Rotten Tomatoes 1080p"}
            ]
        }));
        assert_eq!(
            meta.trailers(),
            [MetaTrailer {
                source: TrailerSource::Url(
                    "https://video.fandango.com/inception.mp4".into()
                ),
                name: Some("Rotten Tomatoes 1080p".into()),
            }]
        );
    }

    #[test]
    fn malformed_trailer_entries_do_not_fail_the_meta() {
        let meta = meta(serde_json::json!({
            "trailers": ["not an object", {"source": "a", "type": "Trailer"}],
            "trailerStreams": "not a list",
            "links": [42]
        }));
        assert_eq!(meta.trailers(), [youtube("a", None)]);
    }

    #[test]
    fn episodes_read_their_trailer_streams() {
        let episode: Episode = serde_json::from_value(serde_json::json!({
            "id": "tt0903747:1:1",
            "trailerStreams": [{"ytId": "abc", "title": "Pilot"}]
        }))
        .unwrap();
        assert_eq!(episode.trailers(), [youtube("abc", Some("Pilot"))]);
    }

    #[test]
    fn meta_response_accepts_an_empty_body() {
        // Cinemeta answers 200 `{}` for ids it does not know.
        for body in ["{}", r#"{"meta": null}"#] {
            let response: MetaResponse = serde_json::from_str(body)
                .unwrap_or_else(|e| panic!("{body} should deserialize: {e}"));
            assert_eq!(
                serde_json::to_value(&response).unwrap(),
                serde_json::json!({})
            );
        }
    }

    fn subtitles_path(
        filename: Option<&str>,
        video_size: Option<i64>,
        video_hash: Option<&str>,
    ) -> String {
        SubtitlesEndpoint {
            media_type: MediaType::Movie,
            imdb_id: "tt0133093".into(),
            season: None,
            episode: None,
            filename: filename.map(String::from),
            video_size,
            video_hash: video_hash.map(String::from),
        }
        .path()
    }

    #[test]
    fn subtitles_path_without_extras_has_no_extra_segment() {
        assert_eq!(
            subtitles_path(None, None, None),
            "/subtitles/movie/tt0133093.json"
        );
        assert_eq!(
            subtitles_path(Some(""), None, Some("")),
            "/subtitles/movie/tt0133093.json"
        );
    }

    #[test]
    fn subtitles_path_sends_size_and_encoded_filename() {
        assert_eq!(
            subtitles_path(Some("The Matrix (1999) 1080p&x=1.mkv"), Some(1234), None),
            "/subtitles/movie/tt0133093/videoSize=1234&filename=The%20Matrix%20%281999%29%201080p%26x%3D1.mkv.json"
        );
        assert_eq!(
            subtitles_path(None, Some(1234), None),
            "/subtitles/movie/tt0133093/videoSize=1234.json"
        );
        assert_eq!(
            subtitles_path(Some("film.mkv"), Some(1234), Some("8e245d9679d31e12")),
            "/subtitles/movie/tt0133093/videoHash=8e245d9679d31e12&videoSize=1234&filename=film.mkv.json"
        );
    }

    #[test]
    fn behavior_hints_deserializes_video_hash() {
        let hints: crate::stremio::BehaviorHints =
            serde_json::from_value(serde_json::json!({
                "videoHash": "8e245d9679d31e12",
                "videoSize": 1234
            }))
            .unwrap();
        assert_eq!(
            hints
                .video_hash
                .as_deref(),
            Some("8e245d9679d31e12")
        );
        assert_eq!(hints.video_size, Some(1234));
    }

    #[test]
    fn cached_status_uses_behavior_hint_when_service_status_is_missing() {
        for (payload, expected) in [
            (
                serde_json::json!({"behaviorHints": {"cached": true}}),
                Some(true),
            ),
            (
                serde_json::json!({"behaviorHints": {"cached": false}}),
                Some(false),
            ),
            (
                serde_json::json!({
                    "behaviorHints": {"cached": true},
                    "streamData": {"service": {"cached": false}}
                }),
                Some(false),
            ),
            (serde_json::json!({}), None),
        ] {
            let stream: Stream = serde_json::from_value(payload).unwrap();
            assert_eq!(stream.cached_status(), expected);
        }
    }

    #[test]
    fn reads_the_addon_reported_audio_languages() {
        let stream: Stream = serde_json::from_value(serde_json::json!({
            "streamData": {
                "parsedFile": {
                    "resolution": "1080p",
                    "languages": ["English", "Latino", "Multi", "Spanish", "Dual Audio"]
                }
            }
        }))
        .unwrap();
        assert_eq!(
            stream
                .stream_data
                .as_ref()
                .and_then(|d| d
                    .parsed_file
                    .as_ref())
                .map(|p| p
                    .languages
                    .len()),
            Some(5)
        );
        // Latino and Spanish are one code; Multi and Dual Audio are one
        // "more audio than listed" marker.
        assert_eq!(stream.audio_languages(), vec!["eng", "spa", "mul"]);

        let bare: Stream = serde_json::from_value(serde_json::json!({
            "streamData": {"parsedFile": {}}
        }))
        .unwrap();
        assert!(
            bare.audio_languages()
                .is_empty()
        );
        let none: Stream = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(
            none.audio_languages()
                .is_empty()
        );
    }

    #[test]
    fn parses_standard_duration_strings() {
        assert_eq!(
            parse_duration_lossy("31 min").unwrap(),
            Duration::from_secs(31 * 60)
        );
    }

    #[test]
    fn tolerates_stremio_runtime_typo() {
        assert_eq!(
            parse_duration_lossy("31S min").unwrap(),
            Duration::from_secs(31 * 60)
        );
    }

    #[test]
    fn media_type_display_known_variants() {
        assert_eq!(MediaType::Movie.to_string(), "movie");
        assert_eq!(MediaType::Series.to_string(), "series");
        assert_eq!(MediaType::Tv.to_string(), "tv");
        assert_eq!(MediaType::Channel.to_string(), "channel");
        assert_eq!(MediaType::Events.to_string(), "events");
        assert_eq!(MediaType::Album.to_string(), "album");
        assert_eq!(MediaType::Artist.to_string(), "artist");
        assert_eq!(MediaType::Track.to_string(), "track");
    }

    #[test]
    fn media_type_display_unknown_preserves_inner_value() {
        let kind =
            MediaType::Other("aiostreams::library.torbox.torrent.36825883".into());
        assert_eq!(
            kind.to_string(),
            "aiostreams::library.torbox.torrent.36825883"
        );
    }

    #[test]
    fn media_type_display_unknown_used_in_endpoint_path() {
        let kind = MediaType::Other("my_custom_type".into());
        let path = format!("/meta/{}/some_id.json", kind);
        assert_eq!(path, "/meta/my_custom_type/some_id.json");
    }

    #[test]
    fn meta_genre_and_genres_accept_bare_string() {
        let json = r#"{
            "id": "fankai:123",
            "type": "series",
            "genre": "En cours",
            "genres": "En cours"
        }"#;
        let meta: Meta = serde_json::from_str(json).unwrap();
        assert_eq!(meta.genre, Some(vec!["En cours".to_string()]));
        assert_eq!(meta.genres, Some(vec!["En cours".to_string()]));
    }

    #[test]
    fn meta_runtime_ignores_unparseable_status_string() {
        let json = r#"{
            "id": "fankai:123",
            "type": "series",
            "runtime": "En cours"
        }"#;
        let meta: Meta = serde_json::from_str(json).unwrap();
        assert_eq!(meta.runtime, None);
    }

    #[test]
    fn release_info_ended_range() {
        let ri: ReleaseInfo = serde_json::from_str(r#""2016-2025""#).unwrap();
        assert_eq!(
            ri,
            ReleaseInfo::Ended {
                start: 2016,
                end: 2025
            }
        );
        assert_eq!(ri.end_year(), Some(2025));
    }

    #[test]
    fn release_info_ongoing() {
        let ri: ReleaseInfo = serde_json::from_str(r#""2016-""#).unwrap();
        assert_eq!(ri, ReleaseInfo::Ongoing { start: 2016 });
        assert_eq!(ri.end_year(), None);
    }

    #[test]
    fn release_info_single_year_string() {
        let ri: ReleaseInfo = serde_json::from_str(r#""2016""#).unwrap();
        assert_eq!(ri, ReleaseInfo::Year(2016));
        assert_eq!(ri.end_year(), None);
    }

    #[test]
    fn release_info_live() {
        let ri: ReleaseInfo = serde_json::from_str(r#""LIVE""#).unwrap();
        assert_eq!(ri, ReleaseInfo::Live);
        let ri: ReleaseInfo = serde_json::from_str(r#"" live ""#).unwrap();
        assert_eq!(ri, ReleaseInfo::Live);
    }

    #[test]
    fn release_info_start_time() {
        let at = |s: &str| {
            serde_json::from_value::<ReleaseInfo>(serde_json::Value::String(s.into()))
                .unwrap()
        };
        let expected = ReleaseInfo::StartsAt(
            "2026-11-29T10:30:00Z"
                .parse()
                .unwrap(),
        );
        assert_eq!(at("29 Nov 2026 · 10:30 UTC"), expected);
        assert_eq!(at("29 Nov 2026 10:30"), expected);
        assert_eq!(at("2026-11-29T10:30:00Z"), expected);
        assert_eq!(at("2026-11-29T11:30:00+01:00"), expected);
        // Years and ranges stay what they were.
        assert_eq!(at("2016"), ReleaseInfo::Year(2016));
        assert_eq!(at("2016-"), ReleaseInfo::Ongoing { start: 2016 });
    }

    #[test]
    fn release_info_integer() {
        let ri: ReleaseInfo = serde_json::from_str("2016").unwrap();
        assert_eq!(ri, ReleaseInfo::Year(2016));
        assert_eq!(ri.end_year(), None);
    }

    #[test]
    fn release_info_en_dash() {
        let ri: ReleaseInfo = serde_json::from_str(r#""2016–2025""#).unwrap();
        assert_eq!(
            ri,
            ReleaseInfo::Ended {
                start: 2016,
                end: 2025
            }
        );
    }

    #[test]
    fn release_info_em_dash() {
        let ri: ReleaseInfo = serde_json::from_str(r#""2016—2025""#).unwrap();
        assert_eq!(
            ri,
            ReleaseInfo::Ended {
                start: 2016,
                end: 2025
            }
        );
    }
}

#[cfg(test)]
mod resource_tests {
    use super::*;

    /// Manifests list resources this server has never heard of (AIOMetadata
    /// advertises `watch_state` and `playback`). They must not make the whole
    /// manifest unreadable.
    #[test]
    fn a_manifest_with_unknown_resources_still_parses() {
        let manifest: Manifest = serde_json::from_value(serde_json::json!({
            "id": "aiometadata",
            "name": "AIOMetadata",
            "version": "1.0.0",
            "resources": [
                "catalog",
                "meta",
                "watch_state",
                "playback",
                {"name": "stream", "types": ["movie"]},
                {"name": "something_new", "types": ["movie"]}
            ],
            "types": ["movie", "series"]
        }))
        .unwrap();
        let kinds: Vec<_> = manifest
            .resources
            .iter()
            .map(Resource::resource_type)
            .collect();
        assert_eq!(
            kinds,
            vec![
                ResourceType::Catalog,
                ResourceType::Meta,
                ResourceType::Other("watch_state".into()),
                ResourceType::Other("playback".into()),
                ResourceType::Stream,
                ResourceType::Other("something_new".into()),
            ]
        );
    }

    #[test]
    fn release_info_start_year_extracts_year_variants() {
        use chrono::TimeZone;
        assert_eq!(ReleaseInfo::Year(2022).start_year(), Some(2022));
        assert_eq!(
            ReleaseInfo::Ongoing { start: 2021 }.start_year(),
            Some(2021)
        );
        assert_eq!(
            ReleaseInfo::Ended {
                start: 2019,
                end: 2023,
            }
            .start_year(),
            Some(2019)
        );
        let dt = chrono::Utc
            .with_ymd_and_hms(2026, 11, 29, 10, 30, 0)
            .unwrap();
        assert_eq!(ReleaseInfo::StartsAt(dt).start_year(), Some(2026));
        assert_eq!(ReleaseInfo::Live.start_year(), None);

        for raw in ["", "TBA", "N/A", "2024 (US)", "-2023", "abc-"] {
            let parsed: ReleaseInfo =
                serde_json::from_value(serde_json::json!(raw)).unwrap();
            assert_eq!(
                parsed.start_year(),
                None,
                "junk releaseInfo {raw:?} must yield None"
            );
        }
    }
}
