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
use crate::{common::HttpUrl, db, db::ProgramKind};

/// A picture from an Xtream panel (`stream_icon`, `cover`), kept only when it
/// is an http(s) address. Some panels send `"["` or `[""]` instead, or wrap
/// the address in a JSON array (`["https://…"]`); stored as is, those become a
/// Primary image whose every request fails.
fn panel_picture(raw: &str) -> Option<HttpUrl> {
    let raw = raw.trim();
    let address = if raw.starts_with('[') {
        serde_json::from_str::<Vec<String>>(raw)
            .ok()?
            .into_iter()
            .find(|s| {
                !s.trim()
                    .is_empty()
            })?
    } else {
        raw.to_string()
    };
    HttpUrl::try_new(address).ok()
}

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

/// A category from `get_{live,vod,series}_categories`: its display name, the
/// programme kind its name maps to, if any, and its position in the list.
#[derive(Debug, Clone)]
pub struct Category {
    pub name: String,
    pub kind: Option<ProgramKind>,
    pub rank: usize,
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

/// The account's `user_info.max_connections` from `player_api.php`, the
/// number of streams the provider lets it play at once. `None` when the
/// provider does not say (or says 0) or the request fails.
pub async fn fetch_max_connections(
    client: &reqwest::Client,
    server: &str,
    username: &str,
    password: &str,
) -> Option<usize> {
    let base = server.trim_end_matches('/');
    let url = format!(
        "{base}/player_api.php?username={}&password={}",
        urlencoding::encode(username),
        urlencoding::encode(password)
    );
    let info: serde_json::Value = client
        .get(&url)
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    max_connections(&info)
}

fn max_connections(info: &serde_json::Value) -> Option<usize> {
    json_value_to_string(&info["user_info"]["max_connections"])?
        .trim()
        .parse()
        .ok()
        .filter(|max| *max > 0)
}

fn categories_by_id(cats: Vec<XtreamCategory>) -> HashMap<String, Category> {
    cats.into_iter()
        .enumerate()
        .filter_map(|(rank, c)| {
            let id = json_value_to_string(
                c.category_id
                    .as_ref()?,
            )?;
            let name = c
                .category_name
                .filter(|n| !n.is_empty())?;
            let kind = super::parse_program_kind(&name);
            Some((id, Category { name, kind, rank }))
        })
        .collect()
}

/// Fetch live channels from the Xtream Codes player API and return them as
/// `M3uChannel` values so the rest of the import pipeline is reused unchanged.
///
/// Uses a streaming JSON visitor so only one `XtreamStream` exists in memory at
/// a time — the full deserialized array is never materialised.
///
/// Channels come back in `get_live_streams` order, or with `by_category` in
/// the provider's order: by the position of their category in `categories`
/// (channels in no listed category last), then by `num` (unnumbered last).
pub async fn fetch_xtream_channels(
    client: &reqwest::Client,
    server: &str,
    username: &str,
    password: &str,
    categories: &HashMap<String, Category>,
    by_category: bool,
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
        .await?
        .error_for_status()?;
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
            type Value = Vec<(Option<usize>, M3uChannel)>;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                write!(f, "an array of Xtream stream objects")
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut channels = Vec::new();
                while let Some(stream) = seq.next_element::<XtreamStream>()? {
                    let rank = stream
                        .category_id
                        .as_ref()
                        .and_then(json_value_to_string)
                        .and_then(|id| {
                            self.categories
                                .get(&id)
                        })
                        .map(|c| c.rank);
                    if let Some(ch) = stream_to_channel(
                        stream,
                        &self.base,
                        &self.username,
                        &self.password,
                        &self.categories,
                    ) {
                        channels.push((rank, ch));
                    }
                }
                Ok(channels)
            }
        }

        let mut channels = de.deserialize_seq(StreamCollector {
            base,
            username,
            password,
            categories,
        })?;
        if by_category {
            // Stable, so ties keep the provider's listing order.
            channels.sort_by_key(|(rank, ch)| {
                (
                    rank.is_none(),
                    *rank,
                    ch.channel_number
                        .is_none(),
                    ch.channel_number,
                )
            });
        }
        Ok(channels
            .into_iter()
            .map(|(_, ch)| ch)
            .collect())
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
            .as_deref()
            .and_then(panel_picture),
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
    /// Unix time the panel added it.
    pub added: Option<serde_json::Value>,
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
        .as_deref()
        .and_then(panel_picture)
    {
        media.set_image(db::ImageKind::Primary, url.into_inner());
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
    /// Unix time the panel added it, used to keep the newest of near-identical copies.
    pub added: Option<i64>,
    /// The provider's stream id, for `get_vod_info`.
    pub vod_id: String,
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
    let (vod_id, url) = vod_stream_url(&v, base, username, password)?;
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
        added: v
            .added
            .as_ref()
            .and_then(json_i64),
        name,
        url,
        year,
        vod_id,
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

#[derive(Debug, Deserialize)]
struct XtreamVodInfo {
    /// An object; panels without details for the movie send `[]`.
    #[serde(default)]
    info: serde_json::Value,
}

/// The TMDB id a VOD's details (`get_vod_info`) carry, for list entries
/// without one.
pub async fn fetch_vod_tmdb(
    client: &reqwest::Client,
    server: &str,
    username: &str,
    password: &str,
    vod_id: &str,
) -> Result<Option<i64>> {
    let base = server.trim_end_matches('/');
    let details = client
        .get(format!(
            "{base}/player_api.php?username={username}&password={password}&action=get_vod_info&vod_id={vod_id}"
        ))
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await?
        .error_for_status()?
        .json::<XtreamVodInfo>()
        .await?;
    Ok(vod_info_tmdb(&details))
}

/// Either field may be present but empty, so each is tried on its own.
fn vod_info_tmdb(details: &XtreamVodInfo) -> Option<i64> {
    ["tmdb_id", "tmdb"]
        .into_iter()
        .find_map(|field| {
            tmdb_field(
                details
                    .info
                    .get(field),
                None,
            )
        })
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
    pub tmdb: Option<serde_json::Value>,
    pub tmdb_id: Option<serde_json::Value>,
    pub year: Option<serde_json::Value>,
    pub release_date: Option<String>,
    /// The same date. Its own field, not an alias: some panels send both, and
    /// serde rejects the list when two names fill one field.
    #[serde(rename = "releaseDate")]
    pub release_date_camel: Option<String>,
    /// Unix time of the panel's last change to the series or its episodes.
    pub last_modified: Option<serde_json::Value>,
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
        .await?
        .error_for_status()?;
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
        .as_deref()
        .and_then(panel_picture)
    {
        media.set_image(db::ImageKind::Primary, url.into_inner());
    }
    Some(media)
}

// ---------------------------------------------------------------------------
// Series episodes as stream versions of library episodes
// ---------------------------------------------------------------------------

/// A series in the provider's list, reduced to what matching it to a library
/// series needs. Its episodes come from a separate `get_series_info` call.
#[derive(Debug, Clone, PartialEq)]
pub struct SeriesEntry {
    pub series_id: String,
    pub name: String,
    pub tmdb: Option<i64>,
    pub year: Option<i32>,
    /// Changes when the panel edits the series or its episodes, so unchanged
    /// series are not asked for their episodes again.
    pub last_modified: Option<String>,
}

fn series_to_entry(s: XtreamSeriesItem) -> Option<SeriesEntry> {
    let name = s
        .name
        .filter(|n| !n.is_empty())?;
    let series_id = stream_id_to_string(&s.series_id?)?;
    let year = s
        .year
        .as_ref()
        .and_then(json_i64)
        .and_then(|y| i32::try_from(y).ok())
        .or_else(|| {
            [&s.release_date, &s.release_date_camel, &s.releasedate]
                .into_iter()
                .flatten()
                .find(|d| !d.is_empty())
                .map(String::as_str)
                .and_then(parse_year_or_date)
                .map(|d| chrono::Datelike::year(&d))
        })
        .or_else(|| split_title_year(&name).1);
    Some(SeriesEntry {
        series_id,
        tmdb: tmdb_field(
            s.tmdb
                .as_ref(),
            s.tmdb_id
                .as_ref(),
        ),
        name,
        year,
        last_modified: s
            .last_modified
            .as_ref()
            .and_then(json_value_to_string),
    })
}

/// Fetch the provider's series list for matching library series to it.
pub async fn fetch_series_entries(
    client: &reqwest::Client,
    server: &str,
    username: &str,
    password: &str,
) -> Result<Vec<SeriesEntry>> {
    fetch_list(
        client,
        server,
        username,
        password,
        "get_series",
        series_to_entry,
    )
    .await
}

/// One episode of a provider series.
#[derive(Debug, Clone, PartialEq)]
pub struct EpisodeEntry {
    pub season: i64,
    pub episode: i64,
    /// The provider's title for it, shown as the version's name.
    pub name: String,
    pub url: String,
    /// Unix time the panel added it.
    pub added: Option<i64>,
    /// Frame width from the panel's own media info, when it sends one.
    pub width: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct XtreamSeriesInfo {
    /// Usually an object of season number to episodes; some panels send an
    /// array of seasons, and an empty series may be `[]`.
    #[serde(default)]
    episodes: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct XtreamEpisode {
    id: Option<serde_json::Value>,
    episode_num: Option<serde_json::Value>,
    season: Option<serde_json::Value>,
    title: Option<String>,
    container_extension: Option<String>,
    added: Option<serde_json::Value>,
    /// The panel's media info: `{"video": {"width": 1920, ...}, ...}`, or
    /// `[]` when it has none.
    #[serde(default)]
    info: serde_json::Value,
}

fn series_info_to_episodes(
    info: XtreamSeriesInfo,
    base: &str,
    username: &str,
    password: &str,
) -> Vec<EpisodeEntry> {
    // (season from the grouping key, episode JSON)
    let mut raw: Vec<(Option<i64>, serde_json::Value)> = Vec::new();
    let mut push_season = |season: Option<i64>, v: serde_json::Value| match v {
        serde_json::Value::Array(eps) => raw.extend(
            eps.into_iter()
                .map(|e| (season, e)),
        ),
        ep @ serde_json::Value::Object(_) => raw.push((season, ep)),
        _ => {}
    };
    match info.episodes {
        serde_json::Value::Object(seasons) => {
            for (key, v) in seasons {
                push_season(
                    key.trim()
                        .parse()
                        .ok(),
                    v,
                );
            }
        }
        serde_json::Value::Array(seasons) => {
            for v in seasons {
                push_season(None, v);
            }
        }
        _ => {}
    }

    raw.into_iter()
        .filter_map(|(key_season, v)| {
            let ep = serde_json::from_value::<XtreamEpisode>(v).ok()?;
            let id = ep
                .id
                .as_ref()
                .and_then(stream_id_to_string)?;
            let season = ep
                .season
                .as_ref()
                .and_then(json_i64)
                .or(key_season)?;
            let episode = ep
                .episode_num
                .as_ref()
                .and_then(json_i64)?;
            let ext = ep
                .container_extension
                .as_deref()
                .filter(|e| !e.is_empty())
                .unwrap_or("mp4");
            // Xtream serves series episodes under `/series/`.
            let url = format!("{base}/series/{username}/{password}/{id}.{ext}");
            let name = ep
                .title
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| format!("S{season:02}E{episode:02}"));
            let width = ep
                .info
                .pointer("/video/width")
                .and_then(json_i64)
                .filter(|&w| w > 0);
            Some(EpisodeEntry {
                season,
                episode,
                name,
                url,
                added: ep
                    .added
                    .as_ref()
                    .and_then(json_i64),
                width,
            })
        })
        .collect()
}

/// Fetch one series' episodes (`get_series_info`).
pub async fn fetch_series_episodes(
    client: &reqwest::Client,
    server: &str,
    username: &str,
    password: &str,
    series_id: &str,
) -> Result<Vec<EpisodeEntry>> {
    let base = server.trim_end_matches('/');
    let info = client
        .get(format!(
            "{base}/player_api.php?username={username}&password={password}&action=get_series_info&series_id={series_id}"
        ))
        .send()
        .await?
        .error_for_status()?
        .json::<XtreamSeriesInfo>()
        .await?;
    Ok(series_info_to_episodes(info, base, username, password))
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

    // Providers send the limit as a string or a number; 0 or none is no limit.
    #[test]
    fn max_connections_reads_the_account_limit() {
        let read = |body: &str| max_connections(&serde_json::from_str(body).unwrap());
        assert_eq!(read(r#"{"user_info": {"max_connections": "3"}}"#), Some(3));
        assert_eq!(read(r#"{"user_info": {"max_connections": 5}}"#), Some(5));
        assert_eq!(read(r#"{"user_info": {"max_connections": "0"}}"#), None);
        assert_eq!(read(r#"{"user_info": {}}"#), None);
        assert_eq!(read(r#"{"user_info": {"auth": 0}}"#), None);
    }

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
    fn a_channel_keeps_only_a_web_address_as_its_logo() {
        let logo = |icon: &str| {
            stream(&format!(
                r#"{{"name": "Ch 1", "stream_id": 1, "stream_icon": {}}}"#,
                serde_json::to_string(icon).unwrap()
            ))
            .logo
        };
        assert_eq!(logo("["), None);
        assert_eq!(logo(r#"[""]"#), None);
        assert_eq!(logo("http://"), None);
        assert_eq!(
            logo(r#"["https://logos.example/1.png"]"#).map(|u| u.into_inner()),
            Some("https://logos.example/1.png".to_string())
        );
        assert_eq!(
            logo("https://logos.example/2.png").map(|u| u.into_inner()),
            Some("https://logos.example/2.png".to_string())
        );
    }

    #[test]
    fn a_panel_picture_is_unwrapped_from_its_brackets() {
        let picture = |raw: &str| panel_picture(raw).map(|u| u.into_inner());
        assert_eq!(
            picture(" https://logos.example/1.png "),
            Some("https://logos.example/1.png".into())
        );
        assert_eq!(
            picture(r#"["", " https://logos.example/2.png "]"#),
            Some("https://logos.example/2.png".into())
        );
        for junk in [
            "[",
            r#"[""]"#,
            "[]",
            "",
            "null",
            r#"["http://"]"#,
            "logo.png",
        ] {
            assert_eq!(picture(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn categories_by_id_keeps_named_categories() {
        let categories = categories();
        assert_eq!(categories.len(), 2);
        assert_eq!(categories["7"].name, "Sports HD");
        assert_eq!(categories["12"].name, "Kids");
        assert_eq!((categories["7"].rank, categories["12"].rank), (0, 1));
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
        assert_eq!(e.vod_id, "8");
    }

    #[test]
    fn vod_details_give_the_tmdb_id_the_list_left_out() {
        let tmdb =
            |v: serde_json::Value| vod_info_tmdb(&serde_json::from_value(v).unwrap());
        assert_eq!(
            tmdb(serde_json::json!({"info": {"tmdb_id": "949"}, "movie_data": {}})),
            Some(949)
        );
        assert_eq!(
            tmdb(serde_json::json!({"info": {"tmdb": "", "tmdb_id": 949}})),
            Some(949)
        );
        assert_eq!(
            tmdb(serde_json::json!({"info": {"tmdb_id": "", "tmdb": "949"}})),
            Some(949)
        );
        assert_eq!(tmdb(serde_json::json!({"info": {"tmdb_id": "0"}})), None);
        assert_eq!(tmdb(serde_json::json!({"info": []})), None);
        assert_eq!(tmdb(serde_json::json!({})), None);
    }

    #[test]
    fn a_series_entry_reads_the_tmdb_id_year_and_change_time() {
        let entry =
            |v: serde_json::Value| series_to_entry(serde_json::from_value(v).unwrap());
        let e = entry(serde_json::json!({
            "name": "The Office (2005)", "series_id": 12, "tmdb": "2316",
            "last_modified": "1700000000",
        }))
        .unwrap();
        assert_eq!(e.series_id, "12");
        assert_eq!((e.tmdb, e.year), (Some(2316), Some(2005)));
        assert_eq!(
            e.last_modified
                .as_deref(),
            Some("1700000000")
        );

        let e = entry(serde_json::json!({
            "name": "The Office", "series_id": "13", "tmdb": "", "releaseDate": "",
            "releasedate": "2001-07-09",
        }))
        .unwrap();
        assert_eq!((e.tmdb, e.year, e.last_modified), (None, Some(2001), None));
    }

    #[test]
    fn the_added_time_and_the_panel_width_are_kept() {
        let vod = vod_to_entry(
            serde_json::from_value(serde_json::json!({
                "name": "Coco (Lat)", "stream_id": 7, "added": "1700000000",
            }))
            .unwrap(),
            "http://p",
            "u",
            "p",
        )
        .unwrap();
        assert_eq!(vod.added, Some(1_700_000_000));

        let info: XtreamSeriesInfo = serde_json::from_value(serde_json::json!({
            "episodes": { "1": [
                { "id": 1, "episode_num": 1, "added": 1700000001,
                  "info": { "video": { "width": "1920", "height": 1080 } } },
                { "id": 2, "episode_num": 2, "info": [] },
            ] }
        }))
        .unwrap();
        let mut eps = series_info_to_episodes(info, "http://p", "u", "p");
        eps.sort_by_key(|e| e.episode);
        let got: Vec<_> = eps
            .iter()
            .map(|e| (e.added, e.width))
            .collect();
        assert_eq!(got, [(Some(1_700_000_001), Some(1920)), (None, None)]);
    }

    /// Panels name the release date in up to three ways, some in two at once.
    #[test]
    fn a_series_reads_its_release_date_under_any_name() {
        for dates in [
            r#""releaseDate": "2024-05-01", "release_date": "2024-05-01""#,
            r#""releaseDate": "2024-05-01", "release_date": """#,
            r#""releaseDate": "2024-05-01""#,
            r#""release_date": "2024-05-01""#,
            r#""releasedate": "2024-05-01""#,
        ] {
            let list: Vec<XtreamSeriesItem> = serde_json::from_str(&format!(
                r#"[{{"name": "Show", "series_id": 7, {dates}}}]"#
            ))
            .unwrap();
            let years: Vec<_> = list
                .into_iter()
                .filter_map(series_to_entry)
                .map(|e| e.year)
                .collect();
            assert_eq!(years, [Some(2024)], "{dates}");
        }
    }

    #[test]
    fn series_episodes_are_read_by_season_and_episode_number() {
        let info: XtreamSeriesInfo = serde_json::from_value(serde_json::json!({
            "episodes": {
                "1": [
                    { "id": "101", "episode_num": 1, "season": 1, "title": "Pilot", "container_extension": "mkv" },
                    { "id": 102, "episode_num": "2", "title": "" },
                    { "episode_num": 3, "title": "no id" },
                ],
                "2": [{ "id": "201", "episode_num": 1 }],
            }
        }))
        .unwrap();
        let mut eps = series_info_to_episodes(info, "http://p", "u", "p");
        eps.sort_by_key(|e| (e.season, e.episode));
        let got: Vec<_> = eps
            .iter()
            .map(|e| {
                (
                    e.season,
                    e.episode,
                    e.name
                        .as_str(),
                    e.url
                        .as_str(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (1, 1, "Pilot", "http://p/series/u/p/101.mkv"),
                (1, 2, "S01E02", "http://p/series/u/p/102.mp4"),
                (2, 1, "S02E01", "http://p/series/u/p/201.mp4"),
            ]
        );
        // An array of seasons, and an empty series.
        let info: XtreamSeriesInfo = serde_json::from_value(serde_json::json!({
            "episodes": [[{ "id": 5, "season": 3, "episode_num": 4 }]]
        }))
        .unwrap();
        assert_eq!(
            series_info_to_episodes(info, "http://p", "u", "p")[0].season,
            3
        );
        let info: XtreamSeriesInfo =
            serde_json::from_value(serde_json::json!({ "episodes": [] })).unwrap();
        assert!(series_info_to_episodes(info, "http://p", "u", "p").is_empty());
    }
}
