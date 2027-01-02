use super::{FilterResult, ImageKind, MediaImage, MediaImages, QueryBuilderExt};

pub const CHUNK_SIZE: usize = 250;
pub(crate) const SQLITE_VAR_LIMIT: usize = 999;

/// ORDER BY expression for `ItemSortBy::DateCreated`. Served by the
/// `idx_media_created_epoch` and `idx_media_kind_created_epoch` expression
/// indexes (migration 202612030051); they must stay textually identical or
/// SQLite falls back to reading and sorting every matching row.
pub(crate) const DATE_CREATED_ORDER_EXPR: &str = "unixepoch(created_at)";

/// ORDER BY expression for `ItemSortBy::DateLastContentAdded`: a series'
/// newest episode, else the item's own `created_at`. The subquery is served
/// by the covering index from migration
/// `202612170001_media_last_content_added_indexes.sql`.
const DATE_LAST_CONTENT_ADDED_SQL: &str = "COALESCE(\
    (SELECT MAX(c.created_at) FROM media c \
     WHERE c.grandparent_id = media.id AND c.kind = 'episode' AND c.created_at IS NOT NULL), \
    media.created_at)";

static DB_WRITE_SEMAPHORE: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(1));
use crate::{
    api,
    api::MediaSourceInfo,
    common::{get_uuid, server_id},
    sdks,
};
use anyhow::{Context, Result, anyhow};
use chrono::{Duration, NaiveDateTime, Utc, prelude::*};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;
use sqlx::{Row, SqlitePool};
use std::{
    self,
    collections::{BTreeSet, HashMap, HashSet},
    sync::{Arc, LazyLock},
};
use thiserror::Error;
use tracing::{self, debug, error, warn};
use uuid::Uuid;

#[derive(
    strum_macros::EnumString,
    strum_macros::Display,
    Debug,
    Clone,
    PartialEq,
    Serialize,
    Deserialize,
    sqlx::Type,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[sqlx(type_name = "TEXT", rename_all = "snake_case")]
pub enum ProgramKind {
    Movie,
    Series,
    News,
    Kids,
    Sports,
}

/// Titles released within this many days (or not released yet) are synced
/// from RemuxDB every day. Two years.
pub const POPULARITY_RECENT_RELEASE_DAYS: i64 = 2 * 365;
/// Every other title is re-synced once its metrics are this many days old.
pub const POPULARITY_MAX_AGE_DAYS: i64 = 7;

/// A scheduled refresh leaves out a season that isn't a series' last one
/// once all its stored episodes aired more than this many days ago.
pub const CLOSED_SEASON_DAYS: i64 = 30;
/// ...and still walks every season of a series once per this many days.
pub const SEASONS_WALK_DAYS: i64 = 30;

#[derive(
    Default,
    strum_macros::EnumString,
    strum_macros::Display,
    Debug,
    Clone,
    PartialEq,
    Serialize,
    Deserialize,
    sqlx::Type,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[sqlx(type_name = "TEXT", rename_all = "snake_case")]
pub enum MediaStatus {
    Continuing,
    Ended,
    Unreleased,
    Released,
    #[default]
    #[serde(rename = "unknown")]
    #[strum(to_string = "unknown")]
    #[sqlx(rename = "unknown")]
    Other,
}

/// Deezer record type: what kind of release an Album row is. `NULL` = unknown
/// (e.g. albums imported from sources without a record type). Stored in the
/// `media.album_kind` column; the Albums view filters out Single/Ep.
#[derive(
    strum_macros::EnumString,
    strum_macros::Display,
    Debug,
    Clone,
    PartialEq,
    Serialize,
    Deserialize,
    sqlx::Type,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[sqlx(type_name = "TEXT", rename_all = "snake_case")]
pub enum AlbumKind {
    Album,
    Single,
    Ep,
}

/// Where a trailer plays from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrailerSource {
    /// A YouTube video id. Offered to clients as a remote trailer, which they
    /// hand to YouTube.
    Youtube(String),
    /// A direct video URL. Clients can't play it as a remote trailer, so it
    /// becomes a [`MediaKind::Trailer`] child they play through us.
    Url(String),
}

/// A trailer of a movie, series or episode, as its addons list it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trailer {
    pub source: TrailerSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Trailer {
    pub fn youtube_url(&self) -> Option<String> {
        match &self.source {
            TrailerSource::Youtube(id) => {
                Some(format!("https://www.youtube.com/watch?v={id}"))
            }
            TrailerSource::Url(_) => None,
        }
    }

    pub fn direct_url(&self) -> Option<&str> {
        match &self.source {
            TrailerSource::Url(url) => Some(url),
            TrailerSource::Youtube(_) => None,
        }
    }

    /// The row a direct trailer plays from, a child of `owner`. Its id is
    /// derived from the owner and the URL, so syncing it again updates it in
    /// place.
    pub fn row(&self, owner: &Media) -> Option<Media> {
        let url = self.direct_url()?;
        Some(Media {
            id: Uuid::new_v5(
                &TRAILER_NAMESPACE,
                format!("{}:{url}", owner.id).as_bytes(),
            ),
            kind: MediaKind::Trailer,
            parent_id: Some(owner.id),
            title: self
                .name
                .clone()
                .unwrap_or_else(|| format!("{} Trailer", owner.title)),
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Http {
                    url: url.to_owned(),
                    request_headers: Default::default(),
                    response_headers: Default::default(),
                },
                ..Default::default()
            }),
            ..Default::default()
        })
    }
}

impl From<remux_sdks::stremio::MetaTrailer> for Trailer {
    fn from(trailer: remux_sdks::stremio::MetaTrailer) -> Self {
        use remux_sdks::stremio::TrailerSource as Sdk;
        Self {
            source: match trailer.source {
                Sdk::YouTube(id) => TrailerSource::Youtube(id),
                Sdk::Url(url) => TrailerSource::Url(url),
            },
            name: trailer.name,
        }
    }
}

/// A media column a forced metadata refresh clears when no addon returns it
/// any more. Displays as its column name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum_macros::Display)]
#[strum(serialize_all = "snake_case")]
pub enum ClearedField {
    Description,
    Runtime,
    ReleasedAt,
    DigitalReleasedAt,
    Country,
    OriginalLanguage,
    Status,
    EndDate,
}

const TRAILER_NAMESPACE: Uuid =
    Uuid::from_u128(0x5b0e_7a1d_93c4_4f2e_8d61_2c7f_a4e9_0b38);

/// Joins two trailer lists, keeping the first of any that play the same
/// video.
pub fn merge_trailers(target: &mut Vec<Trailer>, source: &[Trailer]) {
    for trailer in source {
        if !target
            .iter()
            .any(|t| t.source == trailer.source)
        {
            target.push(trailer.clone());
        }
    }
}

#[derive(
    ::schemars::JsonSchema,
    Default,
    strum_macros::EnumString,
    strum_macros::Display,
    Debug,
    Clone,
    PartialEq,
    Serialize,
    Deserialize,
)]
pub enum MetadataField {
    #[default]
    Name,
    Overview,
    Runtime,
    OfficialRating,
    Genres,
    Cast,
    Tags,
    ProductionLocations,
}

#[derive(
    strum_macros::EnumString,
    strum_macros::Display,
    Debug,
    Clone,
    PartialEq,
    Serialize,
    Deserialize,
    sqlx::Type,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
//#[sqlx(rename_all = "lowercase")]
#[sqlx(type_name = "TEXT", rename_all = "snake_case")]
#[derive(::schemars::JsonSchema)]
pub enum MediaKind {
    Movie,
    Series,
    Season,
    Episode,
    Person,
    Studio,
    Genre,
    Country,
    MusicGenre,
    Collection,
    // purely here for jf
    Folder,
    Stream,
    TvChannel,
    TvProgram,
    // Music
    Track,
    Album,
    Artist,
    Playlist,
    StreamGroup,
    Subtitle,
    Intro,
    /// A trailer that plays from a direct URL, a child of the movie, series or
    /// episode it belongs to. Not a version of its parent (that is `Stream`).
    Trailer,
    /// A finished live TV recording, which plays its own file. Its id is that
    /// of its [`super::RecordingTimer`].
    Recording,
}

impl MediaKind {
    pub fn is_folder(&self) -> bool {
        matches!(
            self,
            Self::Series
                | Self::Collection
                | Self::Season
                | Self::Folder
                | Self::Playlist
                | Self::Album
                | Self::Artist
        )
    }

    /// Live TV content: channels and the guide programs scheduled on them.
    pub fn is_live_tv(&self) -> bool {
        matches!(self, Self::TvChannel | Self::TvProgram)
    }

    /// Whether a playback position means anything for the kind. Live TV has
    /// none to come back to; Jellyfin stores 0 for it
    /// (`SupportsPositionTicksResume`).
    pub fn supports_position_resume(&self) -> bool {
        !self.is_live_tv()
    }

    /// Whether the kind is a directly-playable leaf item, as opposed to a
    /// container that only groups other media (albums, artists, series, ...).
    pub fn is_playable_leaf(&self) -> bool {
        matches!(
            self,
            Self::Movie
                | Self::Episode
                | Self::Track
                | Self::TvChannel
                | Self::TvProgram
                | Self::Recording
        )
    }
}

impl TryFrom<String> for MediaKind {
    type Error = strum::ParseError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::try_from(s.as_str())
    }
}

impl TryFrom<sdks::stremio::MediaType> for MediaKind {
    type Error = ();

    fn try_from(t: sdks::stremio::MediaType) -> Result<Self, Self::Error> {
        match t {
            sdks::stremio::MediaType::Movie => Ok(MediaKind::Movie),
            sdks::stremio::MediaType::Series => Ok(MediaKind::Series),
            sdks::stremio::MediaType::Tv | sdks::stremio::MediaType::Channel => {
                Ok(MediaKind::TvChannel)
            }
            sdks::stremio::MediaType::Album => Ok(MediaKind::Album),
            sdks::stremio::MediaType::Artist => Ok(MediaKind::Artist),
            sdks::stremio::MediaType::Track => Ok(MediaKind::Track),
            sdks::stremio::MediaType::Events => Ok(MediaKind::TvChannel),
            sdks::stremio::MediaType::Other(s) => match s
                .to_lowercase()
                .as_str()
            {
                t if is_live_tv_type_alias(t) => Ok(MediaKind::TvChannel),
                "episode" => Ok(MediaKind::Episode),
                "season" => Ok(MediaKind::Season),
                "person" => Ok(MediaKind::Person),
                _ => Err(()),
            },
        }
    }
}

/// Non-standard Stremio types that addons use for live TV content.
pub(crate) fn is_live_tv_type_alias(t: &str) -> bool {
    matches!(
        t.to_lowercase()
            .as_str(),
        "sport" | "sports" | "event" | "live" | "livetv" | "live_tv"
    )
}

/// Categorises a live TV listing from its raw Stremio type, then its genres.
fn stremio_program_kind(meta: &sdks::stremio::Meta) -> Option<ProgramKind> {
    crate::iptv::parse_program_kind(
        &meta
            .media_type
            .to_string(),
    )
    .or_else(|| {
        meta.genres
            .iter()
            .flatten()
            .find_map(|genre| crate::iptv::parse_program_kind(genre))
    })
}

/// Extracts the addon's raw Stremio type string when it's a non-standard type
/// (e.g. "anime") that `MediaKind` cannot represent and would otherwise collapse
/// to a generic `Movie`/`Series`. Structural keywords (`episode`/`season`/`person`)
/// are not content types and are excluded.
fn custom_stremio_type(media_type: &sdks::stremio::MediaType) -> Option<String> {
    match media_type {
        sdks::stremio::MediaType::Other(s)
            if !matches!(s.as_str(), "episode" | "season" | "person") =>
        {
            Some(s.clone())
        }
        _ => None,
    }
}

impl From<&MediaKind> for sdks::stremio::MediaType {
    fn from(kind: &MediaKind) -> Self {
        match kind {
            MediaKind::Movie => sdks::stremio::MediaType::Movie,
            MediaKind::Series | MediaKind::Season | MediaKind::Episode => {
                sdks::stremio::MediaType::Series
            }
            MediaKind::TvChannel | MediaKind::TvProgram => sdks::stremio::MediaType::Tv,
            MediaKind::Track => sdks::stremio::MediaType::Track,
            MediaKind::Album => sdks::stremio::MediaType::Album,
            MediaKind::Artist => sdks::stremio::MediaType::Artist,
            _ => sdks::stremio::MediaType::Movie,
        }
    }
}

#[allow(clippy::from_over_into)]
impl Into<sdks::remux::MediaKind> for MediaKind {
    fn into(self) -> sdks::remux::MediaKind {
        match self {
            MediaKind::Movie => sdks::remux::MediaKind::Movie,
            MediaKind::Series => sdks::remux::MediaKind::Series,
            MediaKind::Season => sdks::remux::MediaKind::Season,
            MediaKind::Episode => sdks::remux::MediaKind::Episode,
            MediaKind::Collection => sdks::remux::MediaKind::Collection,
            MediaKind::Folder => sdks::remux::MediaKind::Folder,
            MediaKind::Genre | MediaKind::MusicGenre => sdks::remux::MediaKind::Genre,
            MediaKind::Person => sdks::remux::MediaKind::Person,
            MediaKind::Studio | MediaKind::Country => sdks::remux::MediaKind::Studio,
            MediaKind::Stream => sdks::remux::MediaKind::Stream,
            MediaKind::TvChannel => sdks::remux::MediaKind::TvChannel,
            MediaKind::TvProgram => sdks::remux::MediaKind::TvProgram,
            MediaKind::Track => sdks::remux::MediaKind::Track,
            MediaKind::Album => sdks::remux::MediaKind::Album,
            MediaKind::Artist => sdks::remux::MediaKind::Artist,
            MediaKind::Playlist => sdks::remux::MediaKind::Playlist,
            MediaKind::StreamGroup => sdks::remux::MediaKind::Stream,
            MediaKind::Subtitle => sdks::remux::MediaKind::Stream,
            MediaKind::Intro => sdks::remux::MediaKind::Stream,
            MediaKind::Trailer => sdks::remux::MediaKind::Stream,
            MediaKind::Recording => sdks::remux::MediaKind::Recording,
        }
    }
}

impl From<sdks::remux::MediaKind> for MediaKind {
    fn from(k: sdks::remux::MediaKind) -> Self {
        match k {
            sdks::remux::MediaKind::Movie => MediaKind::Movie,
            sdks::remux::MediaKind::Recording => MediaKind::Recording,
            sdks::remux::MediaKind::Series => MediaKind::Series,
            sdks::remux::MediaKind::Mixed => MediaKind::Collection,
            sdks::remux::MediaKind::Season => MediaKind::Season,
            sdks::remux::MediaKind::Episode => MediaKind::Episode,
            sdks::remux::MediaKind::Collection => MediaKind::Collection,
            sdks::remux::MediaKind::Folder => MediaKind::Folder,
            sdks::remux::MediaKind::Genre => MediaKind::Genre,
            sdks::remux::MediaKind::Person => MediaKind::Person,
            sdks::remux::MediaKind::Studio => MediaKind::Studio,
            sdks::remux::MediaKind::Stream => MediaKind::Stream,
            sdks::remux::MediaKind::TvChannel => MediaKind::TvChannel,
            sdks::remux::MediaKind::TvProgram => MediaKind::TvProgram,
            sdks::remux::MediaKind::Track => MediaKind::Track,
            sdks::remux::MediaKind::Album => MediaKind::Album,
            sdks::remux::MediaKind::Artist => MediaKind::Artist,
            sdks::remux::MediaKind::Playlist => MediaKind::Playlist,
        }
    }
}

impl TryFrom<api::MediaType> for MediaKind {
    type Error = ();
    fn try_from(media_type: api::MediaType) -> Result<Self, ()> {
        match media_type {
            api::MediaType::Movie => Ok(MediaKind::Movie),
            api::MediaType::Series => Ok(MediaKind::Series),
            api::MediaType::Season => Ok(MediaKind::Season),
            api::MediaType::Episode => Ok(MediaKind::Episode),
            api::MediaType::BoxSet => Ok(MediaKind::Collection),
            api::MediaType::TvChannel | api::MediaType::LiveTvChannel => {
                Ok(MediaKind::TvChannel)
            }
            api::MediaType::TvProgram
            | api::MediaType::LiveTvProgram
            | api::MediaType::Program => Ok(MediaKind::TvProgram),
            api::MediaType::Folder
            | api::MediaType::CollectionFolder
            | api::MediaType::UserView
            | api::MediaType::UserRootFolder => Ok(MediaKind::Folder),
            api::MediaType::Genre => Ok(MediaKind::Genre),
            api::MediaType::MusicGenre => Ok(MediaKind::MusicGenre),
            api::MediaType::Person => Ok(MediaKind::Person),
            api::MediaType::Studio => Ok(MediaKind::Studio),
            api::MediaType::Audio => Ok(MediaKind::Track),
            api::MediaType::MusicAlbum => Ok(MediaKind::Album),
            api::MediaType::MusicArtist => Ok(MediaKind::Artist),
            api::MediaType::Playlist => Ok(MediaKind::Playlist),
            _ => Err(()),
        }
    }
}

#[derive(
    Default,
    strum_macros::EnumString,
    strum_macros::Display,
    Debug,
    Clone,
    PartialEq,
    Serialize,
    Deserialize,
    sqlx::Type,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[sqlx(type_name = "TEXT", rename_all = "snake_case")]
pub enum CollectionKind {
    #[default]
    Manual,
    Smart,
}

impl TryFrom<String> for CollectionKind {
    type Error = strum::ParseError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::try_from(s.as_str())
    }
}

/// What kind of content a Collection/library holds.
/// Stored as TEXT in the DB (snake_case).
#[derive(
    Default,
    strum_macros::Display,
    Debug,
    Clone,
    PartialEq,
    Serialize,
    Deserialize,
    sqlx::Type,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[sqlx(type_name = "TEXT", rename_all = "snake_case")]
pub enum CollectionMediaKind {
    #[default]
    Movie,
    Series,
    Episode,
    Mixed,
    Music,
    Collection,
    Playlist,
    /// Live TV recordings: only the built-in library
    /// ([`crate::services::recording::LIBRARY_ID`]).
    Recording,
}

impl CollectionMediaKind {
    /// The kinds of item a smart collection of this kind lists.
    pub fn media_kinds(&self) -> Vec<MediaKind> {
        match self {
            Self::Movie => vec![MediaKind::Movie],
            Self::Series => vec![MediaKind::Series],
            Self::Episode => vec![MediaKind::Episode],
            Self::Mixed => vec![MediaKind::Movie, MediaKind::Series],
            Self::Music => {
                vec![MediaKind::Track, MediaKind::Album, MediaKind::Artist]
            }
            Self::Playlist => vec![MediaKind::Playlist],
            Self::Collection => vec![MediaKind::Collection],
            Self::Recording => vec![MediaKind::Recording],
        }
    }
}

impl From<&str> for CollectionMediaKind {
    fn from(s: &str) -> Self {
        match s
            .trim()
            .to_lowercase()
            .as_str()
        {
            "series" | "episode" => Self::Series,
            "album" | "artist" | "track" => Self::Music,
            _ => Self::Movie,
        }
    }
}

impl From<String> for CollectionMediaKind {
    fn from(s: String) -> Self {
        Self::from(s.as_str())
    }
}

#[derive(
    Default,
    strum_macros::EnumString,
    strum_macros::Display,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    sqlx::Type,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[sqlx(type_name = "TEXT", rename_all = "snake_case")]
pub enum RelationRole {
    #[default]
    Actor,
    Director,
    Writer,
    Producer,
    Creator,
    Catalog,
    Playlist,
    Collection,
}

#[derive(Debug, Clone, default2::Default, Serialize, Deserialize, sqlx::FromRow)]
pub struct MediaRelation {
    #[default(get_uuid())]
    pub relation_id: Uuid,
    pub left_media_id: Uuid,
    pub right_media_id: Uuid,
    pub weight: Option<i64>,
    pub role: Option<RelationRole>,
    pub character: Option<String>,
}

impl MediaRelation {
    pub async fn upsert(db: &sqlx::SqlitePool, items: &[Self]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }

        let _permit = DB_WRITE_SEMAPHORE
            .acquire()
            .await
            .unwrap();
        let mut tx = db
            .begin()
            .await?;

        Self::upsert_in(&mut tx, items).await?;
        tx.commit()
            .await?;
        Ok(())
    }

    /// Upsert `items` on an existing connection/transaction; the caller
    /// holds the write permit.
    async fn upsert_in(
        conn: &mut sqlx::SqliteConnection,
        items: &[Self],
    ) -> Result<()> {
        for chunk in items.chunks(CHUNK_SIZE) {
            let mut qb = sqlx::QueryBuilder::new(
                "INSERT INTO media_relations (relation_id, left_media_id, right_media_id, weight, role, character) ",
            );

            qb.push_values(chunk.iter(), |mut b, item| {
                b.push_bind(&item.relation_id)
                    .push_bind(&item.left_media_id)
                    .push_bind(&item.right_media_id)
                    .push_bind(&item.weight)
                    .push_bind(&item.role)
                    .push_bind(&item.character);
            });

            qb.push(" ON CONFLICT (left_media_id, right_media_id, COALESCE(role, '')) DO UPDATE SET weight = excluded.weight, character = excluded.character \
                 WHERE (media_relations.weight, media_relations.character) \
                   IS NOT (excluded.weight, excluded.character)");

            qb.build()
                .execute(&mut *conn)
                .await?;
        }
        Ok(())
    }

    pub async fn get_by_media_id(
        db: &SqlitePool,
        media_id: &Uuid,
    ) -> Result<Vec<Self>> {
        let rows = sqlx::query_as::<_, Self>(
            "SELECT * FROM media_relations WHERE left_media_id = $1 ORDER BY weight ASC",
        )
        .bind(media_id)
        .fetch_all(db)
        .await?;

        Ok(rows)
    }

    pub async fn delete_by_left_id(
        db: &SqlitePool,
        left_media_id: &Uuid,
    ) -> Result<()> {
        sqlx::query("DELETE FROM media_relations WHERE left_media_id = ?")
            .bind(left_media_id)
            .execute(db)
            .await?;
        Ok(())
    }

    pub async fn delete_by_left_ids(db: &SqlitePool, ids: &[Uuid]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let _permit = DB_WRITE_SEMAPHORE
            .acquire()
            .await
            .unwrap();
        for chunk in ids.chunks(SQLITE_VAR_LIMIT) {
            let mut qb = sqlx::QueryBuilder::new(
                "DELETE FROM media_relations WHERE left_media_id IN (",
            );
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id);
            }
            qb.push(")");
            qb.build()
                .execute(db)
                .await?;
        }
        Ok(())
    }

    pub async fn get_by_left_ids(db: &SqlitePool, ids: &[Uuid]) -> Result<Vec<Self>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let mut out = Vec::new();
        for chunk in ids.chunks(SQLITE_VAR_LIMIT) {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT * FROM media_relations WHERE left_media_id IN (",
            );
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id);
            }
            qb.push(")");
            let rows = qb
                .build_query_as::<Self>()
                .fetch_all(db)
                .await?;
            out.extend(rows);
        }
        Ok(out)
    }

    pub async fn delete_by_ids(db: &SqlitePool, ids: &[Uuid]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let _permit = DB_WRITE_SEMAPHORE
            .acquire()
            .await
            .unwrap();
        for chunk in ids.chunks(SQLITE_VAR_LIMIT) {
            let mut qb = sqlx::QueryBuilder::new(
                "DELETE FROM media_relations WHERE relation_id IN (",
            );
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id);
            }
            qb.push(")");
            qb.build()
                .execute(db)
                .await?;
        }
        Ok(())
    }

    pub async fn get_playlist_items(
        db: &SqlitePool,
        playlist_id: &Uuid,
    ) -> Result<Vec<Self>> {
        let rows = sqlx::query_as::<_, Self>(
            "SELECT * FROM media_relations WHERE left_media_id = ? AND role = 'playlist' ORDER BY weight ASC",
        )
        .bind(playlist_id)
        .fetch_all(db)
        .await?;
        Ok(rows)
    }

    pub async fn add_playlist_items(
        db: &SqlitePool,
        playlist_id: &Uuid,
        media_ids: &[Uuid],
    ) -> Result<()> {
        if media_ids.is_empty() {
            return Ok(());
        }
        let max_weight: Option<i64> = sqlx::query_scalar(
            "SELECT MAX(weight) FROM media_relations WHERE left_media_id = ? AND role = 'playlist'",
        )
        .bind(playlist_id)
        .fetch_one(db)
        .await?;
        let mut next_weight = max_weight
            .map(|w| w + 1)
            .unwrap_or(0);
        let items: Vec<Self> = media_ids
            .iter()
            .map(|&media_id| {
                let item = Self {
                    left_media_id: *playlist_id,
                    right_media_id: media_id,
                    weight: Some(next_weight),
                    role: Some(RelationRole::Playlist),
                    ..Default::default()
                };
                next_weight += 1;
                item
            })
            .collect();
        Self::upsert(db, &items).await?;
        sync_playlist_media_kind(db, playlist_id).await;
        Ok(())
    }

    /// Delete the entries `relation_ids` of the playlist or collection
    /// `left_media_id` (relations of `role`). An id that belongs to another
    /// playlist or collection is left alone, so editing one never reaches
    /// another's entries.
    pub async fn delete_by_relation_ids(
        db: &SqlitePool,
        left_media_id: &Uuid,
        role: RelationRole,
        relation_ids: &[Uuid],
    ) -> Result<()> {
        if relation_ids.is_empty() {
            return Ok(());
        }
        let mut qb = sqlx::QueryBuilder::new(
            "DELETE FROM media_relations WHERE left_media_id = ",
        );
        qb.push_bind(left_media_id);
        qb.push(" AND role = ");
        qb.push_bind(role);
        qb.push(" AND relation_id IN (");
        let mut sep = qb.separated(", ");
        for id in relation_ids {
            sep.push_bind(id);
        }
        qb.push(")");
        qb.build()
            .execute(db)
            .await?;
        Ok(())
    }

    /// Replace every relation from `left_id` to media of `right_kinds` with
    /// `items`, in ONE transaction: a reader never sees the item without
    /// them, and a caller dropped mid-way (client disconnect) rolls back to
    /// the old set instead of leaving none.
    pub async fn replace_by_right_kinds(
        db: &SqlitePool,
        left_id: Uuid,
        right_kinds: &[MediaKind],
        items: &[Self],
    ) -> Result<()> {
        let _permit = DB_WRITE_SEMAPHORE
            .acquire()
            .await
            .unwrap();
        let mut tx = db
            .begin()
            .await?;
        Self::delete_by_right_kinds_in(&mut tx, left_id, right_kinds).await?;
        Self::upsert_in(&mut tx, items).await?;
        tx.commit()
            .await?;
        Ok(())
    }

    pub async fn delete_by_right_kinds(
        db: &SqlitePool,
        left_id: Uuid,
        right_kinds: &[MediaKind],
    ) -> Result<()> {
        let mut conn = db
            .acquire()
            .await?;
        Self::delete_by_right_kinds_in(&mut conn, left_id, right_kinds).await
    }

    async fn delete_by_right_kinds_in(
        conn: &mut sqlx::SqliteConnection,
        left_id: Uuid,
        right_kinds: &[MediaKind],
    ) -> Result<()> {
        if right_kinds.is_empty() {
            return Ok(());
        }
        let mut qb = sqlx::QueryBuilder::new("");
        Self::push_delete_by_right_kinds(&mut qb, left_id, right_kinds);
        qb.build()
            .execute(&mut *conn)
            .await?;
        Ok(())
    }

    fn push_delete_by_right_kinds(
        qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
        left_id: Uuid,
        right_kinds: &[MediaKind],
    ) {
        qb.push("DELETE FROM media_relations WHERE left_media_id = ");
        qb.push_bind(left_id);
        // Correlated on purpose: checks each of this item's relations by
        // primary key. `right_media_id IN (SELECT id FROM media WHERE kind
        // IN (...))` lists every person in the library first, which takes
        // seconds while holding DB_WRITE_SEMAPHORE.
        qb.push(
            " AND EXISTS (SELECT 1 FROM media m \
              WHERE m.id = media_relations.right_media_id AND m.kind IN (",
        );
        let mut sep = qb.separated(", ");
        for k in right_kinds {
            sep.push_bind(k.to_string());
        }
        qb.push("))");
    }

    pub async fn move_playlist_item(
        db: &SqlitePool,
        playlist_id: &Uuid,
        relation_id: &Uuid,
        new_index: usize,
    ) -> Result<()> {
        let mut items = Self::get_playlist_items(db, playlist_id).await?;
        let Some(pos) = items
            .iter()
            .position(|r| &r.relation_id == relation_id)
        else {
            return Ok(());
        };
        let item = items.remove(pos);
        let insert_at = new_index.min(items.len());
        items.insert(insert_at, item);

        let mut tx = db
            .begin()
            .await?;
        for (i, r) in items
            .iter()
            .enumerate()
        {
            sqlx::query("UPDATE media_relations SET weight = ? WHERE relation_id = ?")
                .bind(i as i64)
                .bind(r.relation_id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit()
            .await?;
        Ok(())
    }

    // ---------------------------------------------------------------------------
    // Manual collection item helpers (same pattern as playlist, role = 'collection')
    // ---------------------------------------------------------------------------

    pub async fn get_collection_items(
        db: &SqlitePool,
        collection_id: &Uuid,
    ) -> Result<Vec<Self>> {
        Ok(sqlx::query_as::<_, Self>(
            "SELECT * FROM media_relations \
             WHERE left_media_id = ? AND role = 'collection' ORDER BY weight ASC",
        )
        .bind(collection_id)
        .fetch_all(db)
        .await?)
    }

    pub async fn add_collection_items(
        db: &SqlitePool,
        collection_id: &Uuid,
        media_ids: &[Uuid],
    ) -> Result<()> {
        if media_ids.is_empty() {
            return Ok(());
        }
        let max_weight: Option<i64> = sqlx::query_scalar(
            "SELECT MAX(weight) FROM media_relations \
             WHERE left_media_id = ? AND role = 'collection'",
        )
        .bind(collection_id)
        .fetch_one(db)
        .await?;
        let mut next_weight = max_weight
            .map(|w| w + 1)
            .unwrap_or(0);
        let items: Vec<Self> = media_ids
            .iter()
            .map(|&media_id| {
                let item = Self {
                    left_media_id: *collection_id,
                    right_media_id: media_id,
                    weight: Some(next_weight),
                    role: Some(RelationRole::Collection),
                    ..Default::default()
                };
                next_weight += 1;
                item
            })
            .collect();
        Self::upsert(db, &items).await
    }

    pub async fn move_collection_item(
        db: &SqlitePool,
        collection_id: &Uuid,
        relation_id: &Uuid,
        new_index: usize,
    ) -> Result<()> {
        let mut items = Self::get_collection_items(db, collection_id).await?;
        let Some(pos) = items
            .iter()
            .position(|r| &r.relation_id == relation_id)
        else {
            return Ok(());
        };
        let item = items.remove(pos);
        let insert_at = new_index.min(items.len());
        items.insert(insert_at, item);

        let mut tx = db
            .begin()
            .await?;
        for (i, r) in items
            .iter()
            .enumerate()
        {
            sqlx::query("UPDATE media_relations SET weight = ? WHERE relation_id = ?")
                .bind(i as i64)
                .bind(r.relation_id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit()
            .await?;
        Ok(())
    }

    /// Replace all items in a manual collection with the given ordered list.
    /// Used by catalog import — clears existing items and inserts fresh ones.
    pub async fn replace_collection_items(
        db: &SqlitePool,
        collection_id: &Uuid,
        media_ids: &[Uuid],
    ) -> Result<()> {
        let mut tx = db
            .begin()
            .await?;
        sqlx::query(
            "DELETE FROM media_relations WHERE left_media_id = ? AND role = 'collection'",
        )
        .bind(collection_id)
        .execute(&mut *tx)
        .await?;
        tx.commit()
            .await?;

        Self::add_collection_items(db, collection_id, media_ids).await
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Rating {
    pub score: f64,
    pub vote_count: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemuxDbRatingSource {
    pub source: String,
    pub value: f64,
    pub votes: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemuxDbRatings {
    pub score: Option<f64>,
    pub score_average: Option<f64>,
    pub tomatoes: Option<f64>,
    #[serde(default)]
    pub sources: Vec<RemuxDbRatingSource>,
    pub updated_at: Option<String>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExternalRatings {
    pub tmdb: Option<Rating>,
    pub remuxdb: Option<RemuxDbRatings>,
}

impl ExternalRatings {
    pub fn merge(&mut self, source: &Self, replace: bool) {
        if replace
            || self
                .tmdb
                .is_none()
        {
            self.tmdb = source
                .tmdb
                .clone()
                .or(self
                    .tmdb
                    .clone());
        }
        if replace
            || self
                .remuxdb
                .is_none()
        {
            self.remuxdb = source
                .remuxdb
                .clone()
                .or(self
                    .remuxdb
                    .clone());
        }
    }

    /// The provider's own average, unweighted: what an item with few votes,
    /// like an episode, should show instead of a score pulled towards the
    /// prior. `None` when the provider has no votes, since it reports 0 for
    /// an unrated item.
    pub fn provider_rating(&self) -> Option<f64> {
        self.tmdb
            .as_ref()
            .filter(|r| r.vote_count != Some(0))
            .map(|r| r.score)
    }

    /// Each source's score: RemuxDB's, and TMDB's own where RemuxDB has none
    /// from TMDB. One with 0 votes is no score and is left out.
    pub fn by_source(&self) -> Vec<sdks::remux::RemuxRating> {
        let given = |r: &sdks::remux::RemuxRating| {
            r.value
                .is_finite()
                && r.votes != Some(0)
        };
        let mut ratings: Vec<_> = self
            .remuxdb
            .iter()
            .flat_map(|r| &r.sources)
            .map(|s| sdks::remux::RemuxRating {
                source: s
                    .source
                    .clone(),
                value: s.value,
                votes: s.votes,
            })
            .filter(given)
            .collect();
        if !ratings
            .iter()
            .any(|r| r.source == "tmdb")
        {
            ratings.extend(
                self.tmdb
                    .as_ref()
                    .map(|r| sdks::remux::RemuxRating {
                        source: "tmdb".to_string(),
                        value: r.score,
                        votes: r.vote_count,
                    })
                    .filter(given),
            );
        }
        ratings
    }

    /// RemuxDB's average over IMDb, TMDB, Trakt, MAL, ..., set by the daily
    /// popularity sync.
    pub fn remuxdb_average(&self) -> Option<f64> {
        self.remuxdb
            .as_ref()
            .and_then(|r| r.score_average)
            .filter(|s| s.is_finite())
    }

    /// The audience rating to show: the RemuxDB average when there is one,
    /// since it covers every source, otherwise TMDB's score weighted towards
    /// a prior so a handful of votes can't make a 10.
    pub fn audience_rating(&self) -> Option<f64> {
        self.remuxdb_average()
            .or_else(|| self.tmdb_audience_rating())
    }

    fn tmdb_audience_rating(&self) -> Option<f64> {
        const PRIOR: f64 = 6.5;
        const M: f64 = 500.0;

        let mut weighted_sum = 0.0;
        let mut total_weight = 0.0;

        if let Some(r) = &self.tmdb {
            let v = r
                .vote_count
                .unwrap_or(0) as f64;
            let bayesian = (v / (v + M)) * r.score + (M / (v + M)) * PRIOR;
            weighted_sum += bayesian * 1.0;
            total_weight += 1.0;
        }

        (total_weight > 0.0).then(|| weighted_sum / total_weight)
    }
}

pub use remux_utils::NonEmptyString;

/// The TMDB ids TMDB reports as edited (`/movie/changes`, `/tv/changes`),
/// plus the ones whose refresh failed on an earlier run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TmdbChanges {
    pub movies: std::collections::BTreeSet<i64>,
    pub series: std::collections::BTreeSet<i64>,
    /// A listed title refreshed at or after this already has the changes
    /// (the window ended before it), so it is not refreshed again.
    pub refreshed_before: NaiveDateTime,
}

impl TmdbChanges {
    /// `OR` branch matching a listed movie or series not refreshed since
    /// `refreshed_before`. Binds the movie ids and the series ids, each as a
    /// JSON array, then `refreshed_before`.
    const SQL: &'static str = "OR (((kind = 'movie' AND json_extract(external_ids, '$.tmdb') IN (SELECT value FROM json_each(?))) \
         OR (kind = 'series' AND json_extract(external_ids, '$.tmdb') IN (SELECT value FROM json_each(?)))) \
         AND datetime(refreshed_at) < datetime(?))";

    fn movies_json(&self) -> String {
        serde_json::to_string(&self.movies).unwrap_or_else(|_| "[]".into())
    }

    fn series_json(&self) -> String {
        serde_json::to_string(&self.series).unwrap_or_else(|_| "[]".into())
    }

    fn refreshed_before_sql(&self) -> String {
        self.refreshed_before
            .format("%Y-%m-%d %H:%M:%S")
            .to_string()
    }

    /// Drops the ids no movie or series in the library has. TMDB's lists
    /// cover all of TMDB, so this keeps the ids every refresh query binds to
    /// the few the library can match. Each lookup uses the TMDB id index.
    pub async fn retain_in_library(&mut self, db: &SqlitePool) -> Result<()> {
        let (movies_json, series_json) = (self.movies_json(), self.series_json());
        for (kind, json, ids) in [
            (MediaKind::Movie, movies_json, &mut self.movies),
            (MediaKind::Series, series_json, &mut self.series),
        ] {
            if ids.is_empty() {
                continue;
            }
            let found: Vec<(i64,)> = sqlx::query_as(
                "SELECT json_extract(external_ids, '$.tmdb') FROM media \
                 WHERE json_extract(external_ids, '$.tmdb') IS NOT NULL \
                 AND json_extract(external_ids, '$.tmdb') IN (SELECT value FROM json_each(?)) \
                 AND kind = ?",
            )
            .bind(json)
            .bind(kind)
            .fetch_all(db)
            .await?;
            *ids = found
                .into_iter()
                .map(|(id,)| id)
                .collect();
        }
        Ok(())
    }

    /// Whether TMDB reported `media` as changed.
    pub fn contains(&self, media: &Media) -> bool {
        let Some(id) = media
            .external_ids
            .tmdb
        else {
            return false;
        };
        match media.kind {
            MediaKind::Movie => self
                .movies
                .contains(&id),
            MediaKind::Series => self
                .series
                .contains(&id),
            _ => false,
        }
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalIds {
    pub imdb: Option<NonEmptyString>,
    pub tmdb: Option<i64>,
    pub tvdb: Option<i64>,
    /// An episode's season and number in TMDB's own seasons. Remux can show
    /// an episode elsewhere (a long run TMDB keeps as one season, shown in
    /// the seasons it aired in), while trackers, their id mappings, TMDB
    /// itself and remuxdb name it as TMDB does. Set on every TMDB episode,
    /// also where the two agree, so a stored one can't go stale.
    pub tmdb_season: Option<i64>,
    pub tmdb_episode: Option<i64>,
    pub kitsu: Option<i64>,
    pub deezer_artist: Option<i64>,
    pub deezer_album: Option<i64>,
    pub deezer_track: Option<i64>,
    pub deezer_playlist: Option<i64>,
    pub youtube_id: Option<String>,
    pub iptv_source_id: Option<String>,
    pub iptv_group: Option<String>,
    /// Raw addon-specific ID for content that has no IMDB/TMDB/TVDB equivalent.
    /// Derived from the Stremio `meta.id` when no known provider prefix matches.
    pub custom_stremio_id: Option<String>,
    /// An EPG programme plays its channel. This is a playback ID, not the
    /// programme's external identity used for deduplication.
    pub stremio_live_channel_id: Option<String>,
    /// The addon's own non-standard Stremio type string (e.g. "anime"). The
    /// addon's `/meta/{type}/{id}.json` and `/stream/{type}/{id}.json` routes
    /// require this exact string — losing it causes later lookups to 404.
    pub custom_stremio_type: Option<String>,
    /// Flat album name for tracks that have no parent row (e.g. playlist imports).
    pub album_title: Option<String>,
    /// Flat artist name for tracks that have no grandparent row (e.g. playlist imports).
    pub artist_name: Option<String>,
}

/// The stored episodes a refresh renumbered, each with the written episode it
/// became (see `Media::move_renumbered_episodes`). Matched by TMDB, TVDB or
/// IMDb id; an id that two written episodes share, or a stored episode that
/// matches more than one written episode, is ambiguous and left alone.
///
/// A Stremio addon's episodes have none of those ids, only the Stremio id that
/// TMDB's episodes carry too. When the list came from the other source this
/// time, that id links the two. It counts only where one side has nothing else:
/// two TMDB episodes can share one (the streams have them as a single episode).
fn renumbered_episodes<'a>(
    stored: &[(Uuid, ExternalIds)],
    written: &'a [Media],
) -> Vec<(Uuid, &'a Media)> {
    #[derive(PartialEq, Eq, Hash)]
    enum Key<'k> {
        Tmdb(i64),
        Tvdb(i64),
        Imdb(&'k str),
    }
    fn keys(ext: &ExternalIds) -> impl Iterator<Item = Key<'_>> {
        [
            ext.tmdb
                .map(Key::Tmdb),
            ext.tvdb
                .map(Key::Tvdb),
            ext.imdb
                .as_deref()
                .map(|imdb| Key::Imdb(imdb)),
        ]
        .into_iter()
        .flatten()
    }

    let mut stored_by_stremio: HashMap<&str, usize> = HashMap::new();
    for (_, ext) in stored {
        if let Some(id) = ext
            .custom_stremio_id
            .as_deref()
            .filter(|_| {
                keys(ext)
                    .next()
                    .is_some()
            })
        {
            *stored_by_stremio
                .entry(id)
                .or_default() += 1;
        }
    }
    let mut by_stremio: HashMap<&str, Option<&Media>> = HashMap::new();
    for episode in written {
        if let Some(id) = episode
            .external_ids
            .custom_stremio_id
            .as_deref()
        {
            by_stremio
                .entry(id)
                .and_modify(|e| *e = None)
                .or_insert(Some(episode));
        }
    }
    let same_stremio_id = |ext: &ExternalIds| -> Option<Uuid> {
        let id = ext
            .custom_stremio_id
            .as_deref()?;
        let episode = by_stremio
            .get(id)
            .copied()
            .flatten()?;
        let linked = if keys(ext)
            .next()
            .is_none()
        {
            true
        } else {
            keys(&episode.external_ids)
                .next()
                .is_none()
                && stored_by_stremio.get(id) == Some(&1)
        };
        linked.then_some(episode.id)
    };

    let mut by_key: HashMap<Key, Option<&Media>> = HashMap::new();
    for episode in written {
        for key in keys(&episode.external_ids) {
            by_key
                .entry(key)
                .and_modify(|e| *e = None)
                .or_insert(Some(episode));
        }
    }
    stored
        .iter()
        .filter_map(|(id, ext)| {
            let mut matches = keys(ext)
                .filter_map(|key| {
                    by_key
                        .get(&key)
                        .copied()
                        .flatten()
                })
                .map(|e| e.id)
                .collect::<HashSet<_>>()
                .into_iter();
            let new_id = matches
                .next()
                .or_else(|| same_stremio_id(ext))?;
            if matches
                .next()
                .is_some()
                || new_id == *id
            {
                return None;
            }
            written
                .iter()
                .find(|e| e.id == new_id)
                .map(|e| (*id, e))
        })
        .collect()
}

impl ExternalIds {
    /// Parse an AIO `meta.id` string into external provider IDs using the
    /// standard Stremio/Jellyfin prefix conventions.
    pub fn from_stremio_id(id: &str) -> Self {
        if id.starts_with("tt") {
            return Self {
                imdb: NonEmptyString::try_new(id.to_string()).ok(),
                ..Default::default()
            };
        }
        if let Some(rest) = id.strip_prefix("tmdb:") {
            if let Ok(n) = rest.parse::<i64>() {
                return Self {
                    tmdb: Some(n),
                    ..Default::default()
                };
            }
        }
        if let Some(rest) = id.strip_prefix("tvdb:") {
            if let Ok(n) = rest.parse::<i64>() {
                return Self {
                    tvdb: Some(n),
                    ..Default::default()
                };
            }
        }
        if let Some(rest) = id.strip_prefix("kitsu:") {
            if let Ok(n) = rest.parse::<i64>() {
                return Self {
                    kitsu: Some(n),
                    // custom_stremio_id drives UUID derivation and the custom-ID
                    // pipeline in stremio_meta_to_medias; keep it set so kitsu items
                    // without an IMDB ID get a stable, deduplicated UUID.
                    custom_stremio_id: Some(id.to_string()),
                    ..Default::default()
                };
            }
        }
        if !id.is_empty() {
            return Self {
                custom_stremio_id: Some(id.to_string()),
                ..Default::default()
            };
        }
        Self::default()
    }

    /// Parse Jellyfin metadata provider IDs from a file path.
    ///
    /// Scans all path components for bracket-encoded provider IDs, e.g.
    /// `Movies/The Matrix (1999) [tmdbid-603]/The Matrix.mkv` → `tmdb: Some(603)`.
    /// Supported providers (case-insensitive): tmdbid/tmdb, imdbid/imdb, tvdbid/tvdb.
    pub fn from_path(path: &str) -> Self {
        static RE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)\[(tmdb(?:id)?|imdb(?:id)?|tvdb(?:id)?)-([^\]]+)\]")
                .unwrap()
        });
        let mut result = Self::default();
        for cap in RE.captures_iter(path) {
            let provider = cap[1].to_ascii_lowercase();
            let value = cap[2]
                .trim()
                .to_string();
            match provider.as_str() {
                "tmdb" | "tmdbid" => {
                    if result
                        .tmdb
                        .is_none()
                    {
                        result.tmdb = value
                            .parse::<i64>()
                            .ok();
                    }
                }
                "imdb" | "imdbid" => {
                    if result
                        .imdb
                        .is_none()
                    {
                        result.imdb = NonEmptyString::try_new(value).ok();
                    }
                }
                "tvdb" | "tvdbid" => {
                    if result
                        .tvdb
                        .is_none()
                    {
                        result.tvdb = value
                            .parse::<i64>()
                            .ok();
                    }
                }
                _ => {}
            }
        }
        result
    }

    pub fn is_empty(&self) -> bool {
        self.imdb
            .is_none()
            && self
                .tmdb
                .is_none()
            && self
                .tvdb
                .is_none()
            && self
                .custom_stremio_id
                .is_none()
    }

    /// Returns the best Stremio ID for use as a lookup key or idPrefix match.
    /// Priority: imdb → custom_stremio_id → tmdb:{n}
    pub fn stremio_lookup_id(&self) -> Option<String> {
        self.imdb
            .as_deref()
            .map(|s| s.to_string())
            .or_else(|| {
                self.custom_stremio_id
                    .clone()
            })
            .or_else(|| {
                self.tmdb
                    .map(|n| format!("tmdb:{}", n))
            })
    }

    /// All Stremio-formatted ID strings this item could be requested under, in preference
    /// order. For Season/Episode, `grandparent_ext` should be the series' `external_ids`
    /// (from `media.grandparent`); grandparent-derived IDs are omitted when it is absent.
    /// Episodes may still return their own `custom_stremio_id` without a grandparent.
    /// Returns empty when the required `season`/`episode` index is missing.
    ///
    /// `season` = the season index (Season's own `idx`; Episode's `parent_idx`).
    /// `episode` = the episode index (Episode's `idx`); ignored for other kinds.
    pub fn candidate_ids(
        &self,
        kind: &MediaKind,
        season: Option<i64>,
        episode: Option<i64>,
        grandparent_ext: Option<&ExternalIds>,
    ) -> Vec<String> {
        if matches!(kind, MediaKind::TvProgram)
            && let Some(channel_id) = &self.stremio_live_channel_id
        {
            return vec![channel_id.clone()];
        }
        match kind {
            MediaKind::Movie
            | MediaKind::Series
            | MediaKind::TvChannel
            | MediaKind::TvProgram => {
                let mut ids = Vec::new();
                if let Some(ref imdb) = self.imdb {
                    ids.push(imdb.to_string());
                }
                if let Some(ref cid) = self.custom_stremio_id {
                    ids.push(cid.clone());
                }
                if let Some(tmdb) = self.tmdb {
                    ids.push(format!("tmdb:{tmdb}"));
                }
                if let Some(tvdb) = self.tvdb {
                    ids.push(format!("tvdb:{tvdb}"));
                }
                if let Some(kitsu) = self.kitsu {
                    ids.push(format!("kitsu:{kitsu}"));
                }
                ids
            }
            MediaKind::Season => {
                let Some(s) = season else {
                    return Vec::new();
                };
                let gp_imdb = grandparent_ext.and_then(|gp| {
                    gp.imdb
                        .as_deref()
                });
                let gp_custom = grandparent_ext.and_then(|gp| {
                    gp.custom_stremio_id
                        .as_deref()
                });
                let gp_tmdb = grandparent_ext.and_then(|gp| gp.tmdb);
                let gp_tvdb = grandparent_ext.and_then(|gp| gp.tvdb);
                let gp_kitsu = grandparent_ext.and_then(|gp| gp.kitsu);
                let mut ids = Vec::new();
                if let Some(imdb) = gp_imdb {
                    ids.push(format!("{imdb}:{s}"));
                }
                if let Some(cid) = gp_custom {
                    ids.push(format!("{cid}:{s}"));
                }
                if let Some(tmdb) = gp_tmdb {
                    ids.push(format!("tmdb:{tmdb}:{s}"));
                }
                if let Some(tvdb) = gp_tvdb {
                    ids.push(format!("tvdb:{tvdb}:{s}"));
                }
                if let Some(kitsu) = gp_kitsu {
                    ids.push(format!("kitsu:{kitsu}:{s}"));
                }
                ids
            }
            MediaKind::Episode => {
                let (Some(s), Some(e)) = (season, episode) else {
                    return Vec::new();
                };
                let gp_imdb = grandparent_ext.and_then(|gp| {
                    gp.imdb
                        .as_deref()
                });
                let gp_custom = grandparent_ext.and_then(|gp| {
                    gp.custom_stremio_id
                        .as_deref()
                });
                let gp_tmdb = grandparent_ext.and_then(|gp| gp.tmdb);
                let gp_tvdb = grandparent_ext.and_then(|gp| gp.tvdb);
                let gp_kitsu = grandparent_ext.and_then(|gp| gp.kitsu);
                let mut ids = Vec::new();
                // Episode-specific video ID from the addon takes priority.
                if let Some(ref cid) = self.custom_stremio_id {
                    ids.push(cid.clone());
                }
                if let Some(imdb) = gp_imdb {
                    ids.push(format!("{imdb}:{s}:{e}"));
                }
                if let Some(cid) = gp_custom {
                    ids.push(format!("{cid}:{s}:{e}"));
                }
                if let Some(tmdb) = gp_tmdb {
                    // TMDB's own numbers, which can differ from the shown ones.
                    let (s, e) = self
                        .tmdb_season
                        .zip(self.tmdb_episode)
                        .unwrap_or((s, e));
                    ids.push(format!("tmdb:{tmdb}:{s}:{e}"));
                }
                if let Some(tvdb) = gp_tvdb {
                    ids.push(format!("tvdb:{tvdb}:{s}:{e}"));
                }
                if let Some(kitsu) = gp_kitsu {
                    ids.push(format!("kitsu:{kitsu}:{s}:{e}"));
                }
                ids
            }
            MediaKind::Artist => self
                .deezer_artist
                .map(|n| vec![format!("deezer:{n}")])
                .unwrap_or_default(),
            MediaKind::Album => self
                .deezer_album
                .map(|n| vec![format!("deezer:{n}")])
                .unwrap_or_default(),
            MediaKind::Track => self
                .deezer_track
                .map(|n| vec![format!("deezer:{n}")])
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    pub fn merge(&mut self, source: &Self, replace: bool) {
        use remux_utils::merge_option;
        merge_option(&mut self.imdb, &source.imdb, replace);
        merge_option(&mut self.tmdb, &source.tmdb, replace);
        merge_option(&mut self.tvdb, &source.tvdb, replace);
        merge_option(&mut self.tmdb_season, &source.tmdb_season, replace);
        merge_option(&mut self.tmdb_episode, &source.tmdb_episode, replace);
        merge_option(&mut self.kitsu, &source.kitsu, replace);
        merge_option(&mut self.deezer_artist, &source.deezer_artist, replace);
        merge_option(&mut self.deezer_album, &source.deezer_album, replace);
        merge_option(&mut self.deezer_track, &source.deezer_track, replace);
        merge_option(&mut self.deezer_playlist, &source.deezer_playlist, replace);
        merge_option(&mut self.youtube_id, &source.youtube_id, replace);
        merge_option(&mut self.iptv_source_id, &source.iptv_source_id, replace);
        merge_option(&mut self.iptv_group, &source.iptv_group, replace);
        merge_option(
            &mut self.custom_stremio_id,
            &source.custom_stremio_id,
            replace,
        );
        merge_option(
            &mut self.custom_stremio_type,
            &source.custom_stremio_type,
            replace,
        );
    }

    /// The Stremio `MediaType` to use when querying the source addon: the
    /// captured `custom_stremio_type` when present, otherwise the generic
    /// type derived from `kind`.
    pub fn stremio_media_type(&self, kind: &MediaKind) -> sdks::stremio::MediaType {
        self.custom_stremio_type
            .clone()
            .map(sdks::stremio::MediaType::Other)
            .unwrap_or_else(|| sdks::stremio::MediaType::from(kind))
    }
}

/// The seeded playlist that holds the requesting user's watchlist (migration
/// `202612080001_add_watchlist_playlist`). It stores no items: like a smart
/// collection its smart filter lists them, and adding or removing one sets or
/// clears the user's watchlist mark.
pub const WATCHLIST_PLAYLIST_ID: Uuid =
    Uuid::from_u128(0xa1b2c3d4_0000_4000_8000_000000000005);

/// Update a playlist's `collection_media_kind` based on its first item's kind.
/// Called after items are added or removed so the playlist's `MediaType` stays accurate.
pub async fn sync_playlist_media_kind(db: &SqlitePool, playlist_id: &Uuid) {
    let kind: Option<String> = sqlx::query_scalar(
        "SELECT m.kind FROM media_relations mr \
         JOIN media m ON m.id = mr.right_media_id \
         WHERE mr.left_media_id = ? AND mr.role = 'playlist' \
         ORDER BY mr.weight ASC LIMIT 1",
    )
    .bind(playlist_id)
    .fetch_optional(db)
    .await
    .unwrap_or(None);

    let media_kind = match kind.as_deref() {
        Some("track") | Some("album") | Some("artist") => "music",
        Some(_) => "movie",
        None => return,
    };

    sqlx::query(
        "UPDATE media SET collection_media_kind = ? WHERE id = ? AND kind = 'playlist'",
    )
    .bind(media_kind)
    .bind(playlist_id)
    .execute(db)
    .await
    .ok();
}

#[derive(Debug, Clone, default2::Default, Serialize, Deserialize, sqlx::FromRow)]
pub struct MediaFilter {
    pub id: Option<Vec<Uuid>>,
    pub kind: Option<Vec<MediaKind>>,
    pub parent_id: Option<Uuid>,
    /// Filter by multiple parent IDs (OR). Used for programs by channel.
    pub parent_ids: Option<Vec<Uuid>>,
    /// Restrict collection rows to these declared content-library kinds.
    pub collection_media_kinds: Option<Vec<CollectionMediaKind>>,
    pub promoted: Option<bool>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub recursive: bool,
    pub total_count: bool,
    pub include_user_state: bool,
    pub include_child_count: bool,
    /// `Fields=RecursiveItemCount`: report a series' or season's episode
    /// count as `RecursiveItemCount`.
    pub include_recursive_item_count: bool,
    pub include_relations: bool,
    /// `Some(false)` skips person relations for Jellyfin list queries without
    /// `Fields=People`; `None` preserves the historical internal-query behavior.
    pub include_people: Option<bool>,
    /// `None` preserves the internal query's historical behavior; Jellyfin
    /// list queries set this from `Fields=Tags` to avoid unnecessary tag reads.
    pub include_tags: Option<bool>,
    /// User ID to use when loading user state (separate from user_state filter)
    pub user_id: Option<Uuid>,
    pub user_state: Option<super::UserMediaStateFilter>,
    pub genre_ids: Option<Vec<Uuid>>,
    pub studio_ids: Option<Vec<Uuid>>,
    pub person_ids: Option<Vec<Uuid>>,
    pub person_types: Option<Vec<RelationRole>>,
    pub years: Option<Vec<i64>>,
    pub official_ratings: Option<Vec<String>>,
    pub max_parental_rating: Option<i32>,
    pub name_starts_with: Option<String>,
    pub name_starts_with_or_greater: Option<String>,
    pub name_less_than: Option<String>,
    pub title_contains: Option<String>,
    pub index_number: Option<i64>,
    pub parent_index_number: Option<i64>,
    pub has_trailer: Option<bool>,
    /// GetItemsQuery.series_status: a series whose status is ANY of these
    pub series_status: Option<Vec<MediaStatus>>,
    /// GetItemsQuery.tags — item must have ANY of these tags
    pub tags: Option<Vec<String>>,
    /// From user policy — item must have NONE of these tags
    pub blocked_tags: Option<Vec<String>>,
    /// From user policy — if non-empty, item must have AT LEAST ONE of these tags
    pub allowed_tags: Option<Vec<String>>,
    /// Filter by enabled flag (for TvChannel). None = no filter.
    pub enabled: Option<bool>,
    /// If set, only return items whose parent has enabled = value (e.g. programs of enabled channels).
    pub parent_enabled: Option<bool>,
    /// Filter albums/tracks by artist (parent_id IN these IDs).
    pub artist_ids: Option<Vec<Uuid>>,
    /// If set, hides items whose digital release date exceeds this threshold.
    /// `digital_released_at` is used first. Items with no digital date but a `released_at`
    /// within the past year are always hidden (theatrical-only, digital date unknown).
    /// Older items without a digital date fall back to `released_at`.
    pub digital_released_before: Option<NaiveDateTime>,
    /// If set, only return items whose `released_at` is on or after this date.
    /// Used by /shows/upcoming to surface future-airing episodes.
    pub released_after: Option<NaiveDateTime>,
    /// Sort order for results. Mapped from Jellyfin's ItemSortBy.
    pub sort_by: Vec<api::ItemSortBy>,
    pub sort_order: Vec<api::SortOrder>,
    /// For TvProgram queries: order by the parent channel's sort_order / channel_number.
    pub sort_by_channel_order: bool,
    /// Restrict Album rows to these release kinds (e.g. only real albums for the
    /// Albums view). `None` = no restriction; albums without a stored kind are
    /// always included.
    pub album_kinds: Option<Vec<AlbumKind>>,
    /// Structured filter from a smart collection (groups of rules).
    pub filter_rules: Option<remux_sdks::remux::CollectionFilter>,
    /// Structured filter from user policy (applied separately, never on containers).
    pub policy_filter: Option<remux_sdks::remux::CollectionFilter>,
    /// Filter TvChannels by country code (ISO 3166-1 alpha-2, case-insensitive).
    pub country_filter: Option<String>,
    /// Filter TvChannels by group (M3U group-title / Xtream category).
    pub iptv_group_filter: Option<String>,
    /// For TvProgram: None = all, Some(true) = live_end < now, Some(false) = live_end >= now
    pub has_aired: Option<bool>,
    /// EPG window: live_end >= this value (program hasn't ended before window start)
    pub min_end_date: Option<NaiveDateTime>,
    /// EPG window: live_start <= this value (program starts before window end)
    pub max_start_date: Option<NaiveDateTime>,
    /// Filter TvPrograms by category (movie, series, news, kids, sports).
    pub program_kinds: Option<Vec<ProgramKind>>,
    /// Filter episodes/seasons/tracks by their grandparent (series, artist, etc.).
    pub grandparent_id: Option<Uuid>,
    /// Filter by multiple grandparent IDs (OR). Used e.g. for upcoming episodes scoped to a collection's series.
    pub grandparent_ids: Option<Vec<Uuid>>,
    /// Pre-fetched parent item. When set, `get_by_filter` uses it to detect
    /// manual collections and switches to a JOIN on media_relations.
    /// If `parent_id` is set but this is `None`, the non-JOIN path is used.
    pub parent: Option<Media>,
    /// Restrict Genre records to those related (via media_relations) to items
    /// of these content kinds. Used for smart-collection genre queries where
    /// items float freely and cannot be scoped via parent_id / CTE.
    pub genre_related_kinds: Option<Vec<MediaKind>>,
    /// When true, exclude collections/folders/playlists whose `child_count` is 0
    /// after child-count computation. Structural containers whose
    /// `collection_media_kind` is `Collection` (i.e. the "Collections" index
    /// container) are always kept regardless of their count. All other
    /// container kinds — including smart and catalog collections — are dropped
    /// when empty.
    pub exclude_childless: bool,
    pub exclude_ids: Option<Vec<Uuid>>,
    /// Emby `AnyProviderIdEquals` — item must match ANY listed provider ID.
    pub any_provider_ids: Option<api::AnyProviderIds>,
    /// The requesting user's metadata language when it differs from the
    /// server default. Title search, name sorting and name-range filters
    /// use the translated title. Returned rows keep the server language.
    #[sqlx(skip)]
    #[serde(skip)]
    pub metadata_language: Option<remux_sdks::remux::MetadataLanguage>,
}

/// Normalise any country string to an ISO 3166-1 alpha-2 code (e.g. "US").
/// Accepts alpha-2 ("US"), alpha-3 ("USA"), or full English name ("United States of America").
/// Returns the input uppercased if no match is found.
pub fn normalize_country_alpha2(c: &str) -> String {
    let upper = c.to_uppercase();
    if upper.len() == 2 {
        return upper;
    }
    rust_iso3166::from_alpha3(&upper)
        .or_else(|| {
            rust_iso3166::ALL
                .iter()
                .find(|cc| {
                    cc.name
                        .eq_ignore_ascii_case(c)
                })
                .copied()
        })
        .map(|cc| {
            cc.alpha2
                .to_string()
        })
        .unwrap_or(upper)
}

/// Stream group filter/config data stored as JSON in the `stream_group_data` media column.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamGroupData {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub filter: remux_sdks::remux::StreamFilter,
    #[serde(default)]
    pub priority: i64,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub created_at: String,
}

/// When each addon last fetched streams for an item: item id → addon id →
/// fetch time. Only the server's `stream_ttl_secs` (60 s by default, an hour
/// at most) decides whether to fetch again, and a restart just fetches once
/// more, so it lives in memory. Entries outlast that TTL so an addon whose
/// latest fetch returned nothing keeps its older rows hidden; rows older than
/// a day are deleted anyway.
static STREAM_FETCHES: LazyLock<
    moka::sync::Cache<Uuid, Arc<HashMap<Uuid, NaiveDateTime>>>,
> = LazyLock::new(|| {
    moka::sync::Cache::builder()
        .max_capacity(100_000)
        .time_to_live(std::time::Duration::from_secs(24 * 60 * 60))
        .build()
});

/// The addons whose latest stream fetch for an item returned nothing or
/// failed: item id → addon ids. An empty answer is asked again sooner than the
/// stream TTL (see `stale_stream_addons`), so a release that appears after it
/// isn't hidden for a whole TTL. A failed fetch isn't stamped at all, so the
/// next request asks again.
static EMPTY_STREAM_FETCHES: LazyLock<moka::sync::Cache<Uuid, Arc<HashSet<Uuid>>>> =
    LazyLock::new(|| {
        moka::sync::Cache::builder()
            .max_capacity(100_000)
            .time_to_live(std::time::Duration::from_secs(24 * 60 * 60))
            .build()
    });

/// The addons whose latest stream fetch for an item failed: item id → addon
/// id → the time of its fetch before that, which did answer (`None` when this
/// process doesn't know it, after a restart: the addon's newest rows then).
/// Until the addon answers again, the torrents from that fetch are still
/// served (see [`Media::streams`]).
static FAILED_STREAM_FETCHES: LazyLock<
    moka::sync::Cache<Uuid, Arc<HashMap<Uuid, Option<NaiveDateTime>>>>,
> = LazyLock::new(|| {
    moka::sync::Cache::builder()
        .max_capacity(100_000)
        .time_to_live(std::time::Duration::from_secs(
            KEEP_FAILED_STREAMS_SECS as u64,
        ))
        .build()
});

/// When each addon's latest failed stream fetch for an item ended: item id →
/// addon id → time. A failed fetch isn't stamped in [`STREAM_FETCHES`], so the
/// next request asks the addon again; this only lets the requests that were
/// already waiting on that fetch take its answer instead of each asking again.
static FAILED_STREAM_ATTEMPTS: LazyLock<
    moka::sync::Cache<Uuid, Arc<HashMap<Uuid, NaiveDateTime>>>,
> = LazyLock::new(|| {
    moka::sync::Cache::builder()
        .max_capacity(100_000)
        .time_to_live(std::time::Duration::from_secs(60 * 60))
        .build()
});

/// How old a failed addon's torrents can be and still be served: a day, the
/// age at which `refresh_streams` deletes stream rows.
const KEEP_FAILED_STREAMS_SECS: i64 = 24 * 60 * 60;

/// Rarity weights of Similar and `ForYou`: (item kind, plus the `ForYou`
/// dimension when it isn't genre; attribute id) → (items of that kind with
/// the attribute, items of that kind). Counting them took a scan of the
/// attribute's relations on every request; they change only when the library
/// does, and a few minutes of lag only shifts the ranking slightly. See
/// `attribute_counts`.
static ATTRIBUTE_COUNTS: LazyLock<moka::sync::Cache<(String, Uuid), (i64, i64)>> =
    LazyLock::new(|| {
        moka::sync::Cache::builder()
            .max_capacity(10_000)
            .time_to_live(std::time::Duration::from_secs(5 * 60))
            .build()
    });

#[derive(Debug, Clone, default2::Default, Serialize, Deserialize, sqlx::FromRow)]
pub struct Media {
    // shared
    //#[sqlx(try_from="String")]
    #[default(get_uuid())]
    pub id: Uuid,
    pub title: String,
    #[default(MediaKind::Movie)]
    pub kind: MediaKind,
    #[default(chrono::Utc::now().naive_utc())]
    pub created_at: NaiveDateTime,
    #[default(chrono::Utc::now().naive_utc())]
    pub updated_at: NaiveDateTime,
    pub refreshed_at: Option<NaiveDateTime>,
    pub streams_refreshed_at: Option<NaiveDateTime>,

    // meta
    pub description: Option<NonEmptyString>,
    pub released_at: Option<NaiveDateTime>,
    /// Transient in-memory fallback release year (e.g. from Stremio `releaseInfo`
    /// when `released` is absent), not persisted to SQLite.
    /// Used for search/stub `ProductionYear` and title+year dedup without synthesizing a fake `PremiereDate`.
    #[sqlx(skip)]
    pub release_year: Option<i32>,
    pub digital_released_at: Option<NaiveDateTime>,
    #[sqlx(json(nullable))]
    pub trailers: Option<Vec<Trailer>>,
    // in seconds
    pub runtime: Option<i64>,
    pub rating_critic: Option<f64>,
    pub rating_audience: Option<f64>,
    pub certification: Option<String>,
    #[sqlx(default)]
    pub certification_age: Option<i32>,
    /// ISO 3166-1 alpha-2 country code (e.g. "US", "GB").
    pub country: Option<String>,
    /// BCP 47 language tag of the original language (e.g. "en", "fr").
    pub original_language: Option<String>,
    #[sqlx(skip)]
    pub images: MediaImages,
    pub status: Option<MediaStatus>,
    /// Series end date (when the show concluded). Derived from `release_info` or episode dates.
    pub end_date: Option<NaiveDateTime>,
    pub album_kind: Option<AlbumKind>,
    pub idx: Option<i64>,
    pub parent_idx: Option<i64>,
    pub parent_id: Option<Uuid>,
    #[sqlx(default)]
    #[sqlx(json)]
    // NOTE: SQLx requires this to be valid JSON in the DB. Empty strings ('')
    // will cause decoding to fail with EOF. Use migration to fix existing rows.
    pub external_ids: ExternalIds,
    #[sqlx(json(nullable))]
    pub external_ratings: Option<ExternalRatings>,
    pub grandparent_id: Option<Uuid>,
    //pub season_id: Option<Uuid>,
    //pub description: Option<String>,
    #[sqlx(skip)]
    pub tags: Vec<String>,
    #[sqlx(skip)]
    pub child_count: Option<i64>,
    #[sqlx(skip)]
    pub recursive_item_count: Option<i64>,
    #[sqlx(skip)]
    pub album_count: Option<i64>,
    #[sqlx(skip)]
    pub song_count: Option<i64>,
    #[sqlx(skip)]
    pub movie_count: Option<i64>,
    #[sqlx(skip)]
    pub series_count: Option<i64>,
    #[sqlx(skip)]
    pub unplayed_item_count: Option<i64>,
    /// Share of a series' or season's episodes the user has played, 0-100.
    /// Filled with the user state, like `unplayed_item_count`.
    #[sqlx(skip)]
    pub played_percentage: Option<f64>,
    #[sqlx(skip)]
    pub sources: Option<Vec<Media>>,
    /// The stream addons whose rows [`Media::streams`] may serve, in the
    /// user's priority order. Set by `AddonService::refresh_streams` (or from
    /// `AddonService::stream_scope`); `None` serves every addon's current rows.
    #[sqlx(skip)]
    #[serde(skip)]
    pub stream_scope: Option<std::sync::Arc<[Uuid]>>,
    /// When this source represents a stream group in a filtered result,
    /// holds the group UUID to expose as the client-facing source ID.
    #[sqlx(skip)]
    #[serde(skip)]
    pub group_id: Option<Uuid>,
    /// With `group_id`: the entry is a group's edition ("4K · Extended
    /// Edition"), listed below the groups themselves.
    #[sqlx(skip)]
    #[serde(skip)]
    pub is_edition: bool,
    #[sqlx(skip)]
    pub seasons: Option<Vec<Media>>,
    #[sqlx(skip)]
    pub episodes: Option<Vec<Media>>,
    #[sqlx(skip)]
    pub user_state: Option<super::UserMediaState>,
    #[sqlx(skip)]
    pub relations: Option<Vec<(MediaRelation, Media)>>,
    /// Fields no addon returns any more, written as NULL by
    /// [`Media::upsert`]: the upsert otherwise keeps a stored value for NULL.
    #[sqlx(skip)]
    #[serde(skip)]
    pub cleared: Vec<ClearedField>,
    /// Preloaded direct parent (season, album, channel, etc.). `Arc`, not
    /// `Box`: this gets cloned once per child when fanning out a season's/
    /// series' children (see `process_meta_item_inner`), and a `Box` clone
    /// there deep-copies the whole stub — including any embedded relations —
    /// into every single child instead of sharing one allocation.
    #[sqlx(skip)]
    pub parent: Option<Arc<Media>>,
    /// Preloaded grandparent (series, artist, etc.). See `parent` for why
    /// this is `Arc` rather than `Box`.
    #[sqlx(skip)]
    pub grandparent: Option<Arc<Media>>,
    /// Provider text in other users' languages, written to
    /// `media_translations` by [`Media::upsert`].
    #[sqlx(skip)]
    #[serde(skip)]
    pub translations: Vec<super::TranslatedText>,

    // stream
    #[sqlx(json(nullable))]
    pub stream_info: Option<crate::stream::StreamInfo>,
    #[sqlx(json(nullable))]
    pub probe_data: Option<MediaSourceInfo>,
    #[sqlx(json(nullable))]
    #[serde(skip)]
    pub stream_group_data: Option<StreamGroupData>,

    // collection
    pub promoted: bool,
    // CollectionKind
    pub collection_kind: Option<CollectionKind>,
    pub collection_latest_auto_unplayed: Option<bool>,
    pub collection_latest_sort_digital: Option<bool>,
    /// How many of the first items of the collection's Latest row are
    /// shuffled on every load. `None` or 0: none.
    pub collection_latest_shuffle: Option<i64>,
    // CollectionMediaKind
    pub collection_media_kind: Option<CollectionMediaKind>,
    pub collection_max_items: Option<i64>,
    #[sqlx(json(nullable))]
    pub collection_smart_filter: Option<remux_sdks::remux::CollectionFilter>,
    #[sqlx(json(nullable))]
    pub collection_default_sort: Option<Vec<sdks::remux::ItemSortBy>>,
    #[sqlx(json(nullable))]
    pub collection_default_sort_order: Option<Vec<sdks::remux::SortOrder>>,
    #[sqlx(json(nullable))]
    pub collection_image_config: Option<sdks::remux::CollectionImageConfig>,

    // IPTV / Live TV
    pub live_start: Option<NaiveDateTime>,
    pub live_end: Option<NaiveDateTime>,
    pub tvg_id: Option<String>,
    pub channel_number: Option<i64>,
    /// Whether this channel is shown to clients (true = enabled, false = hidden).
    #[default(true)]
    pub enabled: bool,
    /// User-defined display order for channels. Lower = earlier.
    pub sort_order: Option<i64>,
    /// The channel's position in its provider's list, set by an IPTV import
    /// when the add-on's Channel order is Provider; `None` otherwise. Orders
    /// channels without a `sort_order` ahead of the channel number.
    #[sqlx(default)]
    pub channel_position: Option<i64>,
    /// User-defined name override; takes precedence over `title` for display.
    pub custom_name: Option<String>,
    /// Admin-pinned XMLTV channel id; the guide import uses it instead of
    /// `tvg_id`. Set only by the channel PATCH, never by an import.
    #[sqlx(default)]
    pub guide_id: Option<String>,
    pub program_kind: Option<ProgramKind>,

    // --- playlist ownership ---
    /// User that created this playlist. `None` for non-playlist media.
    pub user_id: Option<Uuid>,
    /// When true, the playlist is visible to all authenticated users.
    #[sqlx(default)]
    pub public: bool,

    // --- field locking ---
    /// When true, no metadata provider may overwrite any field on this item.
    #[sqlx(default)]
    pub is_locked: bool,
    /// Per-field locks; a provider skip a field if it appears here.
    #[sqlx(default)]
    #[sqlx(json)]
    pub locked_fields: Vec<MetadataField>,
}

impl Media {
    pub fn is_group_container(&self) -> bool {
        self.kind == MediaKind::Collection
            && self.collection_media_kind == Some(CollectionMediaKind::Collection)
    }

    pub fn is_field_locked(&self, field: &MetadataField) -> bool {
        self.is_locked
            || self
                .locked_fields
                .contains(field)
    }

    /// Best-effort artist name for a music item: the loaded grandparent row
    /// (`self.grandparent`, set by [`Self::preload_parents`]), then the flat
    /// `external_ids.artist_name` (playlist imports have no artist row), then
    /// the legacy `"by {artist}"` description convention.
    pub fn artist_name(&self) -> Option<&str> {
        self.artist_name_from(
            self.grandparent
                .as_deref()
                .map(|g| {
                    g.title
                        .as_str()
                }),
        )
    }

    /// Best-effort album name for a music item: the loaded parent row
    /// (`self.parent`, set by [`Self::preload_parents`]), then the flat
    /// `external_ids.album_title` (playlist imports have no album row).
    pub fn album_name(&self) -> Option<&str> {
        self.album_name_from(
            self.parent
                .as_deref()
                .map(|p| {
                    p.title
                        .as_str()
                }),
        )
    }

    /// Shared artist-name chain. `parent_title` is the title of the artist row
    /// when one is available; callers that resolve it outside `self.grandparent`
    /// (eclipse fetches the row itself, the lyrics API batch-loads several)
    /// pass it here instead.
    pub(crate) fn artist_name_from<'a>(
        &'a self,
        parent_title: Option<&'a str>,
    ) -> Option<&'a str> {
        parent_title
            .filter(|t| !t.is_empty())
            .or_else(|| {
                self.external_ids
                    .artist_name
                    .as_deref()
            })
            .or_else(|| {
                self.description
                    .as_deref()
                    .and_then(|d| d.strip_prefix("by "))
            })
            .filter(|t| !t.is_empty())
    }

    /// Shared album-name chain; `parent_title` is the loaded album row title.
    pub(crate) fn album_name_from<'a>(
        &'a self,
        parent_title: Option<&'a str>,
    ) -> Option<&'a str> {
        parent_title
            .filter(|t| !t.is_empty())
            .or_else(|| {
                self.external_ids
                    .album_title
                    .as_deref()
            })
            .filter(|t| !t.is_empty())
    }

    /// Canonical "Artist Title" search query for track lookups; falls back to
    /// the bare title when no artist is known. Requires parents preloaded via
    /// [`Self::preload_parents`] (or the flat fallback names on the track).
    pub fn track_search_query(&self) -> String {
        self.track_search_query_from(
            self.grandparent
                .as_deref()
                .map(|g| {
                    g.title
                        .as_str()
                }),
        )
    }

    /// Same as [`Self::track_search_query`] but takes the artist row title when
    /// the caller resolved it externally (eclipse fetches the row itself).
    pub fn track_search_query_from(&self, artist_title: Option<&str>) -> String {
        match self.artist_name_from(artist_title) {
            Some(artist) => format!("{} {}", artist, self.title),
            None => self
                .title
                .clone(),
        }
    }

    /// Deezer search query that pins the artist and kind so a title-only match
    /// can't resolve to the wrong artist's track/album.
    pub fn deezer_search_query(&self, kind: &str) -> String {
        match self.artist_name() {
            Some(artist) => format!(
                "artist:\"{}\" {kind}:\"{}\"",
                artist.replace('"', ""),
                self.title
                    .replace('"', ""),
            ),
            None => self
                .title
                .clone(),
        }
    }

    /// Batch-load parent and grandparent `Media` records (with images) for tracks,
    /// albums, episodes, seasons, and TV programs, storing them as `self.parent` /
    /// `self.grandparent`. The API layer reads titles and image tags from those
    /// preloaded records instead of from flat denormalised fields.
    pub async fn preload_parents(db: &SqlitePool, records: &mut [Self]) {
        let ids_needed: Vec<Uuid> = records
            .iter()
            .filter(|m| {
                matches!(
                    m.kind,
                    MediaKind::Track
                        | MediaKind::Album
                        | MediaKind::Episode
                        | MediaKind::Season
                        | MediaKind::TvProgram
                )
            })
            .flat_map(|m| {
                [m.parent_id, m.grandparent_id]
                    .into_iter()
                    .flatten()
            })
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();

        if ids_needed.is_empty() {
            return;
        }

        // Lightweight fetch: only the columns the API layer needs from parent records.
        struct ParentRow {
            id: Uuid,
            title: String,
            kind: MediaKind,
            channel_number: Option<i64>,
            external_ids: ExternalIds,
        }

        let mut parent_map: HashMap<Uuid, ParentRow> = HashMap::new();
        for chunk in ids_needed.chunks(500) {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT id, title, kind, channel_number, external_ids FROM media WHERE id IN (",
            );
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id);
            }
            qb.push(")");
            if let Ok(rows) = qb
                .build()
                .fetch_all(db)
                .await
            {
                parent_map.extend(
                    rows.into_iter()
                        .filter_map(|r| {
                            let id: Option<Uuid> = r.get(0);
                            let title: Option<String> = r.get(1);
                            let kind: Option<MediaKind> = r.get(2);
                            let channel_number: Option<i64> = r.get(3);
                            let external_ids: ExternalIds = r
                                .try_get::<Option<String>, _>(4)
                                .ok()
                                .flatten()
                                .and_then(|s| serde_json::from_str(&s).ok())
                                .unwrap_or_default();
                            id.zip(title)
                                .zip(kind)
                                .map(|((id, title), kind)| {
                                    (
                                        id,
                                        ParentRow {
                                            id,
                                            title,
                                            kind,
                                            channel_number,
                                            external_ids,
                                        },
                                    )
                                })
                        }),
                );
            }
        }

        if parent_map.is_empty() {
            return;
        }

        let mut parent_images =
            super::image::MediaImage::get_for_media_ids(db, &ids_needed)
                .await
                .unwrap_or_default();

        // One stub per parent, shared by every record that points at it: a
        // season's parent and grandparent are the same series, and a page of
        // episodes shares one season and one series. Handing each parent's
        // images out once (by removing them) left every later record with an
        // image-less series stub, so seasons and most episodes went out
        // without `SeriesPrimaryImageTag` and clients could not fall back to
        // the series poster.
        let stubs: HashMap<Uuid, Arc<Media>> = parent_map
            .into_iter()
            .map(|(id, row)| {
                let mut m = Media::default();
                m.id = row.id;
                m.title = row.title;
                m.kind = row.kind;
                m.channel_number = row.channel_number;
                m.external_ids = row.external_ids;
                m.images = parent_images
                    .remove(&id)
                    .unwrap_or_default();
                (id, Arc::new(m))
            })
            .collect();

        for media in records.iter_mut() {
            if !matches!(
                media.kind,
                MediaKind::Track
                    | MediaKind::Album
                    | MediaKind::Episode
                    | MediaKind::Season
                    | MediaKind::TvProgram
            ) {
                continue;
            }

            if let Some(stub) = media
                .parent_id
                .and_then(|pid| stubs.get(&pid))
            {
                media.parent = Some(stub.clone());
            }

            // For episodes grandparent_id points to the series;
            // fall back to parent_id for episodes with a flat hierarchy.
            let gp_id = match media.kind {
                MediaKind::Episode => media
                    .grandparent_id
                    .or(media.parent_id),
                _ => media.grandparent_id,
            };
            if let Some(stub) = gp_id.and_then(|gid| stubs.get(&gid)) {
                media.grandparent = Some(stub.clone());
            }
        }
    }

    /// Fill `runtime` for Playlist rows from the summed runtime of their
    /// member items, and for Album/Artist rows from the summed runtime of
    /// their child tracks. Jellyfin reports playlist/album/artist duration
    /// (`RunTimeTicks`) computed from child items; Remux stores no runtime of
    /// its own on those rows, so clients like Feishin end up with NaN when the
    /// field is absent from the serialized DTO ("0 seconds" headers).
    pub async fn preload_playlist_runtimes(db: &SqlitePool, records: &mut [Self]) {
        let playlist_ids: Vec<Uuid> = records
            .iter()
            .filter(|m| {
                m.kind == MediaKind::Playlist
                    && m.runtime
                        .is_none()
            })
            .map(|m| m.id)
            .collect();
        let album_ids: Vec<Uuid> = records
            .iter()
            .filter(|m| {
                m.kind == MediaKind::Album
                    && m.runtime
                        .is_none()
            })
            .map(|m| m.id)
            .collect();
        let artist_ids: Vec<Uuid> = records
            .iter()
            .filter(|m| {
                m.kind == MediaKind::Artist
                    && m.runtime
                        .is_none()
            })
            .map(|m| m.id)
            .collect();
        if playlist_ids.is_empty() && album_ids.is_empty() && artist_ids.is_empty() {
            return;
        }

        let mut runtime_map: std::collections::HashMap<Uuid, i64> = Default::default();

        for chunk in playlist_ids.chunks(SQLITE_VAR_LIMIT) {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT mr.left_media_id, SUM(m.runtime) FROM media_relations mr JOIN media m ON m.id = mr.right_media_id WHERE mr.role = 'playlist' AND mr.left_media_id IN (",
            );
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id);
            }
            qb.push(") GROUP BY mr.left_media_id");

            match qb
                .build()
                .fetch_all(db)
                .await
            {
                Ok(rows) => {
                    for row in rows {
                        let pid: Uuid = row.get(0);
                        let total: Option<i64> = row.get(1);
                        if let Some(runtime) = total {
                            runtime_map.insert(pid, runtime);
                        }
                    }
                }
                Err(e) => {
                    warn!("failed to preload playlist runtimes: {e}");
                }
            }
        }

        for chunk in album_ids.chunks(SQLITE_VAR_LIMIT) {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT parent_id, SUM(runtime) FROM media WHERE kind = 'track' AND parent_id IN (",
            );
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id);
            }
            qb.push(") GROUP BY parent_id");

            match qb
                .build()
                .fetch_all(db)
                .await
            {
                Ok(rows) => {
                    for row in rows {
                        let pid: Uuid = row.get(0);
                        let total: Option<i64> = row.get(1);
                        if let Some(runtime) = total {
                            runtime_map.insert(pid, runtime);
                        }
                    }
                }
                Err(e) => {
                    warn!("failed to preload album runtimes: {e}");
                }
            }
        }

        for chunk in artist_ids.chunks(SQLITE_VAR_LIMIT) {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT grandparent_id, SUM(runtime) FROM media WHERE kind = 'track' AND grandparent_id IN (",
            );
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id);
            }
            qb.push(") GROUP BY grandparent_id");

            match qb
                .build()
                .fetch_all(db)
                .await
            {
                Ok(rows) => {
                    for row in rows {
                        let pid: Uuid = row.get(0);
                        let total: Option<i64> = row.get(1);
                        if let Some(runtime) = total {
                            runtime_map.insert(pid, runtime);
                        }
                    }
                }
                Err(e) => {
                    warn!("failed to preload artist runtimes: {e}");
                }
            }
        }

        for media in records.iter_mut() {
            if let Some(runtime) = runtime_map.get(&media.id) {
                media.runtime = Some(*runtime);
            }
        }
    }

    /// Build a minimal Media stub with just id and title — used when preloaded
    /// parent/grandparent data is constructed inline rather than fetched from DB.
    pub fn stub(id: Uuid, title: impl Into<String>) -> Arc<Self> {
        let mut m = Self::default();
        m.id = id;
        m.title = title.into();
        Arc::new(m)
    }

    pub fn parse_smart_filter(&self) -> Option<&remux_sdks::remux::CollectionFilter> {
        self.collection_smart_filter
            .as_ref()
    }

    pub fn is_remote_url(&self) -> bool {
        matches!(
            self.stream_info
                .as_ref()
                .map(|si| &si.descriptor),
            Some(crate::stream::StreamDescriptor::Http { .. })
        )
    }

    /// On-demand subtitle extraction reads the whole file, so it only runs for
    /// sources whose OpenDAL addon has opted in.
    pub async fn allows_subtitle_extraction(&self, db: &SqlitePool) -> bool {
        let Some(addon_id) = self
            .stream_info
            .as_ref()
            .and_then(|si| {
                si.addon_id
                    .or_else(|| {
                        si.descriptor
                            .addon_id()
                    })
            })
        else {
            return false;
        };
        crate::addons::Addon::get(db, addon_id)
            .await
            .ok()
            .flatten()
            .is_some_and(|a| a.subtitle_extraction)
    }

    pub fn media_source_protocol(&self) -> &'static str {
        if self.is_remote_url() { "Http" } else { "File" }
    }
}

// #[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
// pub struct SqlBool(pub bool);

// impl From<i32> for SqlBool {
//     fn from(value: i32) -> Self {
//         match value {
//             0 => Self(false),
//             1 => Self(true),
//             _ => panic!("invalid boolean value {value}"),
//         }
//     }
// }

#[derive(Error, Debug)]
pub enum MediaError {
    #[error("Invalid media: {0}")]
    ValidationError(String),
}

// `json_extract` returns SQLite's INTEGER storage class for a numeric JSON
// value — comparing that against a TEXT-bound '123' never matches (SQLite
// doesn't coerce across storage classes in a bare `=`), so integer-valued
// fields must bind as an integer, not a stringified one. Used by
// `Media::find_by_external_ids` and `Media::resolve_ambiguous_external_id`;
// `Media::dedupe_by_identity` hashes it as a group key.
#[derive(Clone, PartialEq, Eq, Hash)]
enum IdValue {
    Text(String),
    Int(i64),
}

impl Media {
    /// Series with in-progress episodes, including those outside the requested page.
    pub async fn resumable_series_ids(
        db: &SqlitePool,
        user_id: Uuid,
    ) -> Result<std::collections::HashSet<Uuid>> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT m.grandparent_id FROM user_media_state ums \
             JOIN media m ON m.id = ums.media_id \
             WHERE ums.user_id = ? AND ums.playback_position > 0 \
             AND m.grandparent_id IS NOT NULL",
        )
        .bind(user_id)
        .fetch_all(db)
        .await?;
        Ok(ids
            .into_iter()
            .collect())
    }

    pub fn is_live(&self) -> bool {
        self.kind
            .is_live_tv()
    }

    pub fn is_track(&self) -> bool {
        self.kind == MediaKind::Track
    }

    /// The last probe found an HLS playlist, which a URL need not show: a
    /// relay such as Dispatcharr redirects its channel URL to one.
    pub fn probes_as_hls(&self) -> bool {
        self.probe_data
            .as_ref()
            .and_then(|probe| {
                probe
                    .container
                    .as_ref()
            })
            .is_some_and(|container| container.is_hls_input())
    }

    pub fn full_title(&self) -> String {
        match self.kind {
            MediaKind::Episode | MediaKind::TvProgram => {
                let show = self
                    .grandparent
                    .as_deref()
                    .map(|g| {
                        g.title
                            .as_str()
                    })
                    .unwrap_or_default();
                match (show.is_empty(), self.parent_idx, self.idx) {
                    (false, Some(s), Some(e)) => {
                        format!("{} S{:02}E{:02} - {}", show, s, e, self.title)
                    }
                    (false, _, _) => format!("{} - {}", show, self.title),
                    (true, Some(s), Some(e)) => {
                        format!("S{:02}E{:02} - {}", s, e, self.title)
                    }
                    _ => self
                        .title
                        .clone(),
                }
            }
            MediaKind::Track => {
                let artist = self
                    .artist_name()
                    .unwrap_or_default();
                if artist.is_empty() {
                    self.title
                        .clone()
                } else {
                    format!("{} - {}", artist, self.title)
                }
            }
            _ => self
                .title
                .clone(),
        }
    }

    pub fn media_id_raw(&self) -> super::MediaIdRaw {
        super::MediaIdRaw {
            kind: self
                .kind
                .clone(),
            external_ids: self
                .external_ids
                .clone(),
            season: match self.kind {
                MediaKind::Season => self.idx,
                MediaKind::Episode => self.parent_idx,
                _ => None,
            },
            episode: if self.kind == MediaKind::Episode {
                self.idx
            } else {
                None
            },
        }
    }

    /// `media_id_raw`, but for Season/Episode substitutes `ancestor_ext` (the
    /// grandparent series' `external_ids`) in place of the row's own —
    /// which for Season/Episode is normally empty (`custom_stremio_type`
    /// aside), so leaving it as-is would let "Season 1" of two unrelated
    /// shows collide on the same identity. Pass `None` when the ancestor
    /// can't be loaded; the result then falls back to `media_id_raw()`.
    ///
    /// Used exclusively for identity-based `user_media_state` reattachment
    /// (`UserMediaState::get_or_new` / `remap_orphaned_for`), not for
    /// dedup — Season/Episode rows are never deduped against each other,
    /// their ids are minted deterministically via `season_id`/`episode_id`.
    pub fn identity_raw(
        &self,
        ancestor_ext: Option<&ExternalIds>,
    ) -> super::MediaIdRaw {
        let mut raw = self.media_id_raw();
        if matches!(self.kind, MediaKind::Season | MediaKind::Episode) {
            if let Some(ext) = ancestor_ext {
                raw.external_ids = ext.clone();
            }
        }
        raw
    }

    /// All Stremio-formatted IDs this item could be requested under. Convenience wrapper
    /// over `ExternalIds::candidate_ids` that maps Season/Episode index fields correctly.
    pub fn candidate_ids(&self, grandparent_ext: Option<&ExternalIds>) -> Vec<String> {
        let season = match self.kind {
            MediaKind::Season => self.idx,
            MediaKind::Episode => self.parent_idx,
            _ => None,
        };
        let episode = if self.kind == MediaKind::Episode {
            self.idx
        } else {
            None
        };
        self.external_ids
            .candidate_ids(&self.kind, season, episode, grandparent_ext)
    }

    /// Returns the grandparent `Media`, loading and caching it from the DB if not already set.
    /// Returns `None` when this item has no `grandparent_id`.
    pub async fn grandparent(
        &mut self,
        db: &SqlitePool,
    ) -> Result<Option<&Self>, sqlx::Error> {
        if self
            .grandparent
            .is_none()
        {
            if let Some(gp_id) = self.grandparent_id {
                if let Some(gp) = Self::get_by_id(db, &gp_id).await? {
                    self.grandparent = Some(Arc::new(gp));
                }
            }
        }
        Ok(self
            .grandparent
            .as_deref())
    }

    pub fn get_image(&self, kind: ImageKind) -> Option<&str> {
        self.images
            .get_path(kind)
    }

    pub fn set_image(&mut self, kind: ImageKind, url: String) {
        let media_id = self.id;
        let vec = match kind {
            ImageKind::Primary => {
                &mut self
                    .images
                    .primary
            }
            ImageKind::Backdrop => {
                &mut self
                    .images
                    .backdrop
            }
            ImageKind::Logo => {
                &mut self
                    .images
                    .logo
            }
            ImageKind::Thumb => {
                &mut self
                    .images
                    .thumb
            }
        };
        if let Some(existing) = vec
            .iter_mut()
            .find(|i| i.image_index == 0)
        {
            existing.path = url;
        } else {
            vec.push(MediaImage {
                id: Uuid::new_v4(),
                media_id,
                image_type: kind.to_string(),
                image_index: 0,
                path: url,
                width: None,
                height: None,
                ..Default::default()
            });
        }
    }

    /// Whether the given user may delete media items.
    pub fn can_delete(user: &super::User) -> bool {
        user.is_admin
    }

    pub fn is_promoted(&self) -> bool {
        self.promoted
    }

    pub fn validate(&self) -> Result<(), MediaError> {
        if matches!(self.kind, MediaKind::Season | MediaKind::Episode)
            && self
                .idx
                .is_none()
        {
            return Err(MediaError::ValidationError(format!(
                "{:?} requires an index number",
                self.kind
            )));
        }

        let missing = match self.kind {
            MediaKind::Season | MediaKind::Episode => self
                .grandparent_id
                .is_none()
                .then_some("grandparent_id"),
            MediaKind::Artist => (self
                .external_ids
                .deezer_artist
                .is_none()
                && self
                    .external_ids
                    .custom_stremio_id
                    .is_none())
            .then_some("deezer_artist"),
            MediaKind::Album => (self
                .external_ids
                .deezer_album
                .is_none()
                && self
                    .external_ids
                    .youtube_id
                    .is_none()
                && self
                    .external_ids
                    .custom_stremio_id
                    .is_none())
            .then_some("deezer_album or youtube_id"),
            MediaKind::Track => (self
                .external_ids
                .deezer_track
                .is_none()
                && self
                    .external_ids
                    .youtube_id
                    .is_none()
                && self
                    .external_ids
                    .custom_stremio_id
                    .is_none())
            .then_some("deezer_track or youtube_id"),
            _ => None,
        };

        if let Some(field) = missing {
            return Err(MediaError::ValidationError(format!(
                "{:?} requires {field}",
                self.kind
            )));
        }

        if matches!(self.kind, MediaKind::Movie | MediaKind::Series)
            && self
                .media_id_raw()
                .canonical()
                .is_none()
        {
            return Err(MediaError::ValidationError(format!(
                "{:?} '{}' has no canonical external ID",
                self.kind, self.title,
            )));
        }
        if self.kind == MediaKind::Person {
            if let Some(tmdb_id) = self
                .external_ids
                .tmdb
            {
                let expected = crate::common::stable_media_uuid(
                    &MediaKind::Person,
                    &tmdb_id.to_string(),
                );
                if expected != self.id {
                    return Err(MediaError::ValidationError(format!(
                        "Person '{}' UUID mismatch: id={} expected={}",
                        self.title, self.id, expected
                    )));
                }
            }
        }

        Ok(())
    }

    /// Brings the trailer rows of `owners` in line with their direct trailers:
    /// writes the current ones and deletes those no longer listed. An owner
    /// written without trailers (`None`) keeps its rows.
    async fn sync_trailer_rows(db: &sqlx::SqlitePool, owners: &[&Media]) -> Result<()> {
        let owners: Vec<&Media> = owners
            .iter()
            .copied()
            .filter(|m| {
                m.trailers
                    .is_some()
                    && m.kind != MediaKind::Trailer
            })
            .collect();
        for chunk in owners.chunks(400) {
            let rows: Vec<Media> = chunk
                .iter()
                .flat_map(|owner| {
                    owner
                        .trailers
                        .iter()
                        .flatten()
                        .filter_map(|t| t.row(owner))
                })
                .collect();
            if rows.is_empty() {
                // Most owners never had a direct trailer: check with a read
                // before taking the write lock for a delete of nothing.
                let mut qb = sqlx::QueryBuilder::new(
                    "SELECT EXISTS (SELECT 1 FROM media WHERE kind = 'trailer' AND parent_id IN (",
                );
                let mut sep = qb.separated(", ");
                for owner in chunk {
                    sep.push_bind(owner.id);
                }
                qb.push("))");
                let any: bool = qb
                    .build_query_scalar()
                    .fetch_one(db)
                    .await?;
                if !any {
                    continue;
                }
            } else {
                Box::pin(Self::upsert(db, &rows)).await?;
            }
            let mut qb = sqlx::QueryBuilder::new(
                "DELETE FROM media WHERE kind = 'trailer' AND parent_id IN (",
            );
            let mut sep = qb.separated(", ");
            for owner in chunk {
                sep.push_bind(owner.id);
            }
            qb.push(")");
            if !rows.is_empty() {
                qb.push(" AND id NOT IN (");
                let mut sep = qb.separated(", ");
                for row in &rows {
                    sep.push_bind(row.id);
                }
                qb.push(")");
            }
            qb.build()
                .execute(db)
                .await?;
        }
        Ok(())
    }

    /// The trailer rows of `owner`, by name like Jellyfin's local trailers.
    pub async fn trailer_rows(
        db: &sqlx::SqlitePool,
        owner: &Uuid,
    ) -> Result<Vec<Media>> {
        Ok(sqlx::query_as::<_, Media>(
            "SELECT * FROM media WHERE kind = 'trailer' AND parent_id = ? ORDER BY title",
        )
        .bind(owner)
        .fetch_all(db)
        .await?)
    }

    pub async fn save(&mut self, db: &sqlx::SqlitePool) -> Result<()> {
        self.validate()?;
        let updated_at = Utc::now().naive_utc();

        sqlx::query(
        r#"
        INSERT INTO media (
            id, title, kind, parent_id, idx, released_at, runtime,
            rating_critic, rating_audience, description, trailers, stream_info, probe_data, promoted, collection_kind, collection_media_kind, collection_max_items,
            external_ids, external_ratings, created_at, updated_at, certification, certification_age, parent_idx,
            live_start, live_end, tvg_id, channel_number, enabled, sort_order, custom_name, digital_released_at, status, refreshed_at, grandparent_id,
            collection_smart_filter, country, program_kind, collection_latest_auto_unplayed, collection_latest_sort_digital,
            collection_default_sort, collection_default_sort_order, collection_image_config,
            original_language, is_locked, locked_fields, album_kind, end_date,
            user_id, public, channel_position, collection_latest_shuffle
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28, $29, $30, $31, $32, $33, $34, $35, $36, $37, $38, $39, $40, $41, $42, $43, $44, $45, $46, $47, $48, $49, $50, $51, $52)
        ON CONFLICT (id) DO UPDATE SET
            title = excluded.title,
            kind = excluded.kind,
            idx = COALESCE(excluded.idx, media.idx),
            released_at = COALESCE(excluded.released_at, media.released_at),
            digital_released_at = COALESCE(excluded.digital_released_at, media.digital_released_at),
            runtime = COALESCE(excluded.runtime, media.runtime),
            rating_critic = COALESCE(excluded.rating_critic, media.rating_critic),
            rating_audience = COALESCE(excluded.rating_audience, media.rating_audience),
            description = COALESCE(excluded.description, media.description),
            trailers = COALESCE(excluded.trailers, media.trailers),
            stream_info = COALESCE(excluded.stream_info, media.stream_info),
            probe_data = COALESCE(excluded.probe_data, media.probe_data),
            grandparent_id = excluded.grandparent_id,
            -- Widened, not replaced: a write that resolved no ids of its own
            -- omits them (`skip_serializing_none`), and must not drop ids
            -- another one has since resolved. See `widen_external_ids`.
            external_ids = json_patch(
                CASE WHEN json_valid(media.external_ids)
                     THEN media.external_ids ELSE '{}' END,
                excluded.external_ids
            ),
            external_ratings = COALESCE(excluded.external_ratings, media.external_ratings),
            promoted = excluded.promoted,
            collection_kind = excluded.collection_kind,
            collection_media_kind = excluded.collection_media_kind,
            collection_max_items = excluded.collection_max_items,
            collection_smart_filter = excluded.collection_smart_filter,
            collection_latest_auto_unplayed = excluded.collection_latest_auto_unplayed,
            collection_latest_sort_digital = excluded.collection_latest_sort_digital,
            collection_latest_shuffle = excluded.collection_latest_shuffle,
            collection_default_sort = excluded.collection_default_sort,
            collection_default_sort_order = excluded.collection_default_sort_order,
            collection_image_config = COALESCE(excluded.collection_image_config, media.collection_image_config),
            country = COALESCE(excluded.country, media.country),
            updated_at = excluded.updated_at,
            certification = excluded.certification,
            certification_age = excluded.certification_age,
            parent_idx = COALESCE(excluded.parent_idx, media.parent_idx),
            live_start = excluded.live_start,
            live_end = excluded.live_end,
            tvg_id = excluded.tvg_id,
            channel_number = excluded.channel_number,
            channel_position = excluded.channel_position,
            enabled = excluded.enabled,
            sort_order = excluded.sort_order,
            custom_name = excluded.custom_name,
            status = COALESCE(excluded.status, media.status),
            refreshed_at = COALESCE(excluded.refreshed_at, media.refreshed_at),
            program_kind = excluded.program_kind,
            original_language = COALESCE(excluded.original_language, media.original_language),
            is_locked = excluded.is_locked,
            locked_fields = excluded.locked_fields,
            album_kind = COALESCE(excluded.album_kind, media.album_kind),
            end_date = COALESCE(excluded.end_date, media.end_date),
            user_id = COALESCE(excluded.user_id, media.user_id),
            public = excluded.public
        "#,
        )
        .bind(self.id)
        .bind(&self.title)
        .bind(&self.kind)
        .bind(self.parent_id)
        .bind(self.idx)
        .bind(self.released_at)
        .bind(self.runtime)
        .bind(self.rating_critic)
        .bind(self.rating_audience)
        .bind(&self.description)
        .bind(sqlx::types::Json(&self.trailers))
        .bind(sqlx::types::Json(&self.stream_info))
        .bind(self.probe_data.as_ref().map(sqlx::types::Json))
        .bind(self.promoted)
        .bind(&self.collection_kind)
        .bind(&self.collection_media_kind)
        .bind(self.collection_max_items)
        .bind(sqlx::types::Json(&self.external_ids))
        .bind(sqlx::types::Json(&self.external_ratings))
        .bind(self.created_at)
        .bind(updated_at)
        .bind(&self.certification)
        .bind(self.certification_age)
        .bind(self.parent_idx)
        .bind(self.live_start)
        .bind(self.live_end)
        .bind(&self.tvg_id)
        .bind(self.channel_number)
        .bind(self.enabled)
        .bind(self.sort_order)
        .bind(&self.custom_name)
        .bind(self.digital_released_at)
        .bind(&self.status)
        .bind(self.refreshed_at)
        .bind(self.grandparent_id)
        .bind(sqlx::types::Json(&self.collection_smart_filter))
        .bind(self.country.as_deref().map(normalize_country_alpha2))
        .bind(&self.program_kind)
        .bind(self.collection_latest_auto_unplayed)
        .bind(self.collection_latest_sort_digital)
        .bind(sqlx::types::Json(&self.collection_default_sort))
        .bind(sqlx::types::Json(&self.collection_default_sort_order))
        .bind(sqlx::types::Json(&self.collection_image_config))
        .bind(&self.original_language)
        .bind(self.is_locked)
        .bind(sqlx::types::Json(&self.locked_fields))
        .bind(&self.album_kind)
        .bind(self.end_date)
        .bind(self.user_id)
        .bind(self.public)
        .bind(self.channel_position)
        .bind(self.collection_latest_shuffle)
        .execute(db)
        .await?;

        MediaImage::sync_from_media(db, self.id, &self.images)
            .await
            .ok();
        if let Err(e) = Self::sync_trailer_rows(db, &[self]).await {
            warn!(error = %e, id = %self.id, "failed to sync trailer rows");
        }

        Ok(())
    }

    /// Widen `external_ids` with `patch`, without touching any other column.
    ///
    /// Merged in SQL, not from the caller's snapshot: two lookups enriching one
    /// item would otherwise fill different ids and the later write erase the
    /// earlier. Stored ids win, as in [`ExternalIds::merge`] with
    /// `replace: false`, so enrichment only ever adds. The stored side is the
    /// merge patch here, so its nulls are dropped first: a null in a patch
    /// deletes the key rather than leaving it, which would erase the very id
    /// being added. Invalid JSON is treated as empty. Either repairs the row
    /// rather than failing the write.
    pub async fn widen_external_ids(
        db: &sqlx::SqlitePool,
        id: &Uuid,
        patch: &ExternalIds,
    ) -> Result<Option<ExternalIds>> {
        let merged: Option<sqlx::types::Json<ExternalIds>> = sqlx::query_scalar(
            "UPDATE media \
             SET external_ids = json_patch( \
                     ?1, \
                     json_patch('{}', CASE WHEN json_valid(external_ids) \
                                           THEN external_ids ELSE '{}' END) \
                 ), \
                 updated_at = ?2 \
             WHERE id = ?3 \
             RETURNING external_ids",
        )
        .bind(sqlx::types::Json(patch))
        .bind(Utc::now().naive_utc())
        .bind(id)
        .fetch_optional(db)
        .await?;
        Ok(merged.map(|j| j.0))
    }

    /// Invalidate the probe cache for a media source (e.g. after its URL changes).
    pub async fn clear_probe_data(db: &sqlx::SqlitePool, id: &Uuid) -> Result<()> {
        sqlx::query("UPDATE media SET probe_data = NULL WHERE id = ?1")
            .bind(id)
            .execute(db)
            .await?;
        Ok(())
    }

    /// Clear a description `save` would keep: it keeps the stored one over NULL.
    pub async fn clear_description(db: &sqlx::SqlitePool, id: &Uuid) -> Result<()> {
        sqlx::query("UPDATE media SET description = NULL WHERE id = ?1")
            .bind(id)
            .execute(db)
            .await?;
        Ok(())
    }

    pub async fn save_probe_data(
        db: &sqlx::SqlitePool,
        id: &Uuid,
        probe: &crate::api::MediaSourceInfo,
    ) -> Result<()> {
        sqlx::query("UPDATE media SET probe_data = ?1 WHERE id = ?2")
            .bind(sqlx::types::Json(probe))
            .bind(id)
            .execute(db)
            .await?;
        Ok(())
    }

    pub async fn save_stream_video_hash(
        db: &sqlx::SqlitePool,
        id: &Uuid,
        video_hash: &str,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE media \
             SET stream_info = json_set(stream_info, '$.video_hash', ?1) \
             WHERE id = ?2 AND stream_info IS NOT NULL AND json_valid(stream_info)",
        )
        .bind(video_hash)
        .bind(id)
        .execute(db)
        .await?;
        Ok(())
    }

    pub async fn insert(db: &sqlx::SqlitePool, items: &[Self]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }

        let mut tx = db
            .begin()
            .await?;
        sqlx::query("PRAGMA defer_foreign_keys = ON")
            .execute(&mut *tx)
            .await?;

        for chunk in items.chunks(CHUNK_SIZE) {
            let mut query_builder = sqlx::QueryBuilder::new(
            "INSERT INTO media (
                id, title, kind, parent_id, idx, released_at, runtime,
                rating_critic, rating_audience, description, trailers, stream_info, probe_data, promoted, collection_kind, collection_media_kind,
                external_ids, external_ratings, created_at, updated_at, certification, certification_age, parent_idx,
                live_start, live_end, tvg_id, channel_number, channel_position, enabled, sort_order, custom_name, digital_released_at, status, grandparent_id, country, program_kind, collection_latest_auto_unplayed, collection_latest_sort_digital,
                collection_default_sort, collection_default_sort_order,
                original_language, is_locked, locked_fields, album_kind, end_date
            )",
        );
            for item in chunk {
                item.validate()?;
            }
            query_builder.push_values(chunk.iter(), |mut b, item| {
                b.push_bind(&item.id)
                    .push_bind(&item.title)
                    .push_bind(&item.kind)
                    .push_bind(&item.parent_id)
                    .push_bind(&item.idx)
                    .push_bind(&item.released_at)
                    .push_bind(&item.runtime)
                    .push_bind(&item.rating_critic)
                    .push_bind(&item.rating_audience)
                    .push_bind(&item.description)
                    .push_bind(sqlx::types::Json(&item.trailers))
                    .push_bind(sqlx::types::Json(&item.stream_info))
                    .push_bind(
                        item.probe_data
                            .as_ref()
                            .map(sqlx::types::Json),
                    )
                    .push_bind(&item.promoted)
                    .push_bind(&item.collection_kind)
                    .push_bind(&item.collection_media_kind)
                    .push_bind(sqlx::types::Json(&item.external_ids))
                    .push_bind(sqlx::types::Json(&item.external_ratings))
                    .push_bind(&item.created_at)
                    .push_bind(Utc::now())
                    .push_bind(&item.certification)
                    .push_bind(&item.certification_age)
                    .push_bind(&item.parent_idx)
                    .push_bind(&item.live_start)
                    .push_bind(&item.live_end)
                    .push_bind(&item.tvg_id)
                    .push_bind(&item.channel_number)
                    .push_bind(&item.channel_position)
                    .push_bind(&item.enabled)
                    .push_bind(&item.sort_order)
                    .push_bind(&item.custom_name)
                    .push_bind(&item.digital_released_at)
                    .push_bind(&item.status)
                    .push_bind(&item.grandparent_id)
                    .push_bind(
                        item.country
                            .as_deref()
                            .map(normalize_country_alpha2),
                    )
                    .push_bind(&item.program_kind)
                    .push_bind(&item.collection_latest_auto_unplayed)
                    .push_bind(&item.collection_latest_sort_digital)
                    .push_bind(sqlx::types::Json(&item.collection_default_sort))
                    .push_bind(sqlx::types::Json(&item.collection_default_sort_order))
                    .push_bind(&item.original_language)
                    .push_bind(&item.is_locked)
                    .push_bind(sqlx::types::Json(&item.locked_fields))
                    .push_bind(&item.album_kind)
                    .push_bind(&item.end_date);
            });

            query_builder.push(" ON CONFLICT DO NOTHING");

            query_builder
                .build()
                .execute(&mut *tx)
                .await?;
        }

        tx.commit()
            .await?;
        Ok(())
    }

    /// Give songs that are in the library already the title, track and disc number of
    /// `tracks`. Everything else, and a title that a user locked, stays. Returns how
    /// many songs changed.
    pub async fn update_track_names(
        db: &sqlx::SqlitePool,
        tracks: &[Self],
    ) -> Result<u64> {
        const TITLE: &str = "CASE WHEN EXISTS (SELECT 1 FROM json_each(COALESCE(media.locked_fields, '[]')) WHERE value = 'Name') \
             THEN media.title ELSE v.column2 END";
        let mut changed = 0;
        // 4 bind params a row.
        for chunk in tracks.chunks(SQLITE_VAR_LIMIT / 4) {
            let mut qb = sqlx::QueryBuilder::new(format!(
                "UPDATE media SET title = {TITLE}, idx = v.column3, parent_idx = v.column4, \
                 updated_at = CURRENT_TIMESTAMP FROM (",
            ));
            qb.push_values(chunk, |mut b, track| {
                b.push_bind(track.id)
                    .push_bind(&track.title)
                    .push_bind(track.idx)
                    .push_bind(track.parent_idx);
            });
            qb.push(format!(
                ") AS v WHERE media.id = v.column1 AND NOT media.is_locked \
                 AND (media.title, media.idx, media.parent_idx) IS NOT ({TITLE}, v.column3, v.column4)",
            ));
            changed += qb
                .build()
                .execute(db)
                .await?
                .rows_affected();
        }
        Ok(changed)
    }

    pub async fn upsert(db: &sqlx::SqlitePool, items: &[Self]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }

        let items: Vec<Self> = items
            .iter()
            .filter(|item| match item.validate() {
                Ok(()) => true,
                Err(e) => {
                    error!(
                        error = %e,
                        id = %item.id,
                        kind = ?item.kind,
                        title = %item.title,
                        "skipping invalid media item"
                    );
                    false
                }
            })
            .cloned()
            .collect();

        if items.is_empty() {
            return Ok(());
        }

        let now = chrono::Utc::now().naive_utc();

        for chunk in items.chunks(CHUNK_SIZE) {
            let _permit = DB_WRITE_SEMAPHORE
                .acquire()
                .await
                .unwrap();
            let mut tx = db
                .begin()
                .await?;
            sqlx::query("PRAGMA defer_foreign_keys = ON")
                .execute(&mut *tx)
                .await?;
            let mut query_builder = sqlx::QueryBuilder::new(
            "INSERT INTO media (
                id, title, kind, parent_id, idx, released_at, runtime,
                rating_critic, rating_audience, description, trailers, stream_info, probe_data, promoted, collection_kind, collection_media_kind,
                external_ids, external_ratings, created_at, updated_at, certification, certification_age, parent_idx,
                live_start, live_end, tvg_id, channel_number, channel_position, enabled, sort_order, custom_name, digital_released_at, status, refreshed_at, grandparent_id, country, program_kind, collection_latest_auto_unplayed, collection_latest_sort_digital,
                collection_default_sort, collection_default_sort_order,
                original_language, is_locked, locked_fields, album_kind, end_date
            )",
        );

            query_builder.push_values(chunk.iter(), |mut b, item| {
                b.push_bind(&item.id)
                    .push_bind(&item.title)
                    .push_bind(&item.kind)
                    .push_bind(&item.parent_id)
                    .push_bind(&item.idx)
                    .push_bind(&item.released_at)
                    .push_bind(&item.runtime)
                    .push_bind(&item.rating_critic)
                    .push_bind(&item.rating_audience)
                    .push_bind(&item.description)
                    .push_bind(sqlx::types::Json(&item.trailers))
                    .push_bind(sqlx::types::Json(&item.stream_info))
                    .push_bind(
                        item.probe_data
                            .as_ref()
                            .map(sqlx::types::Json),
                    )
                    .push_bind(&item.promoted)
                    .push_bind(&item.collection_kind)
                    .push_bind(&item.collection_media_kind)
                    .push_bind(sqlx::types::Json(&item.external_ids))
                    .push_bind(sqlx::types::Json(&item.external_ratings))
                    .push_bind(&item.created_at)
                    .push_bind(&now)
                    .push_bind(&item.certification)
                    .push_bind(&item.certification_age)
                    .push_bind(&item.parent_idx)
                    .push_bind(&item.live_start)
                    .push_bind(&item.live_end)
                    .push_bind(&item.tvg_id)
                    .push_bind(&item.channel_number)
                    .push_bind(&item.channel_position)
                    .push_bind(&item.enabled)
                    .push_bind(&item.sort_order)
                    .push_bind(&item.custom_name)
                    .push_bind(&item.digital_released_at)
                    .push_bind(&item.status)
                    .push_bind(&item.refreshed_at)
                    .push_bind(&item.grandparent_id)
                    .push_bind(
                        item.country
                            .as_deref()
                            .map(normalize_country_alpha2),
                    )
                    .push_bind(&item.program_kind)
                    .push_bind(&item.collection_latest_auto_unplayed)
                    .push_bind(&item.collection_latest_sort_digital)
                    .push_bind(sqlx::types::Json(&item.collection_default_sort))
                    .push_bind(sqlx::types::Json(&item.collection_default_sort_order))
                    .push_bind(&item.original_language)
                    .push_bind(&item.is_locked)
                    .push_bind(sqlx::types::Json(&item.locked_fields))
                    .push_bind(&item.album_kind)
                    .push_bind(&item.end_date);
            });

            query_builder.push(
                " ON CONFLICT DO UPDATE SET
                title = excluded.title,
                idx = COALESCE(excluded.idx, media.idx),
                released_at = COALESCE(excluded.released_at, media.released_at),
                digital_released_at = COALESCE(excluded.digital_released_at, media.digital_released_at),
                runtime = COALESCE(excluded.runtime, media.runtime),
                rating_critic = COALESCE(excluded.rating_critic, media.rating_critic),
                rating_audience = COALESCE(excluded.rating_audience, media.rating_audience),
                description = COALESCE(excluded.description, media.description),
                trailers = COALESCE(excluded.trailers, media.trailers),
                stream_info = COALESCE(excluded.stream_info, media.stream_info),
                external_ids = json_patch(
                    CASE WHEN json_valid(media.external_ids)
                         THEN media.external_ids ELSE '{}' END,
                    excluded.external_ids
                ),
                external_ratings = COALESCE(excluded.external_ratings, media.external_ratings),
                probe_data = COALESCE(excluded.probe_data, media.probe_data),
                grandparent_id = excluded.grandparent_id,
                updated_at = excluded.updated_at,
                promoted = excluded.promoted,
                certification = excluded.certification,
                certification_age = excluded.certification_age,
                parent_id = excluded.parent_id,
                parent_idx = COALESCE(excluded.parent_idx, media.parent_idx),
                live_start = excluded.live_start,
                live_end = excluded.live_end,
                tvg_id = excluded.tvg_id,
                channel_number = excluded.channel_number,
                channel_position = excluded.channel_position,
                status = COALESCE(excluded.status, media.status),
                country = COALESCE(excluded.country, media.country),
                refreshed_at = COALESCE(excluded.refreshed_at, media.refreshed_at),
                -- preserve user overrides: only update name/enabled/sort_order if not set by user
                title = CASE WHEN custom_name IS NOT NULL THEN media.title ELSE excluded.title END,
                enabled = CASE WHEN media.id IS NOT NULL THEN media.enabled ELSE excluded.enabled END,
                sort_order = CASE WHEN media.id IS NOT NULL THEN media.sort_order ELSE excluded.sort_order END,
                custom_name = media.custom_name,
                program_kind = excluded.program_kind,
                original_language = COALESCE(excluded.original_language, media.original_language),
                -- preserve user-set locks and image config; never let a provider refresh overwrite them
                is_locked = CASE WHEN media.id IS NOT NULL THEN media.is_locked ELSE excluded.is_locked END,
                locked_fields = CASE WHEN media.id IS NOT NULL THEN media.locked_fields ELSE excluded.locked_fields END,
                collection_image_config = COALESCE(media.collection_image_config, excluded.collection_image_config),
                album_kind = COALESCE(excluded.album_kind, media.album_kind),
                end_date = COALESCE(excluded.end_date, media.end_date)
            -- Skip the write when nothing would change, so a refresh that
            -- finds the same metadata leaves the row, its index entries and
            -- updated_at alone. The right side repeats the values set above.
            -- Columns that always keep the stored value are left out, and so
            -- is refreshed_at: it is written on its own below. Streams and
            -- live TV rows are always written: updated_at is their fetch
            -- stamp, and rows it doesn't move are pruned as stale.
            WHERE media.kind IN ('stream', 'tv_channel', 'tv_program')
               OR (
                media.title, media.idx, media.released_at, media.digital_released_at,
                media.runtime, media.rating_critic, media.rating_audience,
                media.description, media.trailers, media.stream_info,
                media.external_ids, media.external_ratings, media.probe_data,
                media.grandparent_id, media.promoted, media.certification,
                media.certification_age, media.parent_id, media.parent_idx,
                media.live_start, media.live_end, media.tvg_id, media.channel_number,
                media.status, media.country, media.program_kind,
                media.original_language, media.album_kind, media.end_date
               ) IS NOT (
                CASE WHEN media.custom_name IS NOT NULL THEN media.title ELSE excluded.title END,
                COALESCE(excluded.idx, media.idx),
                COALESCE(excluded.released_at, media.released_at),
                COALESCE(excluded.digital_released_at, media.digital_released_at),
                COALESCE(excluded.runtime, media.runtime),
                COALESCE(excluded.rating_critic, media.rating_critic),
                COALESCE(excluded.rating_audience, media.rating_audience),
                COALESCE(excluded.description, media.description),
                COALESCE(excluded.trailers, media.trailers),
                COALESCE(excluded.stream_info, media.stream_info),
                json_patch(
                    CASE WHEN json_valid(media.external_ids)
                         THEN media.external_ids ELSE '{}' END,
                    excluded.external_ids
                ),
                COALESCE(excluded.external_ratings, media.external_ratings),
                COALESCE(excluded.probe_data, media.probe_data),
                excluded.grandparent_id,
                excluded.promoted,
                excluded.certification,
                excluded.certification_age,
                excluded.parent_id,
                COALESCE(excluded.parent_idx, media.parent_idx),
                excluded.live_start,
                excluded.live_end,
                excluded.tvg_id,
                excluded.channel_number,
                COALESCE(excluded.status, media.status),
                COALESCE(excluded.country, media.country),
                excluded.program_kind,
                COALESCE(excluded.original_language, media.original_language),
                COALESCE(excluded.album_kind, media.album_kind),
                COALESCE(excluded.end_date, media.end_date)
               )",
            );

            query_builder
                .build()
                .execute(&mut *tx)
                .await?;

            // refreshed_at moves on every refresh that reached an addon, also
            // when the metadata is the same. Set it alone so such a row keeps
            // its updated_at and index entries. A row written above already
            // has it and matches nothing here.
            let refreshed: Vec<(&Uuid, &NaiveDateTime)> = chunk
                .iter()
                .filter_map(|item| {
                    item.refreshed_at
                        .as_ref()
                        .map(|at| (&item.id, at))
                })
                .collect();
            if !refreshed.is_empty() {
                let mut qb = sqlx::QueryBuilder::new(
                    "UPDATE media SET refreshed_at = v.column2 FROM (",
                );
                qb.push_values(refreshed, |mut b, (id, at)| {
                    b.push_bind(id)
                        .push_bind(at);
                });
                qb.push(
                    ") AS v WHERE media.id = v.column1 \
                     AND media.refreshed_at IS NOT v.column2",
                );
                qb.build()
                    .execute(&mut *tx)
                    .await?;
            }

            let chunk_images: Vec<(Uuid, &MediaImage)> = chunk
                .iter()
                .flat_map(|m| {
                    m.images
                        .iter()
                        .map(move |img| (m.id, img))
                })
                .collect();
            for img_chunk in chunk_images.chunks(500) {
                let mut qb = sqlx::QueryBuilder::new(
                    "INSERT INTO media_images \
                     (id, media_id, image_type, image_index, path, width, height) ",
                );
                qb.push_values(img_chunk.iter(), |mut b, (media_id, img)| {
                    b.push_bind(Uuid::new_v4())
                        .push_bind(media_id)
                        .push_bind(&img.image_type)
                        .push_bind(img.image_index)
                        .push_bind(&img.path)
                        .push_bind(img.width)
                        .push_bind(img.height);
                });
                qb.push(
                    " ON CONFLICT (media_id, image_type, image_index) WHERE language IS NULL \
                     DO UPDATE SET \
                       id = excluded.id, path = excluded.path, \
                       width = excluded.width, height = excluded.height, \
                       valid_days = NULL \
                     WHERE media_images.path LIKE 'http%' \
                       AND media_images.path <> excluded.path",
                );
                qb.build()
                    .execute(&mut *tx)
                    .await?;
            }

            for item in chunk
                .iter()
                .filter(|item| {
                    !item
                        .cleared
                        .is_empty()
                })
            {
                let mut qb = sqlx::QueryBuilder::new("UPDATE media SET updated_at = ");
                qb.push_bind(now);
                for field in &item.cleared {
                    qb.push(format!(", {field} = NULL"));
                }
                qb.push(" WHERE id = ")
                    .push_bind(item.id);
                // Only when one of them still holds a value.
                qb.push(" AND (");
                let mut any = qb.separated(" OR ");
                for field in &item.cleared {
                    any.push(format!("{field} IS NOT NULL"));
                }
                qb.push(")");
                qb.build()
                    .execute(&mut *tx)
                    .await?;
            }

            tx.commit()
                .await?;
        }

        let owners: Vec<&Media> = items
            .iter()
            .collect();
        if let Err(e) = Self::sync_trailer_rows(db, &owners).await {
            warn!(error = %e, "failed to sync trailer rows");
        }
        let translations: Vec<(Uuid, super::TranslatedText)> = items
            .iter()
            .flat_map(|m| {
                m.translations
                    .iter()
                    .map(|t| (m.id, t.clone()))
            })
            .collect();
        if let Err(e) =
            super::MediaTranslation::upsert_provider(db, &translations).await
        {
            warn!(error = %e, "failed to save media translations");
        }

        Ok(())
    }

    /// Look up an existing DB row that shares any strong external ID with the
    /// given kind/IDs, matching against *stored* `external_ids` directly
    /// (indexed — see migration `202609030002`) rather than recomputing a
    /// derived UUID from `ext`. Fixes the asymmetry where a stored row with
    /// more external IDs than the incoming item was invisible to dedup: the
    /// old scheme only ever generated candidate UUIDs from the incoming
    /// item's own IDs, so a stored row that had *gained* an ID since it was
    /// written (e.g. a Kitsu-only row later matched to an IMDB id) could never
    /// be found by an incoming item that only knew the new ID.
    ///
    /// Covers every root-level kind that carries its own external id:
    /// Movie/Series/TvProgram (imdb/tmdb/tvdb/kitsu/custom_stremio_id),
    /// Artist (deezer_artist), Album/Track (deezer_album/deezer_track,
    /// youtube_id). Returns `None` for Season/Episode (identity is
    /// positional — see `Media::identity_raw`) and Person without querying.
    ///
    /// On multiple distinct matches (different IDs pointing at different
    /// rows), the strongest ID wins (same priority as `stable_media_uuid`:
    /// imdb ▸ custom_stremio_id ▸ tmdb ▸ tvdb ▸ kitsu, or deezer ▸ youtube_id
    /// for music) and the conflict is logged — this is intentionally not
    /// resolved by merging the rows.
    /// Point remote results (search, catalog) that already exist locally at
    /// their stored row: same kind, matching external id. The whole item is
    /// replaced with the stored row, not just its id — a remote addon's
    /// payload can drift from what's actually stored (a user's manual edit,
    /// `is_locked`/`locked_fields`, images), and the moment a client opens
    /// the item it gets the stored row anyway (`resolve_item` →
    /// `get_by_id`), so showing the remote version in the interim is
    /// actively misleading, not just differently fresh. The remote result's
    /// `relations` (catalog membership, attached by the caller after
    /// conversion) is preserved across the swap since it isn't a stored
    /// column and carries no bearing on which row is correct.
    ///
    /// Remote results are minted with a fresh id per request and live in the
    /// in-memory store for an hour. A client that keeps such an id, for
    /// next-episode autoplay or a continue-watching entry, is left with a
    /// dead one after that, or after a restart, and gets 404 on
    /// `/shows/{id}/seasons` while the stored series is fine. Only results
    /// with a matching row are rewritten; unknown items keep their id.
    pub async fn adopt_existing_rows(db: &SqlitePool, items: &mut [Media]) {
        let mut kinds: Vec<MediaKind> = Vec::new();
        for m in items.iter() {
            // `ExternalIds::is_empty()` only looks at imdb/tmdb/tvdb/custom —
            // checking it here would skip Artist/Album/Track kinds, whose
            // only identity is deezer_*/youtube_id, entirely.
            // `external_id_fields` covers every kind correctly.
            if !Self::external_id_fields(&m.kind, &m.external_ids).is_empty()
                && !kinds.contains(&m.kind)
            {
                kinds.push(
                    m.kind
                        .clone(),
                );
            }
        }
        for kind in kinds {
            let exts: Vec<ExternalIds> = items
                .iter()
                .filter(|m| m.kind == kind)
                .map(|m| {
                    m.external_ids
                        .clone()
                })
                .collect();
            let rows = Self::get_many_by_external_ids(db, &kind, &exts).await;
            if rows.is_empty() {
                continue;
            }
            for m in items
                .iter_mut()
                .filter(|m| m.kind == kind)
            {
                let fields = Self::external_id_fields(&kind, &m.external_ids);
                let hit = fields
                    .iter()
                    .find_map(|field| {
                        rows.iter()
                            .find(|row| {
                                Self::external_id_fields(&kind, &row.external_ids)
                                    .contains(field)
                            })
                    });
                if let Some(stored) = hit {
                    let relations = m
                        .relations
                        .take();
                    *m = stored.clone();
                    m.relations = relations;
                }
            }
        }
        // A swapped-in stored row carries none of the remote result's
        // preloaded parent/grandparent stubs (Track/Album's artist/album
        // name and artwork, Episode/Season/TvProgram's series) — re-run
        // unconditionally so the invariant holds regardless of whether the
        // caller already preloaded before calling this.
        Self::preload_parents(db, items).await;
    }

    /// Appends `kind = ? AND (json_extract(external_ids, '$.a') = ? OR
    /// json_extract(external_ids, '$.b') = ? OR ...)` for `fields` (which
    /// must be non-empty) to `qb`. Shared by every external-id lookup below
    /// so the WHERE-clause shape lives in exactly one place.
    fn push_external_id_where(
        qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
        kind: &MediaKind,
        fields: &[(&'static str, IdValue)],
    ) {
        qb.push("kind = ");
        qb.push_bind(kind.to_string());
        qb.push(" AND (");
        for (i, (path, value)) in fields
            .iter()
            .enumerate()
        {
            if i > 0 {
                qb.push(" OR ");
            }
            qb.push("json_extract(external_ids, '")
                .push(path)
                .push("') = ");
            match value {
                IdValue::Text(s) => qb.push_bind(s.clone()),
                IdValue::Int(n) => qb.push_bind(*n),
            };
        }
        qb.push(")");
    }

    /// Like `find_by_external_ids`, but for many items of the same `kind`
    /// at once — one query (per `SQLITE_VAR_LIMIT` chunk) instead of one per
    /// `ext`. Returns every stored row (images included) that shares any
    /// external id with any of `exts`; callers match each of their own
    /// items against this set themselves; matches only need to be
    /// deduplicated, not returned in caller order.
    async fn get_many_by_external_ids(
        db: &SqlitePool,
        kind: &MediaKind,
        exts: &[ExternalIds],
    ) -> Vec<Media> {
        let mut wanted: Vec<(&'static str, IdValue)> = Vec::new();
        for ext in exts {
            for field in Self::external_id_fields(kind, ext) {
                if !wanted.contains(&field) {
                    wanted.push(field);
                }
            }
        }
        if wanted.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for chunk in wanted.chunks(SQLITE_VAR_LIMIT - 1) {
            let mut qb = sqlx::QueryBuilder::new("SELECT * FROM media WHERE ");
            Self::push_external_id_where(&mut qb, kind, chunk);
            let mut rows: Vec<Media> = qb
                .build_query_as()
                .fetch_all(db)
                .await
                .unwrap_or_default();
            let ids: Vec<Uuid> = rows
                .iter()
                .map(|m| m.id)
                .collect();
            let mut images = MediaImage::get_for_media_ids(db, &ids)
                .await
                .unwrap_or_default();
            for row in &mut rows {
                row.images = images
                    .remove(&row.id)
                    .unwrap_or_default();
            }
            out.extend(rows);
        }
        out
    }

    /// `(json path, bound value)` pairs identifying `ext` for `kind`, in
    /// priority order.
    fn external_id_fields(
        kind: &MediaKind,
        ext: &ExternalIds,
    ) -> Vec<(&'static str, IdValue)> {
        // (json path, bound value) in priority order — mirrors stable_media_uuid
        // for Movie/Series/TvProgram; Artist/Album/Track have no priority
        // conflict since each carries at most one provider's id in practice.
        let mut id_fields: Vec<(&'static str, IdValue)> = Vec::with_capacity(5);
        match kind {
            MediaKind::Movie | MediaKind::Series | MediaKind::TvProgram => {
                if let Some(ref imdb) = ext.imdb {
                    id_fields.push(("$.imdb", IdValue::Text(imdb.to_string())));
                }
                if let Some(ref cid) = ext.custom_stremio_id {
                    id_fields.push(("$.custom_stremio_id", IdValue::Text(cid.clone())));
                }
                if let Some(tmdb) = ext.tmdb {
                    id_fields.push(("$.tmdb", IdValue::Int(tmdb)));
                }
                if let Some(tvdb) = ext.tvdb {
                    id_fields.push(("$.tvdb", IdValue::Int(tvdb)));
                }
                if let Some(kitsu) = ext.kitsu {
                    id_fields.push(("$.kitsu", IdValue::Int(kitsu)));
                }
            }
            MediaKind::Artist => {
                if let Some(id) = ext.deezer_artist {
                    id_fields.push(("$.deezer_artist", IdValue::Int(id)));
                }
            }
            MediaKind::Album => {
                if let Some(id) = ext.deezer_album {
                    id_fields.push(("$.deezer_album", IdValue::Int(id)));
                }
                if let Some(ref yid) = ext.youtube_id {
                    id_fields.push(("$.youtube_id", IdValue::Text(yid.clone())));
                }
            }
            MediaKind::Track => {
                if let Some(id) = ext.deezer_track {
                    id_fields.push(("$.deezer_track", IdValue::Int(id)));
                }
                if let Some(ref yid) = ext.youtube_id {
                    id_fields.push(("$.youtube_id", IdValue::Text(yid.clone())));
                }
            }
            // Season/Episode identity is positional (parent series + index),
            // not a single external id — never deduped this way, their ids
            // are minted deterministically via `season_id`/`episode_id`.
            _ => {}
        }
        id_fields
    }

    /// Keeps the first item of every group of items that are the same media —
    /// same id, or same kind and any external id `adopt_existing_rows`
    /// matches stored rows on. Transitive: `{tmdb}`, `{tmdb, imdb}`, `{imdb}`
    /// is one group although the first and last share nothing, because they
    /// would all resolve to one stored item. Kept items stay in input order.
    pub fn dedupe_by_identity(items: Vec<Media>) -> Vec<Media> {
        Self::dedupe_by_identity_with(
            items
                .into_iter()
                .map(|m| (m, ()))
                .collect(),
            |_, _| {},
        )
        .into_iter()
        .map(|(m, _)| m)
        .collect()
    }

    /// `dedupe_by_identity` for items that carry a value, such as a search
    /// rank: a dropped item's value is folded into the kept one with `fold`.
    pub fn dedupe_by_identity_with<T>(
        items: Vec<(Media, T)>,
        mut fold: impl FnMut(&mut T, T),
    ) -> Vec<(Media, T)> {
        // Union-find over indices. A union always hangs the higher root under
        // the lower one, so every group's root is its first item.
        fn root(parent: &mut [usize], mut i: usize) -> usize {
            while parent[i] != i {
                parent[i] = parent[parent[i]];
                i = parent[i];
            }
            i
        }
        fn union(parent: &mut [usize], a: usize, b: usize) {
            let (a, b) = (root(parent, a), root(parent, b));
            parent[a.max(b)] = a.min(b);
        }
        let mut parent: Vec<usize> = (0..items.len()).collect();
        let mut by_id: HashMap<Uuid, usize> = HashMap::with_capacity(items.len());
        let mut by_ext: HashMap<
            (std::mem::Discriminant<MediaKind>, &'static str, IdValue),
            usize,
        > = HashMap::with_capacity(items.len());
        for (i, (m, _)) in items
            .iter()
            .enumerate()
        {
            if let Some(j) = by_id.insert(m.id, i) {
                union(&mut parent, i, j);
            }
            let kind = std::mem::discriminant(&m.kind);
            for (path, value) in Self::external_id_fields(&m.kind, &m.external_ids) {
                if let Some(j) = by_ext.insert((kind, path, value), i) {
                    union(&mut parent, i, j);
                }
            }
        }
        let roots: Vec<usize> = (0..items.len())
            .map(|i| root(&mut parent, i))
            .collect();
        // A group's root is its first item, so it is already in `kept` by the
        // time a later member folds into it.
        let mut kept: Vec<(Media, T)> = Vec::new();
        let mut slot: HashMap<usize, usize> = HashMap::new();
        for (i, (m, value)) in items
            .into_iter()
            .enumerate()
        {
            if roots[i] == i {
                slot.insert(i, kept.len());
                kept.push((m, value));
            } else {
                fold(&mut kept[slot[&roots[i]]].1, value);
            }
        }
        kept
    }

    /// Drops a movie or series that repeats an earlier one's title and year
    /// with ids that can't tell them apart: TMDB's search lists no IMDb id
    /// and a Stremio addon's no TMDB id, so `dedupe_by_identity` sees two
    /// titles where there is one. Two with different ids for the same
    /// provider stay apart (two 2010 films called Frozen), as do any without
    /// a year. The first, from the higher-priority addon, is kept as it is.
    pub fn dedupe_by_title_year(items: Vec<Media>) -> Vec<Media> {
        Self::dedupe_by_title_year_with(
            items
                .into_iter()
                .map(|m| (m, ()))
                .collect(),
            |_, _| {},
        )
        .into_iter()
        .map(|(m, _)| m)
        .collect()
    }

    /// Release year from `released_at` if present, otherwise from `release_year` fallback.
    pub fn effective_release_year(&self) -> Option<i32> {
        self.released_at
            .map(|d| d.year())
            .or(self.release_year)
    }

    /// `dedupe_by_title_year` for items that carry a value; see
    /// `dedupe_by_identity_with`.
    pub fn dedupe_by_title_year_with<T>(
        items: Vec<(Media, T)>,
        mut fold: impl FnMut(&mut T, T),
    ) -> Vec<(Media, T)> {
        type Key = (std::mem::Discriminant<MediaKind>, String, i32);
        let key = |m: &Media| -> Option<Key> {
            if !matches!(m.kind, MediaKind::Movie | MediaKind::Series) {
                return None;
            }
            let year = m.effective_release_year()?;
            Some((
                std::mem::discriminant(&m.kind),
                m.title
                    .trim()
                    .to_lowercase(),
                year,
            ))
        };
        // Per kept item: its ids, and those of every item folded into it.
        let mut kept: Vec<(Media, T, Vec<(&'static str, IdValue)>)> = Vec::new();
        for (item, value) in items {
            let ids = Self::external_id_fields(&item.kind, &item.external_ids);
            let duplicate_of = key(&item).and_then(|k| {
                kept.iter()
                    .position(|(other, _, other_ids)| {
                        key(other).as_ref() == Some(&k)
                            && !ids
                                .iter()
                                .any(|(path, value)| {
                                    other_ids
                                        .iter()
                                        .any(|(p, v)| p == path && v != value)
                                })
                    })
            });
            match duplicate_of {
                Some(i) => {
                    let (_, kept_value, kept_ids) = &mut kept[i];
                    fold(kept_value, value);
                    kept_ids.extend(ids);
                }
                None => kept.push((item, value, ids)),
            }
        }
        kept.into_iter()
            .map(|(m, value, _)| (m, value))
            .collect()
    }

    /// An episode's season and number as TMDB has it, which is how trackers
    /// name it: where it is shown, unless it is shown in another season than
    /// TMDB's (see [`ExternalIds::tmdb_season`]).
    pub fn tmdb_numbers(&self) -> Option<(i64, i64)> {
        self.external_ids
            .tmdb_season
            .zip(
                self.external_ids
                    .tmdb_episode,
            )
            .or_else(|| {
                self.parent_idx
                    .zip(self.idx)
            })
    }

    /// The episode at `season`/`episode` of `series_id`, by number alone, as
    /// TMDB numbers it (see [`Self::tmdb_numbers`]). Importers use it once
    /// they have matched the series by its ids.
    pub async fn find_episode_id(
        db: &SqlitePool,
        series_id: Uuid,
        season: i64,
        episode: i64,
    ) -> Result<Option<Uuid>> {
        Ok(sqlx::query_scalar(
            "SELECT id FROM media WHERE kind = 'episode' AND grandparent_id = ? \
             AND COALESCE(json_extract(external_ids, '$.tmdb_season'), parent_idx) = ? \
             AND COALESCE(json_extract(external_ids, '$.tmdb_episode'), idx) = ? LIMIT 1",
        )
        .bind(series_id)
        .bind(season)
        .bind(episode)
        .fetch_optional(db)
        .await?)
    }

    /// Whether TMDB season `tmdb_season` of `series_id` is shown cut into
    /// several seasons: an episode of it is shown in another season than
    /// `season_id`.
    pub async fn tmdb_season_is_cut(
        db: &SqlitePool,
        series_id: Uuid,
        season_id: Uuid,
        tmdb_season: i64,
    ) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM media WHERE kind = 'episode' \
             AND grandparent_id = ? AND parent_id IS NOT ? \
             AND COALESCE(json_extract(external_ids, '$.tmdb_season'), parent_idx) = ?)",
        )
        .bind(series_id)
        .bind(season_id)
        .bind(tmdb_season)
        .fetch_one(db)
        .await?)
    }

    /// [`Self::find_episode_id`] for every episode of `series_ids` at once,
    /// keyed by `(series, season, episode)`.
    pub async fn episode_ids_by_number(
        db: &SqlitePool,
        series_ids: &[Uuid],
    ) -> Result<HashMap<(Uuid, i64, i64), Uuid>> {
        let mut out = HashMap::new();
        for chunk in series_ids.chunks(SQLITE_VAR_LIMIT) {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT id, grandparent_id, \
                 COALESCE(json_extract(external_ids, '$.tmdb_season'), parent_idx), \
                 COALESCE(json_extract(external_ids, '$.tmdb_episode'), idx) FROM media \
                 WHERE kind = 'episode' AND parent_idx IS NOT NULL AND idx IS NOT NULL \
                 AND grandparent_id IN (",
            );
            let mut list = qb.separated(", ");
            for id in chunk {
                list.push_bind(*id);
            }
            qb.push(")");
            let rows: Vec<(Uuid, Uuid, i64, i64)> = qb
                .build_query_as()
                .fetch_all(db)
                .await?;
            for (id, series, season, episode) in rows {
                out.entry((series, season, episode))
                    .or_insert(id);
            }
        }
        Ok(out)
    }

    /// [`Self::find_by_external_ids`] for many items of one `kind`: entry `i`
    /// is what it returns for `exts[i]`. Each distinct id is matched once, in
    /// a few queries in total; only an item whose ids point at more than one
    /// row falls back to the single lookup, which settles the tie.
    pub async fn find_many_by_external_ids(
        db: &SqlitePool,
        kind: &MediaKind,
        exts: &[ExternalIds],
    ) -> Result<Vec<Option<Uuid>>> {
        let mut wanted: Vec<(&'static str, IdValue)> = Vec::new();
        let mut index: HashMap<(&'static str, IdValue), usize> = HashMap::new();
        let fields: Vec<Vec<usize>> = exts
            .iter()
            .map(|ext| {
                Self::external_id_fields(kind, ext)
                    .into_iter()
                    .map(|field| {
                        *index
                            .entry(field.clone())
                            .or_insert_with(|| {
                                wanted.push(field);
                                wanted.len() - 1
                            })
                    })
                    .collect()
            })
            .collect();

        // One `SELECT` per id, tagged with its index, so each id's matches are
        // exactly what the single lookup's `OR` of the same tests finds. Kept
        // under SQLite's compound-select limit (500) and variable limit.
        let mut matches: Vec<Vec<Uuid>> = vec![Vec::new(); wanted.len()];
        for (n, chunk) in wanted
            .chunks(400)
            .enumerate()
        {
            let mut qb = sqlx::QueryBuilder::new("");
            for (i, (path, value)) in chunk
                .iter()
                .enumerate()
            {
                if i > 0 {
                    qb.push(" UNION ALL ");
                }
                qb.push(format!("SELECT {} AS f, id FROM media WHERE ", n * 400 + i));
                Self::push_external_id_where(&mut qb, kind, &[(*path, value.clone())]);
            }
            let rows: Vec<(i64, Uuid)> = qb
                .build_query_as()
                .fetch_all(db)
                .await?;
            for (f, id) in rows {
                matches[f as usize].push(id);
            }
        }

        let mut ambiguous: HashMap<&[usize], Option<Uuid>> = HashMap::new();
        let mut out = Vec::with_capacity(exts.len());
        for (ext, fields) in exts
            .iter()
            .zip(&fields)
        {
            let mut rows: Vec<Uuid> = Vec::new();
            for id in fields
                .iter()
                .flat_map(|f| &matches[*f])
            {
                if !rows.contains(id) {
                    rows.push(*id);
                }
            }
            out.push(match rows.len() {
                0 => None,
                1 => Some(rows[0]),
                _ => match ambiguous.get(fields.as_slice()) {
                    Some(id) => *id,
                    None => {
                        let id = Self::find_by_external_ids(db, kind, ext).await;
                        ambiguous.insert(fields.as_slice(), id);
                        id
                    }
                },
            });
        }
        Ok(out)
    }

    pub async fn find_by_external_ids(
        db: &SqlitePool,
        kind: &MediaKind,
        ext: &ExternalIds,
    ) -> Option<Uuid> {
        let id_fields = Self::external_id_fields(kind, ext);
        if id_fields.is_empty() {
            return None;
        }

        let mut qb = sqlx::QueryBuilder::new("SELECT DISTINCT id FROM media WHERE ");
        Self::push_external_id_where(&mut qb, kind, &id_fields);

        let rows: Vec<Uuid> = qb
            .build_query_scalar()
            .fetch_all(db)
            .await
            .unwrap_or_default();

        match rows.len() {
            0 => None,
            1 => Some(rows[0]),
            // Ambiguous match is rare (multiple distinct rows share an
            // external id) — extracted into its own `Box::pin`'d fn so its
            // locals live in a separately heap-allocated future rather than
            // being inlined into this function's state machine. Inlined
            // here, the extra QueryBuilder/query locals would be counted
            // into every caller's stack footprint even on the common
            // single-match path (the same state-machine-bloat shape that
            // caused the `get_by_filter_inner` stack overflow) — and this
            // function sits directly in the search-result playback path
            // (`resolve_item` -> `persist_from_store`), which a
            // library-browsed item's fast path never touches.
            _ => {
                Box::pin(Self::resolve_ambiguous_external_id(
                    db, kind, rows, id_fields,
                ))
                .await
            }
        }
    }

    /// Every existing row that shares any external ID with `ext`, unlike
    /// `find_by_external_ids` which collapses an ambiguous match down to a
    /// single winner. Used to find the *other* row(s) a winner's upsert
    /// collided with, so they can be merged away instead of left to collide
    /// again on every future refresh.
    async fn find_all_by_external_ids(
        db: &SqlitePool,
        kind: &MediaKind,
        ext: &ExternalIds,
    ) -> Vec<Uuid> {
        let id_fields = Self::external_id_fields(kind, ext);
        if id_fields.is_empty() {
            return Vec::new();
        }
        let mut qb = sqlx::QueryBuilder::new("SELECT DISTINCT id FROM media WHERE ");
        Self::push_external_id_where(&mut qb, kind, &id_fields);
        qb.build_query_scalar()
            .fetch_all(db)
            .await
            .unwrap_or_default()
    }

    /// Recovers from a root-media upsert that failed because one of
    /// `media`'s external IDs is already uniquely owned by a *different*
    /// row than the one it was about to be written to (see the winner-pick
    /// in `find_existing_id_by_ext`/`resolve_ambiguous_external_id` — it can
    /// only ever redirect onto one row, so a second, disjoint match is left
    /// dangling until an incoming item's ID set spans both). SQLite's
    /// `ON CONFLICT DO UPDATE` can't resolve that: it only redirects the
    /// initial insert-vs-PK conflict, not a unique-index collision the
    /// UPDATE's own `SET` introduces, so the upsert fails outright and
    /// would otherwise repeat identically on every future refresh.
    ///
    /// Finds the other row(s) still holding one of `media`'s external IDs
    /// and merges each into `media.id`: reparents its children/watch
    /// state/relations (the same cascade used for id-remap-before-insert),
    /// then deletes it. Returns `true` if a conflicting row was found and
    /// merged, so the caller can retry the upsert once.
    pub async fn merge_conflicting_duplicate(db: &SqlitePool, media: &Self) -> bool {
        let matches =
            Self::find_all_by_external_ids(db, &media.kind, &media.external_ids).await;
        let mut merged_any = false;
        for loser_id in matches {
            if loser_id == media.id {
                continue;
            }
            if let Err(e) =
                Self::cascade_update_parent_refs(db, loser_id, media.id).await
            {
                warn!(loser = %loser_id, winner = %media.id, error = %e,
                    "cascade_update_parent_refs failed during duplicate merge");
                continue;
            }
            if let Err(e) = Self::delete(db, &loser_id).await {
                warn!(loser = %loser_id, winner = %media.id, error = %e,
                    "failed to delete merged duplicate row");
                continue;
            }
            warn!(loser = %loser_id, winner = %media.id, kind = %media.kind,
                "merged duplicate root media row sharing an external id");
            merged_any = true;
        }
        merged_any
    }

    async fn resolve_ambiguous_external_id(
        db: &SqlitePool,
        kind: &MediaKind,
        rows: Vec<Uuid>,
        id_fields: Vec<(&'static str, IdValue)>,
    ) -> Option<Uuid> {
        // Same WHERE as the caller, but ranked by priority via
        // `ORDER BY CASE ... END LIMIT 1` — one query picks the
        // strongest match directly, instead of probing each field
        // with a separate round trip.
        let mut qb = sqlx::QueryBuilder::new("SELECT id FROM media WHERE ");
        Self::push_external_id_where(&mut qb, kind, &id_fields);
        qb.push(" ORDER BY CASE");
        for (i, (path, value)) in id_fields
            .iter()
            .enumerate()
        {
            qb.push(" WHEN json_extract(external_ids, '")
                .push(path)
                .push("') = ");
            match value {
                IdValue::Text(s) => qb.push_bind(s.clone()),
                IdValue::Int(n) => qb.push_bind(*n),
            };
            qb.push(format!(" THEN {i}"));
        }
        qb.push(" ELSE 999 END LIMIT 1");

        let winner: Option<Uuid> = qb
            .build_query_scalar()
            .fetch_optional(db)
            .await
            .unwrap_or(None);
        if let Some(id) = winner {
            warn!(
                ?rows,
                winner = %id,
                kind = %kind,
                "find_by_external_ids: incoming item's IDs point at multiple distinct rows; \
                 strongest ID wins"
            );
        }
        winner
    }

    /// Look up an existing DB row that shares any external ID with `self`.
    /// Returns the existing row's UUID so the caller can adopt it before upserting,
    /// preventing duplicate rows when the same content arrives with different canonical IDs.
    ///
    /// Only meaningful for root-level items (Movie, Series, TvProgram, Artist,
    /// Album, Track) — see `find_by_external_ids`. Season/Episode
    /// deduplication uses `(parent_id, kind, idx)` instead.
    pub async fn find_existing_id_by_ext(db: &SqlitePool, item: &Self) -> Option<Uuid> {
        Self::find_by_external_ids(db, &item.kind, &item.external_ids).await
    }

    /// Stable anchor key for season/episode UUID derivation: the series'
    /// canonical external-ID string (imdb ▸ custom ▸ tmdb ▸ tvdb ▸ kitsu,
    /// mirroring `MediaIdRaw::canonical`). Falls back to the series' own UUID
    /// when nothing external is resolvable.
    pub fn series_canonical_key(&self) -> String {
        Self::series_canonical_key_ext(&self.external_ids).unwrap_or_else(|| {
            self.id
                .to_string()
        })
    }

    /// The canonical external-ID key for a series: the first entry from `candidate_ids`.
    pub fn series_canonical_key_ext(ext: &ExternalIds) -> Option<String> {
        ext.candidate_ids(&MediaKind::Series, None, None, None)
            .into_iter()
            .next()
    }

    /// Single source of truth for season UUIDs in the canonical (flat) scheme:
    /// `stable_media_uuid(Season, "{series_key}:{season_idx}")`.
    pub fn season_id(series_key: &str, season_idx: i64) -> Uuid {
        crate::common::stable_media_uuid(
            &MediaKind::Season,
            &format!("{series_key}:{season_idx}"),
        )
    }

    /// Single source of truth for episode UUIDs in the canonical (flat) scheme:
    /// `stable_media_uuid(Episode, "{series_key}:{season_idx}:{ep_idx}")`.
    pub fn episode_id(series_key: &str, season_idx: i64, ep_idx: i64) -> Uuid {
        crate::common::stable_media_uuid(
            &MediaKind::Episode,
            &format!("{series_key}:{season_idx}:{ep_idx}"),
        )
    }

    /// Moves everything that hangs on `old_id` to `new_id`: children, watch
    /// state, and relations on either side (its genres and people, and the
    /// collections and playlists it is in). Used when a root UUID is adopted
    /// from DB, and to merge a duplicate row away. What both rows have is kept
    /// once: a season or episode `new_id` already has under the same number
    /// takes over the other's children and state, and the other is deleted.
    pub async fn cascade_update_parent_refs(
        db: &SqlitePool,
        old_id: Uuid,
        new_id: Uuid,
    ) -> Result<()> {
        if old_id == new_id {
            return Ok(());
        }
        let _permit = DB_WRITE_SEMAPHORE
            .acquire()
            .await
            .unwrap();
        let mut tx = db
            .begin()
            .await?;
        let mut moves = vec![(old_id, new_id)];
        let mut replaced: Vec<Uuid> = Vec::new();
        while let Some((old_id, new_id)) = moves.pop() {
            let same_number: Vec<(Uuid, Uuid)> = sqlx::query_as(
                "SELECT old.id, new.id FROM media old \
                 JOIN media new ON new.parent_id = ? AND new.kind = old.kind AND new.idx = old.idx \
                 WHERE old.parent_id = ? AND old.kind IN ('season', 'episode') \
                 GROUP BY old.id",
            )
            .bind(new_id)
            .bind(old_id)
            .fetch_all(&mut *tx)
            .await?;
            replaced.extend(
                same_number
                    .iter()
                    .map(|(old, _)| *old),
            );
            moves.extend(same_number);

            for query in [
                "UPDATE media SET parent_id = ? WHERE parent_id = ?",
                "UPDATE media SET grandparent_id = ? WHERE grandparent_id = ?",
            ] {
                sqlx::query(query)
                    .bind(new_id)
                    .bind(old_id)
                    .execute(&mut *tx)
                    .await?;
            }
            super::UserMediaState::move_to_duplicate(&mut tx, old_id, new_id).await?;
            // A relation both rows have stays behind, and is then dropped.
            for (update, delete) in [
                (
                    "UPDATE OR IGNORE media_relations SET left_media_id = ? WHERE left_media_id = ?",
                    "DELETE FROM media_relations WHERE left_media_id = ?",
                ),
                (
                    "UPDATE OR IGNORE media_relations SET right_media_id = ? WHERE right_media_id = ?",
                    "DELETE FROM media_relations WHERE right_media_id = ?",
                ),
            ] {
                sqlx::query(update)
                    .bind(new_id)
                    .bind(old_id)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(delete)
                    .bind(old_id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        for id in replaced {
            sqlx::query("DELETE FROM media WHERE id = ?")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit()
            .await?;
        Ok(())
    }

    /// The stored episodes of `series_id` with their external ids. A refresh
    /// reads them before it writes, for [`Self::move_renumbered_episodes`].
    pub async fn stored_episode_ids(
        db: &SqlitePool,
        series_id: Uuid,
    ) -> Result<Vec<(Uuid, ExternalIds)>> {
        Ok(sqlx::query_as::<_, (Uuid, String)>(
            "SELECT id, external_ids FROM media WHERE grandparent_id = ? AND kind = 'episode'",
        )
        .bind(series_id)
        .fetch_all(db)
        .await?
        .into_iter()
        .filter_map(|(id, ext)| Some((id, serde_json::from_str(&ext).ok()?)))
        .collect())
    }

    /// Follows the episodes a refresh renumbered: a stored episode whose TMDB,
    /// TVDB or IMDb id the refresh wrote under another number (TMDB moved
    /// S1E13 to S2E1), or that another source numbers differently
    /// (`renumbered_episodes`). Its watch state and playlist/collection entries move to
    /// the episode it became. Its row is removed, as Jellyfin's
    /// `RemoveObsoleteEpisodes` does, unless the refresh wrote another episode
    /// to it. An episode that is merely missing from this refresh stays, so
    /// nothing disappears because a source left it out. `stored` are the
    /// episodes from before the refresh (see [`Self::stored_episode_ids`]),
    /// `written` the ones it wrote; returns how many were renumbered.
    pub async fn move_renumbered_episodes(
        db: &SqlitePool,
        series_ext: &ExternalIds,
        stored: &[(Uuid, ExternalIds)],
        written: &[Media],
    ) -> Result<usize> {
        let moves = renumbered_episodes(stored, written);
        if moves.is_empty() {
            return Ok(0);
        }
        let written_ids: HashSet<Uuid> = written
            .iter()
            .map(|e| e.id)
            .collect();
        let _permit = DB_WRITE_SEMAPHORE
            .acquire()
            .await
            .unwrap();
        let mut tx = db
            .begin()
            .await?;
        super::UserMediaState::move_rows(&mut tx, &moves, series_ext).await?;
        // Every entry is parked under an id of its own first, for the same
        // reason. No episode has that id, so foreign keys wait for the commit.
        sqlx::query("PRAGMA defer_foreign_keys = ON")
            .execute(&mut *tx)
            .await?;
        let mut parked = Vec::with_capacity(moves.len());
        for &(old_id, new) in &moves {
            let parked_id = Uuid::new_v4();
            let entries = sqlx::query(
                "UPDATE media_relations SET right_media_id = ? WHERE right_media_id = ?",
            )
            .bind(parked_id)
            .bind(old_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if entries > 0 {
                parked.push((parked_id, new.id));
            }
        }
        for (parked_id, new_id) in parked {
            sqlx::query(
                "UPDATE OR IGNORE media_relations SET right_media_id = ? WHERE right_media_id = ?",
            )
            .bind(new_id)
            .bind(parked_id)
            .execute(&mut *tx)
            .await?;
            // Left behind where the list already has the episode.
            sqlx::query("DELETE FROM media_relations WHERE right_media_id = ?")
                .bind(parked_id)
                .execute(&mut *tx)
                .await?;
        }
        for (old_id, _) in moves
            .iter()
            .filter(|(id, _)| !written_ids.contains(id))
        {
            sqlx::query("DELETE FROM media_relations WHERE left_media_id = ?")
                .bind(old_id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM media WHERE id = ?")
                .bind(old_id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit()
            .await?;
        Ok(moves.len())
    }

    /// Return items of the same kind that share genres with `source_id`, scored by
    /// the summed rarity of the shared genres (descending).  A genre's weight is
    /// `ln((N + 1) / n)`, where `N` is the number of items of this kind and `n`
    /// the number of them that carry the genre, so sharing a niche genre counts for
    /// more than sharing one most of the library has.  Both `genre` and
    /// `music_genre` kinds are included.  Returns empty for episodes and items
    /// with no genres (matching Jellyfin behaviour).
    pub async fn get_similar_by_genres(
        db: &SqlitePool,
        source_id: &Uuid,
        user: &super::User,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<(Uuid, f64)>, i64)> {
        // Get the source item's kind — only primary media types are supported.
        let kind_str: Option<String> =
            sqlx::query_scalar("SELECT kind FROM media WHERE id = ?")
                .bind(source_id)
                .fetch_optional(db)
                .await?;
        let Some(kind_str) = kind_str else {
            return Ok((vec![], 0));
        };
        let Ok(kind) = kind_str.parse::<MediaKind>() else {
            return Ok((vec![], 0));
        };
        if matches!(kind, MediaKind::Episode) {
            return Ok((vec![], 0));
        }

        // The user's policy decides which titles may show up. It goes into the
        // query that picks the page, so hidden titles never take a slot and the
        // total leaves them out. Containers are exempt (AGENTS.md).
        let policy = user_policy_filter(user)
            .filter(|_| !kinds_are_container_only(std::slice::from_ref(&kind)));

        // Collect genre IDs shared with the source item (both genre + music_genre).
        let genre_ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT mr.right_media_id FROM media_relations mr \
             JOIN media g ON g.id = mr.right_media_id \
             WHERE mr.left_media_id = ? AND g.kind IN ('genre', 'music_genre')",
        )
        .bind(source_id)
        .fetch_all(db)
        .await?;
        if genre_ids.is_empty() {
            return Ok((vec![], 0));
        }

        // How many items of this kind carry each shared genre, and how many
        // items of this kind there are, to weight each genre by its rarity.
        // They only move when the library does, so they are cached briefly
        // rather than counted again on every request.
        let (df, kind_total) = attribute_counts(
            db,
            &kind_str,
            sdks::remux::ForYouDimension::Genre,
            &genre_ids,
        )
        .await?;
        let weight = |gid: &Uuid| {
            let n = df
                .get(gid)
                .copied()
                .unwrap_or(1)
                .max(1) as f64;
            ((kind_total as f64 + 1.0) / n).ln()
        };

        // Drive from media_relations using idx_media_relations_right_left so we
        // only visit rows that share one of the target genres, then join to media
        // by primary key to filter by kind. genre_ids are already filtered to
        // genre/music_genre kinds by the query above, so no JOIN back to media g
        // is needed.
        let base = "SELECT mr.left_media_id as id \
                    FROM media_relations mr \
                    JOIN media m ON m.id = mr.left_media_id AND m.kind = ";

        // Count total.
        let mut count_qb =
            sqlx::QueryBuilder::new(format!("SELECT COUNT(*) FROM ({} ", base));
        count_qb.push_bind(&kind_str);
        count_qb.push(" AND m.id != ");
        count_qb.push_bind(source_id);
        count_qb.push(" WHERE mr.right_media_id IN (");
        let mut sep = count_qb.separated(", ");
        for gid in &genre_ids {
            sep.push_bind(*gid);
        }
        count_qb.push(")");
        if let Some(policy) = &policy {
            count_qb.push(" AND m.id IN (SELECT media.id FROM media WHERE 1=1");
            push_policy_conditions(&mut count_qb, policy);
            count_qb.push(")");
        }
        count_qb.push(" GROUP BY mr.left_media_id) sub");
        let total: i64 = count_qb
            .build_query_scalar()
            .fetch_one(db)
            .await?;

        // Fetch scored page. A (left, right) pair is unique for genres (no
        // role), so summing per relation row counts each shared genre once.
        let mut qb = sqlx::QueryBuilder::new(
            "SELECT mr.left_media_id as id, SUM(CASE mr.right_media_id",
        );
        for gid in &genre_ids {
            qb.push(" WHEN ");
            qb.push_bind(*gid);
            qb.push(" THEN ");
            qb.push_bind(weight(gid));
        }
        qb.push(
            " ELSE 0 END) as score \
             FROM media_relations mr \
             JOIN media m ON m.id = mr.left_media_id AND m.kind = ",
        );
        qb.push_bind(&kind_str);
        qb.push(" AND m.id != ");
        qb.push_bind(source_id);
        qb.push(" WHERE mr.right_media_id IN (");
        let mut sep = qb.separated(", ");
        for gid in &genre_ids {
            sep.push_bind(*gid);
        }
        qb.push(")");
        if let Some(policy) = &policy {
            qb.push(" AND m.id IN (SELECT media.id FROM media WHERE 1=1");
            push_policy_conditions(&mut qb, policy);
            qb.push(")");
        }
        qb.push(
            " GROUP BY mr.left_media_id ORDER BY score DESC, mr.left_media_id LIMIT ",
        );
        qb.push_bind(limit as i64);
        qb.push(" OFFSET ");
        qb.push_bind(offset as i64);

        let scored: Vec<(Uuid, f64)> = qb
            .build_query_as()
            .fetch_all(db)
            .await?;

        Ok((scored, total))
    }

    /// Return distinct Genre records linked (via media_relations) to media of the given kinds.
    /// If `related_kinds` is empty, all genres are returned.
    pub async fn get_genres(
        db: &SqlitePool,
        related_kinds: &[MediaKind],
    ) -> Result<Vec<Self>> {
        let mut qb = sqlx::QueryBuilder::new("SELECT DISTINCT g.* FROM media g");

        if !related_kinds.is_empty() {
            qb.push(" JOIN media_relations mr ON mr.right_media_id = g.id");
            qb.push(" JOIN media m ON mr.left_media_id = m.id");
            qb.push(" WHERE g.kind IN ('genre', 'music_genre') AND m.kind IN (");
            let mut sep = qb.separated(", ");
            for k in related_kinds {
                sep.push_bind(k);
            }
            qb.push(")");
        } else {
            qb.push(" WHERE g.kind IN ('genre', 'music_genre')");
        }

        qb.push(" ORDER BY g.title ASC");

        Ok(qb
            .build_query_as::<Self>()
            .fetch_all(db)
            .await?)
    }

    /// Ids of the `items` that `user`'s policy hides from them.
    ///
    /// Library listings apply the policy inside their SQL query. Item lookups
    /// and playback don't go through a listing, so they ask that same query
    /// about their items here. Only titles are checked:
    /// containers, people, genres and the like always pass, and a stream is
    /// judged by the title it belongs to. A title without a database row can't
    /// be checked and counts as hidden.
    pub async fn hidden_by_policy(
        db: &SqlitePool,
        user: &super::User,
        items: &[Media],
    ) -> Result<HashSet<Uuid>> {
        let Some(policy_filter) = user_policy_filter(user) else {
            return Ok(HashSet::new());
        };

        // Titles are what a policy rates: playable items and the folders that
        // group them (series, seasons, albums, artists). Containers stay
        // visible (AGENTS.md), and a stream is judged by its title.
        let is_title = |kind: &MediaKind| {
            (kind.is_playable_leaf() || kind.is_folder())
                && !kinds_are_container_only(std::slice::from_ref(kind))
        };
        // A recording is as visible as the channel it is of.
        let recordings: Vec<Uuid> = items
            .iter()
            .filter(|m| m.kind == MediaKind::Recording)
            .map(|m| m.id)
            .collect();
        let channels = super::RecordingTimer::channels(db, &recordings).await?;
        // (item id, id of the title whose rating decides for it)
        let titles: Vec<(Uuid, Uuid)> = items
            .iter()
            .filter_map(|m| match m.kind {
                MediaKind::Stream => m
                    .parent_id
                    .map(|title| (m.id, title)),
                MediaKind::Recording => Some((
                    m.id,
                    channels
                        .get(&m.id)
                        .map_or(m.id, |(channel_id, _)| *channel_id),
                )),
                _ if is_title(&m.kind) => Some((m.id, m.id)),
                _ => None,
            })
            .collect();
        if titles.is_empty() {
            return Ok(HashSet::new());
        }

        let visible: HashSet<Uuid> = Self::get_by_filter(
            db,
            &MediaFilter {
                id: Some(
                    titles
                        .iter()
                        .map(|(_, title)| *title)
                        .collect(),
                ),
                ..policy_filter
            },
        )
        .await?
        .records
        .into_iter()
        .map(|m| m.id)
        .collect();

        Ok(titles
            .into_iter()
            .filter(|(_, title)| !visible.contains(title))
            .map(|(item, _)| item)
            .collect())
    }

    /// Whether `user`'s policy hides this item. See [`Media::hidden_by_policy`].
    pub async fn is_hidden_by_policy(
        &self,
        db: &SqlitePool,
        user: &super::User,
    ) -> Result<bool> {
        let hidden =
            Self::hidden_by_policy(db, user, std::slice::from_ref(self)).await?;
        Ok(!hidden.is_empty())
    }

    pub async fn get_by_id(
        db: &SqlitePool,
        id: &Uuid,
    ) -> Result<Option<Self>, sqlx::Error> {
        let mut row = sqlx::query_as::<_, Self>(
            r#"
        SELECT *
        FROM media
        WHERE id = $1
        "#,
        )
        .bind(id)
        .fetch_optional(db)
        .await?;

        if let Some(ref mut media) = row {
            media.images = MediaImage::get_for_media(db, &media.id)
                .await
                .unwrap_or_default();
            // The guide's marks, genres and sub-title are tags.
            if media.kind == MediaKind::TvProgram {
                media.tags = sqlx::query_scalar(
                    "SELECT tag FROM media_tags WHERE media_id = ? ORDER BY tag",
                )
                .bind(media.id)
                .fetch_all(db)
                .await?;
            }
        }
        match row {
            Some(row) => Ok(Some(row)),
            // A group's edition has no row of its own.
            None => super::StreamGroup::edition_media(db, id).await,
        }
    }

    pub async fn get_ancestors(db: &SqlitePool, id: &Uuid) -> Result<Vec<Self>> {
        let rows = sqlx::query_as::<_, Self>(
            "WITH RECURSIVE ancestors AS (
                SELECT * FROM media WHERE id = (SELECT parent_id FROM media WHERE id = $1)
                UNION ALL
                SELECT m.* FROM media m JOIN ancestors a ON m.id = a.parent_id
            ) SELECT * FROM ancestors",
        )
        .bind(id)
        .fetch_all(db)
        .await?;
        Ok(rows)
    }

    pub async fn get_distinct_years(
        db: &SqlitePool,
        kinds: &[MediaKind],
    ) -> Result<Vec<i64>> {
        let mut qb = sqlx::QueryBuilder::new(
            "SELECT DISTINCT CAST(strftime('%Y', released_at) AS INTEGER) as y FROM media WHERE released_at IS NOT NULL",
        );
        if !kinds.is_empty() {
            qb.push(" AND kind IN (");
            let mut sep = qb.separated(", ");
            for k in kinds {
                sep.push_bind(k);
            }
            qb.push(")");
        }
        qb.push(" ORDER BY y DESC");
        let rows = qb
            .build()
            .fetch_all(db)
            .await?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                use sqlx::Row;
                r.get::<Option<i64>, _>(0)
            })
            .collect())
    }

    pub async fn set_parent_id(
        db: &SqlitePool,
        media_ids: &[Uuid],
        parent_id: Option<Uuid>,
    ) -> Result<(), sqlx::Error> {
        if media_ids.is_empty() {
            return Ok(());
        }
        let _permit = DB_WRITE_SEMAPHORE
            .acquire()
            .await
            .unwrap();
        for chunk in media_ids.chunks(SQLITE_VAR_LIMIT) {
            let mut qb = sqlx::QueryBuilder::new("UPDATE media SET parent_id = ");
            qb.push_bind(parent_id);
            qb.push(" WHERE id IN (");
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id);
            }
            qb.push(")");
            qb.build()
                .execute(db)
                .await?;
        }
        Ok(())
    }

    /// Like `set_parent_id(None, ...)` but only clears rows whose `parent_id`
    /// currently equals `required_parent_id`. Prevents accidentally detaching
    /// items that belong to a different parent.
    pub async fn clear_parent_id_scoped(
        db: &SqlitePool,
        media_ids: &[Uuid],
        required_parent_id: &Uuid,
    ) -> Result<(), sqlx::Error> {
        if media_ids.is_empty() {
            return Ok(());
        }
        let _permit = DB_WRITE_SEMAPHORE
            .acquire()
            .await
            .unwrap();
        for chunk in media_ids.chunks(SQLITE_VAR_LIMIT) {
            let mut qb = sqlx::QueryBuilder::new(
                "UPDATE media SET parent_id = NULL WHERE parent_id = ",
            );
            qb.push_bind(required_parent_id);
            qb.push(" AND id IN (");
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id);
            }
            qb.push(")");
            qb.build()
                .execute(db)
                .await?;
        }
        Ok(())
    }

    /// Which of `ids` are related to `right_id` (a person, studio, ...): the
    /// rows a `PersonIds`/`StudioIds` filter on `right_id` matches.
    pub async fn related_to(
        db: &SqlitePool,
        right_id: Uuid,
        ids: &[Uuid],
    ) -> Result<HashSet<Uuid>> {
        let mut out = HashSet::new();
        for chunk in ids.chunks(SQLITE_VAR_LIMIT - 1) {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT left_media_id FROM media_relations WHERE right_media_id = ",
            );
            qb.push_bind(right_id);
            qb.push(" AND left_media_id IN (");
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(*id);
            }
            qb.push(")");
            out.extend(
                qb.build_query_scalar::<Uuid>()
                    .fetch_all(db)
                    .await?,
            );
        }
        Ok(out)
    }

    /// Fetch media rows by id, chunking the `IN (...)` clause so queries stay
    /// under SQLite's 999-variable limit (SQLITE_VAR_LIMIT).
    pub async fn get_by_ids(db: &SqlitePool, ids: &[Uuid]) -> Result<Vec<Self>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let mut out = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(SQLITE_VAR_LIMIT) {
            out.extend(
                Self::get_by_filter(
                    db,
                    &MediaFilter {
                        id: Some(chunk.to_vec()),
                        ..Default::default()
                    },
                )
                .await?
                .records,
            );
        }
        Ok(out)
    }

    /// [`Self::get_by_ids`] as `user` sees them: with their watched state, and
    /// without the titles their policy hides.
    pub async fn get_by_ids_for(
        db: &SqlitePool,
        ids: &[Uuid],
        user: &super::User,
    ) -> Result<Vec<Self>> {
        let mut out = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(SQLITE_VAR_LIMIT) {
            let mut records = Self::get_by_filter(
                db,
                &MediaFilter {
                    id: Some(chunk.to_vec()),
                    user_id: Some(user.id),
                    include_user_state: true,
                    ..Default::default()
                },
            )
            .await?
            .records;
            let hidden = Self::hidden_by_policy(db, user, &records).await?;
            records.retain(|m| !hidden.contains(&m.id));
            out.extend(records);
        }
        Ok(out)
    }

    /// Which of `ids` are stored media rows. Remote search results that
    /// aren't stored are stubs, held only in memory.
    pub async fn stored_ids(db: &SqlitePool, ids: &[Uuid]) -> Result<HashSet<Uuid>> {
        let mut out = HashSet::new();
        for chunk in ids.chunks(SQLITE_VAR_LIMIT) {
            let mut qb = sqlx::QueryBuilder::new("SELECT id FROM media WHERE id IN (");
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id);
            }
            qb.push(")");
            let rows: Vec<(Uuid,)> = qb
                .build_query_as()
                .fetch_all(db)
                .await?;
            out.extend(
                rows.into_iter()
                    .map(|(id,)| id),
            );
        }
        Ok(out)
    }

    /// Drops empty containers from `records` in place — the `exclude_childless`
    /// branch of `get_by_filter_inner`, pulled into its own boxed async fn.
    ///
    /// Regression: inlined directly in `get_by_filter_inner`, this branch's
    /// locals (`nonempty_groups`, the loop and its nested awaits) got folded
    /// into `get_by_filter_inner`'s own generated state machine — Rust sizes
    /// an async fn's future to the union of live locals across *every* await
    /// point, including ones in branches not taken at runtime. That was
    /// enough extra stack per call to overflow deep chains elsewhere in the
    /// request path (e.g. plain `/items` and `/latest` listings that never
    /// take this branch at all). Boxing it here keeps those locals in a
    /// separate, heap-allocated future instead.
    async fn drop_empty_group_containers(
        db: &SqlitePool,
        records: &mut Vec<Self>,
        filter: &MediaFilter,
    ) -> Result<()> {
        let mut nonempty_groups = HashSet::new();
        for group_id in records
            .iter()
            .filter(|m| m.is_group_container())
            .map(|m| m.id)
        {
            if Self::group_container_has_visible_content(
                db,
                group_id,
                filter.user_id,
                filter
                    .policy_filter
                    .clone(),
            )
            .await?
            {
                nonempty_groups.insert(group_id);
            }
        }

        records.retain(|m| {
            if !matches!(
                m.kind,
                MediaKind::Collection | MediaKind::Folder | MediaKind::Playlist
            ) {
                return true;
            }
            if m.is_group_container() {
                return nonempty_groups.contains(&m.id);
            }
            m.child_count
                .map_or(true, |c| c > 0)
        });
        Ok(())
    }

    /// Whether a collection-of-collections should show in `/userviews`.
    /// Group containers hold their children via `parent_id`, unlike regular
    /// manual collections, which use relations.
    ///
    /// #414's intent was narrower than "hide any group container that
    /// resolves to nothing": *"collection can be [...] have collections as
    /// children. if they are all empty the parent should not show"* — i.e.
    /// hide only when sub-collections exist and every one of them is empty.
    /// A group container that hasn't been populated with any sub-collection
    /// yet (just promoted, nothing added) is a different case and shows like
    /// any other not-yet-populated library — so the root's own child list
    /// being empty short-circuits to visible before the "all empty" check
    /// ever applies.
    ///
    /// Walk groups iteratively to avoid recursion and to guard against a
    /// malformed parent cycle. The number of promoted groups is small, while
    /// the leaf checks reuse the normal collection query paths so smart and
    /// policy filters keep their usual semantics.
    async fn group_container_has_visible_content(
        db: &SqlitePool,
        group_id: Uuid,
        user_id: Option<Uuid>,
        policy_filter: Option<remux_sdks::remux::CollectionFilter>,
    ) -> Result<bool> {
        let mut pending = vec![group_id];
        let mut visited = HashSet::new();
        let mut is_root = true;

        while let Some(parent_id) = pending.pop() {
            if !visited.insert(parent_id) {
                continue;
            }

            let children = Box::pin(Self::get_by_filter(
                db,
                &MediaFilter {
                    kind: Some(vec![MediaKind::Collection]),
                    parent_id: Some(parent_id),
                    include_child_count: true,
                    user_id,
                    policy_filter: policy_filter.clone(),
                    ..Default::default()
                },
            ))
            .await?
            .records;

            if is_root && children.is_empty() {
                return Ok(true);
            }
            is_root = false;

            for child in children {
                if child.is_group_container() {
                    pending.push(child.id);
                    continue;
                }

                let visible = match child.collection_kind {
                    Some(CollectionKind::Smart) => child
                        .child_count
                        .is_some_and(|count| count > 0),
                    Some(CollectionKind::Manual) => !Box::pin(Self::get_by_filter(
                        db,
                        &MediaFilter {
                            parent_id: Some(child.id),
                            parent: Some(child),
                            limit: Some(1),
                            user_id,
                            policy_filter: policy_filter.clone(),
                            ..Default::default()
                        },
                    ))
                    .await?
                    .records
                    .is_empty(),
                    // Preserve legacy collections whose storage convention
                    // predates explicit collection kinds.
                    None => true,
                };

                if visible {
                    return Ok(true);
                }
            }
        }

        Ok(false)
    }

    pub async fn get_by_filter(
        db: &SqlitePool,
        filter: &MediaFilter,
    ) -> Result<FilterResult<Media>> {
        use tokio_util::future::FutureExt;
        async {
            // `ForYou` rules rank their matches in queries of their own; the
            // filter's SQL then reads the result from FOR_YOU_POOLS.
            // Both futures boxed: they are large, and inline they would
            // overflow a request's stack in debug builds.
            let pools = Arc::new(Box::pin(for_you_pools(db, filter)).await?);
            let mut result = FOR_YOU_POOLS
                .scope(pools, Box::pin(Self::get_by_filter_inner(db, filter)))
                .await?;
            if let Some(user_id) = filter.user_id {
                Box::pin(Self::name_recent_seed_rows(
                    db,
                    &mut result.records,
                    &user_id,
                ))
                .await;
            }
            Ok(result)
        }
        .timeout(std::time::Duration::from_secs(30))
        .await
        .map_err(|_| {
            error!(?filter, "get_by_filter timed out after 30s");
            anyhow!("get_by_filter timed out after 30s: {filter:?}")
        })?
    }

    async fn get_by_filter_inner(
        db: &SqlitePool,
        filter: &MediaFilter,
    ) -> Result<FilterResult<Media>> {
        // Title the requesting user sees: their translation, else the
        // server-language title.
        let display_title = |alias: &str| -> String {
            match &filter.metadata_language {
                Some(lang) => super::display_title_sql(alias, lang),
                None if alias == "media" => "title".to_string(),
                None => format!("{alias}.title"),
            }
        };
        let title_sql = display_title("media");
        let g_title = display_title("g");
        let p_title = display_title("p");
        let is_manual_collection = filter
            .parent
            .as_ref()
            .map(|p| p.collection_kind == Some(CollectionKind::Manual))
            .unwrap_or(false);

        let is_channel_query = filter
            .kind
            .as_ref()
            .map(|k| {
                !k.is_empty()
                    && k.iter()
                        .all(|k| matches!(k, MediaKind::TvChannel))
            })
            .unwrap_or(false);

        let is_smart_collection = filter
            .parent
            .as_ref()
            .map(|p| matches!(p.collection_kind, Some(CollectionKind::Smart)))
            .unwrap_or(false);

        let use_recursive = filter.recursive
            && filter
                .parent_id
                .is_some()
            && !is_manual_collection
            && !is_smart_collection;

        // Genres are flat global records linked to content via media_relations, not
        // via parent_id. When scoping a genre query to a parent collection/folder we
        // must filter by relation instead of by the normal parent_id/CTE scope.
        let is_genre_scope_query = filter
            .parent_id
            .is_some()
            && filter
                .kind
                .as_ref()
                .map(|k| {
                    !k.is_empty()
                        && k.iter()
                            .all(|k| {
                                matches!(k, MediaKind::Genre | MediaKind::MusicGenre)
                            })
                })
                .unwrap_or(false);

        // Only treat Played=true as a definite requirement when it appears inside an
        // All-mode group within an All-mode top-level filter. If it's in an Any group,
        // the rule is optional (other rules can satisfy the group), so the CTE path —
        // which restricts the result set to only played items — would wrongly exclude
        // non-played items that match the other rules in that group.
        let has_watched_true_rule = filter
            .filter_rules
            .as_ref()
            .map(|cf| {
                cf.match_mode == sdks::remux::FilterMatchMode::All
                    && cf
                        .groups
                        .iter()
                        .any(|g| {
                            g.match_mode == sdks::remux::FilterMatchMode::All
                                && g.rules
                                    .iter()
                                    .any(|r| {
                                        matches!(
                                            r,
                                            sdks::remux::FilterRule::Played {
                                                value: true
                                            }
                                        )
                                    })
                        })
            })
            .unwrap_or(false);

        // When Watched=true filter is active AND DatePlayed sort is requested, inject a
        // watched_dates CTE that computes effective watched dates once (rolling episode
        // plays up to grandparent series). The main query drives FROM watched_dates → media
        // (PK join), skipping all unwatched rows with no per-row subquery. ORDER BY uses
        // wd.effective_date directly. The Watched filter rule itself is suppressed (the
        // CTE JOIN already enforces membership). Without the CTE, the dp driving table
        // can't be used because series with only episode-level plays have no direct UMS row.
        let use_watched_cte = has_watched_true_rule
            && filter
                .user_id
                .is_some()
            && filter
                .sort_by
                .iter()
                .any(|s| matches!(s, api::ItemSortBy::DatePlayed));

        let watched_cte_sql: Option<String> = if use_watched_cte {
            filter.user_id.as_ref().map(|uid| {
                format!(
                    "WITH watched_dates AS (\
                      SELECT COALESCE(ep.grandparent_id, ums.media_id) AS effective_id, \
                             MAX(COALESCE(ums.last_played_at, ums.played_at)) AS effective_date \
                      FROM user_media_state ums \
                      LEFT JOIN media ep ON ep.id = ums.media_id AND ep.kind = 'episode' \
                      WHERE ums.user_id = X'{}' AND ums.play_count > 0 \
                      GROUP BY effective_id\
                    ) ",
                    uid.simple()
                )
            })
        } else {
            None
        };

        // When sorting by DatePlayed, drive records_qb FROM user_media_state (dp) so
        // the result is already in last_played_at order — no correlated subquery per row,
        // no separate sort pass. Disabled when has_watched_true_rule: dp requires a direct
        // UMS row; partially watched series (episode-only plays) have none, so they'd drop
        // from results. The watched path uses the CTE approach above instead.
        let date_played_uid = if has_watched_true_rule {
            None
        } else {
            filter
                .sort_by
                .iter()
                .any(|s| matches!(s, api::ItemSortBy::DatePlayed))
                .then(|| {
                    filter
                        .user_id
                        .as_ref()
                })
                .flatten()
        };

        // When sorting by a RemuxDB metric, scan its dedicated descending index and
        // probe the already-filtered media rows by primary key. This avoids sorting
        // the complete filtered set before LIMIT can stop the scan.
        let pop_column: Option<&'static str> = filter
            .sort_by
            .iter()
            .find_map(|s| match s {
                api::ItemSortBy::PopularityAllTime => Some("popularity_all_time"),
                api::ItemSortBy::TrendingWeek => Some("trending_weekly"),
                api::ItemSortBy::TrendingMonth => Some("trending_monthly"),
                api::ItemSortBy::PopularityDay => Some("popularity_daily"),
                api::ItemSortBy::PopularityWeek => Some("popularity_weekly"),
                api::ItemSortBy::PopularityMonth => Some("popularity_monthly"),
                _ => None,
            });
        let mut pop_joined = false;

        // No SortBy on a plain media query: sort and page only the ids, then join
        // the page back for the full rows. Sorting `SELECT *` rows kept every
        // full row up to OFFSET + LIMIT in the sorter (hundreds of MB for a deep
        // page of a large library). `page` is the outer loop of the CROSS JOIN,
        // so rows come out in its order with one primary-key lookup each and no
        // second sort. Must match the conditions of the fallback ORDER BY below.
        let default_sort_page_by_id = filter
            .sort_by
            .is_empty()
            && !use_recursive
            && !is_manual_collection
            && !filter.sort_by_channel_order
            && !is_channel_query
            && filter
                .title_contains
                .is_none();

        let mut count_qb;
        let mut records_qb;

        if use_recursive && !is_genre_scope_query {
            let parent_id = filter
                .parent_id
                .as_ref()
                .unwrap();

            count_qb = sqlx::QueryBuilder::new(
                "WITH RECURSIVE subtree AS (SELECT id FROM media WHERE parent_id = ",
            );
            count_qb.push_bind(parent_id);
            count_qb.push(
                " UNION ALL SELECT m.id FROM media m INNER JOIN subtree s ON m.parent_id = s.id\
                ) SELECT COUNT(*) as count FROM media WHERE id IN (SELECT id FROM subtree) AND 1=1",
            );

            records_qb = sqlx::QueryBuilder::new(
                "WITH RECURSIVE subtree AS (SELECT id FROM media WHERE parent_id = ",
            );
            records_qb.push_bind(parent_id);
            if let Some(uid) = date_played_uid {
                // CROSS JOIN prevents SQLite from reordering the tables, forcing
                // user_media_state as the outer loop. Combined with
                // idx_ums_user_last_played(user_id, last_played_at DESC), SQLite
                // scans the user's plays in order and can stop at LIMIT without
                // sorting the full result set. The join condition is in WHERE so
                // the planner still applies it as a filter (not a cartesian product).
                records_qb.push(
                    " UNION ALL SELECT m.id FROM media m INNER JOIN subtree s ON m.parent_id = s.id\
                    ) SELECT media.* FROM user_media_state dp CROSS JOIN media \
                    WHERE dp.user_id = ",
                );
                records_qb.push_bind(uid);
                records_qb.push(" AND dp.media_id = media.id AND media.id IN (SELECT id FROM subtree) AND 1=1");
            } else {
                records_qb.push(
                    " UNION ALL SELECT m.id FROM media m INNER JOIN subtree s ON m.parent_id = s.id\
                    ) SELECT * FROM media WHERE id IN (SELECT id FROM subtree) AND 1=1",
                );
            }
        } else if use_recursive && is_genre_scope_query {
            // CTE at top level so we can reference it in the relation subquery below,
            // but the base query is plain — no id IN subtree baked in.
            let parent_id = filter
                .parent_id
                .as_ref()
                .unwrap();

            count_qb = sqlx::QueryBuilder::new(
                "WITH RECURSIVE subtree AS (SELECT id FROM media WHERE parent_id = ",
            );
            count_qb.push_bind(parent_id);
            count_qb.push(
                " UNION ALL SELECT m.id FROM media m INNER JOIN subtree s ON m.parent_id = s.id\
                ) SELECT COUNT(*) as count FROM media WHERE 1=1",
            );

            records_qb = sqlx::QueryBuilder::new(
                "WITH RECURSIVE subtree AS (SELECT id FROM media WHERE parent_id = ",
            );
            records_qb.push_bind(parent_id);
            if let Some(uid) = date_played_uid {
                records_qb.push(
                    " UNION ALL SELECT m.id FROM media m INNER JOIN subtree s ON m.parent_id = s.id\
                    ) SELECT media.* FROM user_media_state dp CROSS JOIN media \
                    WHERE dp.user_id = ",
                );
                records_qb.push_bind(uid);
                records_qb.push(" AND dp.media_id = media.id AND 1=1");
            } else {
                records_qb.push(
                    " UNION ALL SELECT m.id FROM media m INNER JOIN subtree s ON m.parent_id = s.id\
                    ) SELECT * FROM media WHERE 1=1",
                );
            }
        } else if is_manual_collection {
            let collection_id = filter
                .parent_id
                .as_ref()
                .unwrap();

            count_qb = sqlx::QueryBuilder::new(
                "SELECT COUNT(*) as count FROM media \
                 JOIN media_relations mr ON mr.right_media_id = media.id \
                 AND mr.role = 'collection' AND mr.left_media_id = ",
            );
            count_qb.push_bind(collection_id);
            count_qb.push(" WHERE 1=1");

            if let Some(uid) = date_played_uid {
                records_qb = sqlx::QueryBuilder::new(
                    "SELECT media.* FROM user_media_state dp CROSS JOIN media \
                     JOIN media_relations mr ON mr.right_media_id = media.id \
                     AND mr.role = 'collection' AND mr.left_media_id = ",
                );
                records_qb.push_bind(collection_id);
                records_qb.push(" WHERE dp.user_id = ");
                records_qb.push_bind(uid);
                records_qb.push(" AND dp.media_id = media.id AND 1=1");
            } else {
                records_qb = sqlx::QueryBuilder::new(
                    "SELECT media.* FROM media \
                     JOIN media_relations mr ON mr.right_media_id = media.id \
                     AND mr.role = 'collection' AND mr.left_media_id = ",
                );
                records_qb.push_bind(collection_id);
                records_qb.push(" WHERE 1=1");
            }
        } else {
            if let Some(ref cte) = watched_cte_sql {
                count_qb = sqlx::QueryBuilder::new(format!(
                    "{cte}SELECT COUNT(*) as count \
                     FROM watched_dates wd JOIN media ON media.id = wd.effective_id WHERE 1=1"
                ));
                records_qb = sqlx::QueryBuilder::new(format!(
                    "{cte}SELECT media.* \
                     FROM watched_dates wd JOIN media ON media.id = wd.effective_id WHERE 1=1"
                ));
            } else {
                count_qb = sqlx::QueryBuilder::new(
                    "SELECT COUNT(*) as count FROM media WHERE 1=1",
                );
                if let Some(uid) = date_played_uid {
                    records_qb = sqlx::QueryBuilder::new(
                        "SELECT media.* FROM user_media_state dp \
                     CROSS JOIN media WHERE dp.user_id = ",
                    );
                    records_qb.push_bind(uid);
                    records_qb.push(" AND media.id = dp.media_id AND 1=1");
                } else if pop_column.is_some() {
                    pop_joined = true;
                    // Build a CTE over the media table so the WHERE conditions loop
                    // below can fill it once. After the loop we close the CTE and
                    // wrap it in a UNION ALL: arm 1 drives from the selected metrics
                    // index (scored items in descending order), arm 2
                    // streams unscored items via NOT EXISTS. SQLite evaluates UNION ALL
                    // arms as coroutines — no global sort, LIMIT stops after arm 1 if
                    // there are enough scored items.
                    records_qb = sqlx::QueryBuilder::new(
                        "WITH filtered AS (SELECT media.* FROM media WHERE 1=1",
                    );
                } else if default_sort_page_by_id {
                    // Closed after LIMIT/OFFSET, see `default_sort_page_by_id`.
                    records_qb = sqlx::QueryBuilder::new(DEFAULT_SORT_PAGE_SELECT);
                } else {
                    records_qb =
                        sqlx::QueryBuilder::new("SELECT * FROM media WHERE 1=1");
                }
            } // end else (non-CTE path)
        }

        // Pre-fetch in-progress media IDs — JOIN media so kind and date filters are applied
        // here rather than in the main query. The main query then contains only
        // `WHERE media.id IN (ids)` which forces SQLite to use individual PK lookups
        // (O(n_ids)) instead of scanning the entire kind-filtered media table (O(total_media)).
        let resumable_ids: Option<Vec<uuid::Uuid>> =
            if let Some(usf) = &filter.user_state {
                if usf.resumable == Some(true) {
                    let ids: Vec<uuid::Uuid> = if let Some(user_id) = &usf.user_id {
                        // Drive from user_media_state (small, indexed by user_id) and
                        // check media conditions via a correlated EXISTS so SQLite does
                        // one PK lookup per in-progress item instead of materialising
                        // the entire kind/date-filtered media set.
                        let mut pre_qb = sqlx::QueryBuilder::new(
                            "SELECT media_id FROM user_media_state \
                         WHERE user_id = ",
                        );
                        pre_qb.push_bind(user_id);
                        pre_qb.push(" AND playback_position > 0");
                        let needs_media_filter = filter
                            .kind
                            .as_ref()
                            .map(|k| !k.is_empty())
                            .unwrap_or(false)
                            || filter
                                .digital_released_before
                                .is_some();
                        if needs_media_filter {
                            pre_qb.push(
                                " AND EXISTS (SELECT 1 FROM media \
                             WHERE id = media_id AND 1=1",
                            );
                            if let Some(kinds) = &filter.kind {
                                if !kinds.is_empty() {
                                    pre_qb.push(" AND kind IN (");
                                    let mut sep = pre_qb.separated(", ");
                                    for k in kinds {
                                        sep.push_bind(k);
                                    }
                                    pre_qb.push(")");
                                }
                            }
                            if let Some(&threshold) = filter
                                .digital_released_before
                                .as_ref()
                            {
                                push_release_date_filter(
                                    &mut pre_qb,
                                    "media",
                                    threshold,
                                    true,
                                );
                            }
                            pre_qb.push(")");
                        }
                        pre_qb
                            .build_query_scalar::<uuid::Uuid>()
                            .fetch_all(db)
                            .await?
                    } else {
                        vec![]
                    };
                    Some(ids)
                } else {
                    None
                }
            } else {
                None
            };

        for qb in [&mut count_qb, &mut records_qb] {
            if is_genre_scope_query {
                // Filter genres by their media_relations to items within the parent scope.
                if use_recursive {
                    qb.push(
                        " AND id IN (\
                            SELECT DISTINCT mr.right_media_id FROM media_relations mr \
                            WHERE mr.left_media_id IN (SELECT id FROM subtree)\
                        )",
                    );
                } else if is_manual_collection {
                    let cid = filter
                        .parent_id
                        .as_ref()
                        .unwrap();
                    qb.push(
                        " AND id IN (\
                            SELECT DISTINCT mr.right_media_id FROM media_relations mr \
                            WHERE mr.left_media_id IN (\
                                SELECT right_media_id FROM media_relations \
                                WHERE left_media_id = ",
                    );
                    qb.push_bind(cid);
                    qb.push(" AND role = 'collection'))");
                }
            } else if !use_recursive && !is_manual_collection && !is_smart_collection {
                if let Some(parent_id) = &filter.parent_id {
                    qb.push(" AND parent_id = ")
                        .push_bind(parent_id);
                }
                if let Some(parent_ids) = &filter.parent_ids {
                    if !parent_ids.is_empty() {
                        qb.push(" AND parent_id IN (");
                        let mut sep = qb.separated(", ");
                        for id in parent_ids {
                            sep.push_bind(id);
                        }
                        qb.push(")");
                    }
                }
            }
            if let Some(related_kinds) = &filter.genre_related_kinds {
                if !related_kinds.is_empty() {
                    qb.push(
                        " AND id IN (\
                            SELECT DISTINCT mr.right_media_id FROM media_relations mr \
                            JOIN media item ON item.id = mr.left_media_id \
                            WHERE item.kind IN (",
                    );
                    let mut sep = qb.separated(", ");
                    for k in related_kinds {
                        sep.push_bind(k);
                    }
                    qb.push(")");
                    if is_genre_scope_query {
                        if let Some(ref rules) = filter.filter_rules {
                            qb.push(
                                " AND item.id IN (SELECT media.id FROM media WHERE 1 = 1",
                            );
                            apply_filter_rules(
                                qb,
                                rules,
                                filter
                                    .user_id
                                    .as_ref(),
                                // Independent subquery: it does not join the
                                // watched CTE, so the played-true rule must be
                                // applied inline rather than suppressed.
                                false,
                            );
                            qb.push(")");
                        }
                    }
                    qb.push(")");
                }
            }
            if let Some(grandparent_id) = &filter.grandparent_id {
                qb.push(" AND grandparent_id = ")
                    .push_bind(grandparent_id);
            }
            if let Some(ids) = &filter.grandparent_ids {
                if !ids.is_empty() {
                    qb.push_in("grandparent_id", ids);
                }
            }
            if let Some(promoted) = &filter.promoted {
                qb.push(" AND promoted = ")
                    .push_bind(promoted);
            }
            if let Some(kind) = &filter.kind {
                if resumable_ids.is_none() {
                    qb.push_in("kind", &kind);
                }
                // Scope playlist visibility: show only public playlists or those owned by the caller.
                let has_playlist = kind
                    .iter()
                    .any(|k| *k == MediaKind::Playlist);
                if has_playlist {
                    if let Some(uid) = filter.user_id {
                        qb.push(" AND (kind != 'playlist' OR public = 1 OR user_id = ");
                        qb.push_bind(uid);
                        qb.push(")");
                    } else {
                        qb.push(" AND (kind != 'playlist' OR public = 1)");
                    }
                }
            }
            // Like Jellyfin's extras, a trailer is nobody's child and no
            // library item: it is only listed as its owner's local trailer.
            // Asked for by id it is found, so a client can open and play it.
            // A recording is listed under Live TV and in its own library only.
            if filter
                .kind
                .as_ref()
                .is_none_or(|kinds| kinds.is_empty())
                && filter
                    .id
                    .is_none()
            {
                qb.push(" AND kind NOT IN ('trailer', 'recording')");
            }
            if let Some(kinds) = &filter.collection_media_kinds {
                if kinds.is_empty() {
                    qb.push(" AND 1 = 0");
                } else {
                    qb.push(" AND collection_media_kind IN (");
                    let mut sep = qb.separated(", ");
                    for kind in kinds {
                        sep.push_bind(kind);
                    }
                    qb.push(")");
                }
            }
            if let Some(kinds) = &filter.album_kinds {
                if !kinds.is_empty() {
                    // Only the requested release kinds; albums without a stored
                    // kind (NULL) are treated as albums and always included.
                    qb.push(" AND (album_kind IS NULL OR album_kind IN (");
                    let mut sep = qb.separated(", ");
                    for k in kinds {
                        sep.push_bind(k);
                    }
                    qb.push("))");
                }
            }
            if let Some(id) = &filter.id {
                qb.push_in("id", &id);
            }

            if let Some(genre_ids) = &filter.genre_ids {
                if !genre_ids.is_empty() {
                    // Direct relation (album/artist/movie → genre), plus a
                    // fallback for tracks: music genres are persisted at
                    // album level only, so inherit them from the parent album.
                    //
                    // Driven from media_relations (seeking
                    // idx_media_relations_right_left(right_media_id, left_media_id))
                    // rather than a correlated EXISTS per `media` row: the EXISTS
                    // form gives the planner nothing to seek on media itself, so
                    // it degenerates into a full scan of every row in `media`
                    // (every kind, not just genre-taggable content) re-running
                    // the relation lookup for each one — confirmed via slow-query
                    // logging against a real library (some single evaluations
                    // took 18s+, and this filter is what Moonfin's per-genre
                    // "shelf" requests hit, fired ~30+ at once).
                    qb.push(" AND (media.id IN (SELECT mr.left_media_id FROM media_relations mr WHERE mr.right_media_id IN (");
                    let mut sep = qb.separated(", ");
                    for id in genre_ids {
                        sep.push_bind(id);
                    }
                    qb.push(")) OR (media.kind = 'track' AND media.parent_id IN (SELECT mr2.left_media_id FROM media_relations mr2 JOIN media p ON p.id = mr2.left_media_id WHERE mr2.right_media_id IN (");
                    let mut sep = qb.separated(", ");
                    for id in genre_ids {
                        sep.push_bind(id);
                    }
                    qb.push(") AND p.kind = 'album')))");
                }
            }

            if let Some(artist_ids) = &filter.artist_ids {
                if !artist_ids.is_empty() {
                    qb.push(" AND (parent_id IN (");
                    let mut sep = qb.separated(", ");
                    for id in artist_ids {
                        sep.push_bind(id);
                    }
                    qb.push(") OR grandparent_id IN (");
                    let mut sep = qb.separated(", ");
                    for id in artist_ids {
                        sep.push_bind(id);
                    }
                    qb.push("))");
                }
            }

            if let Some(user_state_filter) = &filter.user_state {
                push_user_flag_filter(
                    qb,
                    user_state_filter.user_id,
                    "watchlist",
                    user_state_filter.watchlist,
                );
                push_user_flag_filter(
                    qb,
                    user_state_filter.user_id,
                    "ignored",
                    user_state_filter.ignored,
                );
                push_user_flag_filter(
                    qb,
                    user_state_filter.user_id,
                    "favorite",
                    user_state_filter.favorite,
                );
                push_user_liked_filter(
                    qb,
                    user_state_filter.user_id,
                    user_state_filter.liked,
                );

                if user_state_filter.played == Some(true) {
                    push_played_filter(
                        qb,
                        user_state_filter
                            .user_id
                            .as_ref(),
                    );
                }

                // played=false (unplayed).
                // sync_series_played_state keeps the series' own play_count
                // in sync with its episodes, so a simple NOT EXISTS on the row
                // itself works for both movies and series — no need to traverse
                // the episode tree.
                if user_state_filter.played == Some(false) {
                    push_unplayed_filter(
                        qb,
                        user_state_filter
                            .user_id
                            .as_ref(),
                    );
                }

                // resumable — IDs pre-fetched above; bind directly so SQLite uses PK
                // lookups instead of scanning all kind-matching media rows.
                if user_state_filter.resumable == Some(true) {
                    if let Some(ref ids) = resumable_ids {
                        if ids.is_empty() {
                            qb.push(" AND 1=0");
                        } else {
                            qb.push(" AND media.id IN (");
                            let mut sep = qb.separated(", ");
                            for id in ids {
                                sep.push_bind(*id);
                            }
                            qb.push(")");
                        }
                    }
                }
            }

            if let Some(years) = &filter.years {
                if !years.is_empty() {
                    qb.push(" AND CAST(strftime('%Y', released_at) AS INTEGER) IN (");
                    let mut sep = qb.separated(", ");
                    for y in years {
                        sep.push_bind(y);
                    }
                    qb.push(")");
                }
            }

            if let Some(ratings) = &filter.official_ratings {
                if !ratings.is_empty() {
                    qb.push(" AND certification IN (");
                    let mut sep = qb.separated(", ");
                    for r in ratings {
                        sep.push_bind(r);
                    }
                    qb.push(")");
                }
            }

            if let Some(s) = &filter.name_starts_with {
                // LIKE is case-insensitive for ASCII in SQLite; no UPPER() needed.
                // A COLLATE NOCASE index on title can satisfy this as a prefix scan.
                qb.push(format!(" AND {title_sql} LIKE "))
                    .push_bind(format!("{}%", s));
            }

            if let Some(s) = &filter.name_starts_with_or_greater {
                qb.push(format!(" AND {title_sql} >= "))
                    .push_bind(s.clone())
                    .push(" COLLATE NOCASE");
            }

            if let Some(s) = &filter.name_less_than {
                qb.push(format!(" AND {title_sql} < "))
                    .push_bind(s.clone())
                    .push(" COLLATE NOCASE");
            }

            if let Some(s) = &filter.title_contains {
                let pattern = format!("%{}%", s);
                match &filter.metadata_language {
                    None => {
                        qb.push(" AND title LIKE ")
                            .push_bind(pattern);
                    }
                    Some(lang) => {
                        // Match the reader's language and the server-language title.
                        qb.push(" AND (title LIKE ")
                            .push_bind(pattern.clone())
                            .push(
                                " OR media.id IN (SELECT media_id FROM media_translations \
                                 WHERE language IN (",
                            )
                            .push(super::language_list_sql(lang))
                            .push(")");
                        if let Some(kind) = &filter.kind {
                            qb.push_in("kind", kind);
                        }
                        qb.push(" AND title LIKE ")
                            .push_bind(pattern)
                            .push("))");
                    }
                }
            }

            if let Some(ids) = &filter.any_provider_ids {
                if ids.is_empty() {
                    qb.push(" AND 0");
                } else {
                    qb.push(" AND (");
                    let mut first = true;
                    for tmdb in &ids.tmdb {
                        if !first {
                            qb.push(" OR ");
                        }
                        first = false;
                        qb.push(
                            "CAST(json_extract(external_ids, '$.tmdb') AS TEXT) = ",
                        )
                        .push_bind(tmdb.to_string());
                    }
                    for imdb in &ids.imdb {
                        if !first {
                            qb.push(" OR ");
                        }
                        first = false;
                        qb.push("json_extract(external_ids, '$.imdb') = ")
                            .push_bind(imdb);
                    }
                    for tvdb in &ids.tvdb {
                        if !first {
                            qb.push(" OR ");
                        }
                        first = false;
                        qb.push(
                            "CAST(json_extract(external_ids, '$.tvdb') AS TEXT) = ",
                        )
                        .push_bind(tvdb.to_string());
                    }
                    qb.push(")");
                }
            }

            if let Some(idx) = &filter.index_number {
                qb.push(" AND idx = ")
                    .push_bind(idx);
            }
            if let Some(idx) = &filter.parent_index_number {
                qb.push(" AND parent_idx = ")
                    .push_bind(idx);
            }

            if let Some(statuses) = &filter.series_status {
                if !statuses.is_empty() {
                    qb.push(" AND media.status IN (");
                    let mut sep = qb.separated(", ");
                    for status in statuses {
                        sep.push_bind(status.to_string());
                    }
                    qb.push(")");
                }
            }

            if let Some(true) = &filter.has_trailer {
                qb.push(" AND json_array_length(trailers) > 0");
            }
            if let Some(false) = &filter.has_trailer {
                qb.push(" AND (trailers IS NULL OR json_array_length(trailers) = 0)");
            }

            if let Some(studio_ids) = &filter.studio_ids {
                push_related_to_any(qb, studio_ids);
            }

            if let Some(person_ids) = &filter.person_ids {
                push_related_to_any_with_roles(
                    qb,
                    person_ids,
                    filter
                        .person_types
                        .as_deref(),
                );
            }

            // GetItemsQuery.tags: item must have ANY of these tags
            if let Some(tags) = &filter.tags {
                push_has_any_tag(qb, tags, false);
            }

            if let Some(enabled) = &filter.enabled {
                qb.push(" AND enabled = ")
                    .push_bind(*enabled);
            }

            if let Some(c) = &filter.country_filter {
                qb.push(" AND country = ")
                    .push_bind(c.to_uppercase());
            }

            if let Some(g) = &filter.iptv_group_filter {
                qb.push(" AND json_extract(external_ids, '$.iptv_group') = ")
                    .push_bind(g);
            }

            if let Some(parent_enabled) = &filter.parent_enabled {
                // A channel has no parent; only guide programs need their
                // parent channel's enabled state checked.
                qb.push(" AND (kind != 'tv_program' OR parent_id IN (SELECT id FROM media WHERE kind = 'tv_channel' AND enabled = ")
                    .push_bind(*parent_enabled)
                    .push("))");
            }

            if let Some(has_aired) = filter.has_aired {
                if has_aired {
                    qb.push(" AND live_end < datetime('now')");
                } else {
                    qb.push(" AND (live_end IS NULL OR live_end >= datetime('now'))");
                }
            }

            if let Some(min_end) = &filter.min_end_date {
                qb.push(" AND (live_end IS NULL OR live_end >= ")
                    .push_bind(min_end)
                    .push(")");
            }

            if let Some(max_start) = &filter.max_start_date {
                qb.push(" AND live_start <= ")
                    .push_bind(max_start);
            }

            if let Some(kinds) = &filter.program_kinds {
                if !kinds.is_empty() {
                    qb.push_in("program_kind", kinds);
                }
            }

            if let Some(&threshold) = filter
                .digital_released_before
                .as_ref()
            {
                if resumable_ids.is_none() {
                    // Parent fallback (correlated subquery to parent row) is only
                    // meaningful for episodes that have no own air date and must
                    // inherit the series premiere. For Movie/Series/Track/etc.
                    // parent_id is NULL so the subquery always returns NULL — it's
                    // pure overhead. Enable only when the query may include episodes.
                    let needs_parent_fallback = filter
                        .kind
                        .as_ref()
                        .map(|k| {
                            k.is_empty()
                                || k.iter()
                                    .any(|k| matches!(k, MediaKind::Episode))
                        })
                        .unwrap_or(true);
                    // Only dated kinds carry a release date (matches
                    // `release_date_applies` in `get_by_jellyfin_filter`); people,
                    // collections, artists, playlists, folders, channels etc. must
                    // not be dropped by a query that mixes them with dated kinds.
                    qb.push(
                        " AND (media.kind NOT IN \
                         ('movie', 'series', 'season', 'episode') OR (1 = 1",
                    );
                    push_release_date_filter(
                        qb,
                        "media",
                        threshold,
                        needs_parent_fallback,
                    );
                    qb.push(")");
                    let may_hold_seasons = filter
                        .kind
                        .as_ref()
                        .map(|k| {
                            k.is_empty()
                                || k.iter()
                                    .any(|k| matches!(k, MediaKind::Season))
                        })
                        .unwrap_or(true);
                    if may_hold_seasons {
                        qb.push(" OR ");
                        push_undated_season_release_filter(qb, "media", threshold);
                    }
                    qb.push(")");
                }
            }

            if let Some(after) = filter.released_after {
                qb.push(" AND released_at >= ")
                    .push_bind(after);
            }

            if !is_genre_scope_query {
                if let Some(ref f) = filter.filter_rules {
                    // When the query targets child types (episodes/seasons), the
                    // collection filter rules describe which series qualify — not the
                    // episode rows themselves. Apply them via a grandparent subquery so
                    // only children of matching series are returned.
                    let all_episode_or_season = filter
                        .kind
                        .as_ref()
                        .map(|k| {
                            !k.is_empty()
                                && k.iter()
                                    .all(|k| {
                                        matches!(
                                            k,
                                            MediaKind::Episode | MediaKind::Season
                                        )
                                    })
                        })
                        .unwrap_or(false);

                    if all_episode_or_season {
                        push_child_collection_rules(
                            qb,
                            f,
                            filter
                                .user_id
                                .as_ref(),
                            upcoming_is_episode_level(
                                filter
                                    .parent
                                    .as_ref(),
                                filter
                                    .kind
                                    .as_deref(),
                            ),
                        );
                    } else {
                        apply_filter_rules(
                            qb,
                            f,
                            filter
                                .user_id
                                .as_ref(),
                            use_watched_cte,
                        );
                    }
                }
            }
            if let Some(ref ids) = filter.exclude_ids {
                if !ids.is_empty() {
                    qb.push(" AND media.id NOT IN (");
                    let mut sep = qb.separated(", ");
                    for id in ids {
                        sep.push_bind(*id);
                    }
                    qb.push(")");
                }
            }
            // Policy filters (rating, tags, smart policy rules) must not apply to
            // container rows (Collection/Folder/Playlist), see AGENTS.md. They do
            // apply to music and live TV, which have no rating, so a rating rule
            // hides them. All four policy conditions live here: one place, one guard.
            let container_only = filter
                .kind
                .as_deref()
                .map_or(false, kinds_are_container_only);

            if !container_only {
                push_policy_conditions(qb, filter);
            }

            // Hide specific collections from browse views per the user's
            // policy — the one deliberate exception to "policy filters don't
            // apply to containers" (see AGENTS.md). Applied here (in SQL,
            // gated the opposite way — only when container_only) rather than
            // as a post-query Rust filter, so it composes correctly with
            // LIMIT/OFFSET and count_qb's total stays accurate.
            if container_only {
                if let Some(ref pf) = filter.policy_filter {
                    push_collection_visibility(qb, pf);
                }
            }
        }

        // Close the filtered CTE and build the UNION ALL structure.
        // Arm 1 joins media_metrics → filtered driving from the selected metric
        // index, producing scored items in descending order without a sort step.
        // Arm 2 streams unscored items after arm 1 is exhausted.
        if pop_joined {
            let column = pop_column.unwrap();
            // CROSS JOIN forces media_metrics as the outer loop (SQLite docs:
            // "CROSS JOIN prevents the optimizer from rearranging table order").
            // This guarantees SQLite walks the selected metric index in DESC order
            // and probes the filtered CTE by PK, producing scored items in score
            // order without a sort step.
            records_qb.push(format!(
                ") SELECT m.* FROM (\
                 SELECT f.* FROM media_metrics pop CROSS JOIN filtered f \
                 WHERE f.id = pop.media_id AND pop.{column} IS NOT NULL \
                 UNION ALL \
                 SELECT f.* FROM filtered f \
                 WHERE NOT EXISTS (\
                     SELECT 1 FROM media_metrics p \
                     WHERE p.media_id = f.id AND p.{column} IS NOT NULL\
                 )\
                ) m"
            ));
        }

        // Apply ORDER BY driven by the sort_by field, with per-kind fallbacks.
        if !filter
            .sort_by
            .is_empty()
        {
            let mut order_clauses: Vec<String> = filter
                .sort_by
                .iter()
                .enumerate()
                .map(|(i, sort)| {
                    let order = filter
                        .sort_order
                        .get(i)
                        .or_else(|| filter.sort_order.first())
                        .copied()
                        .unwrap_or(api::SortOrder::Ascending);
                    let dir = match order {
                        api::SortOrder::Ascending => "ASC",
                        api::SortOrder::Descending => "DESC",
                    };
                    // BLOB literal for correlated user_media_state lookups in
                    // ORDER BY (user-data sorts: PlayCount, IsPlayed, ...).
                    let user_hex = filter
                        .user_id
                        .as_ref()
                        .map(|u| format!("X'{}'", u.simple()));
                    let col = match sort {
                        api::ItemSortBy::SortName | api::ItemSortBy::Name => {
                            format!("{title_sql} COLLATE NOCASE {}", dir)
                        }
                        api::ItemSortBy::DateCreated => {
                            format!("{DATE_CREATED_ORDER_EXPR} {}", dir)
                        }
                        api::ItemSortBy::PremiereDate => {
                            // Upcoming queries filter on released_at and have no
                            // digital-release fallback. Keeping the same column
                            // in ORDER BY lets the (kind, released_at) index serve
                            // both the range and ordering without a temp sort.
                            if filter.released_after.is_some() {
                                format!("released_at {}", dir)
                            } else {
                                format!(
                                    "COALESCE(released_at, digital_released_at) {}",
                                    dir
                                )
                            }
                        }
                        api::ItemSortBy::ProductionYear => {
                            format!(
                                "COALESCE(released_at, digital_released_at) {}",
                                dir
                            )
                        }
                        api::ItemSortBy::DigitalReleaseDate => {
                            format!("COALESCE(digital_released_at, released_at) {}", dir)
                        }
                        api::ItemSortBy::StartDate => {
                            format!("live_start {}", dir)
                        }
                        api::ItemSortBy::CommunityRating => {
                            format!("COALESCE(rating_audience, rating_critic) {}", dir)
                        }
                        api::ItemSortBy::CriticRating => {
                            format!("COALESCE(rating_critic, 0) {}", dir)
                        }
                        api::ItemSortBy::AiredEpisodeOrder => {
                            format!(
                                "COALESCE(parent_idx, 999999) {dir}, COALESCE(idx, 999999) {dir}"
                            )
                        }
                        api::ItemSortBy::OfficialRating => {
                            format!("COALESCE(certification_age, 999999) {}", dir)
                        }
                        api::ItemSortBy::Artist => {
                            // Artist name: grandparent row for tracks, parent row for
                            // albums, own title for artist rows.
                            format!(
                                "CASE WHEN kind = 'track' THEN \
                                   COALESCE((SELECT {g_title} FROM media g WHERE g.id = media.grandparent_id), '') \
                                 WHEN kind = 'album' THEN \
                                   COALESCE((SELECT {p_title} FROM media p WHERE p.id = media.parent_id), '') \
                                 ELSE COALESCE({title_sql}, '') END COLLATE NOCASE {}",
                                dir
                            )
                        }
                        api::ItemSortBy::AlbumArtist => {
                            // Album artist: the artist of the album (parent row for
                            // albums, grandparent for tracks).
                            format!(
                                "CASE WHEN kind = 'track' THEN \
                                   COALESCE((SELECT {g_title} FROM media g WHERE g.id = media.grandparent_id), '') \
                                 WHEN kind = 'album' THEN \
                                   COALESCE((SELECT {p_title} FROM media p WHERE p.id = media.parent_id), '') \
                                 ELSE COALESCE({title_sql}, '') END COLLATE NOCASE {}",
                                dir
                            )
                        }
                        api::ItemSortBy::Album => {
                            // Album title: parent row for tracks, own title for albums.
                            format!(
                                "CASE WHEN kind = 'track' THEN \
                                   COALESCE((SELECT {p_title} FROM media p WHERE p.id = media.parent_id), '') \
                                 ELSE COALESCE({title_sql}, '') END COLLATE NOCASE {}",
                                dir
                            )
                        }
                        api::ItemSortBy::SeriesSortName => {
                            // Series name: grandparent row for episodes, parent row
                            // for seasons, own title for everything else.
                            format!(
                                "CASE WHEN kind = 'episode' THEN \
                                   COALESCE((SELECT {g_title} FROM media g WHERE g.id = media.grandparent_id), '') \
                                 WHEN kind = 'season' THEN \
                                   COALESCE((SELECT {p_title} FROM media p WHERE p.id = media.parent_id), '') \
                                 ELSE COALESCE({title_sql}, '') END COLLATE NOCASE {}",
                                dir
                            )
                        }
                        api::ItemSortBy::DateLastContentAdded => {
                            format!("{DATE_LAST_CONTENT_ADDED_SQL} {dir}")
                        }
                        api::ItemSortBy::IndexNumber => {
                            format!("COALESCE(idx, 999999) {}", dir)
                        }
                        api::ItemSortBy::ParentIndexNumber => {
                            format!("COALESCE(parent_idx, 999999) {}", dir)
                        }
                        api::ItemSortBy::Runtime => {
                            format!("COALESCE(runtime, 0) {}", dir)
                        }
                        api::ItemSortBy::DatePlayed => {
                            if use_watched_cte {
                                // CTE path: watched_dates is already JOINed into the query,
                                // wd.effective_date holds the pre-computed effective play date
                                // (rolling episode plays up to grandparent series).
                                let null_date = "0001-01-01 00:00:00";
                                format!("COALESCE(wd.effective_date, '{null_date}') {dir}")
                            } else if filter.user_id.is_some() {
                                // dp alias from the UMS-driven records_qb above.
                                // COALESCE with played_at: a synced/imported row may only
                                // carry the older column, and a fully-watched item's own
                                // completion time is still meaningful for ranking.
                                format!("COALESCE(dp.last_played_at, dp.played_at) {}", dir)
                            } else {
                                format!("{title_sql} COLLATE NOCASE {}", dir)
                            }
                        }
                        api::ItemSortBy::PlayCount => {
                            if let Some(uid) = &user_hex {
                                format!(
                                    "COALESCE((SELECT ums.play_count FROM user_media_state ums \
                                     WHERE ums.user_id = {uid} AND ums.media_id = media.id), 0) {}",
                                    dir
                                )
                            } else {
                                format!("{title_sql} COLLATE NOCASE {}", dir)
                            }
                        }
                        api::ItemSortBy::IsPlayed => {
                            if let Some(uid) = &user_hex {
                                // Played items first (ASC); NULL play state counts as unplayed.
                                format!(
                                    "CASE WHEN COALESCE((SELECT ums.play_count FROM user_media_state ums \
                                     WHERE ums.user_id = {uid} AND ums.media_id = media.id), 0) > 0 \
                                     THEN 0 ELSE 1 END {}",
                                    dir
                                )
                            } else {
                                format!("{title_sql} COLLATE NOCASE {}", dir)
                            }
                        }
                        api::ItemSortBy::IsUnplayed => {
                            if let Some(uid) = &user_hex {
                                // Unplayed items first (ASC).
                                format!(
                                    "CASE WHEN COALESCE((SELECT ums.play_count FROM user_media_state ums \
                                     WHERE ums.user_id = {uid} AND ums.media_id = media.id), 0) > 0 \
                                     THEN 1 ELSE 0 END {}",
                                    dir
                                )
                            } else {
                                format!("{title_sql} COLLATE NOCASE {}", dir)
                            }
                        }
                        api::ItemSortBy::IsFavoriteOrLiked => {
                            if let Some(uid) = &user_hex {
                                format!(
                                    "COALESCE((SELECT ums.favorite FROM user_media_state ums \
                                     WHERE ums.user_id = {uid} AND ums.media_id = media.id), 0) {}",
                                    dir
                                )
                            } else {
                                format!("{title_sql} COLLATE NOCASE {}", dir)
                            }
                        }
                        api::ItemSortBy::DateWatchlisted => {
                            if let Some(uid) = &user_hex {
                                format!(
                                    "(SELECT ums.watchlisted_at FROM user_media_state ums \
                                     WHERE ums.user_id = {uid} AND ums.media_id = media.id) {}",
                                    dir
                                )
                            } else {
                                format!("title COLLATE NOCASE {}", dir)
                            }
                        }
                        api::ItemSortBy::Random => "RANDOM()".to_string(),
                        api::ItemSortBy::ChannelOrder => {
                            format!("(sort_order IS NULL), COALESCE(sort_order, channel_position, channel_number, 999999) {dir}, {title_sql} COLLATE NOCASE")
                        }
                        api::ItemSortBy::DisplayOrder => {
                            format!("(sort_order IS NULL), COALESCE(sort_order, 999999) {dir}, {title_sql} COLLATE NOCASE")
                        }
                        api::ItemSortBy::SimilarityScore => {
                            // A `ForYou` collection's matches, best first;
                            // anything else sorts by name.
                            let pool = filter
                                .filter_rules
                                .as_ref()
                                .and_then(|f| f.for_you_rule())
                                .and_then(for_you_pool_ids)
                                .filter(|ids| !ids.is_empty());
                            match pool {
                                Some(ids) => format!("{} {dir}", for_you_rank_sql(&ids)),
                                None => format!("{title_sql} COLLATE NOCASE {dir}"),
                            }
                        }
                        api::ItemSortBy::CatalogOrder => {
                            let catalog_ids: Vec<String> = filter
                                .filter_rules
                                .iter()
                                .flat_map(|cf| cf.groups.iter().flat_map(|g| g.rules.iter()))
                                .find_map(|r| {
                                    if let sdks::remux::FilterRule::Catalog { catalog_ids, .. } = r {
                                        Some(catalog_ids.iter().map(|id| id.simple().to_string()).collect())
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or_default();
                            if !catalog_ids.is_empty() {
                                let in_clause = catalog_ids
                                    .iter()
                                    .map(|hex| format!("X'{hex}'"))
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                format!(
                                    "COALESCE((SELECT MIN(mr.weight) FROM media_relations mr \
                                     WHERE mr.right_media_id = media.id AND mr.role = 'catalog' \
                                     AND mr.left_media_id IN ({in_clause})), 999999) ASC"
                                )
                            } else {
                                format!("{title_sql} COLLATE NOCASE {dir}")
                            }
                        }
                        api::ItemSortBy::PopularityAllTime => {
                            "COALESCE((SELECT popularity_all_time FROM media_metrics \
                              WHERE media_id = media.id), 0) DESC"
                                .to_string()
                        }
                        api::ItemSortBy::PopularityDay => {
                            if pop_joined {
                                format!("pop.{} DESC NULLS LAST", pop_column.unwrap())
                            } else {
                                "COALESCE((SELECT popularity_daily FROM media_metrics \
                                  WHERE media_id = media.id), 0) DESC"
                                    .to_string()
                            }
                        }
                        api::ItemSortBy::PopularityWeek => {
                            if pop_joined {
                                format!("pop.{} DESC NULLS LAST", pop_column.unwrap())
                            } else {
                                "COALESCE((SELECT popularity_weekly FROM media_metrics \
                                  WHERE media_id = media.id), 0) DESC"
                                    .to_string()
                            }
                        }
                        api::ItemSortBy::PopularityMonth => {
                            if pop_joined {
                                format!("pop.{} DESC NULLS LAST", pop_column.unwrap())
                            } else {
                                "COALESCE((SELECT popularity_monthly FROM media_metrics \
                                  WHERE media_id = media.id), 0) DESC"
                                    .to_string()
                            }
                        }
                        api::ItemSortBy::TrendingWeek => {
                            if pop_joined {
                                format!("pop.{} DESC NULLS LAST", pop_column.unwrap())
                            } else {
                                "COALESCE((SELECT trending_weekly FROM media_metrics \
                                  WHERE media_id = media.id), 0) DESC"
                                    .to_string()
                            }
                        }
                        api::ItemSortBy::TrendingMonth => {
                            if pop_joined {
                                format!("pop.{} DESC NULLS LAST", pop_column.unwrap())
                            } else {
                                "COALESCE((SELECT trending_monthly FROM media_metrics \
                                  WHERE media_id = media.id), 0) DESC"
                                    .to_string()
                            }
                        }
                        api::ItemSortBy::Default => {
                            // Manual collections keep their curated order in
                            // media_relations.weight (`mr` is joined for them).
                            if is_manual_collection {
                                format!("mr.weight {}", dir)
                            } else {
                                format!("{title_sql} COLLATE NOCASE {}", dir)
                            }
                        }
                        // Default fallback
                        _ => format!("{title_sql} COLLATE NOCASE {}", dir),
                    };
                    col
                })
                .collect();
            if filter
                .title_contains
                .is_some()
            {
                order_clauses.insert(
                    0,
                    "CASE WHEN LOWER(kind) = 'person' THEN 1 ELSE 0 END".to_string(),
                );
            }
            // When pop_joined, ordering is handled inside the UNION ALL arms —
            // arm 1 walks the selected metric index in DESC order, arm 2 follows.
            // Pushing ORDER BY here would force a global sort over the whole result.
            if !pop_joined {
                records_qb.push(" ORDER BY ");
                records_qb.push(order_clauses.join(", "));
            }
        } else if is_manual_collection {
            records_qb.push(" ORDER BY mr.weight ASC");
        } else if filter.sort_by_channel_order {
            records_qb.push(
                " ORDER BY (SELECT COALESCE(c.sort_order, c.channel_position, c.channel_number, 999999) FROM media c WHERE c.id = media.parent_id)",
            );
        } else if is_channel_query {
            records_qb.push(
                format!(" ORDER BY (sort_order IS NULL), COALESCE(sort_order, channel_position, channel_number, 999999), {title_sql} COLLATE NOCASE"),
            );
        } else if filter
            .title_contains
            .is_some()
        {
            // Local searches use a contains predicate, but prefix matches are more
            // useful than titles that only contain the term later. Keep person rows
            // at the end because they are secondary search results in Jellyfin.
            records_qb
                .push(format!(
                    " ORDER BY CASE WHEN LOWER(kind) = 'person' THEN 2 WHEN {title_sql} LIKE "
                ))
                .push_bind(format!(
                    "{}%",
                    filter
                        .title_contains
                        .as_deref()
                        .unwrap_or_default()
                ))
                .push(format!(" THEN 0 ELSE 1 END, {title_sql} COLLATE NOCASE ASC"));
        } else {
            // Universal fallback when the client sends no SortBy.
            records_qb.push(default_sort_order_by(&title_sql));
        }

        if let Some(limit) = &filter.limit {
            records_qb
                .push(" LIMIT ")
                .push_bind(limit);
        } else if filter
            .offset
            .is_some()
            || default_sort_page_by_id
        {
            // On the id page, a LIMIT (even -1) also stops SQLite from
            // flattening the subquery into the join and dropping its ORDER BY.
            records_qb.push(" LIMIT -1");
        }
        if let Some(offset) = &filter.offset {
            records_qb
                .push(" OFFSET ")
                .push_bind(offset);
        }
        if default_sort_page_by_id {
            records_qb.push(DEFAULT_SORT_PAGE_JOIN);
        }

        let (count, records_result) = tokio::join!(
            async {
                if !filter.total_count {
                    return Ok(0_usize);
                }
                let query = count_qb.build();
                let row = query
                    .fetch_one(db)
                    .await;
                row.map(|r| r.get::<i64, _>(0) as usize)
            },
            async {
                let query = records_qb.build_query_as::<Media>();
                query
                    .fetch_all(db)
                    .await
            }
        );
        let mut records = records_result?;
        if !records.is_empty() {
            let ids: Vec<Uuid> = records
                .iter()
                .map(|m| m.id)
                .collect();
            if filter.include_tags != Some(false) {
                let mut tag_rows = Vec::new();
                for chunk in ids.chunks(SQLITE_VAR_LIMIT) {
                    let mut tags_qb = sqlx::QueryBuilder::new(
                        "SELECT media_id, tag FROM media_tags WHERE media_id IN (",
                    );
                    let mut sep = tags_qb.separated(", ");
                    for id in chunk {
                        sep.push_bind(id);
                    }
                    tags_qb.push(") ORDER BY tag");
                    tag_rows.extend(
                        tags_qb
                            .build()
                            .fetch_all(db)
                            .await?,
                    );
                }
                let mut tags_map: HashMap<Uuid, Vec<String>> = HashMap::new();
                for row in tag_rows {
                    let media_id: Uuid = row.get(0);
                    let tag: String = row.get(1);
                    tags_map
                        .entry(media_id)
                        .or_default()
                        .push(tag);
                }
                for media in &mut records {
                    if let Some(tags) = tags_map.remove(&media.id) {
                        media.tags = tags;
                    }
                }
            }

            let mut images_map = MediaImage::get_for_media_ids(db, &ids)
                .await
                .unwrap_or_default();
            for media in &mut records {
                media.images = images_map
                    .remove(&media.id)
                    .unwrap_or_default();
            }
        }

        let rel_ids: Vec<Uuid> = if filter.include_relations {
            records
                .iter()
                .filter(|m| {
                    matches!(
                        m.kind,
                        MediaKind::Movie
                            | MediaKind::Episode
                            | MediaKind::Series
                            | MediaKind::Season
                    )
                })
                .map(|m| m.id)
                .collect()
        } else {
            vec![]
        };
        if !rel_ids.is_empty() {
            let rel_rows: std::result::Result<Vec<_>, sqlx::Error> = async {
                let mut rows = Vec::new();
                for chunk in rel_ids.chunks(SQLITE_VAR_LIMIT) {
                    let mut g_qb = sqlx::QueryBuilder::new(
                        // Drive from media_relations using the left_media_id index.
                        // Filtering g.kind in SQL caused the planner to drive from the
                        // media table (scanning all persons/genres) instead — very slow.
                        // We filter by kind in Rust after the fetch.
                        "SELECT mr.left_media_id, mr.relation_id, mr.right_media_id, mr.weight, \
                         mr.role, mr.character, g.id, g.title, g.kind \
                         FROM media_relations mr \
                         JOIN media g ON g.id = mr.right_media_id \
                         WHERE mr.left_media_id IN (",
                    );
                    let mut sep = g_qb.separated(", ");
                    for id in chunk {
                        sep.push_bind(id);
                    }
                    g_qb.push(")");
                    if filter.include_people == Some(false) {
                        g_qb.push(
                            " AND (mr.role IS NULL OR mr.role NOT IN \
                             ('actor', 'director', 'writer', 'producer', 'creator'))",
                        );
                    }
                    g_qb.push(" ORDER BY mr.left_media_id, CASE WHEN mr.role = 'actor' THEN 0 ELSE 1 END, mr.weight");
                    rows.extend(
                        g_qb.build()
                            .fetch_all(db)
                            .await?,
                    );
                }
                Ok(rows)
            }
            .await;
            match rel_rows {
                Ok(rows) => {
                    let mut rels_map: HashMap<Uuid, Vec<(MediaRelation, Media)>> =
                        HashMap::new();
                    for row in rows {
                        let kind_str: String = row.get(8);
                        let Ok(kind) = MediaKind::try_from(kind_str) else {
                            continue;
                        };
                        if !matches!(
                            kind,
                            MediaKind::Genre
                                | MediaKind::MusicGenre
                                | MediaKind::Person
                                | MediaKind::Studio
                                | MediaKind::Country
                        ) {
                            continue;
                        }
                        let left_media_id: Uuid = row.get(0);
                        let rel = MediaRelation {
                            relation_id: row.get(1),
                            left_media_id,
                            right_media_id: row.get(2),
                            weight: row.get(3),
                            role: row.get(4),
                            character: row.get(5),
                            ..Default::default()
                        };
                        let related = Media {
                            id: row.get(6),
                            title: row.get(7),
                            kind,
                            ..Default::default()
                        };
                        rels_map
                            .entry(left_media_id)
                            .or_default()
                            .push((rel, related));
                    }
                    let related_ids: Vec<Uuid> = rels_map
                        .values()
                        .flat_map(|v| {
                            v.iter()
                                .map(|(_, m)| m.id)
                        })
                        .collect::<std::collections::HashSet<_>>()
                        .into_iter()
                        .collect();
                    let mut related_images =
                        MediaImage::get_for_media_ids(db, &related_ids)
                            .await
                            .unwrap_or_default();
                    for rels in rels_map.values_mut() {
                        for (_, m) in rels.iter_mut() {
                            if let Some(imgs) = related_images.remove(&m.id) {
                                m.images = imgs;
                            }
                        }
                    }
                    for media in &mut records {
                        if let Some(rels) = rels_map.remove(&media.id) {
                            media.relations = Some(rels);
                        }
                    }
                }
                Err(e) => {
                    warn!("failed to batch-load relations: {e}");
                }
            }
        }

        // exclude_childless needs child counts to decide what to drop; force them on.
        let effective_child_count =
            filter.include_child_count || filter.exclude_childless;

        // policy_filter scopes child-count queries to what the user can see.
        // Callers that have a user context (get_by_jellyfin_filter, items handlers)
        // pass it in; fall back to None when no user is involved.
        let child_policy_filter = filter
            .policy_filter
            .as_ref();

        let mut existence_only_ids: Vec<Uuid> = Vec::new();
        if effective_child_count && !records.is_empty() {
            let folder_ids: Vec<Uuid> = records
                .iter()
                .filter(|m| {
                    matches!(
                        m.kind,
                        MediaKind::Series
                            | MediaKind::Season
                            | MediaKind::Folder
                            | MediaKind::Album
                            | MediaKind::Artist
                    )
                })
                .map(|m| m.id)
                .collect();
            if !folder_ids.is_empty() {
                let cc_qb_rows = fetch_all_chunked(db, &folder_ids, |chunk| {
                    let mut cc_qb = sqlx::QueryBuilder::new(
                        "SELECT parent_id, COUNT(*) as cnt FROM media WHERE parent_id IN (",
                    );
                    let mut sep = cc_qb.separated(", ");
                    for id in chunk {
                        sep.push_bind(id);
                    }
                    // A series' trailers are not among its children.
                    cc_qb.push(") AND kind != 'trailer'");
                    if let Some(pf) = child_policy_filter {
                        apply_policy_filter_rules(
                            &mut cc_qb,
                            pf,
                            filter
                                .user_id
                                .as_ref(),
                            false,
                        );
                    }
                    cc_qb.push(" GROUP BY parent_id");
                    cc_qb
                })
                .await;
                match cc_qb_rows {
                    Ok(cc_rows) => {
                        let mut cc_map: HashMap<Uuid, i64> = HashMap::new();
                        for row in cc_rows {
                            let pid: Uuid = row.get(0);
                            let cnt: i64 = row.get(1);
                            cc_map.insert(pid, cnt);
                        }
                        for media in &mut records {
                            if let Some(&cnt) = cc_map.get(&media.id) {
                                media.child_count = Some(cnt);
                            }
                        }
                    }
                    Err(e) => {
                        warn!("failed to load child counts: {e}");
                    }
                }
            }

            // For playlists: count items via media_relations. A smart one (the
            // watchlist playlist) stores none and is counted by its filter below.
            let playlist_ids: Vec<Uuid> = records
                .iter()
                .filter(|m| {
                    m.kind == MediaKind::Playlist
                        && !matches!(m.collection_kind, Some(CollectionKind::Smart))
                })
                .map(|m| m.id)
                .collect();
            if !playlist_ids.is_empty() {
                let pl_qb_rows = fetch_all_chunked(db, &playlist_ids, |chunk| {
                    let mut pl_qb = sqlx::QueryBuilder::new(
                        "SELECT left_media_id, COUNT(*) FROM media_relations WHERE role = 'playlist' AND left_media_id IN (",
                    );
                    let mut sep = pl_qb.separated(", ");
                    for id in chunk {
                        sep.push_bind(id);
                    }
                    if let Some(pf) = child_policy_filter {
                        pl_qb.push(
                            ") AND right_media_id IN (SELECT id FROM media WHERE 1=1",
                        );
                        apply_policy_filter_rules(
                            &mut pl_qb,
                            pf,
                            filter
                                .user_id
                                .as_ref(),
                            false,
                        );
                        pl_qb.push(")");
                    } else {
                        pl_qb.push(")");
                    }
                    pl_qb.push(" GROUP BY left_media_id");
                    pl_qb
                })
                .await;
                match pl_qb_rows {
                    Ok(rows) => {
                        let mut cc_map: HashMap<Uuid, i64> = HashMap::new();
                        for row in rows {
                            let pid: Uuid = row.get(0);
                            let cnt: i64 = row.get(1);
                            cc_map.insert(pid, cnt);
                        }
                        for media in &mut records {
                            if playlist_ids.contains(&media.id) {
                                media.child_count = Some(
                                    *cc_map
                                        .get(&media.id)
                                        .unwrap_or(&0),
                                );
                            }
                        }
                    }
                    Err(e) => {
                        warn!("failed to load playlist child counts: {e}");
                    }
                }
            }

            // Batch child counts for smart/catalog collections in a single UNION ALL query
            // instead of one COUNT per collection (N+1). Collect the needed data first so
            // the immutable borrow on records is released before we write back.
            let smart_coll_data: Vec<(
                Uuid,
                Option<Vec<MediaKind>>,
                Option<remux_sdks::remux::CollectionFilter>,
            )> = records
                .iter()
                .filter(|m| {
                    matches!(m.kind, MediaKind::Collection | MediaKind::Playlist)
                        && matches!(m.collection_kind, Some(CollectionKind::Smart))
                })
                .map(|m| {
                    let kinds = m
                        .collection_media_kind
                        .as_ref()
                        .map(CollectionMediaKind::media_kinds);
                    (
                        m.id,
                        kinds,
                        m.parse_smart_filter()
                            .cloned(),
                    )
                })
                .collect();

            // `include_child_count` off means the counts only feed
            // `exclude_childless` (e.g. /userviews), so existence is enough and
            // the number is not reported.
            let existence_only = !filter.include_child_count;
            if existence_only {
                existence_only_ids = smart_coll_data
                    .iter()
                    .map(|(id, ..)| *id)
                    .collect();
            }
            if !smart_coll_data.is_empty() {
                // A ranked rule (`ForYou`, `RecentSeed`) reads its pool from
                // FOR_YOU_POOLS. To only decide whether to hide a collection,
                // nothing is ranked: with a `ForYou` seed or a resolved
                // attribute seed the user almost always has matches, so it is
                // listed (empty in the rare case all were played or hidden);
                // a title seed runs a check that stops at the first match
                // (see `ranked_rules_listed`). Without a seed the pool is
                // empty and the rule matches nothing. A count that is
                // reported ranks the pool first.
                let mut coll_pools = Vec::with_capacity(smart_coll_data.len());
                let mut seeded = vec![false; smart_coll_data.len()];
                for (n, (_, kinds, sf)) in smart_coll_data
                    .iter()
                    .enumerate()
                {
                    let pools = match (filter.user_id, sf) {
                        (Some(user_id), Some(sf))
                            if existence_only
                                && sf
                                    .for_you_rule()
                                    .is_some() =>
                        {
                            seeded[n] = ranked_rules_listed(
                                db,
                                &user_id,
                                sf,
                                kinds.as_deref(),
                                ranking_restrictions(filter, user_id).as_ref(),
                            )
                            .await
                            .unwrap_or_else(|e| {
                                warn!("failed to look up ranked seeds: {e}");
                                true
                            });
                            None
                        }
                        (Some(user_id), Some(sf))
                            if sf
                                .for_you_rule()
                                .is_some() =>
                        {
                            // Boxed: the ranking futures are large and this
                            // one would sit in every get_by_filter's.
                            match Box::pin(ranked_pools(
                                db,
                                &user_id,
                                sf,
                                kinds.as_deref(),
                                ranking_restrictions(filter, user_id).as_ref(),
                            ))
                            .await
                            {
                                Ok(pools) => Some(Arc::new(pools)),
                                Err(e) => {
                                    warn!("failed to rank a smart collection: {e}");
                                    None
                                }
                            }
                        }
                        _ => None,
                    };
                    coll_pools.push(pools);
                }
                let mut qb = sqlx::QueryBuilder::new("");
                for (n, (id, kinds, sf)) in smart_coll_data
                    .iter()
                    .enumerate()
                {
                    if n > 0 {
                        qb.push(" UNION ALL ");
                    }
                    qb.push("SELECT ");
                    qb.push_bind(*id);
                    if seeded[n] {
                        qb.push(", 1");
                        continue;
                    }
                    // Only deciding whether to hide an empty collection: stop at
                    // the first member instead of counting them all.
                    qb.push(if existence_only {
                        ", EXISTS (SELECT 1 FROM media WHERE 1=1"
                    } else {
                        ", COUNT(*) FROM media WHERE 1=1"
                    });
                    if let Some(ks) = kinds {
                        if !ks.is_empty() {
                            qb.push(" AND kind IN (");
                            let mut sep = qb.separated(", ");
                            for k in ks {
                                sep.push_bind(k.clone());
                            }
                            qb.push(")");
                        }
                    }
                    if let Some(sf) = sf {
                        let mut push_rules = || {
                            if ks_are_children(kinds.as_deref()) {
                                push_child_collection_rules(
                                    &mut qb,
                                    sf,
                                    filter
                                        .user_id
                                        .as_ref(),
                                    upcoming_is_episode_level(None, kinds.as_deref()),
                                );
                            } else {
                                apply_filter_rules(
                                    &mut qb,
                                    sf,
                                    filter
                                        .user_id
                                        .as_ref(),
                                    false,
                                );
                            }
                        };
                        match coll_pools[n].clone() {
                            Some(pools) => FOR_YOU_POOLS.sync_scope(pools, push_rules),
                            None => push_rules(),
                        }
                    }
                    // Who may see a recording depends on its channel, which the
                    // rules can't tell from its own row. Counted below.
                    let recordings =
                        kinds.as_deref() == Some(&[MediaKind::Recording][..]);
                    if let Some(pf) = child_policy_filter.filter(|_| !recordings) {
                        apply_policy_filter_rules(
                            &mut qb,
                            pf,
                            filter
                                .user_id
                                .as_ref(),
                            false,
                        );
                        // A smart collection of collections: members the user's
                        // policy hides must not be counted either.
                        if kinds
                            .as_deref()
                            .is_some_and(kinds_are_container_only)
                        {
                            push_collection_visibility(&mut qb, pf);
                        }
                    }
                    if existence_only {
                        qb.push(")");
                    }
                }
                match qb
                    .build()
                    .fetch_all(db)
                    .await
                {
                    Ok(rows) => {
                        let mut cc_map: HashMap<Uuid, i64> = HashMap::new();
                        for row in &rows {
                            cc_map.insert(row.get(0), row.get(1));
                        }
                        for media in &mut records {
                            if let Some(&cnt) = cc_map.get(&media.id) {
                                media.child_count = Some(cnt);
                            }
                        }
                    }
                    Err(e) => {
                        warn!("failed to batch child counts for smart collections: {e}")
                    }
                }
            }

            // For a restricted user, only the recordings of channels they see.
            if let Some(user_id) = filter.user_id
                && let Some(library) = records
                    .iter_mut()
                    .find(|m| {
                        m.collection_media_kind == Some(CollectionMediaKind::Recording)
                    })
                && let Some(user) = super::User::get_by_id(db, &user_id).await?
                && user_policy_filter(&user).is_some()
            {
                let visible =
                    Box::pin(super::RecordingTimer::visible_recordings(db, &user))
                        .await?;
                library.child_count = Some(visible.len() as i64);
            }

            // For series: populate recursive_item_count with total episode count
            let series_ids: Vec<Uuid> = records
                .iter()
                .filter(|m| m.kind == MediaKind::Series)
                .map(|m| m.id)
                .collect();
            if !series_ids.is_empty() {
                let ep_qb_rows = fetch_all_chunked(db, &series_ids, |chunk| {
                    let mut ep_qb = sqlx::QueryBuilder::new(
                        "SELECT grandparent_id, COUNT(*) as cnt FROM media WHERE kind = 'episode' AND grandparent_id IN (",
                    );
                    let mut sep = ep_qb.separated(", ");
                    for id in chunk {
                        sep.push_bind(id);
                    }
                    ep_qb.push(") GROUP BY grandparent_id");
                    ep_qb
                })
                .await;
                if let Ok(rows) = ep_qb_rows {
                    let mut map: HashMap<Uuid, i64> = HashMap::new();
                    for row in rows {
                        map.insert(row.get(0), row.get(1));
                    }
                    for media in &mut records {
                        if media.kind == MediaKind::Series {
                            media.recursive_item_count = map
                                .get(&media.id)
                                .copied();
                        }
                    }
                }
            }

            // For persons: count movies and series they appear in
            let person_ids: Vec<Uuid> = records
                .iter()
                .filter(|m| m.kind == MediaKind::Person)
                .map(|m| m.id)
                .collect();
            if !person_ids.is_empty() {
                // movie_count
                let movie_qb_rows = fetch_all_chunked(db, &person_ids, |chunk| {
                    let mut movie_qb = sqlx::QueryBuilder::new(
                        "SELECT mr.right_media_id, COUNT(DISTINCT mr.left_media_id) \
                     FROM media_relations mr \
                     JOIN media m ON m.id = mr.left_media_id AND m.kind = 'movie' \
                     WHERE mr.right_media_id IN (",
                    );
                    let mut sep = movie_qb.separated(", ");
                    for id in chunk {
                        sep.push_bind(id);
                    }
                    movie_qb.push(") GROUP BY mr.right_media_id");
                    movie_qb
                })
                .await;
                if let Ok(rows) = movie_qb_rows {
                    let mut map: HashMap<Uuid, i64> = HashMap::new();
                    for row in rows {
                        map.insert(row.get(0), row.get(1));
                    }
                    for media in &mut records {
                        if media.kind == MediaKind::Person {
                            media.movie_count = map
                                .get(&media.id)
                                .copied();
                        }
                    }
                }

                // series_count
                let series_qb_rows = fetch_all_chunked(db, &person_ids, |chunk| {
                    let mut series_qb = sqlx::QueryBuilder::new(
                        "SELECT mr.right_media_id, COUNT(DISTINCT mr.left_media_id) \
                     FROM media_relations mr \
                     JOIN media m ON m.id = mr.left_media_id AND m.kind = 'series' \
                     WHERE mr.right_media_id IN (",
                    );
                    let mut sep = series_qb.separated(", ");
                    for id in chunk {
                        sep.push_bind(id);
                    }
                    series_qb.push(") GROUP BY mr.right_media_id");
                    series_qb
                })
                .await;
                if let Ok(rows) = series_qb_rows {
                    let mut map: HashMap<Uuid, i64> = HashMap::new();
                    for row in rows {
                        map.insert(row.get(0), row.get(1));
                    }
                    for media in &mut records {
                        if media.kind == MediaKind::Person {
                            media.series_count = map
                                .get(&media.id)
                                .copied();
                        }
                    }
                }

                // child_count = movie_count + series_count
                for media in &mut records {
                    if media.kind == MediaKind::Person {
                        media.child_count = Some(
                            media
                                .movie_count
                                .unwrap_or(0)
                                + media
                                    .series_count
                                    .unwrap_or(0),
                        );
                    }
                }
            }

            // For genres: count movies and series tagged with them
            let genre_ids: Vec<Uuid> = records
                .iter()
                .filter(|m| m.kind == MediaKind::Genre)
                .map(|m| m.id)
                .collect();
            if !genre_ids.is_empty() {
                let movie_counts = count_related_items_by_kind(
                    db,
                    filter,
                    is_manual_collection,
                    use_recursive,
                    "movie",
                    &genre_ids,
                )
                .await;
                let series_counts = count_related_items_by_kind(
                    db,
                    filter,
                    is_manual_collection,
                    use_recursive,
                    "series",
                    &genre_ids,
                )
                .await;
                for media in &mut records {
                    if media.kind == MediaKind::Genre {
                        let movies = movie_counts
                            .get(&media.id)
                            .copied()
                            .unwrap_or(0);
                        let series = series_counts
                            .get(&media.id)
                            .copied()
                            .unwrap_or(0);
                        media.movie_count = Some(movies);
                        media.series_count = Some(series);
                        media.child_count = Some(movies + series);
                    }
                }
            }

            // For music genres: count tracks and albums tagged with them
            let music_genre_ids: Vec<Uuid> = records
                .iter()
                .filter(|m| m.kind == MediaKind::MusicGenre)
                .map(|m| m.id)
                .collect();
            if !music_genre_ids.is_empty() {
                let song_counts = count_related_items_by_kind(
                    db,
                    filter,
                    is_manual_collection,
                    use_recursive,
                    "track",
                    &music_genre_ids,
                )
                .await;
                let album_counts = count_related_items_by_kind(
                    db,
                    filter,
                    is_manual_collection,
                    use_recursive,
                    "album",
                    &music_genre_ids,
                )
                .await;
                for media in &mut records {
                    if media.kind == MediaKind::MusicGenre {
                        let songs = song_counts
                            .get(&media.id)
                            .copied()
                            .unwrap_or(0);
                        let albums = album_counts
                            .get(&media.id)
                            .copied()
                            .unwrap_or(0);
                        media.song_count = Some(songs);
                        media.album_count = Some(albums);
                        media.child_count = Some(songs + albums);
                    }
                }
            }

            // For artists: populate album_count and song_count
            let artist_ids: Vec<Uuid> = records
                .iter()
                .filter(|m| m.kind == MediaKind::Artist)
                .map(|m| m.id)
                .collect();
            if !artist_ids.is_empty() {
                let alb_qb_rows = fetch_all_chunked(db, &artist_ids, |chunk| {
                    let mut alb_qb = sqlx::QueryBuilder::new(
                        "SELECT parent_id, COUNT(*) as cnt FROM media WHERE kind = 'album' AND parent_id IN (",
                    );
                    let mut sep = alb_qb.separated(", ");
                    for id in chunk {
                        sep.push_bind(id);
                    }
                    alb_qb.push(") GROUP BY parent_id");
                    alb_qb
                })
                .await;
                if let Ok(rows) = alb_qb_rows {
                    let mut map: HashMap<Uuid, i64> = HashMap::new();
                    for row in rows {
                        map.insert(row.get(0), row.get(1));
                    }
                    for media in &mut records {
                        if media.kind == MediaKind::Artist {
                            media.album_count = map
                                .get(&media.id)
                                .copied();
                        }
                    }
                }

                let song_qb_rows = fetch_all_chunked(db, &artist_ids, |chunk| {
                    let mut song_qb = sqlx::QueryBuilder::new(
                        "SELECT grandparent_id, COUNT(*) as cnt FROM media WHERE kind = 'track' AND grandparent_id IN (",
                    );
                    let mut sep = song_qb.separated(", ");
                    for id in chunk {
                        sep.push_bind(id);
                    }
                    song_qb.push(") GROUP BY grandparent_id");
                    song_qb
                })
                .await;
                if let Ok(rows) = song_qb_rows {
                    let mut map: HashMap<Uuid, i64> = HashMap::new();
                    for row in rows {
                        map.insert(row.get(0), row.get(1));
                    }
                    for media in &mut records {
                        if media.kind == MediaKind::Artist {
                            media.song_count = map
                                .get(&media.id)
                                .copied();
                        }
                    }
                }
            }
        }

        Self::preload_parents(db, &mut records).await;

        if filter.include_user_state {
            let uid = filter
                .user_id
                .or_else(|| {
                    filter
                        .user_state
                        .as_ref()
                        .and_then(|s| s.user_id)
                });
            if let Some(user_id) = uid {
                let media_ids: Vec<Uuid> = records
                    .iter()
                    .map(|m| m.id)
                    .collect();

                let mut states = Vec::with_capacity(media_ids.len());
                for chunk in media_ids.chunks(SQLITE_VAR_LIMIT) {
                    states.extend(
                        super::UserMediaState::get_by_filter(
                            db,
                            &super::UserMediaStateFilter {
                                user_id: Some(user_id),
                                media_id: Some(chunk.to_vec()),
                                ..Default::default()
                            },
                        )
                        .await?
                        .records,
                    );
                }

                let states_map: HashMap<Uuid, super::UserMediaState> = states
                    .into_iter()
                    .map(|state| (state.media_id, state))
                    .collect();

                for media in &mut records {
                    if let Some(state) = states_map.get(&media.id) {
                        media.user_state = Some(state.clone());
                    }
                }

                // Episode counts for series (by grandparent) and seasons (by
                // parent): total and unplayed by this user, released only, a
                // series without its specials.
                let series_ids: Vec<Uuid> = records
                    .iter()
                    .filter(|m| m.kind == MediaKind::Series)
                    .map(|m| m.id)
                    .collect();
                let season_ids: Vec<Uuid> = records
                    .iter()
                    .filter(|m| m.kind == MediaKind::Season)
                    .map(|m| m.id)
                    .collect();
                let mut counts: HashMap<Uuid, EpisodeCounts> = HashMap::new();
                for (column, ids) in
                    [("grandparent_id", &series_ids), ("parent_id", &season_ids)]
                {
                    if ids.is_empty() {
                        continue;
                    }
                    match episode_counts(
                        db,
                        column,
                        ids,
                        user_id,
                        filter.digital_released_before,
                    )
                    .await
                    {
                        Ok(map) => counts.extend(map),
                        Err(e) => warn!("failed to load unplayed counts: {e}"),
                    }
                }
                for media in &mut records {
                    if !matches!(media.kind, MediaKind::Series | MediaKind::Season) {
                        continue;
                    }
                    let c = counts
                        .get(&media.id)
                        .copied()
                        .unwrap_or_default();
                    media.unplayed_item_count = Some(c.unplayed);
                    media.played_percentage = c.played_percentage();
                    if filter.include_recursive_item_count {
                        media.recursive_item_count = Some(c.items);
                    }
                }
            }
        }

        // Drop empty containers when requested. child_count is already populated
        // for all container kinds (including smart/catalog) by the branches above.
        // A structural collection-of-collections is visible only when it has a
        // non-empty descendant collection. Collections hidden by policy (see
        // `collection_visibility_filters`) were already excluded in SQL above,
        // so a group container whose only child is a hidden collection
        // correctly evaluates as empty here too.
        let sql_total = count?;

        if filter.exclude_childless {
            Box::pin(Self::drop_empty_group_containers(db, &mut records, filter))
                .await?;
        }
        // Those were existence checks (0/1), not counts: don't report them.
        for media in &mut records {
            if existence_only_ids.contains(&media.id) {
                media.child_count = None;
            }
        }

        let total_count = if filter.exclude_childless {
            records.len()
        } else {
            sql_total
        };
        Ok(FilterResult {
            records,
            total_count,
        })
    }

    /// The movies and series `RefreshLibrary` refreshes on this run.
    ///
    /// With `changed` (the TMDB ids TMDB reports as edited since the last
    /// run), the titles in that list are picked as well as the ones the age
    /// rules below pick, each once.
    pub async fn get_refreshable(
        db: &SqlitePool,
        limit: u32,
        after_id: Option<Uuid>,
        total_count: bool,
        changed: Option<&TmdbChanges>,
    ) -> Result<(Vec<Self>, Option<u32>)> {
        // The missing-digital-date branch used to retry forever with no cutoff:
        // TMDB's release_dates data often has no Digital/Physical/TV entry at
        // all for a title (especially older ones), so `digital_released_at`
        // can never be filled in no matter how many times it's refetched —
        // that alone made up the vast majority of "refreshable" items in
        // practice. Give it a week of retries (created_at < 7 days, in case
        // the first fetch was incomplete/rate-limited or provider data
        // catches up shortly after import), or keep trying indefinitely while
        // the title itself is recent enough (released_at < 1 year) that a
        // digital release is still plausible — otherwise stop selecting it.
        // Movies only: TMDB never sets a digital date on a series row, so
        // series rely on the status branch above instead.
        //
        // Backoff: the two "keep retrying" branches used to re-select the
        // same items every night even though almost nothing changes (on a
        // large library ~0.1% of nightly re-refreshes changed any core
        // field). They now only run nightly while a change is plausible, and
        // otherwise at most once per `REFRESH_BACKOFF_DAYS`.
        //  - Series: nightly when added recently, when it has no episodes
        //    yet, or from the day before one of its stored episodes airs to
        //    `EPISODE_AIRED_DAYS` after (most edits land around the air
        //    date; a series announced long before is still caught by the
        //    weekly refresh). The episode lookup is an index range scan on
        //    (kind, released_at) plus (kind, grandparent_id).
        //  - Movies: nightly while recently added or while the release date
        //    is within `MOVIE_RELEASE_WINDOW_DAYS` of today; the older
        //    "released within a year" tail is refreshed weekly.
        // Never-refreshed items are always selected.
        const REFRESH_BACKOFF_DAYS: u32 = 7;
        const RECENTLY_ADDED_DAYS: u32 = 7;
        const EPISODE_AIRS_IN_DAYS: u32 = 1;
        const EPISODE_AIRED_DAYS: u32 = 2;
        const MOVIE_RELEASE_WINDOW_DAYS: u32 = 30;
        let changed_binds = changed
            .map(|c| (c.movies_json(), c.series_json(), c.refreshed_before_sql()));
        let changed_clause = if changed.is_some() {
            TmdbChanges::SQL
        } else {
            ""
        };
        let where_clause = format!(
            r#"
        WHERE kind IN (?, ?)
          AND (
            refreshed_at IS NULL
            {changed_clause}
            OR (
              kind = 'series' AND (status IS NULL OR status != 'ended')
              AND datetime(created_at) < datetime('now', '-1 hour')
              AND (
                datetime(refreshed_at) < datetime('now', '-{REFRESH_BACKOFF_DAYS} days')
                OR datetime(created_at) >= datetime('now', '-{RECENTLY_ADDED_DAYS} days')
                OR NOT EXISTS (
                  SELECT 1 FROM media e
                  WHERE e.kind = 'episode' AND e.grandparent_id = media.id
                )
                OR id IN (
                  SELECT e.grandparent_id FROM media e
                  WHERE e.kind = 'episode'
                    AND e.released_at >= datetime('now', '-{EPISODE_AIRED_DAYS} days')
                    AND e.released_at <= datetime('now', '+{EPISODE_AIRS_IN_DAYS} days')
                )
              )
            )
            OR (
              kind = 'movie'
              AND digital_released_at IS NULL
              AND datetime(created_at) < datetime('now', '-1 hour')
              AND (
                datetime(created_at) >= datetime('now', '-{RECENTLY_ADDED_DAYS} days')
                OR (released_at IS NOT NULL AND datetime(released_at) >= datetime('now', '-365 days'))
              )
              AND (
                datetime(refreshed_at) < datetime('now', '-{REFRESH_BACKOFF_DAYS} days')
                OR datetime(created_at) >= datetime('now', '-{RECENTLY_ADDED_DAYS} days')
                OR (
                  released_at IS NOT NULL
                  AND datetime(released_at) >= datetime('now', '-{MOVIE_RELEASE_WINDOW_DAYS} days')
                  AND datetime(released_at) <= datetime('now', '+{MOVIE_RELEASE_WINDOW_DAYS} days')
                )
              )
            )
          )"#
        );
        let where_clause = where_clause.as_str();

        let total = if total_count {
            let sql = format!("SELECT COUNT(*) FROM media {where_clause}");
            let mut q = sqlx::query_as::<_, (i64,)>(&sql)
                .bind(MediaKind::Movie)
                .bind(MediaKind::Series);
            if let Some((m, s, before)) = &changed_binds {
                q = q
                    .bind(m)
                    .bind(s)
                    .bind(before);
            }
            Some(
                q.fetch_one(db)
                    .await?
                    .0 as u32,
            )
        } else {
            None
        };

        // Cursor-based pagination: WHERE id > after_id avoids the OFFSET bug where
        // processed items shift out of the ORDER BY position causing skips/re-reads.
        let sql = if after_id.is_some() {
            format!("SELECT * FROM media {where_clause} AND id > ? ORDER BY id LIMIT ?")
        } else {
            format!("SELECT * FROM media {where_clause} ORDER BY id LIMIT ?")
        };
        let mut q = sqlx::query_as::<_, Self>(&sql)
            .bind(MediaKind::Movie)
            .bind(MediaKind::Series);
        if let Some((m, s, before)) = &changed_binds {
            q = q
                .bind(m)
                .bind(s)
                .bind(before);
        }
        if let Some(cursor) = after_id {
            q = q.bind(cursor);
        }
        let rows = q
            .bind(limit)
            .fetch_all(db)
            .await?;

        Ok((rows, total))
    }

    /// Whether a scheduled refresh of `series_id` should walk every season:
    /// never done yet, or last done more than `SEASONS_WALK_DAYS` ago.
    pub async fn seasons_walk_due(db: &SqlitePool, series_id: Uuid) -> bool {
        sqlx::query_scalar::<_, bool>(&format!(
            "SELECT seasons_walked_at IS NULL \
                 OR datetime(seasons_walked_at) < datetime('now', '-{SEASONS_WALK_DAYS} days') \
             FROM media WHERE id = ?"
        ))
        .bind(series_id)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .unwrap_or(true)
    }

    /// Whether `series_id` is a series stored without all of its episodes, as
    /// `catalog_series_episodes` leaves a new catalog title: no season rows, or
    /// a season row without episodes, and no full season walk yet. Opening it
    /// stores the rest.
    pub async fn children_partial(db: &SqlitePool, series_id: Uuid) -> bool {
        sqlx::query_scalar::<_, bool>(
            "SELECT m.kind = 'series' AND m.seasons_walked_at IS NULL \
                 AND (NOT EXISTS (SELECT 1 FROM media c WHERE c.parent_id = m.id) \
                      OR EXISTS (SELECT 1 FROM media s WHERE s.parent_id = m.id \
                                 AND s.kind = 'season' \
                                 AND NOT EXISTS (SELECT 1 FROM media e WHERE e.parent_id = s.id))) \
             FROM media m WHERE m.id = ?",
        )
        .bind(series_id)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .unwrap_or(false)
    }

    /// The stored seasons of `series_id` by number, each with whether any of
    /// its episodes is stored.
    pub async fn season_episode_state(
        db: &SqlitePool,
        series_id: Uuid,
    ) -> Vec<(i64, bool)> {
        sqlx::query_as::<_, (i64, bool)>(
            "SELECT s.idx, EXISTS (SELECT 1 FROM media e WHERE e.parent_id = s.id) \
             FROM media s WHERE s.parent_id = ? AND s.kind = 'season' \
                 AND s.idx IS NOT NULL ORDER BY s.idx",
        )
        .bind(series_id)
        .fetch_all(db)
        .await
        .unwrap_or_default()
    }

    /// The season number of the stored season `season_id` of `series_id`.
    pub async fn season_idx(
        db: &SqlitePool,
        series_id: Uuid,
        season_id: Uuid,
    ) -> Option<i64> {
        sqlx::query_scalar::<_, Option<i64>>(
            "SELECT idx FROM media WHERE id = ? AND parent_id = ? AND kind = 'season'",
        )
        .bind(season_id)
        .bind(series_id)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .flatten()
    }

    /// Whether any episode is stored under the season `season_id`.
    pub async fn season_has_episodes(db: &SqlitePool, season_id: Uuid) -> bool {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM media WHERE parent_id = ?)",
        )
        .bind(season_id)
        .fetch_one(db)
        .await
        .unwrap_or(false)
    }

    /// Whether any user has watch state (played, favorite, progress) on the
    /// item itself.
    pub async fn has_user_state(db: &SqlitePool, media_id: Uuid) -> bool {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM user_media_state WHERE media_id = ?)",
        )
        .bind(media_id)
        .fetch_one(db)
        .await
        .unwrap_or(false)
    }

    /// Records that a refresh just walked every season of `series_id`.
    pub async fn mark_seasons_walked(db: &SqlitePool, series_id: Uuid) -> Result<()> {
        let _permit = DB_WRITE_SEMAPHORE
            .acquire()
            .await
            .unwrap();
        sqlx::query(
            "UPDATE media SET seasons_walked_at = datetime('now') WHERE id = ?",
        )
        .bind(series_id)
        .execute(db)
        .await?;
        Ok(())
    }

    /// The TMDB ids of the titles in `changed` that are still not refreshed
    /// since `changed.refreshed_before`: after a pass, the ones whose
    /// refresh failed. Returns `(movies, series)`.
    pub async fn changed_not_refreshed(
        db: &SqlitePool,
        changed: &TmdbChanges,
    ) -> Result<(Vec<i64>, Vec<i64>)> {
        let sql = format!(
            "SELECT kind, json_extract(external_ids, '$.tmdb') FROM media \
             WHERE kind IN (?, ?) AND (0 {})",
            TmdbChanges::SQL
        );
        let rows: Vec<(MediaKind, i64)> = sqlx::query_as(&sql)
            .bind(MediaKind::Movie)
            .bind(MediaKind::Series)
            .bind(changed.movies_json())
            .bind(changed.series_json())
            .bind(changed.refreshed_before_sql())
            .fetch_all(db)
            .await?;
        let (mut movies, mut series) = (Vec::new(), Vec::new());
        for (kind, id) in rows {
            match kind {
                MediaKind::Movie => movies.push(id),
                _ => series.push(id),
            }
        }
        Ok((movies, series))
    }

    /// Picks which titles `RefreshPopularityTask` fetches on this run.
    ///
    /// Fetching every title daily took ~40 minutes on a library of ~85k, but
    /// ratings and popularity of old, dormant titles barely move day to day.
    /// So the sync is tiered:
    ///
    /// * daily: released within [`POPULARITY_RECENT_RELEASE_DAYS`] (this also
    ///   covers upcoming titles), series that have not ended, titles with an
    ///   unreleased status, and titles we have no `media_metrics` row for yet.
    /// * weekly: everything else, once its metrics are older than
    ///   [`POPULARITY_MAX_AGE_DAYS`]. Oldest first, and capped per run at a
    ///   seventh of the dormant titles so a first rollout (where every row has
    ///   about the same age) spreads over a week instead of landing on one day.
    ///
    /// `media_metrics.synced_at` is our own clock (RemuxDB's `updated_at` is
    /// the backend's). Titles RemuxDB does not know get a timestamp-only row
    /// (see the sync task), otherwise they would count as never synced forever.
    pub async fn popularity_sync_ids(
        db: &SqlitePool,
        now: NaiveDateTime,
    ) -> Result<Vec<Uuid>> {
        const TIMESTAMP: &str = "%Y-%m-%d %H:%M:%S";
        let recent_since = now - Duration::days(POPULARITY_RECENT_RELEASE_DAYS);
        let stale_before = now - Duration::days(POPULARITY_MAX_AGE_DAYS);
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "WITH candidates AS ( \
                 SELECT m.id AS id, mm.synced_at AS synced_at, \
                        COALESCE( \
                            mm.media_id IS NULL \
                            OR m.released_at >= ?1 \
                            OR m.status = 'unreleased' \
                            OR (m.kind = 'series' AND (m.status IS NULL OR m.status != 'ended')), \
                            0) AS daily \
                 FROM media m LEFT JOIN media_metrics mm ON mm.media_id = m.id \
                 WHERE m.kind IN (?3, ?4) \
                   AND json_extract(m.external_ids, '$.imdb') IS NOT NULL \
             ) \
             SELECT id FROM candidates WHERE daily \
             UNION ALL \
             SELECT id FROM ( \
                 SELECT id FROM candidates \
                 WHERE NOT daily AND synced_at < ?2 \
                 ORDER BY synced_at ASC, id \
                 LIMIT (SELECT (COUNT(*) + 6) / 7 FROM candidates WHERE NOT daily) \
             )",
        )
        .bind(recent_since)
        .bind(stale_before.format(TIMESTAMP).to_string())
        .bind(MediaKind::Movie)
        .bind(MediaKind::Series)
        .fetch_all(db)
        .await?;
        Ok(ids)
    }

    /// Minimal per-item projection for `RefreshPopularityTask`, which only
    /// reads each item's IMDB id and writes back rating/popularity fields.
    /// The general-purpose `get_by_filter` this used to run through
    /// unconditionally hydrates full `Media` rows (every JSON blob column)
    /// plus a batched images load and a batched tags load for every page —
    /// none of which this task touches — which meant fully materializing
    /// every movie/series in the library (tens of thousands of rows) just to
    /// read two fields off each one. This selects only what's actually
    /// needed: `title`/`kind` must still be carried because `Media::upsert`
    /// overwrites them unconditionally (not `COALESCE`d) on conflict, and
    /// `external_ratings` must be carried because it's replaced whole-column
    /// (also not merged in SQL) — the caller's own merge logic depends on
    /// starting from the real stored value, not an empty default.
    /// `ids` come from [`Self::popularity_sync_ids`].
    pub async fn list_for_popularity_sync(
        db: &SqlitePool,
        ids: &[Uuid],
    ) -> Result<Vec<Self>> {
        #[derive(sqlx::FromRow)]
        struct Row {
            id: Uuid,
            title: String,
            kind: MediaKind,
            #[sqlx(json)]
            external_ids: ExternalIds,
            #[sqlx(json(nullable))]
            external_ratings: Option<ExternalRatings>,
        }

        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut qb = sqlx::QueryBuilder::new(
            "SELECT id, title, kind, external_ids, external_ratings FROM media WHERE id IN (",
        );
        let mut sep = qb.separated(", ");
        for id in ids {
            sep.push_bind(id);
        }
        qb.push(") ORDER BY id");
        let rows: Vec<Row> = qb
            .build_query_as()
            .fetch_all(db)
            .await?;

        Ok(rows
            .into_iter()
            .map(|r| Self {
                id: r.id,
                title: r.title,
                kind: r.kind,
                external_ids: r.external_ids,
                external_ratings: r.external_ratings,
                ..Default::default()
            })
            .collect())
    }

    /// Writes only the rating columns the RemuxDB metrics sync owns, in one
    /// transaction. The sync holds a minimal projection of each item, so a full
    /// `upsert` would overwrite every other column with its default.
    /// `rating_*` keep their stored value when the new one is `None`, like
    /// `upsert`'s `COALESCE`.
    pub async fn update_ratings(db: &SqlitePool, items: &[Self]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let _permit = DB_WRITE_SEMAPHORE
            .acquire()
            .await
            .unwrap();
        let mut tx = db
            .begin()
            .await?;
        for item in items {
            sqlx::query(
                "UPDATE media SET \
                 rating_audience = COALESCE(?, rating_audience), \
                 rating_critic = COALESCE(?, rating_critic), \
                 external_ratings = COALESCE(?, external_ratings) \
                 WHERE id = ?",
            )
            .bind(item.rating_audience)
            .bind(item.rating_critic)
            .bind(sqlx::types::Json(&item.external_ratings))
            .bind(item.id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit()
            .await?;
        Ok(())
    }

    pub async fn get_by_jellyfin_filter(
        db: &sqlx::SqlitePool,
        filter: &api::GetItemsQuery,
        total_count: bool,
        user: Option<&super::User>,
        server_config: Option<&api::ServerConfiguration>,
        smart_filter: Option<&remux_sdks::remux::CollectionFilter>,
        parent: Option<&Media>,
        collection_media_kinds: Option<&[CollectionMediaKind]>,
    ) -> Result<FilterResult<Media>> {
        let user_policy = user
            .and_then(|u| {
                u.policy
                    .as_ref()
            })
            .map(|p| &p.0);
        // Map media_types (Video, Book, ...) to MediaKind constraints
        let media_type_kinds: Option<Vec<MediaKind>> = filter
            .media_types
            .as_ref()
            .map(|types| {
                types
                    .iter()
                    .flat_map(|t| match t {
                        api::MediaType::Video => {
                            vec![MediaKind::Movie, MediaKind::Episode]
                        }
                        api::MediaType::Audio => vec![MediaKind::Track],
                        _ => vec![],
                    })
                    .collect()
            });

        // media_types was specified but maps to no kinds we serve — return empty
        if matches!(&media_type_kinds, Some(v) if v.is_empty()) {
            return Ok(FilterResult {
                records: vec![],
                total_count: 0,
            });
        }

        let kinds = if let Some(include_item_types) = &filter.include_item_types {
            let mut ikt_kinds: Vec<MediaKind> = include_item_types
                .iter()
                .filter_map(|t| MediaKind::try_from(t.clone()).ok())
                .collect();
            // Genre and MusicGenre are two sides of the same concept; always expand.
            if ikt_kinds.contains(&MediaKind::Genre)
                && !ikt_kinds.contains(&MediaKind::MusicGenre)
            {
                ikt_kinds.push(MediaKind::MusicGenre);
            }
            // If types were specified but none map to a known kind (e.g. MusicVideo),
            // return empty rather than falling through to an unbounded query.
            if ikt_kinds.is_empty() {
                return Ok(FilterResult {
                    records: vec![],
                    total_count: 0,
                });
            }
            if let Some(mt_kinds) = media_type_kinds {
                // Container types (Playlist, Collection, etc.) are not content — don't gate
                // them by mediaTypes, which describes playable content like Audio/Video.
                let intersection: Vec<MediaKind> = ikt_kinds
                    .into_iter()
                    .filter(|k| {
                        matches!(
                            k,
                            MediaKind::Playlist
                                | MediaKind::Collection
                                | MediaKind::Folder
                        ) || mt_kinds.contains(k)
                    })
                    .collect();
                if intersection.is_empty() {
                    return Ok(FilterResult {
                        records: vec![],
                        total_count: 0,
                    });
                }
                intersection
            } else {
                ikt_kinds
            }
        } else if let Some(mt_kinds) = media_type_kinds {
            mt_kinds
        } else {
            Vec::new()
        };

        let metadata_language = user
            .and_then(|u| {
                u.configuration
                    .as_ref()
            })
            .and_then(|c| {
                c.0.metadata_language_override(server_config.and_then(|s| {
                    s.preferred_metadata_language
                        .as_deref()
                }))
            });

        // Resolve genre names → IDs. A translated reader also sends the
        // genre names they were shown.
        let genre_ids_from_names: Option<Vec<Uuid>> =
            if let Some(names) = &filter.genres {
                if names.is_empty() {
                    None
                } else {
                    let mut qb = sqlx::QueryBuilder::new(
                        "SELECT id FROM media WHERE kind = 'genre' AND (title IN (",
                    );
                    let mut sep = qb.separated(", ");
                    for n in names {
                        sep.push_bind(n);
                    }
                    qb.push(")");
                    if let Some(lang) = &metadata_language {
                        qb.push(
                            " OR id IN (SELECT media_id FROM media_translations \
                             WHERE language IN (",
                        );
                        qb.push(super::language_list_sql(lang));
                        qb.push(") AND title IN (");
                        let mut sep = qb.separated(", ");
                        for n in names {
                            sep.push_bind(n);
                        }
                        qb.push("))");
                    }
                    qb.push(")");
                    let rows = qb
                        .build()
                        .fetch_all(db)
                        .await?;
                    Some(
                        rows.into_iter()
                            .filter_map(|r| r.get::<Option<Uuid>, _>(0))
                            .collect(),
                    )
                }
            } else {
                None
            };

        // Resolve studio names → IDs
        let studio_ids_from_names: Option<Vec<Uuid>> =
            if let Some(names) = &filter.studios {
                if names.is_empty() {
                    None
                } else {
                    let mut qb = sqlx::QueryBuilder::new(
                        "SELECT id FROM media WHERE kind = 'studio' AND title IN (",
                    );
                    let mut sep = qb.separated(", ");
                    for n in names {
                        sep.push_bind(n);
                    }
                    qb.push(")");
                    let rows = qb
                        .build()
                        .fetch_all(db)
                        .await?;
                    Some(
                        rows.into_iter()
                            .filter_map(|r| r.get::<Option<Uuid>, _>(0))
                            .collect(),
                    )
                }
            } else {
                None
            };

        // Merge genre IDs from query param and from genre names
        let genre_ids: Option<Vec<Uuid>> = {
            let from_param: Option<Vec<Uuid>> = filter
                .genre_ids
                .as_ref()
                .map(|ids| {
                    ids.iter()
                        .flat_map(|s| s.split(','))
                        .filter_map(|s| {
                            s.trim()
                                .parse::<Uuid>()
                                .ok()
                        })
                        .collect()
                });
            match (from_param, genre_ids_from_names) {
                (Some(mut a), Some(b)) => {
                    a.extend(b);
                    Some(a)
                }
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }
        };

        // Merge studio IDs from query param and from studio names
        let studio_ids: Option<Vec<Uuid>> = {
            let from_param: Option<Vec<Uuid>> = filter
                .studio_ids
                .as_ref()
                .map(|ids| {
                    ids.iter()
                        .flat_map(|s| s.split(','))
                        .filter_map(|s| {
                            s.trim()
                                .parse::<Uuid>()
                                .ok()
                        })
                        .collect()
                });
            match (from_param, studio_ids_from_names) {
                (Some(mut a), Some(b)) => {
                    a.extend(b);
                    Some(a)
                }
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }
        };

        let person_ids: Option<Vec<Uuid>> = filter
            .person_ids
            .as_ref()
            .map(|ids| {
                ids.iter()
                    .flat_map(|s| s.split(','))
                    .filter_map(|s| {
                        s.trim()
                            .parse::<Uuid>()
                            .ok()
                    })
                    .collect()
            });

        let person_types: Option<Vec<RelationRole>> = filter
            .person_types
            .as_ref()
            .and_then(|types| {
                let raw: Vec<&str> = types
                    .iter()
                    .flat_map(|s| s.split(','))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                if raw.is_empty() {
                    return None;
                }
                let mut roles = Vec::new();
                for token in raw {
                    let mapped = match token
                        .to_ascii_lowercase()
                        .as_str()
                    {
                        "actor" | "gueststar" | "guest_star" => {
                            Some(RelationRole::Actor)
                        }
                        "director" => Some(RelationRole::Director),
                        "writer" => Some(RelationRole::Writer),
                        "producer" => Some(RelationRole::Producer),
                        "creator" => Some(RelationRole::Creator),
                        _ => None,
                    };
                    if let Some(role) = mapped {
                        if !roles.contains(&role) {
                            roles.push(role);
                        }
                    }
                }
                Some(roles)
            });

        // Build user-state filter from is_favorite + filters[] items
        let item_filters = filter
            .filters
            .as_deref()
            .unwrap_or(&[]);
        let is_played = item_filters.contains(&api::ItemFilter::IsPlayed);
        let is_unplayed = item_filters.contains(&api::ItemFilter::IsUnplayed);
        let is_resumable = item_filters.contains(&api::ItemFilter::IsResumable);
        let favorite = filter.favorite();
        let watchlist = filter.watchlist();
        let ignored = filter.ignored();
        let liked = filter.liked();

        let user_state = if favorite.is_some()
            || watchlist.is_some()
            || ignored.is_some()
            || liked.is_some()
            || is_played
            || is_unplayed
            || is_resumable
        {
            Some(super::UserMediaStateFilter {
                user_id: filter.user_id,
                favorite,
                watchlist,
                ignored,
                played: if is_played {
                    Some(true)
                } else if is_unplayed {
                    Some(false)
                } else {
                    None
                },
                resumable: if is_resumable { Some(true) } else { None },
                liked,
                ..Default::default()
            })
        } else {
            None
        };

        let has_tv_channel = kinds.contains(&MediaKind::TvChannel);
        // Guide programs only from enabled channels, as the guide routes list
        // them: a disabled channel's guide stays stored, so a title search
        // otherwise fills its page with programs no client can tune.
        let has_tv_program = kinds.contains(&MediaKind::TvProgram);
        let has_playlist = kinds.contains(&MediaKind::Playlist);
        // True only when the query exclusively targets container kinds (no content mixed in).
        // Used to skip content filter rules on container queries and to hide empty containers.
        let targeting_containers = !kinds.is_empty()
            && kinds
                .iter()
                .all(|k| matches!(k, MediaKind::Collection | MediaKind::Folder));

        let release_date_applies = !kinds.is_empty()
            && kinds
                .iter()
                .any(|k| {
                    matches!(
                        k,
                        MediaKind::Movie
                            | MediaKind::Series
                            | MediaKind::Season
                            | MediaKind::Episode
                    )
                });
        // An upcoming collection exists to show unreleased items.
        let lists_upcoming = smart_filter.is_some_and(|f| f.requires_upcoming());
        let digital_released_before = (release_date_applies && !lists_upcoming)
            .then(|| server_config.and_then(|c| c.release_date_threshold()))
            .flatten();

        let user_policy_filter = user_policy.and_then(|p| {
            p.filter_rules
                .as_ref()
        });

        // Revert of #178: singles/EPs show in the Albums section again (they were
        // hidden, leaving artist pages empty for single-only artists — #208). The
        // album_kinds column/filter machinery stays for compatibility but is not
        // applied here.
        let result = Self::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(kinds),
                album_kinds: None,
                enabled: has_tv_channel.then_some(true),
                parent_enabled: has_tv_program.then_some(true),
                promoted: filter.promoted,
                limit: filter
                    .limit
                    .clone(),
                id: filter
                    .ids
                    .clone(),
                exclude_ids: filter
                    .exclude_ids
                    .clone(),
                // album_ids maps directly to parent_id (tracks are children of albums)
                parent_id: filter
                    .parent_id
                    .clone()
                    .or_else(|| {
                        filter
                            .album_ids
                            .as_ref()
                            .and_then(|v| {
                                v.first()
                                    .cloned()
                            })
                    }),
                offset: filter
                    .start_index
                    .clone(),
                recursive: filter.recursive,
                include_user_state: filter
                    .enable_user_data
                    .unwrap_or(true),
                user_id: filter.user_id,
                include_child_count: has_playlist
                    || filter
                        .fields
                        .as_deref()
                        .map(|f| f.contains(&api::ItemFields::ChildCount))
                        .unwrap_or(false),
                include_recursive_item_count: filter
                    .fields
                    .as_deref()
                    .is_some_and(|f| f.contains(&api::ItemFields::RecursiveItemCount)),
                include_relations: api::fields_include_relations(
                    filter
                        .fields
                        .as_deref(),
                ),
                include_people: Some(api::fields_include_people(
                    filter
                        .fields
                        .as_deref(),
                )),
                include_tags: Some(api::fields_include_tags(
                    filter
                        .fields
                        .as_deref(),
                )),
                total_count,
                user_state,
                genre_ids,
                studio_ids,
                person_ids,
                person_types,
                years: filter
                    .years
                    .clone(),
                official_ratings: filter
                    .official_ratings
                    .clone(),
                max_parental_rating: user_policy.and_then(|p| p.max_parental_rating),
                name_starts_with: filter
                    .name_starts_with
                    .clone(),
                name_starts_with_or_greater: filter
                    .name_starts_with_or_greater
                    .clone(),
                name_less_than: filter
                    .name_less_than
                    .clone(),
                title_contains: filter
                    .search_term
                    .clone(),
                index_number: filter.index_number,
                parent_index_number: filter.parent_index_number,
                has_trailer: filter.has_trailer,
                series_status: filter
                    .series_status
                    .as_ref()
                    .map(|statuses| {
                        statuses
                            .iter()
                            .map(|status| match status {
                                api::Status::Continuing => MediaStatus::Continuing,
                                api::Status::Ended => MediaStatus::Ended,
                                api::Status::Unreleased => MediaStatus::Unreleased,
                                api::Status::Released => MediaStatus::Released,
                            })
                            .collect()
                    }),
                tags: filter
                    .tags
                    .clone(),
                blocked_tags: user_policy
                    .map(|p| {
                        p.blocked_tags
                            .clone()
                    })
                    .filter(|v| !v.is_empty()),
                allowed_tags: user_policy
                    .map(|p| {
                        p.allowed_tags
                            .clone()
                    })
                    .filter(|v| !v.is_empty()),
                digital_released_before,
                sort_by: filter
                    .sort_by
                    .clone()
                    .unwrap_or_default(),
                sort_order: filter
                    .sort_order
                    .clone()
                    .unwrap_or_default(),
                filter_rules: smart_filter.cloned(),
                // Always pass the policy filter so child-count queries inside
                // get_by_filter can scope counts to what the user sees. The main
                // WHERE clause in get_by_filter skips it for container-only queries
                // (CLAUDE.md: content rules must not filter containers themselves).
                policy_filter: user_policy_filter.cloned(),
                artist_ids: filter
                    .artist_ids
                    .clone()
                    .or_else(|| {
                        filter
                            .contributing_artist_ids
                            .clone()
                    })
                    .or_else(|| {
                        filter
                            .album_artist_ids
                            .clone()
                    }),
                grandparent_id: filter.series_id,
                parent: parent.cloned(),
                collection_media_kinds: collection_media_kinds
                    .map(|kinds| kinds.to_vec()),
                exclude_childless: targeting_containers
                    && !filter
                        .include_childless
                        .unwrap_or(false),
                any_provider_ids: filter.any_provider_ids(),
                metadata_language,
                ..Default::default()
            },
        )
        .await?;

        Ok(result)
    }

    pub async fn into_base_item(
        self,
        _db: &sqlx::SqlitePool,
    ) -> Result<api::BaseItemDto> {
        //  let provider_ids = ProviderIds::get_by_media_id(db, &self.id).await?;

        let item = api::BaseItemDto {
            id: self.id,
            server_id: server_id(),
            type_: self
                .kind
                .clone()
                .into(),
            parent_id: self.parent_id,
            index_number: self.idx,
            name: Some(match self.kind {
                MediaKind::Episode => format!(
                    "Episode {}",
                    self.idx
                        .unwrap_or(0)
                ),
                MediaKind::Season => crate::addons::season_title(
                    self.idx
                        .unwrap_or(0),
                ),
                _ => self
                    .title
                    .clone(),
            }),
            is_folder: matches!(self.kind, MediaKind::Series | MediaKind::Season),
            ..Default::default()
        };

        Ok(item)
    }

    /// Deletes the row `id`. Rows under it go through `parent_id`'s
    /// `ON DELETE CASCADE`, and the `media_delete_left_relations` trigger
    /// drops the relations each deleted row is the left side of.
    pub async fn delete(db: &SqlitePool, id: &Uuid) -> Result<()> {
        sqlx::query("DELETE FROM media WHERE id = ?1")
            .bind(id)
            .execute(db)
            .await?;
        Ok(())
    }

    /// [`Self::delete`] for many rows in one transaction. Returns how many
    /// rows were deleted; ids that don't exist are skipped.
    pub async fn delete_many(db: &SqlitePool, ids: &[Uuid]) -> Result<u64> {
        let mut tx = db
            .begin()
            .await?;
        let mut deleted = 0;
        for id in ids {
            deleted += sqlx::query("DELETE FROM media WHERE id = ?1")
                .bind(id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        }
        tx.commit()
            .await?;
        Ok(deleted)
    }

    pub async fn parent(&self, db: &sqlx::SqlitePool) -> Result<Option<Self>> {
        if let Some(parent_id) = &self.parent_id {
            Ok(Self::get_by_id(db, parent_id).await?)
        } else {
            Ok(None)
        }
    }

    /// This item's `original_language`, else its series' for a Season/Episode.
    pub async fn inherited_original_language(
        &self,
        db: &SqlitePool,
    ) -> Result<Option<String>> {
        if self
            .original_language
            .is_some()
            || !matches!(self.kind, MediaKind::Season | MediaKind::Episode)
        {
            return Ok(self
                .original_language
                .clone());
        }
        let Some(series_id) = self.grandparent_id else {
            return Ok(None);
        };
        let language: Option<Option<String>> =
            sqlx::query_scalar("SELECT original_language FROM media WHERE id = ?")
                .bind(series_id)
                .fetch_optional(db)
                .await?;
        Ok(language.flatten())
    }

    /// Set only this item's played state — no propagation.
    async fn apply_played(
        &self,
        db: &SqlitePool,
        user: &super::User,
        now: chrono::NaiveDateTime,
    ) -> Result<super::UserMediaState> {
        let mut state = super::UserMediaState::get_or_new(db, user, self).await?;
        state.play_count = state
            .play_count
            .max(1);
        state.played_at = Some(now);
        state.playback_position = 0;
        state
            .save(db)
            .await?;
        Ok(state)
    }

    /// Clear only this item's played state — no propagation.
    async fn apply_unplayed(
        &self,
        db: &SqlitePool,
        user: &super::User,
    ) -> Result<super::UserMediaState> {
        let mut state = super::UserMediaState::get_or_new(db, user, self).await?;
        state.play_count = 0;
        state.played_at = None;
        state.last_played_at = None;
        state.playback_position = 0;
        state
            .save(db)
            .await?;
        Ok(state)
    }

    /// The season and number of each episode of this season or series
    /// released by `threshold`, as [`Self::mark_played`] marks them, in order.
    /// Named as TMDB numbers them (see [`Self::tmdb_numbers`]), like an
    /// episode to a tracker.
    pub async fn released_episode_numbers(
        &self,
        db: &SqlitePool,
        threshold: Option<chrono::NaiveDateTime>,
    ) -> Result<Vec<(i64, i64)>> {
        let column = match self.kind {
            MediaKind::Season => "parent_id",
            MediaKind::Series => "grandparent_id",
            _ => return Ok(Vec::new()),
        };
        let mut qb = sqlx::QueryBuilder::new(format!(
            "SELECT COALESCE(json_extract(external_ids, '$.tmdb_season'), parent_idx) AS s, \
             COALESCE(json_extract(external_ids, '$.tmdb_episode'), idx) AS e \
             FROM media WHERE {column} = "
        ));
        qb.push_bind(self.id);
        qb.push(" AND kind = 'episode' AND parent_idx IS NOT NULL AND idx IS NOT NULL");
        if let Some(t) = threshold {
            push_release_date_filter(&mut qb, "media", t, true);
        }
        qb.push(" ORDER BY s, e");
        Ok(qb
            .build_query_as()
            .fetch_all(db)
            .await?)
    }

    pub async fn mark_played(
        &self,
        db: &SqlitePool,
        user: &super::User,
        recursive: bool,
        release_threshold: Option<chrono::NaiveDateTime>,
    ) -> Result<super::UserMediaState> {
        self.mark_played_at(
            db,
            user,
            recursive,
            release_threshold,
            Utc::now().naive_utc(),
        )
        .await
    }

    /// [`Self::mark_played`] with the time it was played, for state that comes
    /// from elsewhere (an import) rather than from a play happening now.
    pub async fn mark_played_at(
        &self,
        db: &SqlitePool,
        user: &super::User,
        recursive: bool,
        release_threshold: Option<chrono::NaiveDateTime>,
        now: chrono::NaiveDateTime,
    ) -> Result<super::UserMediaState> {
        let state = self
            .apply_played(db, user, now)
            .await?;

        if !recursive {
            return Ok(state);
        }

        match self.kind {
            MediaKind::Episode => {
                if let Some(season_id) = self.parent_id {
                    let unplayed = count_unplayed_children(
                        db,
                        season_id,
                        MediaKind::Episode,
                        user.id,
                        release_threshold,
                    )
                    .await;
                    if unplayed == 0 {
                        if let Ok(Some(season)) = Self::get_by_id(db, &season_id).await
                        {
                            season
                                .apply_played(db, user, now)
                                .await?;
                            cascade_played_to_series(
                                db,
                                user,
                                &season,
                                now,
                                release_threshold,
                            )
                            .await?;
                        }
                    }
                }
            }

            MediaKind::Season => {
                let episode_ids =
                    child_episode_ids(db, self.id, release_threshold).await;
                bulk_mark_played(db, user.id, &episode_ids, now).await;
                cascade_played_to_series(db, user, self, now, release_threshold)
                    .await?;
            }

            MediaKind::Series => {
                let season_ids = child_season_ids(db, self.id, release_threshold).await;
                bulk_mark_played(db, user.id, &season_ids, now).await;
                let episode_ids =
                    grandchild_episode_ids(db, self.id, release_threshold).await;
                bulk_mark_played(db, user.id, &episode_ids, now).await;
            }

            _ => {}
        }

        Ok(state)
    }

    pub async fn mark_unplayed(
        &self,
        db: &SqlitePool,
        user: &super::User,
        recursive: bool,
    ) -> Result<super::UserMediaState> {
        let state = self
            .apply_unplayed(db, user)
            .await?;

        if !recursive {
            return Ok(state);
        }

        match self.kind {
            MediaKind::Episode => {
                unplay_parent_if_played(db, user, self.parent_id).await?;
                if counts_for_series(db, self.grandparent_id, self.parent_idx).await {
                    unplay_parent_if_played(db, user, self.grandparent_id).await?;
                }
            }

            MediaKind::Season => {
                let episode_ids = child_episode_ids(db, self.id, None).await;
                bulk_mark_unplayed(db, user.id, &episode_ids).await;
                if counts_for_series(db, self.parent_id, self.idx).await {
                    unplay_parent_if_played(db, user, self.parent_id).await?;
                }
            }

            MediaKind::Series => {
                let season_ids = child_season_ids(db, self.id, None).await;
                bulk_mark_unplayed(db, user.id, &season_ids).await;
                let episode_ids = grandchild_episode_ids(db, self.id, None).await;
                bulk_mark_unplayed(db, user.id, &episode_ids).await;
            }

            _ => {}
        }

        Ok(state)
    }

    pub async fn mark_favorite(
        &self,
        db: &SqlitePool,
        user: &super::User,
    ) -> Result<super::UserMediaState> {
        let mut state = super::UserMediaState::get_or_new(db, user, self).await?;
        state.favorite = true;
        state
            .save(db)
            .await?;
        Ok(state)
    }

    pub async fn unmark_favorite(
        &self,
        db: &SqlitePool,
        user: &super::User,
    ) -> Result<super::UserMediaState> {
        let mut state = super::UserMediaState::get_or_new(db, user, self).await?;
        state.favorite = false;
        state
            .save(db)
            .await?;
        Ok(state)
    }

    /// Sets or clears one of the user's remux-only marks on this item.
    pub async fn set_user_flag(
        &self,
        db: &SqlitePool,
        user: &super::User,
        flag: super::UserFlag,
        on: bool,
    ) -> Result<super::UserMediaState> {
        let mut state = super::UserMediaState::get_or_new(db, user, self).await?;
        state.set_flag(flag, on, chrono::Utc::now().naive_utc());
        state
            .save(db)
            .await?;
        Ok(state)
    }

    /// When each addon last fetched streams for item `media_id`, as far as
    /// this process knows (see [`STREAM_FETCHES`]).
    pub fn stream_addons_refreshed(
        media_id: Uuid,
    ) -> Arc<HashMap<Uuid, NaiveDateTime>> {
        STREAM_FETCHES
            .get(&media_id)
            .unwrap_or_default()
    }

    /// Records that `addons` fetched streams for item `media_id` at `at`.
    /// Callers hold the item's stream lock, so the read-modify-write can't
    /// lose another fetch.
    pub fn record_stream_fetches(media_id: Uuid, addons: &[Uuid], at: NaiveDateTime) {
        let mut fetches = (*Self::stream_addons_refreshed(media_id)).clone();
        fetches.extend(
            addons
                .iter()
                .map(|addon| (*addon, at)),
        );
        STREAM_FETCHES.insert(media_id, Arc::new(fetches));
    }

    /// The addons whose latest stream fetch for item `media_id` returned
    /// nothing (see [`EMPTY_STREAM_FETCHES`]).
    pub fn stream_addons_empty(media_id: Uuid) -> Arc<HashSet<Uuid>> {
        EMPTY_STREAM_FETCHES
            .get(&media_id)
            .unwrap_or_default()
    }

    /// Records which of the addons that just fetched streams for item
    /// `media_id` (`fetched`) returned nothing (`empty`). Callers hold the
    /// item's stream lock, like [`Self::record_stream_fetches`].
    pub fn record_empty_stream_fetches(
        media_id: Uuid,
        fetched: &[Uuid],
        empty: &[Uuid],
    ) {
        let mut addons = (*Self::stream_addons_empty(media_id)).clone();
        addons.retain(|addon| !fetched.contains(addon));
        addons.extend(empty);
        if addons.is_empty() {
            // Most items: every addon answered, so keep no entry at all.
            EMPTY_STREAM_FETCHES.invalidate(&media_id);
        } else {
            EMPTY_STREAM_FETCHES.insert(media_id, Arc::new(addons));
        }
    }

    /// The addons whose latest stream fetch for item `media_id` failed (see
    /// [`FAILED_STREAM_FETCHES`]).
    pub fn stream_addons_failed(
        media_id: Uuid,
    ) -> Arc<HashMap<Uuid, Option<NaiveDateTime>>> {
        FAILED_STREAM_FETCHES
            .get(&media_id)
            .unwrap_or_default()
    }

    /// Records which of the addons that just fetched streams for item
    /// `media_id` (`fetched`) failed (`failed`), each with the time of its
    /// last fetch that answered. Call it before [`Self::record_stream_fetches`]
    /// stamps this fetch; callers hold the item's stream lock.
    pub fn record_failed_stream_fetches(
        media_id: Uuid,
        fetched: &[Uuid],
        failed: &[Uuid],
    ) {
        let recorded = Self::stream_addons_refreshed(media_id);
        let mut addons = (*Self::stream_addons_failed(media_id)).clone();
        addons.retain(|addon, _| !fetched.contains(addon) || failed.contains(addon));
        for addon in failed {
            // Failing again keeps the time of the fetch that answered.
            addons
                .entry(*addon)
                .or_insert_with(|| {
                    recorded
                        .get(addon)
                        .copied()
                });
        }
        if addons.is_empty() {
            FAILED_STREAM_FETCHES.invalidate(&media_id);
        } else {
            FAILED_STREAM_FETCHES.insert(media_id, Arc::new(addons));
        }
    }

    /// When each addon's latest failed stream fetch for item `media_id` ended
    /// (see [`FAILED_STREAM_ATTEMPTS`]).
    pub fn stream_addons_failed_at(
        media_id: Uuid,
    ) -> Arc<HashMap<Uuid, NaiveDateTime>> {
        FAILED_STREAM_ATTEMPTS
            .get(&media_id)
            .unwrap_or_default()
    }

    /// Records that the stream fetches of `failed` for item `media_id` ended
    /// in a failure at `at`. Callers hold the item's stream lock.
    pub fn record_failed_stream_attempts(
        media_id: Uuid,
        failed: &[Uuid],
        at: NaiveDateTime,
    ) {
        if failed.is_empty() {
            return;
        }
        let mut attempts = (*Self::stream_addons_failed_at(media_id)).clone();
        attempts.extend(
            failed
                .iter()
                .map(|addon| (*addon, at)),
        );
        FAILED_STREAM_ATTEMPTS.insert(media_id, Arc::new(attempts));
    }

    /// Forgets every recorded stream fetch, so the next request for any item
    /// asks its addons again whatever the stream TTL. Stored rows are then
    /// served by each addon's newest rows, as after a restart.
    pub fn forget_all_stream_fetches() {
        STREAM_FETCHES.invalidate_all();
        EMPTY_STREAM_FETCHES.invalidate_all();
        FAILED_STREAM_FETCHES.invalidate_all();
        FAILED_STREAM_ATTEMPTS.invalidate_all();
    }

    /// Forgets that `addon` fetched streams for item `media_id`, so the next
    /// request asks it again whatever the stream TTL. For an addon whose
    /// answer arrived after the request had already been answered empty.
    pub fn forget_stream_fetch(media_id: Uuid, addon: Uuid) {
        let mut fetches = (*Self::stream_addons_refreshed(media_id)).clone();
        if fetches
            .remove(&addon)
            .is_some()
        {
            STREAM_FETCHES.insert(media_id, Arc::new(fetches));
        }
    }

    /// Expires item `media_id`'s stream cache, for every addon, so the next
    /// request fetches its streams again.
    pub async fn invalidate_streams(db: &SqlitePool, media_id: Uuid) -> Result<()> {
        sqlx::query("UPDATE media SET streams_refreshed_at = NULL WHERE id = ?")
            .bind(media_id)
            .execute(db)
            .await?;
        STREAM_FETCHES.invalidate(&media_id);
        EMPTY_STREAM_FETCHES.invalidate(&media_id);
        FAILED_STREAM_FETCHES.invalidate(&media_id);
        FAILED_STREAM_ATTEMPTS.invalidate(&media_id);
        Ok(())
    }

    pub async fn streams(&mut self, db: &sqlx::SqlitePool) -> Result<Vec<Media>> {
        if self
            .sources
            .is_none()
        {
            let mut sources = Self::get_by_filter(
                db,
                &MediaFilter {
                    kind: Some(vec![MediaKind::Stream]),
                    parent_id: Some(self.id),
                    ..Default::default()
                },
            )
            .await?
            .records;

            sources.sort_by(|a, b| {
                a.idx
                    .cmp(&b.idx)
            });

            // Serve an addon's rows only when the addon is in scope and they
            // come from its latest fetch; older ones may have expired URLs.
            // That fetch is the one in `STREAM_FETCHES`, which also covers a
            // fetch that returned nothing, or else (after a restart) the
            // addon's newest rows. Rows without an addon follow the item's
            // `streams_refreshed_at`. Hidden rows stay in the DB so an ongoing
            // playback session can still reach them by direct ID.
            //
            // An addon whose latest fetch failed (a timeout, a 429, a 5xx) keeps
            // the torrents of its fetch before, for up to a day: a torrent is
            // played from its info hash, with no URL or token to expire, so it
            // plays as well as it did then. Its URLs stay hidden. A fetch that
            // answered nothing hides everything, as before.
            let recorded = Self::stream_addons_refreshed(self.id);
            let failed = Self::stream_addons_failed(self.id);
            let now = chrono::Utc::now().naive_utc();
            let mut newest: HashMap<Uuid, NaiveDateTime> = HashMap::new();
            for s in &sources {
                if let Some(addon) = s
                    .stream_info
                    .as_ref()
                    .and_then(|si| si.addon_id)
                {
                    let at = newest
                        .entry(addon)
                        .or_insert(s.updated_at);
                    *at = (*at).max(s.updated_at);
                }
            }
            let latest_fetch = |addon: &Uuid| {
                recorded
                    .get(addon)
                    .or_else(|| newest.get(addon))
                    .copied()
            };
            let scope = self
                .stream_scope
                .as_deref();
            sources.retain(|s| {
                match s
                    .stream_info
                    .as_ref()
                    .and_then(|si| si.addon_id)
                {
                    Some(addon) => {
                        scope.is_none_or(|ids| ids.contains(&addon))
                            && match failed.get(&addon) {
                                Some(answered) => {
                                    matches!(
                                        s.stream_info
                                            .as_ref()
                                            .map(|si| &si.descriptor),
                                        Some(crate::stream::StreamDescriptor::Torrent { .. })
                                    ) && (now - s.updated_at).num_seconds()
                                        < KEEP_FAILED_STREAMS_SECS
                                        && answered
                                            .or_else(|| {
                                                newest
                                                    .get(&addon)
                                                    .copied()
                                            })
                                            .is_some_and(|r| s.updated_at >= r)
                                }
                                None => latest_fetch(&addon).is_some_and(|r| s.updated_at >= r),
                            }
                    }
                    None => self
                        .streams_refreshed_at
                        .is_none_or(|r| s.updated_at >= r),
                }
            });
            if let Some(ids) = scope {
                // Addon rows in the user's addon priority, keeping the first
                // copy of a stream two addons both returned, numbered in that
                // order (each fetch numbers only its own rows).
                let rank = |s: &Media| {
                    s.stream_info
                        .as_ref()
                        .and_then(|si| si.addon_id)
                        .map(|a| {
                            ids.iter()
                                .position(|id| *id == a)
                        })
                };
                if sources
                    .iter()
                    .any(|s| rank(s).is_some())
                {
                    sources.sort_by_key(|s| {
                        (
                            rank(s)
                                .flatten()
                                .unwrap_or(usize::MAX),
                            s.idx,
                        )
                    });
                    let mut seen = HashSet::new();
                    sources.retain(|s| {
                        rank(s).is_none()
                            || crate::addons::AddonService::stream_dedup_key(s)
                                .is_none_or(|key| seen.insert(key))
                    });
                    for (idx, s) in sources
                        .iter_mut()
                        .filter(|s| rank(s).is_some())
                        .enumerate()
                    {
                        s.idx = Some(idx as i64);
                    }
                }
            }

            self.sources = Some(sources);
        };
        Ok(self
            .sources
            .as_deref()
            .unwrap_or_default()
            .to_vec())
    }

    pub async fn seasons(&mut self, db: &sqlx::SqlitePool) -> Result<Vec<Media>> {
        if self.kind != MediaKind::Series {
            return Ok(vec![]);
        }

        if self
            .seasons
            .is_none()
        {
            let seasons = Self::get_by_filter(
                db,
                &MediaFilter {
                    kind: Some(vec![MediaKind::Season]),
                    parent_id: Some(self.id),
                    ..Default::default()
                },
            )
            .await?
            .records;

            self.seasons = Some(seasons);
        }

        Ok(self
            .seasons
            .as_deref()
            .unwrap_or_default()
            .to_vec())
    }

    pub async fn episodes(&mut self, db: &sqlx::SqlitePool) -> Result<Vec<Media>> {
        if self.kind != MediaKind::Season {
            return Ok(vec![]);
        }

        if self
            .episodes
            .is_none()
        {
            let episodes = Self::get_by_filter(
                db,
                &MediaFilter {
                    kind: Some(vec![MediaKind::Episode]),
                    parent_id: Some(self.id),
                    ..Default::default()
                },
            )
            .await?
            .records;

            self.episodes = Some(episodes);
        }

        Ok(self
            .episodes
            .as_deref()
            .unwrap_or_default()
            .to_vec())
    }

    pub async fn user_state(
        &mut self,
        db: &SqlitePool,
        user: &super::User,
    ) -> Result<Option<super::UserMediaState>> {
        if self
            .user_state
            .is_none()
        {
            let state = super::UserMediaState::get_or_new(db, user, self).await?;

            self.user_state = Some(state);
        }

        Ok(self
            .user_state
            .clone())
    }

    pub async fn load_relations(&mut self, db: &SqlitePool) -> Result<()> {
        if self
            .relations
            .is_some()
        {
            return Ok(());
        }

        let rels = MediaRelation::get_by_media_id(db, &self.id).await?;
        if rels.is_empty() {
            self.relations = Some(vec![]);
            return Ok(());
        }

        let media_ids: Vec<Uuid> = rels
            .iter()
            .map(|r| r.right_media_id)
            .collect();
        let related = Self::get_by_filter(
            db,
            &MediaFilter {
                id: Some(media_ids),
                ..Default::default()
            },
        )
        .await?
        .records;

        let map: std::collections::HashMap<Uuid, Media> = related
            .into_iter()
            .map(|m| (m.id, m))
            .collect();

        let pairs = rels
            .into_iter()
            .filter_map(|rel| {
                map.get(&rel.right_media_id)
                    .map(|m| (rel, m.clone()))
            })
            .collect();

        self.relations = Some(pairs);
        Ok(())
    }

    /// Count items by kind
    pub async fn count_by_kind(db: &SqlitePool, kind: &MediaKind) -> Result<i64> {
        let count =
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM media WHERE kind = ?1")
                .bind(kind)
                .fetch_one(db)
                .await?;
        Ok(count)
    }
}

async fn count_unplayed_children(
    db: &SqlitePool,
    parent_id: Uuid,
    kind: MediaKind,
    user_id: Uuid,
    threshold: Option<chrono::NaiveDateTime>,
) -> i64 {
    let mut qb =
        sqlx::QueryBuilder::new("SELECT COUNT(*) FROM media WHERE parent_id = ");
    qb.push_bind(parent_id);
    qb.push(" AND kind = ");
    qb.push_bind(kind.to_string());
    qb.push(
        " AND NOT EXISTS (\
           SELECT 1 FROM user_media_state ums \
           WHERE ums.media_id = media.id \
           AND ums.user_id = ",
    );
    qb.push_bind(user_id);
    qb.push(" AND ums.play_count > 0)");
    if let Some(t) = threshold {
        push_release_date_filter(&mut qb, "media", t, true);
    }
    qb.build_query_scalar()
        .fetch_one(db)
        .await
        .unwrap_or(1)
}

async fn cascade_played_to_series(
    db: &SqlitePool,
    user: &super::User,
    season: &Media,
    now: chrono::NaiveDateTime,
    release_threshold: Option<chrono::NaiveDateTime>,
) -> anyhow::Result<()> {
    if let Some(series_id) = season.parent_id {
        let unplayed =
            count_unplayed_released_seasons(db, series_id, user.id, release_threshold)
                .await;
        if unplayed == 0 {
            if let Ok(Some(series)) = Media::get_by_id(db, &series_id).await {
                series
                    .apply_played(db, user, now)
                    .await?;
            }
        }
    }
    Ok(())
}

/// Count seasons under `series_id` that are unplayed.
/// When `threshold` is Some, only seasons with at least one released episode are
/// counted — seasons where all episodes are unreleased (upcoming seasons) are excluded
/// so they don't block cascading to the series. Neither do the specials (season 0).
async fn count_unplayed_released_seasons(
    db: &SqlitePool,
    series_id: Uuid,
    user_id: Uuid,
    threshold: Option<chrono::NaiveDateTime>,
) -> i64 {
    let mut qb =
        sqlx::QueryBuilder::new("SELECT COUNT(*) FROM media s WHERE s.parent_id = ");
    qb.push_bind(series_id);
    qb.push(" AND s.kind = 'season' AND COALESCE(s.idx, 1) <> 0");
    qb.push(
        " AND NOT EXISTS (\
           SELECT 1 FROM user_media_state ums \
           WHERE ums.media_id = s.id AND ums.user_id = ",
    );
    qb.push_bind(user_id);
    qb.push(" AND ums.play_count > 0)");
    if let Some(t) = threshold {
        qb.push(
            " AND EXISTS (\
               SELECT 1 FROM media e WHERE e.parent_id = s.id AND e.kind = 'episode'",
        );
        push_release_date_filter(&mut qb, "e", t, true);
        qb.push(")");
    }
    qb.build_query_scalar()
        .fetch_one(db)
        .await
        .unwrap_or(1)
}

/// Whether season `season_idx` decides if its series is played: the specials
/// only do when the series has nothing else, as in [`episode_counts`].
async fn counts_for_series(
    db: &SqlitePool,
    series_id: Option<Uuid>,
    season_idx: Option<i64>,
) -> bool {
    season_idx != Some(0) || !has_regular_episodes(db, series_id).await
}

async fn has_regular_episodes(db: &SqlitePool, series_id: Option<Uuid>) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM media e WHERE e.kind = 'episode' \
           AND e.grandparent_id = ? AND COALESCE(e.parent_idx, 1) <> 0)",
    )
    .bind(series_id)
    .fetch_one(db)
    .await
    .unwrap_or(true)
}

async fn unplay_parent_if_played(
    db: &SqlitePool,
    user: &super::User,
    parent_id: Option<Uuid>,
) -> anyhow::Result<()> {
    let Some(id) = parent_id else {
        return Ok(());
    };
    if let Ok(Some(parent)) = Media::get_by_id(db, &id).await {
        let ss = super::UserMediaState::get_or_new(db, user, &parent).await?;
        if ss.play_count > 0 {
            parent
                .apply_unplayed(db, user)
                .await?;
        }
    }
    Ok(())
}

async fn child_episode_ids(
    db: &SqlitePool,
    parent_id: Uuid,
    threshold: Option<chrono::NaiveDateTime>,
) -> Vec<Uuid> {
    let mut qb = sqlx::QueryBuilder::new("SELECT id FROM media WHERE parent_id = ");
    qb.push_bind(parent_id);
    qb.push(" AND kind = 'episode'");
    if let Some(t) = threshold {
        push_release_date_filter(&mut qb, "media", t, true);
    }
    qb.build_query_scalar()
        .fetch_all(db)
        .await
        .unwrap_or_default()
}

impl Media {
    /// This season's episodes, in order. With a `threshold` only those released
    /// by it.
    pub(crate) async fn season_episodes(
        &self,
        db: &SqlitePool,
        threshold: Option<chrono::NaiveDateTime>,
    ) -> Result<Vec<Self>> {
        let ids = child_episode_ids(db, self.id, threshold).await;
        let mut episodes = Self::get_by_ids(db, &ids).await?;
        episodes.sort_by_key(|e| e.idx);
        Ok(episodes)
    }
}

async fn child_season_ids(
    db: &SqlitePool,
    parent_id: Uuid,
    threshold: Option<chrono::NaiveDateTime>,
) -> Vec<Uuid> {
    let mut qb = sqlx::QueryBuilder::new("SELECT id FROM media WHERE parent_id = ");
    qb.push_bind(parent_id);
    qb.push(" AND kind = 'season'");
    if let Some(t) = threshold {
        // Only seasons that have at least one released episode.
        qb.push(
            " AND EXISTS (\
               SELECT 1 FROM media e WHERE e.parent_id = media.id AND e.kind = 'episode'",
        );
        push_release_date_filter(&mut qb, "e", t, true);
        qb.push(")");
    }
    qb.build_query_scalar()
        .fetch_all(db)
        .await
        .unwrap_or_default()
}

async fn grandchild_episode_ids(
    db: &SqlitePool,
    grandparent_id: Uuid,
    threshold: Option<chrono::NaiveDateTime>,
) -> Vec<Uuid> {
    let mut qb =
        sqlx::QueryBuilder::new("SELECT id FROM media WHERE grandparent_id = ");
    qb.push_bind(grandparent_id);
    qb.push(" AND kind = 'episode'");
    if let Some(t) = threshold {
        push_release_date_filter(&mut qb, "media", t, true);
    }
    qb.build_query_scalar()
        .fetch_all(db)
        .await
        .unwrap_or_default()
}

/// Bulk-upsert `user_media_state` rows for `media_ids` as played (play_count = 1, played_at = `now`).
/// Existing rows with `play_count > 0` are left untouched (we only bump rows at zero).
/// New rows are inserted; existing played rows are not regressed.
async fn bulk_mark_played(
    db: &SqlitePool,
    user_id: Uuid,
    media_ids: &[Uuid],
    now: chrono::NaiveDateTime,
) {
    if media_ids.is_empty() {
        return;
    }
    for chunk in media_ids.chunks(CHUNK_SIZE) {
        // Build the media_raw JSON for each id by querying the media table, then upsert.
        // For efficiency we do a single INSERT OR REPLACE per chunk using a VALUES list.
        // We use INSERT OR REPLACE so that rows with play_count=0 are overwritten.
        // Rows that already have play_count > 0 are left alone via the CASE expression.
        let mut qb = sqlx::QueryBuilder::new(
            "INSERT INTO user_media_state \
             (user_id, media_id, media_raw, stream_id, favorite, play_count, played_at, \
              playback_position, last_played_at, subtitle_idx, audio_idx) \
             SELECT \
               um.user_id, m.id, NULL, NULL, \
               COALESCE((SELECT favorite FROM user_media_state WHERE user_id = um.user_id AND media_id = m.id), 0), \
               CASE WHEN COALESCE((SELECT play_count FROM user_media_state WHERE user_id = um.user_id AND media_id = m.id), 0) > 0 \
                    THEN (SELECT play_count FROM user_media_state WHERE user_id = um.user_id AND media_id = m.id) \
                    ELSE 1 END, \
               CASE WHEN COALESCE((SELECT play_count FROM user_media_state WHERE user_id = um.user_id AND media_id = m.id), 0) > 0 \
                    THEN (SELECT played_at FROM user_media_state WHERE user_id = um.user_id AND media_id = m.id) \
                    ELSE ",
        );
        qb.push_bind(now);
        qb.push(
            " END, \
               0, \
               ",
        );
        qb.push_bind(now);
        qb.push(
            ", \
               (SELECT subtitle_idx FROM user_media_state WHERE user_id = um.user_id AND media_id = m.id), \
               (SELECT audio_idx FROM user_media_state WHERE user_id = um.user_id AND media_id = m.id) \
             FROM (SELECT ",
        );
        qb.push_bind(user_id);
        qb.push(" AS user_id) um CROSS JOIN media m WHERE m.id IN (");
        let mut sep = qb.separated(", ");
        for id in chunk {
            sep.push_bind(*id);
        }
        qb.push(") ON CONFLICT(user_id, media_id) DO UPDATE SET \
               play_count = CASE WHEN user_media_state.play_count > 0 THEN user_media_state.play_count ELSE excluded.play_count END, \
               played_at  = CASE WHEN user_media_state.play_count > 0 THEN user_media_state.played_at  ELSE excluded.played_at  END, \
               last_played_at = excluded.last_played_at");
        if let Err(e) = qb
            .build()
            .execute(db)
            .await
        {
            warn!(error = %e, "bulk_mark_played failed for chunk");
        }
    }
}

/// Bulk-reset `user_media_state` rows for `media_ids` to unplayed state
/// (play_count = 0, played_at = NULL, last_played_at = NULL, playback_position = 0).
/// Only existing rows are updated; missing rows are already "unplayed" by definition.
async fn bulk_mark_unplayed(db: &SqlitePool, user_id: Uuid, media_ids: &[Uuid]) {
    if media_ids.is_empty() {
        return;
    }
    for chunk in media_ids.chunks(SQLITE_VAR_LIMIT) {
        let mut qb = sqlx::QueryBuilder::new(
            "UPDATE user_media_state SET play_count = 0, played_at = NULL, last_played_at = NULL, \
             playback_position = 0 \
             WHERE user_id = ",
        );
        qb.push_bind(user_id);
        qb.push(" AND media_id IN (");
        let mut sep = qb.separated(", ");
        for id in chunk {
            sep.push_bind(*id);
        }
        qb.push(")");
        if let Err(e) = qb
            .build()
            .execute(db)
            .await
        {
            warn!(error = %e, "bulk_mark_unplayed failed for chunk");
        }
    }
}

/// Bring the played mark of every series and season a user started in line with
/// its episodes, both ways: set once every released episode is played, cleared
/// when one isn't. Marking an episode played does this for its own season and
/// series, but not a new episode that airs, nor history imported from Jellyfin,
/// which has no play count for a series. Specials only count as in
/// [`episode_counts`].
///
/// A failure is only logged: it must not fail the import or refresh it follows.
pub async fn sync_series_played_state(db: &SqlitePool) {
    if let Err(e) = try_sync_series_played_state(db).await {
        warn!(error = %e, "failed to sync the played state of series");
    }
}

async fn try_sync_series_played_state(db: &SqlitePool) -> Result<()> {
    #[derive(Default)]
    struct Progress {
        total: i64,
        played: i64,
        played_at: Option<NaiveDateTime>,
    }
    impl Progress {
        fn add(&mut self, total: i64, played: i64, at: Option<NaiveDateTime>) {
            self.total += total;
            self.played += played;
            self.played_at = self
                .played_at
                .max(at);
        }
    }

    let threshold = super::Settings::get_config_or_default(db)
        .await
        .release_date_threshold();

    // Starts from the users' own state rows, so only series they started or
    // have a mark on are looked at. CROSS JOIN pins that order.
    let mut qb = sqlx::QueryBuilder::new(
        "WITH started AS MATERIALIZED (\
           SELECT DISTINCT ums.user_id, \
             CASE m.kind WHEN 'episode' THEN m.grandparent_id \
               WHEN 'season' THEN m.parent_id ELSE m.id END AS series_id \
           FROM user_media_state ums \
           CROSS JOIN media m ON m.id = ums.media_id \
           WHERE ums.play_count > 0 AND m.kind IN ('episode', 'season', 'series')) \
         SELECT started.user_id, started.series_id, e.parent_id, \
           COALESCE(e.parent_idx, 1) = 0 AS special, COUNT(*), \
           COUNT(seen.media_id), MAX(seen.played_at) \
         FROM started \
         CROSS JOIN media e ON e.grandparent_id = started.series_id AND e.kind = 'episode' \
         LEFT JOIN user_media_state seen ON seen.user_id = started.user_id \
           AND seen.media_id = e.id AND seen.play_count > 0 \
         WHERE 1 = 1",
    );
    if let Some(t) = threshold {
        push_release_date_filter(&mut qb, "e", t, true);
    }
    qb.push(" GROUP BY started.user_id, started.series_id, e.parent_id, special");
    type Row = (
        Uuid,
        Uuid,
        Option<Uuid>,
        bool,
        i64,
        i64,
        Option<NaiveDateTime>,
    );
    let rows: Vec<Row> = qb
        .build_query_as()
        .fetch_all(db)
        .await?;

    // Keyed by (user, series or season); a series' specials apart.
    let mut progress: HashMap<(Uuid, Uuid), Progress> = HashMap::new();
    let mut specials: HashMap<(Uuid, Uuid), Progress> = HashMap::new();
    for (user_id, series_id, season_id, special, total, played, at) in rows {
        if let Some(season_id) = season_id {
            progress
                .entry((user_id, season_id))
                .or_default()
                .add(total, played, at);
        }
        let series = if special {
            &mut specials
        } else {
            &mut progress
        };
        series
            .entry((user_id, series_id))
            .or_default()
            .add(total, played, at);
    }
    for (key, only) in specials {
        progress
            .entry(key)
            .or_insert(only);
    }

    let marked: HashSet<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT ums.user_id, ums.media_id FROM user_media_state ums \
         CROSS JOIN media m ON m.id = ums.media_id \
         WHERE ums.play_count > 0 AND m.kind IN ('season', 'series')",
    )
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();

    for ((user_id, media_id), p) in progress {
        let played = p.played == p.total;
        if played == marked.contains(&(user_id, media_id)) {
            continue;
        }
        let query = if played {
            sqlx::query(
                "INSERT INTO user_media_state (user_id, media_id, play_count, played_at) \
                 VALUES (?1, ?2, 1, ?3) \
                 ON CONFLICT (user_id, media_id) DO UPDATE \
                 SET play_count = 1, played_at = excluded.played_at",
            )
        } else {
            sqlx::query(
                "UPDATE user_media_state SET play_count = 0, played_at = NULL \
                 WHERE user_id = ?1 AND media_id = ?2",
            )
        };
        let query = query
            .bind(user_id)
            .bind(media_id);
        if played {
            query.bind(p.played_at)
        } else {
            query
        }
        .execute(db)
        .await?;
    }
    Ok(())
}

impl From<sdks::stremio::Catalog> for Media {
    fn from(source: sdks::stremio::Catalog) -> Self {
        Media {
            title: source.name,
            kind: MediaKind::Collection,
            ..Default::default()
        }
    }
}

impl From<sdks::stremio::Stream> for Media {
    fn from(source: sdks::stremio::Stream) -> Self {
        use crate::stream::{StreamDescriptor, StreamInfo};
        let descriptor = if let Some(hash) = &source.info_hash {
            StreamDescriptor::Torrent {
                info_hash: hash.to_ascii_lowercase(),
                file_hint: source
                    .filename
                    .clone(),
                file_idx: source
                    .file_idx
                    .map(|i| i as usize),
                trackers: source
                    .sources
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|src| src.strip_prefix("tracker:"))
                    .filter_map(|url| {
                        crate::stream::TrackerUrl::try_new(url.to_string()).ok()
                    })
                    .collect(),
            }
        } else if let Some(url) = source
            .url
            .clone()
            .or_else(|| {
                source
                    .external_url
                    .clone()
            })
        {
            StreamDescriptor::http(url)
        } else {
            return Media {
                kind: MediaKind::Stream,
                id: source.get_guid(),
                ..Default::default()
            };
        };

        let stream_info = Some(StreamInfo {
            descriptor,
            filename: source
                .filename
                .clone(),
            name: source
                .name
                .clone(),
            description: source
                .description
                .clone(),
            seeders: source.seeders,
            size: source.size,
            video_hash: source
                .video_hash
                .clone()
                .filter(|h| !h.is_empty()),
            duration: source.duration,
            subtitles: source
                .subtitles
                .clone(),
            languages: source.audio_languages(),
            probe_data: None,
            source: None,
            addon_id: None,
            catchup_source: None,
            catchup_days: None,
            usenet_guid: None,
            usenet_indexer: None,
            nzb_url: None,
            binge_group: None,
            stream_addon: None,
            torrent_info_hash: None,
            torrent_file_idx: None,
            service_id: None,
            service_cached: source.cached_status(),
            not_web_ready: false,
        });

        // Merge name + description: AIOStreams puts the provider/addon name in `name`
        // and the full codec/resolution details in `description`. Clients expect both.
        let title = match (&source.name, &source.description) {
            (Some(n), Some(d)) if !d.is_empty() => format!("{}\n{}", n, d),
            (Some(n), _) => n.clone(),
            (None, Some(d)) => d.clone(),
            _ => String::new(),
        };

        Media {
            title,
            kind: MediaKind::Stream,
            stream_info,
            id: source.get_guid(),
            ..Default::default()
        }
    }
}

impl TryFrom<sdks::stremio::Meta> for Media {
    type Error = anyhow::Error;
    fn try_from(meta: sdks::stremio::Meta) -> Result<Media> {
        //self.info_hash.is_some()
        // let imdb_id = meta.imdb_id.context("missing IMDB ID")?;

        // None when the meta doesn't mention trailers at all, so another
        // addon's are kept.
        let trailers = (meta
            .trailers
            .is_some()
            || meta
                .trailer_streams
                .is_some()
            || meta
                .links
                .is_some())
        .then(|| {
            meta.trailers()
                .into_iter()
                .map(Trailer::from)
                .collect::<Vec<_>>()
        });

        let mut media_kind = MediaKind::try_from(
            meta.media_type
                .clone(),
        )
        .unwrap_or(MediaKind::Movie);
        if media_kind == MediaKind::Movie
            && meta
                .videos
                .as_ref()
                .map_or(false, |v| !v.is_empty())
        {
            media_kind = MediaKind::Series;
        }

        // No IMDB ID means we can't resolve release dates against an external
        // provider (TMDB) either. If the addon reports no date at all for it,
        // treat it as available now rather than leaving digital_released_at
        // unset — an unset date means "unreleased" to push_release_date_filter,
        // which would hide the item forever for addons that never report dates.
        let has_no_imdb_id = meta
            .imdb_id
            .is_none()
            && ExternalIds::from_stremio_id(&meta.id)
                .imdb
                .is_none();

        let digital_released_at = meta
            .app_extras
            .as_ref()
            .and_then(|e| {
                e.release_dates
                    .as_ref()
            })
            .map(|rd| {
                {
                    rd.results
                        .iter()
                        .flat_map(|country| {
                            country
                                .release_dates
                                .iter()
                        })
                        .filter(|entry| entry.release_type >= 4)
                        .map(|entry| entry.release_date)
                        .min()
                }
            })
            .flatten()
            .map(|dt| dt.naive_utc())
            // Series/seasons/episodes use their air date as the digital release date
            // when TMDB release_dates are not available.
            .or_else(|| {
                if matches!(
                    media_kind,
                    MediaKind::Series | MediaKind::Season | MediaKind::Episode
                ) {
                    meta.released
                        .map(|x| x.naive_utc())
                } else {
                    None
                }
            })
            .or_else(|| {
                if has_no_imdb_id
                    && meta
                        .released
                        .is_none()
                {
                    Some(Utc::now().naive_utc())
                } else {
                    None
                }
            });

        let status =
            meta.status
                .as_ref()
                .map(|s| match s {
                    sdks::stremio::Status::Continuing
                    | sdks::stremio::Status::ReturningSeries
                    | sdks::stremio::Status::InProduction
                    | sdks::stremio::Status::Running => MediaStatus::Continuing,
                    sdks::stremio::Status::Ended | sdks::stremio::Status::Canceled => {
                        MediaStatus::Ended
                    }
                    sdks::stremio::Status::Upcoming
                    | sdks::stremio::Status::Planned => MediaStatus::Unreleased,
                    sdks::stremio::Status::Other => MediaStatus::Continuing,
                })
                .or_else(|| {
                    // Fall back to release_info range when the addon omits status.
                    // Only meaningful for series; movies don't use this field.
                    if matches!(media_kind, MediaKind::Series) {
                        match meta
                            .release_info
                            .as_ref()
                        {
                            Some(sdks::stremio::ReleaseInfo::Ended { .. }) => {
                                Some(MediaStatus::Ended)
                            }
                            Some(sdks::stremio::ReleaseInfo::Ongoing { .. }) => {
                                Some(MediaStatus::Continuing)
                            }
                            _ => None,
                        }
                    } else {
                        None
                    }
                });

        // Derive series end_date only when we resolved Ended status.
        // Use the latest regular (non-specials) episode date, constrained by the
        // declared end year when present. Falls back to a synthetic year-end date
        // when no episode date is found but an end year was declared.
        let end_date: Option<NaiveDateTime> = if matches!(media_kind, MediaKind::Series)
            && matches!(status, Some(MediaStatus::Ended))
        {
            let declared_end_year = meta
                .release_info
                .as_ref()
                .and_then(|ri| ri.end_year());
            let from_episodes = meta
                .videos
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter(|ep| {
                    ep.season
                        .map_or(true, |s| s > 0)
                })
                .filter_map(|ep| ep.released)
                .filter(|dt| declared_end_year.map_or(true, |y| dt.year() <= y))
                .max()
                .map(|dt| dt.naive_utc());
            from_episodes.or_else(|| {
                declared_end_year.map(|y| {
                    chrono::NaiveDate::from_ymd_opt(y, 12, 31)
                        .unwrap_or_default()
                        .and_hms_opt(0, 0, 0)
                        .unwrap_or_default()
                })
            })
        } else {
            None
        };

        let media = Media {
            title: meta
                .get_name()
                .unwrap_or_default(),
            kind: media_kind.clone(),
            released_at: meta
                .released
                .map(|x| x.naive_utc()),
            release_year: matches!(media_kind, MediaKind::Movie | MediaKind::Series)
                .then(|| {
                    meta.release_info
                        .as_ref()
                        .and_then(|ri| ri.start_year())
                })
                .flatten(),
            live_start: (media_kind == MediaKind::TvProgram)
                .then(|| {
                    meta.released
                        .map(|x| x.naive_utc())
                })
                .flatten(),
            program_kind: media_kind
                .is_live_tv()
                .then(|| stremio_program_kind(&meta))
                .flatten(),
            digital_released_at,
            runtime: meta
                .runtime
                .map(|d| d.num_seconds()),
            // rating_critic: meta.rating_critic,
            rating_audience: meta.imdb_rating,
            description: meta
                .description
                .and_then(|d| NonEmptyString::try_new(d).ok()),
            certification: meta
                .certification
                .clone(),
            certification_age: {
                let country = meta
                    .country
                    .as_ref()
                    .and_then(|v| v.first())
                    .map(|c| normalize_country_alpha2(c));
                crate::localization::ratings::resolve_rating_age(
                    meta.certification
                        .as_deref(),
                    country.as_deref(),
                )
            },
            country: meta
                .country
                .and_then(|v| {
                    v.into_iter()
                        .next()
                })
                .map(|c| normalize_country_alpha2(&c)),
            external_ids: {
                let mut ids = ExternalIds::from_stremio_id(&meta.id);
                if let Some(ref imdb) = meta.imdb_id {
                    ids.imdb = NonEmptyString::try_new(imdb.clone()).ok();
                }
                ids.custom_stremio_type = custom_stremio_type(&meta.media_type);
                ids
            },
            status,
            end_date,
            trailers,
            // Live channels have no external-ID deduplication path during catalog
            // import, so their primary key must be derived from the provider's
            // stable Stremio ID. Other media kinds are reconciled by their
            // external IDs after import.
            id: if media_kind == MediaKind::TvChannel {
                crate::common::stable_media_uuid(&media_kind, &meta.id)
            } else {
                Uuid::new_v4()
            },
            ..Default::default()
        };

        let mut media = media;
        if let Some(url) = meta
            .poster
            .or(meta.thumbnail)
        {
            media.set_image(ImageKind::Primary, url);
        }
        if let Some(url) = meta.logo {
            // An add-on may give TMDB's SVG of a logo: store its PNG, as the
            // TMDB add-on does.
            let url = crate::addons::tmdb::tmdb_bitmap_url(&url).into_owned();
            media.set_image(ImageKind::Logo, url);
        }
        if let Some(url) = meta.background {
            media.set_image(ImageKind::Backdrop, url);
        }

        Ok(media)
    }
}

pub fn stremio_meta_to_medias(meta: sdks::stremio::Meta) -> Result<Vec<Media>> {
    let imdb_id: Option<NonEmptyString> = meta
        .imdb_id
        .as_deref()
        .and_then(|s| NonEmptyString::try_new(s.to_string()).ok());

    let mut media: Media = meta
        .clone()
        .try_into()?;

    // A dated `tv` listing is a scheduled, single-program virtual channel.
    // Keep the channel playable in its catalog and add a guide program below
    // it. Prefer the runtime when the addon supplies one; otherwise use a
    // conservative 24-hour placeholder. Addons without `released` may put
    // the start time in `releaseInfo`, or mark a listing `"LIVE"` (on air
    // now); both get a 4-hour placeholder. Items absent from the next refresh
    // are pruned.
    if media.kind == MediaKind::TvChannel {
        let schedule = match (meta.released, &meta.release_info) {
            (Some(released), _) => {
                Some((released.naive_utc(), chrono::Duration::hours(24)))
            }
            (None, Some(sdks::stremio::ReleaseInfo::StartsAt(start))) => {
                Some((start.naive_utc(), chrono::Duration::hours(4)))
            }
            (None, Some(sdks::stremio::ReleaseInfo::Live)) => {
                Some((chrono::Utc::now().naive_utc(), chrono::Duration::hours(4)))
            }
            (None, _) => None,
        };
        if let Some((start, placeholder)) = schedule {
            let mut program = media.clone();
            program.id =
                crate::common::stable_media_uuid(&MediaKind::TvProgram, &meta.id);
            program.kind = MediaKind::TvProgram;
            program.parent_id = Some(media.id);
            program.live_start = Some(start);
            let duration = media
                .runtime
                .filter(|seconds| *seconds > 0)
                .map(chrono::Duration::seconds)
                .unwrap_or(placeholder);
            program.live_end = Some(start + duration);
            return Ok(vec![media, program]);
        }
    }

    if imdb_id.is_none() {
        // Custom-ID path: no IMDB, derive UUIDs from the addon-specific id.
        let custom_id = ExternalIds::from_stremio_id(&meta.id)
            .custom_stremio_id
            .context("imdb_id is missing and meta.id is empty")?;
        media
            .external_ids
            .custom_stremio_id = Some(custom_id.clone());
        let series_key = media.series_canonical_key();
        let mut media_instances = vec![media.clone()];
        if let MediaKind::Series = media.kind {
            if let Some(ref episodes) = meta.videos {
                let seasons: std::collections::BTreeMap<
                    i64,
                    Vec<sdks::stremio::Episode>,
                > = episodes
                    .iter()
                    .filter(|ep| has_episode_number(ep))
                    .filter_map(|ep| {
                        ep.season
                            .map(|s| (s, ep.clone()))
                    })
                    .fold(std::collections::BTreeMap::new(), |mut acc, (s, ep)| {
                        acc.entry(s)
                            .or_default()
                            .push(ep);
                        acc
                    });
                for (season_idx, episodes) in seasons {
                    let season_id = Media::season_id(&series_key, season_idx);
                    let mut season = Media {
                        id: season_id,
                        title: crate::addons::season_title(season_idx),
                        kind: MediaKind::Season,
                        idx: Some(season_idx),
                        parent_id: Some(media.id),
                        grandparent_id: Some(media.id),
                        external_ids: ExternalIds {
                            custom_stremio_type: media
                                .external_ids
                                .custom_stremio_type
                                .clone(),
                            ..Default::default()
                        },
                        released_at: episodes
                            .first()
                            .and_then(|e| e.released)
                            .map(|x| x.naive_utc()),
                        digital_released_at: episodes
                            .first()
                            .and_then(|e| e.released)
                            .map(|x| x.naive_utc()),
                        ..Default::default()
                    };
                    if let Some(url) = meta.get_season_poster(season_idx) {
                        season.set_image(ImageKind::Primary, url);
                    }
                    media_instances.push(season);
                    for ep in episodes {
                        let ep_idx = ep
                            .episode
                            .unwrap_or(0);
                        let mut episode: Media = ep
                            .clone()
                            .try_into()?;
                        episode.idx = ep.episode;
                        episode.id = Media::episode_id(&series_key, season_idx, ep_idx);
                        episode.external_ids = ExternalIds {
                            custom_stremio_type: media
                                .external_ids
                                .custom_stremio_type
                                .clone(),
                            custom_stremio_id: Some(
                                ep.id
                                    .clone(),
                            ),
                            tvdb: ep.tvdb_id,
                            ..Default::default()
                        };
                        episode.parent_id = Some(season_id);
                        episode.grandparent_id = Some(media.id);
                        episode.parent_idx = Some(season_idx);
                        episode.released_at = ep
                            .released
                            .map(|x| x.naive_utc());
                        episode.digital_released_at = ep
                            .released
                            .map(|x| x.naive_utc());
                        media_instances.push(episode);
                    }
                }
            }
        }
        return Ok(media_instances);
    }

    let _imdb_id = imdb_id.unwrap();

    let series_key = media.series_canonical_key();

    let mut media_instances = Vec::new();
    media_instances.push(media.clone());

    if let MediaKind::Series = media.kind {
        if let Some(ref episodes) = meta.videos {
            let seasons: std::collections::BTreeMap<i64, Vec<sdks::stremio::Episode>> =
                episodes
                    .iter()
                    .filter(|ep| has_episode_number(ep))
                    .filter_map(|ep| {
                        ep.season
                            .map(|s| (s, ep.clone()))
                    })
                    .fold(
                        std::collections::BTreeMap::new(),
                        |mut acc, (season, ep)| {
                            acc.entry(season)
                                .or_default()
                                .push(ep);
                            acc
                        },
                    );
            for (season_idx, episodes) in seasons {
                let season_id = Media::season_id(&series_key, season_idx);
                let mut season = Media {
                    id: season_id,
                    title: crate::addons::season_title(season_idx),
                    kind: MediaKind::Season,
                    idx: Some(season_idx),
                    grandparent_id: Some(media.id),
                    external_ids: ExternalIds {
                        custom_stremio_type: media
                            .external_ids
                            .custom_stremio_type
                            .clone(),
                        ..Default::default()
                    },
                    parent_id: Some(media.id),
                    released_at: episodes
                        .first()
                        .and_then(|e| e.released)
                        .map(|x| x.naive_utc()),
                    digital_released_at: episodes
                        .first()
                        .and_then(|e| e.released)
                        .map(|x| x.naive_utc()),
                    ..Default::default()
                };
                if let Some(url) = meta.get_season_poster(season_idx) {
                    season.set_image(ImageKind::Primary, url);
                }
                media_instances.push(season.clone());

                for ep in episodes {
                    let mut episode: Media = ep
                        .clone()
                        .try_into()?;
                    let ep_idx = ep
                        .episode
                        .unwrap_or(0);
                    episode.idx = ep.episode;
                    episode.id = Media::episode_id(&series_key, season_idx, ep_idx);
                    episode.external_ids = ExternalIds {
                        custom_stremio_type: media
                            .external_ids
                            .custom_stremio_type
                            .clone(),
                        custom_stremio_id: Some(
                            ep.id
                                .clone(),
                        ),
                        tvdb: ep.tvdb_id,
                        ..Default::default()
                    };
                    episode.grandparent_id = Some(media.id);
                    episode.parent_id = Some(season.id);
                    episode.parent_idx = Some(season_idx);
                    episode.released_at = ep
                        .released
                        .map(|x| x.naive_utc());
                    episode.digital_released_at = ep
                        .released
                        .map(|x| x.naive_utc());

                    let rels = build_episode_relations_from_ep(&episode, &ep);
                    if !rels.is_empty() {
                        episode.relations = Some(rels);
                    }

                    media_instances.push(episode);
                }
            }
        }
    }

    Ok(media_instances)
}

/// Extracts season-level `Media` items from a cached Stremio `Meta` without cloning
/// the full response. Used by the streaming tree path where episodes are fetched
/// per-season rather than all-at-once.
pub fn stremio_meta_seasons(
    meta: &crate::sdks::stremio::Meta,
    series_id: Uuid,
    series_external_ids: &ExternalIds,
) -> Vec<Media> {
    let series_key = Media::series_canonical_key_ext(series_external_ids)
        .unwrap_or_else(|| series_id.to_string());
    let has_canonical_key =
        Media::series_canonical_key_ext(series_external_ids).is_some();

    let Some(videos) = meta
        .videos
        .as_ref()
    else {
        return vec![];
    };

    // Collect unique season numbers with their first episode's release date.
    let mut seasons_map: std::collections::BTreeMap<
        i64,
        &crate::sdks::stremio::Episode,
    > = std::collections::BTreeMap::new();
    for ep in videos {
        if let Some(s) = ep.season {
            seasons_map
                .entry(s)
                .or_insert(ep);
        }
    }

    let mut out = Vec::with_capacity(seasons_map.len());
    for (season_idx, first_ep) in seasons_map {
        if !has_canonical_key {
            continue;
        }
        // UUID anchored to the stable series UUID + season index — no series_* fields needed.
        let season_id = Media::season_id(&series_key, season_idx);
        let external_ids = ExternalIds {
            custom_stremio_type: series_external_ids
                .custom_stremio_type
                .clone(),
            ..Default::default()
        };

        let mut season = Media {
            id: season_id,
            title: crate::addons::season_title(season_idx),
            kind: MediaKind::Season,
            idx: Some(season_idx),
            parent_id: Some(series_id),
            grandparent_id: Some(series_id),
            external_ids,
            released_at: first_ep
                .released
                .map(|x| x.naive_utc()),
            digital_released_at: first_ep
                .released
                .map(|x| x.naive_utc()),
            ..Default::default()
        };
        if let Some(url) = meta.get_season_poster(season_idx) {
            season.set_image(ImageKind::Primary, url);
        }
        out.push(season);
    }
    out
}

/// Extracts episode-level `Media` items for a single season from a cached Stremio `Meta`.
/// Only the target season's videos are converted, keeping per-iteration allocations small.
pub fn stremio_meta_season_episodes(
    meta: &crate::sdks::stremio::Meta,
    series_id: Uuid,
    season_id: Uuid,
    season_idx: i64,
    series_external_ids: &ExternalIds,
) -> Result<Vec<Media>> {
    let Some(videos) = meta
        .videos
        .as_ref()
    else {
        return Ok(vec![]);
    };

    let mut out = Vec::new();
    let mut unnumbered = 0usize;
    for ep in videos
        .iter()
        .filter(|e| e.season == Some(season_idx))
    {
        if !has_episode_number(ep) {
            unnumbered += 1;
            continue;
        }
        out.push(stremio_meta_episode(
            ep,
            series_id,
            season_id,
            season_idx,
            series_external_ids,
        )?);
    }
    if unnumbered > 0 {
        debug!(
            season_idx,
            unnumbered, "skipped addon videos without an episode number"
        );
    }
    Ok(out)
}

/// Whether an addon video says which episode it is.
///
/// Stremio's `episode` is the only field we trust for numbering. Cinemeta
/// serves some series as a bare IMDb listing with `number` but no `episode`,
/// and its numbering there doesn't line up with our seasons. Such a video
/// can't become an episode row: it has no index to store, and every one of
/// them would derive the same id from episode 0.
fn has_episode_number(ep: &crate::sdks::stremio::Episode) -> bool {
    ep.episode
        .is_some()
}

/// Build a single episode `Media` from one Stremio `videos[]` entry.
///
/// Split out of `stremio_meta_season_episodes` so per-episode meta refresh can
/// convert just the video it needs instead of materialising the whole season and
/// discarding all but one row (quadratic on series with thousands of episodes).
pub fn stremio_meta_episode(
    ep: &crate::sdks::stremio::Episode,
    series_id: Uuid,
    season_id: Uuid,
    season_idx: i64,
    series_external_ids: &ExternalIds,
) -> Result<Media> {
    let ep_idx = ep
        .episode
        .unwrap_or(0);
    let series_key = Media::series_canonical_key_ext(series_external_ids)
        .unwrap_or_else(|| series_id.to_string());
    let mut episode: Media = ep
        .clone()
        .try_into()?;

    if series_external_ids
        .imdb
        .is_some()
        || series_external_ids
            .custom_stremio_id
            .is_some()
    {
        episode.external_ids = ExternalIds {
            custom_stremio_type: series_external_ids
                .custom_stremio_type
                .clone(),
            custom_stremio_id: Some(
                ep.id
                    .clone(),
            ),
            // The only id here that names the episode to anyone else. The
            // stremio id is ours, and TMDB's season listing carries no
            // `external_ids` per episode, so without this an episode reaches a
            // provider identified by nothing at all.
            tvdb: ep.tvdb_id,
            ..Default::default()
        };
        // UUID anchored to stable canonical series key + season/episode indices
        // (flat) so it survives a purge + repopulate even if the series UUID
        // itself was derived differently.
        episode.id = Media::episode_id(&series_key, season_idx, ep_idx);
    }

    episode.idx = ep.episode;
    episode.parent_idx = Some(season_idx);
    episode.parent_id = Some(season_id);
    episode.grandparent_id = Some(series_id);
    episode.released_at = ep
        .released
        .map(|x| x.naive_utc());
    episode.digital_released_at = ep
        .released
        .map(|x| x.naive_utc());
    episode.trailers = ep
        .trailer_streams
        .is_some()
        .then(|| {
            ep.trailers()
                .into_iter()
                .map(Trailer::from)
                .collect()
        });

    let rels = build_episode_relations_from_ep(&episode, ep);
    if !rels.is_empty() {
        episode.relations = Some(rels);
    }

    Ok(episode)
}

/// Push the release-date WHERE condition onto a query builder, binding `threshold`.
///
/// `alias` is the table alias for the media row (e.g. `"media"` for an unaliased
/// table, `"e"` when episodes are selected as `media e`).
///
/// Hides items whose resolved release date is after `threshold`. Resolution priority:
/// 1. `digital_released_at` — explicit digital/streaming date; used as-is.
/// 2. Movies with `released_at` within the past year and no digital date → hidden.
///    A recent theatrical release with no confirmed digital date is still considered
///    unreleased digitally. TV air dates remain valid for episodes.
/// 3. ELSE — depends on `use_parent_fallback`:
///    - `true`  (episodes): fall back to the parent row's dates via a correlated
///      subquery so undated episodes of old series inherit the series premiere.
///    - `false` (movies, series, seasons): use `released_at` directly. Movies and
///      series have NULL parent_id so the subquery would always return NULL anyway;
///      seasons must not inherit the series premiere (TVDB lists future seasons early).
///
/// Items with no resolvable date are always excluded (the OR condition is false for them).
///
/// The filter is expressed as OR branches rather than a CASE expression so that SQLite
/// can use `idx_media_digital_released_at` for branch 1 and `idx_media_released_at`
/// for branch 2, avoiding a full table scan.
/// With `use_parent_fallback = false` the columns carry a unary `+` so the
/// accompanying `kind IN (...)` filter drives the plan instead.
pub fn push_release_date_filter(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    alias: &str,
    threshold: NaiveDateTime,
    use_parent_fallback: bool,
) {
    let a = format!("{alias}.");
    if use_parent_fallback {
        // Episodes: branch 2 falls back to the parent row's date when released_at
        // is NULL. The correlated subquery is cheap here because the episode set
        // is already narrow (filtered by parent_id / season).
        qb.push(format!(
            " AND (({a}digital_released_at IS NOT NULL AND {a}digital_released_at <= "
        ))
        .push_bind(threshold)
        .push(format!(
            ") OR ({a}digital_released_at IS NULL \
              AND NOT ({a}kind = 'movie' AND {a}released_at IS NOT NULL AND {a}released_at > date('now', '-1 year')) \
              AND COALESCE({a}released_at, \
                (SELECT COALESCE(p.digital_released_at, p.released_at) FROM media p WHERE p.id = {a}parent_id) \
              ) IS NOT NULL \
              AND COALESCE({a}released_at, \
                (SELECT COALESCE(p.digital_released_at, p.released_at) FROM media p WHERE p.id = {a}parent_id) \
              ) <= "
        ))
        .push_bind(threshold)
        .push("))");
    } else {
        // Movies / series / seasons: no parent fallback. Callers only take this
        // branch with a `kind IN (...)` filter that excludes episodes, so the kind
        // index is the selective one. The unary `+` keeps the date indexes out of
        // the plan: a MULTI-INDEX OR over them walks every dated episode (most of
        // the table) and probes each row only to drop it on kind.
        qb.push(format!(
            " AND ((+{a}digital_released_at IS NOT NULL AND +{a}digital_released_at <= "
        ))
        .push_bind(threshold)
        .push(format!(
            ") OR (+{a}digital_released_at IS NULL \
              AND +{a}released_at IS NOT NULL \
              AND +{a}released_at <= "
        ))
        .push_bind(threshold)
        .push(format!(
            " AND NOT ({a}kind = 'movie' AND +{a}released_at > date('now', '-1 year'))))"
        ));
    }
}

/// A season without a date of its own (TMDB's season list often has none,
/// e.g. most of One Piece's) is shown once one of its episodes is released, as
/// Jellyfin shows every season that isn't missing. Pushed as an alternative to
/// [`push_release_date_filter`], and only when the query can return seasons:
/// the episode lookup reads the row's `id`, which keeps a library count from
/// being answered by `idx_media_kind_title_avail` alone.
pub fn push_undated_season_release_filter(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    alias: &str,
    threshold: NaiveDateTime,
) {
    let a = format!("{alias}.");
    qb.push(format!(
        "({a}kind = 'season' AND +{a}digital_released_at IS NULL \
          AND +{a}released_at IS NULL \
          AND EXISTS (SELECT 1 FROM media e WHERE e.parent_id = {a}id \
            AND e.kind = 'episode' \
            AND COALESCE(e.digital_released_at, e.released_at) <= "
    ))
    .push_bind(threshold)
    .push("))");
}

/// Opens the id-only page query of a default-sort `get_by_filter`; the WHERE
/// conditions, [`default_sort_order_by`], LIMIT/OFFSET and
/// [`DEFAULT_SORT_PAGE_JOIN`] follow.
const DEFAULT_SORT_PAGE_SELECT: &str =
    "SELECT media.* FROM (SELECT id FROM media WHERE 1=1";

/// Joins the sorted id page back to the full rows. `page` always has a LIMIT,
/// so SQLite keeps it as an ordered subquery instead of flattening it, and
/// CROSS JOIN makes it the outer loop: rows come out in the page's order,
/// one primary-key lookup each, without a second sort.
const DEFAULT_SORT_PAGE_JOIN: &str = ") AS page CROSS JOIN media ON media.id = page.id";

/// ORDER BY used when the client sends no SortBy: index numbers first so
/// episodes, seasons and tracks come back in natural order, then the title.
/// Non-indexed content (movies, series) gets COALESCE to 9999 and falls back
/// to the title. `id` breaks ties so the order is total and pages never
/// overlap or skip rows.
fn default_sort_order_by(title_sql: &str) -> String {
    format!(
        " ORDER BY COALESCE(parent_idx, 9999) ASC, COALESCE(idx, 9999) ASC, \
         {title_sql} COLLATE NOCASE ASC, id ASC"
    )
}

/// The policy part of a filter for `user`: rating, tag and filter-rule limits,
/// plus the user id the rules are evaluated for. `None` when the policy doesn't
/// restrict content (no policy, or one that only hides collections).
pub(crate) fn user_policy_filter(user: &super::User) -> Option<MediaFilter> {
    let policy = user
        .policy
        .as_ref()
        .map(|p| &p.0)
        .filter(|p| p.restricts_content())?;
    Some(MediaFilter {
        user_id: Some(user.id),
        policy_filter: policy
            .filter_rules
            .clone(),
        max_parental_rating: policy.max_parental_rating,
        blocked_tags: Some(
            policy
                .blocked_tags
                .clone(),
        )
        .filter(|tags| !tags.is_empty()),
        allowed_tags: Some(
            policy
                .allowed_tags
                .clone(),
        )
        .filter(|tags| !tags.is_empty()),
        ..Default::default()
    })
}

/// Pushes the `AND ...` clauses for the policy fields of `filter` (rating, tags,
/// smart policy rules) on a query over `media`. They are written against the
/// table name `media`, so a query that aliases it wraps them in a subquery
/// (see `get_similar_by_genres`). Callers must skip container-only queries.
fn push_policy_conditions(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    filter: &MediaFilter,
) {
    // Channels are unrated by design: a rating limit leaves them alone.
    if let Some(max_rating) = filter.max_parental_rating {
        qb.push(" AND (media.kind = 'tv_channel' OR COALESCE(certification_age, (SELECT p.certification_age FROM media p WHERE p.id = COALESCE(media.grandparent_id, media.parent_id))) <= ")
            .push_bind(max_rating)
            .push(")");
    }

    if let Some(blocked) = &filter.blocked_tags {
        push_has_any_tag(qb, blocked, true);
    }

    if let Some(allowed) = &filter.allowed_tags {
        push_has_any_tag(qb, allowed, false);
    }

    if let Some(ref f) = filter.policy_filter {
        apply_policy_filter_rules(
            qb,
            f,
            filter
                .user_id
                .as_ref(),
            false,
        );
    }
}

/// Whether every kind is a container (collection, folder or playlist), i.e. the
/// query lists containers rather than media items.
fn kinds_are_container_only(kinds: &[MediaKind]) -> bool {
    !kinds.is_empty()
        && kinds
            .iter()
            .all(|k| {
                matches!(
                    k,
                    MediaKind::Collection | MediaKind::Folder | MediaKind::Playlist
                )
            })
}

/// Pushes the `AND ...` clauses that restrict container rows to the ones a
/// user's policy lets them see (`CollectionId` and `CollectionTag` allow and
/// hide rules). Shared by the container listing and the smart collection child
/// counts, so a count never includes a collection the listing hides.
fn push_collection_visibility(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    policy: &remux_sdks::remux::CollectionFilter,
) {
    fn push_tag_subquery(
        qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
        tags: &BTreeSet<String>,
    ) {
        qb.push("media.id IN (SELECT mt.media_id FROM media_tags mt WHERE mt.tag COLLATE NOCASE IN (");
        let mut sep = qb.separated(", ");
        for tag in tags {
            sep.push_bind(tag.clone());
        }
        qb.push("))");
    }

    let v = collection_visibility_filters(policy);
    if v.restricts_to_allowed() {
        // A row is shown when its id or one of its tags is allowed.
        qb.push(" AND (0");
        if !v
            .allow_ids
            .is_empty()
        {
            qb.push(" OR media.id IN (");
            let mut sep = qb.separated(", ");
            for id in &v.allow_ids {
                sep.push_bind(*id);
            }
            qb.push(")");
        }
        if !v
            .allow_tags
            .is_empty()
        {
            qb.push(" OR ");
            push_tag_subquery(qb, &v.allow_tags);
        }
        qb.push(")");
    }
    if !v
        .deny_ids
        .is_empty()
    {
        qb.push(" AND media.id NOT IN (");
        let mut sep = qb.separated(", ");
        for id in &v.deny_ids {
            sep.push_bind(*id);
        }
        qb.push(")");
    }
    if !v
        .deny_tags
        .is_empty()
    {
        qb.push(" AND NOT ");
        push_tag_subquery(qb, &v.deny_tags);
    }
}

/// The collection rows a user policy allows or hides, by id and by tag (tags
/// lowercased, matched case-insensitively like the `Tag` rule).
#[derive(Debug, Default)]
struct CollectionVisibility {
    deny_ids: HashSet<Uuid>,
    deny_tags: BTreeSet<String>,
    allow_ids: HashSet<Uuid>,
    allow_tags: BTreeSet<String>,
}

impl CollectionVisibility {
    /// Whether any allow rule exists, so only allowed rows are shown.
    fn restricts_to_allowed(&self) -> bool {
        !self
            .allow_ids
            .is_empty()
            || !self
                .allow_tags
                .is_empty()
    }
}

/// Collects `CollectionId` and `CollectionTag` rules from a policy filter into
/// allow and hide sets, ignoring the filter's AND/OR group structure — this is
/// a deliberate, narrow exception to "policy filters don't apply to container queries"
/// (see AGENTS.md): it hides the *collection row itself* from browse views
/// (userviews, boxset listings), never its member content, which stays
/// visible everywhere else it would otherwise appear. Applied by
/// `get_by_filter_inner` as a SQL `WHERE` condition (gated on `container_only`,
/// the opposite of the general policy-filter gate) inside the `count_qb` /
/// `records_qb` loop, so it composes correctly with LIMIT/OFFSET and
/// `count_qb`'s total — a post-query Rust-side retain would silently produce
/// short pages and an inaccurate total once a query is paginated.
fn collection_visibility_filters(
    pf: &remux_sdks::remux::CollectionFilter,
) -> CollectionVisibility {
    use remux_sdks::remux::{FilterRule, SetOp};

    let mut v = CollectionVisibility::default();
    for group in &pf.groups {
        for rule in &group.rules {
            match rule {
                FilterRule::CollectionId { op, ids } => {
                    if matches!(op, SetOp::IsNot | SetOp::NotIn) {
                        v.deny_ids
                            .extend(
                                ids.iter()
                                    .copied(),
                            );
                    } else {
                        v.allow_ids
                            .extend(
                                ids.iter()
                                    .copied(),
                            );
                    }
                }
                FilterRule::CollectionTag { op, values } => {
                    let tags = values
                        .iter()
                        .map(|t| {
                            t.trim()
                                .to_lowercase()
                        })
                        .filter(|t| !t.is_empty());
                    if matches!(op, SetOp::IsNot | SetOp::NotIn) {
                        v.deny_tags
                            .extend(tags);
                    } else {
                        v.allow_tags
                            .extend(tags);
                    }
                }
                _ => {}
            }
        }
    }
    v
}

/// Prepends the `WITH RECURSIVE subtree` CTE `push_genre_count_scope` needs
/// for a recursive (folder/library) parent — must run first, since a CTE has
/// to lead the statement. No-op otherwise.
fn push_genre_count_recursive_prefix<'a>(
    qb: &mut sqlx::QueryBuilder<'a, sqlx::Sqlite>,
    filter: &'a MediaFilter,
    use_recursive: bool,
) {
    if use_recursive {
        if let Some(parent_id) = &filter.parent_id {
            qb.push(
                "WITH RECURSIVE subtree AS (SELECT id FROM media WHERE parent_id = ",
            );
            qb.push_bind(parent_id);
            qb.push(
                " UNION ALL SELECT med.id FROM media med \
                 INNER JOIN subtree s ON med.parent_id = s.id) ",
            );
        }
    }
}

/// Restricts a genre-related-content count query's counted item (aliased
/// `m`) to the same parent (recursive subtree or manual-collection
/// membership), smart-collection filter, and user policy that already
/// determine which genres are returned in the first place (see
/// `is_genre_scope_query` in `get_by_filter_inner`) — otherwise a genre
/// scoped to one collection/library reports counts across the whole
/// database. Call `push_genre_count_recursive_prefix` first when
/// `use_recursive` is set.
fn push_genre_count_scope<'a>(
    qb: &mut sqlx::QueryBuilder<'a, sqlx::Sqlite>,
    filter: &'a MediaFilter,
    is_manual_collection: bool,
    use_recursive: bool,
) {
    if use_recursive
        && filter
            .parent_id
            .is_some()
    {
        qb.push(" AND m.id IN (SELECT id FROM subtree)");
    } else if is_manual_collection {
        if let Some(collection_id) = &filter.parent_id {
            qb.push(
                " AND m.id IN (SELECT right_media_id FROM media_relations \
                 WHERE left_media_id = ",
            );
            qb.push_bind(collection_id);
            qb.push(" AND role = 'collection')");
        }
    }
    if let Some(rules) = &filter.filter_rules {
        qb.push(" AND m.id IN (SELECT media.id FROM media WHERE 1=1");
        apply_filter_rules(
            qb,
            rules,
            filter
                .user_id
                .as_ref(),
            false,
        );
        qb.push(")");
    }
    if let Some(pf) = &filter.policy_filter {
        qb.push(" AND m.id IN (SELECT media.id FROM media WHERE 1=1");
        apply_policy_filter_rules(
            qb,
            pf,
            filter
                .user_id
                .as_ref(),
            false,
        );
        qb.push(")");
    }
}

/// Episodes under a series or season that decide whether it is played: all
/// released ones and those the user has not played. A series' specials aren't
/// among them, see [`episode_counts`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct EpisodeCounts {
    total: i64,
    unplayed: i64,
    /// Every released episode, specials included (`RecursiveItemCount`).
    items: i64,
}

impl EpisodeCounts {
    /// Jellyfin's folder `PlayedPercentage` (`Folder.FillUserDataDtoValues`
    /// in 12.x): played / total * 100, set whenever there is at least one
    /// episode (0 and 100 included).
    fn played_percentage(self) -> Option<f64> {
        (self.total > 0)
            .then(|| (self.total - self.unplayed) as f64 / self.total as f64 * 100.0)
    }
}

/// [`EpisodeCounts`] keyed by `column` (`grandparent_id` for series,
/// `parent_id` for seasons).
///
/// A series is played without its specials (season 0), unless it has nothing
/// else. Jellyfin counts them, but only has the ones there are files for; here
/// every special ever listed would keep a finished series unplayed.
async fn episode_counts(
    db: &SqlitePool,
    column: &'static str,
    ids: &[Uuid],
    user_id: Uuid,
    released_before: Option<NaiveDateTime>,
) -> std::result::Result<HashMap<Uuid, EpisodeCounts>, sqlx::Error> {
    let rows = fetch_all_chunked(db, ids, |chunk| {
        let mut qb = sqlx::QueryBuilder::new("SELECT e.");
        qb.push(column)
            .push(
                ", COALESCE(e.parent_idx, 1) = 0 AS special, COUNT(*), \
                 SUM(NOT EXISTS (SELECT 1 FROM user_media_state ums \
                 WHERE ums.media_id = e.id AND ums.user_id = ",
            )
            .push_bind(user_id)
            .push(" AND ums.play_count > 0)) FROM media e WHERE e.kind = 'episode' AND e.")
            .push(column)
            .push(" IN (");
        let mut sep = qb.separated(", ");
        for id in chunk {
            sep.push_bind(id);
        }
        qb.push(")");
        if let Some(t) = released_before {
            push_release_date_filter(&mut qb, "e", t, true);
        }
        qb.push(" GROUP BY e.")
            .push(column)
            .push(", special");
        qb
    })
    .await?;
    // (regular, specials) per id
    let mut split: HashMap<Uuid, [EpisodeCounts; 2]> = HashMap::new();
    for row in rows {
        let total = row.get(2);
        split
            .entry(row.get(0))
            .or_default()[row.get::<bool, _>(1) as usize] = EpisodeCounts {
            total,
            unplayed: row.get(3),
            items: total,
        };
    }
    let of_series = column == "grandparent_id";
    Ok(split
        .into_iter()
        .map(|(id, [regular, specials])| {
            let items = regular.items + specials.items;
            let counts = if of_series && regular.total > 0 {
                EpisodeCounts { items, ..regular }
            } else {
                EpisodeCounts {
                    total: items,
                    unplayed: regular.unplayed + specials.unplayed,
                    items,
                }
            };
            (id, counts)
        })
        .collect())
}

/// Runs the query `build` makes for each `SQLITE_VAR_LIMIT`-sized chunk of
/// `ids` and concatenates the rows, so a per-record lookup over a large
/// unpaged result doesn't go past SQLite's bound-variable limit. Only for
/// queries where each id's rows are independent of the other ids (e.g.
/// `GROUP BY` the id column).
async fn fetch_all_chunked<'a, F>(
    db: &SqlitePool,
    ids: &'a [Uuid],
    build: F,
) -> std::result::Result<Vec<sqlx::sqlite::SqliteRow>, sqlx::Error>
where
    F: Fn(&'a [Uuid]) -> sqlx::QueryBuilder<'a, sqlx::Sqlite>,
{
    let mut rows = Vec::new();
    for chunk in ids.chunks(SQLITE_VAR_LIMIT) {
        let mut qb = build(chunk);
        rows.extend(
            qb.build()
                .fetch_all(db)
                .await?,
        );
    }
    Ok(rows)
}

/// Counts distinct `item_kind` content items related (via `media_relations`)
/// to each id in `ids`, applying the same scope as `push_genre_count_scope`.
/// Used to fill in `movie_count`/`series_count` (Genre) and
/// `song_count`/`album_count` (MusicGenre) in `get_by_filter_inner`. An id
/// with no matching relation simply isn't in the returned map — callers
/// default that to 0.
async fn count_related_items_by_kind(
    db: &SqlitePool,
    filter: &MediaFilter,
    is_manual_collection: bool,
    use_recursive: bool,
    item_kind: &str,
    ids: &[Uuid],
) -> HashMap<Uuid, i64> {
    let rows = fetch_all_chunked(db, ids, |chunk| {
        let mut qb = sqlx::QueryBuilder::new("");
        push_genre_count_recursive_prefix(&mut qb, filter, use_recursive);
        qb.push(
            "SELECT mr.right_media_id, COUNT(DISTINCT mr.left_media_id) \
         FROM media_relations mr \
         JOIN media m ON m.id = mr.left_media_id AND m.kind = ",
        );
        qb.push_bind(item_kind);
        qb.push(" WHERE mr.right_media_id IN (");
        let mut sep = qb.separated(", ");
        for id in chunk {
            sep.push_bind(id);
        }
        qb.push(")");
        push_genre_count_scope(&mut qb, filter, is_manual_collection, use_recursive);
        qb.push(" GROUP BY mr.right_media_id");
        qb
    })
    .await;

    let mut map = HashMap::new();
    if let Ok(rows) = rows {
        for row in rows {
            map.insert(row.get(0), row.get(1));
        }
    }
    map
}

/// Keep only media the user has (`want = true`) or has not (`false`) marked
/// with the `watchlist` or `ignored` flag.
///
/// Driven from the partial index on the flag, like the `genre_ids` filter: a
/// user flags few items, so listing them first beats probing
/// `user_media_state` once per media row.
fn push_user_flag_filter<'a>(
    qb: &mut sqlx::QueryBuilder<'a, sqlx::Sqlite>,
    user_id: Option<Uuid>,
    column: &'static str,
    want: Option<bool>,
) {
    let Some(want) = want else {
        return;
    };
    qb.push(if want {
        " AND media.id IN ("
    } else {
        " AND media.id NOT IN ("
    });
    qb.push("SELECT ums.media_id FROM user_media_state ums WHERE ums.")
        .push(column)
        .push(" = 1");
    if let Some(user_id) = user_id {
        qb.push(" AND ums.user_id = ")
            .push_bind(user_id);
    }
    qb.push(")");
}

/// Shared non-correlated SQL predicate for boolean flags stored on
/// `user_media_state` (`favorite`, `watchlist`). Used by smart
/// collection / filter rules so all boolean flag filters share the same
/// non-correlated `IN` / `NOT IN` shape as [`push_user_flag_filter`].
fn user_flag_filter_sql(column: &str, user_clause: &str, want: bool) -> String {
    let op = if want { "IN" } else { "NOT IN" };
    format!(
        "media.id {op} (SELECT ums.media_id FROM user_media_state ums \
         WHERE ums.{column} = 1{user_clause})"
    )
}

/// Jellyfin's `IsLiked` filter (`Filters=Likes` / `Filters=Dislikes`): a like
/// is a rating at or above `UserRating::LIKE_THRESHOLD`. Dislikes is the
/// complement of the liked set, so unrated items count as not liked, exactly
/// as Jellyfin's `!likedIds.Contains(e.Id)`.
fn push_user_liked_filter<'a>(
    qb: &mut sqlx::QueryBuilder<'a, sqlx::Sqlite>,
    user_id: Option<Uuid>,
    want: Option<bool>,
) {
    let Some(want) = want else {
        return;
    };
    qb.push(if want {
        " AND media.id IN ("
    } else {
        " AND media.id NOT IN ("
    });
    qb.push("SELECT ums.media_id FROM user_media_state ums WHERE ums.rating >= ")
        .push_bind(super::UserRating::LIKE_THRESHOLD);
    if let Some(user_id) = user_id {
        qb.push(" AND ums.user_id = ")
            .push_bind(user_id);
    }
    qb.push(")");
}

/// Keep only media linked (as the left side of a relation) to any of
/// `right_ids`: a person's filmography, a studio's titles.
///
/// Driven from `idx_media_relations_right_left` like the `genre_ids` filter:
/// a correlated EXISTS here makes SQLite walk every row of the requested
/// kinds and probe the relation index per row.
fn push_related_to_any<'a>(
    qb: &mut sqlx::QueryBuilder<'a, sqlx::Sqlite>,
    right_ids: &'a [Uuid],
) {
    push_related_to_any_with_roles(qb, right_ids, None);
}

fn push_related_to_any_with_roles<'a>(
    qb: &mut sqlx::QueryBuilder<'a, sqlx::Sqlite>,
    right_ids: &'a [Uuid],
    roles: Option<&'a [RelationRole]>,
) {
    if right_ids.is_empty() {
        return;
    }
    if let Some(roles) = roles {
        if roles.is_empty() {
            qb.push(" AND 1 = 0");
            return;
        }
    }
    qb.push(" AND media.id IN (SELECT mr.left_media_id FROM media_relations mr WHERE mr.right_media_id IN (");
    let mut sep = qb.separated(", ");
    for id in right_ids {
        sep.push_bind(id);
    }
    qb.push(")");
    if let Some(roles) = roles {
        qb.push(" AND mr.role IN (");
        let mut sep = qb.separated(", ");
        for role in roles {
            sep.push_bind(role.to_string());
        }
        qb.push(")");
    }
    qb.push(")");
}

/// Opens a SQL subquery selecting the channels whose IPTV group is in the
/// list that follows (lowercased values, then `)`). A channel's group counts
/// as one of its tags (the API returns it in `Tags`). The expression and the
/// `kind` literal match the partial index `idx_media_channel_group`, so the
/// subquery reads only the matching channels, once per statement, instead of
/// parsing every channel's `external_ids` per row.
const CHANNEL_GROUP_IDS_SQL: &str = "SELECT id FROM media WHERE kind = 'tv_channel' \
     AND lower(json_extract(external_ids, '$.iptv_group')) IN (";

/// Keep only media that has any of `tags` (or none of them when `negate`).
/// Matching is case-insensitive like `media_tags.tag`, and a channel's IPTV
/// group counts as a tag.
fn push_has_any_tag(
    qb: &mut sqlx::QueryBuilder<'_, sqlx::Sqlite>,
    tags: &[String],
    negate: bool,
) {
    if tags.is_empty() {
        return;
    }
    qb.push(if negate { " AND NOT (" } else { " AND (" });
    qb.push("EXISTS (SELECT 1 FROM media_tags mt WHERE mt.media_id = media.id AND mt.tag IN (");
    let mut sep = qb.separated(", ");
    for t in tags {
        sep.push_bind(t.clone());
    }
    qb.push(")) OR media.id IN (")
        .push(CHANNEL_GROUP_IDS_SQL);
    let mut sep = qb.separated(", ");
    for t in tags {
        sep.push("lower(")
            .push_bind_unseparated(t.clone())
            .push_unseparated(")");
    }
    qb.push(")))");
}

/// played=true — non-correlated IN. Two branches unioned:
///   1. Direct: episodes/movies/series marked played themselves.
///   2. Rollup: series whose episodes have play_count > 0.
/// Replaces a per-row EXISTS(UNION ALL) that was O(series × episodes).
///
/// The rollup is a CROSS JOIN so SQLite always starts from the user's play
/// state and looks episodes up by id. The sampled stats `PRAGMA optimize`
/// writes put `kind = 'episode'` at ~400 rows, and with a plain JOIN the
/// planner then walks every episode in the library through
/// idx_media_kind_grandparent instead.
fn push_played_filter<'a>(
    qb: &mut sqlx::QueryBuilder<'a, sqlx::Sqlite>,
    user_id: Option<&'a Uuid>,
) {
    qb.push(
        " AND media.id IN (\
          SELECT ums.media_id \
          FROM user_media_state ums \
          WHERE ums.play_count > 0",
    );
    if let Some(user_id) = user_id {
        qb.push(" AND ums.user_id = ")
            .push_bind(user_id);
    }
    qb.push(
        " UNION \
          SELECT ep.grandparent_id \
          FROM user_media_state ums \
          CROSS JOIN media ep ON ep.id = ums.media_id AND ep.kind = 'episode' \
          WHERE ums.play_count > 0",
    );
    if let Some(user_id) = user_id {
        qb.push(" AND ums.user_id = ")
            .push_bind(user_id);
    }
    qb.push(" AND ep.grandparent_id IS NOT NULL)");
}

const UNPLAYED_HEAD: &str =
    "NOT EXISTS (SELECT 1 FROM user_media_state ums WHERE ums.media_id = media.id";
const UNPLAYED_TAIL: &str = " AND ums.play_count > 0)";

/// Bound-parameter counterpart to [`unplayed_filter_sql`].
fn push_unplayed_filter<'a>(
    qb: &mut sqlx::QueryBuilder<'a, sqlx::Sqlite>,
    user_id: Option<&'a Uuid>,
) {
    qb.push(" AND ")
        .push(UNPLAYED_HEAD);
    if let Some(user_id) = user_id {
        qb.push(" AND ums.user_id = ")
            .push_bind(user_id);
    }
    qb.push(UNPLAYED_TAIL);
}

/// SQL predicate for items without any `play_count > 0` state for the user
/// (or across any user when `user_clause` is empty). Shared with
/// [`push_unplayed_filter`] via `UNPLAYED_HEAD` / `UNPLAYED_TAIL`.
fn unplayed_filter_sql(user_clause: &str) -> String {
    format!("{UNPLAYED_HEAD}{user_clause}{UNPLAYED_TAIL}")
}

/// Append WHERE clauses for a set of `FilterRule`s onto a query builder.
///
/// Called once for both the count and records builders inside `get_by_filter`.
///
/// # SQL strategy per field
/// - `year` / `rating_*` / `certification` — direct column comparison
/// - `tag` — `media.id IN (SELECT media_id FROM media_tags WHERE ...)`, or a channel's IPTV group
/// - `genre` / `studio` / `country` / `person` — `media.id IN (SELECT left_media_id FROM media_relations JOIN media WHERE ...)`
/// - `catalog` / `collection_member` — `media.id IN (SELECT right_media_id FROM media_relations WHERE ...)`
/// - `has_trailer` — json_array_length check
pub fn apply_filter_rules(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    filter: &remux_sdks::remux::CollectionFilter,
    user_id: Option<&Uuid>,
    skip_watched_true: bool,
) {
    use remux_sdks::remux::FilterMatchMode;

    let group_sep = match filter.match_mode {
        FilterMatchMode::All => " AND ",
        FilterMatchMode::Any => " OR ",
    };

    // Pre-compute SQL for every rule so groups with no valid rules are skipped.
    // filter_rule_to_sql returns None for rules with empty value lists, which
    // would otherwise produce `()` — an invalid SQLite IN clause.
    let valid_groups: Vec<(_, Vec<(String, bool)>)> = filter
        .groups
        .iter()
        .filter_map(|g| {
            let rules: Vec<_> = g
                .rules
                .iter()
                .filter_map(|r| filter_rule_to_sql(r, user_id, skip_watched_true))
                .collect();
            if rules.is_empty() {
                None
            } else {
                Some((g, rules))
            }
        })
        .collect();

    if valid_groups.is_empty() {
        return;
    }

    qb.push(" AND (");
    let mut first_group = true;
    for (group, rules) in valid_groups {
        if !first_group {
            qb.push(group_sep);
        }
        first_group = false;

        let rule_sep = match group.match_mode {
            FilterMatchMode::All => " AND ",
            FilterMatchMode::Any => " OR ",
        };

        qb.push("(");
        let mut first_rule = true;
        for (sql, negated) in rules {
            if !first_rule {
                qb.push(rule_sep);
            }
            first_rule = false;
            if negated {
                qb.push("NOT (");
            }
            qb.push(sql);
            if negated {
                qb.push(")");
            }
        }
        qb.push(")");
    }
    qb.push(")");
}

/// [`apply_filter_rules`] for a user's *policy* filter. Policy `CollectionId`
/// and `CollectionTag` rules hide collection rows from browse views (`collection_visibility_filters`);
/// they never describe media, whose ids are never collection ids, so applying
/// them here would match nothing and empty every content query.
fn apply_policy_filter_rules(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    policy: &remux_sdks::remux::CollectionFilter,
    user_id: Option<&Uuid>,
    skip_watched_true: bool,
) {
    let media_rules = remux_sdks::remux::CollectionFilter {
        match_mode: policy
            .match_mode
            .clone(),
        groups: policy
            .groups
            .iter()
            .map(|g| remux_sdks::remux::FilterGroup {
                match_mode: g
                    .match_mode
                    .clone(),
                rules: g
                    .rules
                    .iter()
                    .filter(|r| !r.is_collection_visibility())
                    .cloned()
                    .collect(),
            })
            .collect(),
    };
    apply_filter_rules(qb, &media_rules, user_id, skip_watched_true);
}

/// Build a self-contained SQL fragment string from a `CollectionFilter`.
///
/// Unlike `apply_filter_rules`, this returns a `String` rather than pushing to a
/// `QueryBuilder`. This allows the fragment to be embedded as a subquery (e.g.
/// `grandparent_id IN (SELECT id FROM media WHERE kind = 'series' AND <fragment>)`).
/// All values are escaped inline via `esc()` — no bound parameters.
///
/// Returns `None` when there are no valid rule groups, meaning the filter places
/// no restriction (all items qualify).
fn build_filter_rules_fragment(
    filter: &remux_sdks::remux::CollectionFilter,
    user_id: Option<&Uuid>,
    skip_watched_true: bool,
) -> Option<String> {
    build_fragment_with(filter, |r| {
        filter_rule_to_sql(r, user_id, skip_watched_true)
    })
}

/// `build_filter_rules_fragment` with the per-rule translation supplied, so a
/// caller can compile some rules against a different row than the rest while
/// keeping the filter's AND/OR grouping and negations intact.
fn build_fragment_with(
    filter: &remux_sdks::remux::CollectionFilter,
    rule_sql: impl Fn(&remux_sdks::remux::FilterRule) -> Option<(String, bool)>,
) -> Option<String> {
    use remux_sdks::remux::FilterMatchMode;

    let group_sep = match filter.match_mode {
        FilterMatchMode::All => " AND ",
        FilterMatchMode::Any => " OR ",
    };

    let valid_groups: Vec<_> = filter
        .groups
        .iter()
        .filter_map(|g| {
            let rules: Vec<_> = g
                .rules
                .iter()
                .filter_map(&rule_sql)
                .collect();
            if rules.is_empty() {
                None
            } else {
                Some((g, rules))
            }
        })
        .collect();

    if valid_groups.is_empty() {
        return None;
    }

    let group_strs: Vec<String> = valid_groups
        .iter()
        .map(|(g, rules)| {
            let rule_sep = match g.match_mode {
                FilterMatchMode::All => " AND ",
                FilterMatchMode::Any => " OR ",
            };
            let rule_strs: Vec<String> = rules
                .iter()
                .map(|(sql, negated)| {
                    if *negated {
                        format!("NOT ({sql})")
                    } else {
                        sql.clone()
                    }
                })
                .collect();
            format!("({})", rule_strs.join(rule_sep))
        })
        .collect();

    Some(format!("({})", group_strs.join(group_sep)))
}

/// Whether `kinds` is only episodes and/or seasons, whose collection rules
/// describe their series rather than the rows themselves.
fn ks_are_children(kinds: Option<&[MediaKind]>) -> bool {
    kinds.is_some_and(|k| {
        !k.is_empty()
            && k.iter()
                .all(|k| matches!(k, MediaKind::Episode | MediaKind::Season))
    })
}

/// Appends a collection's rules for a query that only targets child rows
/// (episodes/seasons). The rules describe which series qualify, not the
/// children themselves, so they are applied through the grandparent.
///
/// With `episode_level` (an Episode collection) `Upcoming` is about the episode
/// itself, so each rule is compiled on its own: `Upcoming` against the episode,
/// everything else against the series, under the filter's original grouping.
/// For any other collection `Upcoming` stays a property of the series.
fn push_child_collection_rules(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    filter: &remux_sdks::remux::CollectionFilter,
    user_id: Option<&Uuid>,
    episode_level: bool,
) {
    use remux_sdks::remux::FilterRule as R;
    let has_upcoming = filter
        .groups
        .iter()
        .any(|g| {
            g.rules
                .iter()
                .any(|r| matches!(r, R::Upcoming { .. }))
        });
    if episode_level && has_upcoming {
        let fragment = build_fragment_with(filter, |rule| match rule {
            // Left bare when it has to hold: wrapping it in IFNULL hides it from
            // the query planner, which then scans every episode (20 s vs 0.2 s
            // on a large library). Only the negation needs the NULL guard.
            R::Upcoming { value: true } => Some((upcoming_episode_sql(user_id), false)),
            R::Upcoming { value: false } => Some((
                format!("IFNULL({}, 0)", upcoming_episode_sql(user_id)),
                true,
            )),
            other => {
                let (sql, negated) = filter_rule_to_sql(other, user_id, false)?;
                let inner = if negated { format!("NOT ({sql})") } else { sql };
                Some((
                    format!(
                        "media.grandparent_id IN \
                        (SELECT id FROM media WHERE kind = 'series' AND {inner})"
                    ),
                    false,
                ))
            }
        });
        if let Some(fragment) = fragment {
            qb.push(format!(" AND {fragment}"));
        }
    } else if let Some(fragment) = build_filter_rules_fragment(filter, user_id, false) {
        qb.push(format!(
            " AND grandparent_id IN \
        (SELECT id FROM media WHERE kind = 'series' AND {fragment})"
        ));
    }
}

/// Whether a query's `Upcoming` rules are about the episode row itself: the
/// parent is an Episode collection, or (without a parent) only episodes are
/// asked for.
fn upcoming_is_episode_level(
    parent: Option<&Media>,
    kinds: Option<&[MediaKind]>,
) -> bool {
    match parent {
        Some(p) => p.collection_media_kind == Some(CollectionMediaKind::Episode),
        None => kinds.is_some_and(|k| {
            !k.is_empty()
                && k.iter()
                    .all(|k| *k == MediaKind::Episode)
        }),
    }
}

/// SQL comparison operator for a `NumericOp`. `NotEq` compares with `=` and
/// is negated by the caller.
fn numeric_op_sql(op: remux_sdks::remux::NumericOp) -> &'static str {
    use remux_sdks::remux::NumericOp;
    match op {
        NumericOp::Eq | NumericOp::NotEq => "=",
        NumericOp::Gt => ">",
        NumericOp::Lt => "<",
        NumericOp::Gte => ">=",
        NumericOp::Lte => "<=",
    }
}

/// `(sql, negated)` comparing `expr` with `value`, as `filter_rule_to_sql`
/// returns it.
fn numeric_rule(
    expr: &str,
    op: remux_sdks::remux::NumericOp,
    value: impl std::fmt::Display,
) -> (String, bool) {
    let sql = format!("{expr} {} {value}", numeric_op_sql(op));
    (sql, op == remux_sdks::remux::NumericOp::NotEq)
}

/// SQL for "this episode is the first not-yet-aired one of a series `user_id`
/// follows": one they have started, or put on their watchlist or favourites.
/// Once an episode has aired it leaves the list (it is next up). Without a
/// user nothing is followed, so it matches nothing.
fn upcoming_episode_sql(user_id: Option<&Uuid>) -> String {
    let Some(id) = user_id else {
        return "0".to_string();
    };
    // Start from the series the user follows (a few hundred at most) rather
    // than from every future episode in the library: on a 3.5M-episode database
    // that took the check from ~300 ms to under 10 ms. CROSS JOIN pins the
    // user's state rows as the outer loop, whatever the planner statistics say.
    format!(
        "(media.kind = 'episode' \
          AND COALESCE(media.digital_released_at, media.released_at) > datetime('now') \
          AND media.grandparent_id IN (SELECT seen.grandparent_id \
            FROM user_media_state ums \
            CROSS JOIN media seen ON seen.id = ums.media_id \
            WHERE ums.user_id = X'{0}' \
              AND (ums.play_count > 0 OR ums.playback_position > 0) \
              AND seen.kind = 'episode' \
            UNION SELECT ums.media_id FROM user_media_state ums \
            WHERE ums.user_id = X'{0}' \
              AND (ums.watchlist = 1 OR ums.favorite = 1)) \
          AND NOT EXISTS (SELECT 1 FROM media earlier \
            WHERE earlier.kind = 'episode' \
              AND earlier.grandparent_id = media.grandparent_id \
              AND COALESCE(earlier.digital_released_at, earlier.released_at) > datetime('now') \
              AND (earlier.parent_idx < media.parent_idx \
                OR (earlier.parent_idx = media.parent_idx AND earlier.idx < media.idx))))",
        id.simple()
    )
}

/// SQL selecting the ids of everything a user played: the items with a play
/// count, plus the series of every played episode. `user_clause` is
/// `" AND ums.user_id = X'..'"`, or empty for any user. `Played` and
/// `ForYou` both use it, so they agree on what "played" means.
/// CROSS JOIN: start the rollup from the user's play state, see
/// push_played_filter.
fn played_media_ids_sql(user_clause: &str) -> String {
    format!(
        "SELECT ums.media_id FROM user_media_state ums \
         WHERE ums.play_count > 0{user_clause} \
         UNION \
         SELECT ep.grandparent_id FROM user_media_state ums \
         CROSS JOIN media ep ON ep.id = ums.media_id \
         WHERE ep.kind = 'episode' AND ep.grandparent_id IS NOT NULL \
           AND ums.play_count > 0{user_clause}"
    )
}

tokio::task_local! {
    /// The `ForYou` pools of the `get_by_filter` call running on this task:
    /// each rule with the ids it matched, best first. The filter's SQL is
    /// built synchronously, so `get_by_filter` ranks them first and the rule
    /// and the `SimilarityScore` sort look them up here.
    static FOR_YOU_POOLS: Arc<Vec<(sdks::remux::FilterRule, Arc<[Uuid]>)>>;
}

/// How many of the best matches a `ForYou` rule keeps by default.
const FOR_YOU_LIMIT: usize = 1000;
/// How many recent plays a `ForYou` taste starts from by default.
const FOR_YOU_SEEDS: usize = 50;
/// Plays older than this many days don't count by default.
const FOR_YOU_WINDOW_DAYS: u32 = 365;
/// Attributes on more than this share of the titles are dropped by default.
const FOR_YOU_MAX_SHARE: f64 = 0.25;
/// Actors billed below this (TMDB order, 0 = top) count for `ForYou`.
const FOR_YOU_TOP_BILLED: i64 = 5;
/// The rating (0-10) `ForYou` assumes for a title without one. Providers
/// report 0 for "no votes", so 0 counts as unknown too.
const FOR_YOU_PRIOR_RATING: f64 = 6.5;
/// Votes that pull a title's rating halfway to `FOR_YOU_PRIOR_RATING`. A
/// title whose vote count is unknown counts as having this many.
const FOR_YOU_PRIOR_VOTES: f64 = 100.0;
/// How many people (or studios) a `ForYou` taste keeps by default; genre
/// mode keeps as many actors and directors to ask a match to share.
const FOR_YOU_TOP_PEOPLE: usize = 12;
/// How many genres a `ForYou` taste keeps by default (at most, in mixed
/// mode).
const FOR_YOU_TOP_GENRES: usize = 4;
/// The dimensions a title seed, and a mixed `ForYou` taste, rank by.
const FOR_YOU_ATTRIBUTE_DIMENSIONS: [sdks::remux::ForYouDimension; 5] = [
    sdks::remux::ForYouDimension::Genre,
    sdks::remux::ForYouDimension::Actor,
    sdks::remux::ForYouDimension::Director,
    sdks::remux::ForYouDimension::Writer,
    sdks::remux::ForYouDimension::Studio,
];
/// Weight of the `ForYou` popularity prior, `ln(1 + popularity)`.
const FOR_YOU_POPULARITY_WEIGHT: f64 = 0.02;
/// A favorite shapes the `ForYou` taste this many times as much as a play.
const FOR_YOU_FAVORITE_WEIGHT: f64 = 2.0;
/// A play or favorite the user liked this much (0-10) or less doesn't shape
/// the `ForYou` taste.
const FOR_YOU_LIKING_FLOOR: f64 = 4.0;
/// A played series counts fully once this many of its episodes (or all of a
/// shorter one) were played; one episode of a long series barely counts.
const FOR_YOU_FULL_SERIES_EPISODES: i64 = 10;

/// A `ForYou` rule with its defaults filled in.
#[derive(Debug, Clone, PartialEq)]
struct ForYouParams {
    dimension: sdks::remux::ForYouDimension,
    seeds: usize,
    window_days: u32,
    top_attributes: usize,
    max_share: f64,
    min_overlap: u32,
    /// `usize::MAX` keeps every match.
    limit: usize,
    /// Mixed mode tops a short row up with genre matches, after every
    /// person match.
    fill_with_genres: bool,
}

impl ForYouParams {
    fn from_rule(rule: &sdks::remux::FilterRule) -> Option<Self> {
        use sdks::remux::ForYouDimension as D;
        let sdks::remux::FilterRule::ForYou {
            dimension,
            seeds,
            window_days,
            top_attributes,
            max_share,
            min_overlap,
            limit,
            fill_with_genres,
        } = rule
        else {
            return None;
        };
        // A genre is shared by thousands of titles and a person by a handful,
        // so genres keep fewer attributes and ask for two in common. A wide
        // seed pool dilutes a single play; keeping a dozen people lets it
        // widen the taste rather than narrow it to the few strongest. Mixed
        // keeps that many of each dimension and needs one person in common
        // (see `for_you_pool`); the other dimensions then rank its matches.
        let genre = matches!(dimension, D::Genre);
        Some(Self {
            dimension: *dimension,
            seeds: seeds
                .unwrap_or(FOR_YOU_SEEDS as u32)
                .max(1) as usize,
            window_days: window_days.unwrap_or(FOR_YOU_WINDOW_DAYS),
            top_attributes: top_attributes
                .unwrap_or(if genre {
                    FOR_YOU_TOP_GENRES as u32
                } else {
                    FOR_YOU_TOP_PEOPLE as u32
                })
                .max(1) as usize,
            max_share: max_share.unwrap_or(FOR_YOU_MAX_SHARE),
            min_overlap: min_overlap
                .unwrap_or(if genre { 2 } else { 1 })
                .max(1),
            limit: match limit.unwrap_or(FOR_YOU_LIMIT as u32) {
                0 => usize::MAX,
                n => n as usize,
            },
            fill_with_genres: fill_with_genres.unwrap_or(false)
                && *dimension == D::Mixed,
        })
    }
}

/// The relations that give a title an attribute of `dimension`, as `AND ...`
/// clauses on `media_relations mr`. Genres and studios have no role: their
/// ids are already typed, so the covering `idx_media_relations_right_left`
/// answers the query alone.
fn for_you_role_sql(dimension: sdks::remux::ForYouDimension) -> String {
    use sdks::remux::ForYouDimension as D;
    match dimension {
        D::Genre | D::Studio => String::new(),
        D::Actor => {
            format!(" AND mr.role = 'actor' AND mr.weight < {FOR_YOU_TOP_BILLED}")
        }
        // Episode directors rotate; a series' author is its creator.
        D::Director => " AND mr.role IN ('director', 'creator')".to_string(),
        D::Writer => " AND mr.role = 'writer'".to_string(),
        // Mixed is ranked per dimension (see `for_you_pool`); as one
        // relation it matches nothing.
        D::Mixed => " AND 0".to_string(),
    }
}

/// The `media.kind`s of `dimension`'s attributes.
fn for_you_attribute_kinds(dimension: sdks::remux::ForYouDimension) -> &'static str {
    use sdks::remux::ForYouDimension as D;
    match dimension {
        D::Genre => "'genre', 'music_genre'",
        D::Studio => "'studio'",
        D::Actor | D::Director | D::Writer | D::Mixed => "'person'",
    }
}

/// The credits of the people genre mode asks a match to share, as an
/// `AND ...` clause on `media_relations mr`: top-billed cast, directors and
/// creators.
fn for_you_people_role_sql() -> String {
    format!(
        " AND ((mr.role = 'actor' AND mr.weight < {FOR_YOU_TOP_BILLED}) \
         OR mr.role IN ('director', 'creator'))"
    )
}

/// SQL for the rating (0-10) of the `media` row `alias`, pulled towards
/// `FOR_YOU_PRIOR_RATING` the fewer TMDB votes it has: the audience rating,
/// else the critic score; 0 or missing reads as unknown, the prior.
fn for_you_rating_sql(alias: &str) -> String {
    let votes = format!(
        "COALESCE(json_extract({alias}.external_ratings, '$.tmdb.vote_count'), \
         {FOR_YOU_PRIOR_VOTES:.1})"
    );
    format!(
        "COALESCE((COALESCE(NULLIF({alias}.rating_audience, 0), \
         NULLIF({alias}.rating_critic, 0) / 10.0) * {votes} \
         + {FOR_YOU_PRIOR_RATING:.1} * {FOR_YOU_PRIOR_VOTES:.1}) \
         / ({votes} + {FOR_YOU_PRIOR_VOTES:.1}), {FOR_YOU_PRIOR_RATING:.1})"
    )
}

/// How much one play shapes the user's taste, before recency: how much they
/// liked it (their own 0-10 rating, else the title's rating), from nothing
/// at 4 or less to 1 at 8 and 1.5 at 10; doubled for a favorite; times how
/// much of it they watched (0-1). One weak watch then can't outweigh plays
/// the user, or everyone, rated well.
fn for_you_seed_weight(
    user_rating: Option<f64>,
    rating: f64,
    favorite: bool,
    completion: f64,
) -> f64 {
    let liking = user_rating
        .filter(|r| *r > 0.0)
        .unwrap_or(rating);
    let favorite = if favorite {
        FOR_YOU_FAVORITE_WEIGHT
    } else {
        1.0
    };
    ((liking - FOR_YOU_LIKING_FLOOR) / (8.0 - FOR_YOU_LIKING_FLOOR)).max(0.0)
        * favorite
        * completion.clamp(0.0, 1.0)
}

/// For each of `ids`, how many titles of `kind` carry it through
/// `dimension`'s relations, and how many titles of `kind` there are: the
/// inputs of the rarity weight `ln((N + 1) / n)` Similar and `ForYou` use.
/// Cached in `ATTRIBUTE_COUNTS`.
async fn attribute_counts(
    db: &SqlitePool,
    kind: &str,
    dimension: sdks::remux::ForYouDimension,
    ids: &[Uuid],
) -> Result<(HashMap<Uuid, i64>, i64)> {
    // Genre entries are keyed by the kind alone, so Similar shares them.
    let key = match dimension {
        sdks::remux::ForYouDimension::Genre => kind.to_string(),
        other => format!("{kind}:{other:?}"),
    };
    let cached: Vec<(Uuid, (i64, i64))> = ids
        .iter()
        .filter_map(|id| {
            ATTRIBUTE_COUNTS
                .get(&(key.clone(), *id))
                .map(|counts| (*id, counts))
        })
        .collect();
    if cached.len() == ids.len() {
        let kind_total = cached
            .iter()
            .map(|(_, (_, total))| *total)
            .max()
            .unwrap_or(0);
        return Ok((
            cached
                .into_iter()
                .map(|(id, (n, _))| (id, n))
                .collect(),
            kind_total,
        ));
    }
    let mut qb = sqlx::QueryBuilder::new(
        "SELECT mr.right_media_id, COUNT(DISTINCT mr.left_media_id) FROM media_relations mr \
         JOIN media m ON m.id = mr.left_media_id AND m.kind = ",
    );
    qb.push_bind(kind);
    qb.push(" WHERE mr.right_media_id IN (");
    let mut sep = qb.separated(", ");
    for id in ids {
        sep.push_bind(*id);
    }
    qb.push(")");
    qb.push(for_you_role_sql(dimension));
    qb.push(" GROUP BY mr.right_media_id");
    let df: HashMap<Uuid, i64> = qb
        .build_query_as::<(Uuid, i64)>()
        .fetch_all(db)
        .await?
        .into_iter()
        .collect();
    let kind_total: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media WHERE kind = ?")
            .bind(kind)
            .fetch_one(db)
            .await?;
    for id in ids {
        let n = df
            .get(id)
            .copied()
            .unwrap_or(0);
        ATTRIBUTE_COUNTS.insert((key.clone(), *id), (n, kind_total));
    }
    Ok((df, kind_total))
}

/// A user's taste in one dimension: the weight of each attribute their
/// plays carry. `seed_attributes` pairs a play's weight (its recency times
/// `for_you_seed_weight`) with an attribute it has. An attribute's summed
/// weight is multiplied by its squared rarity `ln((N + 1) / n)²` among the
/// `kind_total` titles, so a person credited on hundreds of titles (a voice
/// actor, say) counts for less. Attributes on more than `max_share` of the
/// titles (or on the play alone) are dropped, and the `top` strongest kept,
/// strongest first.
fn for_you_taste(
    seed_attributes: &[(f64, Uuid)],
    counts: &HashMap<Uuid, i64>,
    kind_total: i64,
    top: usize,
    max_share: f64,
) -> Vec<(Uuid, f64)> {
    let mut summed: HashMap<Uuid, f64> = HashMap::new();
    for (weight, id) in seed_attributes {
        *summed
            .entry(*id)
            .or_default() += weight;
    }
    let mut taste: Vec<(Uuid, f64)> = summed
        .into_iter()
        .filter_map(|(id, w)| {
            let n = counts
                .get(&id)
                .copied()
                .unwrap_or(0);
            let rarity = ((kind_total as f64 + 1.0) / n as f64).ln();
            (w > 0.0 && n >= 2 && n as f64 <= max_share * kind_total as f64)
                .then(|| (id, w * rarity * rarity))
        })
        .collect();
    taste.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then(a.0.cmp(&b.0))
    });
    taste.truncate(top);
    taste
}

/// One ranked `ForYou` match.
#[derive(Debug, Clone, PartialEq)]
struct ForYouHit {
    id: Uuid,
    score: f64,
    popularity: f64,
}

/// Orders hits best first: score, then popularity, then id (never title, so
/// ties don't cluster alphabetically).
fn sort_for_you_hits(hits: &mut [ForYouHit]) {
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(
                b.popularity
                    .total_cmp(&a.popularity),
            )
            .then(a.id.cmp(&b.id))
    });
}

/// Titles of `kind` that share at least `min_overlap` of the weighted
/// attributes (each through its dimension's relations), best first, at most
/// `limit`. The score is the sum of the shared attributes' weights times the
/// title's rating squared (see `for_you_rating_sql`; the prior counts 1), so
/// a title rated 3 needs about five times the shared weight of one rated 7,
/// plus a small `ln(1 + popularity)` prior. With `people`, a title must also
/// share one of them (see `for_you_people_role_sql`); with `needs_person`,
/// one of its shared attributes must be an actor, director or writer.
/// Titles `user_id` played are left out, and
/// `restrictions` (the requesting user's policy and the query's rating and
/// tag limits) apply inside the query, so a hidden title never takes a slot.
///
/// It needs no taste vector: one title's attributes, or one person with
/// weight 1, rank "more like this" the same way.
async fn rank_by_attributes(
    db: &SqlitePool,
    kind: &str,
    weights: &[(sdks::remux::ForYouDimension, Uuid, f64)],
    min_overlap: u32,
    people: &[Uuid],
    needs_person: bool,
    user_id: &Uuid,
    restrictions: Option<&MediaFilter>,
    limit: usize,
) -> Result<Vec<ForYouHit>> {
    if weights.is_empty() || limit == 0 {
        return Ok(vec![]);
    }
    // The rating is computed once per candidate in a materialized CTE (a
    // flattened subquery would repeat its json_extract for each use).
    let rating = for_you_rating_sql("m");
    let mut qb = sqlx::QueryBuilder::new(format!(
        "WITH c AS MATERIALIZED (SELECT h.id, h.s, {rating} AS rating, \
         COALESCE(mm.popularity_all_time, 0.0) AS popularity"
    ));
    push_attribute_matches(
        &mut qb,
        kind,
        weights,
        min_overlap,
        people,
        needs_person,
        user_id,
        restrictions,
    );
    qb.push(format!(
        ") SELECT id, s * rating * rating / {:.2}, popularity FROM c \
         ORDER BY 2 DESC, 3 DESC, id",
        FOR_YOU_PRIOR_RATING * FOR_YOU_PRIOR_RATING
    ));
    // The popularity prior is added below (SQLite here has no ln()). It is
    // small, so the best few times `limit` by the rest hold the top `limit`.
    if limit != usize::MAX {
        qb.push(" LIMIT ");
        qb.push_bind(limit.saturating_mul(3) as i64);
    }
    let rows: Vec<(Uuid, f64, f64)> = qb
        .build_query_as()
        .fetch_all(db)
        .await?;
    let mut hits: Vec<ForYouHit> = rows
        .into_iter()
        .map(|(id, score, popularity)| ForYouHit {
            id,
            score: score
                + FOR_YOU_POPULARITY_WEIGHT
                    * popularity
                        .max(0.0)
                        .ln_1p(),
            popularity,
        })
        .collect();
    sort_for_you_hits(&mut hits);
    hits.truncate(limit);
    Ok(hits)
}

/// Whether any title would match `rank_by_attributes` with these
/// arguments: the same candidates, but no rating, no sort, and it stops at
/// the first.
async fn attribute_matches_exist(
    db: &SqlitePool,
    kind: &str,
    weights: &[(sdks::remux::ForYouDimension, Uuid, f64)],
    min_overlap: u32,
    user_id: &Uuid,
    restrictions: Option<&MediaFilter>,
) -> Result<bool> {
    if weights.is_empty() {
        return Ok(false);
    }
    let mut qb = sqlx::QueryBuilder::new("SELECT EXISTS (SELECT 1");
    push_attribute_matches(
        &mut qb,
        kind,
        weights,
        min_overlap,
        &[],
        false,
        user_id,
        restrictions,
    );
    qb.push(")");
    Ok(qb
        .build_query_scalar()
        .fetch_one(db)
        .await?)
}

/// The `FROM` and `WHERE` of `rank_by_attributes`: candidates `h` (`id` and
/// summed weight `s`) joined to their `media` row `m` and `media_metrics`
/// `mm`.
fn push_attribute_matches<'a>(
    qb: &mut sqlx::QueryBuilder<'a, sqlx::Sqlite>,
    kind: &'a str,
    weights: &[(sdks::remux::ForYouDimension, Uuid, f64)],
    min_overlap: u32,
    people: &[Uuid],
    needs_person: bool,
    user_id: &Uuid,
    restrictions: Option<&MediaFilter>,
) {
    let mut dimensions: Vec<sdks::remux::ForYouDimension> = vec![];
    for (d, ..) in weights {
        if !dimensions.contains(d) {
            dimensions.push(*d);
        }
    }
    // One pass over the relations of the chosen attributes, on
    // idx_media_relations_right_left. A person can be credited twice on a
    // title (director and creator, or in two dimensions); DISTINCT counts
    // them once. Genres and studios have one relation per title, so a single
    // dimension of them skips it.
    let distinct = if dimensions.len() > 1
        || dimensions.contains(&sdks::remux::ForYouDimension::Director)
    {
        "DISTINCT "
    } else {
        ""
    };
    qb.push(" FROM (SELECT mr.left_media_id AS id, SUM(CASE mr.right_media_id");
    for (_, id, w) in weights {
        qb.push(" WHEN ");
        qb.push_bind(*id);
        qb.push(" THEN ");
        qb.push_bind(*w);
    }
    qb.push(format!(
        " ELSE 0 END) AS s FROM (SELECT {distinct}mr.left_media_id, mr.right_media_id \
         FROM media_relations mr WHERE mr.right_media_id IN ("
    ));
    let mut sep = qb.separated(", ");
    for (_, id, _) in weights {
        sep.push_bind(*id);
    }
    qb.push(")");
    if let [dimension] = dimensions[..] {
        qb.push(for_you_role_sql(dimension));
    } else {
        // Each attribute counts only through its own dimension's relations.
        qb.push(" AND (");
        for (i, dimension) in dimensions
            .iter()
            .enumerate()
        {
            if i > 0 {
                qb.push(" OR ");
            }
            qb.push("(mr.right_media_id IN (");
            let mut sep = qb.separated(", ");
            for (_, id, _) in weights
                .iter()
                .filter(|(d, ..)| d == dimension)
            {
                sep.push_bind(*id);
            }
            qb.push(")");
            qb.push(for_you_role_sql(*dimension));
            qb.push(")");
        }
        qb.push(")");
    }
    qb.push(") mr GROUP BY mr.left_media_id HAVING COUNT(*) >= ");
    qb.push_bind(min_overlap as i64);
    if needs_person {
        // Genres and studios alone are shared by too many titles to say
        // much; a person in common keeps the match on topic.
        qb.push(" AND SUM(CASE mr.right_media_id");
        for (_, id, _) in weights
            .iter()
            .filter(|(d, ..)| is_person_dimension(*d))
        {
            qb.push(" WHEN ");
            qb.push_bind(*id);
            qb.push(" THEN 1");
        }
        qb.push(" ELSE 0 END) > 0");
    }
    qb.push(") h JOIN media m ON m.id = h.id AND m.kind = ");
    qb.push_bind(kind);
    qb.push(" LEFT JOIN media_metrics mm ON mm.media_id = h.id WHERE h.id NOT IN (");
    qb.push(played_media_ids_sql(&format!(
        " AND ums.user_id = X'{}'",
        user_id.simple()
    )));
    qb.push(")");
    if !people.is_empty() {
        qb.push(
            " AND h.id IN (SELECT mr.left_media_id FROM media_relations mr \
             WHERE mr.right_media_id IN (",
        );
        let mut sep = qb.separated(", ");
        for id in people {
            sep.push_bind(*id);
        }
        qb.push(")");
        qb.push(for_you_people_role_sql());
        qb.push(")");
    }
    // Checked per candidate: an uncorrelated `m.id IN (SELECT media.id ...)`
    // lists every row of the library the policy allows into a temp b-tree
    // first, on each ranking query.
    if let Some(restrictions) = restrictions {
        qb.push(" AND EXISTS (SELECT 1 FROM media WHERE media.id = m.id");
        push_policy_conditions(qb, restrictions);
        qb.push(")");
    }
}

/// Whether `dimension`'s attributes are people.
fn is_person_dimension(dimension: sdks::remux::ForYouDimension) -> bool {
    use sdks::remux::ForYouDimension as D;
    matches!(dimension, D::Actor | D::Director | D::Writer)
}

/// One play a `ForYou` taste starts from: a movie or series, with how much
/// it counts (recency times `for_you_seed_weight`).
#[derive(Debug, Clone)]
struct ForYouSeed {
    id: Uuid,
    kind: String,
    weight: f64,
}

/// The plays a `ForYou` taste starts from, newest first: the `count` most
/// recent distinct plays in the last `window_days` (an episode counts as its
/// series), then up to `count` of the user's favorites that aren't among
/// them, which count as if just older than the oldest of those plays. A play
/// counts half as much every `count / 2` plays back. Ignored titles are left out; a series
/// counts by how much of it was played. Imported history keeps its watch
/// time, so it counts by age too.
async fn for_you_seeds(
    db: &SqlitePool,
    user_id: &Uuid,
    window_days: u32,
    count: usize,
) -> Result<Vec<ForYouSeed>> {
    let since = Utc::now().naive_utc() - Duration::days(window_days as i64);
    let rating = for_you_rating_sql("m");
    // (id, kind, user rating, favorite, rating, episodes played, episodes)
    type Row = (Uuid, String, Option<f64>, bool, f64, i64, i64);
    let played: Vec<Row> = sqlx::query_as(&format!(
        "SELECT s.id, s.kind, s.user_rating, s.favorite, s.rating, s.plays, \
           CASE WHEN s.kind = 'series' THEN (SELECT COUNT(*) FROM media e \
             WHERE e.grandparent_id = s.id AND e.kind = 'episode') ELSE 0 END \
         FROM (\
           SELECT m.id, m.kind, su.rating AS user_rating, \
             COALESCE(su.favorite, 0) AS favorite, {rating} AS rating, \
             seed.plays, seed.at \
           FROM (\
             SELECT CASE WHEN p.kind = 'episode' THEN p.grandparent_id ELSE p.id END AS id, \
               MAX(COALESCE(ums.last_played_at, ums.played_at)) AS at, COUNT(*) AS plays \
             FROM user_media_state ums \
             CROSS JOIN media p ON p.id = ums.media_id \
             WHERE ums.user_id = ?1 AND ums.play_count > 0 \
               AND COALESCE(ums.last_played_at, ums.played_at) >= ?2 \
               AND (p.kind IN ('movie', 'series') \
                 OR (p.kind = 'episode' AND p.grandparent_id IS NOT NULL)) \
             GROUP BY 1\
           ) seed \
           JOIN media m ON m.id = seed.id \
           LEFT JOIN user_media_state su ON su.user_id = ?1 AND su.media_id = m.id \
           WHERE COALESCE(su.ignored, 0) = 0 \
           ORDER BY seed.at DESC, m.id LIMIT ?3\
         ) s ORDER BY s.at DESC, s.id"
    ))
    .bind(user_id)
    .bind(since)
    .bind(count as i64)
    .fetch_all(db)
    .await?;
    let favorites: Vec<(Uuid, String, Option<f64>, f64)> = sqlx::query_as(&format!(
        "SELECT m.id, m.kind, su.rating, {rating} FROM user_media_state su \
         CROSS JOIN media m ON m.id = su.media_id \
         WHERE su.user_id = ? AND su.favorite = 1 AND su.ignored = 0 \
           AND m.kind IN ('movie', 'series') \
         ORDER BY COALESCE(su.last_played_at, su.played_at) DESC, m.id LIMIT ?"
    ))
    .bind(user_id)
    .bind(count as i64)
    .fetch_all(db)
    .await?;

    let half_life = (count as f64 / 2.0).max(1.0);
    let recency = |rank: usize| 0.5f64.powf(rank as f64 / half_life);
    let mut seeds: Vec<ForYouSeed> = played
        .into_iter()
        .enumerate()
        .map(
            |(i, (id, kind, user_rating, favorite, rating, plays, episodes))| {
                let completion = if kind == "series" && episodes > 0 {
                    plays as f64 / episodes.min(FOR_YOU_FULL_SERIES_EPISODES) as f64
                } else {
                    1.0
                };
                ForYouSeed {
                    id,
                    kind,
                    weight: recency(i)
                        * for_you_seed_weight(
                            user_rating,
                            rating,
                            favorite,
                            completion,
                        ),
                }
            },
        )
        .collect();
    let older = recency(seeds.len());
    for (id, kind, user_rating, rating) in favorites {
        if !seeds
            .iter()
            .any(|s| s.id == id)
        {
            seeds.push(ForYouSeed {
                id,
                kind,
                weight: older * for_you_seed_weight(user_rating, rating, true, 1.0),
            });
        }
    }
    seeds.retain(|s| s.weight > 0.0);
    Ok(seeds)
}

/// Whether `user_id` has a seed for any `ForYou` rule in `rules`: a play in
/// the rule's window, or a favorite, of a title they didn't ignore and liked
/// above `FOR_YOU_LIKING_FLOOR` (a seed weight above 0, see
/// `for_you_seeds`). One `user_media_state` lookup that stops at the first
/// hit, so deciding whether to list a `ForYou` collection doesn't rank it.
async fn for_you_has_seed(
    db: &SqlitePool,
    user_id: &Uuid,
    rules: &sdks::remux::CollectionFilter,
) -> Result<bool> {
    let Some(window_days) = rules
        .groups
        .iter()
        .flat_map(|g| {
            g.rules
                .iter()
        })
        .filter_map(ForYouParams::from_rule)
        .map(|p| p.window_days)
        .max()
    else {
        return Ok(false);
    };
    let since = Utc::now().naive_utc() - Duration::days(window_days as i64);
    let rating = for_you_rating_sql("m");
    let found: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM user_media_state ums \
           CROSS JOIN media p ON p.id = ums.media_id \
           CROSS JOIN media m ON m.id = \
             CASE WHEN p.kind = 'episode' THEN p.grandparent_id ELSE p.id END \
           LEFT JOIN user_media_state su ON su.user_id = ?1 AND su.media_id = m.id \
           WHERE ums.user_id = ?1 \
             AND ((ums.play_count > 0 \
                 AND COALESCE(ums.last_played_at, ums.played_at) >= ?2) \
               OR (ums.favorite = 1 AND p.kind IN ('movie', 'series'))) \
             AND m.kind IN ('movie', 'series') \
             AND COALESCE(su.ignored, 0) = 0 \
             AND COALESCE(NULLIF(su.rating, 0), {rating}) > {FOR_YOU_LIKING_FLOOR:.1})"
    ))
    .bind(user_id)
    .bind(since)
    .fetch_one(db)
    .await?;
    Ok(found)
}

/// The (title, attribute) pairs of `dimension` the `titles` carry.
async fn attribute_links(
    db: &SqlitePool,
    titles: &[Uuid],
    dimension: sdks::remux::ForYouDimension,
) -> Result<Vec<(Uuid, Uuid)>> {
    if titles.is_empty() {
        return Ok(vec![]);
    }
    let mut qb = sqlx::QueryBuilder::new(format!(
        "SELECT DISTINCT mr.left_media_id, mr.right_media_id FROM media_relations mr \
         JOIN media a ON a.id = mr.right_media_id AND a.kind IN ({}) \
         WHERE mr.left_media_id IN (",
        for_you_attribute_kinds(dimension)
    ));
    let mut sep = qb.separated(", ");
    for id in titles {
        sep.push_bind(*id);
    }
    qb.push(")");
    qb.push(for_you_role_sql(dimension));
    Ok(qb
        .build_query_as()
        .fetch_all(db)
        .await?)
}

/// The user's taste in `dimension` among titles of `kind`, from `links`
/// (see `attribute_links`) of the plays of that kind. See
/// `for_you_taste`.
async fn for_you_kind_taste(
    db: &SqlitePool,
    kind: &str,
    dimension: sdks::remux::ForYouDimension,
    seeds: &HashMap<Uuid, &ForYouSeed>,
    links: &[(Uuid, Uuid)],
    top: usize,
    max_share: f64,
) -> Result<Vec<(Uuid, f64)>> {
    let seed_attributes: Vec<(f64, Uuid)> = links
        .iter()
        .filter_map(|(seed, attribute)| {
            let seed = seeds
                .get(seed)
                .filter(|s| s.kind == kind)?;
            Some((seed.weight, *attribute))
        })
        .collect();
    if seed_attributes.is_empty() {
        return Ok(vec![]);
    }
    let mut ids: Vec<Uuid> = seed_attributes
        .iter()
        .map(|(_, a)| *a)
        .collect();
    ids.sort();
    ids.dedup();
    let (counts, kind_total) = attribute_counts(db, kind, dimension, &ids).await?;
    Ok(for_you_taste(
        &seed_attributes,
        &counts,
        kind_total,
        top,
        max_share,
    ))
}

/// The titles `rule` (a `ForYou` rule) recommends to `user_id`, best first.
/// `kinds` limits the candidates to the query's kinds; `restrictions`, see
/// `rank_by_attributes`.
async fn for_you_pool(
    db: &SqlitePool,
    rule: &sdks::remux::FilterRule,
    user_id: &Uuid,
    kinds: Option<&[MediaKind]>,
    restrictions: Option<&MediaFilter>,
) -> Result<Vec<Uuid>> {
    use sdks::remux::ForYouDimension as D;
    let Some(p) = ForYouParams::from_rule(rule) else {
        return Ok(vec![]);
    };
    let seeds = for_you_seeds(db, user_id, p.window_days, p.seeds).await?;
    if seeds.is_empty() {
        return Ok(vec![]);
    }
    let by_id: HashMap<Uuid, &ForYouSeed> = seeds
        .iter()
        .map(|s| (s.id, s))
        .collect();
    let seed_ids: Vec<Uuid> = seeds
        .iter()
        .map(|s| s.id)
        .collect();
    // Mixed mode ranks by every dimension at once, each keeping its own
    // strongest attributes.
    let mixed = p.dimension == D::Mixed;
    let dimensions = if mixed {
        &FOR_YOU_ATTRIBUTE_DIMENSIONS[..]
    } else {
        std::slice::from_ref(&p.dimension)
    };
    let mut links = vec![];
    for dimension in dimensions {
        links.push((
            *dimension,
            attribute_links(db, &seed_ids, *dimension).await?,
        ));
    }
    // Genre mode also asks for one of the user's strongest actors or
    // directors in common, so the row follows them rather than listing the
    // best-rated titles of a genre.
    let mut people_links = vec![];
    if p.dimension == D::Genre {
        for dimension in [D::Actor, D::Director] {
            people_links
                .push((dimension, attribute_links(db, &seed_ids, dimension).await?));
        }
    }

    // Movies are recommended from movie plays, series from series plays.
    let mut hits = vec![];
    // Per kind, the genre part of the taste, for `fill_with_genres`.
    type GenreTaste = (String, Vec<(D, Uuid, f64)>);
    let mut genre_tastes: Vec<GenreTaste> = vec![];
    for kind in [MediaKind::Movie, MediaKind::Series] {
        if kinds.is_some_and(|k| !k.is_empty() && !k.contains(&kind)) {
            continue;
        }
        let kind_str = kind.to_string();
        let mut weights = vec![];
        for (dimension, links) in &links {
            let top = if mixed && *dimension == D::Genre {
                p.top_attributes
                    .min(FOR_YOU_TOP_GENRES)
            } else {
                p.top_attributes
            };
            let taste = for_you_kind_taste(
                db,
                &kind_str,
                *dimension,
                &by_id,
                links,
                top,
                p.max_share,
            )
            .await?;
            weights.extend(
                taste
                    .into_iter()
                    .map(|(id, w)| (*dimension, id, w)),
            );
        }
        let mut people = vec![];
        for (dimension, links) in &people_links {
            let taste = for_you_kind_taste(
                db,
                &kind_str,
                *dimension,
                &by_id,
                links,
                FOR_YOU_TOP_PEOPLE,
                p.max_share,
            )
            .await?;
            people.extend(
                taste
                    .into_iter()
                    .map(|(id, _)| id),
            );
        }
        if p.fill_with_genres {
            let genres: Vec<_> = weights
                .iter()
                .filter(|(d, ..)| *d == D::Genre)
                .copied()
                .collect();
            if !genres.is_empty() {
                genre_tastes.push((kind_str.clone(), genres));
            }
        }
        if weights.is_empty()
            || (!people_links.is_empty() && people.is_empty())
            || (mixed
                && !weights
                    .iter()
                    .any(|(d, ..)| is_person_dimension(*d)))
        {
            continue;
        }
        let mut ranked = rank_by_attributes(
            db,
            &kind_str,
            &weights,
            p.min_overlap,
            &people,
            mixed,
            user_id,
            restrictions,
            p.limit,
        )
        .await?;
        // Scores of movies and series come from different tastes; scaling
        // each kind's best to 1 mixes them fairly when both are listed.
        if let Some(best) = ranked
            .first()
            .map(|h| h.score)
            .filter(|b| *b > 0.0)
        {
            for h in &mut ranked {
                h.score /= best;
            }
        }
        hits.extend(ranked);
    }
    sort_for_you_hits(&mut hits);
    hits.truncate(p.limit);
    let mut ids: Vec<Uuid> = hits
        .iter()
        .map(|h| h.id)
        .collect();
    // A short row is topped up with titles that share the strongest genres
    // (the same weights, rating and exclusions, no person needed). They come
    // after every person match, so the top of the row doesn't change, and
    // they are only ranked here, when a list is asked for, never to decide
    // whether to show the collection. Genres on more than `max_share` of the
    // titles were dropped from the taste already.
    if ids.len() < p.limit && !genre_tastes.is_empty() {
        let taken: HashSet<Uuid> = ids
            .iter()
            .copied()
            .collect();
        let mut fill = vec![];
        for (kind, weights) in &genre_tastes {
            // Up to `limit` so that dropping the person matches (they can
            // share a genre too) still leaves `limit - ids.len()`.
            let mut ranked = rank_by_attributes(
                db,
                kind,
                weights,
                1,
                &[],
                false,
                user_id,
                restrictions,
                p.limit,
            )
            .await?;
            ranked.retain(|h| !taken.contains(&h.id));
            if let Some(best) = ranked
                .first()
                .map(|h| h.score)
                .filter(|b| *b > 0.0)
            {
                for h in &mut ranked {
                    h.score /= best;
                }
            }
            fill.extend(ranked);
        }
        sort_for_you_hits(&mut fill);
        fill.truncate(p.limit - ids.len());
        ids.extend(
            fill.into_iter()
                .map(|h| h.id),
        );
    }
    Ok(ids)
}

/// The requesting user's policy and the query's rating and tag limits, for
/// `rank_by_attributes`; `None` when there are none.
fn ranking_restrictions(filter: &MediaFilter, user_id: Uuid) -> Option<MediaFilter> {
    let restricts = filter
        .policy_filter
        .is_some()
        || filter
            .max_parental_rating
            .is_some()
        || filter
            .blocked_tags
            .is_some()
        || filter
            .allowed_tags
            .is_some();
    restricts.then(|| MediaFilter {
        user_id: Some(user_id),
        policy_filter: filter
            .policy_filter
            .clone(),
        max_parental_rating: filter.max_parental_rating,
        blocked_tags: filter
            .blocked_tags
            .clone(),
        allowed_tags: filter
            .allowed_tags
            .clone(),
        ..Default::default()
    })
}

/// The pool of every `ForYou` rule in `filter`, for `FOR_YOU_POOLS`. Empty
/// without a requesting user.
async fn for_you_pools(
    db: &SqlitePool,
    filter: &MediaFilter,
) -> Result<Vec<(sdks::remux::FilterRule, Arc<[Uuid]>)>> {
    let (Some(user_id), Some(rules)) = (
        filter.user_id,
        filter
            .filter_rules
            .as_ref(),
    ) else {
        return Ok(vec![]);
    };
    ranked_pools(
        db,
        &user_id,
        rules,
        filter
            .kind
            .as_deref(),
        ranking_restrictions(filter, user_id).as_ref(),
    )
    .await
}

/// The pool of every ranked rule (`ForYou` or `RecentSeed`) in `rules` for
/// `user_id`, each rule with its ids, best first.
async fn ranked_pools(
    db: &SqlitePool,
    user_id: &Uuid,
    rules: &sdks::remux::CollectionFilter,
    kinds: Option<&[MediaKind]>,
    restrictions: Option<&MediaFilter>,
) -> Result<Vec<(sdks::remux::FilterRule, Arc<[Uuid]>)>> {
    use sdks::remux::FilterRule as R;
    let mut pools: Vec<(sdks::remux::FilterRule, Arc<[Uuid]>)> = vec![];
    for rule in rules
        .groups
        .iter()
        .flat_map(|g| {
            g.rules
                .iter()
        })
        .filter(|r| matches!(r, R::ForYou { .. } | R::RecentSeed { .. }))
    {
        if pools
            .iter()
            .any(|(r, _)| r == rule)
        {
            continue;
        }
        let pool = if matches!(rule, R::RecentSeed { .. }) {
            recent_seed_pool(db, rule, user_id, kinds, restrictions).await?
        } else {
            for_you_pool(db, rule, user_id, kinds, restrictions).await?
        };
        pools.push((rule.clone(), pool.into()));
    }
    Ok(pools)
}

/// Whether a query on `kinds` lists movies and whether it lists series
/// (no kinds: both).
fn lists_movies_and_series(kinds: Option<&[MediaKind]>) -> (bool, bool) {
    match kinds {
        Some(k) if !k.is_empty() => (
            k.contains(&MediaKind::Movie),
            k.contains(&MediaKind::Series),
        ),
        _ => (true, true),
    }
}

/// The `count` most recent distinct plays of `user_id` in the last
/// `window_days`, newest first, as (id, kind, title): movies if `movies`,
/// series if `series`, an episode counting as its series. Imported history
/// keeps its watch time, so it counts by age too.
async fn recent_plays(
    db: &SqlitePool,
    user_id: &Uuid,
    window_days: u32,
    count: usize,
    movies: bool,
    series: bool,
) -> Result<Vec<(Uuid, String, String)>> {
    let kinds = match (movies, series) {
        (true, true) => {
            "(p.kind IN ('movie', 'series') \
             OR (p.kind = 'episode' AND p.grandparent_id IS NOT NULL))"
        }
        (true, false) => "p.kind = 'movie'",
        (false, true) => {
            "(p.kind = 'series' OR (p.kind = 'episode' AND p.grandparent_id IS NOT NULL))"
        }
        (false, false) => return Ok(vec![]),
    };
    let since = Utc::now().naive_utc() - Duration::days(window_days as i64);
    Ok(sqlx::query_as(&format!(
        "SELECT s.id, s.kind, s.title FROM (\
           SELECT CASE WHEN p.kind = 'episode' THEN p.grandparent_id ELSE p.id END AS id, \
             MAX(COALESCE(ums.last_played_at, ums.played_at)) AS at \
           FROM user_media_state ums \
           CROSS JOIN media p ON p.id = ums.media_id \
           WHERE ums.user_id = ? AND ums.play_count > 0 \
             AND COALESCE(ums.last_played_at, ums.played_at) >= ? \
             AND {kinds} \
           GROUP BY 1 ORDER BY at DESC, 1 LIMIT ?\
         ) seed JOIN media s ON s.id = seed.id ORDER BY seed.at DESC, seed.id"
    ))
    .bind(user_id)
    .bind(since)
    .bind(count as i64)
    .fetch_all(db)
    .await?)
}

/// A `RecentSeed` rule with its defaults filled in.
#[derive(Debug, Clone, PartialEq)]
struct RecentSeedParams {
    seed: sdks::remux::RecentSeedKind,
    /// From 1.
    index: usize,
    /// For an attribute seed: the recent play (from 1) it is taken from.
    of_title: Option<usize>,
    window_days: u32,
    min_overlap: u32,
    /// `usize::MAX` keeps every match.
    limit: usize,
    /// A title seed's short row is filled with titles sharing fewer than
    /// `min_overlap` attributes (at least one).
    fill: bool,
}

impl RecentSeedParams {
    fn from_rule(rule: &sdks::remux::FilterRule) -> Option<Self> {
        let sdks::remux::FilterRule::RecentSeed {
            seed,
            index,
            of_title,
            window_days,
            min_overlap,
            limit,
            fill_with_partial_matches,
            ..
        } = rule
        else {
            return None;
        };
        // A title brings a dozen attributes; one in common (often a genre)
        // isn't "like it". An attribute seed is the one attribute.
        let title = matches!(seed, sdks::remux::RecentSeedKind::Title);
        Some(Self {
            seed: *seed,
            index: index
                .unwrap_or(1)
                .max(1) as usize,
            of_title: of_title
                .filter(|_| !title)
                .map(|n| n.max(1) as usize),
            window_days: window_days.unwrap_or(FOR_YOU_WINDOW_DAYS),
            min_overlap: if title {
                min_overlap
                    .unwrap_or(2)
                    .max(1)
            } else {
                1
            },
            limit: match limit.unwrap_or(FOR_YOU_LIMIT as u32) {
                0 => usize::MAX,
                n => n as usize,
            },
            // An attribute seed needs only the one attribute already.
            fill: title && fill_with_partial_matches.unwrap_or(false),
        })
    }
}

/// The seed of a `RecentSeed` row: a recently played title (with its kind)
/// or an attribute of the user's recent plays.
#[derive(Debug, Clone, PartialEq)]
struct RecentSeed {
    id: Uuid,
    /// The played title's kind; `None` for an attribute.
    title_kind: Option<String>,
    name: String,
}

/// Each user's `RecentSeed` seeds: (user, seed kind, index, play bound to,
/// window, lists movies, lists series) → seed, or none. A home screen resolves a row's
/// seed for its name and again for its items; a new play shows within a
/// minute.
#[allow(clippy::type_complexity)]
static RECENT_SEEDS: LazyLock<
    moka::sync::Cache<
        (
            Uuid,
            sdks::remux::RecentSeedKind,
            usize,
            Option<usize>,
            u32,
            bool,
            bool,
        ),
        Option<RecentSeed>,
    >,
> = LazyLock::new(|| {
    moka::sync::Cache::builder()
        .max_capacity(10_000)
        .time_to_live(std::time::Duration::from_secs(60))
        .build()
});

/// `user_id`'s seed for `p`, from plays of movies if `movies` and of series
/// if `series`. A title seed is the `index`th most recent distinct play; an
/// attribute seed the `index`th strongest attribute of its dimension in the
/// user's taste, as `ForYou` weighs it (see `for_you_seeds` and
/// `for_you_taste`), or with `of_title` the `index`th of its dimension on
/// that recent play (see `play_attribute`).
async fn recent_seed(
    db: &SqlitePool,
    p: &RecentSeedParams,
    user_id: &Uuid,
    movies: bool,
    series: bool,
) -> Result<Option<RecentSeed>> {
    let key = (
        *user_id,
        p.seed,
        p.index,
        p.of_title,
        p.window_days,
        movies,
        series,
    );
    if let Some(seed) = RECENT_SEEDS.get(&key) {
        return Ok(seed);
    }
    let seed = match p
        .seed
        .dimension()
    {
        None => recent_plays(db, user_id, p.window_days, p.index, movies, series)
            .await?
            .into_iter()
            .nth(p.index - 1)
            .map(|(id, kind, name)| RecentSeed {
                id,
                title_kind: Some(kind),
                name,
            }),
        Some(dimension)
            if p.of_title
                .is_some() =>
        {
            let of_title = p
                .of_title
                .unwrap_or(1);
            match recent_plays(db, user_id, p.window_days, of_title, movies, series)
                .await?
                .into_iter()
                .nth(of_title - 1)
            {
                Some((play, _, _)) => play_attribute(db, play, dimension, p.index)
                    .await?
                    .map(|(id, name)| RecentSeed {
                        id,
                        title_kind: None,
                        name,
                    }),
                None => None,
            }
        }
        Some(dimension) => {
            let plays: Vec<ForYouSeed> =
                for_you_seeds(db, user_id, p.window_days, FOR_YOU_SEEDS.max(p.index))
                    .await?
                    .into_iter()
                    .filter(|s| {
                        (movies && s.kind == "movie") || (series && s.kind == "series")
                    })
                    .collect();
            let weight: HashMap<Uuid, f64> = plays
                .iter()
                .map(|s| (s.id, s.weight))
                .collect();
            let play_ids: Vec<Uuid> = plays
                .iter()
                .map(|s| s.id)
                .collect();
            let seed_attributes: Vec<(f64, Uuid)> =
                attribute_links(db, &play_ids, dimension)
                    .await?
                    .into_iter()
                    .filter_map(|(title, attribute)| {
                        Some((*weight.get(&title)?, attribute))
                    })
                    .collect();
            let mut ids: Vec<Uuid> = seed_attributes
                .iter()
                .map(|(_, a)| *a)
                .collect();
            ids.sort();
            ids.dedup();
            // Rarity across the kinds listed.
            let mut counts: HashMap<Uuid, i64> = HashMap::new();
            let mut total = 0;
            for (kind, listed) in
                [(MediaKind::Movie, movies), (MediaKind::Series, series)]
            {
                if !listed || ids.is_empty() {
                    continue;
                }
                let (n, kind_total) =
                    attribute_counts(db, &kind.to_string(), dimension, &ids).await?;
                for (id, n) in n {
                    *counts
                        .entry(id)
                        .or_default() += n;
                }
                total += kind_total;
            }
            let taste = for_you_taste(
                &seed_attributes,
                &counts,
                total,
                p.index,
                FOR_YOU_MAX_SHARE,
            );
            match taste.get(p.index - 1) {
                Some((id, _)) => {
                    let name: Option<String> =
                        sqlx::query_scalar("SELECT title FROM media WHERE id = ?")
                            .bind(id)
                            .fetch_optional(db)
                            .await?;
                    name.map(|name| RecentSeed {
                        id: *id,
                        title_kind: None,
                        name,
                    })
                }
                None => None,
            }
        }
    };
    RECENT_SEEDS.insert(key, seed.clone());
    Ok(seed)
}

/// The `index`th (from 1) attribute of `dimension` on `title`, as (id,
/// name): people in billing order (cast top-billed only, see
/// `for_you_role_sql`), then by name.
async fn play_attribute(
    db: &SqlitePool,
    title: Uuid,
    dimension: sdks::remux::ForYouDimension,
    index: usize,
) -> Result<Option<(Uuid, String)>> {
    Ok(sqlx::query_as(&format!(
        "SELECT a.id, a.title FROM media_relations mr \
         JOIN media a ON a.id = mr.right_media_id AND a.kind IN ({}) \
         WHERE mr.left_media_id = ?{} \
         GROUP BY a.id ORDER BY MIN(COALESCE(mr.weight, {i})), a.title, a.id \
         LIMIT 1 OFFSET ?",
        for_you_attribute_kinds(dimension),
        for_you_role_sql(dimension),
        i = i32::MAX,
    ))
    .bind(title)
    .bind(index as i64 - 1)
    .fetch_optional(db)
    .await?)
}

/// The titles a `RecentSeed` rule recommends to `user_id`, best first. A
/// title seed ranks titles of its kind by its genres, top-billed cast,
/// directors and creators, writers and studios, each weighted by rarity
/// (attributes on more than a quarter of the titles, or on the seed alone,
/// are dropped); an attribute seed ranks the titles that have it. `kinds`
/// and `restrictions`, see `for_you_pool`.
async fn recent_seed_pool(
    db: &SqlitePool,
    rule: &sdks::remux::FilterRule,
    user_id: &Uuid,
    kinds: Option<&[MediaKind]>,
    restrictions: Option<&MediaFilter>,
) -> Result<Vec<Uuid>> {
    let Some(p) = RecentSeedParams::from_rule(rule) else {
        return Ok(vec![]);
    };
    let (movies, series) = lists_movies_and_series(kinds);
    let Some(seed) = recent_seed(db, &p, user_id, movies, series).await? else {
        return Ok(vec![]);
    };
    let mut hits = vec![];
    match (
        p.seed
            .dimension(),
        seed.title_kind
            .as_deref(),
    ) {
        (None, Some(kind)) => {
            let weights = title_seed_weights(db, seed.id, kind).await?;
            hits = rank_by_attributes(
                db,
                kind,
                &weights,
                p.min_overlap,
                &[],
                false,
                user_id,
                restrictions,
                p.limit,
            )
            .await?;
            // A short row is topped up with titles sharing fewer of the
            // seed's attributes (at least one): the same weights, rating and
            // exclusions, ranked among themselves after every full match, so
            // the top of the row doesn't change. Only ranked here, when a
            // list is asked for.
            if p.fill && p.min_overlap > 1 && hits.len() < p.limit {
                let taken: HashSet<Uuid> = hits
                    .iter()
                    .map(|h| h.id)
                    .collect();
                // Up to `limit`, so that leaving out the full matches (they
                // are among these) still leaves enough.
                let fill = rank_by_attributes(
                    db,
                    kind,
                    &weights,
                    1,
                    &[],
                    false,
                    user_id,
                    restrictions,
                    p.limit,
                )
                .await?;
                let room = p.limit - hits.len();
                hits.extend(
                    fill.into_iter()
                        .filter(|h| !taken.contains(&h.id))
                        .take(room),
                );
            }
        }
        (Some(dimension), _) => {
            for (kind, listed) in
                [(MediaKind::Movie, movies), (MediaKind::Series, series)]
            {
                if listed {
                    hits.extend(
                        rank_by_attributes(
                            db,
                            &kind.to_string(),
                            &[(dimension, seed.id, 1.0)],
                            1,
                            &[],
                            false,
                            user_id,
                            restrictions,
                            p.limit,
                        )
                        .await?,
                    );
                }
            }
            sort_for_you_hits(&mut hits);
            hits.truncate(p.limit);
        }
        (None, None) => {}
    }
    Ok(hits
        .into_iter()
        .map(|h| h.id)
        .collect())
}

/// The attributes a title seed of `kind` ranks by: its genres, top-billed
/// cast, directors and creators, writers and studios, each weighted by
/// rarity (those on more than a quarter of the titles, or on the seed alone,
/// are dropped).
async fn title_seed_weights(
    db: &SqlitePool,
    seed: Uuid,
    kind: &str,
) -> Result<Vec<(sdks::remux::ForYouDimension, Uuid, f64)>> {
    let mut weights = vec![];
    for dimension in FOR_YOU_ATTRIBUTE_DIMENSIONS {
        let ids: Vec<Uuid> = attribute_links(db, &[seed], dimension)
            .await?
            .into_iter()
            .map(|(_, a)| a)
            .collect();
        if ids.is_empty() {
            continue;
        }
        let (counts, total) = attribute_counts(db, kind, dimension, &ids).await?;
        for id in ids {
            let n = counts
                .get(&id)
                .copied()
                .unwrap_or(0);
            if n >= 2 && n as f64 <= FOR_YOU_MAX_SHARE * total as f64 {
                weights.push((dimension, id, ((total as f64 + 1.0) / n as f64).ln()));
            }
        }
    }
    Ok(weights)
}

/// Whether to list a collection with the `RecentSeed` `rule` for `user_id`
/// when only deciding whether it is empty, without ranking it. An attribute
/// seed that resolves survived the rarity filter, so it is on at least two
/// titles and the row is listed. A title seed, or an attribute taken from
/// one play (`of_title`), can have no matches, so it runs
/// `attribute_matches_exist`, which stops at the first (with
/// `fill_with_partial_matches`, at one attribute in common). `kinds` and
/// `restrictions`, see `recent_seed_pool`.
async fn recent_seed_listed(
    db: &SqlitePool,
    rule: &sdks::remux::FilterRule,
    user_id: &Uuid,
    kinds: Option<&[MediaKind]>,
    restrictions: Option<&MediaFilter>,
) -> Result<bool> {
    let Some(p) = RecentSeedParams::from_rule(rule) else {
        return Ok(false);
    };
    let (movies, series) = lists_movies_and_series(kinds);
    let Some(seed) = recent_seed(db, &p, user_id, movies, series).await? else {
        return Ok(false);
    };
    match (
        p.seed
            .dimension(),
        seed.title_kind
            .as_deref(),
    ) {
        (Some(dimension), _)
            if p.of_title
                .is_some() =>
        {
            for (kind, listed) in
                [(MediaKind::Movie, movies), (MediaKind::Series, series)]
            {
                if listed
                    && attribute_matches_exist(
                        db,
                        &kind.to_string(),
                        &[(dimension, seed.id, 1.0)],
                        1,
                        user_id,
                        restrictions,
                    )
                    .await?
                {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        (Some(_), _) => Ok(true),
        (None, Some(kind)) => {
            let weights = title_seed_weights(db, seed.id, kind).await?;
            // With the fill, one attribute in common is enough to list it.
            let min_overlap = if p.fill { 1 } else { p.min_overlap };
            attribute_matches_exist(
                db,
                kind,
                &weights,
                min_overlap,
                user_id,
                restrictions,
            )
            .await
        }
        (None, None) => Ok(false),
    }
}

/// Whether to list a collection with ranked rules (`ForYou`, `RecentSeed`)
/// for `user_id` when only deciding whether it is empty: the user has a
/// `ForYou` seed (if it has `ForYou` rules) and each `RecentSeed` row is
/// listed (see `recent_seed_listed`). No pool is ranked.
async fn ranked_rules_listed(
    db: &SqlitePool,
    user_id: &Uuid,
    rules: &sdks::remux::CollectionFilter,
    kinds: Option<&[MediaKind]>,
    restrictions: Option<&MediaFilter>,
) -> Result<bool> {
    use sdks::remux::FilterRule as R;
    let ranked: Vec<&R> = rules
        .groups
        .iter()
        .flat_map(|g| {
            g.rules
                .iter()
        })
        .filter(|r| matches!(r, R::ForYou { .. } | R::RecentSeed { .. }))
        .collect();
    if ranked
        .iter()
        .any(|r| matches!(r, R::ForYou { .. }))
        && !for_you_has_seed(db, user_id, rules).await?
    {
        return Ok(false);
    }
    for rule in ranked
        .into_iter()
        .filter(|r| matches!(r, R::RecentSeed { .. }))
    {
        if !recent_seed_listed(db, rule, user_id, kinds, restrictions).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Media {
    /// Names each `RecentSeed` collection in `records` whose rule has a
    /// `name` for `user_id`: the template with `{seed}` replaced by the
    /// user's seed. A collection without a seed for the user keeps its name
    /// (it has no items, so lists that hide empty collections skip it).
    async fn name_recent_seed_rows(
        db: &SqlitePool,
        records: &mut [Media],
        user_id: &Uuid,
    ) {
        for media in records
            .iter_mut()
            .filter(|m| m.kind == MediaKind::Collection)
        {
            let Some(rule) = media
                .parse_smart_filter()
                .and_then(|f| f.recent_seed_name_rule())
                .cloned()
            else {
                continue;
            };
            let (
                Some(p),
                sdks::remux::FilterRule::RecentSeed {
                    name: Some(template),
                    ..
                },
            ) = (RecentSeedParams::from_rule(&rule), &rule)
            else {
                continue;
            };
            let kinds = media
                .collection_media_kind
                .as_ref()
                .map(CollectionMediaKind::media_kinds);
            let (movies, series) = lists_movies_and_series(kinds.as_deref());
            match recent_seed(db, &p, user_id, movies, series).await {
                Ok(Some(seed)) => media.title = template.replace("{seed}", &seed.name),
                Ok(None) => {}
                Err(e) => {
                    warn!("failed to resolve the seed of collection {}: {e}", media.id)
                }
            }
        }
    }
}

/// The ids `rule` ranked for the running `get_by_filter`, best first.
fn for_you_pool_ids(rule: &sdks::remux::FilterRule) -> Option<Arc<[Uuid]>> {
    FOR_YOU_POOLS
        .try_with(|pools| {
            pools
                .iter()
                .find(|(r, _)| r == rule)
                .map(|(_, ids)| ids.clone())
        })
        .ok()
        .flatten()
}

/// SQL giving the outer `media` row its place in `ids` (0 = first), or
/// `ids.len()` when it isn't there.
fn for_you_rank_sql(ids: &[Uuid]) -> String {
    let mut sql = String::from("CASE media.id");
    for (i, id) in ids
        .iter()
        .enumerate()
    {
        sql.push_str(&format!(" WHEN X'{}' THEN {i}", id.simple()));
    }
    sql.push_str(&format!(" ELSE {} END", ids.len()));
    sql
}

/// Translate one `FilterRule` into a raw SQL fragment.
///
/// Values are embedded directly — no string parsing needed since the rule carries typed values.
/// Returns `(sql, negated)` — caller wraps in `NOT(...)` when negated is true.
/// Returns `None` if the rule should be skipped (e.g. empty values list).
fn filter_rule_to_sql(
    rule: &remux_sdks::remux::FilterRule,
    user_id: Option<&Uuid>,
    skip_watched_true: bool,
) -> Option<(String, bool)> {
    use remux_sdks::remux::{FilterRule as R, NumericOp, SetOp};

    if skip_watched_true {
        if matches!(rule, R::Played { value: true }) {
            return None;
        }
    }

    fn esc(s: &str) -> String {
        s.replace('\'', "''")
    }

    fn in_list(values: &[String]) -> Option<String> {
        let items: Vec<String> = values
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| format!("lower('{}')", esc(s)))
            .collect();
        if items.is_empty() {
            return None;
        }
        Some(items.join(", "))
    }

    match rule {
        R::Year { op, value } => Some(numeric_rule(
            "CAST(strftime('%Y', released_at) AS INTEGER)",
            *op,
            value,
        )),
        R::RatingAudience { op, value } => {
            Some(numeric_rule("rating_audience", *op, value))
        }
        R::RatingCritic { op, value } => {
            Some(numeric_rule("rating_critic", *op, value))
        }
        R::ParentalRating { op, value } => {
            let negated = *op == NumericOp::NotEq;
            let sql = match op {
                NumericOp::Eq | NumericOp::NotEq => {
                    format!("certification_age = {value}")
                }
                NumericOp::Gt => format!(
                    "COALESCE(certification_age, (SELECT p.certification_age FROM media p WHERE p.id = COALESCE(media.grandparent_id, media.parent_id))) > {value}"
                ),
                NumericOp::Lt => format!(
                    "COALESCE(certification_age, (SELECT p.certification_age FROM media p WHERE p.id = COALESCE(media.grandparent_id, media.parent_id))) <= {value}"
                ),
                NumericOp::Gte | NumericOp::Lte => format!(
                    "COALESCE(certification_age, (SELECT p.certification_age FROM media p WHERE p.id = COALESCE(media.grandparent_id, media.parent_id))) {} {value}",
                    numeric_op_sql(*op)
                ),
            };
            Some((sql, negated))
        }
        // Stored in seconds; compared in whole minutes.
        R::Runtime { op, value } => {
            Some(numeric_rule("(media.runtime / 60)", *op, value))
        }
        // One row per item in `media_metrics`; the range is served by the
        // partial `idx_media_metrics_popularity_all_time` index. Not-equal is
        // matched as `<>` inside the subquery rather than negated outside it:
        // `NOT IN` would match every item without a metrics row.
        R::Popularity { op, value } => {
            let cmp = match op {
                NumericOp::NotEq => format!("popularity_all_time <> {value}"),
                op => numeric_rule("popularity_all_time", *op, value).0,
            };
            Some((
                format!("media.id IN (SELECT media_id FROM media_metrics WHERE {cmp})"),
                false,
            ))
        }
        R::DateAdded { op, value } => {
            // "Added fewer than N days ago" is "added after the moment N days
            // ago", so the comparison flips. Written against
            // DATE_CREATED_ORDER_EXPR so `idx_media_created_epoch` serves it.
            let since = format!("unixepoch('now', '-{} days')", value.max(&0));
            let negated = *op == NumericOp::NotEq;
            let sql = match op {
                NumericOp::Eq | NumericOp::NotEq => format!(
                    "date({DATE_CREATED_ORDER_EXPR}, 'unixepoch') = date('now', '-{} days')",
                    value.max(&0)
                ),
                NumericOp::Lt => format!("{DATE_CREATED_ORDER_EXPR} > {since}"),
                NumericOp::Lte => format!("{DATE_CREATED_ORDER_EXPR} >= {since}"),
                NumericOp::Gt => format!("{DATE_CREATED_ORDER_EXPR} < {since}"),
                NumericOp::Gte => format!("{DATE_CREATED_ORDER_EXPR} <= {since}"),
            };
            Some((sql, negated))
        }
        R::SeriesStatus { op, values } => {
            let list = in_list(values)?;
            let negated = matches!(op, SetOp::IsNot | SetOp::NotIn);
            Some((format!("lower(media.status) IN ({list})"), negated))
        }
        R::SeasonCount { op, value } => {
            // CASE so the count only runs for series rows, through
            // `idx_media_parent_kind_release`. Season 0 holds the specials.
            // Other kinds get NULL, so a negated rule doesn't match them.
            let (cmp, negated) = numeric_rule(
                "(SELECT COUNT(*) FROM media s WHERE s.parent_id = media.id \
                  AND s.kind = 'season' AND COALESCE(s.idx, 1) <> 0)",
                *op,
                value,
            );
            Some((
                format!("CASE WHEN media.kind = 'series' THEN {cmp} ELSE NULL END"),
                negated,
            ))
        }
        R::Certification { op, values } => {
            let negated = matches!(op, SetOp::IsNot | SetOp::NotIn);
            let sql = match op {
                SetOp::Is | SetOp::IsNot => {
                    let v = esc(values
                        .first()
                        .map(|s| s.as_str())
                        .unwrap_or(""));
                    format!("lower(certification) = lower('{v}')")
                }
                SetOp::In | SetOp::NotIn => {
                    let list = in_list(values)?;
                    format!("lower(certification) IN ({list})")
                }
            };
            Some((sql, negated))
        }
        R::Country { op, values } => {
            let negated = matches!(op, SetOp::IsNot | SetOp::NotIn);
            let sql = match op {
                SetOp::Is | SetOp::IsNot => {
                    let v = esc(values
                        .first()
                        .map(|s| s.as_str())
                        .unwrap_or(""));
                    format!(
                        "media.id IN (SELECT mr.left_media_id FROM media_relations mr \
                         WHERE mr.right_media_id IN \
                         (SELECT id FROM media WHERE kind = 'country' AND lower(title) = lower('{v}')))"
                    )
                }
                SetOp::In | SetOp::NotIn => {
                    let list = in_list(values)?;
                    format!(
                        "media.id IN (SELECT mr.left_media_id FROM media_relations mr \
                         WHERE mr.right_media_id IN \
                         (SELECT id FROM media WHERE kind = 'country' AND lower(title) IN ({list})))"
                    )
                }
            };
            Some((sql, negated))
        }
        R::OriginalLanguage { op, values } => {
            let negated = matches!(op, SetOp::IsNot | SetOp::NotIn);
            let sql = match op {
                SetOp::Is | SetOp::IsNot => {
                    let v = esc(values
                        .first()
                        .map(|s| s.as_str())
                        .unwrap_or(""));
                    format!("lower(original_language) = lower('{v}')")
                }
                SetOp::In | SetOp::NotIn => {
                    let list = in_list(values)?;
                    format!("lower(original_language) IN ({list})")
                }
            };
            Some((sql, negated))
        }
        // `CollectionTag` matches a collection row by its own tags, the same
        // query as `Tag`; in a user policy it hides collection rows instead,
        // through `collection_visibility_filters`.
        R::Tag { op, values } | R::CollectionTag { op, values } => {
            let negated = matches!(op, SetOp::IsNot | SetOp::NotIn);
            let sql = match op {
                SetOp::Is | SetOp::IsNot => {
                    let v = esc(values
                        .first()
                        .map(|s| s.as_str())
                        .unwrap_or(""));
                    format!(
                        "(media.id IN (SELECT mt.media_id FROM media_tags mt WHERE mt.tag COLLATE NOCASE = lower('{v}')) OR media.id IN ({CHANNEL_GROUP_IDS_SQL}lower('{v}'))))"
                    )
                }
                SetOp::In | SetOp::NotIn => {
                    let list = in_list(values)?;
                    format!(
                        "(media.id IN (SELECT mt.media_id FROM media_tags mt WHERE mt.tag COLLATE NOCASE IN ({list})) OR media.id IN ({CHANNEL_GROUP_IDS_SQL}{list})))"
                    )
                }
            };
            Some((sql, negated))
        }
        R::Genre { op, values } => {
            let negated = matches!(op, SetOp::IsNot | SetOp::NotIn);
            let sql = match op {
                SetOp::Is | SetOp::IsNot => {
                    let v = esc(values
                        .first()
                        .map(|s| s.as_str())
                        .unwrap_or(""));
                    format!(
                        "media.id IN (SELECT mr.left_media_id FROM media_relations mr \
                         WHERE mr.right_media_id IN \
                         (SELECT id FROM media WHERE kind = 'genre' AND lower(title) = lower('{v}')))"
                    )
                }
                SetOp::In | SetOp::NotIn => {
                    let list = in_list(values)?;
                    format!(
                        "media.id IN (SELECT mr.left_media_id FROM media_relations mr \
                         WHERE mr.right_media_id IN \
                         (SELECT id FROM media WHERE kind = 'genre' AND lower(title) IN ({list})))"
                    )
                }
            };
            Some((sql, negated))
        }
        R::Studio { op, values } => {
            let negated = matches!(op, SetOp::IsNot | SetOp::NotIn);
            let sql = match op {
                SetOp::Is | SetOp::IsNot => {
                    let v = esc(values
                        .first()
                        .map(|s| s.as_str())
                        .unwrap_or(""));
                    format!(
                        "media.id IN (SELECT mr.left_media_id FROM media_relations mr \
                         WHERE mr.right_media_id IN \
                         (SELECT id FROM media WHERE kind = 'studio' AND lower(title) = lower('{v}')))"
                    )
                }
                SetOp::In | SetOp::NotIn => {
                    let list = in_list(values)?;
                    format!(
                        "media.id IN (SELECT mr.left_media_id FROM media_relations mr \
                         WHERE mr.right_media_id IN \
                         (SELECT id FROM media WHERE kind = 'studio' AND lower(title) IN ({list})))"
                    )
                }
            };
            Some((sql, negated))
        }
        R::HasTrailer { value } => {
            let sql = if *value {
                "json_array_length(trailers) > 0".to_string()
            } else {
                "(trailers IS NULL OR json_array_length(trailers) = 0)".to_string()
            };
            Some((sql, false))
        }
        R::Person { op, values } => {
            let negated = matches!(op, SetOp::IsNot | SetOp::NotIn);
            let sql = match op {
                SetOp::Is | SetOp::IsNot => {
                    let v = esc(values
                        .first()
                        .map(|s| s.as_str())
                        .unwrap_or(""));
                    format!(
                        "media.id IN (SELECT mr.left_media_id FROM media_relations mr \
                         JOIN media p ON p.id = mr.right_media_id \
                         WHERE p.kind = 'person' AND lower(p.title) = lower('{v}'))"
                    )
                }
                SetOp::In | SetOp::NotIn => {
                    let list = in_list(values)?;
                    format!(
                        "media.id IN (SELECT mr.left_media_id FROM media_relations mr \
                         JOIN media p ON p.id = mr.right_media_id \
                         WHERE p.kind = 'person' AND lower(p.title) IN ({list}))"
                    )
                }
            };
            Some((sql, negated))
        }
        R::Catalog { op, catalog_ids } if !catalog_ids.is_empty() => {
            let in_clause = catalog_ids
                .iter()
                .map(|id| format!("X'{}'", id.simple()))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "media.id IN (SELECT mr.right_media_id FROM media_relations mr \
                 WHERE mr.role = 'catalog' AND mr.left_media_id IN ({in_clause}))"
            );
            let negated = matches!(op, SetOp::IsNot | SetOp::NotIn);
            Some((sql, negated))
        }
        R::Catalog { .. } => None,
        R::GroupContainer { value } => {
            let sql = "media.parent_id IS NOT NULL".to_string();
            Some((sql, !value))
        }
        // Disabled: only ever matches manual collections (media_relations has
        // no rows for smart collections — their contents are computed from
        // their own filter at query time, never materialized), so this
        // silently filtered nothing for anyone using it on a smart collection.
        // No-op regardless of content so any rule already saved in a user's
        // policy stops being applied rather than half-working.
        R::CollectionMember { .. } => None,
        // Matches a collection row by its own id: how a smart collection of
        // collections picks its members. A user *policy* uses the same rule to
        // hide collections, but never through here — see
        // `apply_policy_filter_rules` and `collection_visibility_filters`.
        R::CollectionId { op, ids } if !ids.is_empty() => {
            let in_clause = ids
                .iter()
                .map(|id| format!("X'{}'", id.simple()))
                .collect::<Vec<_>>()
                .join(", ");
            let negated = matches!(op, SetOp::IsNot | SetOp::NotIn);
            Some((format!("media.id IN ({in_clause})"), negated))
        }
        R::CollectionId { .. } => None,
        R::Favorite { value } => {
            let user_clause = user_id
                .map(|id| format!(" AND ums.user_id = X'{}'", id.simple()))
                .unwrap_or_default();
            Some((
                user_flag_filter_sql("favorite", &user_clause, *value),
                false,
            ))
        }
        R::Watchlist { value } => {
            // A watchlist is one user's. With no requesting user there is no
            // list to read, rather than the union of everyone's.
            let Some(user_id) = user_id else {
                return Some((if *value { "0" } else { "1" }.to_string(), false));
            };
            // List the user's few watchlisted ids (`idx_ums_user_watchlist`)
            // rather than probing their state once per media row.
            let user_clause = format!(" AND ums.user_id = X'{}'", user_id.simple());
            Some((
                user_flag_filter_sql("watchlist", &user_clause, *value),
                false,
            ))
        }
        R::Played { value } => {
            let user_clause = user_id
                .map(|id| format!(" AND ums.user_id = X'{}'", id.simple()))
                .unwrap_or_default();
            let sql = if *value {
                format!("media.id IN ({})", played_media_ids_sql(&user_clause))
            } else {
                unplayed_filter_sql(&user_clause)
            };
            Some((sql, false))
        }
        R::Upcoming { value } => {
            let episode = upcoming_episode_sql(user_id);
            // Only dates still to come. A movie that is out in cinemas but has
            // no digital date is not upcoming: most library movies have no
            // digital date, so counting those would list every recent release.
            // IFNULL: an item with no date is not upcoming, rather than unknown,
            // so `Upcoming = false` still lists it.
            // CASE rather than OR: SQLite evaluates every OR branch, and the
            // episode subqueries made counting movies take seconds.
            let sql = format!(
                "CASE WHEN media.kind IN ('movie', 'series') THEN \
                    IFNULL(COALESCE(media.digital_released_at, media.released_at) > datetime('now'), 0) \
                  WHEN media.kind = 'episode' THEN IFNULL({episode}, 0) \
                  ELSE 0 END"
            );
            Some((sql, !*value))
        }
        R::ForYou { .. } | R::RecentSeed { .. } => {
            // Recommendations are one user's: without a requesting user, or
            // with nothing ranked for them, nothing matches.
            let ids = user_id
                .and_then(|_| for_you_pool_ids(rule))
                .filter(|ids| !ids.is_empty());
            let Some(ids) = ids else {
                return Some(("0".to_string(), false));
            };
            let list = ids
                .iter()
                .map(|id| format!("X'{}'", id.simple()))
                .collect::<Vec<_>>()
                .join(", ");
            Some((format!("media.id IN ({list})"), false))
        }
        R::MediaKind { op, values } if !values.is_empty() => {
            let negated = matches!(op, SetOp::IsNot | SetOp::NotIn);
            let mut db_kinds: Vec<&'static str> = Vec::new();
            for v in values {
                match v.as_str() {
                    "movie" => db_kinds.push("movie"),
                    "series" => {
                        db_kinds.extend_from_slice(&["series", "episode", "season"])
                    }
                    "music" => db_kinds.extend_from_slice(&[
                        "track",
                        "album",
                        "artist",
                        "music_genre",
                    ]),
                    "live_tv" => {
                        db_kinds.extend_from_slice(&["tv_channel", "tv_program"])
                    }
                    _ => {}
                }
            }
            if db_kinds.is_empty() {
                return None;
            }
            let list = db_kinds
                .iter()
                .map(|k| format!("'{k}'"))
                .collect::<Vec<_>>()
                .join(", ");
            Some((format!("media.kind IN ({list})"), negated))
        }
        R::MediaKind { .. } => None,
        R::InProgress { value } => {
            // Progress is one user's. With no requesting user nothing is in
            // progress, rather than anything anyone has started.
            let sql = user_id.map_or_else(|| "0".to_string(), in_progress_sql);
            Some((sql, !*value))
        }
    }
}

/// SQL for "`user_id` has started this and not finished it": a movie or
/// episode with a resume position, or a series with a played or partly watched
/// episode and an aired episode outside the specials they haven't played.
///
/// Both halves start from the user's own state rows (`idx_ums_user_play_state`);
/// only the series they started are checked for an unplayed episode, through
/// `idx_media_kind_grandparent`. The unary `+` keeps the air date out of index
/// selection: with the sampled stats `PRAGMA optimize` writes, the planner
/// otherwise picks `idx_media_kind_released_at` and walks every aired episode
/// in the library once per started series.
fn in_progress_sql(user_id: &Uuid) -> String {
    format!(
        "media.id IN (\
          SELECT ums.media_id FROM user_media_state ums \
          WHERE ums.user_id = X'{0}' AND ums.playback_position > 0 \
          UNION \
          SELECT started.series_id FROM (\
            SELECT DISTINCT ep.grandparent_id AS series_id FROM user_media_state ums \
            CROSS JOIN media ep ON ep.id = ums.media_id \
            WHERE ums.user_id = X'{0}' \
              AND (ums.play_count > 0 OR ums.playback_position > 0) \
              AND ep.kind = 'episode' AND ep.grandparent_id IS NOT NULL) started \
          WHERE EXISTS (SELECT 1 FROM media unplayed \
            WHERE unplayed.kind = 'episode' \
              AND unplayed.grandparent_id = started.series_id \
              AND COALESCE(unplayed.parent_idx, 1) <> 0 \
              AND +unplayed.released_at <= datetime('now') \
              AND NOT EXISTS (SELECT 1 FROM user_media_state seen \
                WHERE seen.user_id = X'{0}' AND seen.media_id = unplayed.id \
                  AND seen.play_count > 0)))",
        user_id.simple()
    )
}

fn build_episode_relations_from_ep(
    media: &Media,
    ep: &crate::sdks::stremio::Episode,
) -> Vec<(MediaRelation, Media)> {
    let mut relations = Vec::new();
    let add_names = |relations: &mut Vec<(MediaRelation, Media)>,
                     names: Option<&Vec<String>>,
                     role: RelationRole| {
        let names: Vec<String> = names
            .map(|v| v.as_slice())
            .unwrap_or_default()
            .iter()
            .flat_map(|s| {
                s.split(',')
                    .map(|n| {
                        n.trim()
                            .to_string()
                    })
            })
            .filter(|s| !s.is_empty())
            .collect();
        for (i, name) in names
            .into_iter()
            .enumerate()
        {
            let person_id = crate::common::stable_media_uuid(
                &MediaKind::Person,
                &name.to_lowercase(),
            );
            relations.push((
                MediaRelation {
                    left_media_id: media.id,
                    right_media_id: person_id,
                    weight: Some(i as i64),
                    role: Some(role.clone()),
                    ..Default::default()
                },
                Media {
                    id: person_id,
                    title: name.clone(),
                    kind: MediaKind::Person,
                    ..Default::default()
                },
            ));
        }
    };
    add_names(
        &mut relations,
        ep.directors
            .as_ref(),
        RelationRole::Director,
    );
    add_names(
        &mut relations,
        ep.writers
            .as_ref(),
        RelationRole::Writer,
    );
    relations
}

pub(crate) fn build_genre_relations_from_names(
    left_id: uuid::Uuid,
    names: &[String],
    kind: MediaKind,
) -> Vec<(MediaRelation, Media)> {
    names
        .iter()
        .map(|name| {
            let gid = crate::common::stable_media_uuid(&kind, &name.to_lowercase());
            (
                MediaRelation {
                    left_media_id: left_id,
                    right_media_id: gid,
                    ..Default::default()
                },
                Media {
                    id: gid,
                    title: name.clone(),
                    kind: kind.clone(),
                    ..Default::default()
                },
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {

    /// A season or series reports only its released episodes, as marking it
    /// played marks only those.
    #[tokio::test]
    async fn released_episode_numbers_leave_out_what_has_not_aired() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let aired = crate::integration_test::seed_episode(ctx).await;
        let now = chrono::Utc::now().naive_utc();
        let mut released = aired.clone();
        released.released_at = Some(now - chrono::Duration::days(7));
        released.digital_released_at = released.released_at;
        released
            .save(&ctx.db)
            .await
            .unwrap();
        let mut upcoming = super::Media {
            id: Uuid::new_v4(),
            title: "Next week".into(),
            idx: Some(2),
            released_at: Some(now + chrono::Duration::days(7)),
            digital_released_at: Some(now + chrono::Duration::days(7)),
            ..aired.clone()
        };
        upcoming
            .save(&ctx.db)
            .await
            .unwrap();
        let season = super::Media::get_by_id(
            &ctx.db,
            &aired
                .parent_id
                .unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
        let series = super::Media::get_by_id(
            &ctx.db,
            &aired
                .grandparent_id
                .unwrap(),
        )
        .await
        .unwrap()
        .unwrap();

        for item in [&season, &series] {
            assert_eq!(
                item.released_episode_numbers(&ctx.db, Some(now))
                    .await
                    .unwrap(),
                vec![(1, 1)]
            );
        }
    }
    #[tokio::test]
    async fn find_episode_id_matches_by_series_season_and_episode_number() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let episode = crate::integration_test::seed_episode(ctx).await;
        let series = episode
            .grandparent_id
            .unwrap();

        let found = super::Media::find_episode_id(&ctx.db, series, 1, 1)
            .await
            .unwrap();
        let other = super::Media::find_episode_id(&ctx.db, series, 1, 2)
            .await
            .unwrap();

        assert_eq!(found, Some(episode.id));
        assert_eq!(other, None);
    }

    /// Importers name an episode as TMDB numbers it, so one shown in another
    /// season (TMDB's S1E27, shown as S2E3) is found by TMDB's numbers only.
    #[tokio::test]
    async fn an_episode_shown_elsewhere_is_found_by_its_tmdb_numbers() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let mut episode = crate::integration_test::seed_episode(ctx).await;
        episode.parent_idx = Some(2);
        episode.idx = Some(3);
        episode
            .external_ids
            .tmdb_season = Some(1);
        episode
            .external_ids
            .tmdb_episode = Some(27);
        episode
            .save(&ctx.db)
            .await
            .unwrap();
        let series = episode
            .grandparent_id
            .unwrap();

        let by_tmdb = super::Media::find_episode_id(&ctx.db, series, 1, 27)
            .await
            .unwrap();
        let by_shown = super::Media::find_episode_id(&ctx.db, series, 2, 3)
            .await
            .unwrap();
        let batched = super::Media::episode_ids_by_number(&ctx.db, &[series])
            .await
            .unwrap();

        assert_eq!(episode.tmdb_numbers(), Some((1, 27)));
        assert_eq!(by_tmdb, Some(episode.id));
        assert_eq!(by_shown, None);
        assert_eq!(batched.get(&(series, 1, 27)), Some(&episode.id));
        assert_eq!(batched.get(&(series, 2, 3)), None);
    }

    #[tokio::test]
    async fn batched_lookups_match_the_single_ones_in_order() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let movie = crate::integration_test::seed_movie(ctx).await;
        let episode = crate::integration_test::seed_episode(ctx).await;
        let series = episode
            .grandparent_id
            .unwrap();
        let unknown = super::ExternalIds {
            tmdb: Some(1),
            ..Default::default()
        };
        let exts = [
            movie
                .external_ids
                .clone(),
            unknown,
            movie
                .external_ids
                .clone(),
        ];

        let found = super::Media::find_many_by_external_ids(
            &ctx.db,
            &super::MediaKind::Movie,
            &exts,
        )
        .await
        .unwrap();
        let mut single = Vec::new();
        for ext in &exts {
            single.push(
                super::Media::find_by_external_ids(
                    &ctx.db,
                    &super::MediaKind::Movie,
                    ext,
                )
                .await,
            );
        }
        let episodes = super::Media::episode_ids_by_number(&ctx.db, &[series])
            .await
            .unwrap();

        assert_eq!(found, vec![Some(movie.id), None, Some(movie.id)]);
        assert_eq!(found, single);
        assert_eq!(episodes.get(&(series, 1, 1)), Some(&episode.id));
        assert_eq!(episodes.get(&(series, 1, 2)), None);
    }

    async fn query_plan(db: &sqlx::SqlitePool, sql: &str) -> String {
        use sqlx::Row;
        sqlx::query(&format!("EXPLAIN QUERY PLAN {sql}"))
            .fetch_all(db)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<String, _>(3))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A tag lookup finds channels by IPTV group through the partial
    /// expression index, both as a `Tag` rule and as a `Tags` filter or tag
    /// policy, instead of parsing every channel's `external_ids`.
    #[tokio::test]
    async fn channel_group_tag_lookup_uses_its_index() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        for op in [remux_sdks::remux::SetOp::Is, remux_sdks::remux::SetOp::In] {
            let (rule, _) = super::filter_rule_to_sql(
                &remux_sdks::remux::FilterRule::Tag {
                    op,
                    values: vec!["News".into()],
                },
                None,
                false,
            )
            .unwrap();
            let plan =
                query_plan(db, &format!("SELECT id FROM media WHERE {rule}")).await;
            assert!(plan.contains("idx_media_channel_group"), "{plan}");
        }
        let mut qb = sqlx::QueryBuilder::new("SELECT id FROM media WHERE 1=1");
        super::push_has_any_tag(&mut qb, &["News".to_string()], false);
        let plan = query_plan(
            db,
            &qb.sql()
                .replace('?', "'News'"),
        )
        .await;
        assert!(plan.contains("idx_media_channel_group"), "{plan}");
    }

    #[test]
    fn renumbered_episodes_are_matched_by_an_unambiguous_external_id() {
        use super::{ExternalIds, Media, renumbered_episodes};
        use uuid::Uuid;
        let ext = |tmdb: Option<i64>, tvdb: Option<i64>| ExternalIds {
            tmdb,
            tvdb,
            ..Default::default()
        };
        let written = |id: u128, ext: ExternalIds| Media {
            id: Uuid::from_u128(id),
            external_ids: ext,
            ..Default::default()
        };
        let written = vec![
            // S2E1, TMDB's former S1E13.
            written(1, ext(Some(13), Some(113))),
            // Rewritten in place.
            written(2, ext(Some(2), None)),
            // Two episodes sharing a TVDB id.
            written(3, ext(Some(30), Some(300))),
            written(4, ext(Some(40), Some(300))),
            written(5, ext(Some(50), None)),
            written(
                6,
                ExternalIds {
                    imdb: super::NonEmptyString::try_new("tt600".to_string()).ok(),
                    ..Default::default()
                },
            ),
        ];
        let stored = vec![
            (Uuid::from_u128(10), ext(Some(13), Some(113))),
            (Uuid::from_u128(2), ext(Some(2), None)),
            // Missing from this refresh, but nowhere else either.
            (Uuid::from_u128(11), ext(Some(99), None)),
            // Only by the shared TVDB id.
            (Uuid::from_u128(12), ext(None, Some(300))),
            // Its ids point at two different episodes.
            (Uuid::from_u128(13), ext(Some(30), Some(113))),
            (Uuid::from_u128(14), ext(Some(50), None)),
            // Only by IMDb id.
            (
                Uuid::from_u128(15),
                ExternalIds {
                    imdb: super::NonEmptyString::try_new("tt600".to_string()).ok(),
                    ..Default::default()
                },
            ),
        ];
        let moves: Vec<(u128, u128)> = renumbered_episodes(&stored, &written)
            .into_iter()
            .map(|(old, new)| {
                (
                    old.as_u128(),
                    new.id
                        .as_u128(),
                )
            })
            .collect();
        assert_eq!(moves, [(10, 1), (14, 5), (15, 6)]);
    }

    /// Red Roses: the Stremio addon's S2E101 is TMDB's S2E1.
    #[test]
    fn an_episode_the_other_source_numbers_differently_is_matched_by_its_stremio_id() {
        use super::{ExternalIds, Media, renumbered_episodes};
        use uuid::Uuid;
        let ext = |tmdb: Option<i64>, stremio: &str| ExternalIds {
            tmdb,
            custom_stremio_id: Some(stremio.to_string()),
            ..Default::default()
        };
        let moves = |stored: &[(u128, ExternalIds)],
                     written: &[(u128, ExternalIds)]| {
            let stored: Vec<(Uuid, ExternalIds)> = stored
                .iter()
                .map(|(id, ext)| (Uuid::from_u128(*id), ext.clone()))
                .collect();
            let written: Vec<Media> = written
                .iter()
                .map(|(id, ext)| Media {
                    id: Uuid::from_u128(*id),
                    external_ids: ext.clone(),
                    ..Default::default()
                })
                .collect();
            renumbered_episodes(&stored, &written)
                .into_iter()
                .map(|(old, new)| {
                    (
                        old.as_u128(),
                        new.id
                            .as_u128(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let addon = (101, ext(None, "tt1:2:101"));
        let tmdb = (1, ext(Some(11), "tt1:2:101"));

        assert_eq!(moves(&[addon.clone()], &[tmdb.clone()]), [(101, 1)]);
        assert_eq!(moves(&[tmdb.clone()], &[addon.clone()]), [(1, 101)]);
        // A duplicate from before, whichever source answers.
        let both = [addon.clone(), tmdb.clone()];
        assert_eq!(moves(&both, &[tmdb.clone()]), [(101, 1)]);
        assert_eq!(moves(&both, &[addon.clone()]), [(1, 101)]);

        // Two TMDB episodes the streams have as one stay apart.
        let second_half = (2, ext(Some(12), "tt1:2:101"));
        assert_eq!(moves(&[tmdb.clone()], &[second_half.clone()]), []);
        let halves = [tmdb, second_half];
        assert_eq!(moves(&halves, &[addon.clone()]), []);
        assert_eq!(moves(&[addon], &halves), []);
    }

    #[tokio::test]
    async fn a_renumbered_episode_is_removed_and_its_watch_state_moves_along() {
        use super::{ExternalIds, Media, MediaKind};
        use uuid::Uuid;
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let series_ext = ExternalIds {
            tmdb: Some(1),
            ..Default::default()
        };
        let series = Media {
            id: Uuid::new_v4(),
            kind: MediaKind::Series,
            title: "Series".into(),
            external_ids: series_ext.clone(),
            ..Default::default()
        };
        let season = |idx| Media {
            id: Uuid::new_v4(),
            kind: MediaKind::Season,
            title: format!("Season {idx}"),
            idx: Some(idx),
            parent_id: Some(series.id),
            grandparent_id: Some(series.id),
            ..Default::default()
        };
        let (season1, season2) = (season(1), season(2));
        let episode = |season: &Media, idx, tmdb| Media {
            id: Uuid::new_v4(),
            kind: MediaKind::Episode,
            title: format!("Episode {idx}"),
            idx: Some(idx),
            parent_idx: season.idx,
            parent_id: Some(season.id),
            grandparent_id: Some(series.id),
            external_ids: ExternalIds {
                tmdb: Some(tmdb),
                ..Default::default()
            },
            ..Default::default()
        };
        // TMDB moved S1E13 to S2E1; S1E12 is simply missing this time.
        let old = episode(&season1, 13, 113);
        let missing = episode(&season1, 12, 112);
        let new = episode(&season2, 1, 113);
        for mut media in [
            series.clone(),
            season1.clone(),
            season2.clone(),
            old.clone(),
            missing.clone(),
            new.clone(),
        ] {
            media
                .save(db)
                .await
                .unwrap();
        }
        let user = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO user_media_state (user_id, media_id, play_count) VALUES (?, ?, 1)",
        )
        .bind(user)
        .bind(old.id)
        .execute(db)
        .await
        .unwrap();
        // Another user already has state on both: merged, not lost.
        let both = Uuid::new_v4();
        for (media_id, play_count, favorite) in [(old.id, 3, true), (new.id, 1, false)]
        {
            sqlx::query(
                "INSERT INTO user_media_state (user_id, media_id, play_count, favorite) VALUES (?, ?, ?, ?)",
            )
            .bind(both)
            .bind(media_id)
            .bind(play_count)
            .bind(favorite)
            .execute(db)
            .await
            .unwrap();
        }
        // A person of the old episode.
        let person = Media {
            id: Uuid::new_v4(),
            kind: MediaKind::Person,
            title: "Person".into(),
            ..Default::default()
        };
        person
            .clone()
            .save(db)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO media_relations (relation_id, left_media_id, right_media_id) VALUES (?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(old.id)
        .bind(person.id)
        .execute(db)
        .await
        .unwrap();
        let playlist = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO media_relations (relation_id, left_media_id, right_media_id) VALUES (?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(playlist)
        .bind(old.id)
        .execute(db)
        .await
        .unwrap();

        let stored = Media::stored_episode_ids(db, series.id)
            .await
            .unwrap();
        let moved =
            Media::move_renumbered_episodes(db, &series_ext, &stored, &[new.clone()])
                .await
                .unwrap();

        assert_eq!(moved, 1);
        assert!(
            Media::get_by_id(db, &old.id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            Media::get_by_id(db, &missing.id)
                .await
                .unwrap()
                .is_some()
        );
        let (media_id, play_count, media_raw): (Uuid, i64, Option<String>) =
            sqlx::query_as(
                "SELECT media_id, play_count, media_raw FROM user_media_state WHERE user_id = ?",
            )
            .bind(user)
            .fetch_one(db)
            .await
            .unwrap();
        assert_eq!((media_id, play_count), (new.id, 1));
        assert_eq!(
            media_raw,
            new.identity_raw(Some(&series_ext))
                .identity_key()
        );
        let entry: Uuid = sqlx::query_scalar(
            "SELECT right_media_id FROM media_relations WHERE left_media_id = ?",
        )
        .bind(playlist)
        .fetch_one(db)
        .await
        .unwrap();
        assert_eq!(entry, new.id);
        let merged: Vec<(Uuid, i64, bool)> = sqlx::query_as(
            "SELECT media_id, play_count, favorite FROM user_media_state WHERE user_id = ?",
        )
        .bind(both)
        .fetch_all(db)
        .await
        .unwrap();
        assert_eq!(merged, [(new.id, 3, true)]);
        let old_links: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM media_relations WHERE left_media_id = ?",
        )
        .bind(old.id)
        .fetch_one(db)
        .await
        .unwrap();
        assert_eq!(old_links, 0);
    }

    #[test]
    fn episode_counts_played_percentage_matches_jellyfin_folders() {
        let pct = |total, unplayed| {
            super::EpisodeCounts {
                total,
                unplayed,
                items: total,
            }
            .played_percentage()
        };
        assert_eq!(pct(0, 0), None);
        assert_eq!(pct(4, 4), Some(0.0));
        assert_eq!(pct(4, 3), Some(25.0));
        assert_eq!(pct(4, 0), Some(100.0));
    }

    use super::*;

    fn tmdb_ratings(score: f64, vote_count: Option<u32>) -> ExternalRatings {
        ExternalRatings {
            tmdb: Some(Rating { score, vote_count }),
            ..Default::default()
        }
    }

    #[test]
    fn provider_rating_is_the_unweighted_score() {
        let ratings = tmdb_ratings(8.25, Some(22));
        assert_eq!(ratings.provider_rating(), Some(8.25));
        // The weighted score is what pulled this episode to ~6.6.
        assert!(
            ratings
                .audience_rating()
                .unwrap()
                < 7.0
        );
        assert_eq!(tmdb_ratings(7.0, None).provider_rating(), Some(7.0));
    }

    #[test]
    fn the_remuxdb_average_is_the_audience_rating() {
        let mut ratings = tmdb_ratings(8.1, Some(822));
        assert!(
            (ratings
                .audience_rating()
                .unwrap()
                - 7.49)
                .abs()
                < 0.01
        );
        ratings.remuxdb = Some(RemuxDbRatings {
            score_average: Some(8.3),
            ..Default::default()
        });
        assert_eq!(ratings.audience_rating(), Some(8.3));
        ratings
            .remuxdb
            .as_mut()
            .unwrap()
            .score_average = Some(f64::NAN);
        assert!(
            ratings
                .audience_rating()
                .unwrap()
                < 8.0
        );
    }

    #[test]
    fn provider_rating_ignores_an_unrated_item() {
        assert_eq!(tmdb_ratings(0.0, Some(0)).provider_rating(), None);
        assert_eq!(ExternalRatings::default().provider_rating(), None);
    }

    #[test]
    fn stremio_stream_conversion_preserves_cache_status() {
        for (service, expected) in [
            (
                serde_json::json!({"id": "torbox", "cached": true}),
                Some(true),
            ),
            (
                serde_json::json!({"id": "torbox", "cached": false}),
                Some(false),
            ),
            (serde_json::json!({"id": "torbox"}), None),
        ] {
            let source: sdks::stremio::Stream =
                serde_json::from_value(serde_json::json!({
                    "url": "https://example.com/movie.mp4",
                    "streamData": {"service": service}
                }))
                .unwrap();
            let media = Media::from(source);
            assert_eq!(
                media
                    .stream_info
                    .unwrap()
                    .service_cached,
                expected
            );
        }

        for (cached, expected) in [(true, Some(true)), (false, Some(false))] {
            let source: sdks::stremio::Stream =
                serde_json::from_value(serde_json::json!({
                    "url": "https://example.com/movie.mp4",
                    "behaviorHints": {"cached": cached}
                }))
                .unwrap();
            let media = Media::from(source);
            assert_eq!(
                media
                    .stream_info
                    .unwrap()
                    .service_cached,
                expected
            );
        }
    }

    #[test]
    fn movie_and_series_accept_known_external_ids() {
        for kind in [MediaKind::Movie, MediaKind::Series] {
            for external_ids in [
                ExternalIds {
                    imdb: NonEmptyString::try_new("tt446001".to_string()).ok(),
                    ..Default::default()
                },
                ExternalIds {
                    tmdb: Some(446001),
                    ..Default::default()
                },
                ExternalIds {
                    tvdb: Some(446001),
                    ..Default::default()
                },
                ExternalIds {
                    kitsu: Some(446001),
                    ..Default::default()
                },
                ExternalIds {
                    custom_stremio_id: Some("custom:446001".into()),
                    ..Default::default()
                },
            ] {
                let media = Media {
                    kind: kind.clone(),
                    external_ids,
                    ..Default::default()
                };
                assert!(
                    media
                        .validate()
                        .is_ok(),
                    "{:?}",
                    media.external_ids
                );
            }
            for external_ids in [
                ExternalIds::default(),
                ExternalIds {
                    youtube_id: Some("unrelated".into()),
                    ..Default::default()
                },
            ] {
                assert!(
                    Media {
                        kind: kind.clone(),
                        external_ids,
                        ..Default::default()
                    }
                    .validate()
                    .is_err()
                );
            }
        }
    }

    use crate::db::MediaIdRaw;

    /// `stremio_meta_episode` is the per-episode fast path used by meta refresh;
    /// it must produce exactly what the whole-season builder produces for the
    /// same video, otherwise refreshing an episode would rewrite it differently
    /// than the tree import created it.
    #[test]
    fn stremio_meta_episode_matches_season_builder() {
        let series_id = Uuid::from_u128(1);
        let season_id = Uuid::from_u128(2);
        let ext = ExternalIds {
            imdb: Some(NonEmptyString::try_new("tt1234567".to_string()).unwrap()),
            ..Default::default()
        };
        let videos_json: Vec<_> = (1..=5)
            .map(|e| (1, e))
            .chain((1..=3).map(|e| (2, e)))
            .map(|(s, e)| {
                serde_json::json!({
                    "id": format!("tt1234567:{s}:{e}"),
                    "title": format!("Episode {e}"),
                    "season": s,
                    "episode": e,
                    "thumbnail": "https://example.invalid/thumb.jpg",
                    "overview": "overview",
                })
            })
            .collect();
        let meta: sdks::stremio::Meta = serde_json::from_value(serde_json::json!({
            "id": "tt1234567",
            "type": "series",
            "name": "Test Series",
            "imdb_id": "tt1234567",
            "videos": videos_json,
        }))
        .expect("fixture meta deserializes");
        let videos = meta
            .videos
            .clone()
            .expect("videos present");

        let whole_season =
            stremio_meta_season_episodes(&meta, series_id, season_id, 1, &ext).unwrap();
        assert_eq!(whole_season.len(), 5, "season 1 should yield 5 episodes");

        for expected in &whole_season {
            let video = videos
                .iter()
                .find(|v| v.episode == expected.idx && v.season == Some(1))
                .expect("fixture video exists");
            let single =
                stremio_meta_episode(video, series_id, season_id, 1, &ext).unwrap();
            assert_eq!(single.id, expected.id);
            assert_eq!(single.idx, expected.idx);
            assert_eq!(single.parent_idx, expected.parent_idx);
            assert_eq!(single.parent_id, expected.parent_id);
            assert_eq!(single.grandparent_id, expected.grandparent_id);
            assert_eq!(single.title, expected.title);
            assert_eq!(
                single
                    .external_ids
                    .custom_stremio_id,
                expected
                    .external_ids
                    .custom_stremio_id
            );
        }
    }

    /// Regression test for #235: episode/season UUIDs must be anchored to the
    /// series' canonical external-ID string (imdb ▸ custom ▸ tmdb ▸ …), not to
    /// the series' own UUID. After a purge + repopulate the series can be
    /// re-derived with a different UUID, which previously cascaded into every
    /// season/episode id and orphaned their user_media_state rows.
    #[test]
    fn episode_ids_survive_series_uuid_change() {
        let ext = ExternalIds {
            imdb: Some(NonEmptyString::try_new("tt1234567".to_string()).unwrap()),
            ..Default::default()
        };
        let series_key = Media::series_canonical_key_ext(&ext).unwrap();
        let season_id = crate::common::stable_media_uuid(
            &MediaKind::Season,
            &format!("{series_key}:2"),
        );
        let video: sdks::stremio::Episode = serde_json::from_value(serde_json::json!({
            "id": "tt1234567:2:3",
            "title": "Episode 3",
            "season": 2,
            "episode": 3,
        }))
        .expect("fixture video");
        let expected = crate::common::stable_media_uuid(
            &MediaKind::Episode,
            &format!("tt1234567:2:3"),
        );
        // Same series content imported under two different series UUIDs
        // (e.g. pre/post purge with different enrichment outcomes).
        for series_id in [Uuid::from_u128(11), Uuid::from_u128(22)] {
            let ep =
                stremio_meta_episode(&video, series_id, season_id, 2, &ext).unwrap();
            assert_eq!(
                ep.id, expected,
                "episode id must not depend on the series UUID"
            );
        }
    }

    /// Cinemeta sends `tvdb_id` on every video and it is the only id an
    /// episode row carries that names it to anyone outside remux. The wire
    /// name is snake_case against the struct's `rename_all`, so this covers
    /// the deserialise as much as the mapping.
    #[test]
    fn an_episode_keeps_the_tvdb_id_cinemeta_sent() {
        let ext = ExternalIds {
            imdb: Some(NonEmptyString::try_new("tt0045373".to_string()).unwrap()),
            ..Default::default()
        };
        let series_key = Media::series_canonical_key_ext(&ext).unwrap();
        let season_id = crate::common::stable_media_uuid(
            &MediaKind::Season,
            &format!("{series_key}:0"),
        );
        let video: sdks::stremio::Episode = serde_json::from_value(serde_json::json!({
            "id": "tt0045373:0:1",
            "name": "Bob Hope Special - April 9 1950",
            "season": 0,
            "number": 1,
            "episode": 1,
            "tvdb_id": 5711666,
        }))
        .expect("fixture video");

        assert_eq!(
            video.tvdb_id,
            Some(5711666),
            "the wire name is tvdb_id, not tvdbId"
        );

        let ep = stremio_meta_episode(&video, Uuid::from_u128(1), season_id, 0, &ext)
            .unwrap();
        assert_eq!(
            ep.external_ids
                .tvdb,
            Some(5711666)
        );
        assert_eq!(
            ep.external_ids
                .custom_stremio_id
                .as_deref(),
            Some("tt0045373:0:1"),
            "the stremio id is still what the row is keyed on"
        );
    }

    /// Cinemeta serves some series (Smosh Mouth, tt28761786) as a bare IMDb
    /// listing: every video has `number` but no `episode`. Those can't be
    /// stored as episodes, and must not reach `upsert` where each one failed
    /// validation and logged an error on every refresh.
    #[test]
    fn videos_without_an_episode_number_are_not_turned_into_episodes() {
        let meta: sdks::stremio::Meta = serde_json::from_value(serde_json::json!({
            "id": "tt28761786",
            "imdb_id": "tt28761786",
            "type": "series",
            "name": "Smosh Mouth",
            "videos": [
                { "id": "tt28761786:1:0", "season": 1, "number": 0,
                  "name": "SmoshCast is BACK" },
                { "id": "tt28761786:1:1", "season": 1, "number": 1 },
                { "id": "tt28761786:1:2", "season": 1, "number": 2, "episode": 2 },
            ],
        }))
        .expect("fixture meta");
        let ext = ExternalIds {
            imdb: NonEmptyString::try_new("tt28761786".to_string()).ok(),
            ..Default::default()
        };

        let episodes = stremio_meta_season_episodes(
            &meta,
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            1,
            &ext,
        )
        .expect("converts");
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].idx, Some(2));
        assert!(
            episodes
                .iter()
                .all(|e| e
                    .validate()
                    .is_ok())
        );

        let medias = stremio_meta_to_medias(meta).expect("converts");
        let episodes: Vec<&Media> = medias
            .iter()
            .filter(|m| m.kind == MediaKind::Episode)
            .collect();
        assert_eq!(episodes.len(), 1);
        assert!(
            episodes
                .iter()
                .all(|e| e
                    .validate()
                    .is_ok())
        );
    }

    /// `stremio_meta_to_medias` builds episodes by its own route rather than
    /// through `stremio_meta_episode`, so the id has to survive that path too.
    #[test]
    fn a_whole_series_import_keeps_its_episode_tvdb_ids() {
        let meta: sdks::stremio::Meta = serde_json::from_value(serde_json::json!({
            "id": "tt0045373",
            "imdb_id": "tt0045373",
            "type": "series",
            "name": "The Bob Hope Show",
            "videos": [
                { "id": "tt0045373:0:1", "season": 0, "episode": 1,
                  "number": 1, "tvdb_id": 5711666 },
                { "id": "tt0045373:0:2", "season": 0, "episode": 2,
                  "number": 2 },
            ],
        }))
        .expect("fixture meta");

        let medias = stremio_meta_to_medias(meta).expect("converts");
        let episodes: Vec<&Media> = medias
            .iter()
            .filter(|m| m.kind == MediaKind::Episode)
            .collect();
        assert_eq!(episodes.len(), 2);

        let first = episodes
            .iter()
            .find(|m| m.idx == Some(1))
            .expect("episode 1");
        assert_eq!(
            first
                .external_ids
                .tvdb,
            Some(5711666),
            "the id was dropped on the whole-series path"
        );
        assert_eq!(
            episodes
                .iter()
                .find(|m| m.idx == Some(2))
                .expect("episode 2")
                .external_ids
                .tvdb,
            None
        );
    }

    /// A video without one must not invent it.
    #[test]
    fn an_episode_with_no_tvdb_id_carries_none() {
        let ext = ExternalIds {
            imdb: Some(NonEmptyString::try_new("tt1234567".to_string()).unwrap()),
            ..Default::default()
        };
        let video: sdks::stremio::Episode = serde_json::from_value(serde_json::json!({
            "id": "tt1234567:2:3",
            "season": 2,
            "episode": 3,
        }))
        .expect("fixture video");

        let ep = stremio_meta_episode(
            &video,
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            2,
            &ext,
        )
        .unwrap();
        assert_eq!(
            ep.external_ids
                .tvdb,
            None
        );
    }

    #[test]
    fn custom_stremio_type_extracts_non_standard_type() {
        assert_eq!(
            custom_stremio_type(&sdks::stremio::MediaType::Other("anime".to_string())),
            Some("anime".to_string())
        );
        assert_eq!(custom_stremio_type(&sdks::stremio::MediaType::Series), None);
        assert_eq!(
            custom_stremio_type(&sdks::stremio::MediaType::Other(
                "episode".to_string()
            )),
            None
        );
    }

    fn track(
        artist_name: Option<&str>,
        album_title: Option<&str>,
        description: Option<&str>,
    ) -> Media {
        Media {
            title: "Hello".to_string(),
            description: description.and_then(|d| NonEmptyString::try_new(d).ok()),
            external_ids: ExternalIds {
                artist_name: artist_name.map(String::from),
                album_title: album_title.map(String::from),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn artist_name_prefers_grandparent_row() {
        let mut media = track(Some("Stale"), None, None);
        media.grandparent = Some(Media::stub(Uuid::new_v4(), "Adele"));
        assert_eq!(media.artist_name(), Some("Adele"));
    }

    #[test]
    fn artist_name_falls_back_to_flat_for_playlist_imports() {
        let media = track(Some("Adele"), None, None);
        assert_eq!(media.artist_name(), Some("Adele"));
    }

    #[test]
    fn artist_name_falls_back_to_description_prefix() {
        let media = track(None, None, Some("by Adele"));
        assert_eq!(media.artist_name(), Some("Adele"));
    }

    #[test]
    fn artist_name_prefers_flat_over_description() {
        let media = track(Some("Adele"), None, Some("by Someone Else"));
        assert_eq!(media.artist_name(), Some("Adele"));
    }

    #[test]
    fn artist_name_ignores_empty_names() {
        let media = track(Some(""), None, Some("by "));
        assert_eq!(media.artist_name(), None);
    }

    #[test]
    fn artist_name_from_external_parent_title() {
        let media = track(Some("Stale"), None, None);
        assert_eq!(media.artist_name_from(Some("Adele")), Some("Adele"));
        assert_eq!(media.artist_name_from(None), Some("Stale"));
    }

    #[test]
    fn album_name_prefers_parent_row() {
        let mut media = track(None, Some("Stale"), None);
        media.parent = Some(Media::stub(Uuid::new_v4(), "21"));
        assert_eq!(media.album_name(), Some("21"));
    }

    #[test]
    fn album_name_falls_back_to_flat_for_playlist_imports() {
        let media = track(None, Some("21"), None);
        assert_eq!(media.album_name(), Some("21"));
    }

    #[test]
    fn album_name_ignores_empty_titles() {
        let media = track(None, Some(""), None);
        assert_eq!(media.album_name(), None);
    }

    #[test]
    fn full_title_uses_flat_artist_for_playlist_tracks() {
        let mut media = track(Some("Adele"), None, None);
        media.kind = MediaKind::Track;
        assert_eq!(media.full_title(), "Adele - Hello");
    }

    #[test]
    fn track_search_query_uses_artist_and_title() {
        let media = track(Some("Adele"), None, None);
        assert_eq!(media.track_search_query(), "Adele Hello");
    }

    #[test]
    fn track_search_query_prefers_grandparent_row() {
        let mut media = track(Some("Stale"), None, None);
        media.grandparent = Some(Media::stub(Uuid::new_v4(), "Adele"));
        assert_eq!(media.track_search_query(), "Adele Hello");
    }

    #[test]
    fn track_search_query_title_only_without_artist() {
        let media = track(None, None, None);
        assert_eq!(media.track_search_query(), "Hello");
    }

    #[test]
    fn track_search_query_from_external_artist_title() {
        let media = track(Some("Stale"), None, None);
        assert_eq!(media.track_search_query_from(Some("Adele")), "Adele Hello");
        assert_eq!(media.track_search_query_from(None), "Stale Hello");
    }

    #[test]
    fn deezer_search_query_pins_artist_and_kind() {
        let media = track(Some("Adele"), None, None);
        assert_eq!(
            media.deezer_search_query("track"),
            "artist:\"Adele\" track:\"Hello\""
        );
    }

    #[test]
    fn deezer_search_query_strips_quotes() {
        let media = track(Some("The \"Artist\""), None, None);
        assert_eq!(
            media.deezer_search_query("album"),
            "artist:\"The Artist\" album:\"Hello\""
        );
    }

    #[test]
    fn deezer_search_query_title_only_without_artist() {
        let media = track(None, None, None);
        assert_eq!(media.deezer_search_query("track"), "Hello");
    }

    #[test]
    fn stremio_media_type_prefers_custom_type_over_kind() {
        let anime_ids = ExternalIds {
            custom_stremio_type: Some("anime".to_string()),
            ..Default::default()
        };
        assert_eq!(
            anime_ids.stremio_media_type(&MediaKind::Series),
            sdks::stremio::MediaType::Other("anime".to_string())
        );

        let standard_ids = ExternalIds::default();
        assert_eq!(
            standard_ids.stremio_media_type(&MediaKind::Series),
            sdks::stremio::MediaType::Series
        );
    }

    #[test]
    fn stremio_meta_to_medias_propagates_custom_type_to_episodes() {
        let json = r#"{
            "id": "fk:27",
            "type": "anime",
            "name": "Bleach Yabai",
            "videos": [
                {"id": "fk:27:1:1", "season": 1, "episode": 1, "title": "Ep 1"},
                {"id": "fk:27:1:2", "season": 1, "episode": 2, "title": "Ep 2"}
            ]
        }"#;
        let meta: sdks::stremio::Meta = serde_json::from_str(json).unwrap();
        let medias = stremio_meta_to_medias(meta).unwrap();

        let series = medias
            .iter()
            .find(|m| m.kind == MediaKind::Series)
            .expect("series media");
        assert_eq!(
            series
                .external_ids
                .custom_stremio_type,
            Some("anime".to_string())
        );

        let season = medias
            .iter()
            .find(|m| m.kind == MediaKind::Season)
            .expect("season media");
        assert_eq!(
            season
                .external_ids
                .custom_stremio_type,
            Some("anime".to_string())
        );

        let episode = medias
            .iter()
            .find(|m| m.kind == MediaKind::Episode)
            .expect("episode media");
        assert_eq!(
            episode
                .external_ids
                .custom_stremio_type,
            Some("anime".to_string())
        );
    }

    #[test]
    fn stremio_tv_channel_id_is_stable_across_catalog_refreshes() {
        let json = r#"{
            "id": "nuvio_sport_spk_admin-rally-tv",
            "type": "tv",
            "name": "Rally TV"
        }"#;
        let first: Media = serde_json::from_str::<sdks::stremio::Meta>(json)
            .unwrap()
            .try_into()
            .unwrap();
        let second: Media = serde_json::from_str::<sdks::stremio::Meta>(json)
            .unwrap()
            .try_into()
            .unwrap();

        assert_eq!(first.kind, MediaKind::TvChannel);
        assert_eq!(first.id, second.id);
        assert_eq!(
            first.id,
            crate::common::stable_media_uuid(
                &MediaKind::TvChannel,
                "nuvio_sport_spk_admin-rally-tv"
            )
        );
    }

    #[test]
    fn non_standard_live_types_map_to_tv_channels() {
        for t in ["sport", "Sports", "events", "live", "event"] {
            let media_type: sdks::stremio::MediaType =
                serde_json::from_value(serde_json::Value::String(t.into())).unwrap();
            assert_eq!(
                MediaKind::try_from(media_type.clone()).ok(),
                Some(MediaKind::TvChannel),
                "{t}"
            );
            assert_eq!(
                crate::addons::recognized_manifest_media_kind(media_type)
                    .map(|k| k.to_string()),
                Some(MediaKind::TvChannel.to_string()),
                "manifest {t}"
            );
        }
    }

    #[test]
    fn stremio_live_listing_program_kind_comes_from_type_or_genres() {
        let kind = |json: &str| -> Option<ProgramKind> {
            let meta: sdks::stremio::Meta = serde_json::from_str(json).unwrap();
            Media::try_from(meta)
                .unwrap()
                .program_kind
        };
        assert_eq!(
            kind(r#"{"id":"a","type":"sport","name":"A"}"#),
            Some(ProgramKind::Sports)
        );
        assert_eq!(
            kind(r#"{"id":"b","type":"tv","name":"B","genres":["Ukraine","News"]}"#),
            Some(ProgramKind::News)
        );
        assert_eq!(kind(r#"{"id":"c","type":"tv","name":"C"}"#), None);
    }

    #[test]
    fn dated_stremio_tv_listing_creates_a_channel_and_program() {
        let meta: sdks::stremio::Meta = serde_json::from_str(
            r#"{
                "id": "nuvio_sport_spk_arsenal-vs-chelsea",
                "type": "tv",
                "name": "Arsenal vs Chelsea",
                "released": "2026-09-14T16:00:00.000Z",
                "runtime": "90 min"
            }"#,
        )
        .unwrap();

        let items = stremio_meta_to_medias(meta).unwrap();
        assert_eq!(items.len(), 2);
        let channel = items
            .iter()
            .find(|item| item.kind == MediaKind::TvChannel)
            .unwrap();
        let program = items
            .iter()
            .find(|item| item.kind == MediaKind::TvProgram)
            .unwrap();

        assert_eq!(program.parent_id, Some(channel.id));
        assert_eq!(
            program.live_end,
            Some(
                program
                    .live_start
                    .unwrap()
                    + chrono::Duration::minutes(90)
            )
        );
    }

    #[test]
    fn live_stremio_listing_without_a_date_is_on_air_for_four_hours() {
        let meta: sdks::stremio::Meta = serde_json::from_str(
            r#"{
                "id": "leaf:au-fox-sports-506-hd",
                "type": "sport",
                "name": "AU : FOX SPORTS 506 HD",
                "releaseInfo": "LIVE"
            }"#,
        )
        .unwrap();

        let before = chrono::Utc::now().naive_utc();
        let items = stremio_meta_to_medias(meta).unwrap();
        let after = chrono::Utc::now().naive_utc();
        let channel = items
            .iter()
            .find(|item| item.kind == MediaKind::TvChannel)
            .unwrap();
        let program = items
            .iter()
            .find(|item| item.kind == MediaKind::TvProgram)
            .unwrap();

        assert_eq!(program.parent_id, Some(channel.id));
        let start = program
            .live_start
            .unwrap();
        assert!(before <= start && start <= after);
        assert_eq!(program.live_end, Some(start + chrono::Duration::hours(4)));
    }

    #[test]
    fn stremio_listing_with_a_start_time_in_release_info_is_scheduled() {
        let meta: sdks::stremio::Meta = serde_json::from_str(
            r#"{
                "id": "streamed:football-everton-liverpool-20786",
                "type": "sport",
                "name": "Everton vs Liverpool",
                "releaseInfo": "29 Nov 2026 · 17:30 UTC"
            }"#,
        )
        .unwrap();

        let items = stremio_meta_to_medias(meta).unwrap();
        let program = items
            .iter()
            .find(|item| item.kind == MediaKind::TvProgram)
            .unwrap();
        let start = chrono::NaiveDate::from_ymd_opt(2026, 11, 29)
            .unwrap()
            .and_hms_opt(17, 30, 0)
            .unwrap();
        assert_eq!(program.live_start, Some(start));
        assert_eq!(program.live_end, Some(start + chrono::Duration::hours(4)));
    }

    #[test]
    fn undated_stremio_listing_that_is_not_live_has_no_program() {
        let meta: sdks::stremio::Meta = serde_json::from_str(
            r#"{
                "id": "leaf:some-channel",
                "type": "sport",
                "name": "Some Channel",
                "releaseInfo": "Coming soon"
            }"#,
        )
        .unwrap();

        let items = stremio_meta_to_medias(meta).unwrap();
        assert!(
            items
                .iter()
                .all(|item| item.kind != MediaKind::TvProgram)
        );
    }

    #[test]
    fn stremio_meta_to_medias_captures_episode_video_id() {
        let json = r#"{
            "id": "fk:27",
            "type": "anime",
            "name": "Bleach Yabai",
            "videos": [
                {"id": "fk:27:1:1", "season": 1, "episode": 1, "title": "Ep 1"}
            ]
        }"#;
        let meta: sdks::stremio::Meta = serde_json::from_str(json).unwrap();
        let medias = stremio_meta_to_medias(meta).unwrap();

        let episode = medias
            .iter()
            .find(|m| m.kind == MediaKind::Episode)
            .expect("episode media");
        assert_eq!(
            episode
                .external_ids
                .custom_stremio_id,
            Some("fk:27:1:1".to_string())
        );
    }

    #[test]
    fn custom_id_meta_with_no_dates_stamps_digital_released_at_now() {
        let json = r#"{
            "id": "fk:27",
            "type": "anime",
            "name": "Bleach Yabai"
        }"#;
        let meta: sdks::stremio::Meta = serde_json::from_str(json).unwrap();
        let before = chrono::Utc::now().naive_utc();
        let media: Media = meta
            .try_into()
            .unwrap();
        let after = chrono::Utc::now().naive_utc();

        let stamped = media
            .digital_released_at
            .expect(
                "no-IMDB item with no dates must get a stamped digital_released_at",
            );
        assert!(
            stamped >= before && stamped <= after,
            "expected digital_released_at to be stamped to now; got {:?} (window {:?}..{:?})",
            stamped,
            before,
            after
        );
    }

    #[test]
    fn imdb_meta_with_no_dates_leaves_digital_released_at_unset() {
        let json = r#"{
            "id": "tt9990010",
            "type": "movie",
            "name": "Some Movie"
        }"#;
        let meta: sdks::stremio::Meta = serde_json::from_str(json).unwrap();
        let media: Media = meta
            .try_into()
            .unwrap();

        assert_eq!(
            media.digital_released_at, None,
            "items with a resolvable IMDB ID must not get a stamped date — \
             their date can still be resolved externally (e.g. via TMDB)"
        );
    }

    #[test]
    fn candidate_ids_movie_all_id_types() {
        let ext = ExternalIds {
            imdb: NonEmptyString::try_new("tt1234567".to_string()).ok(),
            custom_stremio_id: Some("custom:abc".into()),
            tmdb: Some(999),
            tvdb: Some(777),
            kitsu: Some(555),
            ..Default::default()
        };
        let ids = ext.candidate_ids(&MediaKind::Movie, None, None, None);
        assert_eq!(
            ids,
            vec![
                "tt1234567",
                "custom:abc",
                "tmdb:999",
                "tvdb:777",
                "kitsu:555"
            ]
        );
    }

    #[test]
    fn candidate_ids_movie_imdb_only() {
        let ext = ExternalIds {
            imdb: NonEmptyString::try_new("tt9999999".to_string()).ok(),
            ..Default::default()
        };
        let ids = ext.candidate_ids(&MediaKind::Movie, None, None, None);
        assert_eq!(ids, vec!["tt9999999"]);
    }

    #[test]
    fn candidate_ids_season_with_grandparent() {
        let gp = ExternalIds {
            imdb: NonEmptyString::try_new("tt1844624".to_string()).ok(),
            tmdb: Some(123),
            ..Default::default()
        };
        let ext = ExternalIds::default();
        let ids = ext.candidate_ids(&MediaKind::Season, Some(2), None, Some(&gp));
        assert_eq!(ids, vec!["tt1844624:2", "tmdb:123:2"]);
    }

    #[test]
    fn candidate_ids_season_no_grandparent_returns_empty() {
        let ext = ExternalIds::default();
        let ids = ext.candidate_ids(&MediaKind::Season, Some(1), None, None);
        assert!(ids.is_empty());
    }

    #[test]
    fn candidate_ids_season_no_index_returns_empty() {
        let gp = ExternalIds {
            imdb: NonEmptyString::try_new("tt1844624".to_string()).ok(),
            ..Default::default()
        };
        let ext = ExternalIds::default();
        let ids = ext.candidate_ids(&MediaKind::Season, None, None, Some(&gp));
        assert!(ids.is_empty());
    }

    #[test]
    fn candidate_ids_episode_custom_stremio_id_comes_first() {
        let gp = ExternalIds {
            imdb: NonEmptyString::try_new("tt1844624".to_string()).ok(),
            ..Default::default()
        };
        let ext = ExternalIds {
            custom_stremio_id: Some("yt:xyz123".into()),
            ..Default::default()
        };
        let ids = ext.candidate_ids(&MediaKind::Episode, Some(1), Some(3), Some(&gp));
        assert_eq!(ids[0], "yt:xyz123");
        assert_eq!(ids[1], "tt1844624:1:3");
    }

    /// Jujutsu Kaisen's S3E1 is TMDB's S1E48: only the TMDB id names it so.
    #[test]
    fn candidate_ids_episode_names_the_tmdb_id_by_tmdbs_numbers() {
        let gp = ExternalIds {
            imdb: NonEmptyString::try_new("tt12343534".to_string()).ok(),
            tmdb: Some(95479),
            tvdb: Some(377543),
            ..Default::default()
        };
        let ext = ExternalIds {
            tmdb_season: Some(1),
            tmdb_episode: Some(48),
            ..Default::default()
        };
        let ids = ext.candidate_ids(&MediaKind::Episode, Some(3), Some(1), Some(&gp));
        assert_eq!(
            ids,
            vec!["tt12343534:3:1", "tmdb:95479:1:48", "tvdb:377543:3:1"]
        );
        let ids = ExternalIds::default().candidate_ids(
            &MediaKind::Episode,
            Some(3),
            Some(1),
            Some(&gp),
        );
        assert_eq!(ids[1], "tmdb:95479:3:1");
    }

    #[test]
    fn candidate_ids_episode_no_grandparent_returns_empty() {
        let ext = ExternalIds::default();
        let ids = ext.candidate_ids(&MediaKind::Episode, Some(1), Some(1), None);
        assert!(ids.is_empty());
    }

    #[test]
    fn from_path_tmdb_in_directory() {
        let ids = ExternalIds::from_path(
            "Movies/The Matrix (1999) [tmdbid-603]/The Matrix.mkv",
        );
        assert_eq!(ids.tmdb, Some(603));
        assert!(
            ids.imdb
                .is_none()
        );
        assert!(
            ids.tvdb
                .is_none()
        );
    }

    #[test]
    fn from_path_tvdb_in_directory() {
        let ids = ExternalIds::from_path(
            "TV/Breaking Bad [tvdbid-81189]/Season 1/S01E01.mkv",
        );
        assert_eq!(ids.tvdb, Some(81189));
        assert!(
            ids.tmdb
                .is_none()
        );
    }

    #[test]
    fn from_path_imdb_in_filename() {
        let ids = ExternalIds::from_path("[imdbid-tt0133093] The Matrix 1999.mkv");
        assert_eq!(
            ids.imdb
                .as_ref()
                .map(|s| s.as_str()),
            Some("tt0133093")
        );
    }

    #[test]
    fn from_path_short_form_tmdb() {
        let ids = ExternalIds::from_path("[tmdb-603]/movie.mkv");
        assert_eq!(ids.tmdb, Some(603));
    }

    #[test]
    fn from_path_case_insensitive() {
        let ids = ExternalIds::from_path("[TMDBID-603]/movie.mkv");
        assert_eq!(ids.tmdb, Some(603));
    }

    #[test]
    fn from_path_multiple_ids() {
        let ids = ExternalIds::from_path("Show [tmdbid-603] [tvdbid-81189]/S01E01.mkv");
        assert_eq!(ids.tmdb, Some(603));
        assert_eq!(ids.tvdb, Some(81189));
    }

    #[test]
    fn from_path_invalid_numeric_id_is_empty() {
        let ids = ExternalIds::from_path("[tmdbid-notanumber]/movie.mkv");
        assert!(ids.is_empty());
    }

    #[test]
    fn from_path_no_brackets_is_empty() {
        let ids = ExternalIds::from_path("The.Matrix.1999.mkv");
        assert!(ids.is_empty());
    }

    #[test]
    fn from_path_first_match_wins_per_field() {
        // directory has [tmdbid-603], filename repeats with a different id — first wins
        let ids = ExternalIds::from_path("[tmdbid-603]/[tmdbid-999].mkv");
        assert_eq!(ids.tmdb, Some(603));
    }

    #[test]
    fn from_path_tvdb_black_summoner() {
        let ids = ExternalIds::from_path(
            "Black Summoner (2022) [tvdbid-416588]/Season 01/Black.Summoner.S01E01.mkv",
        );
        assert_eq!(ids.tvdb, Some(416588));
        assert!(
            ids.imdb
                .is_none()
        );
        assert!(
            ids.tmdb
                .is_none()
        );
    }

    #[test]
    fn from_path_tvdb_bleach() {
        let ids = ExternalIds::from_path(
            "Bleach (2004) [tvdbid-74796]/Season 01/Bleach.S01E01.mkv",
        );
        assert_eq!(ids.tvdb, Some(74796));
        assert!(
            ids.imdb
                .is_none()
        );
        assert!(
            ids.tmdb
                .is_none()
        );
    }

    #[test]
    fn from_path_tvdb_blood_c() {
        let ids = ExternalIds::from_path(
            "Blood-C (2011) [tvdbid-249864]/Season 01/Blood-C.S01E01.mkv",
        );
        assert_eq!(ids.tvdb, Some(249864));
        assert!(
            ids.imdb
                .is_none()
        );
        assert!(
            ids.tmdb
                .is_none()
        );
    }

    /// Verifies push_release_date_filter hides movies with a recent theatrical date
    /// but no digital release date, while still showing movies with an old theatrical
    /// date (>1 year) or an explicit digital release date.
    #[tokio::test]
    async fn release_date_filter_hides_recent_theatrical_only_movies() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let now = chrono::Utc::now().naive_utc();

        let make_movie_ids = |imdb: &str| {
            let ext = ExternalIds {
                imdb: Some(NonEmptyString::try_new(imdb.to_string()).unwrap()),
                ..Default::default()
            };
            let id = uuid::Uuid::from(&MediaIdRaw {
                kind: MediaKind::Movie,
                external_ids: ext.clone(),
                season: None,
                episode: None,
            });
            (id, ext)
        };

        let (id_recent, ext_recent) = make_movie_ids("tt9990001");
        let (id_old, ext_old) = make_movie_ids("tt9990002");
        let (id_digital, ext_digital) = make_movie_ids("tt9990003");

        // Theatrical only, released 2 months ago — no digital date → must be hidden.
        let mut recent_theatrical = Media {
            id: id_recent,
            title: "Recent Theatrical Only".to_string(),
            kind: MediaKind::Movie,
            external_ids: ext_recent,
            released_at: Some(now - chrono::Duration::days(60)),
            digital_released_at: None,
            ..Default::default()
        };
        recent_theatrical
            .save(db)
            .await
            .unwrap();

        // Theatrical only, released 2 years ago — no digital date → old enough, must be shown.
        let mut old_theatrical = Media {
            id: id_old,
            title: "Old Theatrical Only".to_string(),
            kind: MediaKind::Movie,
            external_ids: ext_old,
            released_at: Some(now - chrono::Duration::days(730)),
            digital_released_at: None,
            ..Default::default()
        };
        old_theatrical
            .save(db)
            .await
            .unwrap();

        // Has explicit digital release date yesterday → must be shown.
        let mut has_digital = Media {
            id: id_digital,
            title: "Has Digital Release".to_string(),
            kind: MediaKind::Movie,
            external_ids: ext_digital,
            released_at: None,
            digital_released_at: Some(now - chrono::Duration::days(1)),
            ..Default::default()
        };
        has_digital
            .save(db)
            .await
            .unwrap();

        let result = Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![MediaKind::Movie]),
                digital_released_before: Some(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let titles: Vec<&str> = result
            .records
            .iter()
            .map(|m| {
                m.title
                    .as_str()
            })
            .collect();

        assert!(
            !titles.contains(&"Recent Theatrical Only"),
            "recent theatrical-only movie must be hidden; got: {:?}",
            titles
        );
        assert!(
            titles.contains(&"Old Theatrical Only"),
            "old theatrical-only movie must be shown; got: {:?}",
            titles
        );
        assert!(
            titles.contains(&"Has Digital Release"),
            "movie with digital release date must be shown; got: {:?}",
            titles
        );
    }

    /// A query mixing Movie with Person and BoxSet must keep them: they have no
    /// release date, so the release-date filter would otherwise drop them.
    #[tokio::test]
    async fn release_date_filter_keeps_undated_kinds_in_mixed_kind_query() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let now = chrono::Utc::now().naive_utc();

        let ext_m = ExternalIds {
            imdb: Some(NonEmptyString::try_new("tt9990101".to_string()).unwrap()),
            ..Default::default()
        };
        let mut movie = Media {
            id: uuid::Uuid::from(&MediaIdRaw {
                kind: MediaKind::Movie,
                external_ids: ext_m.clone(),
                season: None,
                episode: None,
            }),
            title: "Old Movie".to_string(),
            kind: MediaKind::Movie,
            external_ids: ext_m,
            released_at: Some(now - chrono::Duration::days(730)),
            ..Default::default()
        };
        movie
            .save(db)
            .await
            .unwrap();

        let ext_p = ExternalIds {
            tmdb: Some(990101),
            ..Default::default()
        };
        let mut person = Media {
            id: uuid::Uuid::from(&MediaIdRaw {
                kind: MediaKind::Person,
                external_ids: ext_p.clone(),
                season: None,
                episode: None,
            }),
            title: "Some Person".to_string(),
            kind: MediaKind::Person,
            external_ids: ext_p,
            ..Default::default()
        };
        person
            .save(db)
            .await
            .unwrap();

        let ext_c = ExternalIds {
            tmdb: Some(990102),
            ..Default::default()
        };
        let mut boxset = Media {
            id: uuid::Uuid::from(&MediaIdRaw {
                kind: MediaKind::Collection,
                external_ids: ext_c.clone(),
                season: None,
                episode: None,
            }),
            title: "Some BoxSet".to_string(),
            kind: MediaKind::Collection,
            external_ids: ext_c,
            ..Default::default()
        };
        boxset
            .save(db)
            .await
            .unwrap();

        let result = Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![
                    MediaKind::Movie,
                    MediaKind::Person,
                    MediaKind::Collection,
                ]),
                digital_released_before: Some(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let titles: Vec<&str> = result
            .records
            .iter()
            .map(|m| {
                m.title
                    .as_str()
            })
            .collect();
        assert!(titles.contains(&"Old Movie"), "got: {titles:?}");
        assert!(
            titles.contains(&"Some Person"),
            "person dropped: {titles:?}"
        );
        assert!(
            titles.contains(&"Some BoxSet"),
            "undated boxset dropped: {titles:?}"
        );
    }

    /// Two existing rows can each hold a *disjoint* external id for the same
    /// real title (row A: imdb only, row B: tmdb only) — neither collides
    /// with the other's unique index alone. Once a refreshed item arrives
    /// carrying both ids and gets remapped onto row A (the ambiguous-match
    /// winner), `merge_conflicting_duplicate` must find row B, reparent its
    /// children onto row A, and delete it — rather than leaving both rows to
    /// collide identically on every future refresh.
    #[tokio::test]
    async fn merge_conflicting_duplicate_reconciles_disjoint_id_rows() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        let ext_a = ExternalIds {
            imdb: Some(NonEmptyString::try_new("tt9990101".to_string()).unwrap()),
            ..Default::default()
        };
        let id_a = Uuid::from(&MediaIdRaw {
            kind: MediaKind::Series,
            external_ids: ext_a.clone(),
            season: None,
            episode: None,
        });
        let ext_b = ExternalIds {
            tmdb: Some(9990101),
            ..Default::default()
        };
        let id_b = Uuid::from(&MediaIdRaw {
            kind: MediaKind::Series,
            external_ids: ext_b.clone(),
            season: None,
            episode: None,
        });

        let mut row_a = Media {
            id: id_a,
            title: "Row A".to_string(),
            kind: MediaKind::Series,
            external_ids: ext_a.clone(),
            ..Default::default()
        };
        row_a
            .save(db)
            .await
            .unwrap();
        let mut row_b = Media {
            id: id_b,
            title: "Row B".to_string(),
            kind: MediaKind::Series,
            external_ids: ext_b.clone(),
            ..Default::default()
        };
        row_b
            .save(db)
            .await
            .unwrap();

        // A season under row B, to verify it gets reparented onto the winner.
        let season_id = get_uuid();
        let mut season_b = Media {
            id: season_id,
            title: "Season 1".to_string(),
            kind: MediaKind::Season,
            parent_id: Some(id_b),
            grandparent_id: Some(id_b),
            idx: Some(1),
            ..Default::default()
        };
        season_b
            .save(db)
            .await
            .unwrap();

        // The refreshed item carries both ids and was already remapped onto
        // row A's id by the ambiguous-match winner-pick.
        let merged_ext = ExternalIds {
            imdb: ext_a.imdb,
            tmdb: ext_b.tmdb,
            ..Default::default()
        };
        let incoming = Media {
            id: id_a,
            title: "Row A".to_string(),
            kind: MediaKind::Series,
            external_ids: merged_ext,
            ..Default::default()
        };

        let merged = Media::merge_conflicting_duplicate(db, &incoming).await;
        assert!(
            merged,
            "expected the disjoint-id duplicate row to be found and merged"
        );

        assert!(
            Media::get_by_id(db, &id_b)
                .await
                .unwrap()
                .is_none(),
            "loser row should be deleted"
        );
        assert!(
            Media::get_by_id(db, &id_a)
                .await
                .unwrap()
                .is_some(),
            "winner row should remain"
        );

        let reparented = Media::get_by_id(db, &season_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            reparented.parent_id,
            Some(id_a),
            "season should be reparented onto the winner"
        );
        assert_eq!(
            reparented.grandparent_id,
            Some(id_a),
            "season's grandparent_id should be reparented onto the winner"
        );
    }

    /// Two rows of one series usually have the same people, seasons, users and
    /// collections. The merge keeps each once and loses nothing only the
    /// removed row had.
    #[tokio::test]
    async fn merging_a_duplicate_keeps_what_both_rows_have_once() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let add = async |kind: MediaKind, parent: Option<&Media>, idx: Option<i64>| {
            let mut media = Media {
                id: get_uuid(),
                title: "x".to_string(),
                parent_id: parent.map(|p| p.id),
                grandparent_id: parent.map(|p| {
                    p.parent_id
                        .unwrap_or(p.id)
                }),
                kind,
                idx,
                ..Default::default()
            };
            media
                .save(db)
                .await
                .unwrap();
            media
        };
        let series = async |external_ids: ExternalIds| {
            let mut media = Media {
                id: get_uuid(),
                title: "x".to_string(),
                kind: MediaKind::Series,
                external_ids,
                ..Default::default()
            };
            media
                .save(db)
                .await
                .unwrap();
            media
        };
        let kept = series(ExternalIds {
            imdb: Some(NonEmptyString::try_new("tt9990301".to_string()).unwrap()),
            ..Default::default()
        })
        .await;
        let dupe = series(ExternalIds {
            tmdb: Some(9990301),
            ..Default::default()
        })
        .await;
        let kept_s1 = add(MediaKind::Season, Some(&kept), Some(1)).await;
        let kept_e1 = add(MediaKind::Episode, Some(&kept_s1), Some(1)).await;
        let dupe_s1 = add(MediaKind::Season, Some(&dupe), Some(1)).await;
        let dupe_e1 = add(MediaKind::Episode, Some(&dupe_s1), Some(1)).await;
        let dupe_e2 = add(MediaKind::Episode, Some(&dupe_s1), Some(2)).await;
        let dupe_s2 = add(MediaKind::Season, Some(&dupe), Some(2)).await;

        let shared = add(MediaKind::Person, None, None).await;
        let only_dupe = add(MediaKind::Person, None, None).await;
        let both_in = add(MediaKind::Collection, None, None).await;
        let dupe_in = add(MediaKind::Collection, None, None).await;
        let link = |left: &Media, right: &Media, role| MediaRelation {
            left_media_id: left.id,
            right_media_id: right.id,
            role: Some(role),
            ..Default::default()
        };
        MediaRelation::upsert(
            db,
            &[
                link(&kept, &shared, RelationRole::Actor),
                link(&dupe, &shared, RelationRole::Actor),
                link(&dupe, &only_dupe, RelationRole::Actor),
                link(&both_in, &kept, RelationRole::Collection),
                link(&both_in, &dupe, RelationRole::Collection),
                link(&dupe_in, &dupe, RelationRole::Collection),
            ],
        )
        .await
        .unwrap();

        let user = crate::db::User::get_by_username(db, "test")
            .await
            .unwrap()
            .unwrap();
        for (media, favorite, play_count) in [
            (&kept, true, 0),
            (&dupe, false, 0),
            (&kept_e1, false, 1),
            (&dupe_e1, true, 3),
            (&dupe_e2, false, 2),
        ] {
            sqlx::query(
                "INSERT INTO user_media_state (user_id, media_id, favorite, play_count) \
                 VALUES (?, ?, ?, ?)",
            )
            .bind(user.id)
            .bind(media.id)
            .bind(favorite)
            .bind(play_count)
            .execute(db)
            .await
            .unwrap();
        }

        let mut incoming = kept.clone();
        incoming
            .external_ids
            .tmdb = Some(9990301);
        assert!(Media::merge_conflicting_duplicate(db, &incoming).await);
        Media::upsert(db, &[incoming])
            .await
            .unwrap();

        for gone in [&dupe, &dupe_s1, &dupe_e1] {
            assert!(
                Media::get_by_id(db, &gone.id)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        for (moved, parent) in [
            (&kept_e1, &kept_s1),
            (&dupe_e2, &kept_s1),
            (&dupe_s2, &kept),
        ] {
            let moved = Media::get_by_id(db, &moved.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(moved.parent_id, Some(parent.id));
            assert_eq!(moved.grandparent_id, Some(kept.id));
        }

        let mut links: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT left_media_id, right_media_id FROM media_relations \
             WHERE ?1 IN (left_media_id, right_media_id) OR ?2 IN (left_media_id, right_media_id)",
        )
        .bind(kept.id)
        .bind(dupe.id)
        .fetch_all(db)
        .await
        .unwrap();
        links.sort();
        let mut expected = vec![
            (kept.id, shared.id),
            (kept.id, only_dupe.id),
            (both_in.id, kept.id),
            (dupe_in.id, kept.id),
        ];
        expected.sort();
        assert_eq!(links, expected);

        let mut states: Vec<(Uuid, bool, i64)> = sqlx::query_as(
            "SELECT media_id, favorite, play_count FROM user_media_state WHERE user_id = ?",
        )
        .bind(user.id)
        .fetch_all(db)
        .await
        .unwrap();
        states.sort();
        let mut expected = vec![
            (kept.id, true, 0),
            (kept_e1.id, true, 3),
            (dupe_e2.id, false, 2),
        ];
        expected.sort();
        assert_eq!(states, expected);
    }

    /// A missing `digital_released_at` used to make an item refreshable
    /// forever: TMDB's release_dates data often has no Digital/Physical/TV
    /// entry at all for a title (especially older ones), so the field could
    /// never be filled in no matter how many times it was refetched.
    /// `get_refreshable` must stop selecting such an item once it's had a
    /// fair shot — a week of retries since it was added, or indefinitely
    /// while the title itself is recent enough that a digital release is
    /// still plausible — without ever fabricating a value for the field
    /// itself.
    #[tokio::test]
    async fn get_refreshable_gives_up_on_old_items_with_no_digital_date() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let now = chrono::Utc::now().naive_utc();

        let make_ids = |imdb: &str| {
            let ext = ExternalIds {
                imdb: Some(NonEmptyString::try_new(imdb.to_string()).unwrap()),
                ..Default::default()
            };
            let id = uuid::Uuid::from(&MediaIdRaw {
                kind: MediaKind::Movie,
                external_ids: ext.clone(),
                season: None,
                episode: None,
            });
            (id, ext)
        };

        // Old release, imported a month ago, never got a digital date — past
        // its week-long grace period and not recent enough to keep trying.
        let (id_stale, ext_stale) = make_ids("tt9990201");
        let mut stale = Media {
            id: id_stale,
            title: "Ancient, Long Imported".to_string(),
            kind: MediaKind::Movie,
            external_ids: ext_stale,
            released_at: Some(now - chrono::Duration::days(3650)),
            digital_released_at: None,
            created_at: now - chrono::Duration::days(30),
            refreshed_at: Some(now - chrono::Duration::days(30)),
            ..Default::default()
        };
        stale
            .save(db)
            .await
            .unwrap();

        // Old release, but only imported yesterday — still within its
        // week-long grace period regardless of how old the content is.
        let (id_new, ext_new) = make_ids("tt9990202");
        let mut recently_added = Media {
            id: id_new,
            title: "Ancient, Just Imported".to_string(),
            kind: MediaKind::Movie,
            external_ids: ext_new,
            released_at: Some(now - chrono::Duration::days(3650)),
            digital_released_at: None,
            created_at: now - chrono::Duration::days(1),
            refreshed_at: Some(now - chrono::Duration::days(1)),
            ..Default::default()
        };
        recently_added
            .save(db)
            .await
            .unwrap();

        // Recent release, imported a month ago — a digital date is still
        // plausible, so it must keep being retried regardless of import age.
        let (id_recent_release, ext_recent) = make_ids("tt9990203");
        let mut recent_release = Media {
            id: id_recent_release,
            title: "Recent Release".to_string(),
            kind: MediaKind::Movie,
            external_ids: ext_recent,
            released_at: Some(now - chrono::Duration::days(30)),
            digital_released_at: None,
            created_at: now - chrono::Duration::days(30),
            refreshed_at: Some(now - chrono::Duration::days(30)),
            ..Default::default()
        };
        recent_release
            .save(db)
            .await
            .unwrap();

        let (batch, _) = Media::get_refreshable(db, 100, None, false, None)
            .await
            .unwrap();
        let ids: HashSet<Uuid> = batch
            .iter()
            .map(|m| m.id)
            .collect();

        assert!(
            !ids.contains(&id_stale),
            "old item with no digital date, long imported, must stop being retried"
        );
        assert!(
            ids.contains(&id_new),
            "recently-imported item must still get its week-long grace period"
        );
        assert!(
            ids.contains(&id_recent_release),
            "recently-released item must keep being retried regardless of import age"
        );
    }

    /// Series never get a digital date from TMDB, so the missing-digital-date
    /// retry must not pick up ended series; they rely on the status branch.
    #[tokio::test]
    async fn get_refreshable_missing_digital_date_branch_is_movie_only() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let now = chrono::Utc::now().naive_utc();

        let make_id = |kind: MediaKind, imdb: &str| {
            let ext = ExternalIds {
                imdb: Some(NonEmptyString::try_new(imdb.to_string()).unwrap()),
                ..Default::default()
            };
            let id = uuid::Uuid::from(&MediaIdRaw {
                kind: kind.clone(),
                external_ids: ext.clone(),
                season: None,
                episode: None,
            });
            (id, ext)
        };

        // Ended series, created 2 days ago, already refreshed once, and (like
        // almost every series in practice) never got a `digital_released_at`.
        // It has already had its refreshed_at set and its status is 'ended',
        // so neither retry branch should select it.
        let (id_ended, ext_ended) = make_id(MediaKind::Series, "tt9990401");
        let mut ended_series = Media {
            id: id_ended,
            title: "Ended, No Digital Date".to_string(),
            kind: MediaKind::Series,
            external_ids: ext_ended,
            status: Some(MediaStatus::Ended),
            released_at: Some(now - chrono::Duration::days(30)),
            digital_released_at: None,
            created_at: now - chrono::Duration::days(2),
            refreshed_at: Some(now - chrono::Duration::days(1)),
            ..Default::default()
        };
        ended_series
            .save(db)
            .await
            .unwrap();

        // Movie with no digital date, created 2 days ago, already refreshed
        // once — still within its week-long grace period, so it must remain
        // refreshable exactly as before this fix.
        let (id_movie, ext_movie) = make_id(MediaKind::Movie, "tt9990402");
        let mut movie = Media {
            id: id_movie,
            title: "Movie, No Digital Date".to_string(),
            kind: MediaKind::Movie,
            external_ids: ext_movie,
            released_at: Some(now - chrono::Duration::days(30)),
            digital_released_at: None,
            created_at: now - chrono::Duration::days(2),
            refreshed_at: Some(now - chrono::Duration::days(1)),
            ..Default::default()
        };
        movie
            .save(db)
            .await
            .unwrap();

        // Ongoing series, created 2 days ago, already refreshed once, no
        // digital date — must still be refreshable via the status-based
        // series branch (unaffected by this fix).
        let (id_ongoing, ext_ongoing) = make_id(MediaKind::Series, "tt9990403");
        let mut ongoing_series = Media {
            id: id_ongoing,
            title: "Ongoing, No Digital Date".to_string(),
            kind: MediaKind::Series,
            external_ids: ext_ongoing,
            status: Some(MediaStatus::Continuing),
            released_at: Some(now - chrono::Duration::days(30)),
            digital_released_at: None,
            created_at: now - chrono::Duration::days(2),
            refreshed_at: Some(now - chrono::Duration::days(1)),
            ..Default::default()
        };
        ongoing_series
            .save(db)
            .await
            .unwrap();

        let (batch, _) = Media::get_refreshable(db, 100, None, false, None)
            .await
            .unwrap();
        let ids: HashSet<Uuid> = batch
            .iter()
            .map(|m| m.id)
            .collect();

        assert!(
            !ids.contains(&id_ended),
            "ended series with no digital date and a recent refresh must not be refreshable"
        );
        assert!(
            ids.contains(&id_movie),
            "movie with no digital date must still get its week-long grace period"
        );
        assert!(
            ids.contains(&id_ongoing),
            "ongoing series must still be refreshable via the status-based branch"
        );
    }

    /// Non-ended series and no-digital-date movies used to be re-selected
    /// every night. They now back off to a weekly refresh unless a change is
    /// plausible (recent add, nearby episode / release date).
    #[tokio::test]
    async fn get_refreshable_backs_off_dormant_items() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let now = chrono::Utc::now().naive_utc();
        let days = chrono::Duration::days;

        let make_id = |kind: MediaKind, imdb: &str| {
            let ext = ExternalIds {
                imdb: Some(NonEmptyString::try_new(imdb.to_string()).unwrap()),
                ..Default::default()
            };
            let id = uuid::Uuid::from(&MediaIdRaw {
                kind,
                external_ids: ext.clone(),
                season: None,
                episode: None,
            });
            (id, ext)
        };

        // (series imdb, refreshed days ago, optional episode air offset in hours)
        let mut series_ids = Vec::new();
        for (imdb, refreshed, ep_offset) in [
            ("tt9991001", Some(2), Some(-2400)), // dormant, fresh
            ("tt9991002", Some(8), Some(-2400)), // dormant, stale
            ("tt9991003", Some(2), Some(5 * 24)), // episode airing in 5 days
            ("tt9991004", Some(2), Some(-3 * 24)), // episode aired 3 days ago
            ("tt9991005", Some(2), None),        // no episodes yet
            ("tt9991006", None, Some(-2400)),    // never refreshed
            ("tt9991007", Some(2), Some(20)),    // episode airing tomorrow
            ("tt9991008", Some(2), Some(-36)),   // episode aired yesterday
        ] {
            let (id, ext) = make_id(MediaKind::Series, imdb);
            let mut series = Media {
                id,
                title: imdb.to_string(),
                kind: MediaKind::Series,
                external_ids: ext,
                status: Some(MediaStatus::Continuing),
                created_at: now - days(300),
                refreshed_at: refreshed.map(|d| now - days(d)),
                ..Default::default()
            };
            series
                .save(db)
                .await
                .unwrap();
            if let Some(off) = ep_offset {
                let ep_ext = ExternalIds {
                    imdb: Some(NonEmptyString::try_new(format!("{imdb}0")).unwrap()),
                    ..Default::default()
                };
                let mut ep = Media {
                    id: uuid::Uuid::from(&MediaIdRaw {
                        kind: MediaKind::Episode,
                        external_ids: ep_ext.clone(),
                        season: Some(1),
                        episode: Some(1),
                    }),
                    title: format!("{imdb} ep"),
                    kind: MediaKind::Episode,
                    external_ids: ep_ext,
                    parent_id: Some(id),
                    grandparent_id: Some(id),
                    idx: Some(1),
                    parent_idx: Some(1),
                    released_at: Some(now + chrono::Duration::hours(off)),
                    created_at: now - days(300),
                    refreshed_at: Some(now - days(2)),
                    ..Default::default()
                };
                ep.save(db)
                    .await
                    .unwrap();
            }
            series_ids.push(id);
        }

        let mut movie_ids = Vec::new();
        // (imdb, created days ago, released days ago, refreshed days ago)
        for (imdb, created, released, refreshed) in [
            ("tt9992001", 3, 200, Some(1)),   // added 3 days ago
            ("tt9992002", 100, 200, Some(1)), // old, refreshed yesterday
            ("tt9992003", 100, 200, Some(8)), // old, refreshed 8 days ago
            ("tt9992004", 100, 10, Some(1)),  // released 10 days ago
            ("tt9992005", 100, 200, None),    // never refreshed
        ] {
            let (id, ext) = make_id(MediaKind::Movie, imdb);
            let mut movie = Media {
                id,
                title: imdb.to_string(),
                kind: MediaKind::Movie,
                external_ids: ext,
                released_at: Some(now - days(released)),
                digital_released_at: None,
                created_at: now - days(created),
                refreshed_at: refreshed.map(|d| now - days(d)),
                ..Default::default()
            };
            movie
                .save(db)
                .await
                .unwrap();
            movie_ids.push(id);
        }

        let (batch, _) = Media::get_refreshable(db, 100, None, false, None)
            .await
            .unwrap();
        let ids: HashSet<Uuid> = batch
            .iter()
            .map(|m| m.id)
            .collect();

        assert!(
            !ids.contains(&series_ids[0]),
            "dormant series refreshed 2 days ago must not be selected"
        );
        assert!(
            ids.contains(&series_ids[1]),
            "dormant series refreshed 8 days ago must be selected"
        );
        assert!(
            !ids.contains(&series_ids[2]),
            "series with an episode airing in 5 days waits for its weekly refresh"
        );
        assert!(
            !ids.contains(&series_ids[3]),
            "series with an episode aired 3 days ago waits for its weekly refresh"
        );
        assert!(
            ids.contains(&series_ids[6]),
            "series with an episode airing tomorrow must be selected"
        );
        assert!(
            ids.contains(&series_ids[7]),
            "series with an episode aired yesterday must be selected"
        );
        assert!(
            ids.contains(&series_ids[4]),
            "series with no episodes yet must be selected"
        );
        assert!(
            ids.contains(&series_ids[5]),
            "never-refreshed series must be selected"
        );

        assert!(
            ids.contains(&movie_ids[0]),
            "movie added 3 days ago with no digital date must be selected"
        );
        assert!(
            !ids.contains(&movie_ids[1]),
            "old movie without digital date refreshed yesterday must not be selected"
        );
        assert!(
            ids.contains(&movie_ids[2]),
            "old movie refreshed 8 days ago must be selected"
        );
        assert!(
            ids.contains(&movie_ids[3]),
            "movie released within the window must be selected"
        );
        assert!(
            ids.contains(&movie_ids[4]),
            "never-refreshed movie must be selected"
        );
    }

    #[tokio::test]
    async fn get_refreshable_with_tmdb_changes_adds_changed_titles_to_the_age_rules() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let now = chrono::Utc::now().naive_utc();
        let days = chrono::Duration::days;

        // (kind, imdb, tmdb, refreshed days ago, released days ago)
        let mut ids = Vec::new();
        for (kind, imdb, tmdb, refreshed, released) in [
            // A ten-year-old movie TMDB edited: picked, the age rules never would.
            (MediaKind::Movie, "tt9993001", Some(101), Some(1), 3650),
            // Released 10 days ago but unchanged on TMDB: the age rules
            // still pick it.
            (MediaKind::Movie, "tt9993002", Some(102), Some(1), 10),
            // Never refreshed: always picked.
            (MediaKind::Movie, "tt9993003", Some(103), None, 3650),
            // No TMDB id, released 10 days ago: the age rules still apply.
            (MediaKind::Movie, "tt9993004", None, Some(1), 10),
            // Same TMDB id as a changed movie, but a series: skipped.
            (MediaKind::Series, "tt9993005", Some(101), Some(1), 3650),
            // A series TMDB edited.
            (MediaKind::Series, "tt9993006", Some(201), Some(1), 3650),
            // Edited, but refreshed after the change window ended: skipped.
            (MediaKind::Movie, "tt9993007", Some(104), Some(0), 3650),
            // Released 10 days ago and edited: picked by both, listed once.
            (MediaKind::Movie, "tt9993008", Some(105), Some(1), 10),
        ] {
            let ext = ExternalIds {
                imdb: Some(NonEmptyString::try_new(imdb.to_string()).unwrap()),
                tmdb,
                ..Default::default()
            };
            let id = uuid::Uuid::from(&MediaIdRaw {
                kind: kind.clone(),
                external_ids: ext.clone(),
                season: None,
                episode: None,
            });
            Media {
                id,
                title: imdb.to_string(),
                kind,
                external_ids: ext,
                status: Some(MediaStatus::Ended),
                released_at: Some(now - days(released)),
                created_at: now - days(300),
                refreshed_at: refreshed.map(|d| now - days(d)),
                ..Default::default()
            }
            .save(db)
            .await
            .unwrap();
            ids.push(id);
        }
        let changed = TmdbChanges {
            movies: [101, 104, 105, 999].into(),
            series: [201].into(),
            refreshed_before: now - chrono::Duration::hours(1),
        };

        let (batch, total) =
            Media::get_refreshable(db, 100, None, true, Some(&changed))
                .await
                .unwrap();
        let picked: HashSet<Uuid> = batch
            .iter()
            .map(|m| m.id)
            .collect();
        let expected: HashSet<Uuid> =
            [ids[0], ids[1], ids[2], ids[3], ids[5], ids[7]].into();
        assert_eq!(picked, expected);
        assert_eq!(batch.len(), expected.len());
        assert_eq!(total, Some(6));

        // Without the list, only the age rules pick.
        let (batch, _) = Media::get_refreshable(db, 100, None, false, None)
            .await
            .unwrap();
        let picked: HashSet<Uuid> = batch
            .iter()
            .map(|m| m.id)
            .collect();
        assert!(picked.contains(&ids[1]));
        assert!(!picked.contains(&ids[0]));

        // Before the pass the picked movie and series count as not
        // refreshed; once their refresh lands they no longer do.
        assert_eq!(
            Media::changed_not_refreshed(db, &changed)
                .await
                .unwrap(),
            (vec![101, 105], vec![201])
        );
        for id in [ids[0], ids[5], ids[7]] {
            sqlx::query("UPDATE media SET refreshed_at = ? WHERE id = ?")
                .bind(now)
                .bind(id)
                .execute(db)
                .await
                .unwrap();
        }
        assert_eq!(
            Media::changed_not_refreshed(db, &changed)
                .await
                .unwrap(),
            (vec![], vec![])
        );
    }

    /// `list_for_popularity_sync` must carry `title`/`kind`/`external_ratings`
    /// through its minimal projection, not just `id`/`external_ids` — those
    /// fields aren't optional extras: `Media::upsert` overwrites `title`/
    /// `kind` unconditionally on conflict (not `COALESCE`d) and replaces
    /// `external_ratings` whole-column rather than merging it in SQL, so a
    /// caller that fetched a blank/default value for any of them and wrote
    /// it back would silently clobber the real title or wipe out unrelated
    /// rating sources (e.g. TMDB) that a popularity sync never touches.
    #[tokio::test]
    async fn list_for_popularity_sync_round_trips_without_clobbering_other_fields() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        let ext = ExternalIds {
            imdb: Some(NonEmptyString::try_new("tt9990301".to_string()).unwrap()),
            ..Default::default()
        };
        let id = Uuid::from(&MediaIdRaw {
            kind: MediaKind::Movie,
            external_ids: ext.clone(),
            season: None,
            episode: None,
        });
        let mut original = Media {
            id,
            title: "Real Title".to_string(),
            kind: MediaKind::Movie,
            external_ids: ext,
            external_ratings: Some(ExternalRatings {
                tmdb: Some(Rating {
                    score: 8.5,
                    vote_count: Some(1200),
                }),
                remuxdb: None,
            }),
            ..Default::default()
        };
        original
            .save(db)
            .await
            .unwrap();

        let page = Media::list_for_popularity_sync(db, &[id])
            .await
            .unwrap();
        let mut fetched = page
            .into_iter()
            .find(|m| m.id == id)
            .expect("item should be returned by the projection");

        assert_eq!(fetched.title, "Real Title");
        assert_eq!(fetched.kind, MediaKind::Movie);
        assert_eq!(
            fetched
                .external_ratings
                .as_ref()
                .and_then(|r| r
                    .tmdb
                    .as_ref())
                .map(|r| r.score),
            Some(8.5),
            "pre-existing tmdb rating must survive the minimal projection"
        );

        // Mimic what `persist_metrics` does: merge a new remuxdb rating into
        // whatever was already there, then upsert the whole object back.
        fetched
            .external_ratings
            .get_or_insert_default()
            .remuxdb = Some(RemuxDbRatings {
            score: Some(7.0),
            score_average: Some(7.0),
            tomatoes: None,
            sources: vec![],
            updated_at: None,
        });
        Media::upsert(db, &[fetched])
            .await
            .unwrap();

        let stored = Media::get_by_id(db, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.title, "Real Title", "title must not be clobbered");
        assert_eq!(stored.kind, MediaKind::Movie, "kind must not be clobbered");
        let ratings = stored
            .external_ratings
            .expect("external_ratings must survive the round trip");
        assert_eq!(
            ratings
                .tmdb
                .map(|r| r.score),
            Some(8.5),
            "unrelated tmdb rating must not be wiped out by the popularity sync"
        );
        assert_eq!(
            ratings
                .remuxdb
                .and_then(|r| r.score),
            Some(7.0),
            "new remuxdb rating must be persisted"
        );
    }

    /// TV episode air dates are digital availability dates in practice. A recently
    /// aired episode without a separate digital date must remain visible, while a
    /// future episode must still be hidden.
    #[tokio::test]
    async fn release_date_filter_uses_episode_air_dates() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let now = chrono::Utc::now().naive_utc();

        let series_ext = ExternalIds {
            imdb: NonEmptyString::try_new("tt_airdate_test".to_string()).ok(),
            ..Default::default()
        };
        let mut series = Media {
            id: uuid::Uuid::from(&MediaIdRaw {
                kind: MediaKind::Series,
                external_ids: series_ext.clone(),
                season: None,
                episode: None,
            }),
            title: "AirDate Test Series".to_string(),
            kind: MediaKind::Series,
            external_ids: series_ext,
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        for (episode_number, title, released_at) in [
            (
                1i64,
                "Recently Aired Episode",
                now - chrono::Duration::days(1),
            ),
            (2, "Future Episode", now + chrono::Duration::days(1)),
        ] {
            let mut episode = Media {
                id: crate::common::stable_media_uuid(
                    &MediaKind::Episode,
                    &format!("air_date_test:{episode_number}"),
                ),
                title: title.to_string(),
                kind: MediaKind::Episode,
                grandparent_id: Some(series.id),
                idx: Some(episode_number),
                parent_idx: Some(1),
                released_at: Some(released_at),
                digital_released_at: None,
                ..Default::default()
            };
            episode
                .save(db)
                .await
                .unwrap();
        }

        let result = Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![MediaKind::Episode]),
                digital_released_before: Some(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let titles: Vec<&str> = result
            .records
            .iter()
            .map(|m| {
                m.title
                    .as_str()
            })
            .collect();

        assert!(
            titles.contains(&"Recently Aired Episode"),
            "recently aired episode must be visible; got: {:?}",
            titles
        );
        assert!(
            !titles.contains(&"Future Episode"),
            "future episode must remain hidden; got: {:?}",
            titles
        );
    }

    async fn sort_titles(
        db: &sqlx::SqlitePool,
        kind: MediaKind,
        sort_by: api::ItemSortBy,
        order: api::SortOrder,
    ) -> Vec<String> {
        let result = Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![kind]),
                sort_by: vec![sort_by],
                sort_order: vec![order],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        result
            .records
            .into_iter()
            .map(|m| m.title)
            .collect()
    }

    /// Same as `sort_titles` but with a user id so user-data sort arms fire.
    async fn sort_titles_for_user(
        db: &sqlx::SqlitePool,
        kind: MediaKind,
        sort_by: api::ItemSortBy,
        order: api::SortOrder,
        user_id: uuid::Uuid,
    ) -> Vec<String> {
        let result = Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![kind]),
                sort_by: vec![sort_by],
                sort_order: vec![order],
                user_id: Some(user_id),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        result
            .records
            .into_iter()
            .map(|m| m.title)
            .collect()
    }

    async fn insert_user_state(
        db: &sqlx::SqlitePool,
        user_id: uuid::Uuid,
        media_id: uuid::Uuid,
        play_count: i64,
        favorite: bool,
    ) {
        sqlx::query(
            "INSERT INTO user_media_state \
             (user_id, media_id, favorite, play_count, played_at, playback_position) \
             VALUES (?1, ?2, ?3, ?4, ?5, 0)",
        )
        .bind(user_id)
        .bind(media_id)
        .bind(favorite)
        .bind(play_count)
        .bind(
            play_count
                .gt(&0)
                .then(|| chrono::Utc::now().naive_utc()),
        )
        .execute(db)
        .await
        .unwrap();
    }

    fn media_row(kind: MediaKind, title: &str, imdb: &str) -> Media {
        let ext = ExternalIds {
            imdb: Some(NonEmptyString::try_new(imdb.to_string()).unwrap()),
            ..Default::default()
        };
        let id = uuid::Uuid::from(&MediaIdRaw {
            kind: kind.clone(),
            external_ids: ext.clone(),
            season: None,
            episode: None,
        });
        Media {
            id,
            title: title.to_string(),
            kind,
            external_ids: ext,
            ..Default::default()
        }
    }

    /// `/items/latest` with no ParentId/IncludeItemTypes sorts the whole media
    /// table by DateCreated. Without an index on the exact ORDER BY expression
    /// SQLite scans and sorts every row (all kinds) to return LIMIT rows, which
    /// makes the endpoint scale with library size (~0.5 s at 1.7M rows).
    /// The plan must walk `idx_media_created_epoch` and skip the temp sort.
    #[tokio::test]
    async fn date_created_sort_uses_index_not_full_sort() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT * FROM media WHERE 1=1 \
             ORDER BY {DATE_CREATED_ORDER_EXPR} DESC LIMIT 16"
        );
        let plan = sqlx::query(&sql)
            .fetch_all(&db)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<String, _>(3))
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            plan.contains("idx_media_created_epoch"),
            "DateCreated sort must use idx_media_created_epoch; plan: {plan}"
        );
        assert!(
            !plan.contains("TEMP B-TREE"),
            "DateCreated sort must not sort the whole media table; plan: {plan}"
        );
    }

    /// With no SortBy, get_by_filter still returns index numbers first, then
    /// titles case-insensitively, with ties broken by id. Paging by id must
    /// not change the order, and consecutive pages must neither overlap nor
    /// skip rows.
    #[tokio::test]
    async fn default_sort_order_is_unchanged_and_pages_are_stable() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let past = chrono::NaiveDate::from_ymd_opt(2001, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let future = chrono::Utc::now().naive_utc() + chrono::Duration::days(30);
        // (kind, title, digital_released_at, released_at)
        let rows = [
            (MediaKind::Movie, "beta", Some(past), None),
            (MediaKind::Series, "Same", None, Some(past)),
            (MediaKind::Movie, "Alpha", Some(past), None),
            (MediaKind::Movie, "Same", Some(past), Some(past)),
            (MediaKind::Series, "alpha", None, Some(past)),
            (MediaKind::Movie, "Same", Some(past), None),
            (MediaKind::Series, "Gamma", Some(past), None),
            (MediaKind::Movie, "Unreleased", Some(future), None),
            (MediaKind::Series, "Undated", None, None),
        ];
        let mut ids_by_title: HashMap<String, Vec<Uuid>> = HashMap::new();
        for (i, (kind, title, digital, released)) in rows
            .into_iter()
            .enumerate()
        {
            let mut m = media_row(kind, title, &format!("tt30{i:02}"));
            m.digital_released_at = digital;
            m.released_at = released;
            m.save(&db)
                .await
                .unwrap();
            ids_by_title
                .entry(title.to_lowercase())
                .or_default()
                .push(m.id);
        }
        // A season with index numbers sorts first by the default order, but
        // the kind filter keeps it out.
        let mut season = media_row(MediaKind::Season, "Season 1", "tt3099");
        season.idx = Some(1);
        season.parent_idx = Some(1);
        season.parent_id = Some(ids_by_title["gamma"][0]);
        season.grandparent_id = Some(ids_by_title["gamma"][0]);
        season.digital_released_at = Some(past);
        season
            .save(&db)
            .await
            .unwrap();

        let query = |limit: Option<u32>, offset: Option<u32>| {
            let db = db.clone();
            async move {
                Media::get_by_filter(
                    &db,
                    &MediaFilter {
                        kind: Some(vec![MediaKind::Movie, MediaKind::Series]),
                        digital_released_before: Some(chrono::Utc::now().naive_utc()),
                        limit,
                        offset,
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .records
                .into_iter()
                .map(|m| (m.title, m.id))
                .collect::<Vec<_>>()
            }
        };

        let all = query(None, None).await;
        let titles: Vec<&str> = all
            .iter()
            .map(|(t, _)| t.as_str())
            .collect();
        let mut alpha = vec![
            ("Alpha", ids_by_title["alpha"][0]),
            ("alpha", ids_by_title["alpha"][1]),
        ];
        alpha.sort_by_key(|(_, id)| *id);
        let mut expected_titles: Vec<&str> = alpha
            .iter()
            .map(|(t, _)| *t)
            .collect();
        expected_titles.extend(["beta", "Gamma", "Same", "Same", "Same"]);
        assert_eq!(titles, expected_titles);
        let mut same_ids = ids_by_title["same"].clone();
        same_ids.sort();
        let got_same: Vec<Uuid> = all[4..]
            .iter()
            .map(|(_, id)| *id)
            .collect();
        assert_eq!(got_same, same_ids, "ties must be broken by id");

        let mut paged = Vec::new();
        for offset in [0, 3, 6] {
            paged.extend(query(Some(3), Some(offset)).await);
        }
        assert_eq!(paged, all, "pages must concatenate to the full order");
    }

    /// The default-sort page sorts ids only and joins the page back for the
    /// full rows, with the kind index driving. With statistics shaped like a
    /// large library (episodes dominate), the planner otherwise picks a
    /// MULTI-INDEX OR over the release-date indexes, walks every dated
    /// episode, and sorts whole `SELECT *` rows up to OFFSET + LIMIT.
    #[tokio::test]
    async fn default_sort_page_sorts_ids_not_full_rows() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        sqlx::query("ANALYZE")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO sqlite_stat1(tbl, idx, stat) VALUES \
             ('media', 'sqlite_autoindex_media_1', '3000000 1'), \
             ('media', 'idx_media_id_kind_gp', '3000000 1 1 1'), \
             ('media', 'idx_media_kind_released_at', '3000000 500000 80'), \
             ('media', 'idx_media_kind_avail_sentinel', '3000000 500000 80'), \
             ('media', 'idx_media_kind_enabled', '3000000 500000 500000'), \
             ('media', 'idx_media_kind_grandparent', '3000000 500000 20'), \
             ('media', 'idx_media_kind_lower_title', '3000000 500000 2'), \
             ('media', 'idx_media_digital_released_at', '3000000 300'), \
             ('media', 'idx_media_released_at', '3000000 300')",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("ANALYZE sqlite_schema")
            .execute(&db)
            .await
            .unwrap();

        let mut qb = sqlx::QueryBuilder::new("EXPLAIN QUERY PLAN ");
        qb.push(DEFAULT_SORT_PAGE_SELECT);
        qb.push(" AND kind IN ('movie', 'series')");
        push_release_date_filter(
            &mut qb,
            "media",
            chrono::Utc::now().naive_utc(),
            false,
        );
        qb.push(default_sort_order_by("title"));
        qb.push(" LIMIT 5000 OFFSET 120000");
        qb.push(DEFAULT_SORT_PAGE_JOIN);
        // (id, parent, detail)
        let rows: Vec<(i64, i64, String)> = qb
            .build()
            .fetch_all(&db)
            .await
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(3)))
            .collect();
        let plan = rows
            .iter()
            .map(|(_, _, d)| d.as_str())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            !plan.contains("idx_media_digital_released_at")
                && !plan.contains("MULTI-INDEX OR"),
            "the release-date OR must not drive the plan; plan: {plan}"
        );
        assert!(
            plan.contains("USING INDEX idx_media_kind"),
            "the kind index must drive the page; plan: {plan}"
        );
        let page_node = rows
            .iter()
            .find(|(_, _, d)| d == "CO-ROUTINE page" || d == "MATERIALIZE page")
            .map(|(id, _, _)| *id)
            .unwrap_or_else(|| panic!("no id page subquery; plan: {plan}"));
        for (_, parent, detail) in &rows {
            if detail.contains("TEMP B-TREE") {
                assert_eq!(
                    *parent, page_node,
                    "only the id page may be sorted, never full rows; plan: {plan}"
                );
            }
        }
        let outer_loop = rows
            .iter()
            .find(|(_, parent, d)| {
                *parent == 0 && (d.starts_with("SCAN") || d.starts_with("SEARCH"))
            })
            .map(|(_, _, d)| d.as_str());
        assert_eq!(
            outer_loop,
            Some("SCAN page"),
            "the page must be the outer loop; plan: {plan}"
        );
    }

    /// DateCreated DESC through get_by_filter returns newest first across kinds,
    /// honours LIMIT, and treats mixed fractional-second precision correctly.
    /// Dates are in the future so they sort above the seeded default rows.
    #[tokio::test]
    async fn sort_by_date_created_desc_across_kinds() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let rows = [
            (
                MediaKind::Movie,
                "Old Movie",
                "tt2001",
                "2099-01-01 10:00:00",
            ),
            (
                MediaKind::Series,
                "Mid Series",
                "tt2002",
                "2099-02-01 10:00:00.123",
            ),
            (
                MediaKind::Movie,
                "New Movie",
                "tt2003",
                "2099-03-01 10:00:00.000001",
            ),
        ];
        for (kind, title, imdb, created) in rows {
            let mut m = media_row(kind, title, imdb);
            m.save(db)
                .await
                .unwrap();
            sqlx::query("UPDATE media SET created_at = ? WHERE id = ?")
                .bind(created)
                .bind(m.id)
                .execute(db)
                .await
                .unwrap();
        }
        let result = Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![]),
                sort_by: vec![api::ItemSortBy::DateCreated],
                sort_order: vec![api::SortOrder::Descending],
                limit: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let titles: Vec<String> = result
            .records
            .into_iter()
            .map(|m| m.title)
            .collect();
        assert_eq!(titles, vec!["New Movie", "Mid Series"]);
    }

    /// CriticRating sorts by rating_critic (descending).
    #[tokio::test]
    async fn sort_by_critic_rating() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let mut low = media_row(MediaKind::Movie, "Low", "tt1001");
        low.rating_critic = Some(10.0);
        let mut mid = media_row(MediaKind::Movie, "Mid", "tt1002");
        mid.rating_critic = Some(50.0);
        let mut high = media_row(MediaKind::Movie, "High", "tt1003");
        high.rating_critic = Some(90.0);
        low.save(db)
            .await
            .unwrap();
        mid.save(db)
            .await
            .unwrap();
        high.save(db)
            .await
            .unwrap();

        let titles = sort_titles(
            db,
            MediaKind::Movie,
            api::ItemSortBy::CriticRating,
            api::SortOrder::Descending,
        )
        .await;
        assert_eq!(titles, vec!["High", "Mid", "Low"]);
    }

    /// OfficialRating sorts by certification_age (descending).
    #[tokio::test]
    async fn sort_by_official_rating() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let mut low = media_row(MediaKind::Movie, "PG13", "tt2001");
        low.certification_age = Some(13);
        let mut mid = media_row(MediaKind::Movie, "PG16", "tt2002");
        mid.certification_age = Some(16);
        let mut high = media_row(MediaKind::Movie, "R18", "tt2003");
        high.certification_age = Some(18);
        low.save(db)
            .await
            .unwrap();
        mid.save(db)
            .await
            .unwrap();
        high.save(db)
            .await
            .unwrap();

        let titles = sort_titles(
            db,
            MediaKind::Movie,
            api::ItemSortBy::OfficialRating,
            api::SortOrder::Descending,
        )
        .await;
        assert_eq!(titles, vec!["R18", "PG16", "PG13"]);
    }

    /// AiredEpisodeOrder sorts by season, then episode number.
    #[tokio::test]
    async fn sort_by_aired_episode_order() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let series_ext = ExternalIds {
            imdb: NonEmptyString::try_new("tt_sort_ep_test".to_string()).ok(),
            ..Default::default()
        };
        let mut series = Media {
            id: uuid::Uuid::from(&MediaIdRaw {
                kind: MediaKind::Series,
                external_ids: series_ext.clone(),
                season: None,
                episode: None,
            }),
            title: "Sort Episode Test Series".to_string(),
            kind: MediaKind::Series,
            external_ids: series_ext,
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        for (t, s, e) in [
            ("S1E2", 1i64, 2i64),
            ("S1E1", 1, 1),
            ("S2E1", 2, 1),
            ("S0E5", 0, 5),
        ] {
            let mut ep = Media {
                id: crate::common::stable_media_uuid(
                    &MediaKind::Episode,
                    &format!("sort_ep_test:{s}:{e}"),
                ),
                title: t.to_string(),
                kind: MediaKind::Episode,
                grandparent_id: Some(series.id),
                ..Default::default()
            };
            ep.parent_idx = Some(s);
            ep.idx = Some(e);
            ep.save(db)
                .await
                .unwrap();
        }

        let titles = sort_titles(
            db,
            MediaKind::Episode,
            api::ItemSortBy::AiredEpisodeOrder,
            api::SortOrder::Ascending,
        )
        .await;
        assert_eq!(titles, vec!["S0E5", "S1E1", "S1E2", "S2E1"]);
    }

    /// Artist sorts by the grandparent (artist) row title; Album by the parent
    /// (album) row title.
    #[tokio::test]
    async fn sort_by_artist_and_album() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        // Build with the deezer ids set BEFORE deriving the stable UUID, so each
        // row gets a distinct id (canonical() for music uses only the deezer id).
        let music = |kind: MediaKind, title: &str, imdb: &str, deezer: i64| {
            let mut ext = ExternalIds {
                imdb: Some(NonEmptyString::try_new(imdb.to_string()).unwrap()),
                ..Default::default()
            };
            match kind {
                MediaKind::Artist => ext.deezer_artist = Some(deezer),
                MediaKind::Album => ext.deezer_album = Some(deezer),
                MediaKind::Track => ext.deezer_track = Some(deezer),
                _ => {}
            }
            let id = uuid::Uuid::from(&MediaIdRaw {
                kind: kind.clone(),
                external_ids: ext.clone(),
                season: None,
                episode: None,
            });
            Media {
                id,
                title: title.to_string(),
                kind,
                external_ids: ext,
                ..Default::default()
            }
        };

        let mut artist_a = music(MediaKind::Artist, "Adele", "tt4001", 1);
        artist_a
            .save(db)
            .await
            .unwrap();
        let mut artist_z = music(MediaKind::Artist, "Zed", "tt4002", 2);
        artist_z
            .save(db)
            .await
            .unwrap();

        let mut album_21 = music(MediaKind::Album, "21", "tt4003", 3);
        album_21.parent_id = Some(artist_a.id);
        album_21
            .save(db)
            .await
            .unwrap();
        let mut album_z = music(MediaKind::Album, "AlbumZ", "tt4004", 4);
        album_z.parent_id = Some(artist_z.id);
        album_z
            .save(db)
            .await
            .unwrap();

        let mut t1 = music(MediaKind::Track, "Hello", "tt4005", 5);
        t1.parent_id = Some(album_21.id);
        t1.grandparent_id = Some(artist_a.id);
        t1.save(db)
            .await
            .unwrap();
        let mut t2 = music(MediaKind::Track, "Zed Song", "tt4006", 6);
        t2.parent_id = Some(album_z.id);
        t2.grandparent_id = Some(artist_z.id);
        t2.save(db)
            .await
            .unwrap();

        let by_artist = sort_titles(
            db,
            MediaKind::Track,
            api::ItemSortBy::Artist,
            api::SortOrder::Ascending,
        )
        .await;
        assert_eq!(by_artist, vec!["Hello", "Zed Song"]);

        let by_album = sort_titles(
            db,
            MediaKind::Track,
            api::ItemSortBy::Album,
            api::SortOrder::Ascending,
        )
        .await;
        assert_eq!(by_album, vec!["Hello", "Zed Song"]);
    }

    /// PlayCount / IsPlayed / IsUnplayed / IsFavoriteOrLiked sort via correlated
    /// user_media_state lookups and never exclude unplayed items.
    #[tokio::test]
    async fn sort_by_user_data_state() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let uid = uuid::Uuid::new_v4();

        let mut played = media_row(MediaKind::Movie, "Played", "tt6001");
        played
            .save(db)
            .await
            .unwrap();
        let mut unplayed = media_row(MediaKind::Movie, "Unplayed", "tt6002");
        unplayed
            .save(db)
            .await
            .unwrap();
        let mut favorite = media_row(MediaKind::Movie, "Favorite", "tt6003");
        favorite
            .save(db)
            .await
            .unwrap();

        insert_user_state(db, uid, played.id, 3, false).await;
        insert_user_state(db, uid, favorite.id, 0, true).await;
        // unplayed has NO state row — must still appear.

        let by_count = sort_titles_for_user(
            db,
            MediaKind::Movie,
            api::ItemSortBy::PlayCount,
            api::SortOrder::Descending,
            uid,
        )
        .await;
        assert_eq!(by_count[0], "Played");
        assert_eq!(by_count.len(), 3);

        let played_first = sort_titles_for_user(
            db,
            MediaKind::Movie,
            api::ItemSortBy::IsPlayed,
            api::SortOrder::Ascending,
            uid,
        )
        .await;
        assert_eq!(played_first[0], "Played");
        assert!(
            played_first
                .iter()
                .any(|t| t == "Unplayed")
        );

        let unplayed_first = sort_titles_for_user(
            db,
            MediaKind::Movie,
            api::ItemSortBy::IsUnplayed,
            api::SortOrder::Ascending,
            uid,
        )
        .await;
        assert_eq!(unplayed_first[0], "Unplayed");
        assert!(
            unplayed_first
                .iter()
                .any(|t| t == "Played")
        );

        let favs = sort_titles_for_user(
            db,
            MediaKind::Movie,
            api::ItemSortBy::IsFavoriteOrLiked,
            api::SortOrder::Descending,
            uid,
        )
        .await;
        assert_eq!(favs[0], "Favorite");
    }

    /// SeriesSortName sorts episodes by their series (grandparent) title.
    #[tokio::test]
    async fn sort_by_series_sort_name() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        let mut series_a = media_row(MediaKind::Series, "Alpha Show", "tt7001");
        series_a
            .save(db)
            .await
            .unwrap();
        let mut series_z = media_row(MediaKind::Series, "Zulu Show", "tt7002");
        series_z
            .save(db)
            .await
            .unwrap();

        let mk_episode = |title: &str, gp: uuid::Uuid| {
            let mut ep = Media {
                id: uuid::Uuid::new_v4(),
                title: title.to_string(),
                kind: MediaKind::Episode,
                ..Default::default()
            };
            ep.grandparent_id = Some(gp);
            ep.parent_idx = Some(1);
            ep.idx = Some(1);
            ep
        };
        let mut ep_a = mk_episode("Alpha Ep", series_a.id);
        ep_a.save(db)
            .await
            .unwrap();
        let mut ep_z = mk_episode("Zulu Ep", series_z.id);
        ep_z.save(db)
            .await
            .unwrap();

        let titles = sort_titles(
            db,
            MediaKind::Episode,
            api::ItemSortBy::SeriesSortName,
            api::SortOrder::Ascending,
        )
        .await;
        assert_eq!(titles, vec!["Alpha Ep", "Zulu Ep"]);
    }

    /// DateLastContentAdded sorts series by their most recently added episode,
    /// falling back to the series' own created_at.
    #[tokio::test]
    async fn sort_by_date_last_content_added() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let now = chrono::Utc::now().naive_utc();

        // Series with an old created_at (100 days ago) but a brand-new episode (1 day ago)
        // must come first, ahead of series with newer created_at values.
        let mut series_old_new_ep =
            media_row(MediaKind::Series, "Old Series New Ep", "tt8001");
        series_old_new_ep.created_at = now - chrono::Duration::days(100);
        series_old_new_ep
            .save(db)
            .await
            .unwrap();

        // Series with a newer created_at (3 days ago) and no seasons/episodes exercises
        // the series' own created_at fallback.
        let mut series_own_date =
            media_row(MediaKind::Series, "Empty Newer Series", "tt8003");
        series_own_date.created_at = now - chrono::Duration::days(3);
        series_own_date
            .save(db)
            .await
            .unwrap();

        // Series with a newer created_at (2 days ago) but only an old episode (50 days ago)
        // sorts by its episode date rather than its own created_at.
        let mut series_new_old_ep =
            media_row(MediaKind::Series, "Newer Series Old Ep", "tt8004");
        series_new_old_ep.created_at = now - chrono::Duration::days(2);
        series_new_old_ep
            .save(db)
            .await
            .unwrap();

        let mk_episode =
            |title: &str, gp: uuid::Uuid, created: chrono::NaiveDateTime| {
                let mut ep = Media {
                    id: uuid::Uuid::new_v4(),
                    title: title.to_string(),
                    kind: MediaKind::Episode,
                    created_at: created,
                    ..Default::default()
                };
                ep.grandparent_id = Some(gp);
                ep.parent_idx = Some(1);
                ep.idx = Some(1);
                ep
            };

        let mut ep_new = mk_episode(
            "New Ep",
            series_old_new_ep.id,
            now - chrono::Duration::days(1),
        );
        ep_new
            .save(db)
            .await
            .unwrap();

        let mut ep_old = mk_episode(
            "Old Ep",
            series_new_old_ep.id,
            now - chrono::Duration::days(50),
        );
        ep_old
            .save(db)
            .await
            .unwrap();

        let titles = sort_titles(
            db,
            MediaKind::Series,
            api::ItemSortBy::DateLastContentAdded,
            api::SortOrder::Descending,
        )
        .await;
        assert_eq!(
            titles,
            vec![
                "Old Series New Ep",
                "Empty Newer Series",
                "Newer Series Old Ep",
            ]
        );
    }

    /// Verify that SQLite resolves the DateLastContentAdded correlated subquery
    /// via a covering index lookup rather than scanning the media table.
    #[tokio::test]
    async fn sort_by_date_last_content_added_uses_covering_indexes() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        let sql = format!(
            "EXPLAIN QUERY PLAN \
             SELECT media.id FROM media \
             WHERE media.kind = 'series' \
             ORDER BY {DATE_LAST_CONTENT_ADDED_SQL} DESC"
        );
        let plan_rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(&sql)
            .fetch_all(db)
            .await
            .unwrap();

        let details: Vec<&str> = plan_rows
            .iter()
            .map(|r| {
                r.3.as_str()
            })
            .collect();
        let plan_text = details.join("\n");

        assert!(
            details
                .iter()
                .any(|d| {
                    d.contains(
                        "SEARCH c USING COVERING INDEX idx_media_episode_last_added",
                    )
                }),
            "expected covering index lookup on idx_media_episode_last_added, got:\n{plan_text}"
        );
        assert!(
            !details
                .iter()
                .any(|d| d.contains("SCAN c")),
            "unexpected full scan of media c in query plan:\n{plan_text}"
        );
    }

    /// `ItemSortBy::Default` on a manual collection follows the curated order
    /// (media_relations.weight) instead of falling back to title order.
    #[tokio::test]
    async fn sort_by_default_follows_manual_collection_weight() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        let mut collection = Media {
            id: uuid::Uuid::new_v4(),
            title: "Curated".to_string(),
            kind: MediaKind::Collection,
            collection_kind: Some(CollectionKind::Manual),
            ..Default::default()
        };
        collection
            .save(db)
            .await
            .unwrap();

        let mut zebra = media_row(MediaKind::Movie, "Zebra", "tt7001");
        zebra
            .save(db)
            .await
            .unwrap();
        let mut apple = media_row(MediaKind::Movie, "Apple", "tt7002");
        apple
            .save(db)
            .await
            .unwrap();
        let mut mango = media_row(MediaKind::Movie, "Mango", "tt7003");
        mango
            .save(db)
            .await
            .unwrap();

        // Curated order is deliberately not alphabetical: Zebra, Apple, Mango.
        MediaRelation::add_collection_items(
            db,
            &collection.id,
            &[zebra.id, apple.id, mango.id],
        )
        .await
        .unwrap();

        let result = Media::get_by_filter(
            db,
            &MediaFilter {
                parent_id: Some(collection.id),
                parent: Some(collection.clone()),
                sort_by: vec![api::ItemSortBy::Default],
                sort_order: vec![api::SortOrder::Ascending],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let titles: Vec<String> = result
            .records
            .into_iter()
            .map(|m| m.title)
            .collect();
        assert_eq!(titles, vec!["Zebra", "Apple", "Mango"]);
    }

    /// The Albums view excludes Deezer singles/EPs but keeps albums (including
    /// albums without a stored type).
    #[tokio::test]
    async fn album_kinds_filters_release_kinds() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        let album_row =
            |title: &str, imdb: &str, deezer: i64, kind: Option<AlbumKind>| {
                let ext = ExternalIds {
                    imdb: Some(NonEmptyString::try_new(imdb.to_string()).unwrap()),
                    deezer_album: Some(deezer),
                    ..Default::default()
                };
                let id = uuid::Uuid::from(&MediaIdRaw {
                    kind: MediaKind::Album,
                    external_ids: ext.clone(),
                    season: None,
                    episode: None,
                });
                Media {
                    id,
                    title: title.to_string(),
                    kind: MediaKind::Album,
                    album_kind: kind,
                    external_ids: ext,
                    ..Default::default()
                }
            };

        let mut album = album_row("Real Album", "tt9001", 1, Some(AlbumKind::Album));
        album
            .save(db)
            .await
            .unwrap();
        let mut single = album_row("Single", "tt9002", 2, Some(AlbumKind::Single));
        single
            .save(db)
            .await
            .unwrap();
        let mut ep = album_row("EP", "tt9003", 3, Some(AlbumKind::Ep));
        ep.save(db)
            .await
            .unwrap();
        let mut no_type = album_row("No Type", "tt9004", 4, None);
        no_type
            .save(db)
            .await
            .unwrap();

        let fetch_titles = |album_kinds: Option<Vec<AlbumKind>>| async move {
            let result = Media::get_by_filter(
                db,
                &MediaFilter {
                    kind: Some(vec![MediaKind::Album]),
                    album_kinds,
                    sort_by: vec![api::ItemSortBy::SortName],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            result
                .records
                .into_iter()
                .map(|m| m.title)
                .collect::<Vec<_>>()
        };

        let all = fetch_titles(None).await;
        assert_eq!(
            all.len(),
            4,
            "without the filter every album is returned; got {all:?}"
        );

        let filtered = fetch_titles(Some(vec![AlbumKind::Album])).await;
        assert_eq!(filtered, vec!["No Type", "Real Album"]);
    }

    mod widen_external_ids {
        use super::*;
        use crate::integration_test::new_test_server;

        async fn seed(ctx: &crate::AppContext, ids: ExternalIds) -> Uuid {
            let mut m = Media {
                id: Uuid::from(&crate::db::MediaIdRaw {
                    kind: MediaKind::Movie,
                    external_ids: ids.clone(),
                    season: None,
                    episode: None,
                }),
                title: "Heat".into(),
                kind: MediaKind::Movie,
                external_ids: ids,
                ..Default::default()
            };
            m.save(&ctx.db)
                .await
                .unwrap();
            m.id
        }

        async fn stored(ctx: &crate::AppContext, id: &Uuid) -> ExternalIds {
            Media::get_by_id(&ctx.db, id)
                .await
                .unwrap()
                .unwrap()
                .external_ids
        }

        /// Two lookups read the same row and resolve different ids; the second
        /// write used to carry a snapshot that predated the first.
        #[tokio::test]
        async fn a_stale_writer_cannot_erase_what_another_added() {
            let (_s, guard) = new_test_server()
                .await
                .unwrap();
            let ctx = &guard.0;
            let id = seed(
                ctx,
                ExternalIds {
                    imdb: NonEmptyString::try_new("tt0113277".to_string()).ok(),
                    ..Default::default()
                },
            )
            .await;

            Media::widen_external_ids(
                &ctx.db,
                &id,
                &ExternalIds {
                    tmdb: Some(949),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            Media::widen_external_ids(
                &ctx.db,
                &id,
                &ExternalIds {
                    tvdb: Some(468),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

            let ids = stored(ctx, &id).await;
            assert_eq!(ids.tmdb, Some(949), "the earlier write was erased");
            assert_eq!(ids.tvdb, Some(468));
            assert_eq!(
                ids.imdb
                    .map(String::from),
                Some("tt0113277".to_string()),
                "the seeded id was erased"
            );
        }

        #[tokio::test]
        async fn a_stored_id_wins_over_the_patch() {
            let (_s, guard) = new_test_server()
                .await
                .unwrap();
            let ctx = &guard.0;
            let id = seed(
                ctx,
                ExternalIds {
                    imdb: NonEmptyString::try_new("tt0113277".to_string()).ok(),
                    tmdb: Some(949),
                    ..Default::default()
                },
            )
            .await;

            let merged = Media::widen_external_ids(
                &ctx.db,
                &id,
                &ExternalIds {
                    tmdb: Some(1111),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();

            assert_eq!(merged.tmdb, Some(949));
            assert_eq!(
                stored(ctx, &id)
                    .await
                    .tmdb,
                Some(949)
            );
        }

        /// An episode the caller never saved must not fail its delivery.
        #[tokio::test]
        async fn a_row_that_does_not_exist_is_not_an_error() {
            let (_s, guard) = new_test_server()
                .await
                .unwrap();
            let ctx = &guard.0;

            assert!(
                Media::widen_external_ids(
                    &ctx.db,
                    &Uuid::new_v4(),
                    &ExternalIds {
                        tmdb: Some(949),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .is_none()
            );
        }

        /// The other half of the race: a refresh that loaded the row before an
        /// enrichment must not upsert its stale snapshot over the new ids.
        #[tokio::test]
        async fn a_save_does_not_drop_ids_resolved_since_it_loaded() {
            let (_s, guard) = new_test_server()
                .await
                .unwrap();
            let ctx = &guard.0;
            let ids = ExternalIds {
                imdb: NonEmptyString::try_new("tt0113277".to_string()).ok(),
                ..Default::default()
            };
            let id = seed(ctx, ids.clone()).await;

            let mut stale = Media::get_by_id(&ctx.db, &id)
                .await
                .unwrap()
                .unwrap();
            Media::widen_external_ids(
                &ctx.db,
                &id,
                &ExternalIds {
                    tmdb: Some(949),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

            stale.title = "Heat (1995)".into();
            stale
                .save(&ctx.db)
                .await
                .unwrap();

            let after = stored(ctx, &id).await;
            assert_eq!(after.tmdb, Some(949), "the stale save dropped it");
            assert_eq!(
                after
                    .imdb
                    .map(String::from),
                Some("tt0113277".to_string())
            );
        }

        /// A row written before `skip_serializing_none` can hold an explicit
        /// null, which as a merge patch would delete rather than keep.
        #[tokio::test]
        async fn a_stored_null_does_not_delete_the_id_being_added() {
            let (_s, guard) = new_test_server()
                .await
                .unwrap();
            let ctx = &guard.0;
            let id = seed(
                ctx,
                ExternalIds {
                    imdb: NonEmptyString::try_new("tt0113277".to_string()).ok(),
                    ..Default::default()
                },
            )
            .await;
            sqlx::query(
                "UPDATE media \
                 SET external_ids = json('{\"imdb\":\"tt0113277\",\"tmdb\":null}') \
                 WHERE id = ?1",
            )
            .bind(id)
            .execute(&ctx.db)
            .await
            .unwrap();

            let merged = Media::widen_external_ids(
                &ctx.db,
                &id,
                &ExternalIds {
                    tmdb: Some(949),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();

            assert_eq!(merged.tmdb, Some(949));
            assert_eq!(
                stored(ctx, &id)
                    .await
                    .tmdb,
                Some(949)
            );
        }

        /// The `idx_media_ext_*` expression indexes (migration `202609030002`)
        /// make SQLite validate `external_ids` as JSON on every write — it
        /// errors while maintaining the index rather than silently accepting
        /// malformed JSON. `widen_external_ids`'s `json_valid` fallback stays
        /// only to repair rows written before those indexes existed.
        #[tokio::test]
        async fn malformed_external_ids_are_rejected_by_the_db() {
            let (_s, guard) = new_test_server()
                .await
                .unwrap();
            let ctx = &guard.0;
            let id = seed(
                ctx,
                ExternalIds {
                    imdb: NonEmptyString::try_new("tt0113277".to_string()).ok(),
                    ..Default::default()
                },
            )
            .await;

            let err = sqlx::query("UPDATE media SET external_ids = '' WHERE id = ?1")
                .bind(id)
                .execute(&ctx.db)
                .await
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("malformed JSON"),
                "unexpected error: {err}"
            );
        }
    }
    async fn filter_rule_titles(
        db: &sqlx::SqlitePool,
        rule: remux_sdks::remux::FilterRule,
        user_id: uuid::Uuid,
    ) -> Vec<String> {
        let filter = remux_sdks::remux::CollectionFilter {
            groups: vec![remux_sdks::remux::FilterGroup {
                rules: vec![rule],
                match_mode: remux_sdks::remux::FilterMatchMode::All,
            }],
            match_mode: remux_sdks::remux::FilterMatchMode::All,
        };
        Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![MediaKind::Movie]),
                filter_rules: Some(filter),
                user_id: Some(user_id),
                sort_by: vec![api::ItemSortBy::SortName],
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records
        .into_iter()
        .map(|m| m.title)
        .collect()
    }

    #[tokio::test]
    async fn favorite_filter_rule_returns_only_favorited_items() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let uid = uuid::Uuid::new_v4();

        let mut fav = media_row(MediaKind::Movie, "Fav", "tt8880001");
        fav.save(db)
            .await
            .unwrap();
        let mut not_fav = media_row(MediaKind::Movie, "NotFav", "tt8880002");
        not_fav
            .save(db)
            .await
            .unwrap();
        // no_state has no UMS row at all
        let mut no_state = media_row(MediaKind::Movie, "NoState", "tt8880003");
        no_state
            .save(db)
            .await
            .unwrap();

        insert_user_state(db, uid, fav.id, 0, true).await;
        insert_user_state(db, uid, not_fav.id, 0, false).await;

        let titles = filter_rule_titles(
            db,
            remux_sdks::remux::FilterRule::Favorite { value: true },
            uid,
        )
        .await;
        assert_eq!(titles, vec!["Fav"]);
    }

    #[tokio::test]
    async fn favorite_filter_rule_not_favorite_excludes_explicit_and_absent_favorites()
    {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let uid = uuid::Uuid::new_v4();

        let mut fav = media_row(MediaKind::Movie, "Fav", "tt8881001");
        fav.save(db)
            .await
            .unwrap();
        let mut not_fav = media_row(MediaKind::Movie, "NotFav", "tt8881002");
        not_fav
            .save(db)
            .await
            .unwrap();
        let mut no_state = media_row(MediaKind::Movie, "NoState", "tt8881003");
        no_state
            .save(db)
            .await
            .unwrap();

        insert_user_state(db, uid, fav.id, 0, true).await;
        insert_user_state(db, uid, not_fav.id, 0, false).await;

        let mut titles = filter_rule_titles(
            db,
            remux_sdks::remux::FilterRule::Favorite { value: false },
            uid,
        )
        .await;
        titles.sort();
        assert_eq!(titles, vec!["NoState", "NotFav"]);
    }

    #[tokio::test]
    async fn favorite_filter_rule_is_scoped_to_the_requesting_user() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let uid = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();

        let mut item = media_row(MediaKind::Movie, "Item", "tt8882001");
        item.save(db)
            .await
            .unwrap();

        // only the other user has favorited this item
        insert_user_state(db, other, item.id, 0, true).await;

        let titles = filter_rule_titles(
            db,
            remux_sdks::remux::FilterRule::Favorite { value: true },
            uid,
        )
        .await;
        assert!(
            titles.is_empty(),
            "another user's favorite must not bleed through"
        );
    }

    // ── Watchlist filter rule tests ───────────────────────────────────

    async fn put_on_watchlist(
        db: &sqlx::SqlitePool,
        user_id: uuid::Uuid,
        media_id: uuid::Uuid,
    ) {
        sqlx::query(
            "INSERT INTO user_media_state \
             (user_id, media_id, watchlist, watchlisted_at, playback_position) \
             VALUES (?1, ?2, 1, ?3, 0)",
        )
        .bind(user_id)
        .bind(media_id)
        .bind(chrono::Utc::now().naive_utc())
        .execute(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn watchlist_filter_rule_lists_only_the_requesting_users_items() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (uid, other) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());

        let mut mine = media_row(MediaKind::Movie, "Mine", "tt8882001");
        mine.save(db)
            .await
            .unwrap();
        let mut theirs = media_row(MediaKind::Movie, "Theirs", "tt8882002");
        theirs
            .save(db)
            .await
            .unwrap();
        let mut neither = media_row(MediaKind::Movie, "Neither", "tt8882003");
        neither
            .save(db)
            .await
            .unwrap();
        put_on_watchlist(db, uid, mine.id).await;
        put_on_watchlist(db, other, theirs.id).await;

        let on = filter_rule_titles(
            db,
            remux_sdks::remux::FilterRule::Watchlist { value: true },
            uid,
        )
        .await;
        assert_eq!(on, vec!["Mine"], "another user's watchlist must not show");

        let mut off = filter_rule_titles(
            db,
            remux_sdks::remux::FilterRule::Watchlist { value: false },
            uid,
        )
        .await;
        off.sort();
        assert_eq!(
            off,
            vec!["Neither", "Theirs"],
            "items without a row count as not on the watchlist"
        );
    }

    #[tokio::test]
    async fn watchlist_filter_rule_without_a_user_matches_no_ones_list() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let mut item = media_row(MediaKind::Movie, "Listed", "tt8884001");
        item.save(db)
            .await
            .unwrap();
        put_on_watchlist(db, uuid::Uuid::new_v4(), item.id).await;

        let titles = |value| {
            let filter = remux_sdks::remux::CollectionFilter {
                groups: vec![remux_sdks::remux::FilterGroup {
                    rules: vec![remux_sdks::remux::FilterRule::Watchlist { value }],
                    match_mode: remux_sdks::remux::FilterMatchMode::All,
                }],
                match_mode: remux_sdks::remux::FilterMatchMode::All,
            };
            async move {
                Media::get_by_filter(
                    db,
                    &MediaFilter {
                        kind: Some(vec![MediaKind::Movie]),
                        filter_rules: Some(filter),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .records
                .into_iter()
                .map(|m| m.title)
                .collect::<Vec<_>>()
            }
        };
        assert!(
            titles(true)
                .await
                .is_empty(),
            "another user's watchlist must not stand in for no user"
        );
        assert_eq!(titles(false).await, vec!["Listed"]);
    }

    /// The migration seeds one smart collection of the requesting user's own
    /// watchlist, listing movies and series.
    #[tokio::test]
    async fn the_seeded_watchlist_collection_lists_each_users_own_watchlist() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let id = uuid::Uuid::parse_str("a1b2c3d4-0000-4000-8000-000000000004").unwrap();
        let collection = Media::get_by_id(db, &id)
            .await
            .unwrap()
            .expect("seeded watchlist collection");
        assert_eq!(collection.title, "Watchlist");
        assert_eq!(collection.kind, MediaKind::Collection);
        assert_eq!(collection.collection_kind, Some(CollectionKind::Smart));
        assert_eq!(
            collection.collection_media_kind,
            Some(CollectionMediaKind::Mixed)
        );
        assert!(collection.promoted, "a library view of its own");

        let (uid, other) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let mut film = media_row(MediaKind::Movie, "Film", "tt8883001");
        film.save(db)
            .await
            .unwrap();
        let mut show = media_row(MediaKind::Series, "Show", "tt8883002");
        show.save(db)
            .await
            .unwrap();
        put_on_watchlist(db, uid, film.id).await;
        put_on_watchlist(db, uid, show.id).await;
        put_on_watchlist(db, other, film.id).await;

        let members = |user_id| {
            let filter = MediaFilter {
                kind: collection
                    .collection_media_kind
                    .as_ref()
                    .map(CollectionMediaKind::media_kinds),
                filter_rules: collection
                    .parse_smart_filter()
                    .cloned(),
                user_id: Some(user_id),
                sort_by: vec![api::ItemSortBy::SortName],
                ..Default::default()
            };
            async move {
                Media::get_by_filter(db, &filter)
                    .await
                    .unwrap()
                    .records
                    .into_iter()
                    .map(|m| m.title)
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(members(uid).await, vec!["Film", "Show"]);
        assert_eq!(members(other).await, vec!["Film"]);
        assert!(
            members(uuid::Uuid::new_v4())
                .await
                .is_empty()
        );
    }

    /// A `ForYou` rule with `dimension` and every other field defaulted.
    fn for_you(
        dimension: remux_sdks::remux::ForYouDimension,
    ) -> remux_sdks::remux::FilterRule {
        remux_sdks::remux::FilterRule::ForYou {
            dimension,
            seeds: None,
            window_days: None,
            top_attributes: None,
            max_share: None,
            min_overlap: None,
            limit: None,
            fill_with_genres: None,
        }
    }

    /// A `ForYou` rule for the small test library: any share and one
    /// attribute in common are enough.
    fn for_you_loose(
        dimension: remux_sdks::remux::ForYouDimension,
    ) -> remux_sdks::remux::FilterRule {
        let remux_sdks::remux::FilterRule::ForYou { dimension, .. } =
            for_you(dimension)
        else {
            unreachable!()
        };
        remux_sdks::remux::FilterRule::ForYou {
            dimension,
            seeds: None,
            window_days: None,
            top_attributes: None,
            max_share: Some(1.0),
            min_overlap: Some(1),
            limit: None,
            fill_with_genres: None,
        }
    }

    /// Library for the `ForYou` tests. The user played the movie "Seen"
    /// (genre Noir, top-billed actor Lead, bit-part actor Extra, director
    /// Auteur, writer Scribe, studio Lot) and an episode of the series
    /// "Watched Show" (created by Maker). Each "<X> Match" title shares one
    /// attribute with those plays; "Played Match" shares all of them but was
    /// played; "Unrelated" shares nothing.
    async fn for_you_library(
        db: &sqlx::SqlitePool,
    ) -> (uuid::Uuid, HashMap<&'static str, uuid::Uuid>) {
        let mut ids = HashMap::new();
        for (kind, name) in [
            (MediaKind::Genre, "Noir"),
            (MediaKind::Studio, "Lot"),
            (MediaKind::Person, "Lead"),
            (MediaKind::Person, "Extra"),
            (MediaKind::Person, "Auteur"),
            (MediaKind::Person, "Scribe"),
            (MediaKind::Person, "Maker"),
        ] {
            let mut m = Media {
                kind,
                title: name.into(),
                ..Default::default()
            };
            m.save(db)
                .await
                .unwrap();
            ids.insert(name, m.id);
        }
        type Link = (&'static str, Option<RelationRole>, Option<i64>);
        let seen: Vec<Link> = vec![
            ("Noir", None, None),
            ("Lot", None, None),
            ("Lead", Some(RelationRole::Actor), Some(0)),
            ("Extra", Some(RelationRole::Actor), Some(9)),
            ("Auteur", Some(RelationRole::Director), None),
            ("Scribe", Some(RelationRole::Writer), None),
        ];
        let titles: Vec<(MediaKind, &'static str, Vec<Link>)> = vec![
            (MediaKind::Movie, "Seen", seen.clone()),
            (MediaKind::Movie, "Played Match", seen.clone()),
            // Genre mode also needs a person in common: the lead here.
            (
                MediaKind::Movie,
                "Genre Match",
                vec![
                    ("Noir", None, None),
                    ("Lead", Some(RelationRole::Actor), Some(1)),
                ],
            ),
            (MediaKind::Movie, "Genre Only", vec![("Noir", None, None)]),
            (MediaKind::Movie, "Studio Match", vec![("Lot", None, None)]),
            (
                MediaKind::Movie,
                "Actor Match",
                vec![("Lead", Some(RelationRole::Actor), Some(3))],
            ),
            (
                MediaKind::Movie,
                "Bit Part Match",
                vec![("Extra", Some(RelationRole::Actor), Some(0))],
            ),
            (
                MediaKind::Movie,
                "Director Match",
                vec![("Auteur", Some(RelationRole::Director), None)],
            ),
            (
                MediaKind::Movie,
                "Writer Match",
                vec![("Scribe", Some(RelationRole::Writer), None)],
            ),
            (MediaKind::Movie, "Unrelated", vec![]),
            (
                MediaKind::Series,
                "Watched Show",
                vec![("Maker", Some(RelationRole::Creator), None)],
            ),
            (
                MediaKind::Series,
                "Creator Match",
                vec![("Maker", Some(RelationRole::Creator), None)],
            ),
            // A movie by the series' creator is not offered for a series play.
            (
                MediaKind::Movie,
                "Maker Movie",
                vec![("Maker", Some(RelationRole::Director), None)],
            ),
        ];
        let mut links = vec![];
        for (i, (kind, title, title_links)) in titles
            .into_iter()
            .enumerate()
        {
            let mut m = media_row(kind, title, &format!("tt77740{i:02}"));
            m.certification_age = Some(7);
            m.save(db)
                .await
                .unwrap();
            ids.insert(title, m.id);
            links.extend(
                title_links
                    .into_iter()
                    .map(|(to, role, weight)| MediaRelation {
                        left_media_id: m.id,
                        right_media_id: ids[to],
                        role,
                        weight,
                        ..Default::default()
                    }),
            );
        }
        MediaRelation::upsert(db, &links)
            .await
            .unwrap();
        let mut episode = media_row(MediaKind::Episode, "Pilot", "tt7774099");
        episode.parent_id = Some(ids["Watched Show"]);
        episode.grandparent_id = Some(ids["Watched Show"]);
        episode.parent_idx = Some(1);
        episode.idx = Some(1);
        episode
            .save(db)
            .await
            .unwrap();

        let uid = uuid::Uuid::new_v4();
        insert_user_state(db, uid, ids["Seen"], 1, false).await;
        insert_user_state(db, uid, ids["Played Match"], 1, false).await;
        insert_user_state(db, uid, episode.id, 1, false).await;
        (uid, ids)
    }

    /// Titles of movies and series matching `rules` for `user_id`, by name
    /// unless `tweak` changes the sort.
    async fn titles_matching(
        db: &sqlx::SqlitePool,
        rules: Vec<remux_sdks::remux::FilterRule>,
        user_id: Option<uuid::Uuid>,
        tweak: impl FnOnce(&mut MediaFilter),
    ) -> Vec<String> {
        let mut filter = MediaFilter {
            kind: Some(vec![MediaKind::Movie, MediaKind::Series]),
            filter_rules: Some(remux_sdks::remux::CollectionFilter {
                groups: vec![remux_sdks::remux::FilterGroup {
                    rules,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            user_id,
            sort_by: vec![api::ItemSortBy::SortName],
            ..Default::default()
        };
        tweak(&mut filter);
        Media::get_by_filter(db, &filter)
            .await
            .unwrap()
            .records
            .into_iter()
            .map(|m| m.title)
            .collect()
    }

    /// Each dimension recommends the titles sharing that kind of attribute
    /// with the user's plays: top-billed actors only, directors plus series
    /// creators, genres only alongside one of the user's actors or
    /// directors, and movies for movie plays, series for series plays.
    #[tokio::test]
    async fn for_you_matches_each_dimension() {
        use remux_sdks::remux::ForYouDimension as D;
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (uid, _) = for_you_library(db).await;
        for (dimension, expected) in [
            (D::Genre, vec!["Genre Match"]),
            (D::Actor, vec!["Actor Match", "Genre Match"]),
            (D::Director, vec!["Creator Match", "Director Match"]),
            (D::Writer, vec!["Writer Match"]),
            (D::Studio, vec!["Studio Match"]),
            (
                D::Mixed,
                vec![
                    "Actor Match",
                    "Creator Match",
                    "Director Match",
                    "Genre Match",
                    "Writer Match",
                ],
            ),
        ] {
            assert_eq!(
                titles_matching(db, vec![for_you_loose(dimension)], Some(uid), |_| {})
                    .await,
                expected,
                "{dimension:?}"
            );
        }
    }

    /// Mixed mode blends the dimensions: a title needs a person in common
    /// and ranks by everything it shares, so one sharing a genre, the
    /// studio, the director and the writer ranks above one sharing a genre
    /// and the lead, which ranks above those sharing one person. A genre
    /// and the studio without a person aren't enough, and nothing the user
    /// played is offered.
    #[tokio::test]
    async fn for_you_mixed_blends_dimensions_by_weighted_overlap() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (uid, ids) = for_you_library(db).await;
        let mut links = vec![];
        for (i, (title, shared)) in [
            (
                "Blend Match",
                vec![
                    ("Noir", None),
                    ("Lot", None),
                    ("Auteur", Some(RelationRole::Director)),
                    ("Scribe", Some(RelationRole::Writer)),
                ],
            ),
            ("Genre Studio", vec![("Noir", None), ("Lot", None)]),
        ]
        .into_iter()
        .enumerate()
        {
            let mut m = media_row(MediaKind::Movie, title, &format!("tt77741{i:02}"));
            m.save(db)
                .await
                .unwrap();
            links.extend(
                shared
                    .into_iter()
                    .map(|(to, role)| MediaRelation {
                        left_media_id: m.id,
                        right_media_id: ids[to],
                        role,
                        ..Default::default()
                    }),
            );
        }
        MediaRelation::upsert(db, &links)
            .await
            .unwrap();
        let mixed = remux_sdks::remux::FilterRule::ForYou {
            dimension: remux_sdks::remux::ForYouDimension::Mixed,
            seeds: None,
            window_days: None,
            top_attributes: None,
            max_share: Some(1.0),
            min_overlap: None,
            limit: None,
            fill_with_genres: None,
        };
        let mut titles = titles_matching(db, vec![mixed], Some(uid), |f| {
            f.kind = Some(vec![MediaKind::Movie]);
            f.sort_by = vec![api::ItemSortBy::SimilarityScore];
        })
        .await;
        assert_eq!(titles[..2], ["Blend Match", "Genre Match"], "{titles:?}");
        // The single-person matches tie, so their order is by id.
        titles[2..].sort();
        assert_eq!(
            titles[2..],
            ["Actor Match", "Director Match", "Writer Match"]
        );
    }

    /// A mixed `ForYou` rule for the small test library, with
    /// `fill_with_genres` and `limit` set.
    fn for_you_mixed_fill(
        fill_with_genres: Option<bool>,
        limit: Option<u32>,
    ) -> remux_sdks::remux::FilterRule {
        let remux_sdks::remux::FilterRule::ForYou { dimension, .. } =
            for_you_loose(remux_sdks::remux::ForYouDimension::Mixed)
        else {
            unreachable!()
        };
        remux_sdks::remux::FilterRule::ForYou {
            dimension,
            seeds: None,
            window_days: None,
            top_attributes: None,
            max_share: Some(1.0),
            min_overlap: Some(1),
            limit,
            fill_with_genres,
        }
    }

    /// Movies that share only the genre of the user's play, which no person
    /// match needs: three well rated ones, and a played one, besides the library's own
    /// "Genre Only".
    async fn for_you_genre_only_movies(
        db: &sqlx::SqlitePool,
        ids: &HashMap<&'static str, uuid::Uuid>,
        uid: uuid::Uuid,
    ) {
        let mut links = vec![];
        for (i, (title, rating)) in [
            ("Fill A", 10.0),
            ("Fill B", 9.0),
            ("Fill C", 8.0),
            ("Fill Played", 10.0),
        ]
        .into_iter()
        .enumerate()
        {
            let mut m = media_row(MediaKind::Movie, title, &format!("tt77742{i:02}"));
            m.rating_audience = Some(rating);
            m.save(db)
                .await
                .unwrap();
            links.push(MediaRelation {
                left_media_id: m.id,
                right_media_id: ids["Noir"],
                ..Default::default()
            });
            if title == "Fill Played" {
                insert_user_state(db, uid, m.id, 1, false).await;
            }
        }
        MediaRelation::upsert(db, &links)
            .await
            .unwrap();
    }

    /// Movies of a mixed row, in rank order.
    async fn mixed_row(
        db: &sqlx::SqlitePool,
        uid: uuid::Uuid,
        rule: remux_sdks::remux::FilterRule,
    ) -> Vec<String> {
        titles_matching(db, vec![rule], Some(uid), |f| {
            f.kind = Some(vec![MediaKind::Movie]);
            f.sort_by = vec![api::ItemSortBy::SimilarityScore];
        })
        .await
    }

    /// The fill is off unless asked for: a mixed row lists the person
    /// matches only, however many genre matches there are.
    #[tokio::test]
    async fn for_you_fill_is_off_by_default() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (uid, ids) = for_you_library(db).await;
        for_you_genre_only_movies(db, &ids, uid).await;
        for rule in [
            for_you_mixed_fill(None, None),
            for_you_mixed_fill(Some(false), None),
        ] {
            let mut row = mixed_row(db, uid, rule).await;
            row.sort();
            assert_eq!(
                row,
                [
                    "Actor Match",
                    "Director Match",
                    "Genre Match",
                    "Writer Match"
                ]
            );
        }
    }

    /// With the fill on, genre matches follow the person matches, even a
    /// better rated one after a worse rated person match, best first, and
    /// without what was played.
    #[tokio::test]
    async fn for_you_fill_ranks_below_person_matches() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (uid, ids) = for_you_library(db).await;
        for_you_genre_only_movies(db, &ids, uid).await;
        let off = mixed_row(db, uid, for_you_mixed_fill(None, None)).await;
        let on = mixed_row(db, uid, for_you_mixed_fill(Some(true), None)).await;
        assert_eq!(on.len(), off.len() + 4, "{on:?}");
        // The person matches keep their place and order at the top.
        assert_eq!(on[..off.len()], off[..]);
        assert_eq!(
            on[off.len()..],
            ["Fill A", "Fill B", "Fill C", "Genre Only"]
        );
    }

    /// The fill only tops a row up to `limit`: a row the person matches
    /// already fill is unchanged, a longer one stops at the limit, and a
    /// `limit` of 0 keeps every match.
    #[tokio::test]
    async fn for_you_fill_stops_at_the_row_limit() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (uid, ids) = for_you_library(db).await;
        for_you_genre_only_movies(db, &ids, uid).await;
        let off = mixed_row(db, uid, for_you_mixed_fill(None, None)).await;
        assert_eq!(off.len(), 4);
        for (limit, len) in [(Some(2), 2), (Some(4), 4), (Some(6), 6), (Some(0), 8)] {
            let row = mixed_row(db, uid, for_you_mixed_fill(Some(true), limit)).await;
            assert_eq!(row.len(), len, "limit {limit:?}: {row:?}");
            let kept = row
                .len()
                .min(off.len());
            assert_eq!(row[..kept], off[..kept], "limit {limit:?}");
        }
    }

    /// The fill is a mixed-mode option: other dimensions ignore it.
    #[test]
    fn for_you_fill_is_mixed_only() {
        use remux_sdks::remux::ForYouDimension as D;
        let params = |dimension, fill| {
            let mut rule = for_you_mixed_fill(fill, None);
            if let remux_sdks::remux::FilterRule::ForYou { dimension: d, .. } =
                &mut rule
            {
                *d = dimension;
            }
            ForYouParams::from_rule(&rule)
                .unwrap()
                .fill_with_genres
        };
        assert!(!params(D::Mixed, None));
        assert!(params(D::Mixed, Some(true)));
        assert!(!params(D::Genre, Some(true)));
        assert!(!params(D::Actor, Some(true)));
    }

    /// Without a requesting user a `ForYou` rule matches nothing, and a user
    /// with no plays gets nothing either.
    #[tokio::test]
    async fn for_you_without_a_user_or_plays_matches_nothing() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        for_you_library(db).await;
        let rule = || vec![for_you_loose(remux_sdks::remux::ForYouDimension::Genre)];
        assert!(
            titles_matching(db, rule(), None, |_| {})
                .await
                .is_empty()
        );
        assert!(
            titles_matching(db, rule(), Some(uuid::Uuid::new_v4()), |_| {})
                .await
                .is_empty()
        );
    }

    /// The user's restrictions apply inside the ranking, so a title they may
    /// not see doesn't take one of the `limit` slots, and the
    /// `SimilarityScore` sort lists the matches best first.
    #[tokio::test]
    async fn for_you_ranks_after_the_policy() {
        use remux_sdks::remux::ForYouDimension as D;
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (uid, ids) = for_you_library(db).await;
        // "Close Match" shares the writer like "Writer Match" but is rated
        // higher, so it ranks first; it is also rated 18.
        let mut close = media_row(MediaKind::Movie, "Close Match", "tt7774098");
        close.certification_age = Some(18);
        close.rating_audience = Some(9.0);
        close
            .save(db)
            .await
            .unwrap();
        MediaRelation::upsert(
            db,
            &[MediaRelation {
                left_media_id: close.id,
                right_media_id: ids["Scribe"],
                role: Some(RelationRole::Writer),
                ..Default::default()
            }],
        )
        .await
        .unwrap();
        let writer = |limit| remux_sdks::remux::FilterRule::ForYou {
            dimension: D::Writer,
            seeds: None,
            window_days: None,
            top_attributes: None,
            max_share: Some(1.0),
            min_overlap: None,
            limit,
            fill_with_genres: None,
        };
        let ranked =
            |f: &mut MediaFilter| f.sort_by = vec![api::ItemSortBy::SimilarityScore];
        assert_eq!(
            titles_matching(db, vec![writer(None)], Some(uid), ranked).await,
            vec!["Close Match", "Writer Match"]
        );
        assert_eq!(
            titles_matching(db, vec![writer(Some(1))], Some(uid), ranked).await,
            vec!["Close Match"]
        );
        assert_eq!(
            titles_matching(db, vec![writer(Some(1))], Some(uid), |f| {
                ranked(f);
                f.max_parental_rating = Some(12);
            })
            .await,
            vec!["Writer Match"]
        );
    }

    /// Nothing the user played is recommended, and an episode play counts
    /// as its series ("Watched Show" shares its creator with the seed).
    #[tokio::test]
    async fn for_you_leaves_out_what_was_played() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (uid, _) = for_you_library(db).await;
        for dimension in [
            remux_sdks::remux::ForYouDimension::Genre,
            remux_sdks::remux::ForYouDimension::Director,
            remux_sdks::remux::ForYouDimension::Mixed,
        ] {
            let titles =
                titles_matching(db, vec![for_you_loose(dimension)], Some(uid), |_| {})
                    .await;
            for played in ["Seen", "Played Match", "Watched Show"] {
                assert!(
                    !titles.contains(&played.to_string()),
                    "{dimension:?}: {titles:?}"
                );
            }
        }
    }

    /// A smart collection with a `ForYou` rule is listed for a user it has
    /// items for, even when empty collections are hidden (the emptiness
    /// check only asks whether the user has a seed), and hidden for one
    /// with no plays.
    #[tokio::test]
    async fn for_you_collections_are_listed_when_they_have_items() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (uid, _) = for_you_library(db).await;
        let now = Utc::now().naive_utc();
        let mut c = Media {
            title: "More for you".into(),
            kind: MediaKind::Collection,
            collection_kind: Some(CollectionKind::Smart),
            collection_media_kind: Some(CollectionMediaKind::Movie),
            collection_smart_filter: Some(remux_sdks::remux::CollectionFilter {
                groups: vec![remux_sdks::remux::FilterGroup {
                    rules: vec![for_you_loose(
                        remux_sdks::remux::ForYouDimension::Genre,
                    )],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            promoted: true,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        c.save(db)
            .await
            .unwrap();
        let listed = |user| async move {
            Media::get_by_filter(
                db,
                &MediaFilter {
                    kind: Some(vec![MediaKind::Collection]),
                    promoted: Some(true),
                    exclude_childless: true,
                    user_id: Some(user),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .records
            .iter()
            .any(|m| m.title == "More for you")
        };
        assert!(listed(uid).await);
        assert!(!listed(uuid::Uuid::new_v4()).await);
    }

    /// A seed is a play in the window or a favorite the user liked above the
    /// floor: a new user, a disliked play and a play older than the window
    /// have none; a favorite or a longer window gives one.
    #[tokio::test]
    async fn for_you_has_seed_needs_a_liked_recent_play_or_favorite() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (uid, ids) = for_you_library(db).await;
        let rules = |window_days| remux_sdks::remux::CollectionFilter {
            groups: vec![remux_sdks::remux::FilterGroup {
                rules: vec![remux_sdks::remux::FilterRule::ForYou {
                    dimension: remux_sdks::remux::ForYouDimension::Genre,
                    seeds: None,
                    window_days,
                    top_attributes: None,
                    max_share: None,
                    min_overlap: None,
                    limit: None,
                    fill_with_genres: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let has_seed = |user, window_days| {
            let rules = rules(window_days);
            async move {
                for_you_has_seed(db, &user, &rules)
                    .await
                    .unwrap()
            }
        };
        assert!(has_seed(uid, None).await);
        assert!(!has_seed(uuid::Uuid::new_v4(), None).await);
        // Without a ForYou rule there is nothing to seed.
        assert!(
            !for_you_has_seed(
                db,
                &uid,
                &remux_sdks::remux::CollectionFilter::default()
            )
            .await
            .unwrap()
        );

        // A play the user rated 3 counts nothing.
        let other = uuid::Uuid::new_v4();
        insert_user_state(db, other, ids["Seen"], 1, false).await;
        sqlx::query("UPDATE user_media_state SET rating = 3 WHERE user_id = ?")
            .bind(other)
            .execute(db)
            .await
            .unwrap();
        assert!(!has_seed(other, None).await);
        // A favorite does, played or not.
        insert_user_state(db, other, ids["Unrelated"], 0, true).await;
        assert!(has_seed(other, None).await);

        // A play 400 days ago is outside the default 365-day window.
        let old = uuid::Uuid::new_v4();
        insert_user_state(db, old, ids["Seen"], 1, false).await;
        sqlx::query("UPDATE user_media_state SET played_at = ? WHERE user_id = ?")
            .bind(Utc::now().naive_utc() - Duration::days(400))
            .bind(old)
            .execute(db)
            .await
            .unwrap();
        assert!(!has_seed(old, None).await);
        assert!(has_seed(old, Some(500)).await);
    }

    /// An attribute's weight is the summed weight of the plays carrying it
    /// times its squared rarity `ln((N + 1) / n)²`; one on more than
    /// `max_share` of the titles, on the play alone, or only on plays that
    /// count nothing is dropped, and only the `top` strongest are kept.
    #[test]
    fn for_you_taste_weighs_plays_and_rarity() {
        let [rare, common, everywhere, only_seed, twice, disliked] =
            [1u128, 2, 3, 4, 5, 6].map(uuid::Uuid::from_u128);
        let counts = HashMap::from([
            (rare, 2),
            (common, 20),
            (everywhere, 60),
            (only_seed, 1),
            (twice, 2),
            (disliked, 2),
        ]);
        let seeds = [
            (1.0, rare),
            (1.0, common),
            (1.0, everywhere),
            (1.0, only_seed),
            (0.25, twice),
            (0.25, twice),
            (0.0, disliked),
        ];
        let taste = for_you_taste(&seeds, &counts, 100, 10, 0.25);
        let r2 = |n: f64| {
            (101.0 / n)
                .ln()
                .powi(2)
        };
        let expected = [(rare, r2(2.0)), (twice, 0.5 * r2(2.0)), (common, r2(20.0))];
        assert_eq!(taste.len(), expected.len(), "{taste:?}");
        for ((id, w), (eid, ew)) in taste
            .iter()
            .zip(expected)
        {
            assert_eq!(*id, eid);
            assert!((w - ew).abs() < 1e-9, "{w} != {ew}");
        }
        // Raising max_share keeps the attribute on 60% of the library, and
        // `top` cuts the list.
        let taste = for_you_taste(&seeds, &counts, 100, 2, 1.0);
        assert_eq!(
            taste
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>(),
            vec![rare, twice]
        );
        assert!(
            for_you_taste(&seeds, &counts, 100, 10, 1.0)
                .iter()
                .any(|(id, _)| *id == everywhere)
        );
    }

    /// A play counts by how much the user liked it (their rating over the
    /// title's), doubled for a favorite, times how much of it they watched;
    /// 4 or less counts nothing.
    #[test]
    fn for_you_seed_weight_follows_the_user() {
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(close(for_you_seed_weight(None, 8.0, false, 1.0), 1.0));
        assert!(close(for_you_seed_weight(None, 4.9, false, 1.0), 0.225));
        assert!(close(for_you_seed_weight(None, 3.0, true, 1.0), 0.0));
        // The user's own rating wins over the title's, either way.
        assert!(close(for_you_seed_weight(Some(10.0), 4.9, false, 1.0), 1.5));
        assert!(close(for_you_seed_weight(Some(2.0), 8.6, false, 1.0), 0.0));
        assert!(close(for_you_seed_weight(None, 8.0, true, 1.0), 2.0));
        assert!(close(for_you_seed_weight(None, 8.0, false, 0.1), 0.1));
    }

    /// The rating `ForYou` ranks by: 0 or missing is unknown (the prior),
    /// and a rating with few votes is pulled towards the prior.
    #[tokio::test]
    async fn for_you_rating_weighs_votes_and_reads_zero_as_unknown() {
        let db = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap();
        let rating = |audience: f64, critic: Option<f64>, votes: Option<i64>| {
            let db = db.clone();
            async move {
                let ratings = votes
                    .map(|v| format!(r#"{{"tmdb":{{"score":1,"vote_count":{v}}}}}"#));
                sqlx::query_scalar::<_, f64>(&format!(
                    "SELECT {} FROM (SELECT ? AS rating_audience, ? AS rating_critic, \
                     ? AS external_ratings) m",
                    for_you_rating_sql("m")
                ))
                .bind(audience)
                .bind(critic)
                .bind(ratings)
                .fetch_one(&db)
                .await
                .unwrap()
            }
        };
        let close = |a: f64, b: f64| (a - b).abs() < 1e-6;
        assert!(close(
            rating(0.0, None, Some(5000)).await,
            FOR_YOU_PRIOR_RATING
        ));
        assert!(close(
            rating(0.0, Some(80.0), None).await,
            (8.0 + 6.5) / 2.0
        ));
        assert!(close(
            rating(3.0, None, Some(0)).await,
            FOR_YOU_PRIOR_RATING
        ));
        assert!(close(rating(3.0, None, None).await, (3.0 + 6.5) / 2.0));
        let many = rating(3.0, None, Some(9900)).await;
        assert!(close(many, (3.0 * 9900.0 + 650.0) / 10000.0), "{many}");
    }

    /// One weakly rated watch no longer takes over a row. The newest play,
    /// rated 4.9, is by "Hack"; an older one, rated 8.6, by "Master". Both
    /// directors made three more films, Hack's rated lower, and Hack's
    /// worst (2.9) lands last. The newest play, which the user ignored,
    /// counts nothing; a favorite played years ago, outside the window,
    /// still seeds and counts double.
    #[tokio::test]
    async fn for_you_weak_watch_does_not_dominate() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let mut ids = HashMap::new();
        for name in ["Hack", "Master", "Shunned", "Old Love"] {
            let mut m = Media {
                kind: MediaKind::Person,
                title: name.into(),
                ..Default::default()
            };
            m.save(db)
                .await
                .unwrap();
            ids.insert(name, m.id);
        }
        let films: [(&str, &str, f64); 14] = [
            ("Weak Seed", "Hack", 4.9),
            ("Hack 1", "Hack", 5.6),
            ("Hack 2", "Hack", 5.4),
            ("Hack Flop", "Hack", 2.9),
            ("Strong Seed", "Master", 8.6),
            ("Master 1", "Master", 7.9),
            ("Master 2", "Master", 7.5),
            ("Master 3", "Master", 7.7),
            ("Ignored Seed", "Shunned", 9.0),
            ("Shunned 1", "Shunned", 9.0),
            ("Shunned 2", "Shunned", 9.0),
            ("Old Favorite", "Old Love", 8.0),
            ("Old Love 1", "Old Love", 6.0),
            ("Old Love 2", "Old Love", 5.8),
        ];
        let mut links = vec![];
        for (i, (title, director, rating)) in films
            .into_iter()
            .enumerate()
        {
            let mut m = media_row(MediaKind::Movie, title, &format!("tt77750{i:02}"));
            m.rating_audience = Some(rating);
            m.save(db)
                .await
                .unwrap();
            ids.insert(title, m.id);
            links.push(MediaRelation {
                left_media_id: m.id,
                right_media_id: ids[director],
                role: Some(RelationRole::Director),
                ..Default::default()
            });
        }
        MediaRelation::upsert(db, &links)
            .await
            .unwrap();
        let uid = uuid::Uuid::new_v4();
        let now = Utc::now().naive_utc();
        for (title, days_ago, favorite, ignored) in [
            ("Ignored Seed", 0, false, true),
            ("Weak Seed", 1, false, false),
            ("Strong Seed", 2, false, false),
            ("Old Favorite", 900, true, false),
        ] {
            sqlx::query(
                "INSERT INTO user_media_state \
                 (user_id, media_id, favorite, ignored, play_count, played_at, playback_position) \
                 VALUES (?, ?, ?, ?, 1, ?, 0)",
            )
            .bind(uid)
            .bind(ids[title])
            .bind(favorite)
            .bind(ignored)
            .bind(now - Duration::days(days_ago))
            .execute(db)
            .await
            .unwrap();
        }
        let ranked = titles_matching(
            db,
            vec![for_you_loose(remux_sdks::remux::ForYouDimension::Director)],
            Some(uid),
            |f| f.sort_by = vec![api::ItemSortBy::SimilarityScore],
        )
        .await;
        assert_eq!(
            ranked,
            vec![
                "Old Love 1",
                "Old Love 2",
                "Master 1",
                "Master 3",
                "Master 2",
                "Hack 1",
                "Hack 2",
                "Hack Flop"
            ]
        );
    }

    /// Equal scores order by popularity, then by id, never by title.
    #[test]
    fn for_you_ties_break_on_popularity_then_id() {
        let hit = |id: u128, score: f64, popularity: f64| ForYouHit {
            id: uuid::Uuid::from_u128(id),
            score,
            popularity,
        };
        let mut hits = vec![
            hit(3, 1.0, 5.0),
            hit(2, 1.0, 5.0),
            hit(1, 1.0, 9.0),
            hit(9, 2.0, 0.0),
        ];
        sort_for_you_hits(&mut hits);
        assert_eq!(
            hits.iter()
                .map(|h| h
                    .id
                    .as_u128())
                .collect::<Vec<_>>(),
            vec![9, 1, 2, 3]
        );
    }

    /// A `RecentSeed` rule.
    fn recent_seed(
        seed: remux_sdks::remux::RecentSeedKind,
        index: u32,
        name: Option<&str>,
        min_overlap: Option<u32>,
    ) -> remux_sdks::remux::FilterRule {
        remux_sdks::remux::FilterRule::RecentSeed {
            seed,
            index: Some(index),
            of_title: None,
            name: name.map(str::to_string),
            window_days: None,
            min_overlap,
            limit: None,
            fill_with_partial_matches: None,
        }
    }

    /// Library for the `RecentSeed` tests. "Seen" has genre Noir, top-billed
    /// actor Lead, director Auteur and studio Lot (on no other title, so
    /// dropped); "Close" and "Rated 18" share all three, "Auteur Film" two,
    /// "Lead Only" one, and "Played Too" two. Twenty "Filler" movies keep
    /// each attribute under a quarter of the movies. The series "Show" has
    /// an episode "Pilot".
    ///
    /// User A played "Seen" a day ago, "Pilot" two days ago and "Played Too"
    /// a month ago; user B played "Pilot" a day ago and "Lead Only" two days
    /// ago.
    async fn recent_seed_library(
        db: &sqlx::SqlitePool,
    ) -> (uuid::Uuid, uuid::Uuid, HashMap<String, uuid::Uuid>) {
        let mut ids: HashMap<String, uuid::Uuid> = HashMap::new();
        for (kind, name) in [
            (MediaKind::Genre, "Noir"),
            (MediaKind::Genre, "Drama"),
            (MediaKind::Studio, "Lot"),
            (MediaKind::Person, "Lead"),
            (MediaKind::Person, "Auteur"),
        ] {
            let mut m = Media {
                kind,
                title: name.into(),
                ..Default::default()
            };
            m.save(db)
                .await
                .unwrap();
            ids.insert(name.into(), m.id);
        }
        let lead = ("Lead", Some(RelationRole::Actor), Some(0));
        let auteur = ("Auteur", Some(RelationRole::Director), None);
        let noir = ("Noir", None, None);
        type Link = (&'static str, Option<RelationRole>, Option<i64>);
        let mut titles: Vec<(MediaKind, String, Vec<Link>)> = vec![
            (
                MediaKind::Movie,
                "Seen".into(),
                vec![noir, lead, auteur, ("Lot", None, None)],
            ),
            (MediaKind::Movie, "Close".into(), vec![noir, lead, auteur]),
            (
                MediaKind::Movie,
                "Rated 18".into(),
                vec![noir, lead, auteur],
            ),
            (MediaKind::Movie, "Auteur Film".into(), vec![noir, auteur]),
            (MediaKind::Movie, "Lead Only".into(), vec![lead]),
            (MediaKind::Movie, "Played Too".into(), vec![lead, auteur]),
            (MediaKind::Series, "Show".into(), vec![]),
        ];
        for i in 0..20 {
            titles.push((
                MediaKind::Movie,
                format!("Filler {i:02}"),
                vec![("Drama", None, None)],
            ));
        }
        let mut links = vec![];
        for (i, (kind, title, title_links)) in titles
            .into_iter()
            .enumerate()
        {
            let mut m = media_row(kind, &title, &format!("tt88850{i:02}"));
            m.certification_age = Some(if title == "Rated 18" { 18 } else { 7 });
            m.save(db)
                .await
                .unwrap();
            links.extend(
                title_links
                    .into_iter()
                    .map(|(to, role, weight)| MediaRelation {
                        left_media_id: m.id,
                        right_media_id: ids[to],
                        role,
                        weight,
                        ..Default::default()
                    }),
            );
            ids.insert(title, m.id);
        }
        MediaRelation::upsert(db, &links)
            .await
            .unwrap();
        let mut episode = media_row(MediaKind::Episode, "Pilot", "tt8885099");
        episode.parent_id = Some(ids["Show"]);
        episode.grandparent_id = Some(ids["Show"]);
        episode.parent_idx = Some(1);
        episode.idx = Some(1);
        episode
            .save(db)
            .await
            .unwrap();
        ids.insert("Pilot".into(), episode.id);

        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        for (user, title, days_ago) in [
            (a, "Seen", 1),
            (a, "Pilot", 2),
            (a, "Played Too", 30),
            (b, "Pilot", 1),
            (b, "Lead Only", 2),
        ] {
            insert_user_state(db, user, ids[title], 1, false).await;
            sqlx::query(
                "UPDATE user_media_state SET played_at = ? WHERE user_id = ? AND media_id = ?",
            )
            .bind(Utc::now().naive_utc() - Duration::days(days_ago))
            .bind(user)
            .bind(ids[title])
            .execute(db)
            .await
            .unwrap();
        }
        (a, b, ids)
    }

    /// The seed is the requesting user's own: the `index`th recent play of
    /// the kinds listed, or the `index`th strongest attribute of their plays.
    /// Seeds are cached per user and kinds, so one user's never answers for
    /// another.
    #[tokio::test]
    async fn recent_seed_resolves_per_user() {
        use remux_sdks::remux::RecentSeedKind as K;
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (a, b, ids) = recent_seed_library(db).await;
        let name = |seed, index, user, movies, series| async move {
            let p = RecentSeedParams::from_rule(&recent_seed(seed, index, None, None))
                .unwrap();
            super::recent_seed(db, &p, &user, movies, series)
                .await
                .unwrap()
                .map(|s| s.name)
        };
        // Resolved for A first, then B: the cache keeps them apart.
        assert_eq!(
            name(K::Title, 1, a, true, true)
                .await
                .as_deref(),
            Some("Seen")
        );
        assert_eq!(
            name(K::Title, 1, b, true, true)
                .await
                .as_deref(),
            Some("Show")
        );
        assert_eq!(
            name(K::Title, 2, a, true, true)
                .await
                .as_deref(),
            Some("Show")
        );
        // Only plays of the kinds listed count.
        assert_eq!(
            name(K::Title, 1, b, true, false)
                .await
                .as_deref(),
            Some("Lead Only")
        );
        assert_eq!(
            name(K::Title, 1, a, false, true)
                .await
                .as_deref(),
            Some("Show")
        );
        assert_eq!(
            name(K::Actor, 1, a, true, false)
                .await
                .as_deref(),
            Some("Lead")
        );
        assert_eq!(
            name(K::Director, 1, a, true, false)
                .await
                .as_deref(),
            Some("Auteur")
        );
        assert_eq!(
            name(K::Genre, 1, a, true, false)
                .await
                .as_deref(),
            Some("Noir")
        );
        // No seed at that index, and none for a user without plays.
        assert_eq!(name(K::Title, 4, a, true, true).await, None);
        assert_eq!(name(K::Actor, 2, a, true, false).await, None);
        assert_eq!(
            name(K::Title, 1, uuid::Uuid::new_v4(), true, true).await,
            None
        );
        // Plays at the same time still give one seed per index.
        let c = uuid::Uuid::new_v4();
        let at = Utc::now().naive_utc() - Duration::days(1);
        for title in ["Close", "Auteur Film", "Lead Only"] {
            insert_user_state(db, c, ids[title], 1, false).await;
        }
        sqlx::query("UPDATE user_media_state SET played_at = ? WHERE user_id = ?")
            .bind(at)
            .bind(c)
            .execute(db)
            .await
            .unwrap();
        let mut seeds = vec![];
        for index in 1..=3 {
            seeds.extend(name(K::Title, index, c, true, true).await);
        }
        seeds.sort();
        assert_eq!(seeds, vec!["Auteur Film", "Close", "Lead Only"]);
    }

    /// A title seed ranks the titles sharing at least two of its kept
    /// attributes (Lot, on "Seen" alone, is dropped), leaves out what the
    /// user played, applies their restrictions inside the ranking and lists
    /// the matches best first; an attribute seed lists the titles with it.
    #[tokio::test]
    async fn recent_seed_ranks_like_the_seed() {
        use remux_sdks::remux::RecentSeedKind as K;
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (a, b, _) = recent_seed_library(db).await;
        let movies = |rule, user, tweak: fn(&mut MediaFilter)| async move {
            titles_matching(db, vec![rule], Some(user), |f| {
                f.kind = Some(vec![MediaKind::Movie]);
                tweak(f);
            })
            .await
        };
        let ranked =
            |f: &mut MediaFilter| f.sort_by = vec![api::ItemSortBy::SimilarityScore];
        let mut titles = movies(recent_seed(K::Title, 1, None, None), a, ranked).await;
        assert_eq!(
            titles
                .pop()
                .as_deref(),
            Some("Auteur Film"),
            "{titles:?}"
        );
        titles.sort();
        assert_eq!(titles, vec!["Close", "Rated 18"]);
        assert_eq!(
            movies(recent_seed(K::Title, 1, None, None), a, |f| {
                f.max_parental_rating = Some(12);
            })
            .await,
            vec!["Auteur Film", "Close"]
        );
        assert_eq!(
            movies(recent_seed(K::Actor, 1, None, None), a, |_| {}).await,
            vec!["Close", "Lead Only", "Rated 18"]
        );
        // B's seed is "Lead Only"; one attribute in common is enough here.
        assert_eq!(
            movies(recent_seed(K::Title, 1, None, Some(1)), b, |_| {}).await,
            vec!["Close", "Played Too", "Rated 18", "Seen"]
        );
        // No seed: nothing matches.
        assert!(
            movies(recent_seed(K::Actor, 2, None, None), a, |_| {})
                .await
                .is_empty()
        );
        assert!(
            titles_matching(
                db,
                vec![recent_seed(K::Title, 1, None, None)],
                None,
                |_| {}
            )
            .await
            .is_empty()
        );
    }

    /// An attribute seed with `of_title` is the `index`th of its dimension
    /// on that recent play, in billing order, not the user's strongest one:
    /// "Seen" bills Lead, then Support (also on "Auteur Film"), then Cameo
    /// (on "Seen" alone, so no strongest-actor seed). It resolves per user
    /// and play, ranks the titles with it, and a row whose person is on no
    /// other title is not listed.
    #[tokio::test]
    async fn recent_seed_of_title_uses_that_plays_people() {
        use remux_sdks::remux::RecentSeedKind as K;
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (a, b, mut ids) = recent_seed_library(db).await;
        let mut links = vec![];
        for (name, on, weight) in [
            ("Support", &["Seen", "Auteur Film"][..], 1),
            ("Cameo", &["Seen"][..], 2),
        ] {
            let mut person = Media {
                kind: MediaKind::Person,
                title: name.into(),
                ..Default::default()
            };
            person
                .save(db)
                .await
                .unwrap();
            ids.insert(name.into(), person.id);
            links.extend(
                on.iter()
                    .map(|t| MediaRelation {
                        left_media_id: ids[*t],
                        right_media_id: person.id,
                        role: Some(RelationRole::Actor),
                        weight: Some(weight),
                        ..Default::default()
                    }),
            );
        }
        MediaRelation::upsert(db, &links)
            .await
            .unwrap();
        let bound = |seed, index, of_title, name: Option<&str>| {
            remux_sdks::remux::FilterRule::RecentSeed {
                seed,
                index: Some(index),
                of_title: Some(of_title),
                name: name.map(str::to_string),
                window_days: None,
                min_overlap: None,
                limit: None,
                fill_with_partial_matches: None,
            }
        };
        let name = |rule, user, series| async move {
            let p = RecentSeedParams::from_rule(&rule).unwrap();
            super::recent_seed(db, &p, &user, true, series)
                .await
                .unwrap()
                .map(|s| s.name)
        };
        // Unbound first: the cache must not answer the bound rule with it.
        assert_eq!(
            name(recent_seed(K::Actor, 3, None, None), a, false).await,
            None
        );
        for (rule, user, series, want) in [
            (bound(K::Actor, 3, 1, None), a, false, Some("Cameo")),
            (bound(K::Actor, 1, 1, None), a, false, Some("Lead")),
            (bound(K::Actor, 2, 1, None), a, false, Some("Support")),
            (bound(K::Actor, 4, 1, None), a, false, None),
            (bound(K::Director, 1, 1, None), a, false, Some("Auteur")),
            (bound(K::Genre, 1, 1, None), a, false, Some("Noir")),
            (bound(K::Studio, 1, 1, None), a, false, Some("Lot")),
            // A's 2nd play is "Show" (no people) with series listed,
            // "Played Too" without.
            (bound(K::Actor, 1, 2, None), a, true, None),
            (bound(K::Actor, 1, 2, None), a, false, Some("Lead")),
            (bound(K::Actor, 2, 2, None), a, false, None),
            // B's own plays: "Show", then "Lead Only".
            (bound(K::Actor, 1, 1, None), b, true, None),
            (bound(K::Actor, 1, 2, None), b, true, Some("Lead")),
            (bound(K::Actor, 1, 3, None), b, true, None),
        ] {
            let got = name(rule.clone(), user, series).await;
            assert_eq!(got.as_deref(), want, "{rule:?}");
        }

        let movies = |rule| async move {
            titles_matching(db, vec![rule], Some(a), |f| {
                f.kind = Some(vec![MediaKind::Movie]);
            })
            .await
        };
        assert_eq!(
            movies(bound(K::Actor, 2, 1, None)).await,
            vec!["Auteur Film"]
        );
        assert!(
            movies(bound(K::Actor, 3, 1, None))
                .await
                .is_empty()
        );

        let now = Utc::now().naive_utc();
        for rule in [
            bound(K::Actor, 2, 1, Some("More with {seed}")),
            bound(K::Actor, 3, 1, Some("Also with {seed}")),
            bound(K::Director, 1, 1, Some("More from {seed}")),
        ] {
            let mut c = Media {
                title: "Bound".into(),
                kind: MediaKind::Collection,
                collection_kind: Some(CollectionKind::Smart),
                collection_media_kind: Some(CollectionMediaKind::Movie),
                collection_smart_filter: Some(remux_sdks::remux::CollectionFilter {
                    groups: vec![remux_sdks::remux::FilterGroup {
                        rules: vec![rule],
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                promoted: true,
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            c.save(db)
                .await
                .unwrap();
        }
        let mut rows: Vec<String> = Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![MediaKind::Collection]),
                promoted: Some(true),
                exclude_childless: true,
                user_id: Some(a),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records
        .into_iter()
        .map(|m| m.title)
        .filter(|t| t.starts_with("More") || t.starts_with("Also") || t == "Bound")
        .collect();
        rows.sort();
        assert_eq!(rows, vec!["More from Auteur", "More with Support"]);
    }

    /// Listed for a user, a `RecentSeed` collection with a `name` is named
    /// after that user's seed, and one without a seed (so without items) is
    /// left out of lists that hide empty collections. That check ranks
    /// nothing: an attribute seed that resolves is listed, a title seed only
    /// with a match.
    #[tokio::test]
    async fn recent_seed_collections_are_named_per_user() {
        use remux_sdks::remux::RecentSeedKind as K;
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (a, b, _) = recent_seed_library(db).await;
        let now = Utc::now().naive_utc();
        for (title, rule) in [
            (
                "Because you watched",
                recent_seed(K::Title, 1, Some("Because you watched {seed}"), Some(1)),
            ),
            (
                "More with",
                recent_seed(K::Actor, 2, Some("More with {seed}"), None),
            ),
            // A title seed with nothing in common enough: left out.
            (
                "Because you liked",
                recent_seed(K::Title, 1, Some("Because you liked {seed}"), Some(9)),
            ),
            (
                "More starring",
                recent_seed(K::Actor, 1, Some("More starring {seed}"), None),
            ),
            // `ForYou` collections show the same way.
            (
                "More for you",
                remux_sdks::remux::FilterRule::ForYou {
                    dimension: remux_sdks::remux::ForYouDimension::Genre,
                    seeds: None,
                    window_days: None,
                    top_attributes: None,
                    max_share: None,
                    min_overlap: Some(1),
                    limit: None,
                    fill_with_genres: None,
                },
            ),
        ] {
            let mut c = Media {
                title: title.into(),
                kind: MediaKind::Collection,
                collection_kind: Some(CollectionKind::Smart),
                collection_media_kind: Some(CollectionMediaKind::Movie),
                collection_smart_filter: Some(remux_sdks::remux::CollectionFilter {
                    groups: vec![remux_sdks::remux::FilterGroup {
                        rules: vec![rule],
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                promoted: true,
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            c.save(db)
                .await
                .unwrap();
        }
        let rows = |user| async move {
            let mut names: Vec<String> = Media::get_by_filter(
                db,
                &MediaFilter {
                    kind: Some(vec![MediaKind::Collection]),
                    promoted: Some(true),
                    exclude_childless: true,
                    user_id: Some(user),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .records
            .into_iter()
            .map(|m| m.title)
            // Leave out the collections every new server has.
            .filter(|t| t.starts_with("Because") || t.starts_with("More"))
            .collect();
            names.sort();
            names
        };
        assert_eq!(
            rows(a).await,
            vec![
                "Because you watched Seen",
                "More for you",
                "More starring Lead"
            ]
        );
        // `ForYou` is listed for any user with a seed, even when nothing
        // ends up matching.
        assert_eq!(
            rows(b).await,
            vec![
                "Because you watched Lead Only",
                "More for you",
                "More starring Lead"
            ]
        );
        assert!(
            rows(uuid::Uuid::new_v4())
                .await
                .is_empty()
        );
    }

    #[test]
    fn recent_seed_params_default_per_kind() {
        use remux_sdks::remux::RecentSeedKind as K;
        let p =
            RecentSeedParams::from_rule(&recent_seed(K::Title, 0, None, None)).unwrap();
        assert_eq!((p.index, p.min_overlap, p.limit), (1, 2, FOR_YOU_LIMIT));
        let p = RecentSeedParams::from_rule(&recent_seed(K::Actor, 3, None, Some(4)))
            .unwrap();
        assert_eq!((p.index, p.min_overlap), (3, 1));
        assert!(
            RecentSeedParams::from_rule(&for_you(
                remux_sdks::remux::ForYouDimension::Genre
            ))
            .is_none()
        );
    }

    /// A title `RecentSeed` rule with `fill_with_partial_matches` and `limit`.
    fn recent_seed_fill(
        fill: Option<bool>,
        min_overlap: Option<u32>,
        limit: Option<u32>,
    ) -> remux_sdks::remux::FilterRule {
        let mut rule = recent_seed(
            remux_sdks::remux::RecentSeedKind::Title,
            1,
            None,
            min_overlap,
        );
        if let remux_sdks::remux::FilterRule::RecentSeed {
            fill_with_partial_matches,
            limit: l,
            ..
        } = &mut rule
        {
            *fill_with_partial_matches = fill;
            *l = limit;
        }
        rule
    }

    /// Adds to `recent_seed_library` two movies with Noir alone, so with
    /// "Lead Only" three movies share one attribute with "Seen". "Lead Only"
    /// is rated 10 and "Auteur Film" 1, so ranked together the partial
    /// match would come first.
    async fn recent_seed_partial_matches(
        db: &sqlx::SqlitePool,
        ids: &HashMap<String, uuid::Uuid>,
    ) {
        let mut links = vec![];
        for (i, title) in ["Noir Only 1", "Noir Only 2"]
            .into_iter()
            .enumerate()
        {
            let mut m = media_row(MediaKind::Movie, title, &format!("tt88860{i:02}"));
            m.certification_age = Some(7);
            m.save(db)
                .await
                .unwrap();
            links.push(MediaRelation {
                left_media_id: m.id,
                right_media_id: ids["Noir"],
                ..Default::default()
            });
        }
        MediaRelation::upsert(db, &links)
            .await
            .unwrap();
        for (title, rating) in [("Lead Only", 10.0), ("Auteur Film", 1.0)] {
            sqlx::query("UPDATE media SET rating_audience = ? WHERE id = ?")
                .bind(rating)
                .bind(ids[title])
                .execute(db)
                .await
                .unwrap();
        }
    }

    /// A's title row, movies in rank order.
    async fn recent_seed_row(
        db: &sqlx::SqlitePool,
        user: uuid::Uuid,
        rule: remux_sdks::remux::FilterRule,
    ) -> Vec<String> {
        titles_matching(db, vec![rule], Some(user), |f| {
            f.kind = Some(vec![MediaKind::Movie]);
            f.sort_by = vec![api::ItemSortBy::SimilarityScore];
        })
        .await
    }

    /// Without `fill_with_partial_matches` a title row lists the titles
    /// sharing `min_overlap` attributes only.
    #[tokio::test]
    async fn recent_seed_fill_is_off_by_default() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (a, _, ids) = recent_seed_library(db).await;
        recent_seed_partial_matches(db, &ids).await;
        for fill in [None, Some(false)] {
            let mut row =
                recent_seed_row(db, a, recent_seed_fill(fill, None, None)).await;
            row.sort();
            assert_eq!(row, ["Auteur Film", "Close", "Rated 18"]);
        }
    }

    /// With the fill on, titles sharing one attribute follow every title
    /// sharing `min_overlap`, even a better rated one, ranked among
    /// themselves; played titles, other kinds and the user's restrictions
    /// stay out.
    #[tokio::test]
    async fn recent_seed_fill_ranks_below_the_matches() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (a, _, ids) = recent_seed_library(db).await;
        recent_seed_partial_matches(db, &ids).await;
        let off = recent_seed_row(db, a, recent_seed_fill(None, None, None)).await;
        let on = recent_seed_row(db, a, recent_seed_fill(Some(true), None, None)).await;
        assert_eq!(on.len(), off.len() + 3, "{on:?}");
        assert_eq!(on[..off.len()], off[..]);
        assert_eq!(on[off.len()], "Lead Only");
        let mut rest = on[off.len() + 1..].to_vec();
        rest.sort();
        assert_eq!(rest, ["Noir Only 1", "Noir Only 2"]);
        // "Played Too" (played) and "Rated 18" (over the rating limit)
        // stay out of the fill as well.
        let limited = titles_matching(
            db,
            vec![recent_seed_fill(Some(true), None, None)],
            Some(a),
            |f| {
                f.kind = Some(vec![MediaKind::Movie]);
                f.max_parental_rating = Some(12);
            },
        )
        .await;
        assert_eq!(limited.len(), 5, "{limited:?}");
        assert!(!limited.contains(&"Rated 18".to_string()));
        assert!(!limited.contains(&"Played Too".to_string()));
    }

    /// The fill only tops a row up to `limit`: a row the matches already
    /// fill is unchanged, a longer one stops at the limit, and a `limit` of
    /// 0 keeps every title sharing an attribute.
    #[tokio::test]
    async fn recent_seed_fill_stops_at_the_row_limit() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (a, _, ids) = recent_seed_library(db).await;
        recent_seed_partial_matches(db, &ids).await;
        let off = recent_seed_row(db, a, recent_seed_fill(None, None, None)).await;
        for (limit, len) in [(2, 2), (3, 3), (4, 4), (5, 5), (0, 6)] {
            let row =
                recent_seed_row(db, a, recent_seed_fill(Some(true), None, Some(limit)))
                    .await;
            assert_eq!(row.len(), len, "limit {limit}: {row:?}");
            let kept = row
                .len()
                .min(off.len());
            assert_eq!(row[..kept], off[..kept], "limit {limit}");
        }
    }

    /// A title row with no title sharing `min_overlap` attributes is listed
    /// with the fill on when one title shares an attribute; the check still
    /// ranks nothing. Attribute seeds ignore the setting.
    #[tokio::test]
    async fn recent_seed_fill_lists_a_row_with_partial_matches() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (a, _, _) = recent_seed_library(db).await;
        let movies = Some(&[MediaKind::Movie][..]);
        for (fill, listed) in [(None, false), (Some(true), true)] {
            let rule = recent_seed_fill(fill, Some(9), None);
            assert_eq!(
                recent_seed_listed(db, &rule, &a, movies, None)
                    .await
                    .unwrap(),
                listed,
                "fill {fill:?}"
            );
        }
        let mut row =
            recent_seed_row(db, a, recent_seed_fill(Some(true), Some(9), None)).await;
        row.sort();
        assert_eq!(row, ["Auteur Film", "Close", "Lead Only", "Rated 18"]);
        let mut actor =
            recent_seed(remux_sdks::remux::RecentSeedKind::Actor, 1, None, None);
        if let remux_sdks::remux::FilterRule::RecentSeed {
            fill_with_partial_matches,
            ..
        } = &mut actor
        {
            *fill_with_partial_matches = Some(true);
        }
        assert!(
            !RecentSeedParams::from_rule(&actor)
                .unwrap()
                .fill
        );
    }

    /// The defaults make `{"field": "for_you", "dimension": ...}` a full rule:
    /// 50 seeds; genres keep 4 attributes and need 2 in common, other
    /// dimensions keep 12 and need 1, and `limit: 0` keeps every match.
    #[test]
    fn for_you_params_default_per_dimension() {
        use remux_sdks::remux::ForYouDimension as D;
        let genre = ForYouParams::from_rule(&for_you(D::Genre)).unwrap();
        assert_eq!(
            (
                genre.seeds,
                genre.top_attributes,
                genre.min_overlap,
                genre.limit
            ),
            (50, 4, 2, FOR_YOU_LIMIT)
        );
        assert_eq!(genre.max_share, 0.25);
        let actor = ForYouParams::from_rule(&for_you(D::Actor)).unwrap();
        assert_eq!(
            (actor.seeds, actor.top_attributes, actor.min_overlap),
            (50, 12, 1)
        );
        let mixed = ForYouParams::from_rule(&for_you(D::Mixed)).unwrap();
        assert_eq!(
            (mixed.seeds, mixed.top_attributes, mixed.min_overlap),
            (50, 12, 1)
        );
        let rule: remux_sdks::remux::FilterRule =
            serde_json::from_str(r#"{"field":"for_you","limit":0}"#).unwrap();
        assert_eq!(
            ForYouParams::from_rule(&rule)
                .unwrap()
                .limit,
            usize::MAX
        );
    }

    /// The candidate query reads the chosen attributes' relations through
    /// `idx_media_relations_right_left` rather than scanning the library.
    #[tokio::test]
    async fn for_you_ranking_uses_the_relation_index() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (uid, ids) = for_you_library(db).await;
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT mr.left_media_id, COUNT(*) FROM (\
               SELECT DISTINCT mr.left_media_id, mr.right_media_id FROM media_relations mr \
               WHERE mr.right_media_id IN (X'{}')) mr GROUP BY mr.left_media_id \
             HAVING mr.left_media_id NOT IN ({})",
            ids["Noir"].simple(),
            played_media_ids_sql(&format!(" AND ums.user_id = X'{}'", uid.simple()))
        );
        let plan: Vec<String> = sqlx::query(&sql)
            .fetch_all(db)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<String, _>("detail"))
            .collect();
        assert!(
            plan.iter()
                .any(|d| d.contains("idx_media_relations_right_left")),
            "{plan:?}"
        );
    }

    /// The policy is checked per ranked candidate, with the same result as
    /// listing every title it allows: a policy that restricts nothing ranks
    /// like no policy, a rating limit drops only the titles above it, and the
    /// plan never scans the whole library for the allowed ids.
    #[tokio::test]
    async fn ranking_checks_the_policy_per_candidate() {
        use remux_sdks::remux::ForYouDimension as D;
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (uid, ids) = for_you_library(db).await;
        let mut close = media_row(MediaKind::Movie, "Close Match", "tt7774099");
        close.certification_age = Some(18);
        close.rating_audience = Some(9.0);
        close
            .save(db)
            .await
            .unwrap();
        MediaRelation::upsert(
            db,
            &[MediaRelation {
                left_media_id: close.id,
                right_media_id: ids["Scribe"],
                role: Some(RelationRole::Writer),
                ..Default::default()
            }],
        )
        .await
        .unwrap();
        let weights = [(D::Writer, ids["Scribe"], 1.0)];
        let rank = |restrictions: Option<MediaFilter>| async move {
            rank_by_attributes(
                db,
                "movie",
                &weights,
                1,
                &[],
                false,
                &uid,
                restrictions.as_ref(),
                usize::MAX,
            )
            .await
            .unwrap()
            .into_iter()
            .map(|h| h.id)
            .collect::<Vec<_>>()
        };
        let all = rank(None).await;
        assert_eq!(all.first(), Some(&close.id), "{all:?}");
        assert!(all.len() > 1, "{all:?}");
        assert_eq!(rank(Some(MediaFilter::default())).await, all);
        let rated = MediaFilter {
            max_parental_rating: Some(12),
            ..Default::default()
        };
        let expected: Vec<_> = all
            .iter()
            .copied()
            .filter(|id| *id != close.id)
            .collect();
        assert_eq!(rank(Some(rated.clone())).await, expected);

        let mut qb = sqlx::QueryBuilder::new("EXPLAIN QUERY PLAN SELECT h.id");
        push_attribute_matches(
            &mut qb,
            "movie",
            &weights,
            1,
            &[],
            false,
            &uid,
            Some(&rated),
        );
        let plan: Vec<String> = qb
            .build()
            .fetch_all(db)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<String, _>("detail"))
            .collect();
        assert!(
            !plan
                .iter()
                .any(|d| d.starts_with("SCAN media")),
            "{plan:?}"
        );
    }

    // ── Watched filter rule tests ─────────────────────────────────────

    async fn watched_filter(
        db: &sqlx::SqlitePool,
        kind: MediaKind,
        user_id: uuid::Uuid,
        sort_by: Vec<api::ItemSortBy>,
    ) -> Vec<String> {
        let filter = remux_sdks::remux::CollectionFilter {
            groups: vec![remux_sdks::remux::FilterGroup {
                rules: vec![remux_sdks::remux::FilterRule::Played { value: true }],
                match_mode: remux_sdks::remux::FilterMatchMode::All,
            }],
            match_mode: remux_sdks::remux::FilterMatchMode::All,
        };
        Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![kind]),
                filter_rules: Some(filter),
                user_id: Some(user_id),
                sort_by,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records
        .into_iter()
        .map(|m| m.title)
        .collect()
    }

    /// Watched=true + DatePlayed sort for a user with no watched items must
    /// return an empty list without panicking or returning a 500 (was: invalid
    /// SQL "CASE media.id ELSE ... END" when the rollup is empty).
    #[tokio::test]
    async fn watched_empty_user_no_crash() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let uid = uuid::Uuid::new_v4();

        let mut m = media_row(MediaKind::Movie, "Unwatched", "tt9990101");
        m.save(db)
            .await
            .unwrap();

        let titles = watched_filter(
            db,
            MediaKind::Movie,
            uid,
            vec![api::ItemSortBy::DatePlayed],
        )
        .await;

        assert!(
            titles.is_empty(),
            "no watched items → empty result, not a crash"
        );
    }

    /// Watched=true returns only movies with play_count > 0 for the requesting
    /// user; unwatched movies and another user's watched movies are excluded.
    #[tokio::test]
    async fn watched_filter_returns_watched_movies() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let uid = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();

        let mut a = media_row(MediaKind::Movie, "Alpha", "tt9990201");
        a.save(db)
            .await
            .unwrap();
        let mut b = media_row(MediaKind::Movie, "Beta", "tt9990202");
        b.save(db)
            .await
            .unwrap();
        let mut c = media_row(MediaKind::Movie, "Gamma", "tt9990203");
        c.save(db)
            .await
            .unwrap();

        insert_user_state(db, uid, a.id, 1, false).await;
        insert_user_state(db, uid, b.id, 0, false).await; // not watched
        insert_user_state(db, other, c.id, 1, false).await; // different user

        let mut titles =
            watched_filter(db, MediaKind::Movie, uid, vec![api::ItemSortBy::SortName])
                .await;
        titles.sort();

        assert_eq!(titles, vec!["Alpha"], "only uid's watched movies");
    }

    fn upcoming_filter(value: bool) -> remux_sdks::remux::CollectionFilter {
        remux_sdks::remux::CollectionFilter {
            groups: vec![remux_sdks::remux::FilterGroup {
                rules: vec![remux_sdks::remux::FilterRule::Upcoming { value }],
                match_mode: remux_sdks::remux::FilterMatchMode::All,
            }],
            match_mode: remux_sdks::remux::FilterMatchMode::All,
        }
    }

    async fn upcoming_titles(
        db: &sqlx::SqlitePool,
        kinds: Vec<MediaKind>,
        user_id: Option<uuid::Uuid>,
        value: bool,
    ) -> Vec<String> {
        let mut titles: Vec<String> = Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(kinds),
                filter_rules: Some(upcoming_filter(value)),
                user_id,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records
        .into_iter()
        .map(|m| m.title)
        .collect();
        titles.sort();
        titles
    }

    fn days_from_now(days: i64) -> NaiveDateTime {
        chrono::Utc::now().naive_utc() + chrono::Duration::days(days)
    }

    /// Movies and series are upcoming by a release date still to come. A movie
    /// already in cinemas without a digital date is not upcoming, and undated
    /// items never are.
    #[tokio::test]
    async fn upcoming_filter_matches_unreleased_movies_and_series() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        let rows = [
            (
                MediaKind::Movie,
                "Digital next month",
                "tt9991001",
                None,
                Some(30),
            ),
            (
                MediaKind::Movie,
                "Digital last year",
                "tt9991002",
                None,
                Some(-400),
            ),
            (
                MediaKind::Movie,
                "In cinemas only",
                "tt9991003",
                Some(-30),
                None,
            ),
            (MediaKind::Movie, "Old film", "tt9991004", Some(-900), None),
            (
                MediaKind::Movie,
                "Cinemas next month",
                "tt9991008",
                Some(30),
                None,
            ),
            (MediaKind::Movie, "No date", "tt9991005", None, None),
            (
                MediaKind::Series,
                "Premieres soon",
                "tt9991006",
                Some(20),
                None,
            ),
            (
                MediaKind::Series,
                "Long running",
                "tt9991007",
                Some(-2000),
                None,
            ),
        ];
        for (kind, title, imdb, released, digital) in rows {
            let mut m = media_row(kind, title, imdb);
            m.released_at = released.map(days_from_now);
            m.digital_released_at = digital.map(days_from_now);
            m.save(db)
                .await
                .unwrap();
        }

        let kinds = vec![MediaKind::Movie, MediaKind::Series];
        assert_eq!(
            upcoming_titles(db, kinds.clone(), None, true).await,
            vec!["Cinemas next month", "Digital next month", "Premieres soon"],
        );
        let not_upcoming = upcoming_titles(db, kinds, None, false).await;
        for title in [
            "Digital last year",
            "Old film",
            "In cinemas only",
            "Long running",
            "No date",
        ] {
            assert!(not_upcoming.contains(&title.to_string()), "{title}");
        }
        assert!(!not_upcoming.contains(&"Digital next month".to_string()));
    }

    /// An episode is upcoming when it is the first not-yet-aired one of a
    /// series the user has started; the one after it waits its turn.
    #[tokio::test]
    async fn upcoming_filter_picks_the_first_unaired_episode_of_started_series() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let uid = uuid::Uuid::new_v4();

        let mut episodes = Vec::new();
        for (series_imdb, name, started) in [
            ("tt9992001", "Started", true),
            ("tt9992002", "Never started", false),
        ] {
            let mut series = media_row(MediaKind::Series, name, series_imdb);
            series
                .save(db)
                .await
                .unwrap();
            for (n, offset) in [(1, -20), (2, -7), (3, 5), (4, 12)] {
                let ext = ExternalIds {
                    imdb: Some(
                        NonEmptyString::try_new(format!("{series_imdb}{n}")).unwrap(),
                    ),
                    ..Default::default()
                };
                let mut ep = Media {
                    id: uuid::Uuid::from(&MediaIdRaw {
                        kind: MediaKind::Episode,
                        external_ids: ext.clone(),
                        season: Some(1),
                        episode: Some(n),
                    }),
                    title: format!("{name} E{n}"),
                    kind: MediaKind::Episode,
                    external_ids: ext,
                    grandparent_id: Some(series.id),
                    parent_idx: Some(1),
                    idx: Some(n),
                    released_at: Some(days_from_now(offset)),
                    ..Default::default()
                };
                ep.save(db)
                    .await
                    .unwrap();
                episodes.push((started, n, ep.id));
            }
        }
        // Watching the first episode of the started series is what starts it.
        let first = episodes
            .iter()
            .find(|(started, n, _)| *started && *n == 1)
            .unwrap()
            .2;
        insert_user_state(db, uid, first, 1, false).await;

        assert_eq!(
            upcoming_titles(db, vec![MediaKind::Episode], Some(uid), true).await,
            vec!["Started E3"],
        );
        // Another user has started nothing.
        assert!(
            upcoming_titles(
                db,
                vec![MediaKind::Episode],
                Some(uuid::Uuid::new_v4()),
                true
            )
            .await
            .is_empty()
        );
        // No user, no started series.
        assert!(
            upcoming_titles(db, vec![MediaKind::Episode], None, true)
                .await
                .is_empty()
        );

        // `Upcoming = false` is everything else, the rolled-over E4 included.
        let not_upcoming =
            upcoming_titles(db, vec![MediaKind::Episode], Some(uid), false).await;
        assert_eq!(not_upcoming.len(), 7);
        assert!(!not_upcoming.contains(&"Started E3".to_string()));

        // An OR keeps its other branch instead of dropping the Upcoming rule.
        use remux_sdks::remux::{
            CollectionFilter, FilterGroup, FilterMatchMode, FilterRule, SetOp,
        };
        let either = CollectionFilter {
            match_mode: FilterMatchMode::All,
            groups: vec![FilterGroup {
                match_mode: FilterMatchMode::Any,
                rules: vec![
                    FilterRule::Upcoming { value: true },
                    FilterRule::Genre {
                        op: SetOp::Is,
                        values: vec!["Nothing".into()],
                    },
                ],
            }],
        };
        let titles: Vec<String> = Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![MediaKind::Episode]),
                filter_rules: Some(either),
                user_id: Some(uid),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records
        .into_iter()
        .map(|m| m.title)
        .collect();
        assert_eq!(titles, vec!["Started E3"]);
    }

    /// A series on the user's watchlist or favourites is followed like one
    /// they have started, so its next unaired episode is upcoming too.
    #[tokio::test]
    async fn upcoming_filter_follows_watchlisted_and_favourite_series() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let uid = uuid::Uuid::new_v4();

        let mut series_ids = Vec::new();
        for (series_imdb, name) in [
            ("tt9992101", "Watchlisted"),
            ("tt9992102", "Favourite"),
            ("tt9992103", "Not followed"),
        ] {
            let mut series = media_row(MediaKind::Series, name, series_imdb);
            series
                .save(db)
                .await
                .unwrap();
            for (n, offset) in [(1, -7), (2, 5), (3, 12)] {
                let ext = ExternalIds {
                    imdb: Some(
                        NonEmptyString::try_new(format!("{series_imdb}{n}")).unwrap(),
                    ),
                    ..Default::default()
                };
                let mut ep = Media {
                    id: uuid::Uuid::from(&MediaIdRaw {
                        kind: MediaKind::Episode,
                        external_ids: ext.clone(),
                        season: Some(1),
                        episode: Some(n),
                    }),
                    title: format!("{name} E{n}"),
                    kind: MediaKind::Episode,
                    external_ids: ext,
                    grandparent_id: Some(series.id),
                    parent_idx: Some(1),
                    idx: Some(n),
                    released_at: Some(days_from_now(offset)),
                    ..Default::default()
                };
                ep.save(db)
                    .await
                    .unwrap();
            }
            series_ids.push(series.id);
        }
        // Nothing watched: the series is only on the watchlist or favourites.
        sqlx::query(
            "INSERT INTO user_media_state (user_id, media_id, watchlist) VALUES (?1, ?2, 1)",
        )
        .bind(uid)
        .bind(series_ids[0])
        .execute(db)
        .await
        .unwrap();
        insert_user_state(db, uid, series_ids[1], 0, true).await;

        assert_eq!(
            upcoming_titles(db, vec![MediaKind::Episode], Some(uid), true).await,
            vec!["Favourite E2", "Watchlisted E2"],
        );
        // The marks are this user's own.
        assert!(
            upcoming_titles(
                db,
                vec![MediaKind::Episode],
                Some(uuid::Uuid::new_v4()),
                true
            )
            .await
            .is_empty()
        );
    }

    /// For a Series collection `Upcoming` is about the series, so its
    /// episodes are those of unreleased series, not upcoming episodes.
    #[tokio::test]
    async fn upcoming_in_a_series_collection_keeps_series_semantics() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        let mut series = media_row(MediaKind::Series, "Coming show", "tt9993001");
        series.released_at = Some(days_from_now(30));
        series
            .save(db)
            .await
            .unwrap();
        let ext = ExternalIds {
            imdb: Some(NonEmptyString::try_new("tt99930011".to_string()).unwrap()),
            ..Default::default()
        };
        let mut ep = Media {
            id: uuid::Uuid::from(&MediaIdRaw {
                kind: MediaKind::Episode,
                external_ids: ext.clone(),
                season: Some(1),
                episode: Some(1),
            }),
            title: "Pilot".into(),
            kind: MediaKind::Episode,
            external_ids: ext,
            grandparent_id: Some(series.id),
            parent_idx: Some(1),
            idx: Some(1),
            released_at: Some(days_from_now(30)),
            ..Default::default()
        };
        ep.save(db)
            .await
            .unwrap();

        let collection = Media {
            kind: MediaKind::Collection,
            collection_media_kind: Some(CollectionMediaKind::Series),
            ..Default::default()
        };
        let titles = Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![MediaKind::Episode]),
                filter_rules: Some(upcoming_filter(true)),
                parent: Some(collection),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records
        .into_iter()
        .map(|m| m.title)
        .collect::<Vec<_>>();
        assert_eq!(titles, vec!["Pilot"]);
    }

    /// Only an `Upcoming` rule that has to hold lifts the unreleased filter;
    /// in an OR it could be satisfied by another rule.
    #[test]
    fn only_a_required_upcoming_rule_lifts_the_release_filter() {
        use remux_sdks::remux::{
            CollectionFilter, FilterGroup, FilterMatchMode, FilterRule, SetOp,
        };
        assert!(upcoming_filter(true).requires_upcoming());
        assert!(!upcoming_filter(false).requires_upcoming());

        let genre = FilterRule::Genre {
            op: SetOp::Is,
            values: vec!["Horror".into()],
        };
        let group = |match_mode, rules| FilterGroup { match_mode, rules };
        let upcoming = FilterRule::Upcoming { value: true };

        let or_inside_group = CollectionFilter {
            match_mode: FilterMatchMode::All,
            groups: vec![group(
                FilterMatchMode::Any,
                vec![upcoming.clone(), genre.clone()],
            )],
        };
        assert!(!or_inside_group.requires_upcoming());

        let or_between_groups = CollectionFilter {
            match_mode: FilterMatchMode::Any,
            groups: vec![
                group(FilterMatchMode::All, vec![upcoming.clone()]),
                group(FilterMatchMode::All, vec![genre.clone()]),
            ],
        };
        assert!(!or_between_groups.requires_upcoming());

        let and_with_other_rule = CollectionFilter {
            match_mode: FilterMatchMode::All,
            groups: vec![group(FilterMatchMode::All, vec![genre, upcoming.clone()])],
        };
        assert!(and_with_other_rule.requires_upcoming());

        // A lone Upcoming rule still requires it, whatever the match modes.
        let lone_in_any = CollectionFilter {
            match_mode: FilterMatchMode::Any,
            groups: vec![group(FilterMatchMode::Any, vec![upcoming.clone()])],
        };
        assert!(lone_in_any.requires_upcoming());

        // An OR needs every branch to require it; empty groups are ignored.
        let all_branches = CollectionFilter {
            match_mode: FilterMatchMode::Any,
            groups: vec![
                group(FilterMatchMode::All, vec![upcoming.clone()]),
                group(FilterMatchMode::Any, vec![upcoming.clone()]),
                group(FilterMatchMode::All, vec![]),
            ],
        };
        assert!(all_branches.requires_upcoming());
        assert!(!CollectionFilter::default().requires_upcoming());
    }

    /// An upcoming collection lists items the server-wide "hide unreleased"
    /// setting would drop; other collections still don't.
    #[tokio::test]
    async fn upcoming_collection_is_exempt_from_the_release_date_filter() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        let mut soon = media_row(MediaKind::Movie, "Digital next month", "tt9993001");
        soon.digital_released_at = Some(days_from_now(30));
        soon.save(db)
            .await
            .unwrap();
        let mut out = media_row(MediaKind::Movie, "Already out", "tt9993002");
        out.digital_released_at = Some(days_from_now(-30));
        out.save(db)
            .await
            .unwrap();

        let config = api::ServerConfiguration {
            filter_by_digital_release_date: true,
            digital_release_buffer_days: 0,
            ..Default::default()
        };
        let query = api::GetItemsQuery {
            include_item_types: Some(vec![api::MediaType::Movie]),
            recursive: true,
            ..Default::default()
        };
        let titles = |smart: remux_sdks::remux::CollectionFilter| {
            let query = query.clone();
            let config = config.clone();
            async move {
                let mut titles: Vec<String> = Media::get_by_jellyfin_filter(
                    db,
                    &query,
                    false,
                    None,
                    Some(&config),
                    Some(&smart),
                    None,
                    None,
                )
                .await
                .unwrap()
                .records
                .into_iter()
                .map(|m| m.title)
                .collect();
                titles.sort();
                titles
            }
        };

        assert_eq!(
            titles(upcoming_filter(true)).await,
            vec!["Digital next month"]
        );
        // Same query with a rule that is not about upcoming: still hidden.
        assert_eq!(titles(upcoming_filter(false)).await, vec!["Already out"],);
    }

    /// A watched episode must cause its grandparent series to appear when
    /// querying with Watched=true on the Series kind.
    #[tokio::test]
    async fn watched_episode_rolls_up_to_series() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let uid = uuid::Uuid::new_v4();

        let mut series = media_row(MediaKind::Series, "Show", "tt9990301");
        series
            .save(db)
            .await
            .unwrap();

        let ep_ext = ExternalIds {
            imdb: Some(NonEmptyString::try_new("tt9990302".to_string()).unwrap()),
            ..Default::default()
        };
        let ep_id = uuid::Uuid::from(&MediaIdRaw {
            kind: MediaKind::Episode,
            external_ids: ep_ext.clone(),
            season: Some(1),
            episode: Some(1),
        });
        let mut episode = Media {
            id: ep_id,
            title: "Pilot".to_string(),
            kind: MediaKind::Episode,
            external_ids: ep_ext,
            grandparent_id: Some(series.id),
            idx: Some(1),
            ..Default::default()
        };
        episode
            .save(db)
            .await
            .unwrap();

        // Only the episode is watched — not the series row itself.
        insert_user_state(db, uid, episode.id, 1, false).await;

        let titles = watched_filter(
            db,
            MediaKind::Series,
            uid,
            vec![api::ItemSortBy::DatePlayed],
        )
        .await;

        assert_eq!(
            titles,
            vec!["Show"],
            "watched episode must roll up to series"
        );
    }

    /// Watched=true + DatePlayed sort must complete well within 1 s even with
    /// a large number of media rows and UMS rows. Run with:
    ///   cargo test -p remux-server watched_date_played_perf -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "perf test — run manually to compare before/after"]
    async fn watched_date_played_perf() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let uid = uuid::Uuid::new_v4();

        let n_total: usize = 30_000;
        let n_watched: usize = 3_000;
        let page_size: u32 = 50; // realistic client page size
        let mut ids = Vec::with_capacity(n_total);
        for i in 0..n_total {
            let imdb = format!("tt{:07}", 7_000_000 + i);
            let mut m = media_row(MediaKind::Movie, &format!("Movie {i}"), &imdb);
            m.save(db)
                .await
                .unwrap();
            ids.push(m.id);
        }
        for id in ids
            .iter()
            .take(n_watched)
        {
            insert_user_state(db, uid, *id, 1, false).await;
        }

        let filter_rules = remux_sdks::remux::CollectionFilter {
            groups: vec![remux_sdks::remux::FilterGroup {
                rules: vec![remux_sdks::remux::FilterRule::Played { value: true }],
                match_mode: remux_sdks::remux::FilterMatchMode::All,
            }],
            match_mode: remux_sdks::remux::FilterMatchMode::All,
        };

        let start = std::time::Instant::now();
        let result = Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![MediaKind::Movie]),
                filter_rules: Some(filter_rules),
                user_id: Some(uid),
                sort_by: vec![api::ItemSortBy::DatePlayed],
                limit: Some(page_size),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let elapsed = start.elapsed();

        assert_eq!(
            result
                .records
                .len(),
            page_size as usize,
            "must return exactly limit rows"
        );
        println!(
            "watched DatePlayed query over {n_total} rows (page {page_size}): {elapsed:?}"
        );
        assert!(
            elapsed.as_millis() < 150,
            "query took {elapsed:?}, expected < 150 ms — correlated subquery regression?"
        );
    }

    /// A title search for guide programs leaves out a disabled channel's, as
    /// the guide routes do.
    #[tokio::test]
    async fn program_search_leaves_out_disabled_channels() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let now = chrono::Utc::now().naive_utc();
        let hour = chrono::Duration::hours(1);
        let channel = |title: &str, enabled: bool| Media {
            id: Uuid::new_v4(),
            kind: MediaKind::TvChannel,
            title: title.into(),
            enabled,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        let on = channel("On", true);
        let off = channel("Off", false);
        let program = |title: &str, parent: &Media, start, end| Media {
            id: Uuid::new_v4(),
            kind: MediaKind::TvProgram,
            title: title.into(),
            parent_id: Some(parent.id),
            live_start: Some(start),
            live_end: Some(end),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        let mut records = vec![
            on.clone(),
            off.clone(),
            program("League: over", &on, now - hour * 3, now - hour),
            program("League: live", &on, now - hour, now + hour),
            program("League: later", &on, now + hour, now + hour * 2),
            program("League: hidden", &off, now - hour, now + hour),
        ];
        for m in records.iter_mut() {
            m.save(&db)
                .await
                .unwrap();
        }
        let query = api::GetItemsQuery {
            include_item_types: Some(vec![api::MediaType::LiveTvProgram]),
            search_term: Some("League".into()),
            recursive: true,
            ..Default::default()
        };
        let mut titles: Vec<String> = Media::get_by_jellyfin_filter(
            &db, &query, false, None, None, None, None, None,
        )
        .await
        .unwrap()
        .records
        .into_iter()
        .map(|m| m.title)
        .collect();
        titles.sort();
        assert_eq!(
            titles,
            vec!["League: later", "League: live", "League: over"]
        );
    }

    /// Every season and episode of a series must see the series' images:
    /// they all share one series (and the episodes one season), and the
    /// series poster is what Jellyfin clients fall back to when a season has
    /// none of its own (`SeriesPrimaryImageTag`).
    #[tokio::test]
    async fn preload_parents_gives_every_child_the_shared_parents_images() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let now = chrono::Utc::now().naive_utc();
        let mut series = Media {
            id: Uuid::new_v4(),
            kind: MediaKind::Series,
            title: "Show".into(),
            external_ids: ExternalIds {
                imdb: NonEmptyString::try_new("tt7000001".to_string()).ok(),
                ..Default::default()
            },
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        series.set_image(ImageKind::Primary, "https://img/series.jpg".into());
        series
            .save(&db)
            .await
            .unwrap();
        let child = |kind: MediaKind, parent: Uuid, idx: i64| Media {
            id: Uuid::new_v4(),
            kind,
            title: format!("{idx}"),
            parent_id: Some(parent),
            grandparent_id: Some(series.id),
            idx: Some(idx),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        let mut season1 = child(MediaKind::Season, series.id, 1);
        season1.set_image(ImageKind::Primary, "https://img/s1.jpg".into());
        let season2 = child(MediaKind::Season, series.id, 2);
        let episodes: Vec<Media> = (1..=2)
            .map(|e| child(MediaKind::Episode, season2.id, e))
            .collect();
        let mut records = vec![season1.clone(), season2.clone()];
        records.extend(episodes);
        for m in records.iter_mut() {
            m.save(&db)
                .await
                .unwrap();
        }

        Media::preload_parents(&db, &mut records).await;

        let series_tag = |m: &Media| {
            crate::api::models::db_media_to_item(
                m.clone(),
                true,
                &crate::db::Translations::none(),
            )
            .series_primary_image_tag
        };
        let expected = series_tag(&records[0]);
        assert!(expected.is_some(), "season 1 has no series poster tag");
        for m in &records {
            assert_eq!(series_tag(m), expected, "{:?} {:?}", m.kind, m.idx);
        }
        // Season 2 has no poster of its own: clients show the series poster.
        let season2_dto = crate::api::models::db_media_to_item(
            records[1].clone(),
            true,
            &crate::db::Translations::none(),
        );
        assert!(
            season2_dto
                .image_tags
                .and_then(|t| t.primary)
                .is_none()
        );
    }
}

#[cfg(test)]
mod relation_delete_tests {
    use super::*;
    use crate::integration_test::new_test_server;

    /// Replacing an item's people runs under DB_WRITE_SEMAPHORE, so the
    /// delete has to stay cheap: walk the item's own relations and check each
    /// right side by primary key. `right_media_id IN (SELECT id FROM media
    /// WHERE kind IN (...))` instead builds a list of every person in the
    /// library first (seconds on a large one) while holding the write lock.
    #[tokio::test]
    async fn delete_by_right_kinds_walks_the_items_own_relations() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let mut qb = sqlx::QueryBuilder::new("EXPLAIN QUERY PLAN ");
        MediaRelation::push_delete_by_right_kinds(
            &mut qb,
            Uuid::new_v4(),
            &[MediaKind::Person],
        );
        let plan = qb
            .build()
            .fetch_all(&db)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<String, _>(3))
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            plan.contains("SEARCH media_relations USING COVERING INDEX uniq_media_relation (left_media_id=?)"),
            "delete must start from the item's own relations; plan: {plan}"
        );
        assert!(
            !plan.contains("LIST SUBQUERY"),
            "delete must not list every media row of the kind; plan: {plan}"
        );
    }

    /// Only the item's relations to the given kinds go; its other relations
    /// and other items' relations to the same people stay.
    #[tokio::test]
    async fn replace_by_right_kinds_only_touches_the_items_relations_of_those_kinds() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let row = |kind: MediaKind, imdb: &str| Media {
            id: Uuid::new_v4(),
            title: imdb.into(),
            kind,
            external_ids: ExternalIds {
                imdb: NonEmptyString::try_new(imdb).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut movie = row(MediaKind::Movie, "tt3200001");
        let mut other_movie = row(MediaKind::Movie, "tt3200002");
        let mut old_actor = row(MediaKind::Person, "nm3200003");
        let mut new_actor = row(MediaKind::Person, "nm3200004");
        for m in [&mut movie, &mut other_movie, &mut old_actor, &mut new_actor] {
            m.save(db)
                .await
                .unwrap();
        }
        let genre = build_genre_relations_from_names(
            Uuid::nil(),
            &["Drama".to_string()],
            MediaKind::Genre,
        )[0]
        .1
        .clone();
        Media::upsert(db, &[genre.clone()])
            .await
            .unwrap();
        let link = |left_media_id: Uuid, right_media_id: Uuid| MediaRelation {
            left_media_id,
            right_media_id,
            ..Default::default()
        };
        MediaRelation::upsert(
            db,
            &[
                link(movie.id, old_actor.id),
                link(movie.id, genre.id),
                link(other_movie.id, old_actor.id),
            ],
        )
        .await
        .unwrap();

        MediaRelation::replace_by_right_kinds(
            db,
            movie.id,
            &[MediaKind::Person],
            &[link(movie.id, new_actor.id)],
        )
        .await
        .unwrap();

        let mut pairs: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT left_media_id, right_media_id FROM media_relations \
             WHERE left_media_id IN (?1, ?2)",
        )
        .bind(movie.id)
        .bind(other_movie.id)
        .fetch_all(db)
        .await
        .unwrap();
        pairs.sort();
        let mut expected = vec![
            (movie.id, new_actor.id),
            (movie.id, genre.id),
            (other_movie.id, old_actor.id),
        ];
        expected.sort();
        assert_eq!(pairs, expected);
    }

    #[tokio::test]
    async fn get_by_filter_skips_person_rows_when_people_not_requested() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let mut movie = Media {
            title: "Movie with cast and genre".into(),
            kind: MediaKind::Movie,
            external_ids: ExternalIds {
                imdb: NonEmptyString::try_new("tt6000001".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut person = Media {
            title: "Cast member".into(),
            kind: MediaKind::Person,
            ..Default::default()
        };
        let mut genre = Media {
            title: "Drama".into(),
            kind: MediaKind::Genre,
            ..Default::default()
        };
        for item in [&mut movie, &mut person, &mut genre] {
            item.save(db)
                .await
                .unwrap();
        }
        MediaRelation::upsert(
            db,
            &[
                MediaRelation {
                    left_media_id: movie.id,
                    right_media_id: person.id,
                    role: Some(RelationRole::Actor),
                    ..Default::default()
                },
                MediaRelation {
                    left_media_id: movie.id,
                    right_media_id: genre.id,
                    role: Some(RelationRole::Catalog),
                    ..Default::default()
                },
            ],
        )
        .await
        .unwrap();

        let result = Media::get_by_filter(
            db,
            &MediaFilter {
                id: Some(vec![movie.id]),
                include_relations: true,
                include_people: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let relations = result.records[0]
            .relations
            .as_ref()
            .unwrap();
        assert!(
            relations
                .iter()
                .any(|(_, related)| related.kind == MediaKind::Genre)
        );
        assert!(
            relations
                .iter()
                .all(|(_, related)| related.kind != MediaKind::Person)
        );
    }
}

#[cfg(test)]
mod dedup_tests {
    use super::*;
    use crate::{db::MediaIdRaw, integration_test::new_test_server};

    /// A search for "frozen", as AIO and TMDB answer it.
    #[test]
    fn search_results_with_the_same_title_and_year_and_no_conflicting_ids_are_one() {
        let movie =
            |title: &str, year: i32, imdb: Option<&str>, tmdb: Option<i64>| Media {
                id: Uuid::new_v4(),
                kind: MediaKind::Movie,
                title: title.to_string(),
                released_at: chrono::NaiveDate::from_ymd_opt(year, 6, 1)
                    .and_then(|d| d.and_hms_opt(0, 0, 0)),
                external_ids: ExternalIds {
                    imdb: imdb
                        .and_then(|id| NonEmptyString::try_new(id.to_string()).ok()),
                    tmdb,
                    ..Default::default()
                },
                ..Default::default()
            };
        let results = vec![
            // In the library, with both ids.
            movie("Frozen", 2010, Some("tt1323045"), Some(44363)),
            // AIO, IMDb only: another film, its IMDb id differs.
            movie("Frozen", 2010, Some("tt1611845"), None),
            movie("Frozen Land", 2005, Some("tt0388318"), None),
            // TMDB, TMDB only. 95174 differs from the stored film's TMDB id,
            // so it goes with AIO's.
            movie("Frozen", 2010, None, Some(95174)),
            movie("frozen land ", 2005, None, Some(18279)),
            // Same title, another year.
            movie("Frozen", 2005, None, Some(26041)),
            // No year: nothing to compare.
            Media {
                released_at: None,
                ..movie("Frozen Land", 2005, None, Some(1))
            },
        ];
        let kept: Vec<_> = Media::dedupe_by_title_year(results.clone())
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            kept,
            [
                results[0].id,
                results[1].id,
                results[2].id,
                results[5].id,
                results[6].id
            ]
        );
    }

    /// Phase 2: a stored row richer than the incoming item must still be
    /// found. Stored has `{imdb, kitsu}`, keyed under its kitsu-derived id;
    /// incoming only carries `{imdb}`. The old candidate-UUID scheme only
    /// ever generated candidates from the incoming item, so this always
    /// missed — the bug this phase fixes.
    #[tokio::test]
    async fn finds_a_stored_row_richer_than_the_incoming_item() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let imdb = NonEmptyString::try_new("tt37532356".to_string()).unwrap();
        let stored_ext = ExternalIds {
            imdb: Some(imdb.clone()),
            kitsu: Some(50023),
            ..Default::default()
        };
        let stored_raw = MediaIdRaw {
            kind: MediaKind::Series,
            external_ids: stored_ext.clone(),
            season: None,
            episode: None,
        };
        let mut stored = Media {
            id: Uuid::from(&stored_raw),
            title: "Stored".into(),
            kind: MediaKind::Series,
            external_ids: stored_ext,
            ..Default::default()
        };
        stored
            .save(&ctx.db)
            .await
            .unwrap();

        let incoming_ext = ExternalIds {
            imdb: Some(imdb),
            ..Default::default()
        };

        let found =
            Media::find_by_external_ids(&ctx.db, &MediaKind::Series, &incoming_ext)
                .await
                .expect("stored row should be found by its imdb id alone");
        assert_eq!(found, stored.id);

        let incoming = Media {
            id: Uuid::new_v4(),
            title: "Incoming".into(),
            kind: MediaKind::Series,
            external_ids: incoming_ext,
            ..Default::default()
        };
        let existing = Media::find_existing_id_by_ext(&ctx.db, &incoming).await;
        assert_eq!(
            existing,
            Some(stored.id),
            "find_existing_id_by_ext must delegate to the external-id lookup"
        );
    }

    /// Multi-match: incoming carries two ids that resolve to two different
    /// stored rows. The stronger id (imdb over custom_stremio_id) wins, per
    /// priority. Both stored rows carry an id from {imdb, custom_stremio_id}
    /// so each independently satisfies the Movie external-ID requirement.
    #[tokio::test]
    async fn strongest_id_wins_on_ambiguous_match() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let imdb_ext = ExternalIds {
            imdb: Some(NonEmptyString::try_new("tt9999999".to_string()).unwrap()),
            ..Default::default()
        };
        let imdb_raw = MediaIdRaw {
            kind: MediaKind::Movie,
            external_ids: imdb_ext.clone(),
            season: None,
            episode: None,
        };
        let mut imdb_row = Media {
            id: Uuid::from(&imdb_raw),
            title: "By imdb".into(),
            kind: MediaKind::Movie,
            external_ids: imdb_ext.clone(),
            ..Default::default()
        };
        imdb_row
            .save(&ctx.db)
            .await
            .unwrap();

        let stremio_ext = ExternalIds {
            custom_stremio_id: Some("addon:other".to_string()),
            ..Default::default()
        };
        let stremio_raw = MediaIdRaw {
            kind: MediaKind::Movie,
            external_ids: stremio_ext.clone(),
            season: None,
            episode: None,
        };
        let mut stremio_row = Media {
            id: Uuid::from(&stremio_raw),
            title: "By stremio id".into(),
            kind: MediaKind::Movie,
            external_ids: stremio_ext.clone(),
            ..Default::default()
        };
        stremio_row
            .save(&ctx.db)
            .await
            .unwrap();

        let incoming_ext = ExternalIds {
            imdb: imdb_ext.imdb,
            custom_stremio_id: stremio_ext.custom_stremio_id,
            ..Default::default()
        };

        let found =
            Media::find_by_external_ids(&ctx.db, &MediaKind::Movie, &incoming_ext)
                .await
                .expect("ambiguous match should still resolve");
        assert_eq!(found, imdb_row.id, "imdb outranks custom_stremio_id");
    }

    /// Regression: `json_extract` returns SQLite's INTEGER storage class for
    /// a numeric field like tmdb/tvdb/kitsu/deezer_*. Binding the probe as
    /// TEXT made the comparison `INTEGER = '123'` — SQLite never coerces
    /// across storage classes in a bare `=`, so this could never match.
    #[tokio::test]
    async fn matches_a_stored_row_by_tmdb_id_alone() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let mut stored = Media {
            id: Uuid::new_v4(),
            title: "Heat".into(),
            kind: MediaKind::Movie,
            external_ids: ExternalIds {
                imdb: Some(NonEmptyString::try_new("tt0113277".to_string()).unwrap()),
                tmdb: Some(949),
                ..Default::default()
            },
            ..Default::default()
        };
        stored
            .save(&ctx.db)
            .await
            .unwrap();

        let incoming_ext = ExternalIds {
            tmdb: Some(949),
            ..Default::default()
        };
        let found =
            Media::find_by_external_ids(&ctx.db, &MediaKind::Movie, &incoming_ext)
                .await;
        assert_eq!(found, Some(stored.id));
    }

    /// Phase 4: Artist/Album/Track dedup now runs through the same indexed
    /// external-id lookup as Movie/Series, not the deleted UUID-candidate
    /// fallback.
    #[tokio::test]
    async fn finds_a_stored_artist_by_deezer_id() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let ext = ExternalIds {
            deezer_artist: Some(123456),
            ..Default::default()
        };
        let mut artist = Media {
            id: Uuid::new_v4(),
            title: "Test Artist".into(),
            kind: MediaKind::Artist,
            external_ids: ext.clone(),
            ..Default::default()
        };
        artist
            .save(&ctx.db)
            .await
            .unwrap();

        let found =
            Media::find_by_external_ids(&ctx.db, &MediaKind::Artist, &ext).await;
        assert_eq!(found, Some(artist.id));
    }

    /// Album/Track accept either a deezer id or a youtube id (see
    /// `validate()`); both must be reachable by `find_by_external_ids`.
    #[tokio::test]
    async fn finds_a_stored_album_by_youtube_id_alone() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let ext = ExternalIds {
            youtube_id: Some("PLxyz".to_string()),
            ..Default::default()
        };
        let mut album = Media {
            id: Uuid::new_v4(),
            title: "Test Album".into(),
            kind: MediaKind::Album,
            external_ids: ext.clone(),
            ..Default::default()
        };
        album
            .save(&ctx.db)
            .await
            .unwrap();

        let found = Media::find_by_external_ids(&ctx.db, &MediaKind::Album, &ext).await;
        assert_eq!(found, Some(album.id));
    }
}

#[cfg(test)]
mod genre_ids_filter_tests {
    use super::*;
    use crate::integration_test::new_test_server;

    /// Regression test for the `genre_ids` filter rewrite: it used to be a
    /// correlated `EXISTS` re-evaluated per row of `media` (18s+ on a real
    /// library, since it gives the planner nothing on `media` itself to
    /// seek — see issue investigation), now an `id IN (SELECT ... FROM
    /// media_relations WHERE right_media_id IN (...))` semi-join that can
    /// seek `idx_media_relations_right_left`. Must keep matching exactly
    /// what it matched before: direct genre relations, plus tracks
    /// inheriting their parent album's genre (music genres are only ever
    /// persisted at album level, not per-track).
    #[tokio::test]
    async fn genre_ids_matches_direct_relations_and_track_album_fallback() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let genre_pairs = build_genre_relations_from_names(
            Uuid::nil(),
            &["Action".to_string()],
            MediaKind::Genre,
        );
        let genre = genre_pairs[0]
            .1
            .clone();
        Media::upsert(&ctx.db, &[genre.clone()])
            .await
            .unwrap();

        let mut tagged_movie = Media {
            id: Uuid::new_v4(),
            title: "Tagged Movie".into(),
            kind: MediaKind::Movie,
            external_ids: ExternalIds {
                imdb: NonEmptyString::try_new("tt3000001").ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        tagged_movie
            .save(&ctx.db)
            .await
            .unwrap();
        let mut untagged_movie = Media {
            id: Uuid::new_v4(),
            title: "Untagged Movie".into(),
            kind: MediaKind::Movie,
            external_ids: ExternalIds {
                imdb: NonEmptyString::try_new("tt3000002").ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        untagged_movie
            .save(&ctx.db)
            .await
            .unwrap();
        MediaRelation::upsert(
            &ctx.db,
            &[MediaRelation {
                left_media_id: tagged_movie.id,
                right_media_id: genre.id,
                ..Default::default()
            }],
        )
        .await
        .unwrap();

        let mut tagged_album = Media {
            id: Uuid::new_v4(),
            title: "Tagged Album".into(),
            kind: MediaKind::Album,
            external_ids: ExternalIds {
                deezer_album: Some(3000003),
                ..Default::default()
            },
            ..Default::default()
        };
        tagged_album
            .save(&ctx.db)
            .await
            .unwrap();
        let mut untagged_album = Media {
            id: Uuid::new_v4(),
            title: "Untagged Album".into(),
            kind: MediaKind::Album,
            external_ids: ExternalIds {
                deezer_album: Some(3000004),
                ..Default::default()
            },
            ..Default::default()
        };
        untagged_album
            .save(&ctx.db)
            .await
            .unwrap();
        MediaRelation::upsert(
            &ctx.db,
            &[MediaRelation {
                left_media_id: tagged_album.id,
                right_media_id: genre.id,
                ..Default::default()
            }],
        )
        .await
        .unwrap();

        let mut track_in_tagged_album = Media {
            id: Uuid::new_v4(),
            title: "Track In Tagged Album".into(),
            kind: MediaKind::Track,
            parent_id: Some(tagged_album.id),
            external_ids: ExternalIds {
                deezer_track: Some(3000005),
                ..Default::default()
            },
            ..Default::default()
        };
        track_in_tagged_album
            .save(&ctx.db)
            .await
            .unwrap();
        let mut track_in_untagged_album = Media {
            id: Uuid::new_v4(),
            title: "Track In Untagged Album".into(),
            kind: MediaKind::Track,
            parent_id: Some(untagged_album.id),
            external_ids: ExternalIds {
                deezer_track: Some(3000006),
                ..Default::default()
            },
            ..Default::default()
        };
        track_in_untagged_album
            .save(&ctx.db)
            .await
            .unwrap();

        let result = Media::get_by_filter(
            &ctx.db,
            &MediaFilter {
                genre_ids: Some(vec![genre.id]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let names: std::collections::HashSet<String> = result
            .records
            .iter()
            .map(|m| {
                m.title
                    .clone()
            })
            .collect();

        assert!(
            names.contains("Tagged Movie"),
            "direct movie relation should match: {names:?}"
        );
        assert!(
            !names.contains("Untagged Movie"),
            "unrelated movie should not match: {names:?}"
        );
        assert!(
            names.contains("Track In Tagged Album"),
            "track should inherit its album's genre: {names:?}"
        );
        assert!(
            !names.contains("Track In Untagged Album"),
            "track in an unrelated album should not match: {names:?}"
        );
    }

    /// `hidden_by_policy` follows the listing rules: a title the policy hides
    /// is reported, a stream follows its title, containers and people always
    /// pass, a title without a database row (a remote search result) counts as
    /// hidden, and a policy that restricts nothing (or only hides collections)
    /// hides nothing.
    #[tokio::test]
    async fn hidden_by_policy_follows_the_listing_rules() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let movie = |age: i32, tmdb: i64| Media {
            kind: MediaKind::Movie,
            certification_age: Some(age),
            external_ids: ExternalIds {
                tmdb: Some(tmdb),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut kids = movie(0, 9_000_101);
        let mut adult = movie(16, 9_000_102);
        kids.save(&db)
            .await
            .unwrap();
        adult
            .save(&db)
            .await
            .unwrap();
        let mut adult_stream = Media {
            kind: MediaKind::Stream,
            parent_id: Some(adult.id),
            ..Default::default()
        };
        adult_stream
            .save(&db)
            .await
            .unwrap();
        let remote = movie(0, 9_000_103);
        let items = [
            kids.clone(),
            adult.clone(),
            adult_stream.clone(),
            remote.clone(),
            Media {
                kind: MediaKind::Collection,
                ..Default::default()
            },
            Media {
                kind: MediaKind::Person,
                ..Default::default()
            },
        ];

        let mut user = crate::db::User {
            policy: Some(sqlx::types::Json(crate::api::UserPolicy::default())),
            ..Default::default()
        };
        let hidden = Media::hidden_by_policy(&db, &user, &items)
            .await
            .unwrap();
        assert!(hidden.is_empty(), "an unrestricted policy hid {hidden:?}");

        // Hiding a collection hides that collection row only, not content.
        user.policy
            .as_mut()
            .unwrap()
            .0
            .filter_rules = Some(remux_sdks::remux::CollectionFilter {
            groups: vec![remux_sdks::remux::FilterGroup {
                rules: vec![remux_sdks::remux::FilterRule::CollectionId {
                    op: remux_sdks::remux::SetOp::NotIn,
                    ids: vec![Uuid::from_u128(1)],
                }],
                ..Default::default()
            }],
            ..Default::default()
        });
        let hidden = Media::hidden_by_policy(&db, &user, &items)
            .await
            .unwrap();
        assert!(hidden.is_empty(), "a collection-only policy hid {hidden:?}");

        user.policy
            .as_mut()
            .unwrap()
            .0
            .max_parental_rating = Some(12);
        let hidden = Media::hidden_by_policy(&db, &user, &items)
            .await
            .unwrap();
        assert_eq!(
            hidden,
            HashSet::from([adult.id, adult_stream.id, remote.id])
        );
    }

    /// Similar titles apply the user's policy in the query that picks the page:
    /// hidden titles take no slot, so a page stays full, and the total leaves
    /// them out.
    #[tokio::test]
    async fn similar_by_genres_applies_policy_before_paging() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let mut genre = Media {
            kind: MediaKind::Genre,
            ..Default::default()
        };
        genre
            .save(&db)
            .await
            .unwrap();
        let mut source = Media {
            kind: MediaKind::Movie,
            certification_age: Some(0),
            external_ids: ExternalIds {
                tmdb: Some(9_000_200),
                ..Default::default()
            },
            ..Default::default()
        };
        source
            .save(&db)
            .await
            .unwrap();
        let mut movies = vec![source.id];
        let mut kids = HashSet::new();
        // Adult titles come first, so they would fill the page if they were
        // dropped only after it was cut.
        for (i, age) in [16, 16, 16, 0, 0, 0]
            .into_iter()
            .enumerate()
        {
            let mut m = Media {
                kind: MediaKind::Movie,
                certification_age: Some(age),
                external_ids: ExternalIds {
                    tmdb: Some(9_000_201 + i as i64),
                    ..Default::default()
                },
                ..Default::default()
            };
            m.save(&db)
                .await
                .unwrap();
            if age == 0 {
                kids.insert(m.id);
            }
            movies.push(m.id);
        }
        let links: Vec<MediaRelation> = movies
            .iter()
            .map(|id| MediaRelation {
                left_media_id: *id,
                right_media_id: genre.id,
                ..Default::default()
            })
            .collect();
        MediaRelation::upsert(&db, &links)
            .await
            .unwrap();

        let mut user = crate::db::User {
            policy: Some(sqlx::types::Json(crate::api::UserPolicy::default())),
            ..Default::default()
        };
        let (page, total) = Media::get_similar_by_genres(&db, &source.id, &user, 3, 0)
            .await
            .unwrap();
        assert_eq!((page.len(), total), (3, 6), "unrestricted user");

        user.policy
            .as_mut()
            .unwrap()
            .0
            .max_parental_rating = Some(12);
        let (page, total) = Media::get_similar_by_genres(&db, &source.id, &user, 3, 0)
            .await
            .unwrap();
        let ids: HashSet<Uuid> = page
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, kids, "the page holds only visible titles");
        assert_eq!(total, 3, "the total leaves out hidden titles");
    }

    /// The genre counts behind the weights are cached, so a second request
    /// runs no counting queries and scores the same until they expire.
    #[tokio::test]
    async fn similar_by_genres_caches_genre_counts() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let mut genre = Media {
            kind: MediaKind::Genre,
            ..Default::default()
        };
        genre
            .save(&db)
            .await
            .unwrap();
        let save_movie = |i: i64| {
            let db = db.clone();
            async move {
                let mut m = Media {
                    kind: MediaKind::Movie,
                    external_ids: ExternalIds {
                        tmdb: Some(9_000_400 + i),
                        ..Default::default()
                    },
                    ..Default::default()
                };
                m.save(&db)
                    .await
                    .unwrap();
                m.id
            }
        };
        let (source, other) = (save_movie(0).await, save_movie(1).await);
        let links: Vec<MediaRelation> = [source, other]
            .iter()
            .map(|id| MediaRelation {
                left_media_id: *id,
                right_media_id: genre.id,
                ..Default::default()
            })
            .collect();
        MediaRelation::upsert(&db, &links)
            .await
            .unwrap();
        let user = crate::db::User {
            policy: Some(sqlx::types::Json(crate::api::UserPolicy::default())),
            ..Default::default()
        };

        let (first, _) = Media::get_similar_by_genres(&db, &source, &user, 6, 0)
            .await
            .unwrap();
        assert_eq!(first.len(), 1);
        assert!((first[0].1 - (3.0f64 / 2.0).ln()).abs() < 1e-9);

        // More movies would make the genre rarer, but the cached counts
        // still apply.
        for i in 2..6 {
            save_movie(i).await;
        }
        let (second, _) = Media::get_similar_by_genres(&db, &source, &user, 6, 0)
            .await
            .unwrap();
        assert_eq!(second, first);
    }

    /// Similar titles weight each shared genre by its rarity: sharing a genre
    /// few titles have counts for more than sharing one most titles have.
    #[tokio::test]
    async fn similar_by_genres_weights_rare_genres_higher() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let mut genres = HashMap::new();
        for name in [
            "Animation",
            "Adventure",
            "Comedy",
            "Family",
            "Fantasy",
            "Action",
        ] {
            let mut g = Media {
                kind: MediaKind::Genre,
                title: name.into(),
                ..Default::default()
            };
            g.save(&db)
                .await
                .unwrap();
            genres.insert(name, g.id);
        }
        let library: [(&str, &[&str]); 12] = [
            ("Toy Story", &["Animation", "Adventure", "Comedy", "Family"]),
            ("The Hangover", &["Comedy"]),
            ("Superbad", &["Comedy"]),
            ("Mean Girls", &["Comedy"]),
            ("Bridesmaids", &["Comedy"]),
            ("Step Brothers", &["Comedy"]),
            ("Home Alone", &["Comedy", "Family"]),
            ("Raiders of the Lost Ark", &["Adventure", "Action"]),
            ("Ratatouille", &["Animation", "Comedy"]),
            ("Finding Nemo", &["Animation", "Family"]),
            ("Jumanji", &["Adventure", "Comedy", "Family", "Fantasy"]),
            ("Up", &["Animation", "Adventure", "Comedy", "Family"]),
        ];
        let mut titles = HashMap::new();
        let mut links = Vec::new();
        for (i, (title, movie_genres)) in library
            .iter()
            .enumerate()
        {
            let mut m = Media {
                kind: MediaKind::Movie,
                title: (*title).into(),
                external_ids: ExternalIds {
                    tmdb: Some(9_000_300 + i as i64),
                    ..Default::default()
                },
                ..Default::default()
            };
            m.save(&db)
                .await
                .unwrap();
            titles.insert(m.id, *title);
            for g in *movie_genres {
                links.push(MediaRelation {
                    left_media_id: m.id,
                    right_media_id: genres[g],
                    ..Default::default()
                });
            }
        }
        MediaRelation::upsert(&db, &links)
            .await
            .unwrap();
        let source = titles
            .iter()
            .find(|(_, t)| **t == "Toy Story")
            .map(|(id, _)| *id)
            .unwrap();

        let user = crate::db::User {
            policy: Some(sqlx::types::Json(crate::api::UserPolicy::default())),
            ..Default::default()
        };
        let (page, total) = Media::get_similar_by_genres(&db, &source, &user, 6, 0)
            .await
            .unwrap();
        let ranked: Vec<&str> = page
            .iter()
            .map(|(id, _)| titles[id])
            .collect();
        assert_eq!(
            ranked,
            [
                "Up",
                "Jumanji",
                "Finding Nemo",
                "Ratatouille",
                "Home Alone",
                "Raiders of the Lost Ark",
            ],
            "titles sharing rarer genres rank first"
        );
        assert_eq!(total, 11);
    }

    /// A filter without a limit can match more rows than SQLite allows bound
    /// variables in one statement (32766). The per-record follow-up lookups
    /// (tags, images, relations, user state) must still work for such a result.
    #[tokio::test]
    async fn get_by_filter_handles_more_records_than_sqlite_variable_limit() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();

        const N: i64 = 33_000;
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1) \
             INSERT INTO media (id, title, kind, external_ids, locked_fields, created_at, updated_at) \
             SELECT randomblob(16), 'movie ' || i, 'movie', '{}', '[]', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP FROM n",
        )
        .bind(N)
        .execute(&db)
        .await
        .unwrap();

        let result = Media::get_by_filter(
            &db,
            &MediaFilter {
                kind: Some(vec![MediaKind::Movie]),
                include_relations: true,
                include_user_state: true,
                user_id: Some(Uuid::new_v4()),
                ..Default::default()
            },
        )
        .await
        .expect("get_by_filter must not fail on a large result");
        assert_eq!(
            result
                .records
                .len() as i64,
            N
        );
    }

    /// Same limit for the per-kind count lookups: those errors are only
    /// logged, so a big unpaged Persons or Series listing used to come back
    /// with every count missing instead of failing.
    #[tokio::test]
    async fn get_by_filter_counts_more_records_than_sqlite_variable_limit() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();

        const N: i64 = 33_000;
        let movie_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO media (id, title, kind, external_ids, locked_fields, created_at, updated_at) \
             VALUES (?1, 'the movie', 'movie', '{}', '[]', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        )
        .bind(movie_id)
        .execute(&db)
        .await
        .unwrap();
        // N people all credited in the one movie, and N series with one episode each.
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1) \
             INSERT INTO media (id, title, kind, external_ids, locked_fields, created_at, updated_at) \
             SELECT randomblob(16), k || ' ' || i, k, '{}', '[]', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP \
             FROM n, (SELECT 'person' AS k UNION ALL SELECT 'series')",
        )
        .bind(N)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO media_relations (relation_id, left_media_id, right_media_id, role) \
             SELECT lower(hex(randomblob(16))), ?1, id, 'actor' FROM media WHERE kind = 'person'",
        )
        .bind(movie_id)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO media (id, title, kind, grandparent_id, external_ids, locked_fields, created_at, updated_at) \
             SELECT randomblob(16), 'episode', 'episode', id, '{}', '[]', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP \
             FROM media WHERE kind = 'series'",
        )
        .execute(&db)
        .await
        .unwrap();

        let people = Media::get_by_filter(
            &db,
            &MediaFilter {
                kind: Some(vec![MediaKind::Person]),
                include_child_count: true,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records;
        assert_eq!(people.len() as i64, N);
        assert!(
            people
                .iter()
                .all(|p| p.movie_count == Some(1) && p.child_count == Some(1)),
            "every person should have a movie count of 1"
        );

        let series = Media::get_by_filter(
            &db,
            &MediaFilter {
                kind: Some(vec![MediaKind::Series]),
                include_child_count: true,
                include_user_state: true,
                user_id: Some(Uuid::new_v4()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records;
        assert_eq!(series.len() as i64, N);
        assert!(
            series
                .iter()
                .all(|s| s.recursive_item_count == Some(1)
                    && s.unplayed_item_count == Some(1)),
            "every series should have one (unplayed) episode"
        );
    }

    async fn save_titled(db: &sqlx::SqlitePool, title: &str, kind: MediaKind) -> Uuid {
        let collection_kind =
            (kind == MediaKind::Collection).then_some(CollectionKind::Manual);
        let external_ids = if kind == MediaKind::Collection {
            ExternalIds::default()
        } else {
            ExternalIds {
                imdb: NonEmptyString::try_new(format!(
                    "tt_{}",
                    title.replace(' ', "_")
                ))
                .ok(),
                ..Default::default()
            }
        };
        let mut m = Media {
            title: title.to_string(),
            kind,
            collection_kind,
            external_ids,
            ..Default::default()
        };
        m.save(db)
            .await
            .unwrap();
        m.id
    }

    fn collection_id_filter(
        op: remux_sdks::remux::SetOp,
        ids: Vec<Uuid>,
    ) -> remux_sdks::remux::CollectionFilter {
        remux_sdks::remux::CollectionFilter {
            groups: vec![remux_sdks::remux::FilterGroup {
                rules: vec![remux_sdks::remux::FilterRule::CollectionId { op, ids }],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    async fn titles_of(db: &sqlx::SqlitePool, filter: MediaFilter) -> Vec<String> {
        Media::get_by_filter(db, &filter)
            .await
            .unwrap()
            .records
            .into_iter()
            .map(|m| m.title)
            .collect()
    }

    /// A smart collection of collections picks its members by collection id.
    #[tokio::test]
    async fn smart_collection_of_collections_selects_members_by_collection_id() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let a = save_titled(db, "Pick A", MediaKind::Collection).await;
        let b = save_titled(db, "Pick B", MediaKind::Collection).await;
        save_titled(db, "Leave C", MediaKind::Collection).await;

        let titles = titles_of(
            db,
            MediaFilter {
                kind: Some(vec![MediaKind::Collection]),
                filter_rules: Some(collection_id_filter(
                    remux_sdks::remux::SetOp::In,
                    vec![a, b],
                )),
                ..Default::default()
            },
        )
        .await;
        let mut got = titles.clone();
        got.sort();
        assert_eq!(got, vec!["Pick A", "Pick B"], "{titles:?}");
    }

    /// A user policy's collection rule hides collection rows; it must never
    /// be applied to media, whose ids are never collection ids (#588).
    #[tokio::test]
    async fn policy_collection_rule_does_not_filter_content() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        save_titled(db, "Policy Movie One", MediaKind::Movie).await;
        save_titled(db, "Policy Movie Two", MediaKind::Movie).await;
        let some_collection =
            save_titled(db, "Some Collection", MediaKind::Collection).await;

        for op in [
            remux_sdks::remux::SetOp::In,
            remux_sdks::remux::SetOp::NotIn,
        ] {
            let titles = titles_of(
                db,
                MediaFilter {
                    kind: Some(vec![MediaKind::Movie]),
                    policy_filter: Some(collection_id_filter(
                        op,
                        vec![some_collection],
                    )),
                    ..Default::default()
                },
            )
            .await;
            assert!(
                titles.contains(&"Policy Movie One".to_string()),
                "{titles:?}"
            );
            assert!(
                titles.contains(&"Policy Movie Two".to_string()),
                "{titles:?}"
            );
        }
    }

    #[tokio::test]
    async fn policy_collection_rule_still_hides_and_allows_collection_rows() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let shown = save_titled(db, "Shown Collection", MediaKind::Collection).await;
        let hidden = save_titled(db, "Hidden Collection", MediaKind::Collection).await;

        let hide = titles_of(
            db,
            MediaFilter {
                kind: Some(vec![MediaKind::Collection]),
                policy_filter: Some(collection_id_filter(
                    remux_sdks::remux::SetOp::NotIn,
                    vec![hidden],
                )),
                ..Default::default()
            },
        )
        .await;
        assert!(hide.contains(&"Shown Collection".to_string()), "{hide:?}");
        assert!(!hide.contains(&"Hidden Collection".to_string()), "{hide:?}");

        let only = titles_of(
            db,
            MediaFilter {
                kind: Some(vec![MediaKind::Collection]),
                policy_filter: Some(collection_id_filter(
                    remux_sdks::remux::SetOp::In,
                    vec![shown],
                )),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(only, vec!["Shown Collection"], "{only:?}");
    }

    /// A policy `CollectionTag` rule shows or hides collection rows by tag
    /// (case-insensitively), like `CollectionId`, and leaves content alone
    /// (#589).
    #[tokio::test]
    async fn policy_collection_tag_rule_hides_and_allows_collection_rows() {
        use remux_sdks::remux::{CollectionFilter, FilterGroup, FilterRule, SetOp};

        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let mine = save_titled(db, "Picks For Anna", MediaKind::Collection).await;
        let theirs = save_titled(db, "Picks For Ben", MediaKind::Collection).await;
        save_titled(db, "Untagged Collection", MediaKind::Collection).await;
        save_titled(db, "Tag Rule Movie", MediaKind::Movie).await;
        for (id, tag) in [(mine, "for:anna"), (theirs, "For:Ben")] {
            sqlx::query("INSERT INTO media_tags (media_id, tag) VALUES (?, ?)")
                .bind(id)
                .bind(tag)
                .execute(db)
                .await
                .unwrap();
        }
        let tag_filter = |op: SetOp, tag: &str| CollectionFilter {
            groups: vec![FilterGroup {
                rules: vec![FilterRule::CollectionTag {
                    op,
                    values: vec![tag.to_string()],
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let collections = |policy| MediaFilter {
            kind: Some(vec![MediaKind::Collection]),
            policy_filter: Some(policy),
            ..Default::default()
        };

        let hide =
            titles_of(db, collections(tag_filter(SetOp::NotIn, "FOR:BEN"))).await;
        assert!(hide.contains(&"Picks For Anna".to_string()), "{hide:?}");
        assert!(
            hide.contains(&"Untagged Collection".to_string()),
            "{hide:?}"
        );
        assert!(!hide.contains(&"Picks For Ben".to_string()), "{hide:?}");

        let only = titles_of(db, collections(tag_filter(SetOp::In, "for:anna"))).await;
        assert_eq!(only, vec!["Picks For Anna"]);

        // An id rule and a tag rule both allow: a row passes either.
        let mut both = tag_filter(SetOp::In, "for:anna");
        both.groups[0]
            .rules
            .push(FilterRule::CollectionId {
                op: SetOp::In,
                ids: vec![theirs],
            });
        let mut got = titles_of(db, collections(both)).await;
        got.sort();
        assert_eq!(got, vec!["Picks For Anna", "Picks For Ben"]);

        for op in [SetOp::In, SetOp::NotIn] {
            let movies = titles_of(
                db,
                MediaFilter {
                    kind: Some(vec![MediaKind::Movie]),
                    policy_filter: Some(tag_filter(op, "for:anna")),
                    ..Default::default()
                },
            )
            .await;
            assert!(movies.contains(&"Tag Rule Movie".to_string()), "{movies:?}");
        }
    }

    /// The child count of a smart collection of collections must match what
    /// opening it shows: members the user's policy hides are not counted.
    #[tokio::test]
    async fn smart_collection_child_count_excludes_collections_the_policy_hides() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let a = save_titled(db, "Count A", MediaKind::Collection).await;
        let b = save_titled(db, "Count B", MediaKind::Collection).await;
        let mut parent = Media {
            title: "Smart Parent".to_string(),
            kind: MediaKind::Collection,
            collection_kind: Some(CollectionKind::Smart),
            collection_media_kind: Some(CollectionMediaKind::Collection),
            collection_smart_filter: Some(collection_id_filter(
                remux_sdks::remux::SetOp::In,
                vec![a, b],
            )),
            ..Default::default()
        };
        parent
            .save(db)
            .await
            .unwrap();

        let count_with = |policy: Option<remux_sdks::remux::CollectionFilter>| {
            let parent_id = parent.id;
            async move {
                Media::get_by_filter(
                    db,
                    &MediaFilter {
                        id: Some(vec![parent_id]),
                        kind: Some(vec![MediaKind::Collection]),
                        include_child_count: true,
                        policy_filter: policy,
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .records
                .into_iter()
                .next()
                .and_then(|m| m.child_count)
            }
        };

        assert_eq!(count_with(None).await, Some(2));
        assert_eq!(
            count_with(Some(collection_id_filter(
                remux_sdks::remux::SetOp::NotIn,
                vec![b]
            )))
            .await,
            Some(1),
            "the hidden member must not be counted"
        );
    }

    /// `/userviews` only needs to know whether a smart collection has members:
    /// empty ones are dropped, the others are kept without a reported count.
    #[tokio::test]
    async fn childless_smart_collections_are_dropped_without_counting() {
        use remux_sdks::remux::{CollectionFilter, FilterGroup, FilterRule, SetOp};
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        save_titled(db, "A movie", MediaKind::Movie).await;
        let mut ids = Vec::new();
        for (title, rules) in [
            ("Filled", vec![]),
            (
                "Empty",
                vec![FilterRule::Genre {
                    op: SetOp::Is,
                    values: vec!["No such genre".into()],
                }],
            ),
        ] {
            let mut c = Media {
                title: title.to_string(),
                kind: MediaKind::Collection,
                collection_kind: Some(CollectionKind::Smart),
                collection_media_kind: Some(CollectionMediaKind::Movie),
                collection_smart_filter: Some(CollectionFilter {
                    groups: vec![FilterGroup {
                        rules,
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                promoted: true,
                ..Default::default()
            };
            c.save(db)
                .await
                .unwrap();
            ids.push(c.id);
        }
        let query = |include_child_count| {
            let ids = ids.clone();
            async move {
                Media::get_by_filter(
                    db,
                    &MediaFilter {
                        id: Some(ids),
                        kind: Some(vec![MediaKind::Collection]),
                        exclude_childless: true,
                        include_child_count,
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .records
            }
        };

        let records = query(false).await;
        assert_eq!(
            records
                .iter()
                .map(|m| m
                    .title
                    .as_str())
                .collect::<Vec<_>>(),
            vec!["Filled"]
        );
        assert_eq!(records[0].child_count, None);

        let counted = query(true).await;
        assert_eq!(counted.len(), 1);
        assert_eq!(counted[0].child_count, Some(1));
    }

    /// A person's filmography (and a studio's titles) must be driven from
    /// `idx_media_relations_right_left`: the person has a few dozen credits,
    /// while a correlated EXISTS makes SQLite walk every movie and series
    /// and probe the relation index once per row. On a 93K-title library that
    /// was 0.25 s per query, and opening a cast member in Infuse fires enough
    /// of them in parallel to hit the 30 s get_by_filter timeout.
    #[tokio::test]
    async fn person_and_studio_filters_seek_the_relation_index() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let person_ids = [Uuid::new_v4(), Uuid::new_v4()];
        let mut qb = sqlx::QueryBuilder::new(
            "EXPLAIN QUERY PLAN SELECT id FROM media WHERE kind IN ('movie', 'series')",
        );
        push_related_to_any(&mut qb, &person_ids);
        let plan = qb
            .build()
            .fetch_all(&db)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<String, _>(3))
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            plan.contains("SEARCH mr USING COVERING INDEX idx_media_relations_right_left (right_media_id=?)"),
            "relation filter must seek the people/studios side first; plan: {plan}"
        );
        assert!(
            !plan.contains("CORRELATED"),
            "relation filter must not re-run per media row; plan: {plan}"
        );
        assert!(
            !plan.contains("SEARCH media USING INDEX idx_media_kind"),
            "relation filter must not walk every movie and series; plan: {plan}"
        );
    }

    /// The watchlist and ignore filters list the user's few flagged rows
    /// from the partial index and look the media up from there. A
    /// per-media-row `EXISTS` would probe `user_media_state` for every movie
    /// and series in the library.
    #[tokio::test]
    async fn user_flag_filters_seek_the_partial_index() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let user = Uuid::new_v4();
        for (column, index) in [
            ("watchlist", "idx_ums_user_watchlist"),
            ("ignored", "idx_ums_user_ignored"),
        ] {
            let mut qb = sqlx::QueryBuilder::new(
                "EXPLAIN QUERY PLAN SELECT id FROM media WHERE kind IN ('movie', 'series')",
            );
            push_user_flag_filter(&mut qb, Some(user), column, Some(true));
            let plan = qb
                .build()
                .fetch_all(&db)
                .await
                .unwrap()
                .iter()
                .map(|r| r.get::<String, _>(3))
                .collect::<Vec<_>>()
                .join(" | ");
            assert!(
                plan.contains(&format!("USING COVERING INDEX {index} (user_id=?)")),
                "{column} filter must seek the flagged rows; plan: {plan}"
            );
            assert!(
                !plan.contains("CORRELATED"),
                "{column} filter must not re-run per media row; plan: {plan}"
            );
        }
    }

    /// The person filter keeps returning exactly the titles the person is
    /// credited in, of the requested kinds.
    #[tokio::test]
    async fn person_ids_filter_returns_only_credited_titles() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let title = |kind: MediaKind, name: &str, imdb: &str| Media {
            id: Uuid::new_v4(),
            title: name.into(),
            kind,
            external_ids: ExternalIds {
                imdb: NonEmptyString::try_new(imdb).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut person = title(MediaKind::Person, "Actor", "nm3100001");
        let mut credited_movie = title(MediaKind::Movie, "Credited Movie", "tt3100002");
        let mut credited_series =
            title(MediaKind::Series, "Credited Series", "tt3100003");
        let mut other_movie = title(MediaKind::Movie, "Other Movie", "tt3100004");
        for m in [
            &mut person,
            &mut credited_movie,
            &mut credited_series,
            &mut other_movie,
        ] {
            m.save(&ctx.db)
                .await
                .unwrap();
        }
        MediaRelation::upsert(
            &ctx.db,
            &[credited_movie.id, credited_series.id].map(|left_media_id| {
                MediaRelation {
                    left_media_id,
                    right_media_id: person.id,
                    ..Default::default()
                }
            }),
        )
        .await
        .unwrap();

        let result = Media::get_by_filter(
            &ctx.db,
            &MediaFilter {
                kind: Some(vec![MediaKind::Movie, MediaKind::Series]),
                person_ids: Some(vec![person.id]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut names: Vec<String> = result
            .records
            .into_iter()
            .map(|m| m.title)
            .collect();
        names.sort();
        assert_eq!(names, vec!["Credited Movie", "Credited Series"]);
    }
}

#[cfg(test)]
mod played_filter_plan_tests {
    use super::*;

    /// `sqlite_stat1` rows for `media` and `user_media_state` exactly as the
    /// server's own `PRAGMA optimize` left them on a real library (1.93M media
    /// rows, ~1.55M of them episodes). Sampled stats like these put every
    /// `kind` at ~400 rows (`idx_media_kind_grandparent '1933995 401 59'`).
    const SAMPLED_STATS: &[(&str, &str, &str)] = &[
        (
            "user_media_state",
            "idx_user_media_state_media_raw",
            "2456 1",
        ),
        ("user_media_state", "idx_ums_media_id", "2458 1"),
        (
            "user_media_state",
            "idx_ums_user_last_played",
            "2458 2001 401",
        ),
        ("user_media_state", "idx_ums_user_media", "2458 2001 1 1 1"),
        (
            "user_media_state",
            "idx_ums_user_play_state",
            "2458 2001 1001 286 1 1 1",
        ),
        (
            "user_media_state",
            "sqlite_autoindex_user_media_state_1",
            "2458 2001 1",
        ),
        ("media", "idx_media_created_epoch", "1933995 401"),
        ("media", "idx_media_kind_created_epoch", "1933995 401 7"),
        ("media", "idx_media_kind_released_at", "1933995 401 36"),
        ("media", "idx_media_ext_stremio_id", "0 0"),
        ("media", "idx_media_ext_kitsu", "0 0"),
        ("media", "idx_media_ext_tvdb", "29649 1"),
        ("media", "idx_media_ext_tmdb", "1825840 4"),
        ("media", "idx_media_ext_imdb", "57497 1"),
        ("media", "idx_media_ext_stremio_id_unique", "0 0 0"),
        ("media", "idx_media_ext_kitsu_unique", "0 0 0"),
        ("media", "idx_media_ext_tvdb_unique", "12307 2001 1"),
        ("media", "idx_media_ext_tmdb_unique", "61290 2001 1"),
        ("media", "idx_media_ext_imdb_unique", "57497 2001 1"),
        ("media", "idx_media_ext_youtube_id", "0 0"),
        ("media", "idx_media_ext_deezer_track", "166 1"),
        ("media", "idx_media_ext_deezer_album", "253 3"),
        ("media", "idx_media_ext_deezer_artist", "88 4"),
        (
            "media",
            "idx_media_grandparent_kind_idx",
            "1268697 55 9 9 1",
        ),
        ("media", "idx_media_parent_kind_idx", "1284856 19 19 1"),
        ("media", "idx_media_parent_kind_release", "1933995 37 36 3"),
        ("media", "idx_media_kind_avail_sentinel", "1933995 401 36"),
        ("media", "idx_media_released_year", "1292783 52"),
        ("media", "idx_media_id_kind_gp", "1933995 1 1 1"),
        ("media", "idx_media_kind_lower_title", "1933995 401 1"),
        ("media", "idx_media_kind_title_avail", "1933995 401 1 1 1"),
        ("media", "idx_media_kind_grandparent", "1933995 401 59"),
        ("media", "idx_media_kind_enabled", "1933995 401 401"),
        ("media", "idx_media_live_end", "1933995 8"),
        ("media", "idx_media_digital_released_at", "1933995 4"),
        ("media", "idx_media_released_at", "1933995 4"),
        ("media", "idx_media_title", "1933995 1"),
        ("media", "idx_media_idx", "1933995 2001"),
        ("media", "sqlite_autoindex_media_1", "1933995 1"),
    ];

    async fn plan_with_sampled_stats(sql: &str, user_id: Option<&Uuid>) -> String {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        sqlx::query("ANALYZE")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("DELETE FROM sqlite_stat1")
            .execute(&db)
            .await
            .unwrap();
        for (tbl, idx, stat) in SAMPLED_STATS {
            sqlx::query("INSERT INTO sqlite_stat1 (tbl, idx, stat) VALUES (?, ?, ?)")
                .bind(tbl)
                .bind(idx)
                .bind(stat)
                .execute(&db)
                .await
                .unwrap();
        }
        // Reload the planner's statistics from sqlite_stat1.
        sqlx::query("ANALYZE sqlite_schema")
            .execute(&db)
            .await
            .unwrap();
        let mut q = sqlx::query(sql);
        if let Some(user_id) = user_id {
            q = q.bind(user_id);
            q = q.bind(user_id);
        }
        q.fetch_all(&db)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<String, _>(3))
            .collect::<Vec<_>>()
            .join(" | ")
    }

    fn assert_rollup_starts_from_play_state(plan: &str) {
        let rollup: Vec<&str> = plan
            .split(" | ")
            .skip_while(|step| !step.starts_with("UNION"))
            .skip(1)
            .collect();
        assert!(
            rollup.len() == 2
                && rollup[0].starts_with("SEARCH ums ")
                && rollup[1].starts_with("SEARCH ep ")
                && rollup[1].contains("(id=?"),
            "the rollup must look episodes up by id from the user's play state; plan: {plan}"
        );
        assert!(
            !plan.contains("idx_media_kind_grandparent"),
            "the rollup must not walk every episode in the library; plan: {plan}"
        );
    }

    #[tokio::test]
    async fn unplayed_filter_uses_composite_user_media_index() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let user_id = Uuid::new_v4();
        let plan = sqlx::query(
            "EXPLAIN QUERY PLAN SELECT media.id FROM media WHERE kind IN ('movie', 'series') \
             AND NOT EXISTS (SELECT 1 FROM user_media_state ums \
                             WHERE ums.media_id = media.id AND ums.user_id = ? \
                               AND ums.play_count > 0)",
        )
        .bind(user_id)
        .fetch_all(&db)
        .await
        .unwrap()
        .iter()
        .map(|row| row.get::<String, _>(3))
        .collect::<Vec<_>>()
        .join(" | ");

        assert!(
            plan.contains(
                "SEARCH ums USING INDEX idx_ums_user_media (user_id=? AND media_id=?)"
            ) || plan.contains(
                "SEARCH ums USING INDEX sqlite_autoindex_user_media_state_1 (user_id=? AND media_id=?)"
            ),
            "IsUnplayed must probe a composite (user_id, media_id) index; plan: {plan}"
        );
        assert!(
            !plan.contains("SCAN ums"),
            "IsUnplayed must not scan user_media_state; plan: {plan}"
        );
    }

    /// The played=true filter (Played / IsPlayed in item listings) rolls
    /// episode plays up to their series. With the stats `PRAGMA optimize`
    /// leaves behind, a plain JOIN lets SQLite start from
    /// `idx_media_kind_grandparent` and walk every episode in the library
    /// (0.92 s per query on 1.55M episodes) instead of the user's few hundred
    /// play-state rows (0.017 s).
    #[tokio::test]
    async fn played_filter_rollup_starts_from_play_state() {
        let user_id = Uuid::new_v4();
        let mut qb = sqlx::QueryBuilder::new(
            "EXPLAIN QUERY PLAN SELECT id FROM media WHERE kind IN ('series')",
        );
        push_played_filter(&mut qb, Some(&user_id));
        let sql = qb
            .sql()
            .to_string();
        let plan = plan_with_sampled_stats(&sql, Some(&user_id)).await;
        assert_rollup_starts_from_play_state(&plan);
    }

    /// A library listing for one kind: the availability filter the listing
    /// applies, as `get_by_filter` builds it.
    fn library_listing_sql(select: &str, order: &str) -> String {
        let kinds = vec![MediaKind::Movie];
        let mut qb = sqlx::QueryBuilder::new(format!(
            "EXPLAIN QUERY PLAN {select} FROM media WHERE 1=1"
        ));
        qb.push_in("kind", &kinds);
        push_release_date_filter(
            &mut qb,
            "media",
            chrono::Utc::now().naive_utc(),
            false,
        );
        qb.push(order);
        qb.sql()
            .to_string()
    }

    /// Every kind shares the media table, so a library count that reads each
    /// matching row to check its dates touches pages all over the table (one
    /// Movies count read ~170k pages on a large library). The count must be
    /// answered from an index alone.
    #[tokio::test]
    async fn library_count_is_answered_from_the_index() {
        let sql = library_listing_sql("SELECT COUNT(*) as count", "");
        let plan = plan_with_sampled_stats(&sql, None).await;
        assert!(
            plan.contains("USING COVERING INDEX idx_media_kind_title_avail (kind=?)"),
            "the library count must not read media rows; plan: {plan}"
        );
    }

    /// A name-sorted library page walks the index in name order and reads only
    /// the rows it returns, instead of reading and sorting every row of the kind.
    #[tokio::test]
    async fn library_page_by_name_walks_the_index_in_order() {
        let sql = library_listing_sql(
            "SELECT *",
            " ORDER BY title COLLATE NOCASE ASC LIMIT 50 OFFSET 0",
        );
        let plan = plan_with_sampled_stats(&sql, None).await;
        assert!(
            plan.contains("USING INDEX idx_media_kind_title_avail (kind=?)")
                && !plan.contains("TEMP B-TREE FOR ORDER BY"),
            "a name-sorted page must not sort every row of the kind; plan: {plan}"
        );
    }

    /// The played filter still returns series through their played episodes,
    /// and movies played directly, for the requesting user only.
    #[tokio::test]
    async fn played_filter_rolls_episodes_up_to_their_series() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let uid = Uuid::new_v4();
        let other = Uuid::new_v4();
        let row = |kind: MediaKind, imdb: &str, grandparent_id: Option<Uuid>| Media {
            id: Uuid::new_v4(),
            title: imdb.into(),
            kind,
            grandparent_id,
            idx: grandparent_id.map(|_| 1),
            external_ids: ExternalIds {
                imdb: NonEmptyString::try_new(imdb).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut watched = row(MediaKind::Series, "tt3300001", None);
        let mut others = row(MediaKind::Series, "tt3300002", None);
        let mut unwatched = row(MediaKind::Series, "tt3300003", None);
        let mut movie = row(MediaKind::Movie, "tt3300004", None);
        let mut ep = row(MediaKind::Episode, "tt3300005", Some(watched.id));
        let mut others_ep = row(MediaKind::Episode, "tt3300006", Some(others.id));
        let mut unwatched_ep = row(MediaKind::Episode, "tt3300007", Some(unwatched.id));
        for m in [
            &mut watched,
            &mut others,
            &mut unwatched,
            &mut movie,
            &mut ep,
            &mut others_ep,
            &mut unwatched_ep,
        ] {
            m.save(db)
                .await
                .unwrap();
        }
        for (user_id, media_id) in
            [(uid, ep.id), (uid, movie.id), (other, others_ep.id)]
        {
            sqlx::query(
                "INSERT INTO user_media_state (user_id, media_id, play_count) \
                 VALUES (?, ?, 1)",
            )
            .bind(user_id)
            .bind(media_id)
            .execute(db)
            .await
            .unwrap();
        }

        let mut titles: Vec<String> = Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![MediaKind::Movie, MediaKind::Series]),
                user_state: Some(crate::db::UserMediaStateFilter {
                    user_id: Some(uid),
                    played: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records
        .into_iter()
        .map(|m| m.title)
        .collect();
        titles.sort();
        // The user's played movie and the series of their played episode;
        // not another user's series, not an unwatched one.
        assert_eq!(titles, vec!["tt3300001", "tt3300004"]);
    }

    /// Same rollup in the smart-collection `Played` rule.
    #[tokio::test]
    async fn played_rule_rollup_starts_from_play_state() {
        let user_id = Uuid::new_v4();
        let (rule_sql, negated) = filter_rule_to_sql(
            &remux_sdks::remux::FilterRule::Played { value: true },
            Some(&user_id),
            false,
        )
        .unwrap();
        assert!(!negated);
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT id FROM media WHERE kind IN ('series') AND {rule_sql}"
        );
        let plan = plan_with_sampled_stats(&sql, None).await;
        assert_rollup_starts_from_play_state(&plan);
    }

    #[tokio::test]
    async fn favorite_rule_uses_non_correlated_in_and_matches_user_state_filter() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let uid = Uuid::new_v4();
        let other = Uuid::new_v4();
        let mut fav_movie = Media {
            id: Uuid::new_v4(),
            title: "FavMovie".into(),
            kind: MediaKind::Movie,
            external_ids: ExternalIds {
                imdb: NonEmptyString::try_new("tt3550001".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut other_movie = Media {
            id: Uuid::new_v4(),
            title: "OtherMovie".into(),
            kind: MediaKind::Movie,
            external_ids: ExternalIds {
                imdb: NonEmptyString::try_new("tt3550002".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        fav_movie
            .save(db)
            .await
            .unwrap();
        other_movie
            .save(db)
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO user_media_state (user_id, media_id, favorite) VALUES (?, ?, 1), (?, ?, 1)",
        )
        .bind(uid)
        .bind(fav_movie.id)
        .bind(other)
        .bind(other_movie.id)
        .execute(db)
        .await
        .unwrap();

        let (rule_true, neg_t) = filter_rule_to_sql(
            &remux_sdks::remux::FilterRule::Favorite { value: true },
            Some(&uid),
            false,
        )
        .unwrap();
        let (rule_false, neg_f) = filter_rule_to_sql(
            &remux_sdks::remux::FilterRule::Favorite { value: false },
            Some(&uid),
            false,
        )
        .unwrap();
        assert!(!neg_t && !neg_f);
        assert!(rule_true.starts_with("media.id IN ("));
        assert!(rule_false.starts_with("media.id NOT IN ("));
        assert!(!rule_true.contains("EXISTS"));

        let plan = plan_with_sampled_stats(
            &format!("EXPLAIN QUERY PLAN SELECT id FROM media WHERE kind IN ('movie') AND {rule_true}"),
            None,
        )
        .await;
        assert!(
            !plan.contains("CORRELATED"),
            "Favorite rule must not use a correlated subquery: {plan}"
        );

        let via_rule_t: Vec<Uuid> = sqlx::query_scalar(&format!(
            "SELECT id FROM media WHERE kind = 'movie' AND {rule_true}"
        ))
        .fetch_all(db)
        .await
        .unwrap();
        let via_filter_t: Vec<Uuid> = Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![MediaKind::Movie]),
                user_state: Some(crate::db::UserMediaStateFilter {
                    user_id: Some(uid),
                    favorite: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records
        .into_iter()
        .map(|m| m.id)
        .collect();
        assert_eq!(via_rule_t, vec![fav_movie.id]);
        assert_eq!(via_filter_t, via_rule_t);

        let via_rule_f: Vec<Uuid> = sqlx::query_scalar(&format!(
            "SELECT id FROM media WHERE kind = 'movie' AND {rule_false}"
        ))
        .fetch_all(db)
        .await
        .unwrap();
        let via_filter_f: Vec<Uuid> = Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![MediaKind::Movie]),
                user_state: Some(crate::db::UserMediaStateFilter {
                    user_id: Some(uid),
                    favorite: Some(false),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records
        .into_iter()
        .map(|m| m.id)
        .collect();
        assert_eq!(via_rule_f, vec![other_movie.id]);
        assert_eq!(via_filter_f, via_rule_f);
    }

    #[test]
    fn watchlist_rule_without_user_returns_constant_guard() {
        assert_eq!(
            filter_rule_to_sql(
                &remux_sdks::remux::FilterRule::Watchlist { value: true },
                None,
                false
            ),
            Some(("0".to_string(), false))
        );
        assert_eq!(
            filter_rule_to_sql(
                &remux_sdks::remux::FilterRule::Watchlist { value: false },
                None,
                false
            ),
            Some(("1".to_string(), false))
        );
    }

    #[tokio::test]
    async fn played_rule_and_user_state_filter_agree_for_true_and_false() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let uid = Uuid::new_v4();
        let mut watched = Media {
            id: Uuid::new_v4(),
            title: "Watched".into(),
            kind: MediaKind::Movie,
            external_ids: ExternalIds {
                imdb: NonEmptyString::try_new("tt3550011".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut unwatched = Media {
            id: Uuid::new_v4(),
            title: "Unwatched".into(),
            kind: MediaKind::Movie,
            external_ids: ExternalIds {
                imdb: NonEmptyString::try_new("tt3550012".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        watched
            .save(db)
            .await
            .unwrap();
        unwatched
            .save(db)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO user_media_state (user_id, media_id, play_count) VALUES (?, ?, 1)",
        )
        .bind(uid)
        .bind(watched.id)
        .execute(db)
        .await
        .unwrap();

        for want in [true, false] {
            let (rule_sql, _) = filter_rule_to_sql(
                &remux_sdks::remux::FilterRule::Played { value: want },
                Some(&uid),
                false,
            )
            .unwrap();
            let mut from_rule: Vec<Uuid> = sqlx::query_scalar(&format!(
                "SELECT id FROM media WHERE kind = 'movie' AND {rule_sql}"
            ))
            .fetch_all(db)
            .await
            .unwrap();
            let mut from_filter: Vec<Uuid> = Media::get_by_filter(
                db,
                &MediaFilter {
                    kind: Some(vec![MediaKind::Movie]),
                    user_state: Some(crate::db::UserMediaStateFilter {
                        user_id: Some(uid),
                        played: Some(want),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .records
            .into_iter()
            .map(|m| m.id)
            .collect();
            from_rule.sort();
            from_filter.sort();
            assert_eq!(from_rule, from_filter, "want={want}");
            assert_eq!(
                from_rule,
                vec![if want { watched.id } else { unwatched.id }]
            );
        }
    }

    fn tag_rule(op: remux_sdks::remux::SetOp, values: &[&str]) -> String {
        let (sql, _) = filter_rule_to_sql(
            &remux_sdks::remux::FilterRule::Tag {
                op,
                values: values
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            },
            None,
            false,
        )
        .unwrap();
        sql
    }

    /// The `Tag` rule must look tags up through `idx_media_tags_tag`
    /// (`tag COLLATE NOCASE`) instead of scanning every row of `media_tags`
    /// with `lower(tag)`.
    #[tokio::test]
    async fn tag_rule_uses_the_nocase_tag_index() {
        use remux_sdks::remux::SetOp;
        for (op, values) in [
            (SetOp::Is, vec!["Sci-Fi"]),
            (SetOp::In, vec!["Sci-Fi", "Drama"]),
        ] {
            let sql = format!(
                "EXPLAIN QUERY PLAN SELECT id FROM media WHERE {}",
                tag_rule(op, &values)
            );
            let plan = plan_with_sampled_stats(&sql, None).await;
            assert!(
                plan.contains("idx_media_tags_tag"),
                "the tag lookup must use the NOCASE tag index; plan: {plan}"
            );
            assert!(
                !plan.contains("SCAN mt"),
                "the tag lookup must not scan media_tags; plan: {plan}"
            );
        }
    }

    /// `idx_media_parent_id` and `idx_media_grandparent_id` are dropped as
    /// redundant: parent and grandparent lookups must still SEARCH one of the
    /// composite indexes that start with the same column.
    #[tokio::test]
    async fn parent_lookups_search_composite_indexes_without_single_column_ones() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let left: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name IN \
             ('idx_media_parent_id', 'idx_media_grandparent_id')",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert!(left.is_empty(), "redundant indexes still exist: {left:?}");

        for (sql, index) in [
            (
                "SELECT id FROM media WHERE parent_id = ?",
                "idx_media_parent_kind_",
            ),
            (
                "SELECT id FROM media WHERE parent_id IN (?, ?)",
                "idx_media_parent_kind_",
            ),
            (
                "SELECT id FROM media WHERE parent_id = ? ORDER BY idx",
                "idx_media_parent_kind_",
            ),
            (
                "DELETE FROM media WHERE parent_id = ?",
                "idx_media_parent_kind_",
            ),
            (
                "SELECT id FROM media WHERE parent_id IS NULL",
                "idx_media_parent_kind_release",
            ),
            (
                "SELECT id FROM media WHERE grandparent_id = ?",
                "idx_media_grandparent_kind_idx",
            ),
            (
                "SELECT id FROM media WHERE grandparent_id IN (?, ?)",
                "idx_media_grandparent_kind_idx",
            ),
            (
                "SELECT id FROM media WHERE grandparent_id IS NULL",
                "idx_media_kind_grandparent",
            ),
            (
                "SELECT COUNT(*) FROM media WHERE kind = 'episode' AND grandparent_id = ?",
                "idx_media_kind_grandparent",
            ),
        ] {
            let plan =
                plan_with_sampled_stats(&format!("EXPLAIN QUERY PLAN {sql}"), None)
                    .await;
            assert!(
                plan.starts_with("SEARCH media USING") && plan.contains(index),
                "{sql} must search {index}; plan: {plan}"
            );
            assert!(!plan.contains("SCAN"), "{sql} must not scan; plan: {plan}");
        }
    }

    /// Matching stays case-insensitive whatever the case of the stored tag
    /// and of the rule value.
    #[tokio::test]
    async fn tag_rule_matches_tags_case_insensitively() {
        use remux_sdks::remux::SetOp;
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let mut m = Media {
            kind: MediaKind::Movie,
            external_ids: ExternalIds {
                tmdb: Some(9_000_301),
                ..Default::default()
            },
            ..Default::default()
        };
        m.save(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO media_tags (media_id, tag) VALUES (?, ?)")
            .bind(m.id)
            .bind("Sci-Fi Night")
            .execute(&db)
            .await
            .unwrap();
        for (op, value, expected) in [
            (SetOp::Is, "sci-fi night", 1),
            (SetOp::Is, "SCI-FI NIGHT", 1),
            (SetOp::Is, "sci-fi", 0),
            (SetOp::In, "SCI-fi Night", 1),
            (SetOp::In, "other", 0),
        ] {
            let label = format!("{op:?} {value}");
            let sql = format!("SELECT id FROM media WHERE {}", tag_rule(op, &[value]));
            let rows = sqlx::query(&sql)
                .fetch_all(&db)
                .await
                .unwrap();
            assert_eq!(rows.len(), expected, "{label}");
        }
    }

    /// A library page of one kind sorted by date added (the "recently added"
    /// rows), with the availability filter `get_by_filter` applies.
    fn date_added_page_sql(kind: MediaKind, dir: &str) -> String {
        let kinds = vec![kind];
        let mut qb =
            sqlx::QueryBuilder::new("EXPLAIN QUERY PLAN SELECT * FROM media WHERE 1=1");
        qb.push_in("kind", &kinds);
        push_release_date_filter(
            &mut qb,
            "media",
            chrono::Utc::now().naive_utc(),
            false,
        );
        qb.push(format!(
            " ORDER BY {DATE_CREATED_ORDER_EXPR} {dir} LIMIT 16 OFFSET 0"
        ));
        qb.sql()
            .to_string()
    }

    /// Every kind shares the media table, so a date-added page that reads and
    /// sorts every row of the kind touches pages all over the table (~177k for
    /// Movies on a large library). It must walk the kind's rows in date order
    /// and stop after LIMIT rows.
    #[tokio::test]
    async fn date_added_page_walks_the_kind_index_in_order() {
        for kind in [MediaKind::Movie, MediaKind::Series] {
            for dir in ["DESC", "ASC"] {
                let sql = date_added_page_sql(kind.clone(), dir);
                let plan = plan_with_sampled_stats(&sql, None).await;
                assert!(
                    plan.contains("USING INDEX idx_media_kind_created_epoch (kind=?)")
                        && !plan.contains("TEMP B-TREE FOR ORDER BY"),
                    "a {kind} page by date added {dir} must not sort every row of \
                     the kind; plan: {plan}"
                );
            }
        }
    }
}

#[cfg(test)]
mod in_progress_rule_tests {
    use super::*;
    use remux_sdks::remux::{
        CollectionFilter, FilterGroup, FilterMatchMode, FilterRule,
    };

    async fn insert(
        db: &sqlx::SqlitePool,
        kind: MediaKind,
        title: &str,
        edit: impl FnOnce(&mut Media),
    ) -> Media {
        let id = Uuid::new_v4();
        let mut media = Media {
            id,
            title: title.to_string(),
            external_ids: ExternalIds {
                imdb: NonEmptyString::try_new(format!(
                    "tt{}",
                    id.as_u128() % 10_000_000
                ))
                .ok(),
                ..Default::default()
            },
            kind,
            ..Default::default()
        };
        edit(&mut media);
        media
            .save(db)
            .await
            .unwrap();
        media
    }

    /// An episode of `series` in season `season`, aired `days_ago` days ago
    /// (negative: still to air).
    async fn episode(
        db: &sqlx::SqlitePool,
        series: &Media,
        season: i64,
        number: i64,
        days_ago: i64,
    ) -> Media {
        let title = format!("{} S{season}E{number}", series.title);
        insert(db, MediaKind::Episode, &title, |m| {
            m.parent_id = Some(series.id);
            m.grandparent_id = Some(series.id);
            m.parent_idx = Some(season);
            m.idx = Some(number);
            m.released_at = Some(
                (chrono::Utc::now() - chrono::Duration::days(days_ago)).naive_utc(),
            );
        })
        .await
    }

    async fn progress(
        db: &sqlx::SqlitePool,
        user_id: Uuid,
        media_id: Uuid,
        play_count: i64,
        position: i64,
    ) {
        sqlx::query(
            "INSERT INTO user_media_state (user_id, media_id, play_count, playback_position) \
             VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(user_id)
        .bind(media_id)
        .bind(play_count)
        .bind(position)
        .execute(db)
        .await
        .unwrap();
    }

    async fn titles(
        db: &sqlx::SqlitePool,
        kind: MediaKind,
        value: bool,
        user_id: Option<Uuid>,
    ) -> Vec<String> {
        let filter = CollectionFilter {
            groups: vec![FilterGroup {
                rules: vec![FilterRule::InProgress { value }],
                match_mode: FilterMatchMode::All,
            }],
            match_mode: FilterMatchMode::All,
        };
        Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![kind]),
                filter_rules: Some(filter),
                user_id,
                sort_by: vec![api::ItemSortBy::SortName],
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records
        .into_iter()
        .map(|m| m.title)
        .collect()
    }

    #[tokio::test]
    async fn in_progress_movies_are_the_requesting_users_resumable_ones() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (me, other) = (Uuid::new_v4(), Uuid::new_v4());
        let mine = insert(db, MediaKind::Movie, "Mine", |_| {}).await;
        let theirs = insert(db, MediaKind::Movie, "Theirs", |_| {}).await;
        let finished = insert(db, MediaKind::Movie, "Finished", |_| {}).await;
        insert(db, MediaKind::Movie, "Untouched", |_| {}).await;
        progress(db, me, mine.id, 0, 600).await;
        progress(db, other, theirs.id, 0, 300).await;
        progress(db, me, finished.id, 1, 0).await;

        assert_eq!(
            titles(db, MediaKind::Movie, true, Some(me)).await,
            ["Mine"],
            "another user's resume position must not show"
        );
        assert_eq!(
            titles(db, MediaKind::Movie, false, Some(me)).await,
            ["Finished", "Theirs", "Untouched"]
        );
        assert_eq!(
            titles(db, MediaKind::Movie, true, Some(other)).await,
            ["Theirs"]
        );
    }

    #[tokio::test]
    async fn a_series_is_in_progress_until_every_aired_episode_is_played() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let (me, other) = (Uuid::new_v4(), Uuid::new_v4());

        // Started: one of two aired episodes played.
        let started = insert(db, MediaKind::Series, "Started", |_| {}).await;
        let s1 = episode(db, &started, 1, 1, 30).await;
        episode(db, &started, 1, 2, 20).await;
        progress(db, me, s1.id, 1, 0).await;

        // Partly watched: the only aired episode has a resume position.
        let partly = insert(db, MediaKind::Series, "Partly", |_| {}).await;
        let p1 = episode(db, &partly, 1, 1, 30).await;
        progress(db, me, p1.id, 0, 900).await;

        // Caught up: every aired episode played. A special and an episode
        // that hasn't aired yet don't count.
        let caught_up = insert(db, MediaKind::Series, "CaughtUp", |_| {}).await;
        let c1 = episode(db, &caught_up, 1, 1, 30).await;
        let c2 = episode(db, &caught_up, 1, 2, 20).await;
        episode(db, &caught_up, 0, 1, 25).await;
        episode(db, &caught_up, 1, 3, -7).await;
        progress(db, me, c1.id, 1, 0).await;
        progress(db, me, c2.id, 2, 0).await;

        // Never started.
        let untouched = insert(db, MediaKind::Series, "Untouched", |_| {}).await;
        episode(db, &untouched, 1, 1, 30).await;

        assert_eq!(
            titles(db, MediaKind::Series, true, Some(me)).await,
            ["Partly", "Started"]
        );
        assert_eq!(
            titles(db, MediaKind::Series, false, Some(me)).await,
            ["CaughtUp", "Untouched"]
        );
        assert!(
            titles(db, MediaKind::Series, true, Some(other))
                .await
                .is_empty(),
            "another user's progress must not show"
        );
    }

    async fn viewer(db: &sqlx::SqlitePool) -> crate::db::User {
        let mut user = crate::db::User::new_with_password(
            String::new(),
            "viewer".into(),
            "pw",
            None,
        )
        .unwrap();
        user.save(db)
            .await
            .unwrap();
        user
    }

    async fn season(db: &sqlx::SqlitePool, series: &Media, idx: i64) -> Media {
        insert(db, MediaKind::Season, &format!("Season {idx}"), |m| {
            m.parent_id = Some(series.id);
            m.grandparent_id = Some(series.id);
            m.idx = Some(idx);
        })
        .await
    }

    /// An aired episode in `season`.
    async fn add(
        db: &sqlx::SqlitePool,
        series: &Media,
        season: &Media,
        idx: i64,
    ) -> Media {
        insert(db, MediaKind::Episode, "Episode", |m| {
            m.parent_id = Some(season.id);
            m.grandparent_id = Some(series.id);
            m.parent_idx = season.idx;
            m.idx = Some(idx);
            m.released_at = Some(Utc::now().naive_utc() - Duration::days(30));
        })
        .await
    }

    /// Marks `item` as a client does, boxed for the same reason as [`state`].
    async fn mark(
        db: &sqlx::SqlitePool,
        user: &crate::db::User,
        item: &Media,
        played: bool,
    ) {
        if played {
            Box::pin(item.mark_played(db, user, true, None)).await
        } else {
            Box::pin(item.mark_unplayed(db, user, true)).await
        }
        .unwrap();
    }

    /// (unplayed, percentage, episodes, own row played)
    async fn state(
        db: &sqlx::SqlitePool,
        user: &crate::db::User,
        item: &Media,
    ) -> (i64, f64, i64, bool) {
        let filter = MediaFilter {
            id: Some(vec![item.id]),
            include_user_state: true,
            include_recursive_item_count: true,
            user_id: Some(user.id),
            ..Default::default()
        };
        // Boxed: a test awaits this many times, which adds up on its stack.
        let m = Box::pin(Media::get_by_filter(db, &filter))
            .await
            .unwrap()
            .records
            .remove(0);
        (
            m.unplayed_item_count
                .unwrap(),
            m.played_percentage
                .unwrap(),
            m.recursive_item_count
                .unwrap(),
            m.user_state
                .is_some_and(|s| s.play_count > 0),
        )
    }

    /// Specials don't keep a series unplayed (#1038): not in its counts, not
    /// in its own played row, and not when one is added or unmarked later.
    #[tokio::test]
    async fn a_series_is_played_without_its_specials() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let user = &viewer(db).await;

        let show = insert(db, MediaKind::Series, "Show", |_| {}).await;
        let specials = season(db, &show, 0).await;
        let first = season(db, &show, 1).await;
        let special = add(db, &show, &specials, 1).await;
        let e1 = add(db, &show, &first, 1).await;
        let e2 = add(db, &show, &first, 2).await;

        mark(db, user, &e1, true).await;
        assert_eq!(state(db, user, &show).await, (1, 50.0, 3, false));
        mark(db, user, &e2, true).await;
        assert_eq!(state(db, user, &show).await, (0, 100.0, 3, true));
        assert_eq!(state(db, user, &specials).await, (1, 0.0, 1, false));

        mark(db, user, &special, true).await;
        assert_eq!(state(db, user, &specials).await, (0, 100.0, 1, true));
        mark(db, user, &special, false).await;
        assert!(
            !state(db, user, &specials)
                .await
                .3
        );
        assert!(
            state(db, user, &show)
                .await
                .3,
            "a special doesn't unmark the series"
        );
        mark(db, user, &specials, true).await;
        mark(db, user, &specials, false).await;
        assert!(
            state(db, user, &show)
                .await
                .3
        );

        // An added special clears its season, an added episode the series.
        mark(db, user, &specials, true).await;
        add(db, &show, &specials, 2).await;
        sync_series_played_state(db).await;
        assert!(
            !state(db, user, &specials)
                .await
                .3
        );
        assert!(
            state(db, user, &show)
                .await
                .3
        );
        add(db, &show, &first, 3).await;
        sync_series_played_state(db).await;
        assert!(
            !state(db, user, &show)
                .await
                .3
        );
    }

    /// A series that only has specials is played by those.
    #[tokio::test]
    async fn a_series_of_only_specials_is_played_by_them() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let user = &viewer(db).await;

        let only = insert(db, MediaKind::Series, "OnlySpecials", |_| {}).await;
        let extras = season(db, &only, 0).await;
        let s1 = add(db, &only, &extras, 1).await;
        assert_eq!(state(db, user, &only).await, (1, 0.0, 1, false));
        mark(db, user, &s1, true).await;
        assert_eq!(state(db, user, &only).await, (0, 100.0, 1, true));
        add(db, &only, &extras, 2).await;
        sync_series_played_state(db).await;
        assert!(
            !state(db, user, &only)
                .await
                .3
        );
        mark(db, user, &s1, false).await;
        assert_eq!(state(db, user, &only).await, (2, 0.0, 2, false));
    }

    #[tokio::test]
    async fn the_sync_marks_a_series_of_which_only_episodes_were_imported() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let user = &viewer(db).await;

        // Imported history has the episodes only: the sync marks the season
        // and the series, when the last episode was played.
        let imported = insert(db, MediaKind::Series, "Imported", |_| {}).await;
        let season_1 = season(db, &imported, 1).await;
        let season_2 = season(db, &imported, 2).await;
        let watched = [
            add(db, &imported, &season_1, 1).await,
            add(db, &imported, &season_1, 2).await,
        ];
        let last = add(db, &imported, &season_2, 1).await;
        let at = Utc::now().naive_utc() - Duration::days(400);
        for (n, ep) in watched
            .iter()
            .enumerate()
        {
            ep.mark_played_at(db, user, false, None, at + Duration::days(n as i64))
                .await
                .unwrap();
        }
        sync_series_played_state(db).await;
        assert!(
            state(db, user, &season_1)
                .await
                .3
        );
        assert!(
            !state(db, user, &season_2)
                .await
                .3
        );
        assert!(
            !state(db, user, &imported)
                .await
                .3
        );
        let last_at = at + Duration::days(30);
        last.mark_played_at(db, user, false, None, last_at)
            .await
            .unwrap();
        sync_series_played_state(db).await;
        assert!(
            state(db, user, &season_2)
                .await
                .3
        );
        assert!(
            state(db, user, &imported)
                .await
                .3
        );
        let played_at: Option<NaiveDateTime> = sqlx::query_scalar(
            "SELECT played_at FROM user_media_state WHERE user_id = ? AND media_id = ?",
        )
        .bind(user.id)
        .bind(imported.id)
        .fetch_one(db)
        .await
        .unwrap();
        assert_eq!(played_at, Some(last_at));
    }

    #[tokio::test]
    async fn without_a_user_nothing_is_in_progress() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let item = insert(db, MediaKind::Movie, "Started", |_| {}).await;
        progress(db, Uuid::new_v4(), item.id, 0, 600).await;

        assert!(
            titles(db, MediaKind::Movie, true, None)
                .await
                .is_empty()
        );
        assert_eq!(titles(db, MediaKind::Movie, false, None).await, ["Started"]);
    }

    /// The rule starts from the user's own state rows and only looks up
    /// episodes of the series they started, never scanning every episode.
    /// The statistics are the sampled ones `PRAGMA optimize` writes for a
    /// library where dated episodes dominate (`analysis_limit` 400): with
    /// them the planner prefers `idx_media_kind_released_at` for the
    /// unplayed check unless the air date is kept out of index selection.
    #[tokio::test]
    async fn in_progress_rule_starts_from_the_users_state() {
        use sqlx::Row;
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        // 200 series of 100 aired episodes each.
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 199) \
             INSERT INTO media (id, title, kind, created_at, updated_at) \
             SELECT 's' || i, 'S' || i, 'series', '2020-01-01', '2020-01-01' FROM n",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 19999) \
             INSERT INTO media (id, title, kind, created_at, updated_at, grandparent_id, \
               parent_id, parent_idx, idx, released_at) \
             SELECT 'e' || i, 'E' || i, 'episode', '2020-01-01', '2020-01-01', \
               's' || (i / 100), 's' || (i / 100), 1 + (i % 100) / 10, i % 10, \
               datetime('2000-01-01', '+' || ((i * 7919) % 9000) || ' days') FROM n",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("PRAGMA analysis_limit = 400")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("ANALYZE")
            .execute(&db)
            .await
            .unwrap();
        let sql = in_progress_sql(&Uuid::new_v4());
        let plan = sqlx::query(&format!(
            "EXPLAIN QUERY PLAN SELECT id FROM media WHERE kind = 'series' AND {sql}"
        ))
        .fetch_all(&db)
        .await
        .unwrap()
        .iter()
        .map(|r| r.get::<String, _>(3))
        .collect::<Vec<_>>()
        .join("\n");
        assert!(plan.contains("idx_ums_user_play_state"), "{plan}");
        assert!(plan.contains("idx_media_kind_grandparent"), "{plan}");
        assert!(!plan.contains("idx_media_kind_released_at"), "{plan}");
        assert!(
            !plan
                .lines()
                .any(|l| l.trim_start_matches(['|', '-', '`', ' ']) == "SCAN unplayed"),
            "{plan}"
        );
    }
}

#[cfg(test)]
mod trailer_tests {
    use super::*;

    fn youtube(id: &str) -> Trailer {
        Trailer {
            source: TrailerSource::Youtube(id.into()),
            name: None,
        }
    }

    fn direct(url: &str, name: &str) -> Trailer {
        Trailer {
            source: TrailerSource::Url(url.into()),
            name: Some(name.into()),
        }
    }

    fn movie(trailers: Option<Vec<Trailer>>) -> Media {
        Media {
            title: "Inception".into(),
            kind: MediaKind::Movie,
            external_ids: ExternalIds {
                imdb: NonEmptyString::try_new("tt1375666".to_string()).ok(),
                ..Default::default()
            },
            trailers,
            ..Default::default()
        }
    }

    /// A field listed as cleared is written as NULL; any other field left
    /// out keeps its stored value, as before.
    #[tokio::test]
    async fn upsert_writes_cleared_fields_as_null() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        let mut item = movie(None);
        item.description = NonEmptyString::try_new("A dream.".to_string()).ok();
        item.runtime = Some(8880);
        item.country = Some("US".into());
        Media::upsert(db, &[item.clone()])
            .await
            .unwrap();

        item.description = None;
        item.runtime = None;
        item.country = None;
        item.cleared = vec![ClearedField::Description, ClearedField::Runtime];
        Media::upsert(db, &[item.clone()])
            .await
            .unwrap();

        let (description, runtime, country): (
            Option<String>,
            Option<i64>,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT description, runtime, country FROM media WHERE id = ?",
        )
        .bind(item.id)
        .fetch_one(db)
        .await
        .unwrap();
        assert_eq!(description, None);
        assert_eq!(runtime, None);
        assert_eq!(country.as_deref(), Some("US"));
    }

    /// Logs every row written to the tables a metadata refresh touches.
    async fn log_writes(db: &SqlitePool) {
        sqlx::query("CREATE TABLE write_log (tbl TEXT NOT NULL)")
            .execute(db)
            .await
            .unwrap();
        for tbl in [
            "media",
            "media_images",
            "media_translations",
            "media_relations",
            "media_tags",
        ] {
            for op in ["INSERT", "UPDATE", "DELETE"] {
                sqlx::query(&format!(
                    "CREATE TRIGGER log_{tbl}_{op} AFTER {op} ON {tbl} \
                     BEGIN INSERT INTO write_log VALUES ('{op} {tbl}'); END"
                ))
                .execute(db)
                .await
                .unwrap();
            }
        }
    }

    async fn logged_writes(db: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT tbl FROM write_log")
            .fetch_all(db)
            .await
            .unwrap()
    }

    async fn updated_and_refreshed_at(
        db: &SqlitePool,
        id: Uuid,
    ) -> (NaiveDateTime, Option<NaiveDateTime>) {
        sqlx::query_as("SELECT updated_at, refreshed_at FROM media WHERE id = ?")
            .bind(id)
            .fetch_one(db)
            .await
            .unwrap()
    }

    /// An item with a row in every table a refresh writes.
    fn refreshed_movie() -> (Media, Media, MediaRelation) {
        let mut item =
            movie(Some(vec![direct("https://cdn.example/a.mp4", "A 1080p")]));
        item.description = NonEmptyString::try_new("A dream.".to_string()).ok();
        item.runtime = Some(8880);
        item.refreshed_at = Some(Utc::now().naive_utc() - Duration::days(1));
        item.cleared = vec![ClearedField::Country];
        item.tags = vec!["provider:example".into()];
        item.images
            .primary
            .push(MediaImage {
                id: Uuid::new_v4(),
                media_id: item.id,
                image_type: ImageKind::Primary.to_string(),
                image_index: 0,
                path: "https://img.example/poster.jpg".into(),
                width: None,
                height: None,
                ..Default::default()
            });
        item.translations = vec![crate::db::TranslatedText {
            language: "es"
                .parse()
                .unwrap(),
            title: Some("El origen".into()),
            description: Some("Un sueño.".into()),
            primary_image: None,
        }];
        let person = Media {
            title: "Leonardo DiCaprio".into(),
            kind: MediaKind::Person,
            ..Default::default()
        };
        let relation = MediaRelation {
            left_media_id: item.id,
            right_media_id: person.id,
            weight: Some(0),
            role: Some(RelationRole::Actor),
            character: Some("Cobb".into()),
            ..Default::default()
        };
        (item, person, relation)
    }

    async fn save_refreshed(
        ctx: &crate::AppContext,
        items: &[Media],
        relation: &MediaRelation,
    ) {
        Media::upsert(&ctx.db, items)
            .await
            .unwrap();
        MediaRelation::upsert(&ctx.db, std::slice::from_ref(relation))
            .await
            .unwrap();
        crate::addons::save_pending_tags(ctx, items).await;
    }

    /// Saving an item again with the same metadata writes no row, so a
    /// refresh that finds nothing new costs no disk writes.
    #[tokio::test]
    async fn upsert_of_unchanged_item_writes_nothing() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let db = &ctx.db;

        let (item, person, relation) = refreshed_movie();
        let items = [item.clone(), person];
        save_refreshed(ctx, &items, &relation).await;
        let before = updated_and_refreshed_at(db, item.id).await;

        log_writes(db).await;
        save_refreshed(ctx, &items, &relation).await;

        assert_eq!(logged_writes(db).await, Vec::<String>::new());
        assert_eq!(updated_and_refreshed_at(db, item.id).await, before);
    }

    /// A real change is still written and moves updated_at; a refresh
    /// that only moves refreshed_at writes it and leaves updated_at.
    #[tokio::test]
    async fn upsert_writes_real_changes() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let db = &ctx.db;

        let (mut item, person, mut relation) = refreshed_movie();
        save_refreshed(ctx, &[item.clone(), person.clone()], &relation).await;
        let (updated, _) = updated_and_refreshed_at(db, item.id).await;

        let refreshed = Utc::now().naive_utc();
        item.refreshed_at = Some(refreshed);
        Media::upsert(db, &[item.clone()])
            .await
            .unwrap();
        assert_eq!(
            updated_and_refreshed_at(db, item.id).await,
            (updated, Some(refreshed))
        );

        log_writes(db).await;
        item.description = NonEmptyString::try_new("A heist.".to_string()).ok();
        item.translations[0].title = Some("Origen".into());
        item.tags = vec!["provider:other".into()];
        relation.character = Some("Dom Cobb".into());
        save_refreshed(ctx, &[item.clone(), person], &relation).await;
        let mut writes = logged_writes(db).await;
        writes.sort();
        assert_eq!(
            writes,
            [
                "DELETE media_tags",
                "INSERT media_tags",
                "UPDATE media",
                "UPDATE media_relations",
                "UPDATE media_translations",
            ]
        );

        let (description, now_updated): (Option<String>, NaiveDateTime) =
            sqlx::query_as("SELECT description, updated_at FROM media WHERE id = ?")
                .bind(item.id)
                .fetch_one(db)
                .await
                .unwrap();
        assert_eq!(description.as_deref(), Some("A heist."));
        assert!(now_updated > updated);

        // Clearing a field that holds a value is a change too.
        item.description = None;
        item.cleared = vec![ClearedField::Description];
        Media::upsert(db, &[item.clone()])
            .await
            .unwrap();
        let (description, cleared_updated): (Option<String>, NaiveDateTime) =
            sqlx::query_as("SELECT description, updated_at FROM media WHERE id = ?")
                .bind(item.id)
                .fetch_one(db)
                .await
                .unwrap();
        assert_eq!(description, None);
        assert!(cleared_updated > now_updated);
    }

    /// updated_at is the fetch stamp of stream and live TV rows (rows it
    /// doesn't move are pruned as stale), so those are written every time.
    #[tokio::test]
    async fn upsert_always_stamps_live_tv_and_stream_rows() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        let channel = Media {
            title: "News".into(),
            kind: MediaKind::TvChannel,
            ..Default::default()
        };
        let stream = Media {
            title: "1080p".into(),
            kind: MediaKind::Stream,
            ..Default::default()
        };
        let rows = [channel.clone(), stream.clone()];
        Media::upsert(db, &rows)
            .await
            .unwrap();
        let channel_before = updated_and_refreshed_at(db, channel.id).await;
        let stream_before = updated_and_refreshed_at(db, stream.id).await;

        Media::upsert(db, &rows)
            .await
            .unwrap();
        assert!(
            updated_and_refreshed_at(db, channel.id)
                .await
                .0
                > channel_before.0
        );
        assert!(
            updated_and_refreshed_at(db, stream.id)
                .await
                .0
                > stream_before.0
        );
    }

    async fn trailer_urls(db: &SqlitePool, owner: &Uuid) -> Vec<String> {
        Media::trailer_rows(db, owner)
            .await
            .unwrap()
            .into_iter()
            .map(|row| {
                assert_eq!(row.kind, MediaKind::Trailer);
                assert_eq!(row.parent_id, Some(*owner));
                match row
                    .stream_info
                    .unwrap()
                    .descriptor
                {
                    crate::stream::StreamDescriptor::Http { url, .. } => url,
                    other => panic!("unexpected descriptor {other:?}"),
                }
            })
            .collect()
    }

    #[tokio::test]
    async fn a_trailer_is_found_by_id_but_never_listed() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let mut item =
            movie(Some(vec![direct("https://cdn.example/a.mp4", "A 1080p")]));
        item.save(db)
            .await
            .unwrap();
        let trailer = Media::trailer_rows(db, &item.id)
            .await
            .unwrap()
            .remove(0);

        let by_id = Media::get_by_filter(
            db,
            &MediaFilter {
                id: Some(vec![trailer.id]),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records;
        assert_eq!(
            by_id
                .iter()
                .map(|m| m.id)
                .collect::<Vec<_>>(),
            [trailer.id]
        );

        let listed = Media::get_by_filter(db, &MediaFilter::default())
            .await
            .unwrap()
            .records;
        assert!(
            listed
                .iter()
                .all(|m| m.kind != MediaKind::Trailer)
        );
        assert!(
            listed
                .iter()
                .any(|m| m.id == item.id)
        );
    }

    #[tokio::test]
    async fn saving_an_item_syncs_a_row_per_direct_trailer() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        let mut item = movie(Some(vec![
            youtube("cdx31ak4KbQ"),
            direct("https://cdn.example/a.mp4", "A 1080p"),
            direct("https://cdn.example/b.mp4", "B 720p"),
        ]));
        item.save(db)
            .await
            .unwrap();
        assert_eq!(
            trailer_urls(db, &item.id).await,
            ["https://cdn.example/a.mp4", "https://cdn.example/b.mp4"]
        );
        let first_ids: Vec<Uuid> = Media::trailer_rows(db, &item.id)
            .await
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect();

        // Written without trailers: the rows stay.
        let mut partial = movie(None);
        partial.id = item.id;
        partial
            .save(db)
            .await
            .unwrap();
        assert_eq!(
            trailer_urls(db, &item.id)
                .await
                .len(),
            2
        );

        // One dropped, one kept: the kept row keeps its id.
        item.trailers = Some(vec![direct("https://cdn.example/b.mp4", "B 720p")]);
        Media::upsert(db, &[item.clone()])
            .await
            .unwrap();
        let rows = Media::trailer_rows(db, &item.id)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, first_ids[1]);

        // No direct trailers left: no rows left.
        item.trailers = Some(vec![youtube("cdx31ak4KbQ")]);
        Media::upsert(db, &[item.clone()])
            .await
            .unwrap();
        assert!(
            trailer_urls(db, &item.id)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn stored_youtube_ids_become_typed_trailers() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let mut item = movie(None);
        item.save(db)
            .await
            .unwrap();
        sqlx::query("UPDATE media SET trailers = ? WHERE id = ?")
            .bind(r#"["cdx31ak4KbQ", "JE9z-gy4De4"]"#)
            .bind(item.id)
            .execute(db)
            .await
            .unwrap();

        sqlx::raw_sql(include_str!(
            "../../migrations/202611160001_typed_trailers.sql"
        ))
        .execute(db)
        .await
        .unwrap();

        let stored = Media::get_by_id(db, &item.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.trailers,
            Some(vec![youtube("cdx31ak4KbQ"), youtube("JE9z-gy4De4")])
        );
    }

    #[test]
    fn stremio_metas_keep_their_trailers_typed() {
        let meta: sdks::stremio::Meta = serde_json::from_value(serde_json::json!({
            "id": "tt1375666",
            "type": "movie",
            "name": "Inception",
            "trailerStreams": [{"ytId": "cdx31ak4KbQ", "title": "Inception"}],
            "links": [{"trailers": "https://cdn.example/a.mp4", "provider": "A 1080p"}]
        }))
        .unwrap();
        let media = Media::try_from(meta).unwrap();
        assert_eq!(
            media.trailers,
            Some(vec![
                Trailer {
                    source: TrailerSource::Youtube("cdx31ak4KbQ".into()),
                    name: Some("Inception".into()),
                },
                direct("https://cdn.example/a.mp4", "A 1080p"),
            ])
        );

        let without: sdks::stremio::Meta = serde_json::from_value(serde_json::json!({
            "id": "tt1375666", "type": "movie", "name": "Inception"
        }))
        .unwrap();
        assert_eq!(
            Media::try_from(without)
                .unwrap()
                .trailers,
            None
        );
    }

    #[test]
    fn a_stremio_metas_tmdb_svg_logo_is_stored_as_png() {
        let media = |logo: &str| {
            let meta: sdks::stremio::Meta = serde_json::from_value(serde_json::json!({
                "id": "tt0000001",
                "type": "series",
                "name": "Show",
                "poster": "https://image.tmdb.org/t/p/w780/poster.jpg",
                "logo": logo,
            }))
            .unwrap();
            Media::try_from(meta).unwrap()
        };

        let show = media("https://image.tmdb.org/t/p/original/logo.svg");
        assert_eq!(
            show.get_image(ImageKind::Logo),
            Some("https://image.tmdb.org/t/p/original/logo.png")
        );
        assert_eq!(
            show.get_image(ImageKind::Primary),
            Some("https://image.tmdb.org/t/p/w780/poster.jpg")
        );
        for kept in [
            "https://image.tmdb.org/t/p/original/logo.png",
            "https://cdn.example/logo.svg",
        ] {
            assert_eq!(media(kept).get_image(ImageKind::Logo), Some(kept));
        }
    }
}

#[cfg(test)]
mod collection_cover_tag_tests {
    use super::*;

    async fn cover_tag(db: &SqlitePool, id: Uuid) -> Option<String> {
        let media = Media::get_by_id(db, &id)
            .await
            .unwrap()
            .unwrap();
        crate::api::models::db_media_to_item(
            media,
            false,
            &crate::db::Translations::none(),
        )
        .image_tags
        .and_then(|tags| tags.primary)
        .inspect(|tag| assert!(Uuid::parse_str(tag).is_ok(), "{tag}"))
    }

    /// Back-date `updated_at`, so a touch within the same second still
    /// gives a new tag.
    async fn age(db: &SqlitePool, id: Uuid) {
        sqlx::query("UPDATE media SET updated_at = '2020-01-01 00:00:00' WHERE id = ?")
            .bind(id)
            .execute(db)
            .await
            .unwrap();
    }

    fn catalog_member(collection: Uuid, member: Uuid, weight: i64) -> MediaRelation {
        MediaRelation {
            relation_id: Uuid::new_v5(&collection, member.as_bytes()),
            left_media_id: collection,
            right_media_id: member,
            weight: Some(weight),
            role: Some(RelationRole::Catalog),
            character: None,
        }
    }

    /// The generated cover's tag follows the members: adding, reordering
    /// or removing one changes it, an upsert of the same members doesn't.
    #[tokio::test]
    async fn generated_cover_tag_follows_members() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        let mut collection = Media {
            id: Uuid::new_v4(),
            title: "Catalog".to_string(),
            kind: MediaKind::Collection,
            ..Default::default()
        };
        collection
            .save(db)
            .await
            .unwrap();
        let mut members = Vec::new();
        for (title, imdb) in [("One", "tt7101"), ("Two", "tt7102")] {
            let external_ids = ExternalIds {
                imdb: Some(NonEmptyString::try_new(imdb.to_string()).unwrap()),
                ..Default::default()
            };
            let mut movie = Media {
                id: Uuid::from(&crate::db::MediaIdRaw {
                    kind: MediaKind::Movie,
                    external_ids: external_ids.clone(),
                    season: None,
                    episode: None,
                }),
                title: title.to_string(),
                kind: MediaKind::Movie,
                external_ids,
                ..Default::default()
            };
            movie
                .save(db)
                .await
                .unwrap();
            members.push(movie.id);
        }

        age(db, collection.id).await;
        let empty = cover_tag(db, collection.id).await;
        assert!(empty.is_some(), "a collection without an image has a tag");

        MediaRelation::upsert(db, &[catalog_member(collection.id, members[0], 0)])
            .await
            .unwrap();
        let one = cover_tag(db, collection.id).await;
        assert_ne!(one, empty, "adding a member changes the tag");

        age(db, collection.id).await;
        let aged = cover_tag(db, collection.id).await;
        MediaRelation::upsert(db, &[catalog_member(collection.id, members[0], 0)])
            .await
            .unwrap();
        assert_eq!(
            cover_tag(db, collection.id).await,
            aged,
            "the same members keep the tag"
        );

        MediaRelation::upsert(db, &[catalog_member(collection.id, members[0], 1)])
            .await
            .unwrap();
        let reordered = cover_tag(db, collection.id).await;
        assert_ne!(reordered, aged, "reordering a member changes the tag");

        age(db, collection.id).await;
        let aged = cover_tag(db, collection.id).await;
        sqlx::query(
            "DELETE FROM media_relations WHERE left_media_id = ? AND right_media_id = ?",
        )
        .bind(collection.id)
        .bind(members[0])
        .execute(db)
        .await
        .unwrap();
        assert_ne!(
            cover_tag(db, collection.id).await,
            aged,
            "removing a member changes the tag"
        );

        MediaRelation::add_collection_items(db, &collection.id, &[members[1]])
            .await
            .unwrap();
        age(db, collection.id).await;
        let aged = cover_tag(db, collection.id).await;
        sqlx::query("DELETE FROM media WHERE id = ?")
            .bind(members[1])
            .execute(db)
            .await
            .unwrap();
        assert_ne!(
            cover_tag(db, collection.id).await,
            aged,
            "deleting a member's item changes the tag"
        );
    }
}

#[cfg(test)]
mod metadata_rule_tests {
    use super::*;
    use remux_sdks::remux::{
        CollectionFilter, FilterGroup, FilterMatchMode, FilterRule, NumericOp, SetOp,
    };

    async fn insert(
        db: &sqlx::SqlitePool,
        kind: MediaKind,
        title: &str,
        edit: impl FnOnce(&mut Media),
    ) -> Media {
        let id = Uuid::new_v4();
        let mut media = Media {
            id,
            title: title.to_string(),
            external_ids: ExternalIds {
                imdb: NonEmptyString::try_new(format!(
                    "tt{}",
                    id.as_u128() % 10_000_000
                ))
                .ok(),
                ..Default::default()
            },
            kind,
            ..Default::default()
        };
        edit(&mut media);
        media
            .save(db)
            .await
            .unwrap();
        media
    }

    async fn titles(
        db: &sqlx::SqlitePool,
        kind: MediaKind,
        rules: Vec<FilterRule>,
    ) -> Vec<String> {
        let filter = CollectionFilter {
            groups: vec![FilterGroup {
                rules,
                match_mode: FilterMatchMode::All,
            }],
            match_mode: FilterMatchMode::All,
        };
        Media::get_by_filter(
            db,
            &MediaFilter {
                kind: Some(vec![kind]),
                filter_rules: Some(filter),
                sort_by: vec![api::ItemSortBy::SortName],
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records
        .into_iter()
        .map(|m| m.title)
        .collect()
    }

    async fn plan(db: &sqlx::SqlitePool, rule: FilterRule) -> String {
        use sqlx::Row;
        let (sql, _) = filter_rule_to_sql(&rule, None, false).unwrap();
        sqlx::query(&format!(
            "EXPLAIN QUERY PLAN SELECT id FROM media WHERE {sql}"
        ))
        .fetch_all(db)
        .await
        .unwrap()
        .iter()
        .map(|r| r.get::<String, _>(3))
        .collect::<Vec<_>>()
        .join(" | ")
    }

    #[tokio::test]
    async fn runtime_rule_compares_whole_minutes() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        for (title, minutes) in [
            ("Short", Some(85)),
            ("Exact", Some(90)),
            ("Long", Some(120)),
        ] {
            insert(db, MediaKind::Movie, title, |m| {
                m.runtime = minutes.map(|v| v * 60)
            })
            .await;
        }
        insert(db, MediaKind::Movie, "Unknown", |_| {}).await;
        let runtime = |op| vec![FilterRule::Runtime { op, value: 90 }];

        assert_eq!(
            titles(db, MediaKind::Movie, runtime(NumericOp::Lte)).await,
            ["Exact", "Short"]
        );
        assert_eq!(
            titles(db, MediaKind::Movie, runtime(NumericOp::Lt)).await,
            ["Short"]
        );
        assert_eq!(
            titles(db, MediaKind::Movie, runtime(NumericOp::Gte)).await,
            ["Exact", "Long"]
        );
        assert_eq!(
            titles(db, MediaKind::Movie, runtime(NumericOp::Eq)).await,
            ["Exact"]
        );
        assert_eq!(
            titles(db, MediaKind::Movie, runtime(NumericOp::NotEq)).await,
            ["Long", "Short"],
            "an item without a runtime never matches"
        );
    }

    #[tokio::test]
    async fn rating_rules_take_inclusive_bounds() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        insert(db, MediaKind::Movie, "Below", |m| {
            m.rating_audience = Some(6.9)
        })
        .await;
        insert(db, MediaKind::Movie, "AtSeven", |m| {
            m.rating_audience = Some(7.0)
        })
        .await;
        let rating = |op| vec![FilterRule::RatingAudience { op, value: 7.0 }];

        assert_eq!(
            titles(db, MediaKind::Movie, rating(NumericOp::Gte)).await,
            ["AtSeven"]
        );
        assert!(
            titles(db, MediaKind::Movie, rating(NumericOp::Gt))
                .await
                .is_empty()
        );
        assert_eq!(
            titles(db, MediaKind::Movie, rating(NumericOp::Lte)).await,
            ["AtSeven", "Below"]
        );
    }

    #[tokio::test]
    async fn popularity_rule_reads_the_stored_score() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        for (title, score) in [("Niche", 10.0), ("Middle", 50.0), ("Hit", 80.0)] {
            let item = insert(db, MediaKind::Movie, title, |_| {}).await;
            sqlx::query(
                "INSERT INTO media_metrics (media_id, popularity_all_time, synced_at) \
                 VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
            )
            .bind(item.id)
            .bind(score)
            .execute(db)
            .await
            .unwrap();
        }
        insert(db, MediaKind::Movie, "Unscored", |_| {}).await;
        let popularity = |op| vec![FilterRule::Popularity { op, value: 50.0 }];

        assert_eq!(
            titles(db, MediaKind::Movie, popularity(NumericOp::Gte)).await,
            ["Hit", "Middle"]
        );
        assert_eq!(
            titles(db, MediaKind::Movie, popularity(NumericOp::Lt)).await,
            ["Niche"],
            "an item without a score never matches"
        );
        assert_eq!(
            titles(db, MediaKind::Movie, popularity(NumericOp::NotEq)).await,
            ["Hit", "Niche"],
            "an item without a score doesn't match a negated rule either"
        );
    }

    #[tokio::test]
    async fn date_added_rule_counts_days_since_the_item_was_added() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        for (title, days) in [("Fresh", 2), ("Old", 40)] {
            let item = insert(db, MediaKind::Movie, title, |_| {}).await;
            sqlx::query(
                "UPDATE media SET created_at = datetime('now', ?2) WHERE id = ?1",
            )
            .bind(item.id)
            .bind(format!("-{days} days"))
            .execute(db)
            .await
            .unwrap();
        }
        let added = |op| vec![FilterRule::DateAdded { op, value: 30 }];

        assert_eq!(
            titles(db, MediaKind::Movie, added(NumericOp::Lt)).await,
            ["Fresh"]
        );
        assert_eq!(
            titles(db, MediaKind::Movie, added(NumericOp::Gt)).await,
            ["Old"]
        );
        assert_eq!(
            titles(
                db,
                MediaKind::Movie,
                vec![FilterRule::DateAdded {
                    op: NumericOp::Eq,
                    value: 2,
                }]
            )
            .await,
            ["Fresh"]
        );
    }

    #[tokio::test]
    async fn series_status_and_season_count_find_finished_miniseries() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let mini = insert(db, MediaKind::Series, "Mini", |m| {
            m.status = Some(MediaStatus::Ended)
        })
        .await;
        let long = insert(db, MediaKind::Series, "Long", |m| {
            m.status = Some(MediaStatus::Ended)
        })
        .await;
        let running = insert(db, MediaKind::Series, "Running", |m| {
            m.status = Some(MediaStatus::Continuing)
        })
        .await;
        insert(db, MediaKind::Series, "Unknown", |_| {}).await;
        // Specials (season 0) don't count as a season.
        for (series, seasons) in
            [(&mini, &[0, 1][..]), (&long, &[1, 2, 3]), (&running, &[1])]
        {
            for n in seasons {
                insert(
                    db,
                    MediaKind::Season,
                    &format!("{} S{n}", series.title),
                    |m| {
                        m.parent_id = Some(series.id);
                        m.grandparent_id = Some(series.id);
                        m.idx = Some(*n);
                    },
                )
                .await;
            }
        }
        let status = |op, value: &str| FilterRule::SeriesStatus {
            op,
            values: vec![value.to_string()],
        };
        let seasons = |op, value| FilterRule::SeasonCount { op, value };

        assert_eq!(
            titles(db, MediaKind::Series, vec![status(SetOp::Is, "Ended")]).await,
            ["Long", "Mini"]
        );
        assert_eq!(
            titles(db, MediaKind::Series, vec![status(SetOp::IsNot, "ended")]).await,
            ["Running"],
            "a series without a status never matches"
        );
        assert_eq!(
            titles(db, MediaKind::Series, vec![seasons(NumericOp::Gt, 1)]).await,
            ["Long"]
        );
        assert_eq!(
            titles(
                db,
                MediaKind::Series,
                vec![status(SetOp::Is, "ended"), seasons(NumericOp::Eq, 1)]
            )
            .await,
            ["Mini"]
        );
        insert(db, MediaKind::Movie, "Film", |_| {}).await;
        assert!(
            titles(db, MediaKind::Movie, vec![seasons(NumericOp::Lte, 1)])
                .await
                .is_empty(),
            "an item without seasons never matches"
        );
        assert!(
            titles(db, MediaKind::Movie, vec![seasons(NumericOp::NotEq, 1)])
                .await
                .is_empty(),
            "nor does it match a negated rule"
        );
        assert_eq!(
            titles(db, MediaKind::Series, vec![seasons(NumericOp::NotEq, 1)]).await,
            ["Long", "Unknown"]
        );
    }

    /// The date and popularity rules seek their index instead of computing a
    /// value for every media row.
    #[tokio::test]
    async fn date_added_and_popularity_rules_use_their_indexes() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let added = plan(
            &db,
            FilterRule::DateAdded {
                op: NumericOp::Lt,
                value: 7,
            },
        )
        .await;
        assert!(added.contains("idx_media_created_epoch"), "{added}");
        let popular = plan(
            &db,
            FilterRule::Popularity {
                op: NumericOp::Gte,
                value: 50.0,
            },
        )
        .await;
        assert!(
            popular.contains("idx_media_metrics_popularity_all_time"),
            "{popular}"
        );
        let seasons = plan(
            &db,
            FilterRule::SeasonCount {
                op: NumericOp::Eq,
                value: 1,
            },
        )
        .await;
        assert!(
            seasons.contains("USING COVERING INDEX idx_media_parent"),
            "{seasons}"
        );
    }
}

#[cfg(test)]
mod delete_tests {
    use super::*;

    async fn insert(
        db: &SqlitePool,
        kind: MediaKind,
        parent: Option<Uuid>,
        grandparent: Option<Uuid>,
    ) -> Uuid {
        let mut media = Media {
            id: Uuid::new_v4(),
            title: kind.to_string(),
            external_ids: ExternalIds {
                imdb: NonEmptyString::try_new(format!(
                    "tt{}",
                    Uuid::new_v4().as_u128() % 10_000_000
                ))
                .ok(),
                ..Default::default()
            },
            kind,
            parent_id: parent,
            grandparent_id: grandparent,
            idx: Some(1),
            ..Default::default()
        };
        media
            .save(db)
            .await
            .unwrap();
        media.id
    }

    async fn link(
        db: &SqlitePool,
        left: Uuid,
        right: Uuid,
        role: Option<RelationRole>,
    ) {
        MediaRelation::upsert(
            db,
            &[MediaRelation {
                left_media_id: left,
                right_media_id: right,
                role,
                ..Default::default()
            }],
        )
        .await
        .unwrap();
    }

    async fn count(db: &SqlitePool, sql: &str, id: Uuid) -> i64 {
        sqlx::query_scalar(sql)
            .bind(id)
            .fetch_one(db)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn delete_takes_children_and_their_relations() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let series = insert(db, MediaKind::Series, None, None).await;
        let season = insert(db, MediaKind::Season, Some(series), Some(series)).await;
        let episode = insert(db, MediaKind::Episode, Some(season), Some(series)).await;
        let actor = insert(db, MediaKind::Person, None, None).await;
        let guest = insert(db, MediaKind::Person, None, None).await;
        let genre = insert(db, MediaKind::Genre, None, None).await;
        let collection = insert(db, MediaKind::Collection, None, None).await;
        link(db, series, actor, Some(RelationRole::Actor)).await;
        link(db, series, genre, None).await;
        link(db, episode, guest, Some(RelationRole::Actor)).await;
        link(db, collection, series, Some(RelationRole::Collection)).await;

        Media::delete(db, &series)
            .await
            .unwrap();

        for id in [series, season, episode] {
            assert_eq!(
                count(db, "SELECT COUNT(*) FROM media WHERE id = ?", id).await,
                0
            );
            assert_eq!(
                count(
                    db,
                    "SELECT COUNT(*) FROM media_relations WHERE left_media_id = ?1 OR right_media_id = ?1",
                    id
                )
                .await,
                0,
                "relations of a deleted row are left behind"
            );
        }
        for id in [actor, guest, genre, collection] {
            assert_eq!(
                count(db, "SELECT COUNT(*) FROM media WHERE id = ?", id).await,
                1
            );
        }
    }

    /// Rows the `parent_id` cascade removes lose their relations too, on any
    /// delete path, not only through `Media::delete`.
    #[tokio::test]
    async fn cascade_drops_the_relations_of_removed_children() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let series = insert(db, MediaKind::Series, None, None).await;
        let season = insert(db, MediaKind::Season, Some(series), Some(series)).await;
        let episode = insert(db, MediaKind::Episode, Some(season), Some(series)).await;
        let guest = insert(db, MediaKind::Person, None, None).await;
        link(db, episode, guest, Some(RelationRole::Actor)).await;

        sqlx::query("DELETE FROM media WHERE id = ?")
            .bind(series)
            .execute(db)
            .await
            .unwrap();

        assert_eq!(
            count(db, "SELECT COUNT(*) FROM media WHERE id = ?", episode).await,
            0
        );
        assert_eq!(
            count(
                db,
                "SELECT COUNT(*) FROM media_relations WHERE left_media_id = ?",
                episode
            )
            .await,
            0,
            "the episode's guest-star relation is left behind"
        );
        assert_eq!(
            count(db, "SELECT COUNT(*) FROM media WHERE id = ?", guest).await,
            1
        );
    }
}

#[cfg(test)]
mod stream_fetch_tests {
    use super::*;

    /// Forgetting one add-on's fetch keeps the others', so only that add-on
    /// is asked again.
    #[test]
    fn forgetting_one_addons_fetch_keeps_the_others() {
        let (item, a, b) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let at = chrono::Utc::now().naive_utc();
        Media::record_stream_fetches(item, &[a, b], at);
        Media::forget_stream_fetch(item, a);
        let left = Media::stream_addons_refreshed(item);
        assert!(!left.contains_key(&a));
        assert_eq!(left.get(&b), Some(&at));
        // Nothing recorded for the add-on: nothing to forget.
        Media::forget_stream_fetch(item, a);
        assert_eq!(Media::stream_addons_refreshed(item).len(), 1);
    }
}

#[cfg(test)]
mod stremio_release_info_year_tests {
    use super::*;

    #[test]
    fn stremio_release_info_year_dedupes_against_tmdb_result() {
        let tmdb_movie = Media {
            title: "Shared Title".into(),
            kind: MediaKind::Movie,
            released_at: Some(
                chrono::NaiveDate::from_ymd_opt(2022, 6, 15)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap(),
            ),
            external_ids: ExternalIds {
                tmdb: Some(12345),
                ..Default::default()
            },
            ..Default::default()
        };
        let stremio_meta: sdks::stremio::Meta =
            serde_json::from_value(serde_json::json!({
                "id": "tt9876543",
                "type": "movie",
                "name": "Shared Title",
                "releaseInfo": "2022"
            }))
            .unwrap();
        let stremio_movie = Media::try_from(stremio_meta).unwrap();
        let deduped = Media::dedupe_by_title_year(vec![tmdb_movie, stremio_movie]);
        assert_eq!(
            deduped.len(),
            1,
            "Stremio movie with releaseInfo=2022 should deduplicate against TMDB 2022 result"
        );

        let tmdb_series = Media {
            title: "Shared Show".into(),
            kind: MediaKind::Series,
            released_at: Some(
                chrono::NaiveDate::from_ymd_opt(2021, 9, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap(),
            ),
            external_ids: ExternalIds {
                tmdb: Some(22222),
                ..Default::default()
            },
            ..Default::default()
        };
        let stremio_ongoing: sdks::stremio::Meta =
            serde_json::from_value(serde_json::json!({
                "id": "tt2222222",
                "type": "series",
                "name": "Shared Show",
                "releaseInfo": "2021-"
            }))
            .unwrap();
        let stremio_ended: sdks::stremio::Meta =
            serde_json::from_value(serde_json::json!({
                "id": "tt3333333",
                "type": "series",
                "name": "Shared Show",
                "releaseInfo": "2021-2023"
            }))
            .unwrap();
        let deduped_ongoing = Media::dedupe_by_title_year(vec![
            tmdb_series,
            Media::try_from(stremio_ongoing).unwrap(),
        ]);
        assert_eq!(
            deduped_ongoing.len(),
            1,
            "Stremio Ongoing releaseInfo='2021-' should deduplicate with TMDB 2021 series"
        );
        // Guard check: distinct IMDb IDs on two 2021 items must stay separate despite matching title+year.
        let distinct_ids = Media::dedupe_by_title_year(vec![
            Media::try_from(
                serde_json::from_value::<sdks::stremio::Meta>(serde_json::json!({
                    "id": "tt1111111",
                    "type": "series",
                    "name": "Shared Show",
                    "releaseInfo": "2021-"
                }))
                .unwrap(),
            )
            .unwrap(),
            Media::try_from(stremio_ended).unwrap(),
        ]);
        assert_eq!(
            distinct_ids.len(),
            2,
            "Distinct same-provider IDs must not be folded even with matching title+year"
        );
    }

    #[tokio::test]
    async fn people_orders_actors_before_crew() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        let mut movie = Media {
            title: "Cast Before Crew Film".into(),
            kind: MediaKind::Movie,
            external_ids: ExternalIds {
                tmdb: Some(92001),
                ..Default::default()
            },
            ..Default::default()
        };
        movie
            .save(db)
            .await
            .unwrap();

        let mut director = Media {
            title: "Director First Weight".into(),
            kind: MediaKind::Person,
            ..Default::default()
        };
        director
            .save(db)
            .await
            .unwrap();

        let mut actor = Media {
            title: "Actor Second Weight".into(),
            kind: MediaKind::Person,
            ..Default::default()
        };
        actor
            .save(db)
            .await
            .unwrap();

        MediaRelation::upsert(
            db,
            &[
                MediaRelation {
                    left_media_id: movie.id,
                    right_media_id: director.id,
                    role: Some(RelationRole::Director),
                    weight: Some(0),
                    ..Default::default()
                },
                MediaRelation {
                    left_media_id: movie.id,
                    right_media_id: actor.id,
                    role: Some(RelationRole::Actor),
                    weight: Some(1),
                    ..Default::default()
                },
            ],
        )
        .await
        .unwrap();

        let query = api::GetItemsQuery {
            ids: Some(vec![movie.id]),
            fields: Some(vec![api::ItemFields::People]),
            ..Default::default()
        };
        let res = Media::get_by_jellyfin_filter(
            db, &query, true, None, None, None, None, None,
        )
        .await
        .unwrap();
        let ids: Vec<Uuid> = res.records[0]
            .relations
            .as_ref()
            .unwrap()
            .iter()
            .map(|(_, m)| m.id)
            .collect();
        assert_eq!(
            ids,
            vec![actor.id, director.id],
            "Actors must appear before crew even when crew has lower weight"
        );
    }
}

#[cfg(test)]
mod api_parity_media_tests {
    use super::*;

    #[tokio::test]
    async fn person_types_filter_restricts_media_relations_role() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;

        let mut person = Media {
            title: "Multi Role Person".into(),
            kind: MediaKind::Person,
            ..Default::default()
        };
        person
            .save(db)
            .await
            .unwrap();

        let mut directed = Media {
            title: "Directed Film".into(),
            kind: MediaKind::Movie,
            external_ids: ExternalIds {
                tmdb: Some(91001),
                ..Default::default()
            },
            ..Default::default()
        };
        directed
            .save(db)
            .await
            .unwrap();

        let mut acted = Media {
            title: "Acted Film".into(),
            kind: MediaKind::Movie,
            external_ids: ExternalIds {
                tmdb: Some(91002),
                ..Default::default()
            },
            ..Default::default()
        };
        acted
            .save(db)
            .await
            .unwrap();

        MediaRelation::upsert(
            db,
            &[
                MediaRelation {
                    left_media_id: directed.id,
                    right_media_id: person.id,
                    role: Some(RelationRole::Director),
                    ..Default::default()
                },
                MediaRelation {
                    left_media_id: acted.id,
                    right_media_id: person.id,
                    role: Some(RelationRole::Actor),
                    ..Default::default()
                },
            ],
        )
        .await
        .unwrap();

        let query = api::GetItemsQuery {
            include_item_types: Some(vec![api::MediaType::Movie]),
            person_ids: Some(vec![
                person
                    .id
                    .to_string(),
            ]),
            person_types: Some(vec!["Director".to_string()]),
            ..Default::default()
        };
        let res = Media::get_by_jellyfin_filter(
            db, &query, true, None, None, None, None, None,
        )
        .await
        .unwrap();
        let titles: Vec<&str> = res
            .records
            .iter()
            .map(|m| {
                m.title
                    .as_str()
            })
            .collect();
        assert_eq!(
            titles,
            vec!["Directed Film"],
            "PersonTypes=Director should exclude titles where the person only has Actor role"
        );
    }

    #[tokio::test]
    async fn save_stream_video_hash_patches_only_video_hash_via_json_set() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let mut source = crate::integration_test::insert_test_source(ctx).await;
        source.stream_info = Some(crate::stream::StreamInfo {
            descriptor: crate::stream::StreamDescriptor::Local(
                std::path::PathBuf::from("/tmp/movie.mkv"),
            ),
            filename: Some("old.mkv".into()),
            size: Some(131_072),
            ..Default::default()
        });
        source
            .save(&ctx.db)
            .await
            .unwrap();

        // Simulate a concurrent stream_info update in DB before patching video_hash.
        let mut newer = source.clone();
        newer
            .stream_info
            .as_mut()
            .unwrap()
            .filename = Some("new.mkv".into());
        newer
            .save(&ctx.db)
            .await
            .unwrap();

        Media::save_stream_video_hash(&ctx.db, &source.id, "0000000000020003")
            .await
            .unwrap();

        let loaded = Media::get_by_id(&ctx.db, &source.id)
            .await
            .unwrap()
            .unwrap();
        let info = loaded
            .stream_info
            .as_ref()
            .unwrap();
        assert_eq!(
            info.video_hash
                .as_deref(),
            Some("0000000000020003")
        );
        assert_eq!(
            info.filename
                .as_deref(),
            Some("new.mkv")
        );

        // No-op when stream_info is NULL.
        let mut no_info = crate::integration_test::insert_test_source(ctx).await;
        no_info.stream_info = None;
        no_info
            .save(&ctx.db)
            .await
            .unwrap();
        Media::save_stream_video_hash(&ctx.db, &no_info.id, "0000000000020003")
            .await
            .unwrap();
        let loaded_no_info = Media::get_by_id(&ctx.db, &no_info.id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            loaded_no_info
                .stream_info
                .is_none()
        );
    }
}
