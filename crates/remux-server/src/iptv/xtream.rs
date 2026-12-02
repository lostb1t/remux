use std::{collections::HashMap, fmt};

use anyhow::Result;
use chrono::NaiveDateTime;
use futures::TryStreamExt;
use serde::{
    Deserialize,
    de::{Deserializer as _, SeqAccess, Visitor},
};
use tokio_util::io::{StreamReader, SyncIoBridge};
use uuid::Uuid;

use super::M3uChannel;
use crate::{db, db::ProgramKind};

/// A single live stream entry from the Xtream Codes player API.
#[derive(Debug, Deserialize)]
pub struct XtreamStream {
    pub num: Option<i64>,
    pub name: Option<String>,
    pub stream_id: Option<serde_json::Value>, // some providers send int, some string
    pub stream_icon: Option<String>,
    pub epg_channel_id: Option<String>,
    pub category_id: Option<serde_json::Value>, // int or string depending on provider
    pub category_name: Option<String>,
}

/// A category entry from the Xtream Codes `get_live_categories` endpoint.
#[derive(Debug, Deserialize)]
pub struct XtreamCategory {
    pub category_id: Option<serde_json::Value>,
    pub category_name: Option<String>,
}

/// A category from `get_{live,vod,series}_categories`: its display name and
/// the programme kind its name maps to, if any.
#[derive(Debug, Clone)]
pub struct Category {
    pub name: String,
    pub kind: Option<ProgramKind>,
}

/// Fetch categories for `action` (`get_live_categories`, `get_vod_categories`
/// or `get_series_categories`) and return a map of `category_id → Category`.
/// Returns an empty map on failure (non-fatal).
pub async fn fetch_xtream_categories(
    client: &reqwest::Client,
    server: &str,
    username: &str,
    password: &str,
    action: &str,
) -> HashMap<String, Category> {
    let base = server.trim_end_matches('/');
    let url = format!(
        "{}/player_api.php?username={}&password={}&action={}",
        base, username, password, action
    );
    let Ok(resp) = client
        .get(&url)
        .send()
        .await
    else {
        return HashMap::new();
    };
    let Ok(cats) = resp
        .json::<Vec<XtreamCategory>>()
        .await
    else {
        return HashMap::new();
    };
    categories_by_id(cats)
}

fn categories_by_id(cats: Vec<XtreamCategory>) -> HashMap<String, Category> {
    cats.into_iter()
        .filter_map(|c| {
            let id = json_value_to_string(
                c.category_id
                    .as_ref()?,
            )?;
            let name = c
                .category_name
                .filter(|n| !n.is_empty())?;
            let kind = super::parse_program_kind(&name);
            Some((id, Category { name, kind }))
        })
        .collect()
}

/// Fetch live channels from the Xtream Codes player API and return them as
/// `M3uChannel` values so the rest of the import pipeline is reused unchanged.
///
/// Uses a streaming JSON visitor so only one `XtreamStream` exists in memory at
/// a time — the full deserialized array is never materialised.
pub async fn fetch_xtream_channels(
    client: &reqwest::Client,
    server: &str,
    username: &str,
    password: &str,
    categories: &HashMap<String, Category>,
) -> Result<Vec<M3uChannel>> {
    let base = server
        .trim_end_matches('/')
        .to_owned();
    let url = format!(
        "{}/player_api.php?username={}&password={}&action=get_live_streams",
        base, username, password
    );
    let username = username.to_owned();
    let password = password.to_owned();
    let categories = categories.clone();

    let resp = client
        .get(&url)
        .send()
        .await?;
    let byte_stream = resp
        .bytes_stream()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e));
    let async_reader = StreamReader::new(byte_stream);
    let handle = tokio::runtime::Handle::current();

    tokio::task::spawn_blocking(move || -> Result<Vec<M3uChannel>> {
        let sync_reader = SyncIoBridge::new_with_handle(async_reader, handle);
        let buf_reader = std::io::BufReader::with_capacity(256 * 1024, sync_reader);
        let mut de = serde_json::Deserializer::from_reader(buf_reader);

        // Visitor: parses the outer JSON array element by element, converts each
        // XtreamStream to M3uChannel immediately, then drops the stream struct.
        struct StreamCollector {
            base: String,
            username: String,
            password: String,
            categories: HashMap<String, Category>,
        }

        impl<'de> Visitor<'de> for StreamCollector {
            type Value = Vec<M3uChannel>;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                write!(f, "an array of Xtream stream objects")
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Vec<M3uChannel>, A::Error> {
                let mut channels = Vec::new();
                while let Some(stream) = seq.next_element::<XtreamStream>()? {
                    if let Some(ch) = stream_to_channel(
                        stream,
                        &self.base,
                        &self.username,
                        &self.password,
                        &self.categories,
                    ) {
                        channels.push(ch);
                    }
                }
                Ok(channels)
            }
        }

        de.deserialize_seq(StreamCollector {
            base,
            username,
            password,
            categories,
        })
        .map_err(anyhow::Error::from)
    })
    .await?
}

fn stream_to_channel(
    s: XtreamStream,
    base: &str,
    username: &str,
    password: &str,
    categories: &HashMap<String, Category>,
) -> Option<M3uChannel> {
    let name = s
        .name
        .filter(|n| !n.is_empty())?;
    let stream_id = stream_id_to_string(&s.stream_id?)?;
    let stream_url = format!("{}/{}/{}/{}", base, username, password, stream_id);

    // Most providers send only `category_id` on a stream, so the name comes
    // from the category list when the stream itself has none.
    let category = s
        .category_id
        .as_ref()
        .and_then(json_value_to_string)
        .and_then(|id| categories.get(&id));

    let program_kind = category
        .and_then(|c| {
            c.kind
                .clone()
        })
        .or_else(|| {
            s.category_name
                .as_deref()
                .and_then(super::parse_program_kind)
        });

    let group = category_group(
        s.category_name,
        s.category_id
            .as_ref(),
        categories,
    );

    Some(M3uChannel {
        tvg_id: s
            .epg_channel_id
            .filter(|s| !s.is_empty()),
        name,
        logo: s
            .stream_icon
            .filter(|s| !s.is_empty()),
        group,
        channel_number: s.num,
        url: stream_url,
        program_kind,
        language: None,
        catchup: None,
        catchup_days: None,
        catchup_source: None,
    })
}

/// Group for an item: its own `category_name`, else the name of its
/// `category_id` in the category list.
fn category_group(
    name: Option<String>,
    id: Option<&serde_json::Value>,
    categories: &HashMap<String, Category>,
) -> Option<String> {
    name.filter(|s| !s.is_empty())
        .or_else(|| {
            id.and_then(json_value_to_string)
                .and_then(|id| categories.get(&id))
                .map(|c| {
                    c.name
                        .clone()
                })
        })
}

fn stream_id_to_string(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn json_value_to_string(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// VOD (movies)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct XtreamVodStream {
    pub name: Option<String>,
    pub stream_id: Option<serde_json::Value>,
    pub stream_icon: Option<String>,
    pub category_id: Option<serde_json::Value>,
    pub category_name: Option<String>,
    pub plot: Option<String>,
    pub releasedate: Option<String>,
    pub rating: Option<serde_json::Value>,
    pub container_extension: Option<String>,
    /// TMDB id: number or string, may be empty. Some panels name it `tmdb_id`.
    pub tmdb: Option<serde_json::Value>,
    pub tmdb_id: Option<serde_json::Value>,
    pub year: Option<serde_json::Value>,
}

/// Fetch VOD streams and convert them to `db::Media` items (kind=Movie).
pub async fn fetch_vod_streams(
    client: &reqwest::Client,
    server: &str,
    username: &str,
    password: &str,
    addon_id: Uuid,
    source_id: &str,
    categories: &HashMap<String, Category>,
) -> Result<Vec<db::Media>> {
    let base = server
        .trim_end_matches('/')
        .to_owned();
    let (user, pass) = (username.to_owned(), password.to_owned());
    let source_id = source_id.to_owned();
    let categories = categories.clone();
    fetch_list(
        client,
        server,
        username,
        password,
        "get_vod_streams",
        move |vod| {
            vod_to_media(vod, &base, &user, &pass, addon_id, &source_id, &categories)
        },
    )
    .await
}

/// Read a `player_api.php` list one entry at a time, keeping what `map`
/// returns, so the whole JSON is never held in memory.
async fn fetch_list<R, T, F>(
    client: &reqwest::Client,
    server: &str,
    username: &str,
    password: &str,
    action: &str,
    map: F,
) -> Result<Vec<T>>
where
    R: serde::de::DeserializeOwned,
    T: Send + 'static,
    F: Fn(R) -> Option<T> + Send + 'static,
{
    let url = format!(
        "{}/player_api.php?username={}&password={}&action={}",
        server.trim_end_matches('/'),
        username,
        password,
        action
    );

    let resp = client
        .get(&url)
        .send()
        .await?
        .error_for_status()?;
    let byte_stream = resp
        .bytes_stream()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e));
    let async_reader = StreamReader::new(byte_stream);
    let handle = tokio::runtime::Handle::current();

    tokio::task::spawn_blocking(move || -> Result<Vec<T>> {
        let sync_reader = SyncIoBridge::new_with_handle(async_reader, handle);
        let buf_reader = std::io::BufReader::with_capacity(256 * 1024, sync_reader);
        let mut de = serde_json::Deserializer::from_reader(buf_reader);

        struct ListCollector<R, T, F> {
            map: F,
            _item: std::marker::PhantomData<(R, T)>,
        }

        impl<'de, R, T, F> Visitor<'de> for ListCollector<R, T, F>
        where
            R: serde::de::DeserializeOwned,
            F: Fn(R) -> Option<T>,
        {
            type Value = Vec<T>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                write!(f, "an array of Xtream objects")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Vec<T>, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<R>()? {
                    items.extend((self.map)(item));
                }
                Ok(items)
            }
        }

        de.deserialize_seq(ListCollector {
            map,
            _item: std::marker::PhantomData,
        })
        .map_err(anyhow::Error::from)
    })
    .await?
}

fn vod_to_media(
    v: XtreamVodStream,
    base: &str,
    username: &str,
    password: &str,
    addon_id: Uuid,
    source_id: &str,
    categories: &HashMap<String, Category>,
) -> Option<db::Media> {
    let (stream_id, stream_url) = vod_stream_url(&v, base, username, password)?;
    let name = v
        .name
        .filter(|n| !n.is_empty())?;

    let released_at = v
        .releasedate
        .as_deref()
        .and_then(parse_year_or_date);
    let rating_audience = v
        .rating
        .as_ref()
        .and_then(parse_rating);

    let media_id = Uuid::new_v5(&addon_id, format!("vod:{}", stream_id).as_bytes());
    let mut media = db::Media {
        id: media_id,
        title: name,
        kind: db::MediaKind::TvChannel,
        description: v
            .plot
            .and_then(|s| db::NonEmptyString::try_new(s).ok()),
        released_at,
        rating_audience,
        external_ids: db::ExternalIds {
            iptv_source_id: Some(source_id.to_owned()),
            iptv_group: category_group(
                v.category_name,
                v.category_id
                    .as_ref(),
                categories,
            ),
            ..Default::default()
        },
        stream_info: Some(crate::stream::StreamInfo {
            descriptor: crate::stream::StreamDescriptor::http(stream_url),
            ..Default::default()
        }),
        program_kind: Some(db::ProgramKind::Movie),
        ..Default::default()
    };
    if let Some(url) = v
        .stream_icon
        .filter(|s| !s.is_empty())
    {
        media.set_image(db::ImageKind::Primary, url);
    }
    Some(media)
}

/// A VOD's stream id and the URL it plays from.
fn vod_stream_url(
    v: &XtreamVodStream,
    base: &str,
    username: &str,
    password: &str,
) -> Option<(String, String)> {
    let stream_id = stream_id_to_string(
        v.stream_id
            .as_ref()?,
    )?;
    let ext = v
        .container_extension
        .as_deref()
        .unwrap_or("mp4");
    // Xtream serves VOD under `/movie/`; the bare path is the live one.
    let url = format!("{base}/movie/{username}/{password}/{stream_id}.{ext}");
    Some((stream_id, url))
}

// ---------------------------------------------------------------------------
// VOD as stream versions of library movies
// ---------------------------------------------------------------------------

/// A VOD movie, reduced to what matching it to a library movie needs.
#[derive(Debug, Clone, PartialEq)]
pub struct VodEntry {
    /// The provider's name for it, shown as the version's name.
    pub name: String,
    pub url: String,
    pub tmdb: Option<i64>,
    pub year: Option<i32>,
}

/// The title key for matching: torznab's normalizer, so "Spider-Man: No Way
/// Home" and "Spider Man No Way Home" compare equal. `None` when nothing is
/// left (e.g. a title in a non-Latin script), so such titles never collide.
pub fn title_key(title: &str) -> Option<String> {
    Some(crate::addons::torznab::normalize_for_match(title)).filter(|k| !k.is_empty())
}

/// Split a trailing "(2021)" off a provider name.
pub fn split_title_year(name: &str) -> (&str, Option<i32>) {
    let trimmed = name.trim_end();
    if let Some(rest) = trimmed.strip_suffix(')')
        && let Some((title, year)) = rest.rsplit_once('(')
        && year.len() == 4
        && let Ok(year) = year.parse::<i32>()
    {
        return (title.trim_end(), Some(year));
    }
    (trimmed, None)
}

fn json_i64(v: &serde_json::Value) -> Option<i64> {
    json_value_to_string(v).and_then(|s| {
        s.trim()
            .parse()
            .ok()
    })
}

/// A TMDB id from the `tmdb` or `tmdb_id` field; empty, zero or junk is none.
fn tmdb_field(
    tmdb: Option<&serde_json::Value>,
    tmdb_id: Option<&serde_json::Value>,
) -> Option<i64> {
    tmdb.or(tmdb_id)
        .and_then(json_i64)
        .filter(|&id| id > 0)
}

fn vod_to_entry(
    v: XtreamVodStream,
    base: &str,
    username: &str,
    password: &str,
) -> Option<VodEntry> {
    let name = v
        .name
        .clone()
        .filter(|n| !n.is_empty())?;
    let (_, url) = vod_stream_url(&v, base, username, password)?;
    let year = v
        .year
        .as_ref()
        .and_then(json_i64)
        .and_then(|y| i32::try_from(y).ok())
        .or_else(|| {
            v.releasedate
                .as_deref()
                .and_then(parse_year_or_date)
                .map(|d| chrono::Datelike::year(&d))
        })
        .or_else(|| split_title_year(&name).1);
    Some(VodEntry {
        tmdb: tmdb_field(
            v.tmdb
                .as_ref(),
            v.tmdb_id
                .as_ref(),
        ),
        name,
        url,
        year,
    })
}

/// Fetch the provider's VOD list for matching library movies to it.
pub async fn fetch_vod_entries(
    client: &reqwest::Client,
    server: &str,
    username: &str,
    password: &str,
) -> Result<Vec<VodEntry>> {
    let base = server
        .trim_end_matches('/')
        .to_owned();
    let (user, pass) = (username.to_owned(), password.to_owned());
    fetch_list(
        client,
        server,
        username,
        password,
        "get_vod_streams",
        move |vod| vod_to_entry(vod, &base, &user, &pass),
    )
    .await
}

// ---------------------------------------------------------------------------
// Series
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct XtreamSeriesItem {
    pub name: Option<String>,
    pub series_id: Option<serde_json::Value>,
    pub cover: Option<String>,
    pub category_id: Option<serde_json::Value>,
    pub category_name: Option<String>,
    pub plot: Option<String>,
    pub releasedate: Option<String>,
    pub rating: Option<serde_json::Value>,
}

/// Fetch the series list and convert to `db::Media` items (kind=Series).
/// Episodes are not fetched here — that requires a per-series API call.
pub async fn fetch_series_list(
    client: &reqwest::Client,
    server: &str,
    username: &str,
    password: &str,
    addon_id: Uuid,
    source_id: &str,
    categories: &HashMap<String, Category>,
) -> Result<Vec<db::Media>> {
    let base = server
        .trim_end_matches('/')
        .to_owned();
    let url = format!(
        "{}/player_api.php?username={}&password={}&action=get_series",
        base, username, password
    );
    let source_id = source_id.to_owned();
    let categories = categories.clone();

    let resp = client
        .get(&url)
        .send()
        .await?;
    let byte_stream = resp
        .bytes_stream()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e));
    let async_reader = StreamReader::new(byte_stream);
    let handle = tokio::runtime::Handle::current();

    tokio::task::spawn_blocking(move || -> Result<Vec<db::Media>> {
        let sync_reader = SyncIoBridge::new_with_handle(async_reader, handle);
        let buf_reader = std::io::BufReader::with_capacity(256 * 1024, sync_reader);
        let mut de = serde_json::Deserializer::from_reader(buf_reader);

        struct SeriesCollector {
            addon_id: Uuid,
            source_id: String,
            categories: HashMap<String, Category>,
        }

        impl<'de> Visitor<'de> for SeriesCollector {
            type Value = Vec<db::Media>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                write!(f, "an array of Xtream series objects")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Vec<db::Media>, A::Error> {
                let mut items = Vec::new();
                while let Some(s) = seq.next_element::<XtreamSeriesItem>()? {
                    if let Some(m) = series_to_media(
                        s,
                        self.addon_id,
                        &self.source_id,
                        &self.categories,
                    ) {
                        items.push(m);
                    }
                }
                Ok(items)
            }
        }

        de.deserialize_seq(SeriesCollector {
            addon_id,
            source_id,
            categories,
        })
        .map_err(anyhow::Error::from)
    })
    .await?
}

fn series_to_media(
    s: XtreamSeriesItem,
    addon_id: Uuid,
    source_id: &str,
    categories: &HashMap<String, Category>,
) -> Option<db::Media> {
    let name = s
        .name
        .filter(|n| !n.is_empty())?;
    let series_id = stream_id_to_string(&s.series_id?)?;

    let released_at = s
        .releasedate
        .as_deref()
        .and_then(parse_year_or_date);
    let rating_audience = s
        .rating
        .as_ref()
        .and_then(parse_rating);

    let media_id = Uuid::new_v5(&addon_id, format!("series:{}", series_id).as_bytes());
    let mut media = db::Media {
        id: media_id,
        title: name,
        kind: db::MediaKind::TvChannel,
        description: s
            .plot
            .and_then(|s| db::NonEmptyString::try_new(s).ok()),
        released_at,
        rating_audience,
        external_ids: db::ExternalIds {
            iptv_source_id: Some(source_id.to_owned()),
            iptv_group: category_group(
                s.category_name,
                s.category_id
                    .as_ref(),
                categories,
            ),
            ..Default::default()
        },
        program_kind: Some(db::ProgramKind::Series),
        ..Default::default()
    };
    if let Some(url) = s
        .cover
        .filter(|s| !s.is_empty())
    {
        media.set_image(db::ImageKind::Primary, url);
    }
    Some(media)
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn parse_year_or_date(s: &str) -> Option<NaiveDateTime> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    // Try full date first, then year-only
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .or_else(|_| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d %H:%M:%S"))
        .map(|d| {
            d.and_hms_opt(0, 0, 0)
                .unwrap()
        })
        .or_else(|_| {
            s.get(..4)
                .and_then(|y| {
                    y.parse::<i32>()
                        .ok()
                })
                .and_then(|y| chrono::NaiveDate::from_ymd_opt(y, 1, 1))
                .map(|d| {
                    d.and_hms_opt(0, 0, 0)
                        .unwrap()
                })
                .ok_or(())
        })
        .ok()
}

fn parse_rating(v: &serde_json::Value) -> Option<f64> {
    match v {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s
            .split('/')
            .next()?
            .trim()
            .parse()
            .ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn categories() -> HashMap<String, Category> {
        categories_by_id(
            serde_json::from_str(
                r#"[
                    {"category_id": "7", "category_name": "Sports HD"},
                    {"category_id": 12, "category_name": "Kids"},
                    {"category_id": "13", "category_name": ""},
                    {"category_name": "No id"}
                ]"#,
            )
            .unwrap(),
        )
    }

    fn stream(json: &str) -> M3uChannel {
        stream_to_channel(
            serde_json::from_str(json).unwrap(),
            "http://host",
            "user",
            "pass",
            &categories(),
        )
        .unwrap()
    }

    #[test]
    fn categories_by_id_keeps_named_categories() {
        let categories = categories();
        assert_eq!(categories.len(), 2);
        assert_eq!(categories["7"].name, "Sports HD");
        assert_eq!(categories["12"].name, "Kids");
    }

    #[test]
    fn stream_without_category_name_takes_group_from_category_list() {
        let channel = stream(r#"{"name": "Ch 1", "stream_id": 1, "category_id": "7"}"#);
        assert_eq!(
            channel
                .group
                .as_deref(),
            Some("Sports HD")
        );
        assert_eq!(channel.program_kind, Some(ProgramKind::Sports));

        // Numeric category ids match the same entry.
        let channel = stream(r#"{"name": "Ch 2", "stream_id": 2, "category_id": 12}"#);
        assert_eq!(
            channel
                .group
                .as_deref(),
            Some("Kids")
        );
        assert_eq!(channel.program_kind, Some(ProgramKind::Kids));
    }

    #[test]
    fn stream_category_name_wins_over_category_list() {
        let channel = stream(
            r#"{"name": "Ch 1", "stream_id": 1, "category_id": "7", "category_name": "Own group"}"#,
        );
        assert_eq!(
            channel
                .group
                .as_deref(),
            Some("Own group")
        );
    }

    #[test]
    fn vod_without_category_name_takes_group_from_category_list() {
        let vod = |json: &str| {
            vod_to_media(
                serde_json::from_str(json).unwrap(),
                "http://host",
                "user",
                "pass",
                Uuid::nil(),
                "src",
                &categories(),
            )
            .unwrap()
            .external_ids
            .iptv_group
        };
        assert_eq!(
            vod(r#"{"name": "M", "stream_id": 1, "category_id": "7"}"#).as_deref(),
            Some("Sports HD")
        );
        assert_eq!(
            vod(r#"{"name": "M", "stream_id": 1, "category_id": 12}"#).as_deref(),
            Some("Kids")
        );
        assert_eq!(
            vod(r#"{"name": "M", "stream_id": 1, "category_id": "7", "category_name": "Own"}"#)
                .as_deref(),
            Some("Own")
        );
        assert_eq!(
            vod(r#"{"name": "M", "stream_id": 1, "category_id": "99"}"#),
            None
        );
    }

    #[test]
    fn series_without_category_name_takes_group_from_category_list() {
        let series = |json: &str| {
            series_to_media(
                serde_json::from_str(json).unwrap(),
                Uuid::nil(),
                "src",
                &categories(),
            )
            .unwrap()
            .external_ids
            .iptv_group
        };
        assert_eq!(
            series(r#"{"name": "S", "series_id": 1, "category_id": "7"}"#).as_deref(),
            Some("Sports HD")
        );
        assert_eq!(
            series(r#"{"name": "S", "series_id": 1, "category_id": 12}"#).as_deref(),
            Some("Kids")
        );
        assert_eq!(
            series(r#"{"name": "S", "series_id": 1, "category_id": "7", "category_name": "Own"}"#)
                .as_deref(),
            Some("Own")
        );
        assert_eq!(series(r#"{"name": "S", "series_id": 1}"#), None);
    }

    #[test]
    fn stream_with_unknown_category_has_no_group() {
        let channel =
            stream(r#"{"name": "Ch 1", "stream_id": 1, "category_id": "99"}"#);
        assert_eq!(channel.group, None);

        let channel = stream(r#"{"name": "Ch 2", "stream_id": 2}"#);
        assert_eq!(channel.group, None);
    }

    #[test]
    fn a_vod_entry_reads_the_tmdb_id_and_year_the_provider_sends() {
        let vod = |v: serde_json::Value| {
            vod_to_entry(serde_json::from_value(v).unwrap(), "http://p", "u", "p")
        };
        let e = vod(serde_json::json!({
            "name": "Heat (1995)", "stream_id": 7, "tmdb": "949",
            "container_extension": "mkv",
        }))
        .unwrap();
        assert_eq!(e.url, "http://p/movie/u/p/7.mkv");
        assert_eq!((e.tmdb, e.year), (Some(949), Some(1995)));

        let e = vod(serde_json::json!({
            "name": "Heat", "stream_id": "8", "tmdb": "", "tmdb_id": 0,
            "releasedate": "1995-12-15",
        }))
        .unwrap();
        assert_eq!(e.url, "http://p/movie/u/p/8.mp4");
        assert_eq!((e.tmdb, e.year), (None, Some(1995)));
    }
}
