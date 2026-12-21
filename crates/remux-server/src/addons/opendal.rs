use anyhow::Result;
use async_trait::async_trait;
use chrono::Utc;
use futures_util::TryStreamExt;
use opendal::EntryMode;
use regex::Regex;
use std::{pin::Pin, sync::Arc, time::Duration};
use uuid::Uuid;

use futures::Stream;
use remux_sdks::stremio::MediaType as StremioMediaType;
use tracing::{debug, info, warn};

use super::{
    AddonCapabilities, AddonKind, AddonMetadata, AddonOption, AddonOptionType,
    AddonPreset, AddonPresetRegistration, AddonSelectOption, CatalogAddon, CatalogInfo,
    IndexAddon, MediaKind, MetaAddon, ProgressReporter, ResourceType, StreamAddon,
    SubtitleAddon, SubtitleInfo, SubtitleQuery, TreeAddon,
};
use crate::{
    AppContext,
    addons::Addon,
    common, db,
    local_meta::{self, LocalMeta, SidecarFormat},
    sdks,
    services::MediaResolveService,
    tasks::LibraryChange,
};

// ---------------------------------------------------------------------------
// Shared option helper
// ---------------------------------------------------------------------------

/// What an Opendal library holds (its `media_kind` option), and the kind of
/// each file in `opendal_files.media_kind` (where subtitles are listed too).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    strum_macros::EnumString,
    strum_macros::Display,
    strum_macros::AsRefStr,
)]
#[strum(serialize_all = "snake_case")]
pub enum OpendalKind {
    Movie,
    Episode,
    Track,
    Subtitle,
}

impl OpendalKind {
    /// From an addon's config: `media_kind`, a movie library by default.
    fn from_cfg(cfg: &serde_json::Value) -> Self {
        cfg["media_kind"]
            .as_str()
            .and_then(|kind| {
                kind.parse()
                    .ok()
            })
            .unwrap_or(Self::Movie)
    }
}

fn media_kind_option() -> AddonOption {
    AddonOption {
        id: "media_kind".to_string(),
        name: "Content Type".to_string(),
        description: None,
        required: true,
        default: None,
        kind: AddonOptionType::Select {
            options: vec![
                AddonSelectOption {
                    label: "Movies".to_string(),
                    value: "movie".to_string(),
                },
                AddonSelectOption {
                    label: "TV Episodes".to_string(),
                    value: "episode".to_string(),
                },
                AddonSelectOption {
                    label: "Tracks".to_string(),
                    value: "track".to_string(),
                },
            ],
        },
    }
}

/// What a scan does with a movie or episode file that has no TMDB/IMDb match.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[strum(serialize_all = "snake_case")]
pub enum LocalMetadataMode {
    /// Skip the file.
    #[default]
    Off,
    /// Index the file under a local identity derived from its path.
    Fallback,
    /// As `Fallback`, and the sidecars also describe files that have a match.
    Prefer,
}

impl LocalMetadataMode {
    fn from_cfg(cfg: &serde_json::Value) -> Self {
        cfg["local_metadata"]
            .as_str()
            .and_then(|s| {
                s.parse()
                    .ok()
            })
            .unwrap_or_default()
    }

    /// The configured mode, which only local video libraries honour.
    fn for_addon(
        is_local: bool,
        media_kind: OpendalKind,
        cfg: &serde_json::Value,
    ) -> Self {
        if !is_local || media_kind == OpendalKind::Track {
            Self::Off
        } else {
            Self::from_cfg(cfg)
        }
    }
}

/// Whether unmatched files are also described by their own tags and cover
/// art. Needs `local_metadata` on.
fn embedded_metadata_for(
    local_mode: LocalMetadataMode,
    cfg: &serde_json::Value,
) -> bool {
    local_mode != LocalMetadataMode::Off
        && cfg["embedded_metadata"].as_bool() == Some(true)
}

fn local_metadata_option() -> AddonOption {
    AddonOption {
        id: "local_metadata".to_string(),
        name: "Unmatched Files".to_string(),
        description: Some(
            "Movies and episodes with no TMDB or IMDb match are skipped. \
             \"Add with local metadata\" indexes them under their folder and file names instead. \
             \"Prefer local metadata\" also lets the sidecars describe matched files; move this \
             addon above TMDB in the addon list so its fields win."
                .to_string(),
        ),
        required: false,
        default: Some(serde_json::Value::String(
            LocalMetadataMode::Off.to_string(),
        )),
        kind: AddonOptionType::Select {
            options: vec![
                AddonSelectOption {
                    label: "Skip".to_string(),
                    value: LocalMetadataMode::Off.to_string(),
                },
                AddonSelectOption {
                    label: "Add with local metadata".to_string(),
                    value: LocalMetadataMode::Fallback.to_string(),
                },
                AddonSelectOption {
                    label: "Prefer local metadata".to_string(),
                    value: LocalMetadataMode::Prefer.to_string(),
                },
            ],
        },
    }
}

fn sidecar_format_option() -> AddonOption {
    AddonOption {
        id: "sidecar_format".to_string(),
        name: "Sidecar Metadata".to_string(),
        description: Some(
            "Where unmatched files get their titles, plots, dates and genres: the NFO \
             or .plexmatch files next to them."
                .to_string(),
        ),
        required: false,
        default: Some(serde_json::Value::String(
            SidecarFormat::default().to_string(),
        )),
        kind: AddonOptionType::Select {
            options: [
                (SidecarFormat::Jellyfin, "Emby/Jellyfin (NFO)"),
                (SidecarFormat::Kodi, "Kodi (NFO)"),
                (SidecarFormat::Plex, "Plex (.plexmatch)"),
                (SidecarFormat::None, "None"),
            ]
            .into_iter()
            .map(|(format, label)| AddonSelectOption {
                label: label.to_string(),
                value: format.to_string(),
            })
            .collect(),
        },
    }
}

fn embedded_metadata_option() -> AddonOption {
    AddonOption {
        id: "embedded_metadata".to_string(),
        name: "Embedded Metadata".to_string(),
        description: Some(
            "Also read unmatched files' own tags (title, plot, date, genre) and cover art. \
             Sidecar values win. Each file is probed once, and again when it changes."
                .to_string(),
        ),
        required: false,
        default: Some(serde_json::Value::Bool(false)),
        kind: AddonOptionType::Boolean,
    }
}

/// Prefix of every local identity this addon mints.
fn local_key_prefix(addon_id: Uuid) -> String {
    format!("opendal:{addon_id}:")
}

/// Local identity of an unmatched movie: its path without the extension, so a
/// sidecar subtitle (`{dir}/{stem}.en.srt`) derives the same key as its video.
fn local_movie_key(addon_id: Uuid, dir: &str, stem: &str) -> String {
    format!("{}movie:{dir}/{stem}", local_key_prefix(addon_id))
}

/// Local identity of an unmatched series: the series folder (the first folder
/// below the scanned directory), or for files directly in that directory their
/// parsed series title.
fn local_series_key(
    addon_id: Uuid,
    scan_base: &str,
    rel_components: &[&str],
    title: &str,
) -> String {
    let folder = match rel_components {
        [series_dir, _, ..] => *series_dir,
        _ => title,
    };
    format!(
        "{}series:{}/{folder}",
        local_key_prefix(addon_id),
        scan_base.trim_end_matches('/')
    )
}

/// Whether `media` is known only under an opendal local identity: no provider
/// id, so a remote addon has nothing to look it up by.
pub(crate) fn is_local_only(media: &db::Media) -> bool {
    let ext = match media.kind {
        db::MediaKind::Season | db::MediaKind::Episode => media
            .grandparent
            .as_deref()
            .map(|gp| &gp.external_ids),
        _ => Some(&media.external_ids),
    };
    ext.is_some_and(|ext| {
        ext.imdb
            .is_none()
            && ext
                .tmdb
                .is_none()
            && ext
                .tvdb
                .is_none()
            && ext
                .custom_stremio_id
                .as_deref()
                .is_some_and(|id| id.starts_with("opendal:"))
    })
}

/// Dates for an item known only under a local identity: its premiere, or its
/// earliest episode's, and as the digital release that same date or, with
/// none, now. The file is on disk, so it is available; an item with no date
/// would be hidden as unreleased.
fn mark_available(media: &mut db::Media, earliest: Option<&str>) {
    if media
        .released_at
        .is_none()
    {
        media.released_at = earliest
            .and_then(local_meta::nfo::parse_date)
            .and_then(|d| d.and_hms_opt(0, 0, 0));
    }
    media.digital_released_at = media
        .released_at
        .or_else(|| Some(Utc::now().naive_utc()));
}

/// SQL for the earliest premiere date among the grouped files' metadata; its
/// one parameter says whether embedded metadata counts.
const EARLIEST_PREMIERE_SQL: &str = "MIN(COALESCE(json_extract(local_meta, '$.premiered'), \
     CASE WHEN ? THEN json_extract(embedded_meta, '$.premiered') END))";

/// The part of a file's stored sidecar metadata that describes an item of
/// `kind`: the file's own for a movie or episode, its series' or season's
/// otherwise. `None` when the sidecars say nothing about it.
fn item_meta(meta: LocalMeta, kind: &db::MediaKind) -> Option<LocalMeta> {
    let item = match kind {
        db::MediaKind::Series => meta
            .series
            .map(|s| *s)?,
        db::MediaKind::Season => LocalMeta {
            title: meta.season_title,
            images: meta.season_images,
            ..Default::default()
        },
        _ => LocalMeta {
            series: None,
            season_title: None,
            season_images: Vec::new(),
            ..meta
        },
    };
    (!item.is_empty()).then_some(item)
}

/// Path components of `rel_path` below `scan_dir`, the configured directory it
/// was listed from (`/` for local roots), file name last.
fn scan_components<'a>(rel_path: &'a str, scan_dir: &str) -> Vec<&'a str> {
    let rel = rel_path.trim_matches('/');
    let base = scan_dir.trim_matches('/');
    let rel = if base.is_empty() {
        rel
    } else {
        rel.strip_prefix(base)
            .map(|r| r.trim_start_matches('/'))
            .unwrap_or(rel)
    };
    rel.split('/')
        .filter(|c| !c.is_empty())
        .collect()
}

/// Season and episode of a year-numbered episode code (`S2026E91`), which the
/// filename parser does not recognise.
fn year_season_episode(stem: &str) -> Option<(i64, i64)> {
    static RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?i)(?:^|[^a-z0-9])s((?:19|20)\d\d)[ ._-]?e(\d{1,4})(?:[^0-9]|$)")
            .unwrap()
    });
    let caps = RE.captures(stem)?;
    Some((
        caps[1]
            .parse()
            .ok()?,
        caps[2]
            .parse()
            .ok()?,
    ))
}

fn cfg_paths_local(cfg: &serde_json::Value) -> Result<Vec<String>> {
    if let Some(arr) = cfg["paths"].as_array() {
        let v: Vec<String> = arr
            .iter()
            .filter_map(|v| {
                v.as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .collect();
        if !v.is_empty() {
            return Ok(v);
        }
    }
    if let Some(p) = cfg["path"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        return Ok(vec![p.to_string()]);
    }
    anyhow::bail!("opendal-local: at least one path is required")
}

fn cfg_paths_webdav(cfg: &serde_json::Value) -> Vec<String> {
    if let Some(arr) = cfg["paths"].as_array() {
        let v: Vec<String> = arr
            .iter()
            .filter_map(|v| {
                v.as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .collect();
        if !v.is_empty() {
            return v;
        }
    }
    vec!["/".to_string()]
}

// ---------------------------------------------------------------------------
// OpendalLocalPreset
// ---------------------------------------------------------------------------

pub struct OpendalLocalPreset;

impl AddonPreset for OpendalLocalPreset {
    fn id(&self) -> &'static str {
        "opendal-local"
    }

    fn metadata(&self) -> AddonMetadata {
        AddonMetadata {
            id: "opendal-local".to_string(),
            display_name: "Local".to_string(),
            description: "Index and stream video or audio files from a local path."
                .to_string(),
            icon: None,
            supported_resources: vec![
                AddonMetadata::simple_resource(ResourceType::Stream),
                AddonMetadata::simple_resource(ResourceType::Catalog),
                AddonMetadata::simple_resource(ResourceType::Subtitles),
                AddonMetadata::simple_resource(ResourceType::Meta),
            ],
            supported_types: vec![
                MediaKind::Movie,
                MediaKind::Episode,
                MediaKind::Track,
            ],
            supported_resources_user: vec![
                ResourceType::Stream,
                ResourceType::Subtitles,
            ],
            supported_types_user: vec![
                MediaKind::Movie,
                MediaKind::Episode,
                MediaKind::Track,
            ],
            options: vec![
                media_kind_option(),
                AddonOption {
                    id: "paths".to_string(),
                    name: "Paths".to_string(),
                    description: Some("Absolute paths to scan.".to_string()),
                    required: true,
                    default: None,
                    kind: AddonOptionType::StringList,
                },
                local_metadata_option(),
                sidecar_format_option(),
                embedded_metadata_option(),
            ],
        }
    }

    fn from_cfg(
        &self,
        addon_id: Uuid,
        cfg: &serde_json::Value,
        _config: &crate::Config,
    ) -> Result<AddonCapabilities> {
        let media_kind = OpendalKind::from_cfg(cfg);
        let paths = cfg_paths_local(cfg)?;
        let first = paths
            .first()
            .cloned()
            .unwrap_or_default();
        let operator =
            opendal::Operator::new(opendal::services::Fs::default().root(&first))?
                .finish();

        let addon = Arc::new(OpendalAddon {
            addon_id,
            operator: Arc::new(operator),
            root: first,
            backend: "local".to_string(),
            local_mode: LocalMetadataMode::for_addon(true, media_kind, cfg),
            embedded: embedded_metadata_for(
                LocalMetadataMode::for_addon(true, media_kind, cfg),
                cfg,
            ),
            media_kind,
        });
        Ok(AddonCapabilities {
            kind: Some(addon.clone()),
            catalog: Some(addon.clone()),
            stream: Some(addon.clone()),
            tree: Some(addon.clone()),
            index: Some(addon.clone()),
            meta: Some(addon.clone()),
            subtitle: Some(addon),
            ..Default::default()
        })
    }
}

inventory::submit! {
    AddonPresetRegistration(|| Box::new(OpendalLocalPreset))
}

// ---------------------------------------------------------------------------
// OpendalWebdavPreset
// ---------------------------------------------------------------------------

pub struct OpendalWebdavPreset;

impl AddonPreset for OpendalWebdavPreset {
    fn id(&self) -> &'static str {
        "opendal-webdav"
    }

    fn metadata(&self) -> AddonMetadata {
        AddonMetadata {
            id: "opendal-webdav".to_string(),
            display_name: "WebDAV".to_string(),
            description: "Index and stream video or audio files from a WebDAV server."
                .to_string(),
            icon: None,
            supported_resources: vec![
                AddonMetadata::simple_resource(ResourceType::Stream),
                AddonMetadata::simple_resource(ResourceType::Catalog),
                AddonMetadata::simple_resource(ResourceType::Subtitles),
            ],
            supported_types: vec![
                MediaKind::Movie,
                MediaKind::Episode,
                MediaKind::Track,
            ],
            supported_resources_user: vec![
                ResourceType::Stream,
                ResourceType::Subtitles,
            ],
            supported_types_user: vec![
                MediaKind::Movie,
                MediaKind::Episode,
                MediaKind::Track,
            ],
            options: vec![
                media_kind_option(),
                AddonOption {
                    id: "endpoint".to_string(),
                    name: "WebDAV URL".to_string(),
                    description: None,
                    required: true,
                    default: None,
                    kind: AddonOptionType::Url,
                },
                AddonOption {
                    id: "username".to_string(),
                    name: "Username".to_string(),
                    description: None,
                    required: false,
                    default: None,
                    kind: AddonOptionType::String,
                },
                AddonOption {
                    id: "password".to_string(),
                    name: "Password".to_string(),
                    description: None,
                    required: false,
                    default: None,
                    kind: AddonOptionType::Password,
                },
                AddonOption {
                    id: "paths".to_string(),
                    name: "Paths".to_string(),
                    description: Some("Sub-paths to scan (default: /).".to_string()),
                    required: false,
                    default: None,
                    kind: AddonOptionType::StringList,
                },
                AddonOption {
                    id: "incremental_scan".to_string(),
                    name: "Incremental rescans".to_string(),
                    description: Some(
                        "Skip top-level folders whose modified time has not changed since they were indexed. \
                         Only for servers that update a folder's mtime when anything below it changes; \
                         everything is still walked in full once a week."
                            .to_string(),
                    ),
                    required: false,
                    default: Some(serde_json::Value::Bool(false)),
                    kind: AddonOptionType::Boolean,
                },
            ],
        }
    }

    fn from_cfg(
        &self,
        addon_id: Uuid,
        cfg: &serde_json::Value,
        _config: &crate::Config,
    ) -> Result<AddonCapabilities> {
        let media_kind = OpendalKind::from_cfg(cfg);
        let endpoint = cfg["endpoint"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("opendal-webdav: endpoint is required"))?;

        let mut builder = opendal::services::Webdav::default().endpoint(endpoint);
        if let Some(u) = cfg["username"]
            .as_str()
            .filter(|s| !s.is_empty())
        {
            builder = builder.username(u);
        }
        if let Some(p) = cfg["password"]
            .as_str()
            .filter(|s| !s.is_empty())
        {
            builder = builder.password(p);
        }
        let operator = opendal::Operator::new(builder)?.finish();

        let addon = Arc::new(OpendalAddon {
            addon_id,
            operator: Arc::new(operator),
            root: endpoint.to_string(),
            backend: "webdav".to_string(),
            local_mode: LocalMetadataMode::Off,
            embedded: false,
            media_kind,
        });
        Ok(AddonCapabilities {
            kind: Some(addon.clone()),
            catalog: Some(addon.clone()),
            stream: Some(addon.clone()),
            tree: Some(addon.clone()),
            index: Some(addon.clone()),
            meta: Some(addon.clone()),
            subtitle: Some(addon),
            ..Default::default()
        })
    }
}

inventory::submit! {
    AddonPresetRegistration(|| Box::new(OpendalWebdavPreset))
}

// ---------------------------------------------------------------------------
// Shared addon runtime
// ---------------------------------------------------------------------------

pub struct OpendalAddon {
    addon_id: Uuid,
    operator: Arc<opendal::Operator>,
    #[allow(dead_code)] // kept for debugging/logging the source root
    root: String,
    backend: String,
    media_kind: OpendalKind,
    local_mode: LocalMetadataMode,
    /// Unmatched files' `embedded_meta` fills what their sidecars leave out.
    embedded: bool,
}

#[derive(sqlx::FromRow)]
pub struct OpendalFile {
    pub path: String,
    pub name: String,
    #[allow(dead_code)] // selected by `SELECT *`; not read yet
    pub title: Option<String>,
    #[allow(dead_code)] // selected by `SELECT *`; not read yet
    pub imdb_id: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    #[allow(dead_code)] // selected by `SELECT *`; not read yet
    pub track_number: Option<i64>,
    #[allow(dead_code)] // selected by `SELECT *`; not read yet
    pub year: Option<i64>,
    #[allow(dead_code)] // selected by `SELECT *`; not read yet
    pub size: Option<i64>,
    #[sqlx(default)]
    pub probe_data: Option<sqlx::types::Json<crate::api::MediaSourceInfo>>,
    #[sqlx(default)]
    pub local_meta: Option<sqlx::types::Json<LocalMeta>>,
    #[sqlx(default)]
    pub embedded_meta: Option<sqlx::types::Json<LocalMeta>>,
}

impl OpendalAddon {
    /// A file's metadata: its sidecars', with its embedded tags filling the
    /// gaps when the file has no match and `embedded_metadata` is on.
    fn file_meta(
        &self,
        unmatched: bool,
        sidecar: Option<sqlx::types::Json<LocalMeta>>,
        embedded: Option<sqlx::types::Json<LocalMeta>>,
    ) -> Option<LocalMeta> {
        LocalMeta::merged(sidecar, embedded.filter(|_| self.embedded && unmatched))
    }

    /// The local identity this addon gave `media`, if any.
    fn own_local_key<'a>(&self, media: &'a db::Media) -> Option<&'a str> {
        media
            .external_ids
            .custom_stremio_id
            .as_deref()
            .filter(|id| id.starts_with(&local_key_prefix(self.addon_id)))
    }

    /// Column and value that select the files of a movie or series: its IMDb
    /// id, or the local identity this addon gave it.
    fn files_key<'a>(&self, media: &'a db::Media) -> Option<(&'static str, &'a str)> {
        if let Some(imdb) = media
            .external_ids
            .imdb
            .as_deref()
        {
            return Some(("imdb_id", imdb));
        }
        self.own_local_key(media)
            .map(|key| ("local_key", key))
    }

    /// Movies or series this addon indexed under a local identity.
    async fn local_catalog_items(
        &self,
        ctx: &AppContext,
        file_kind: &str,
        kind: db::MediaKind,
    ) -> Result<Vec<db::Media>> {
        // Every episode row of a series carries the same series metadata, so
        // any one of them will do.
        #[allow(clippy::type_complexity)]
        let rows: Vec<(
            String,
            Option<String>,
            Option<sqlx::types::Json<LocalMeta>>,
            Option<sqlx::types::Json<LocalMeta>>,
            Option<String>,
        )> = sqlx::query_as(&format!(
                "SELECT local_key, MIN(title), MAX(local_meta), MAX(embedded_meta), {EARLIEST_PREMIERE_SQL} \
                 FROM opendal_files \
                 WHERE addon_id = ? AND media_kind = ? AND imdb_id IS NULL AND local_key IS NOT NULL \
                 GROUP BY local_key",
            ))
            .bind(self.embedded)
            .bind(self.addon_id)
            .bind(file_kind)
            .fetch_all(&ctx.db)
            .await?;
        Ok(rows
            .into_iter()
            .map(|(key, title, meta, embedded, earliest)| {
                let mut media = db::Media {
                    id: common::stable_media_uuid(&kind, &key),
                    title: title.unwrap_or_default(),
                    kind: kind.clone(),
                    external_ids: db::ExternalIds {
                        custom_stremio_id: Some(key),
                        ..Default::default()
                    },
                    ..Default::default()
                };
                if let Some(meta) = self
                    .file_meta(true, meta, embedded)
                    .and_then(|m| item_meta(m, &kind))
                {
                    meta.apply_to(&mut media);
                }
                mark_available(&mut media, earliest.as_deref());
                media
            })
            .collect())
    }

    /// The movie or series that owns `media`: itself, or a season's or
    /// episode's series.
    fn owner_of(media: &db::Media) -> Option<&db::Media> {
        match media.kind {
            db::MediaKind::Movie | db::MediaKind::Series => Some(media),
            db::MediaKind::Season | db::MediaKind::Episode => media
                .grandparent
                .as_deref(),
            _ => None,
        }
    }

    /// The stored metadata of a movie, series, season or episode whose files
    /// this addon indexed: under a local identity, or (in `prefer` mode)
    /// under its IMDb id.
    async fn local_meta_of(
        &self,
        ctx: &AppContext,
        media: &db::Media,
    ) -> Result<Option<LocalMeta>> {
        let (season, episode) = match media.kind {
            db::MediaKind::Season => (media.idx, None),
            db::MediaKind::Episode => (media.parent_idx, media.idx),
            _ => (None, None),
        };
        let Some((column, key)) = Self::owner_of(media).and_then(|o| self.files_key(o))
        else {
            return Ok(None);
        };
        #[allow(clippy::type_complexity)]
        let row: Option<(
            Option<sqlx::types::Json<LocalMeta>>,
            Option<sqlx::types::Json<LocalMeta>>,
        )> = sqlx::query_as(&format!(
            "SELECT local_meta, embedded_meta FROM opendal_files \
             WHERE addon_id = ? AND {column} = ? AND media_kind IN ('movie', 'episode') \
               AND (local_meta IS NOT NULL OR embedded_meta IS NOT NULL) \
               AND (? IS NULL OR season = ?) AND (? IS NULL OR episode = ?) \
             ORDER BY path LIMIT 1"
        ))
        .bind(self.addon_id)
        .bind(key)
        .bind(season)
        .bind(season)
        .bind(episode)
        .bind(episode)
        .fetch_optional(&ctx.db)
        .await?;
        Ok(row
            .and_then(|(sidecar, embedded)| {
                self.file_meta(column == "local_key", sidecar, embedded)
            })
            .and_then(|m| item_meta(m, &media.kind)))
    }
}

impl OpendalAddon {
    /// How to serve the file at `path`. A local backend indexes absolute
    /// paths while its operator is rooted at the library folder, so going
    /// through the operator would resolve the path under the root a second
    /// time; local files are served straight from disk instead.
    fn descriptor_for(&self, path: &str) -> crate::stream::StreamDescriptor {
        // A `.strm` file is indexed under the URL it contains, not under its own
        // path, so there is no file on the backend to open: play the URL.
        if path.starts_with("http://") || path.starts_with("https://") {
            crate::stream::StreamDescriptor::Http {
                url: path.to_string(),
                request_headers: Default::default(),
                response_headers: Default::default(),
            }
        } else if self.backend == "local" {
            crate::stream::StreamDescriptor::Local(std::path::PathBuf::from(path))
        } else {
            crate::stream::StreamDescriptor::Opendal {
                addon_id: self.addon_id,
                path: path.to_string(),
            }
        }
    }
}

#[async_trait]
impl AddonKind for OpendalAddon {
    fn id(&self) -> &'static str {
        "opendal"
    }

    async fn available_info(
        &self,
    ) -> Result<Option<(Vec<remux_sdks::stremio::ResourceRef>, Vec<StremioMediaType>)>>
    {
        let media_type = match self.media_kind {
            OpendalKind::Episode => StremioMediaType::Series,
            OpendalKind::Track => StremioMediaType::Track,
            _ => StremioMediaType::Movie,
        };
        let make_ref = |name| remux_sdks::stremio::ResourceRef {
            name,
            types: vec![],
            id_prefixes: None,
        };
        let mut resources = vec![
            make_ref(ResourceType::Stream),
            make_ref(ResourceType::Catalog),
        ];
        // The subtitle files next to the videos (see `SubtitleAddon::supports`).
        if matches!(self.media_kind, OpendalKind::Movie | OpendalKind::Episode) {
            resources.push(make_ref(ResourceType::Subtitles));
        }
        // Only items indexed under a local identity have metadata here.
        if self.local_mode != LocalMetadataMode::Off {
            resources.push(make_ref(ResourceType::Meta));
        }
        Ok(Some((resources, vec![media_type])))
    }
}

#[async_trait]
impl CatalogAddon for OpendalAddon {
    async fn catalog_list(&self, _ctx: &AppContext) -> Result<Vec<CatalogInfo>> {
        Ok(vec![CatalogInfo {
            provider_catalog_id: "files".to_string(),
            name: "files".to_string(),
            default_enabled: true,
            default_max_items: Some(999999999),
            collection_media_kind: Some(
                self.media_kind
                    .as_ref()
                    .into(),
            ),
            media_kind: match self.media_kind {
                // episode files are grouped into Series catalog items
                OpendalKind::Episode => Some(db::MediaKind::Series),
                other => other
                    .as_ref()
                    .parse()
                    .ok(),
            },
        }])
    }

    async fn catalog_stream(
        &self,
        ctx: &AppContext,
        local_id: &str,
    ) -> Result<Option<Pin<Box<dyn Stream<Item = db::Media> + Send>>>> {
        if local_id != "files" {
            return Ok(None);
        }

        let items: Vec<db::Media> = match self.media_kind {
            OpendalKind::Episode => {
                sqlx::query_as::<_, (String, Option<String>)>(
                    "SELECT DISTINCT imdb_id, title FROM opendal_files \
                     WHERE addon_id = ? AND media_kind = 'episode' AND imdb_id IS NOT NULL \
                     AND (season IS NOT NULL OR episode IS NOT NULL)",
                )
                .bind(self.addon_id)
                .fetch_all(&ctx.db)
                .await?
                .into_iter()
                .map(|(imdb_id, title)| db::Media {
                    id: common::get_stable_uuid(format!("series:{}", imdb_id)),
                    title: title.unwrap_or_default(),
                    kind: db::MediaKind::Series,
                    external_ids: db::ExternalIds {
                        imdb: db::NonEmptyString::try_new(imdb_id).ok(),
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .chain(
                    self.local_catalog_items(ctx, "episode", db::MediaKind::Series)
                        .await?,
                )
                .collect()
            }
            OpendalKind::Track => {
                #[derive(sqlx::FromRow)]
                struct FileRow {
                    path: String,
                    title: Option<String>,
                    track_number: Option<i64>,
                    artist: Option<String>,
                    album: Option<String>,
                    disc_number: Option<i64>,
                }
                let files: Vec<FileRow> = sqlx::query_as(
                    "SELECT path, title, track_number, artist, album, disc_number FROM opendal_files \
                     WHERE addon_id = ? AND media_kind = 'track' ORDER BY artist, album, disc_number, track_number",
                )
                .bind(self.addon_id)
                .fetch_all(&ctx.db)
                .await?;

                // Jellyfin music hierarchy: Artist -> Album -> Track. Ids are
                // derived from the file path / names so same-titled tracks in
                // different albums never collide and survive reimports.
                let mut seen_artists: std::collections::HashSet<String> =
                    Default::default();
                let mut seen_albums: std::collections::HashSet<String> =
                    Default::default();
                let mut out: Vec<db::Media> = Vec::with_capacity(files.len() * 2);

                for f in &files {
                    let artist_key = f
                        .artist
                        .as_deref()
                        .map(|a| music_artist_key(self.addon_id, a));
                    let album_key = f
                        .album
                        .as_deref()
                        .map(|album| {
                            music_album_key(self.addon_id, f.artist.as_deref(), album)
                        });
                    let artist_id = artist_key
                        .as_ref()
                        .map(|k| common::get_stable_uuid(k.clone()));
                    let album_id = album_key
                        .as_ref()
                        .map(|k| common::get_stable_uuid(k.clone()));
                    if let (Some(artist), Some(key)) = (&f.artist, &artist_key) {
                        if seen_artists.insert(key.clone()) {
                            out.push(db::Media {
                                id: common::get_stable_uuid(key.clone()),
                                title: artist.clone(),
                                kind: db::MediaKind::Artist,
                                external_ids: db::ExternalIds {
                                    custom_stremio_id: Some(key.clone()),
                                    ..Default::default()
                                },
                                ..Default::default()
                            });
                        }
                    }
                    if let (Some(album), Some(key)) = (&f.album, &album_key) {
                        if seen_albums.insert(key.clone()) {
                            out.push(db::Media {
                                id: common::get_stable_uuid(key.clone()),
                                title: album.clone(),
                                kind: db::MediaKind::Album,
                                parent_id: artist_id,
                                grandparent_id: artist_id,
                                external_ids: db::ExternalIds {
                                    custom_stremio_id: Some(key.clone()),
                                    ..Default::default()
                                },
                                ..Default::default()
                            });
                        }
                    }
                    let track_key = format!("{}:track:{}", self.addon_id, f.path);
                    let descriptor = self.descriptor_for(&f.path);
                    out.push(db::Media {
                        id: common::get_stable_uuid(track_key.clone()),
                        title: f
                            .title
                            .clone()
                            .unwrap_or_default(),
                        kind: db::MediaKind::Track,
                        idx: f.track_number,
                        parent_idx: f.disc_number,
                        parent_id: album_id,
                        grandparent_id: artist_id,
                        stream_info: Some(crate::stream::StreamInfo {
                            descriptor,
                            name: Some(f.path.clone()),
                            ..Default::default()
                        }),
                        external_ids: db::ExternalIds {
                            custom_stremio_id: Some(track_key),
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                out
            }
            _ => {
                sqlx::query_as::<_, (String, Option<String>)>(
                    "SELECT DISTINCT imdb_id, title FROM opendal_files \
                     WHERE addon_id = ? AND media_kind = 'movie' AND imdb_id IS NOT NULL",
                )
                .bind(self.addon_id)
                .fetch_all(&ctx.db)
                .await?
                .into_iter()
                .map(|(imdb_id, title)| db::Media {
                    id: common::get_stable_uuid(format!("movie:{}", imdb_id)),
                    title: title.unwrap_or_default(),
                    kind: db::MediaKind::Movie,
                    external_ids: db::ExternalIds {
                        imdb: db::NonEmptyString::try_new(imdb_id).ok(),
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .chain(
                    self.local_catalog_items(ctx, "movie", db::MediaKind::Movie)
                        .await?,
                )
                .collect()
            }
        };

        Ok(Some(Box::pin(futures::stream::iter(items))))
    }
}

#[async_trait]
impl IndexAddon for OpendalAddon {
    async fn refresh_index(
        &self,
        ctx: &AppContext,
        addon: &Addon,
        progress: ProgressReporter,
    ) -> Result<LibraryChange> {
        let tmdb = common::tmdb_client(
            &ctx.db,
            &ctx.config
                .tmdb_base_url,
        )
        .await;
        let change = scan_addon(ctx, &tmdb, addon).await?;
        progress.set(100.0);
        Ok(change)
    }

    /// Row count from this addon's last completed scan. `None` when nothing
    /// has been indexed yet (first import) — a genuinely empty library reads
    /// the same as "never scanned" here, which just means it gets the
    /// fallback guess and finishes its slice fast; harmless either way.
    async fn index_estimate(&self, ctx: &AppContext, addon: &Addon) -> Option<usize> {
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM opendal_files WHERE addon_id = ?")
                .bind(addon.id)
                .fetch_one(&ctx.db)
                .await
                .ok()?;
        if count == 0 {
            None
        } else {
            Some(count as usize)
        }
    }

    async fn purge_index(&self, ctx: &AppContext, addon: &Addon) -> Result<()> {
        sqlx::query("DELETE FROM opendal_files WHERE addon_id = ?")
            .bind(addon.id)
            .execute(&ctx.db)
            .await?;
        Ok(())
    }
}

#[async_trait]
impl SubtitleAddon for OpendalAddon {
    fn is_local(&self) -> bool {
        true
    }

    fn supports(&self, media: &db::Media) -> bool {
        match self.media_kind {
            OpendalKind::Movie => {
                media.kind == db::MediaKind::Movie
                    && self
                        .files_key(media)
                        .is_some()
            }
            OpendalKind::Episode => {
                media.kind == db::MediaKind::Episode
                    && media
                        .grandparent
                        .as_deref()
                        .is_some_and(|gp| {
                            self.files_key(gp)
                                .is_some()
                        })
            }
            _ => false,
        }
    }

    async fn subtitle_fetch(
        &self,
        media: &db::Media,
        _query: &SubtitleQuery,
        db: &sqlx::SqlitePool,
    ) -> Result<Vec<SubtitleInfo>> {
        let files: Vec<OpendalFile> = if self.media_kind == OpendalKind::Episode {
            let Some((column, key)) = media
                .grandparent
                .as_deref()
                .and_then(|gp| self.files_key(gp))
            else {
                return Ok(vec![]);
            };
            let season = media
                .parent_idx
                .unwrap_or(0);
            let episode = media
                .idx
                .unwrap_or(0);
            sqlx::query_as(&format!(
                "SELECT path, name, title, imdb_id, season, episode, track_number, year, size \
                 FROM opendal_files \
                 WHERE addon_id = ? AND media_kind = 'subtitle' \
                 AND {column} = ? AND season = ? AND episode = ?"
            ))
            .bind(self.addon_id)
            .bind(key)
            .bind(season)
            .bind(episode)
            .fetch_all(db)
            .await?
        } else {
            let Some((column, key)) = self.files_key(media) else {
                return Ok(vec![]);
            };
            sqlx::query_as(&format!(
                "SELECT path, name, title, imdb_id, season, episode, track_number, year, size \
                 FROM opendal_files \
                 WHERE addon_id = ? AND media_kind = 'subtitle' AND {column} = ?"
            ))
            .bind(self.addon_id)
            .bind(key)
            .fetch_all(db)
            .await?
        };

        Ok(files
            .into_iter()
            .map(|f| {
                let stem = stem_without_ext(&f.name);
                let (_, lang, is_forced, is_hi) = split_subtitle_stem(&stem);
                SubtitleInfo {
                    id: f
                        .path
                        .clone(),
                    url: Some(self.descriptor_for(&f.path)),
                    lang,
                    is_forced,
                    is_hi,
                    filename: Some(f.name),
                    from_trusted: None,
                    ai_translated: None,
                }
            })
            .collect())
    }
}

#[async_trait]
impl StreamAddon for OpendalAddon {
    fn supports(&self, media: &db::Media) -> bool {
        match self.media_kind {
            OpendalKind::Movie => {
                media.kind == db::MediaKind::Movie
                    && self
                        .files_key(media)
                        .is_some()
            }
            OpendalKind::Episode => {
                media.kind == db::MediaKind::Episode
                    && media
                        .grandparent
                        .as_deref()
                        .is_some_and(|gp| {
                            self.files_key(gp)
                                .is_some()
                        })
            }
            OpendalKind::Track => media.kind == db::MediaKind::Track,
            _ => false,
        }
    }

    async fn get_streams(
        &self,
        media: &db::Media,
        ctx: &AppContext,
        _id_prefixes: Option<&[String]>,
    ) -> Result<Vec<crate::stream::StreamInfo>> {
        let files: Vec<OpendalFile> = if self.media_kind == OpendalKind::Track {
            // Local tracks carry their own descriptor (path) on the media row;
            // fall back to a title+artist+album match for legacy rows.
            // Only reuse it when the file is one this addon indexed: every music
            // addon supports every track, so another addon's descriptor must not
            // be stamped with this addon's identity.
            if let Some(si) = &media.stream_info {
                let owned_path = match &si.descriptor {
                    crate::stream::StreamDescriptor::Local(p) => Some(
                        p.to_string_lossy()
                            .into_owned(),
                    ),
                    crate::stream::StreamDescriptor::Opendal { addon_id, path }
                        if *addon_id == self.addon_id =>
                    {
                        Some(path.clone())
                    }
                    _ => None,
                };
                if let Some(path) = owned_path {
                    let owned: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM opendal_files \
                         WHERE addon_id = ? AND media_kind = 'track' AND path = ?)",
                    )
                    .bind(self.addon_id)
                    .bind(&path)
                    .fetch_one(&ctx.db)
                    .await?;
                    if owned {
                        return Ok(vec![si.clone()]);
                    }
                }
            }
            sqlx::query_as(
                "SELECT path, name, title, imdb_id, season, episode, track_number, year, size, probe_data \
                 FROM opendal_files \
                 WHERE addon_id = ? AND media_kind = 'track' AND LOWER(title) = LOWER(?)",
            )
            .bind(self.addon_id)
            .bind(&media.title)
            .fetch_all(&ctx.db)
            .await?
        } else {
            let files_key = if self.media_kind == OpendalKind::Episode {
                media
                    .grandparent
                    .as_deref()
                    .and_then(|gp| self.files_key(gp))
            } else {
                self.files_key(media)
            };
            let Some((column, key)) = files_key else {
                return Ok(vec![]);
            };
            sqlx::query_as(&format!(
                "SELECT path, name, title, imdb_id, season, episode, track_number, year, size, probe_data \
                 FROM opendal_files \
                 WHERE addon_id = ? AND media_kind = ? AND {column} = ?"
            ))
            .bind(self.addon_id)
            .bind(self.media_kind.as_ref())
            .bind(key)
            .fetch_all(&ctx.db)
            .await?
        };

        let streams = files
            .into_iter()
            .filter(|f| {
                if media.kind == db::MediaKind::Episode {
                    let ep_match = media
                        .idx
                        .map(|e| f.episode == Some(e))
                        .unwrap_or(true);
                    let season_match = media
                        .parent_idx
                        .map(|s| f.season == Some(s))
                        .unwrap_or(true);
                    ep_match && season_match
                } else {
                    true
                }
            })
            .map(|f| {
                let descriptor = self.descriptor_for(&f.path);
                crate::stream::StreamInfo {
                    descriptor,
                    name: Some(
                        f.name
                            .clone(),
                    ),
                    // Lets release-aware subtitle ranking compare sidecars
                    // against this file.
                    filename: Some(
                        f.name
                            .clone(),
                    ),
                    service_cached: Some(true),
                    probe_data: f
                        .probe_data
                        .map(|p| p.0),
                    ..Default::default()
                }
            })
            .collect();

        Ok(streams)
    }

    async fn serve_stream(
        &self,
        descriptor: &crate::stream::StreamDescriptor,
        headers: &axum::http::HeaderMap,
    ) -> axum_anyhow::ApiResult<axum::response::Response> {
        use axum::body::Body;
        use futures_util::TryStreamExt;
        use std::io;

        let path = match descriptor {
            crate::stream::StreamDescriptor::Opendal { path, .. } => path,
            _ => {
                return Err(axum_anyhow::ApiError::builder()
                    .status(axum::http::StatusCode::BAD_REQUEST)
                    .title("stream")
                    .detail("descriptor is not an Opendal path")
                    .build());
            }
        };

        let meta = self
            .operator
            .stat(path)
            .await
            .map_err(|e| backend_error(self.addon_id, path, "stat", e))?;
        let file_size = meta.content_length();
        let content_type = crate::stream::mime_from_path(std::path::Path::new(path));

        let range_header = headers
            .get(http::header::RANGE)
            .and_then(|v| {
                v.to_str()
                    .ok()
            });

        use crate::stream::RangeRequest;
        let range = crate::stream::resolve_range(range_header, file_size);
        if range == RangeRequest::Unsatisfiable {
            return Ok(crate::stream::range_not_satisfiable(file_size));
        }

        if let RangeRequest::Partial(start, end) = range {
            let length = end - start + 1;

            let reader = self
                .operator
                .reader_with(path)
                .await
                .map_err(|e| backend_error(self.addon_id, path, "open", e))?;
            let bytes_stream = reader
                .into_bytes_stream(start..start + length)
                .await
                .map_err(|e| backend_error(self.addon_id, path, "read", e))?
                .map_err(io::Error::other);

            Ok(axum::response::Response::builder()
                .status(http::StatusCode::PARTIAL_CONTENT)
                .header(http::header::CONTENT_TYPE, content_type)
                .header(http::header::CONTENT_LENGTH, length)
                .header(http::header::ACCEPT_RANGES, "bytes")
                .header(
                    http::header::CONTENT_RANGE,
                    format!("bytes {}-{}/{}", start, end, file_size),
                )
                .body(Body::from_stream(bytes_stream))
                .unwrap())
        } else {
            let reader = self
                .operator
                .reader(path)
                .await
                .map_err(|e| backend_error(self.addon_id, path, "open", e))?;
            let bytes_stream = reader
                .into_bytes_stream(..)
                .await
                .map_err(|e| backend_error(self.addon_id, path, "read", e))?
                .map_err(io::Error::other);

            Ok(axum::response::Response::builder()
                .status(http::StatusCode::OK)
                .header(http::header::CONTENT_TYPE, content_type)
                .header(http::header::CONTENT_LENGTH, file_size)
                .header(http::header::ACCEPT_RANGES, "bytes")
                .body(Body::from_stream(bytes_stream))
                .unwrap())
        }
    }
}

#[async_trait]
impl MetaAddon for OpendalAddon {
    async fn supports(&self, media: &db::Media) -> bool {
        Self::owner_of(media).is_some_and(|m| {
            (is_local_only(m)
                && self
                    .own_local_key(m)
                    .is_some())
                || (self.local_mode == LocalMetadataMode::Prefer
                    && m.external_ids
                        .imdb
                        .is_some())
        })
    }

    async fn meta_fetch(
        &self,
        media: &db::Media,
        ctx: &AppContext,
        _config: &crate::api::ServerConfiguration,
    ) -> Result<Option<db::Media>> {
        Ok(self
            .local_meta_of(ctx, media)
            .await?
            .map(|meta| meta.patch_for(media)))
    }
}

#[async_trait]
impl TreeAddon for OpendalAddon {
    fn supports(&self, root: &db::Media) -> bool {
        self.media_kind == OpendalKind::Episode
            && matches!(root.kind, db::MediaKind::Series | db::MediaKind::Season)
    }

    async fn get_children(
        &self,
        root: &db::Media,
        ctx: &AppContext,
    ) -> Result<Option<Vec<db::Media>>> {
        if self.media_kind != OpendalKind::Episode {
            return Ok(None);
        }

        match root.kind {
            db::MediaKind::Series => {
                let Some((column, series_key)) = self.files_key(root) else {
                    return Ok(None);
                };
                #[allow(clippy::type_complexity)]
                let season_nums: Vec<(
                    i64,
                    Option<sqlx::types::Json<LocalMeta>>,
                    Option<String>,
                )> = sqlx::query_as(&format!(
                    "SELECT season, MAX(local_meta), {EARLIEST_PREMIERE_SQL} \
                     FROM opendal_files \
                     WHERE addon_id = ? AND media_kind = 'episode' \
                       AND {column} = ? AND season IS NOT NULL \
                     GROUP BY season ORDER BY season"
                ))
                .bind(self.embedded)
                .bind(self.addon_id)
                .bind(series_key)
                .fetch_all(&ctx.db)
                .await?;

                if season_nums.is_empty() {
                    return Ok(None);
                }

                let gp_box = Some(Arc::new(root.clone()));
                let seasons = season_nums
                    .into_iter()
                    .map(|(s, meta, earliest)| {
                        let mut season = db::Media {
                            id: common::get_stable_uuid(format!(
                                "season:{}:{}",
                                series_key, s
                            )),
                            title: crate::addons::season_title(s),
                            kind: db::MediaKind::Season,
                            parent_id: Some(root.id),
                            grandparent_id: Some(root.id),
                            idx: Some(s),
                            parent_idx: Some(s),
                            grandparent: gp_box.clone(),
                            ..Default::default()
                        };
                        // Every episode row of a season carries the same season
                        // metadata, so any one of them will do.
                        if let Some(meta) =
                            meta.and_then(|m| item_meta(m.0, &db::MediaKind::Season))
                        {
                            meta.apply_to(&mut season);
                        }
                        if column == "local_key" {
                            mark_available(&mut season, earliest.as_deref());
                        }
                        season
                    })
                    .collect();

                Ok(Some(seasons))
            }

            db::MediaKind::Season => {
                // Resolve grandparent (Series) — try in-memory first, then DB.
                // Kept as one shared `Arc`, not cloned into an owned `Media` per
                // episode below — this stub can carry embedded relations, and a
                // deep clone per episode is exactly the multiplication that made
                // large-tree refreshes memory-heavy elsewhere (see `Media::parent`).
                let gp: Option<Arc<db::Media>> = if let Some(gp) = root
                    .grandparent
                    .clone()
                {
                    Some(gp)
                } else if let Some(gp_id) = root
                    .grandparent_id
                    .or(root.parent_id)
                {
                    db::Media::get_by_id(&ctx.db, &gp_id)
                        .await
                        .ok()
                        .flatten()
                        .map(Arc::new)
                } else {
                    None
                };
                let Some(gp) = gp else {
                    return Ok(None);
                };
                let Some((column, series_key)) = self.files_key(&gp) else {
                    return Ok(None);
                };
                let Some(season_num) = root.idx else {
                    return Ok(None);
                };
                let series_id = root
                    .parent_id
                    .unwrap_or(root.id);

                let files: Vec<OpendalFile> = sqlx::query_as(&format!(
                    "SELECT path, name, title, imdb_id, season, episode, \
                            track_number, year, size, local_meta, embedded_meta \
                     FROM opendal_files \
                     WHERE addon_id = ? AND media_kind = 'episode' \
                       AND {column} = ? AND season = ? \
                     ORDER BY episode"
                ))
                .bind(self.addon_id)
                .bind(series_key)
                .bind(season_num)
                .fetch_all(&ctx.db)
                .await?;

                if files.is_empty() {
                    return Ok(None);
                }

                let episodes: Vec<db::Media> = files
                    .into_iter()
                    .filter_map(|f| {
                        let ep_num = f.episode?;
                        // Leave title empty so the TMDB meta addon can fill in the proper
                        // episode name via refresh_meta (which apply_title_format then wraps).
                        let title = String::new();
                        let descriptor = self.descriptor_for(&f.path);
                        let mut episode = db::Media {
                            id: common::get_stable_uuid(format!(
                                "episode:{}:{}:{}",
                                series_key, season_num, ep_num
                            )),
                            title,
                            kind: db::MediaKind::Episode,
                            parent_id: Some(root.id),
                            grandparent_id: Some(series_id),
                            grandparent: Some(gp.clone()),
                            idx: Some(ep_num),
                            parent_idx: Some(season_num),
                            stream_info: Some(crate::stream::StreamInfo {
                                descriptor,
                                name: Some(
                                    f.name
                                        .clone(),
                                ),
                                service_cached: Some(true),
                                ..Default::default()
                            }),
                            ..Default::default()
                        };
                        if let Some(meta) = self.file_meta(
                            column == "local_key",
                            f.local_meta,
                            f.embedded_meta,
                        ) {
                            meta.apply_to(&mut episode);
                        }
                        if column == "local_key" {
                            mark_available(&mut episode, None);
                        }
                        Some(episode)
                    })
                    .collect();

                Ok(Some(episodes))
            }

            _ => Ok(None),
        }
    }
}

// ---------------------------------------------------------------------------
// Opendal file index scanning (backing refresh_index)
// ---------------------------------------------------------------------------

const SUBTITLE_EXTENSIONS: &[&str] = &["srt", "ass", "ssa", "vtt", "sub", "sup"];

/// Title of an unmatched series from its folder name, when it has one.
fn local_series_title(rel_components: &[&str]) -> Option<String> {
    let [series_dir, _, ..] = rel_components else {
        return None;
    };
    let series_dir = without_id_tags(series_dir);
    let parsed = common::hunch().run(&series_dir);
    Some(
        parsed
            .title()
            .filter(|t| !t.is_empty())
            .unwrap_or(&series_dir)
            .to_string(),
    )
}

/// `name` without its Jellyfin `[tmdbid-…]` and Plex `{tmdb-…}` id tags, for
/// title parsing, which would otherwise keep a tag that follows no year.
fn without_id_tags(name: &str) -> String {
    static RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(
            r"(?i)\s*(?:\[(?:tmdb|imdb|tvdb)(?:id)?-[^\]]*\]|\{(?:tmdb|imdb|tvdb)(?:id)?-[^}]*\})",
        )
        .unwrap()
    });
    RE.replace_all(name, "")
        .trim()
        .to_string()
}

/// Extract the file stem (filename without the last extension).
fn stem_without_ext(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, _)) => stem,
        None => name,
    }
}

/// Whether a video file belongs to the other video kind, so a movie addon and a
/// series addon can share one root that holds both. A series addon leaves out a
/// file with neither a season nor an episode number (a movie: it could never be
/// matched to an episode, but its title would still add a series to the
/// catalog); a movie addon leaves out a file with both (an episode). A year used
/// as the season (`S2026E12`) and an air date also number an episode.
fn is_other_kind(media_kind: OpendalKind, name: &str) -> bool {
    let stem = std::path::Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    match media_kind {
        OpendalKind::Episode => {
            let parsed = common::hunch().run(stem);
            parsed
                .season()
                .is_none()
                && parsed
                    .episode()
                    .is_none()
                && year_season_episode(stem).is_none()
                && air_date_in(stem).is_none()
        }
        OpendalKind::Movie => {
            let parsed = common::hunch().run(stem);
            (parsed
                .season()
                .is_some()
                && parsed
                    .episode()
                    .is_some())
                || year_season_episode(stem).is_some()
        }
        OpendalKind::Track | OpendalKind::Subtitle => false,
    }
}

fn movie_title_from_stem(
    stem: &str,
    parsed_title: Option<&str>,
    year: Option<i64>,
) -> String {
    // Jellyfin treats the complete text before a parenthesized year as the
    // movie title. Its multipart rules only match numeric/a-d suffixes at the
    // end of a filename, so a title such as "Dune Part Two (2024)" must retain
    // "Part Two" even though hunch classifies it as Part=2.
    if let (Some(parsed_title), Some(year)) = (parsed_title, year) {
        let year_marker = format!("({year})");
        if let Some(prefix) = stem
            .split_once(&year_marker)
            .map(|(prefix, _)| prefix.trim())
            .filter(|prefix| prefix.len() > parsed_title.len())
            .filter(|prefix| prefix.starts_with(parsed_title))
        {
            return prefix.to_string();
        }
    }

    parsed_title
        .unwrap_or(stem)
        .to_string()
}

/// Split a subtitle stem (filename without its subtitle extension) into its base and subtitle metadata.
///
/// For `Breaking.Bad.S01E01.en.forced` returns `("Breaking.Bad.S01E01", Some("en"), true, false)`.
/// Scans right-to-left: known flags first, then a 2–3-letter lang code, remainder is the base.
fn split_subtitle_stem(stem: &str) -> (String, Option<String>, bool, bool) {
    let parts: Vec<&str> = stem
        .split('.')
        .collect();
    if parts.is_empty() {
        return (stem.to_string(), None, false, false);
    }
    let mut suffix_start = parts.len();
    let mut is_forced = false;
    let mut is_hi = false;

    while suffix_start > 0 {
        let part = parts[suffix_start - 1];
        if part.eq_ignore_ascii_case("forced") {
            is_forced = true;
            suffix_start -= 1;
        } else if part.eq_ignore_ascii_case("hi")
            || part.eq_ignore_ascii_case("sdh")
            || part.eq_ignore_ascii_case("cc")
        {
            is_hi = true;
            suffix_start -= 1;
        } else if part.eq_ignore_ascii_case("default") {
            suffix_start -= 1;
        } else {
            break;
        }
    }

    let lang = if suffix_start > 0 {
        let part = parts[suffix_start - 1];
        if part.len() >= 2
            && part.len() <= 3
            && part
                .chars()
                .all(|c| c.is_ascii_alphabetic())
        {
            suffix_start -= 1;
            Some(part.to_string())
        } else {
            None
        }
    } else {
        None
    };

    (parts[..suffix_start].join("."), lang, is_forced, is_hi)
}

/// Stable key of a local music artist; the id and `custom_stremio_id` derive
/// from it.
fn music_artist_key(addon_id: Uuid, artist: &str) -> String {
    format!("{addon_id}:artist:{artist}")
}

/// Stable key of a local music album. The artist's length comes first so names
/// containing `:` can't make two different artist/album pairs share a key
/// (`A:B` + `C` versus `A` + `B:C`).
fn music_album_key(addon_id: Uuid, artist: Option<&str>, album: &str) -> String {
    let artist = artist.unwrap_or("");
    format!("{addon_id}:album:{}:{artist}:{album}", artist.len())
}

/// Artist, album and disc number of a music file from the Jellyfin folder
/// layout: `{Artist}/{Album}/{NN - Title}`, album-only folders (`{Album}/{Track}`)
/// and loose tracks. A `Disc N` / `CD N` folder inside the album carries the
/// disc number instead of naming the album. `rel_path` is relative to the
/// operator root; `scan_dir` is the configured directory it was listed from
/// (`/` for local roots) and is not part of the layout.
fn music_layout(
    rel_path: &str,
    scan_dir: &str,
) -> (Option<String>, Option<String>, Option<i64>) {
    let mut dirs = scan_components(rel_path, scan_dir);
    dirs.pop(); // the file itself

    static DISC_DIR: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?i)^(?:disc|disk|cd)[\s._-]*(\d{1,2})$").unwrap()
    });
    let mut disc = None;
    if let Some(n) = dirs
        .last()
        .and_then(|d| DISC_DIR.captures(d))
        .and_then(|c| {
            c[1].parse::<i64>()
                .ok()
        })
    {
        disc = Some(n);
        dirs.pop();
    }
    match dirs.as_slice() {
        [artist, album, ..] => (
            Some((*artist).to_string()),
            Some((*album).to_string()),
            disc,
        ),
        [album] => (None, Some((*album).to_string()), disc),
        _ => (None, None, disc),
    }
}

/// A subtitle seen during a scan, waiting for the whole listing so it can be
/// linked to the video beside it. `dir` comes from the full stored path, so the
/// same relative folder under two scan roots stays distinct.
struct PendingSub {
    dir: String,
    path: String,
    name: String,
    /// Its local identity, for when no video is beside it.
    local_key: Option<String>,
}

/// What the scan knows about an identified video, to hand on to its subtitles.
#[derive(Clone)]
struct IndexedVideo {
    row_id: Uuid,
    imdb_id: Option<String>,
    local_key: Option<String>,
    title: Option<String>,
    season: Option<i64>,
    episode: Option<i64>,
    year: Option<i64>,
}

/// The folder an entry sits in, as listed.
fn parent_dir(entry_rel: &str) -> String {
    entry_rel
        .rsplit_once('/')
        .map_or_else(String::new, |(dir, _)| dir.to_string())
}

/// The stored state of an indexed video, once its sidecars have been applied.
async fn reread_video(ctx: &AppContext, row_id: Uuid) -> Result<Option<IndexedVideo>> {
    let row: Option<(
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    )> = sqlx::query_as(
        "SELECT imdb_id, local_key, title, season, episode, year \
         FROM opendal_files WHERE id = ?",
    )
    .bind(row_id)
    .fetch_optional(&ctx.db)
    .await?;
    Ok(row.map(
        |(imdb_id, local_key, title, season, episode, year)| IndexedVideo {
            row_id,
            imdb_id,
            local_key,
            title,
            season,
            episode,
            year,
        },
    ))
}

async fn scan_addon(
    ctx: &AppContext,
    tmdb: &Option<sdks::RestClient<sdks::BearerAuth>>,
    addon: &Addon,
) -> Result<LibraryChange> {
    let before = index_row_count(ctx, addon.id).await?;
    let cfg = addon
        .preset
        .config
        .expose();
    let media_kind = OpendalKind::from_cfg(cfg);
    let is_local = addon
        .preset
        .kind
        == "opendal-local";
    let local_mode = LocalMetadataMode::for_addon(is_local, media_kind, cfg);
    let sidecar_format = if local_mode == LocalMetadataMode::Off {
        SidecarFormat::None
    } else {
        SidecarFormat::from_cfg(cfg)
    };
    let embedded = embedded_metadata_for(local_mode, cfg);
    let series_before = if local_mode != LocalMetadataMode::Off {
        local_series_episodes(ctx, addon.id).await?
    } else {
        Default::default()
    };
    if local_mode != LocalMetadataMode::Prefer {
        // Sidecar metadata of matched files is only read in `prefer` mode.
        sqlx::query(
            "UPDATE opendal_files SET local_meta = NULL \
             WHERE addon_id = ? AND local_key IS NULL AND local_meta IS NOT NULL",
        )
        .bind(addon.id)
        .execute(&ctx.db)
        .await?;
    }

    info!(addon = %addon.name, kind = %addon.preset.kind, media_kind = %media_kind, %local_mode, "opendal: scanning");

    let is_media_ext: fn(&str) -> bool = if media_kind == OpendalKind::Track {
        |ext| {
            ext == "strm"
                || remux_sdks::remux::AudioContainer::parse_known(ext).is_some()
        }
    } else {
        |ext| {
            ext == "strm"
                || remux_sdks::remux::VideoContainer::parse_known(ext).is_some()
        }
    };

    let track_num_re = Regex::new(r"^(\d{1,3})[.\s\-_\[\]]+").unwrap();

    // Build (operator, list_from, path_prefix) for each configured path.
    // Local: one Fs operator per root, list from "/", prefix gives absolute stored path.
    // WebDAV: one shared operator, list from each sub-path, no prefix needed.
    let scan_roots: Vec<(opendal::Operator, String, String)> = if is_local {
        cfg_paths_local(cfg)?
            .into_iter()
            .map(|p| {
                let op =
                    opendal::Operator::new(opendal::services::Fs::default().root(&p))?
                        .finish();
                Ok((op, "/".to_string(), p))
            })
            .collect::<Result<_>>()?
    } else {
        let op = build_webdav_operator(cfg)?;
        cfg_paths_webdav(cfg)
            .into_iter()
            .map(|p| (op.clone(), p, String::new()))
            .collect()
    };

    let mut seen_ids: Vec<Uuid> = Vec::new();
    let mut upserted = 0usize;

    let probe_on_scan = addon.probe_on_scan && media_kind != OpendalKind::Track;
    // With probing off, existing probe data is kept, but it must still be dropped
    // when its file changes, so changes are tracked while any probe data remains.
    let track_probes = probe_on_scan
        || embedded
        || sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM opendal_files WHERE addon_id = ? AND probe_data IS NOT NULL)",
        )
        .bind(addon.id)
        .fetch_one(&ctx.db)
        .await?;
    // Per row: the probed version, and whether probe data and embedded
    // metadata are stored.
    #[allow(clippy::type_complexity)]
    let known_probes: std::collections::HashMap<
        Uuid,
        (Option<String>, bool, bool),
    > = if track_probes {
        sqlx::query_as::<_, (Uuid, Option<String>, bool, bool)>(
                "SELECT id, probe_version, probe_data IS NOT NULL, embedded_meta IS NOT NULL \
                 FROM opendal_files WHERE addon_id = ?",
            )
            .bind(addon.id)
            .fetch_all(&ctx.db)
            .await?
            .into_iter()
            .map(|(id, version, has, has_embedded)| (id, (version, has, has_embedded)))
            .collect()
    } else {
        Default::default()
    };
    let webdav_probe = if (probe_on_scan || embedded) && !is_local {
        WebdavProbeBase::from_cfg(cfg)
    } else {
        None
    };
    let mut probe_jobs: Vec<ProbeJob> = Vec::new();
    let mut path_id_memo = PathIdMemo::default();
    let mut videos: std::collections::HashMap<(String, String), IndexedVideo> =
        Default::default();
    let mut pending_subs: Vec<PendingSub> = Vec::new();
    let mut air_dates = AirDateMemo::default();
    // Videos whose sidecars gave no episode numbers: dropped, with their subtitles.
    let mut unnumbered: std::collections::HashSet<Uuid> = Default::default();
    let scan_started = Utc::now().naive_utc();

    // Debrid-style WebDAV shares only ever add folders, so a folder that has not
    // changed since it was indexed is not walked again. This is opt-in
    // (`incremental_scan: true` in the addon config): many servers only bump a
    // directory's mtime for direct children, so a change deep in a tree may not be
    // seen until the weekly full walk. Local scans never skip.
    let incremental = if is_local || cfg["incremental_scan"].as_bool() != Some(true) {
        None
    } else {
        IncrementalIndex::load(ctx, addon.id).await?
    };

    // Stored-path prefixes of the configured paths that could not be listed in
    // full. Their rows are kept instead of pruned: a failed listing says nothing
    // about which files are gone.
    let mut failed_roots: Vec<String> = Vec::new();

    for (operator, list_from, path_prefix) in scan_roots {
        let root = if is_local {
            path_prefix
                .trim_end_matches('/')
                .to_string()
        } else {
            list_from
                .trim_matches('/')
                .to_string()
        };
        // Local identities are anchored here: the root for local scans, the
        // listed sub-path for WebDAV.
        let scan_base = if path_prefix.is_empty() {
            list_from.as_str()
        } else {
            path_prefix.as_str()
        };
        let mut sidecars = SidecarIndex::default();
        let mut local_rows: Vec<LocalRow> = Vec::new();
        let (mut single, mut lister) = match open_scan_source(
            &operator,
            &list_from,
            is_local,
            incremental.as_ref(),
            &mut seen_ids,
        )
        .await
        {
            Ok(source) => source,
            Err(e) => {
                warn!(addon = %addon.name, path = %list_from, error = %e, "opendal: listing failed, skipping path");
                failed_roots.push(root);
                continue;
            }
        };

        loop {
            // A lister ends after its first error, so after one this either moves
            // on to the next folder of an incremental walk or ends this path.
            let entry = match next_scan_entry(&mut single, &mut lister).await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(e) => {
                    warn!(addon = %addon.name, path = %list_from, error = %e, "opendal: listing failed, keeping this path's rows");
                    if !failed_roots.contains(&root) {
                        failed_roots.push(root.clone());
                    }
                    continue;
                }
            };
            // The lister classifies entries from a raw readdir() call, which does not
            // follow symlinks and reports them as EntryMode::Unknown. Resolve those
            // via stat() (which does follow symlinks) so symlinked media files staged
            // by tools like Sonarr/Radarr + a debrid manager are indexed correctly.
            let mode = entry
                .metadata()
                .mode();
            let is_file = mode == EntryMode::FILE
                || (mode == EntryMode::Unknown
                    && operator
                        .stat(entry.path())
                        .await
                        .map(|m| m.mode() == EntryMode::FILE)
                        .unwrap_or(false));
            if !is_file {
                continue;
            }

            let entry_rel = entry.path();
            let path = if path_prefix.is_empty() {
                entry_rel.to_string()
            } else {
                format!(
                    "{}/{}",
                    path_prefix.trim_end_matches('/'),
                    entry_rel.trim_start_matches('/')
                )
            };
            let name = entry.name();
            let ext = std::path::Path::new(name)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();

            // Subtitle files are linked to their video once the whole listing
            // has been seen, whatever order the two were listed in.
            if SUBTITLE_EXTENSIONS.contains(&ext.as_str()) {
                // The identity it falls back to when no video is beside it.
                let local_key = (local_mode != LocalMetadataMode::Off).then(|| {
                    let stem = stem_without_ext(name);
                    let (base_stem, _, _, _) = split_subtitle_stem(&stem);
                    if media_kind == OpendalKind::Episode {
                        let title_stem = without_id_tags(&base_stem);
                        let parsed = common::hunch().run(&title_stem);
                        local_series_key(
                            addon.id,
                            scan_base,
                            &scan_components(&entry_rel, &list_from),
                            parsed
                                .title()
                                .unwrap_or(title_stem.as_str()),
                        )
                    } else {
                        local_movie_key(addon.id, &parent_dir(&path), &base_stem)
                    }
                });
                pending_subs.push(PendingSub {
                    dir: parent_dir(&path),
                    path,
                    name: name.to_string(),
                    local_key,
                });
                continue;
            }

            if sidecar_format != SidecarFormat::None && is_sidecar_name(&name, &ext) {
                sidecars.insert(&entry_rel, entry.metadata());
                continue;
            }

            if !is_media_ext(ext.as_str()) {
                continue;
            }

            // Skip files inside special-feature subdirectories or with extra-file names.
            // Aligned with Jellyfin's NamingOptions.VideoExtraRules.
            const SKIP_DIRS: &[&str] = &[
                "trailers",
                "trailer",
                "backdrops",
                "behind the scenes",
                "deleted scenes",
                "interviews",
                "interview",
                "scenes",
                "samples",
                "shorts",
                "featurettes",
                "featurette",
                "extras",
                "extra",
                "other",
                "clips",
                "specials",
            ];
            const SKIP_STEMS: &[&str] = &["trailer", "sample", "theme"];
            const SKIP_SUFFIXES: &[&str] = &[
                "-trailer",
                ".trailer",
                "_trailer",
                "- trailer",
                "-sample",
                ".sample",
                "_sample",
                "- sample",
                "-scene",
                "-clip",
                "-interview",
                "-behindthescenes",
                "-deleted",
                "-deletedscene",
                "-featurette",
                "-short",
                "-extra",
                "-other",
            ];
            let dir_part = entry_rel
                .trim_end_matches('/')
                .rsplit_once('/')
                .map_or("", |(dir, _)| dir);
            if dir_part
                .split('/')
                .any(|c| {
                    let normalized = c.trim_matches(|ch: char| {
                        ch == '.' || ch == '[' || ch == ']' || ch.is_whitespace()
                    });
                    SKIP_DIRS
                        .iter()
                        .any(|s| normalized.eq_ignore_ascii_case(s))
                })
            {
                debug!(path, "opendal: skipping file in special-feature subdir");
                continue;
            }
            let stem = std::path::Path::new(name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if SKIP_STEMS
                .iter()
                .any(|s| stem.eq_ignore_ascii_case(s))
                || SKIP_SUFFIXES
                    .iter()
                    .any(|s| {
                        stem.len() >= s.len()
                            && stem
                                .get(stem.len() - s.len()..)
                                .is_some_and(|tail| tail.eq_ignore_ascii_case(s))
                    })
            {
                debug!(path, "opendal: skipping extra file by filename");
                continue;
            }

            // An unnumbered file in a series addon may still be numbered by its
            // sidecars; one that is not is dropped once they have been read.
            let sidecars_may_number = media_kind == OpendalKind::Episode
                && sidecar_format != SidecarFormat::None;
            // Such a file may be a movie sharing the root, so its title is not
            // searched for.
            let numbered_only_by_sidecars = is_other_kind(media_kind, name);
            if numbered_only_by_sidecars && !sidecars_may_number {
                debug!(path, kind = %media_kind, "opendal: video is not of this addon's kind, skipping");
                continue;
            }
            let row_id = common::get_stable_uuid(format!("{}:{}", addon.id, path));
            seen_ids.push(row_id);

            let stored_path: String = if ext == "strm" {
                match operator
                    .read(entry_rel)
                    .await
                {
                    Ok(buf) => {
                        let url = String::from_utf8_lossy(&buf.to_bytes())
                            .trim()
                            .to_string();
                        if url.is_empty() {
                            warn!(path, "opendal: empty strm file, skipping");
                            continue;
                        }
                        url
                    }
                    Err(e) => {
                        warn!(path, error = %e, "opendal: failed to read strm, skipping");
                        continue;
                    }
                }
            } else {
                path.clone()
            };

            let stem = std::path::Path::new(name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(name)
                .to_string();

            let jellyfin_ids = db::ExternalIds::from_path(&path);

            let mut local_key: Option<String> = None;
            // For a file matched by a title search: the local identity it
            // takes if its NFO says it is not on a provider.
            let mut demote_key: Option<String> = None;
            let mut match_attempted_at: Option<chrono::NaiveDateTime> = None;
            let (title, season, episode, track_number, year, imdb_id) = match media_kind
            {
                OpendalKind::Track => {
                    let track_number = track_num_re
                        .captures(&stem)
                        .and_then(|c| c.get(1))
                        .and_then(|m| {
                            m.as_str()
                                .parse::<i64>()
                                .ok()
                        });
                    let clean_stem = if track_number.is_some() {
                        track_num_re
                            .replace(&stem, "")
                            .into_owned()
                    } else {
                        stem.clone()
                    };
                    let parsed = common::hunch().run(&clean_stem);
                    let title = parsed
                        .title()
                        .unwrap_or(clean_stem.as_str())
                        .to_string();
                    (Some(title), None, None, track_number, None, None)
                }
                OpendalKind::Episode => {
                    let title_stem = without_id_tags(&stem);
                    let parsed = common::hunch().run(&title_stem);
                    let (season, episode) = year_season_episode(&stem)
                        .map(|(s, e)| (Some(s), Some(e)))
                        .unwrap_or((
                            parsed
                                .season()
                                .map(|s| s as i64),
                            parsed
                                .episode()
                                .map(|e| e as i64),
                        ));

                    // When the filename starts with the episode code (e.g. "S01E07 - Title"),
                    // hunch finds no title before it and returns None. In that case the series
                    // folder name is the authoritative source; using the stem would store the
                    // episode title (or the whole filename) as the series name.
                    let (clean_title, year) = match parsed
                        .title()
                        .filter(|t| !t.is_empty())
                    {
                        Some(t) => {
                            let year = parsed
                                .year()
                                .map(|y| y as i64);
                            (t.to_string(), year)
                        }
                        None if entry_rel
                            .trim_end_matches('/')
                            .contains('/') =>
                        {
                            let series_dir = without_id_tags(
                                entry_rel
                                    .trim_end_matches('/')
                                    .split('/')
                                    .next()
                                    .unwrap_or(entry_rel),
                            );
                            let dir_parsed = common::hunch().run(&series_dir);
                            let title = dir_parsed
                                .title()
                                .filter(|t| !t.is_empty())
                                .unwrap_or(&series_dir)
                                .to_string();
                            let year = dir_parsed
                                .year()
                                .map(|y| y as i64);
                            (title, year)
                        }
                        _ => {
                            let year = parsed
                                .year()
                                .map(|y| y as i64);
                            (title_stem.clone(), year)
                        }
                    };

                    let matched =
                        if numbered_only_by_sidecars && jellyfin_ids.is_empty() {
                            FileMatch {
                                imdb_id: None,
                                attempted_at: None,
                            }
                        } else {
                            match_file(
                                ctx,
                                addon.id,
                                &stored_path,
                                &jellyfin_ids,
                                &clean_title,
                                None,
                                true,
                                tmdb,
                                &mut path_id_memo,
                            )
                            .await?
                        };
                    match_attempted_at = matched.attempted_at;
                    let (season, episode) =
                        match (&matched.imdb_id, tmdb, air_date_in(&stem)) {
                            (Some(imdb), Some(client), Some(date)) => air_dates
                                .numbers(client, imdb, date)
                                .await
                                .map_or((season, episode), |(s, e)| (Some(s), Some(e))),
                            _ => (season, episode),
                        };
                    let title = if matched
                        .imdb_id
                        .is_some()
                    {
                        if jellyfin_ids.is_empty() && sidecar_format.reads_nfo() {
                            demote_key = Some(local_series_key(
                                addon.id,
                                scan_base,
                                &scan_components(&entry_rel, &list_from),
                                &clean_title,
                            ));
                        }
                        clean_title
                    } else if local_mode == LocalMetadataMode::Off
                        // Sidecars may still number the episode.
                        || ((season.is_none() || episode.is_none())
                            && sidecar_format == SidecarFormat::None)
                    {
                        debug!(path, title = %clean_title, "opendal: no IMDB id, skipping");
                        // Not seen, so a row an earlier scan stored under a
                        // local identity is pruned.
                        seen_ids.pop();
                        continue;
                    } else {
                        let rel = scan_components(&entry_rel, &list_from);
                        local_key = Some(local_series_key(
                            addon.id,
                            scan_base,
                            &rel,
                            &clean_title,
                        ));
                        local_series_title(&rel).unwrap_or(clean_title)
                    };

                    (Some(title), season, episode, None, year, matched.imdb_id)
                }
                _ => {
                    // movie
                    let title_stem = without_id_tags(&stem);
                    let parsed = common::hunch().run(&title_stem);
                    let year = parsed
                        .year()
                        .map(|y| y as i64);
                    let clean_title =
                        movie_title_from_stem(&title_stem, parsed.title(), year);

                    let matched = match_file(
                        ctx,
                        addon.id,
                        &stored_path,
                        &jellyfin_ids,
                        &clean_title,
                        year,
                        false,
                        tmdb,
                        &mut path_id_memo,
                    )
                    .await?;
                    match_attempted_at = matched.attempted_at;
                    if matched
                        .imdb_id
                        .is_some()
                    {
                        if jellyfin_ids.is_empty() && sidecar_format.reads_nfo() {
                            demote_key = Some(local_movie_key(
                                addon.id,
                                &parent_dir(&path),
                                &stem,
                            ));
                        }
                    } else {
                        if local_mode == LocalMetadataMode::Off {
                            debug!(path, title = %clean_title, "opendal: no IMDB id, skipping");
                            // Not seen, so a row an earlier scan stored under a
                            // local identity is pruned.
                            seen_ids.pop();
                            continue;
                        }
                        local_key =
                            Some(local_movie_key(addon.id, &parent_dir(&path), &stem));
                    }

                    (Some(clean_title), None, None, None, year, matched.imdb_id)
                }
            };

            if imdb_id.is_some() || local_key.is_some() {
                videos.insert(
                    (parent_dir(&path), stem.to_lowercase()),
                    IndexedVideo {
                        row_id,
                        imdb_id: imdb_id.clone(),
                        local_key: local_key.clone(),
                        title: title.clone(),
                        season,
                        episode,
                        year,
                    },
                );
            }

            // Jellyfin music layout, see `music_layout`. Without embedded tags the
            // folder names are the source of truth for artist/album.
            let (artist, album, disc_number) = if media_kind == OpendalKind::Track {
                music_layout(&entry_rel, &list_from)
            } else {
                (None, None, None)
            };

            // The local lister reports neither length nor mtime, so probing falls
            // back to a stat to detect changed files.
            let mut meta = entry
                .metadata()
                .clone();
            if track_probes
                && (meta.content_length() == 0
                    || (meta
                        .last_modified()
                        .is_none()
                        && meta
                            .etag()
                            .is_none()))
            {
                if let Ok(statted) = operator
                    .stat(entry.path())
                    .await
                {
                    meta = statted;
                }
            }
            let size = Some(meta.content_length() as i64);
            // For `.strm` files `stored_path` is the URL, so a retargeted file
            // changes the version even when its size doesn't.
            let probe_version =
                track_probes.then(|| probe_version_of(&stored_path, &meta));
            let now = Utc::now()
                .naive_utc()
                .to_string();

            let insert_result = sqlx::query(
                "INSERT INTO opendal_files \
                 (id, addon_id, media_kind, path, name, title, imdb_id, season, episode, track_number, year, size, scanned_at, artist, album, disc_number, local_key, match_attempted_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(id) DO UPDATE SET \
                   path = excluded.path, \
                   name = excluded.name, media_kind = excluded.media_kind, \
                   title = excluded.title, \
                   imdb_id = COALESCE(opendal_files.imdb_id, excluded.imdb_id), \
                   season = excluded.season, episode = excluded.episode, \
                   track_number = excluded.track_number, \
                   year = excluded.year, size = excluded.size, scanned_at = excluded.scanned_at, \
                   artist = excluded.artist, album = excluded.album, \
                   disc_number = excluded.disc_number, \
                   local_key = excluded.local_key, \
                   match_attempted_at = excluded.match_attempted_at, \
                   probe_data = CASE WHEN ? IS NOT NULL AND ? IS NOT opendal_files.probe_version THEN NULL ELSE opendal_files.probe_data END, \
                   embedded_meta = CASE WHEN ? IS NOT NULL AND ? IS NOT opendal_files.probe_version THEN NULL ELSE opendal_files.embedded_meta END",
            )
            .bind(row_id)
            .bind(addon.id)
            .bind(media_kind.as_ref())
            .bind(&stored_path)
            .bind(name)
            .bind(title.as_deref())
            .bind(imdb_id.as_deref())
            .bind(season)
            .bind(episode)
            .bind(track_number)
            .bind(year)
            .bind(size)
            .bind(&now)
            .bind(artist.as_deref())
            .bind(album.as_deref())
            .bind(disc_number)
            .bind(local_key.as_deref())
            .bind(match_attempted_at)
            .bind(probe_version.as_deref())
            .bind(probe_version.as_deref())
            .bind(probe_version.as_deref())
            .bind(probe_version.as_deref())
            .execute(&ctx.db)
            .await;

            // A UNIQUE(addon_id, path) clash here means some other row (a different
            // id) already holds this path — typically a stale entry from a file that
            // has since been renamed/regenerated (e.g. a `.strm` whose URL rotated).
            // `id` and `path` come from different sources for `.strm` entries (fs path
            // vs. the URL read from the file), so `ON CONFLICT(id)` can't reconcile it.
            // Skip only that specific violation instead of aborting the whole scan via
            // `?` — bailing out here would also skip `prune_stale_paths` below, so the
            // stale row would never get cleaned up and every future scan would hit the
            // same clash again. Any other error (connection loss, disk I/O, etc.) is
            // still propagated — swallowing those could make the scan report success
            // while `prune_stale_paths` deletes rows based on an incomplete `seen_ids`.
            match insert_result {
                Ok(_) => {
                    upserted += 1;
                    // Only unmatched files are described by their own tags.
                    let wants_embedded = embedded && local_key.is_some();
                    if local_key.is_some()
                        || demote_key.is_some()
                        || (local_mode == LocalMetadataMode::Prefer
                            && imdb_id.is_some())
                    {
                        local_rows.push(LocalRow {
                            id: row_id,
                            series_dir: (media_kind == OpendalKind::Episode)
                                .then(|| series_dir_of(&entry_rel, &list_from))
                                .flatten(),
                            rel: entry_rel
                                .trim_matches('/')
                                .to_string(),
                            local_key,
                            demote_key,
                            season,
                            episode,
                            searched: match_attempted_at
                                .is_some_and(|at| at >= scan_started),
                        });
                    }
                    let unchanged = known_probes
                        .get(&row_id)
                        .is_some_and(|(old_version, has_probe, has_embedded)| {
                            *has_probe
                                && *old_version == probe_version
                                && (*has_embedded || !wants_embedded)
                        });
                    if let Some(version) = probe_version
                        .filter(|_| (probe_on_scan || wants_embedded) && !unchanged)
                    {
                        let target = if stored_path.starts_with("http://")
                            || stored_path.starts_with("https://")
                        {
                            Some(ProbeJob {
                                row_id,
                                input: stored_path
                                    .clone()
                                    .into(),
                                headers: None,
                                version: version.clone(),
                                embedded: false,
                            })
                        } else if is_local {
                            Some(ProbeJob {
                                row_id,
                                input: stored_path
                                    .clone()
                                    .into(),
                                headers: None,
                                version: version.clone(),
                                embedded: false,
                            })
                        } else {
                            webdav_probe
                                .as_ref()
                                .map(|base| base.job(row_id, &entry_rel, version))
                        };
                        probe_jobs.extend(target.map(|job| ProbeJob {
                            embedded: wants_embedded,
                            ..job
                        }));
                    }
                }
                Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                    warn!(
                        path = %stored_path,
                        error = %e,
                        "opendal: skipping file due to UNIQUE(addon_id, path) collision"
                    );
                }
                Err(e) => return Err(e.into()),
            }
        }

        if local_mode != LocalMetadataMode::Off {
            let unnumbered_here = apply_sidecars(
                ctx,
                tmdb,
                addon.id,
                media_kind == OpendalKind::Episode,
                local_mode == LocalMetadataMode::Prefer,
                sidecar_format,
                &operator,
                &sidecars,
                local_rows,
                &mut path_id_memo,
            )
            .await?;
            if !unnumbered_here.is_empty() {
                seen_ids.retain(|id| !unnumbered_here.contains(id));
                unnumbered.extend(unnumbered_here);
            }
        }
    }

    // Link each subtitle to the video beside it (same folder, same name up to
    // its language/flag suffixes), which has already been identified. Only a
    // subtitle with no such video falls back to identifying itself.
    for PendingSub {
        dir,
        path,
        name,
        local_key: fallback_key,
    } in pending_subs
    {
        let stem = stem_without_ext(&name);
        let (base_stem, _, _, _) = split_subtitle_stem(&stem);
        // The video next to it already has the ids: no second lookup.
        let sibling = videos
            .get(&(dir.clone(), stem.to_lowercase()))
            .or_else(|| videos.get(&(dir.clone(), base_stem.to_lowercase())));
        // Its sidecars may have renumbered or re-identified the video since.
        let sibling = match sibling {
            Some(video) if unnumbered.contains(&video.row_id) => continue,
            Some(video) if local_mode != LocalMetadataMode::Off => {
                reread_video(ctx, video.row_id).await?
            }
            Some(video) => Some(video.clone()),
            None => None,
        };
        let jellyfin_ids = db::ExternalIds::from_path(&path);
        let parsed = common::hunch().run(&base_stem);

        let (imdb_id, local_key, season, episode, year, title_str) =
            if let Some(video) = sibling {
                (
                    video.imdb_id,
                    video.local_key,
                    video.season,
                    video.episode,
                    video.year,
                    video
                        .title
                        .unwrap_or_else(|| base_stem.clone()),
                )
            } else {
                match media_kind {
                    OpendalKind::Episode => {
                        let season = parsed
                            .season()
                            .map(|s| s as i64);
                        let episode = parsed
                            .episode()
                            .map(|e| e as i64);
                        let year = parsed
                            .year()
                            .map(|y| y as i64);
                        let clean_title = parsed
                            .title()
                            .unwrap_or(base_stem.as_str())
                            .to_string();
                        let existing_imdb =
                            fetch_existing_imdb(ctx, addon.id, &path).await?;
                        let imdb_id = if let Some(id) = existing_imdb {
                            Some(id)
                        } else if !jellyfin_ids.is_empty() {
                            if let Some(client) = tmdb {
                                resolve_path_ids(
                                    &mut path_id_memo,
                                    &jellyfin_ids,
                                    true,
                                    client,
                                )
                                .await
                            } else {
                                jellyfin_ids
                                    .imdb
                                    .clone()
                                    .map(Into::into)
                            }
                        } else {
                            if let Some(client) = tmdb {
                                MediaResolveService::resolve_imdb_from_search(
                                    client,
                                    &clean_title,
                                    None,
                                    true,
                                )
                                .await
                                .map(Into::into)
                            } else {
                                None
                            }
                        };
                        let (season, episode) =
                            match (&imdb_id, tmdb, air_date_in(&base_stem)) {
                                (Some(imdb), Some(client), Some(date)) => air_dates
                                    .numbers(client, imdb, date)
                                    .await
                                    .map_or((season, episode), |(s, e)| {
                                        (Some(s), Some(e))
                                    }),
                                _ => (season, episode),
                            };
                        let local_key = imdb_id
                            .is_none()
                            .then_some(fallback_key)
                            .flatten();
                        (imdb_id, local_key, season, episode, year, clean_title)
                    }
                    _ => {
                        let year = parsed
                            .year()
                            .map(|y| y as i64);
                        let clean_title = parsed
                            .title()
                            .unwrap_or(base_stem.as_str())
                            .to_string();
                        let existing_imdb =
                            fetch_existing_imdb(ctx, addon.id, &path).await?;
                        let imdb_id = if let Some(id) = existing_imdb {
                            Some(id)
                        } else if !jellyfin_ids.is_empty() {
                            if let Some(client) = tmdb {
                                resolve_path_ids(
                                    &mut path_id_memo,
                                    &jellyfin_ids,
                                    false,
                                    client,
                                )
                                .await
                            } else {
                                jellyfin_ids
                                    .imdb
                                    .clone()
                                    .map(Into::into)
                            }
                        } else {
                            if let Some(client) = tmdb {
                                MediaResolveService::resolve_imdb_from_search(
                                    client,
                                    &clean_title,
                                    year,
                                    false,
                                )
                                .await
                                .map(Into::into)
                            } else {
                                None
                            }
                        };
                        let local_key = imdb_id
                            .is_none()
                            .then_some(fallback_key)
                            .flatten();
                        (imdb_id, local_key, None, None, year, clean_title)
                    }
                }
            };

        if imdb_id.is_none() && local_key.is_none() {
            info!(
                path,
                "opendal: subtitle has no IMDB id and no video beside it, skipping"
            );
            continue;
        }

        let sub_id = common::get_stable_uuid(format!("{}:{}", addon.id, path));
        seen_ids.push(sub_id);
        let now = Utc::now()
            .naive_utc()
            .to_string();
        sqlx::query(
                    "INSERT INTO opendal_files \
                     (id, addon_id, media_kind, path, name, title, imdb_id, season, episode, track_number, year, size, scanned_at, local_key) \
                     VALUES (?, ?, 'subtitle', ?, ?, ?, ?, ?, ?, NULL, ?, NULL, ?, ?) \
                     ON CONFLICT(id) DO UPDATE SET \
                       path = excluded.path, name = excluded.name, \
                       title = excluded.title, \
                       imdb_id = excluded.imdb_id, \
                       season = excluded.season, episode = excluded.episode, \
                       year = excluded.year, scanned_at = excluded.scanned_at, \
                       local_key = excluded.local_key",
                )
                .bind(sub_id)
                .bind(addon.id)
                .bind(&path)
                .bind(&name)
                .bind(&title_str)
                .bind(imdb_id.as_deref())
                .bind(season)
                .bind(episode)
                .bind(year)
                .bind(&now)
                .bind(local_key.as_deref())
                .execute(&ctx.db)
                .await?;

        debug!(path, "opendal: indexed subtitle");
        upserted += 1;
    }

    if !failed_roots.is_empty() {
        seen_ids.extend(rows_under(ctx, addon.id, &failed_roots).await?);
    }
    let deleted = prune_stale_paths(ctx, addon.id, &seen_ids).await?;
    run_probe_jobs(ctx, addon, probe_jobs).await;
    if local_mode != LocalMetadataMode::Off {
        match local_meta::collect_art_garbage(
            &ctx.db,
            &ctx.config
                .data_dir,
        )
        .await
        {
            Ok(0) => {}
            Ok(n) => debug!(deleted = n, "opendal: removed unused artwork copies"),
            Err(e) => warn!(error = %e, "opendal: failed to clean up artwork copies"),
        }
    }

    if local_mode != LocalMetadataMode::Off {
        let series_after = local_series_episodes(ctx, addon.id).await?;
        refresh_changed_local_series(ctx, &series_before, &series_after).await;
    }

    // Rows are only ever pruned or added (an upsert keeps the count), so
    // with nothing pruned an unchanged count means no file was added.
    let change = LibraryChange::from(
        deleted > 0 || index_row_count(ctx, addon.id).await? != before,
    );

    info!(
        addon = %addon.name,
        upserted,
        deleted,
        ?change,
        "opendal: scan complete"
    );

    Ok(change)
}

/// The episode numbers indexed for each local series of an addon, keyed by
/// the series' local identity.
async fn local_series_episodes(
    ctx: &AppContext,
    addon_id: Uuid,
) -> Result<
    std::collections::HashMap<
        String,
        std::collections::BTreeSet<(Option<i64>, Option<i64>)>,
    >,
> {
    let rows: Vec<(String, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT local_key, season, episode FROM opendal_files \
         WHERE addon_id = ? AND media_kind = 'episode' AND local_key IS NOT NULL",
    )
    .bind(addon_id)
    .fetch_all(&ctx.db)
    .await?;
    let mut series: std::collections::HashMap<_, std::collections::BTreeSet<_>> =
        Default::default();
    for (key, season, episode) in rows {
        series
            .entry(key)
            .or_default()
            .insert((season, episode));
    }
    Ok(series)
}

/// Refreshes the metadata of each local series already in the library whose
/// episodes changed in this scan, so its new episodes are listed now rather
/// than at its next scheduled refresh. Series not in the library yet are
/// imported with their episodes by the catalog import.
async fn refresh_changed_local_series(
    ctx: &AppContext,
    before: &std::collections::HashMap<
        String,
        std::collections::BTreeSet<(Option<i64>, Option<i64>)>,
    >,
    after: &std::collections::HashMap<
        String,
        std::collections::BTreeSet<(Option<i64>, Option<i64>)>,
    >,
) {
    let mut changed: Vec<&String> = before
        .keys()
        .chain(after.keys())
        .filter(|key| before.get(*key) != after.get(*key))
        .collect();
    changed.sort();
    changed.dedup();
    let mut series = Vec::new();
    for key in changed {
        let id: Option<Uuid> = match sqlx::query_scalar(
            "SELECT id FROM media WHERE kind = 'series' \
             AND json_extract(external_ids, '$.custom_stremio_id') = ?",
        )
        .bind(key)
        .fetch_optional(&ctx.db)
        .await
        {
            Ok(id) => id,
            Err(e) => {
                warn!(series = %key, error = %e, "opendal: failed to look up a changed local series");
                continue;
            }
        };
        if let Some(Ok(Some(media))) = match id {
            Some(id) => Some(db::Media::get_by_id(&ctx.db, &id).await),
            None => None,
        } {
            series.push(media);
        }
    }
    if series.is_empty() {
        return;
    }
    info!(
        series = series.len(),
        "opendal: refreshing local series whose episodes changed"
    );
    if let Err(e) = ctx
        .addons
        .process_meta_batch(series, ctx, false, None)
        .await
    {
        warn!(error = %e, "opendal: failed to refresh changed local series");
    }
}

/// Row count of an addon's index. Every scan rewrites every row it sees, so
/// this is what tells a scan that found new files from one that found the
/// same files again.
async fn index_row_count(ctx: &AppContext, addon_id: Uuid) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT COUNT(*) FROM opendal_files WHERE addon_id = ?")
            .bind(addon_id)
            .fetch_one(&ctx.db)
            .await?,
    )
}

/// Identifies the exact file content a probe was taken from. For `.strm` files
/// `stored_path` is the target URL, so retargeting changes it even when the
/// size doesn't.
fn probe_version_of(stored_path: &str, meta: &opendal::Metadata) -> String {
    format!(
        "{stored_path}|{}|{:?}|{}",
        meta.content_length(),
        meta.last_modified(),
        meta.etag()
            .unwrap_or("")
    )
}

const PROBE_CONCURRENCY: usize = 4;

struct ProbeJob {
    row_id: Uuid,
    input: remux_utils::Secret<String>,
    headers: Option<String>,
    version: String,
    /// Also read the file's tags and cover art into `embedded_meta`.
    embedded: bool,
}

struct WebdavProbeBase {
    endpoint: String,
    auth_header: Option<String>,
}

impl WebdavProbeBase {
    fn from_cfg(cfg: &serde_json::Value) -> Option<Self> {
        use base64::Engine;
        let endpoint = cfg["endpoint"]
            .as_str()
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))?
            .trim_end_matches('/')
            .to_string();
        let username = cfg["username"]
            .as_str()
            .filter(|s| !s.is_empty());
        let password = cfg["password"]
            .as_str()
            .unwrap_or("");
        let auth_header = username.map(|u| {
            let token = base64::engine::general_purpose::STANDARD
                .encode(format!("{u}:{password}"));
            format!("Authorization: Basic {token}\r\n")
        });
        Some(Self {
            endpoint,
            auth_header,
        })
    }

    fn job(&self, row_id: Uuid, rel_path: &str, version: String) -> ProbeJob {
        let encoded = rel_path
            .trim_start_matches('/')
            .split('/')
            .map(|seg| urlencoding::encode(seg).into_owned())
            .collect::<Vec<_>>()
            .join("/");
        ProbeJob {
            row_id,
            input: format!("{}/{}", self.endpoint, encoded).into(),
            headers: self
                .auth_header
                .clone(),
            version,
            embedded: false,
        }
    }
}

/// Probes the queued files a few at a time and stores each result on its
/// `opendal_files` row. A failed probe is only logged: the row keeps no
/// probe data and playback probes it on demand as before. A job marked
/// `embedded` also stores the file's tags and cover art as `embedded_meta`.
async fn run_probe_jobs(ctx: &AppContext, addon: &Addon, jobs: Vec<ProbeJob>) {
    use futures::StreamExt;
    if jobs.is_empty() {
        return;
    }
    info!(addon = %addon.name, files = jobs.len(), "opendal: probing files");
    let probe_timeout = Duration::from_secs(
        db::Settings::get_config_or_default(&ctx.db)
            .await
            .probe_timeout_secs
            .unwrap_or(20) as u64,
    );
    let is_episode = addon
        .preset
        .config
        .expose()["media_kind"]
        .as_str()
        == Some("episode");
    let art_dir = local_meta::local_art_dir(
        &ctx.config
            .data_dir,
    );
    let mut stored = 0usize;
    let mut results = futures::stream::iter(jobs)
        .map(|job| async move {
            let embedded = job.embedded;
            let handle = tokio::task::spawn_blocking(move || {
                let input = job
                    .input
                    .expose();
                let headers = job
                    .headers
                    .as_deref();
                let (info, segments, found) =
                    crate::playback::probe::probe_media_embedded(
                        input,
                        headers,
                        Some(probe_timeout),
                    )?;
                let cover = found
                    .cover
                    .as_ref()
                    .filter(|_| embedded)
                    .and_then(|cover| {
                        crate::playback::probe::extract_cover(
                            input,
                            headers,
                            cover.stream_index,
                            Some(probe_timeout),
                        )
                        .inspect_err(
                            |e| debug!(error = %e, "opendal: cover extraction failed"),
                        )
                        .ok()
                        .map(|bytes| (cover.ext, bytes))
                    });
                anyhow::Ok((info, segments, found.tags, cover))
            });
            // An embedded job may run ffmpeg after ffprobe, each under the timeout.
            let budget = if embedded {
                probe_timeout * 2
            } else {
                probe_timeout
            };
            let probed = match tokio::time::timeout(budget, handle).await {
                Ok(Ok(Ok((mut info, segments, tags, cover)))) => {
                    if info
                        .video_stream()
                        .is_none()
                        && info
                            .audio_stream()
                            .is_none()
                    {
                        None
                    } else {
                        if !segments.is_empty() {
                            info.segments = Some(segments);
                        }
                        Some((info, embedded.then_some((tags, cover))))
                    }
                }
                Ok(Ok(Err(e))) => {
                    debug!(error = %e, "opendal: probe failed");
                    None
                }
                Ok(Err(e)) => {
                    warn!(error = %e, "opendal: probe task panicked");
                    None
                }
                Err(_) => {
                    debug!("opendal: probe timed out");
                    None
                }
            };
            (job.row_id, job.version, probed)
        })
        .buffer_unordered(PROBE_CONCURRENCY);
    while let Some((row_id, version, probed)) = results
        .next()
        .await
    {
        let Some((info, embedded)) = probed else {
            continue;
        };
        let embedded_meta = match embedded {
            Some((tags, cover)) => {
                let mut meta = local_meta::embedded::from_tags(&tags, is_episode);
                if let Some((ext, bytes)) = cover {
                    match local_meta::store_art(
                        &art_dir,
                        &format!("cover.{ext}"),
                        &bytes,
                    )
                    .await
                    {
                        Ok(path) => meta
                            .images
                            .push(local_meta::LocalImage {
                                kind: db::ImageKind::Primary,
                                path,
                                source: Some(format!("embedded|{version}")),
                            }),
                        Err(e) => {
                            warn!(error = %e, "opendal: failed to store cover art")
                        }
                    }
                }
                Some(sqlx::types::Json(meta))
            }
            None => None,
        };
        match sqlx::query(
            "UPDATE opendal_files SET probe_data = ?, probe_version = ?, \
             embedded_meta = COALESCE(?, embedded_meta) WHERE id = ?",
        )
        .bind(sqlx::types::Json(&info))
        .bind(version)
        .bind(embedded_meta)
        .bind(row_id)
        .execute(&ctx.db)
        .await
        {
            Ok(_) => stored += 1,
            Err(e) => warn!(error = %e, "opendal: failed to store probe data"),
        }
    }
    info!(addon = %addon.name, stored, "opendal: probing complete");
}

/// The response for a storage backend that failed to serve `path`, with what the
/// backend actually said logged: a file that is gone is a 404, but a refused
/// login or an unreachable server is not, and answering 404 for those sent
/// people looking for a missing file.
fn backend_error(
    addon_id: Uuid,
    path: &str,
    step: &str,
    error: opendal::Error,
) -> axum_anyhow::ApiError {
    use axum::http::StatusCode;
    let (status, detail) = match error.kind() {
        opendal::ErrorKind::NotFound => (
            StatusCode::NOT_FOUND,
            "file not found in the storage backend",
        ),
        opendal::ErrorKind::PermissionDenied => (
            StatusCode::BAD_GATEWAY,
            "the storage backend refused access (check its credentials)",
        ),
        opendal::ErrorKind::RateLimited => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the storage backend is rate limiting requests",
        ),
        _ => (StatusCode::BAD_GATEWAY, "the storage backend failed"),
    };
    warn!(%addon_id, path, step, kind = ?error.kind(), error = %error, "opendal backend request failed");
    axum_anyhow::ApiError::builder()
        .status(status)
        .title("stream")
        .detail(detail)
        .build()
}

/// Directory form of a configured WebDAV path (always with a trailing slash).
///
/// opendal's WebDAV backend cannot list recursively on its own, so it falls back to a
/// client-side walk. For a path *without* a trailing slash that walk starts from the
/// path's parent and only prefix-filters the results afterwards, which for a top-level
/// folder means crawling the entire share once per configured path.
fn webdav_dir_path(path: &str) -> String {
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        format!("/{trimmed}/")
    }
}

/// Whether a configured WebDAV path can name a single media file. Only such a path
/// is checked with a depth-0 PROPFIND: some servers answer that request on a folder
/// with the props of a file inside it, which made the folder look like a file and
/// left it unindexed.
fn has_media_extension(path: &str) -> bool {
    let name = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("");
    std::path::Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|ext| {
            ext == "strm"
                || remux_sdks::remux::VideoContainer::parse_known(&ext).is_some()
                || remux_sdks::remux::AudioContainer::parse_known(&ext).is_some()
        })
}

/// An entry produced by a scan: either from a lister or a path that is a single file.
struct ScanEntry {
    path: String,
    metadata: opendal::Metadata,
}

impl From<opendal::Entry> for ScanEntry {
    fn from(entry: opendal::Entry) -> Self {
        let (path, metadata) = entry.into_parts();
        Self { path, metadata }
    }
}

impl ScanEntry {
    fn path(&self) -> &str {
        &self.path
    }

    fn name(&self) -> &str {
        self.path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default()
    }

    fn metadata(&self) -> &opendal::Metadata {
        &self.metadata
    }
}

/// How far before the newest indexed row a folder's mtime must fall to count as
/// unchanged. Covers a change landing between listing a folder and writing its
/// rows, and clock skew between this server and the share.
const INCREMENTAL_SLACK: chrono::Duration = chrono::Duration::hours(1);

/// A full walk is forced when the stalest row was last seen longer ago than this.
const FULL_WALK_INTERVAL: chrono::Duration = chrono::Duration::days(7);

/// One indexed row, as far as the skip decision is concerned.
struct IndexedRow {
    id: Uuid,
    path: String,
    scanned_at: chrono::NaiveDateTime,
    /// A non-track row that never got an IMDB id.
    unresolved: bool,
}

/// What a previous scan stored, used to decide which top-level folders to skip.
struct IncrementalIndex {
    /// Sorted by stored path, so the rows below one folder are a contiguous slice.
    rows: Vec<IndexedRow>,
}

impl IncrementalIndex {
    /// `None` when skipping is not safe or not wanted for this addon:
    /// - rows from `.strm` files store the target URL as their path, so they cannot
    ///   be attributed to a folder;
    /// - the last full walk is too old. Many servers only bump a directory's mtime
    ///   for its direct children, so a change deep in a tree can go unseen; a
    ///   periodic full walk heals that. Walking a folder refreshes `scanned_at` of
    ///   every row in it, so the oldest `scanned_at` of the addon is when the last
    ///   full walk finished at the latest. That needs no extra state or migration.
    async fn load(ctx: &AppContext, addon_id: Uuid) -> Result<Option<Self>> {
        let raw: Vec<(Uuid, String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, path, scanned_at, media_kind, imdb_id FROM opendal_files \
             WHERE addon_id = ?",
        )
        .bind(addon_id)
        .fetch_all(&ctx.db)
        .await?;
        let mut rows: Vec<IndexedRow> = Vec::with_capacity(raw.len());
        let mut oldest: Option<chrono::NaiveDateTime> = None;
        for (id, path, scanned_at, media_kind, imdb_id) in raw {
            if path.starts_with("http://") || path.starts_with("https://") {
                return Ok(None);
            }
            let Ok(at) = chrono::NaiveDateTime::parse_from_str(
                &scanned_at,
                "%Y-%m-%d %H:%M:%S%.f",
            ) else {
                return Ok(None);
            };
            oldest = Some(oldest.map_or(at, |o| o.min(at)));
            // Files that cannot be resolved are normally not stored at all, so a
            // row with no id is the only trace of a failed resolution there can be.
            let unresolved = media_kind != OpendalKind::Track.as_ref()
                && imdb_id
                    .as_deref()
                    .is_none_or(str::is_empty);
            rows.push(IndexedRow {
                id,
                path,
                scanned_at: at,
                unresolved,
            });
        }
        if oldest.is_some_and(|o| o < Utc::now().naive_utc() - FULL_WALK_INTERVAL) {
            return Ok(None);
        }
        rows.sort_unstable_by(|a, b| {
            a.path
                .cmp(&b.path)
        });
        Ok(Some(Self { rows }))
    }

    /// Ids of the folder's rows when the folder can be skipped: it already has rows,
    /// none of them failed to resolve, and its mtime is known and not newer than the
    /// newest of them.
    fn unchanged_rows(
        &self,
        dir_path: &str,
        modified: Option<chrono::DateTime<Utc>>,
    ) -> Option<Vec<Uuid>> {
        let modified = modified?.naive_utc();
        let start = self
            .rows
            .partition_point(|r| {
                r.path
                    .as_str()
                    < dir_path
            });
        let mut newest: Option<chrono::NaiveDateTime> = None;
        let mut ids = Vec::new();
        for row in self.rows[start..]
            .iter()
            .take_while(|r| {
                r.path
                    .starts_with(dir_path)
            })
        {
            if row.unresolved {
                return None;
            }
            ids.push(row.id);
            newest = Some(newest.map_or(row.scanned_at, |n| n.max(row.scanned_at)));
        }
        (modified <= newest? - INCREMENTAL_SLACK).then_some(ids)
    }
}

type EntryStream = std::pin::Pin<
    Box<dyn futures::Stream<Item = opendal::Result<opendal::Entry>> + Send>,
>;

/// Opens one configured scan path. A WebDAV path that points at a single file yields
/// just that entry; anything else is walked as a directory from its own root. With an
/// index, the directory is listed one level deep and only folders that are new or
/// changed are walked; the rows of skipped folders are added to `seen_ids` so they
/// are not pruned.
async fn open_scan_source(
    operator: &opendal::Operator,
    list_from: &str,
    is_local: bool,
    index: Option<&IncrementalIndex>,
    seen_ids: &mut Vec<Uuid>,
) -> Result<(Option<ScanEntry>, Option<EntryStream>)> {
    if is_local {
        let lister = operator
            .lister_with(list_from)
            .recursive(true)
            .await?;
        return Ok((None, Some(Box::pin(lister))));
    }
    let dir = webdav_dir_path(list_from);
    if dir != "/"
        && has_media_extension(&dir)
        && let Ok(meta) = operator
            .stat(dir.trim_end_matches('/'))
            .await
        && meta.mode() == EntryMode::FILE
    {
        let rel = dir
            .trim_matches('/')
            .to_string();
        return Ok((
            Some(ScanEntry {
                path: rel,
                metadata: meta,
            }),
            None,
        ));
    }
    let Some(index) = index else {
        let lister = operator
            .lister_with(&dir)
            .recursive(true)
            .await?;
        return Ok((None, Some(Box::pin(lister))));
    };

    let mut top = operator
        .lister_with(&dir)
        .await?;
    let mut direct = Vec::new();
    let mut walks = Vec::new();
    let mut skipped = 0usize;
    while let Some(entry) = top
        .try_next()
        .await?
    {
        if entry
            .metadata()
            .mode()
            != EntryMode::DIR
        {
            direct.push(entry);
            continue;
        }
        match index.unchanged_rows(
            entry.path(),
            entry
                .metadata()
                .last_modified(),
        ) {
            Some(ids) => {
                skipped += 1;
                seen_ids.extend(ids);
            }
            None => {
                walks.push(
                    operator
                        .lister_with(entry.path())
                        .recursive(true)
                        .await?,
                );
            }
        }
    }
    debug!(
        path = list_from,
        skipped,
        walked = walks.len(),
        "opendal: incremental scan"
    );
    use futures::StreamExt as _;
    Ok((
        None,
        Some(Box::pin(
            futures::stream::iter(
                direct
                    .into_iter()
                    .map(Ok),
            )
            .chain(futures::stream::iter(walks).flatten()),
        )),
    ))
}

async fn next_scan_entry(
    single: &mut Option<ScanEntry>,
    lister: &mut Option<EntryStream>,
) -> Result<Option<ScanEntry>> {
    if let Some(entry) = single.take() {
        return Ok(Some(entry));
    }
    match lister {
        Some(l) => Ok(l
            .try_next()
            .await?
            .map(ScanEntry::from)),
        None => Ok(None),
    }
}

fn build_webdav_operator(cfg: &serde_json::Value) -> Result<opendal::Operator> {
    let endpoint = cfg["endpoint"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("opendal-webdav: endpoint required"))?;
    let mut builder = opendal::services::Webdav::default().endpoint(endpoint);
    if let Some(u) = cfg["username"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        builder = builder.username(u);
    }
    if let Some(p) = cfg["password"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        builder = builder.password(p);
    }
    Ok(opendal::Operator::new(builder)?.finish())
}

/// The air date in a daily show's file name (`Show - 2026-10-11 - …`).
fn air_date_in(stem: &str) -> Option<chrono::NaiveDate> {
    static RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?:^|[^0-9])((?:19|20)[0-9]{2})[-._ ]([0-9]{2})[-._ ]([0-9]{2})(?:[^0-9]|$)")
            .unwrap()
    });
    let caps = RE.captures(stem)?;
    chrono::NaiveDate::from_ymd_opt(
        caps[1]
            .parse()
            .ok()?,
        caps[2]
            .parse()
            .ok()?,
        caps[3]
            .parse()
            .ok()?,
    )
}

/// How long fetched TMDB season listings are reused across scans.
const AIR_DATE_CACHE_TTL: Duration = Duration::from_secs(6 * 3600);

/// TMDB episode numbers by air date, for matched episodes whose file name
/// carries a date. TVDB (which Sonarr names daily shows by) and TMDB often
/// number such seasons differently, by year or by series number; the air
/// date is what both agree on. Fetched once per series and season per scan.
#[derive(Default)]
struct AirDateMemo {
    /// IMDb id → TMDB id and each season's first air date.
    series:
        std::collections::HashMap<String, Option<(i64, Vec<(i64, chrono::NaiveDate)>)>>,
    /// (TMDB id, season) → its episodes' air dates and numbers.
    seasons: std::collections::HashMap<(i64, i64), Vec<(chrono::NaiveDate, i64)>>,
}

impl AirDateMemo {
    /// TMDB's season and episode for the one episode of `imdb` that aired on
    /// `date`; `None` when TMDB has none, or several, that day.
    async fn numbers(
        &mut self,
        client: &sdks::RestClient<sdks::BearerAuth>,
        imdb: &str,
        date: chrono::NaiveDate,
    ) -> Option<(i64, i64)> {
        use sdks::CachedEndpoint;

        if !self
            .series
            .contains_key(imdb)
        {
            let found = Self::fetch_series(client, imdb).await;
            self.series
                .insert(imdb.to_string(), found);
        }
        let (tmdb_id, season_starts) = self
            .series
            .get(imdb)?
            .clone()?;
        // The latest season that started by `date`, and the one before it for
        // a season whose first episode TMDB dates late.
        let mut candidates: Vec<i64> = season_starts
            .iter()
            .filter(|(n, start)| *n > 0 && *start <= date)
            .map(|(n, _)| *n)
            .collect();
        candidates.sort_unstable();
        let mut hits = Vec::new();
        for season in candidates
            .into_iter()
            .rev()
            .take(2)
        {
            if !self
                .seasons
                .contains_key(&(tmdb_id, season))
            {
                let endpoint = sdks::tmdb::SeasonEndpoint {
                    series_id: tmdb_id,
                    season_number: season,
                    language: None,
                    append_to_response: None,
                };
                let episodes = match client
                    .execute(endpoint.with_cache(AIR_DATE_CACHE_TTL))
                    .await
                {
                    Ok(s) => s
                        .episodes
                        .iter()
                        .flatten()
                        .filter_map(|e| {
                            e.air_date
                                .map(|d| (d, e.episode_number))
                        })
                        .collect(),
                    Err(e) => {
                        debug!(tmdb_id, season, error = %e, "opendal: TMDB season lookup failed");
                        Vec::new()
                    }
                };
                self.seasons
                    .insert((tmdb_id, season), episodes);
            }
            hits.extend(
                self.seasons[&(tmdb_id, season)]
                    .iter()
                    .filter(|(d, _)| *d == date)
                    .map(|(_, e)| (season, *e)),
            );
        }
        match hits.as_slice() {
            [one] => Some(*one),
            _ => None,
        }
    }

    async fn fetch_series(
        client: &sdks::RestClient<sdks::BearerAuth>,
        imdb: &str,
    ) -> Option<(i64, Vec<(i64, chrono::NaiveDate)>)> {
        use sdks::CachedEndpoint;

        let tmdb_id = MediaResolveService::find_tmdb_id_by(
            imdb.to_string(),
            "imdb_id",
            true,
            client,
        )
        .await
        .ok()
        .flatten()?;
        let series = client
            .execute(
                sdks::tmdb::SeriesEndpoint {
                    id: tmdb_id,
                    language: None,
                    include_image_language: None,
                    include_video_language: None,
                    append_to_response: Vec::new(),
                }
                .with_cache(AIR_DATE_CACHE_TTL),
            )
            .await
            .inspect_err(
                |e| debug!(tmdb_id, error = %e, "opendal: TMDB series lookup failed"),
            )
            .ok()?;
        Some((
            tmdb_id,
            series
                .seasons
                .iter()
                .filter_map(|s| {
                    s.air_date
                        .map(|d| (s.season_number, d))
                })
                .collect(),
        ))
    }
}

/// What this scan already learned about a path's tmdb/tvdb id, per kind. A
/// show's folder id sits on every file under it, so without this a miss (say
/// a series id sent to the movie endpoint) is asked again for every file.
#[derive(Default)]
struct PathIdMemo(
    std::collections::HashMap<(bool, Option<i64>, Option<i64>), Option<String>>,
);

async fn resolve_path_ids(
    memo: &mut PathIdMemo,
    ids: &db::ExternalIds,
    is_tv: bool,
    client: &sdks::RestClient<sdks::BearerAuth>,
) -> Option<String> {
    if let Some(imdb) = &ids.imdb {
        return Some(
            imdb.clone()
                .into(),
        );
    }
    let key = (is_tv, ids.tmdb, ids.tvdb);
    if let Some(known) = memo
        .0
        .get(&key)
    {
        return known.clone();
    }
    let resolved: Option<String> =
        MediaResolveService::resolve_imdb_from_ids(ids, is_tv, client)
            .await
            .map(Into::into);
    memo.0
        .insert(key, resolved.clone());
    resolved
}

/// What a previous scan stored for a path.
#[derive(sqlx::FromRow, Default)]
struct StoredMatch {
    imdb_id: Option<String>,
    local_key: Option<String>,
    match_attempted_at: Option<chrono::NaiveDateTime>,
}

async fn fetch_stored_match(
    ctx: &AppContext,
    addon_id: Uuid,
    path: &str,
) -> Result<StoredMatch> {
    Ok(sqlx::query_as(
        "SELECT imdb_id, local_key, match_attempted_at FROM opendal_files \
         WHERE addon_id = ? AND path = ?",
    )
    .bind(addon_id)
    .bind(path)
    .fetch_optional(&ctx.db)
    .await?
    .unwrap_or_default())
}

/// How long a file indexed under a local identity waits before its next TMDB
/// lookup.
fn unmatched_retry_after() -> chrono::Duration {
    chrono::Duration::days(7)
}

struct FileMatch {
    imdb_id: Option<String>,
    /// When the last lookup that found nothing ran; `None` once matched.
    attempted_at: Option<chrono::NaiveDateTime>,
}

/// IMDb id of a scanned file: the one stored for its path, else its
/// Jellyfin-style path ids, else a TMDB title search. A file already indexed
/// under a local identity is not looked up again until
/// `unmatched_retry_after` has passed.
#[allow(clippy::too_many_arguments)]
async fn match_file(
    ctx: &AppContext,
    addon_id: Uuid,
    lookup_path: &str,
    path_ids: &db::ExternalIds,
    title: &str,
    search_year: Option<i64>,
    is_tv: bool,
    tmdb: &Option<sdks::RestClient<sdks::BearerAuth>>,
    memo: &mut PathIdMemo,
) -> Result<FileMatch> {
    let stored = fetch_stored_match(ctx, addon_id, lookup_path).await?;
    if stored
        .imdb_id
        .is_some()
    {
        return Ok(FileMatch {
            imdb_id: stored.imdb_id,
            attempted_at: None,
        });
    }
    let now = Utc::now().naive_utc();
    if let Some(at) = stored
        .match_attempted_at
        .filter(|at| {
            stored
                .local_key
                .is_some()
                && now - *at < unmatched_retry_after()
        })
    {
        return Ok(FileMatch {
            imdb_id: None,
            attempted_at: Some(at),
        });
    }
    let imdb_id = match tmdb {
        Some(client) if !path_ids.is_empty() => {
            resolve_path_ids(memo, path_ids, is_tv, client).await
        }
        None if !path_ids.is_empty() => path_ids
            .imdb
            .clone()
            .map(Into::into),
        Some(client) => MediaResolveService::resolve_imdb_from_search(
            client,
            title,
            search_year,
            is_tv,
        )
        .await
        .map(Into::into),
        None => None,
    };
    Ok(FileMatch {
        attempted_at: imdb_id
            .is_none()
            .then_some(now),
        imdb_id,
    })
}

// ---------------------------------------------------------------------------
// Sidecar metadata for files indexed under a local identity
// ---------------------------------------------------------------------------

/// Largest sidecar file that is read.
const MAX_SIDECAR_BYTES: usize = 1 << 20;

/// Largest artwork file that is copied.
const MAX_ART_BYTES: usize = 32 << 20;

/// NFO and `.plexmatch` files, and pictures that may be artwork.
fn is_sidecar_name(name: &str, ext: &str) -> bool {
    ext == "nfo"
        || name.eq_ignore_ascii_case(".plexmatch")
        || local_meta::artwork::is_image_ext(ext)
}

/// A sidecar file the walk passed.
struct SidecarEntry {
    rel: String,
    /// Size and modified time as listed; `None` when the lister reports
    /// neither (local scans).
    listed: Option<(u64, Option<chrono::DateTime<Utc>>)>,
}

/// Sidecar files a scan walked past, by operator-relative path. Lookups ignore
/// case, as Kodi, Jellyfin and Plex do.
#[derive(Default)]
struct SidecarIndex(std::collections::HashMap<String, SidecarEntry>);

impl SidecarIndex {
    fn insert(&mut self, rel: &str, meta: &opendal::Metadata) {
        let rel = rel.trim_matches('/');
        let listed = (meta.content_length() > 0
            || meta
                .last_modified()
                .is_some())
        .then(|| (meta.content_length(), meta.last_modified()));
        self.0
            .insert(
                rel.to_lowercase(),
                SidecarEntry {
                    rel: rel.to_string(),
                    listed,
                },
            );
    }

    fn entry(&self, dir: &str, name: &str) -> Option<&SidecarEntry> {
        self.0
            .get(&join_rel(dir, name).to_lowercase())
    }

    fn find(&self, dir: &str, name: &str) -> Option<&str> {
        self.entry(dir, name)
            .map(|e| {
                e.rel
                    .as_str()
            })
    }

    /// The picture named `{base}.{ext}` in `dir`, trying each image extension.
    fn find_image(&self, dir: &str, base: &str) -> Option<&SidecarEntry> {
        local_meta::artwork::IMAGE_EXTENSIONS
            .iter()
            .find_map(|ext| self.entry(dir, &format!("{base}.{ext}")))
    }
}

fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// Operator-relative path of the series folder of an episode at `rel_path`:
/// the first folder below the scanned directory. `None` for a file directly in
/// that directory.
fn series_dir_of(rel_path: &str, scan_dir: &str) -> Option<String> {
    let below = scan_components(rel_path, scan_dir).len();
    let all: Vec<&str> = rel_path
        .split('/')
        .filter(|c| !c.is_empty())
        .collect();
    (below >= 2).then(|| all[..=all.len() - below].join("/"))
}

/// A movie or episode file this scan indexed under a local identity.
struct LocalRow {
    id: Uuid,
    /// Operator-relative path of the file.
    rel: String,
    series_dir: Option<String>,
    /// `None` for a file with a match.
    local_key: Option<String>,
    /// The local identity a file matched by a title search takes when its
    /// NFO says it is not on a provider.
    demote_key: Option<String>,
    season: Option<i64>,
    episode: Option<i64>,
    /// This scan looked the file up on TMDB (it was not throttled).
    searched: bool,
}

/// Reads and parses sidecars, and copies artwork into the local-art store,
/// each file once per scan.
struct SidecarReader<'a> {
    operator: &'a opendal::Operator,
    index: &'a SidecarIndex,
    format: SidecarFormat,
    art_dir: std::path::PathBuf,
    /// Store paths of the copies earlier scans made, by their `source`.
    previous_art: std::collections::HashMap<String, String>,
    nfo: std::collections::HashMap<String, Arc<Vec<local_meta::nfo::Nfo>>>,
    plexmatch: std::collections::HashMap<String, Arc<local_meta::plexmatch::PlexMatch>>,
    /// Copies made this scan, by the image's operator-relative path.
    art: std::collections::HashMap<String, Option<(String, String)>>,
}

impl SidecarReader<'_> {
    async fn read_limited(&self, rel: &str, limit: usize) -> Option<Vec<u8>> {
        match self
            .operator
            .read(rel)
            .await
        {
            Ok(buf) if buf.len() <= limit => Some(buf.to_vec()),
            Ok(_) => {
                debug!(path = rel, "opendal: sidecar too large, ignoring");
                None
            }
            Err(e) => {
                warn!(path = rel, error = %e, "opendal: failed to read sidecar");
                None
            }
        }
    }

    async fn read(&self, rel: &str) -> Option<Vec<u8>> {
        self.read_limited(rel, MAX_SIDECAR_BYTES)
            .await
    }

    /// Store path and source of the copy of the image at `entry`, copying it
    /// when it is new or changed.
    async fn copy_art(&self, entry: &SidecarEntry) -> Option<(String, String)> {
        let (len, modified) = match entry.listed {
            Some(listed) => listed,
            None => {
                let meta = self
                    .operator
                    .stat(&entry.rel)
                    .await
                    .ok()?;
                (meta.content_length(), meta.last_modified())
            }
        };
        let source = format!(
            "{}|{len}|{}",
            entry.rel,
            modified.map_or(0, |m| m.timestamp())
        );
        if let Some(path) = self
            .previous_art
            .get(&source)
            .filter(|path| std::path::Path::new(path).exists())
        {
            return Some((path.clone(), source));
        }
        let bytes = self
            .read_limited(&entry.rel, MAX_ART_BYTES)
            .await?;
        let path = local_meta::store_art(&self.art_dir, &entry.rel, &bytes)
            .await
            .inspect_err(|e| warn!(path = entry.rel, error = %e, "opendal: failed to copy artwork"))
            .ok()?;
        Some((path, source))
    }

    /// The artwork of `level`: the first local file found per image kind,
    /// then the NFO's remote links for kinds still missing.
    async fn artwork(
        &mut self,
        level: local_meta::artwork::ArtLevel,
        stem: &str,
        dirs: local_meta::artwork::ArtDirs<'_>,
        links: impl Iterator<Item = &local_meta::nfo::NfoArt>,
    ) -> Vec<local_meta::LocalImage> {
        let mut images: Vec<local_meta::LocalImage> = Vec::new();
        for candidate in local_meta::artwork::candidates(self.format, level, stem, dirs)
        {
            if images
                .iter()
                .any(|i| i.kind == candidate.kind)
            {
                continue;
            }
            let Some(entry) = self
                .index
                .find_image(&candidate.dir, &candidate.base)
            else {
                continue;
            };
            let copied = match self
                .art
                .get(&entry.rel)
            {
                Some(copied) => copied.clone(),
                None => {
                    let copied = self
                        .copy_art(entry)
                        .await;
                    self.art
                        .insert(
                            entry
                                .rel
                                .clone(),
                            copied.clone(),
                        );
                    copied
                }
            };
            if let Some((path, source)) = copied {
                images.push(local_meta::LocalImage {
                    kind: candidate.kind,
                    path,
                    source: Some(source),
                });
            }
        }
        for link in links {
            if !images
                .iter()
                .any(|i| i.kind == link.kind)
            {
                images.push(local_meta::LocalImage {
                    kind: link.kind,
                    path: link
                        .url
                        .clone(),
                    source: None,
                });
            }
        }
        images
    }

    async fn nfo(
        &mut self,
        dir: &str,
        name: &str,
    ) -> Option<Arc<Vec<local_meta::nfo::Nfo>>> {
        let rel = self
            .index
            .find(dir, name)?
            .to_string();
        if let Some(docs) = self
            .nfo
            .get(&rel)
        {
            return Some(docs.clone());
        }
        let docs = Arc::new(
            self.read(&rel)
                .await
                .map(|bytes| local_meta::nfo::parse(&bytes))
                .unwrap_or_default(),
        );
        self.nfo
            .insert(rel, docs.clone());
        Some(docs)
    }

    async fn plexmatch(
        &mut self,
        dir: &str,
    ) -> Option<Arc<local_meta::plexmatch::PlexMatch>> {
        let rel = self
            .index
            .find(dir, ".plexmatch")?
            .to_string();
        if let Some(pm) = self
            .plexmatch
            .get(&rel)
        {
            return Some(pm.clone());
        }
        let pm = Arc::new(
            self.read(&rel)
                .await
                .map(|bytes| local_meta::plexmatch::parse(&bytes))
                .unwrap_or_default(),
        );
        self.plexmatch
            .insert(rel, pm.clone());
        Some(pm)
    }
}

/// What the sidecars say about one file: its metadata, the ids of its movie
/// or series, and its episode numbers.
struct SidecarFindings {
    meta: LocalMeta,
    ids: local_meta::SidecarIds,
    season: Option<i64>,
    episode: Option<i64>,
}

async fn movie_sidecars(
    reader: &mut SidecarReader<'_>,
    format: SidecarFormat,
    row: &LocalRow,
) -> SidecarFindings {
    let dir = &*parent_dir(&row.rel);
    let stem = stem_without_ext(
        row.rel
            .rsplit('/')
            .next()
            .unwrap_or_default(),
    );
    let mut meta = LocalMeta::default();
    let mut links = Vec::new();
    if format.reads_nfo() {
        for name in [format!("{stem}.nfo"), "movie.nfo".to_string()] {
            if let Some(docs) = reader
                .nfo(dir, &name)
                .await
            {
                if let Some(doc) =
                    local_meta::nfo::first_of(&docs, local_meta::nfo::NfoKind::Movie)
                {
                    meta = doc
                        .meta
                        .clone();
                    links = doc
                        .art
                        .clone();
                    break;
                }
            }
        }
    }
    meta.images = reader
        .artwork(
            local_meta::artwork::ArtLevel::Movie,
            &stem,
            local_meta::artwork::ArtDirs {
                file_dir: dir,
                series_dir: None,
                season_dir: None,
            },
            links.iter(),
        )
        .await;
    SidecarFindings {
        ids: meta
            .ids
            .clone(),
        meta,
        season: None,
        episode: None,
    }
}

async fn episode_sidecars(
    reader: &mut SidecarReader<'_>,
    format: SidecarFormat,
    row: &LocalRow,
) -> SidecarFindings {
    use local_meta::nfo::{self, NfoKind};

    let dir = &*parent_dir(&row.rel);
    let file_name = row
        .rel
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let stem = stem_without_ext(file_name);
    // A season folder below the series folder, as opposed to an episode lying
    // directly in the series folder.
    let season_dir = row
        .series_dir
        .as_deref()
        .filter(|series| *series != dir)
        .map(|_| dir);

    let mut series = LocalMeta::default();
    let mut episode = LocalMeta::default();
    let mut season_title = None;
    let mut season = None;
    let mut number = None;
    let mut show_links: Vec<nfo::NfoArt> = Vec::new();
    let mut episode_links: Vec<nfo::NfoArt> = Vec::new();

    if format.reads_nfo() {
        let mut named_seasons = Default::default();
        if let Some(series_dir) = row
            .series_dir
            .as_deref()
        {
            if let Some(docs) = reader
                .nfo(series_dir, "tvshow.nfo")
                .await
            {
                if let Some(show) = nfo::first_of(&docs, NfoKind::TvShow) {
                    series = show
                        .meta
                        .clone();
                    named_seasons = show
                        .named_seasons
                        .clone();
                    show_links = show
                        .art
                        .clone();
                }
            }
        }
        if let Some(docs) = reader
            .nfo(dir, &format!("{stem}.nfo"))
            .await
        {
            if let Some(ep) = nfo::episode(&docs) {
                if series
                    .title
                    .is_none()
                {
                    series.title = ep
                        .show_title
                        .clone();
                }
                season = ep.season;
                number = ep.episode;
                episode_links = ep
                    .art
                    .clone();
                episode = LocalMeta {
                    // Ids in an episode NFO are the episode's, not the series'.
                    ids: Default::default(),
                    ..ep.meta
                };
            }
        }
        if format == SidecarFormat::Jellyfin {
            if let Some(season_dir) = season_dir {
                if let Some(docs) = reader
                    .nfo(season_dir, "season.nfo")
                    .await
                {
                    if let Some(doc) = nfo::first_of(&docs, NfoKind::Season) {
                        season = season.or(doc.season);
                        season_title = doc
                            .meta
                            .title
                            .clone();
                    }
                }
            }
        }
        if season_title.is_none() {
            season_title = season
                .or(row.season)
                .and_then(|s| named_seasons.remove(&s));
        }
    }

    if format == SidecarFormat::Plex {
        let series_pm = match row
            .series_dir
            .as_deref()
        {
            Some(series_dir) => {
                reader
                    .plexmatch(series_dir)
                    .await
            }
            None => None,
        };
        let season_pm = match season_dir {
            Some(season_dir) => {
                reader
                    .plexmatch(season_dir)
                    .await
            }
            None => None,
        };
        let folder_season = season_pm
            .as_ref()
            .and_then(|pm| pm.season);
        let hint = season_pm
            .as_ref()
            .and_then(|pm| pm.episode_for(file_name))
            .or_else(|| {
                let series_dir = row
                    .series_dir
                    .as_deref()?;
                let below = row
                    .rel
                    .strip_prefix(series_dir)?;
                series_pm
                    .as_ref()?
                    .episode_for(below)
            });
        season = hint
            .and_then(|h| h.season)
            .or(folder_season);
        number = hint.map(|h| h.episode);
        if let Some(pm) = &series_pm {
            series.title = pm
                .title
                .clone();
            series.ids = pm
                .ids
                .clone();
        }
    }

    use local_meta::artwork::{ArtDirs, ArtLevel};
    let dirs = ArtDirs {
        file_dir: dir,
        series_dir: row
            .series_dir
            .as_deref(),
        season_dir,
    };
    series.images = reader
        .artwork(
            ArtLevel::Series,
            &stem,
            dirs,
            show_links
                .iter()
                .filter(|l| {
                    l.season
                        .is_none()
                }),
        )
        .await;
    let season_images = match season.or(row.season) {
        Some(n) => {
            reader
                .artwork(
                    ArtLevel::Season(n),
                    &stem,
                    dirs,
                    show_links
                        .iter()
                        .filter(|l| l.season == Some(n)),
                )
                .await
        }
        None => Vec::new(),
    };
    episode.images = reader
        .artwork(ArtLevel::Episode, &stem, dirs, episode_links.iter())
        .await;

    let ids = std::mem::take(&mut series.ids);
    let meta = LocalMeta {
        season_title,
        season_images,
        series: (!series.is_empty()).then(|| Box::new(series)),
        ..episode
    };
    SidecarFindings {
        meta,
        ids,
        season,
        episode: number,
    }
}

/// Whether a matched file's NFO (or its series' `tvshow.nfo`) says the item
/// is not on a provider, so the title search that matched it was wrong.
async fn is_off_provider(
    reader: &mut SidecarReader<'_>,
    row: &LocalRow,
    is_tv: bool,
) -> bool {
    use local_meta::nfo::{self, NfoKind};

    let dir = &*parent_dir(&row.rel);
    let stem = stem_without_ext(
        row.rel
            .rsplit('/')
            .next()
            .unwrap_or_default(),
    );
    let own = reader
        .nfo(dir, &format!("{stem}.nfo"))
        .await;
    if is_tv {
        if own
            .as_deref()
            .and_then(|docs| nfo::episode(docs))
            .is_some_and(|ep| ep.is_off_provider())
        {
            return true;
        }
        let Some(series_dir) = row
            .series_dir
            .as_deref()
        else {
            return false;
        };
        reader
            .nfo(series_dir, "tvshow.nfo")
            .await
            .is_some_and(|docs| {
                nfo::first_of(&docs, NfoKind::TvShow)
                    .is_some_and(nfo::Nfo::is_off_provider)
            })
    } else {
        let docs = match own {
            Some(docs) => Some(docs),
            None => {
                reader
                    .nfo(dir, "movie.nfo")
                    .await
            }
        };
        docs.is_some_and(|docs| {
            nfo::first_of(&docs, NfoKind::Movie).is_some_and(nfo::Nfo::is_off_provider)
        })
    }
}

/// Moves a file a title search matched wrongly, and its subtitles, to its
/// local identity `key`. Its next lookup waits the usual retry interval.
async fn demote(ctx: &AppContext, row_id: Uuid, key: &str, is_tv: bool) -> Result<()> {
    let Some((path, imdb, season, episode)): Option<(
        String,
        Option<String>,
        Option<i64>,
        Option<i64>,
    )> = sqlx::query_as(
        "SELECT path, imdb_id, season, episode FROM opendal_files WHERE id = ?",
    )
    .bind(row_id)
    .fetch_optional(&ctx.db)
    .await?
    else {
        return Ok(());
    };
    info!(
        path,
        imdb,
        key,
        "opendal: NFO says the file is not on a provider, using its local identity"
    );
    let now = Utc::now().naive_utc();
    sqlx::query(
        "UPDATE opendal_files SET imdb_id = NULL, local_key = ?, match_attempted_at = ? \
         WHERE id = ?",
    )
    .bind(key)
    .bind(now)
    .bind(row_id)
    .execute(&ctx.db)
    .await?;
    let Some(imdb) = imdb else {
        return Ok(());
    };
    // A movie's subtitles share its path stem, an episode's its numbers.
    let stem = path
        .rsplit_once('.')
        .map_or(path.as_str(), |(stem, _)| stem);
    sqlx::query(
        "UPDATE opendal_files SET imdb_id = NULL, local_key = ?, match_attempted_at = ? \
         WHERE media_kind = 'subtitle' AND imdb_id = ? \
           AND addon_id = (SELECT addon_id FROM opendal_files WHERE id = ?) \
           AND CASE WHEN ? THEN season IS ? AND episode IS ? \
                    ELSE substr(path, 1, length(?) + 1) = ? || '.' END",
    )
    .bind(key)
    .bind(now)
    .bind(&imdb)
    .bind(row_id)
    .bind(is_tv)
    .bind(season)
    .bind(episode)
    .bind(stem)
    .bind(stem)
    .execute(&ctx.db)
    .await?;
    Ok(())
}

/// Applies the sidecars of the files this scan indexed under a local identity:
/// stores their metadata, numbers episodes the file name couldn't, and moves a
/// movie or series whose sidecars name a resolvable id to that IMDb id. In
/// `prefer` mode the rows also include matched files, whose metadata is
/// stored but whose ids and numbers are kept.
/// Returns the episode rows that still have no season and episode number.
#[allow(clippy::too_many_arguments)]
async fn apply_sidecars(
    ctx: &AppContext,
    tmdb: &Option<sdks::RestClient<sdks::BearerAuth>>,
    addon_id: Uuid,
    is_tv: bool,
    prefer: bool,
    format: SidecarFormat,
    operator: &opendal::Operator,
    index: &SidecarIndex,
    rows: Vec<LocalRow>,
    memo: &mut PathIdMemo,
) -> Result<Vec<Uuid>> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    // What the previous scan read: ids that are new since then are looked up
    // even while the row's TMDB lookup is throttled, and unchanged artwork is
    // not copied again.
    let stored: Vec<(Uuid, sqlx::types::Json<LocalMeta>)> = sqlx::query_as(
        "SELECT id, local_meta FROM opendal_files \
         WHERE addon_id = ? AND local_meta IS NOT NULL",
    )
    .bind(addon_id)
    .fetch_all(&ctx.db)
    .await?;
    let mut previous_art: std::collections::HashMap<String, String> =
        Default::default();
    let mut stored_ids: std::collections::HashMap<Uuid, local_meta::SidecarIds> =
        Default::default();
    for (id, meta) in stored {
        let meta = meta.0;
        for image in meta.all_images() {
            if let Some(source) = &image.source {
                previous_art.insert(
                    source.clone(),
                    image
                        .path
                        .clone(),
                );
            }
        }
        let ids = match meta.series {
            Some(series) => series.ids,
            None => meta.ids,
        };
        stored_ids.insert(id, ids);
    }

    let mut reader = SidecarReader {
        operator,
        index,
        format,
        art_dir: local_meta::local_art_dir(
            &ctx.config
                .data_dir,
        ),
        previous_art,
        nfo: Default::default(),
        plexmatch: Default::default(),
        art: Default::default(),
    };
    let mut resolved: std::collections::HashMap<String, Option<String>> =
        Default::default();
    let mut unnumbered = Vec::new();

    for row in &rows {
        let demoted = match (&row.local_key, &row.demote_key) {
            (None, Some(key)) if is_off_provider(&mut reader, row, is_tv).await => {
                demote(ctx, row.id, key, is_tv).await?;
                Some(key.clone())
            }
            _ => None,
        };
        if row
            .local_key
            .is_none()
            && demoted.is_none()
            && !prefer
        {
            continue;
        }
        let mut found = if is_tv {
            episode_sidecars(&mut reader, format, row).await
        } else {
            movie_sidecars(&mut reader, format, row).await
        };

        let Some(local_key) = row
            .local_key
            .as_ref()
            .or(demoted.as_ref())
        else {
            // A matched file keeps its ids, numbers and title.
            let meta = (!found
                .meta
                .is_empty())
            .then(|| sqlx::types::Json(&found.meta));
            sqlx::query("UPDATE opendal_files SET local_meta = ? WHERE id = ?")
                .bind(meta)
                .bind(row.id)
                .execute(&ctx.db)
                .await?;
            continue;
        };
        if !found
            .ids
            .is_empty()
            && !resolved.contains_key(local_key)
            && (row.searched
                || stored_ids
                    .get(&row.id)
                    .is_none_or(|stored| *stored != found.ids))
        {
            let path_ids = found
                .ids
                .to_external_ids();
            let imdb = match tmdb {
                Some(client) => resolve_path_ids(memo, &path_ids, is_tv, client).await,
                None => path_ids
                    .imdb
                    .map(Into::into),
            };
            resolved.insert(local_key.clone(), imdb);
        }
        let matched = resolved
            .get(local_key)
            .is_some_and(Option::is_some);

        let season = found
            .season
            .or(row.season);
        let episode = found
            .episode
            .or(row.episode);
        if is_tv && (season.is_none() || episode.is_none()) {
            unnumbered.push(row.id);
            continue;
        }
        let title = if is_tv {
            found
                .meta
                .series
                .as_ref()
                .and_then(|s| {
                    s.title
                        .clone()
                })
        } else {
            found
                .meta
                .title
                .clone()
        };
        // Stored with the ids, so the next scan can tell when they change.
        if let Some(series) = found
            .meta
            .series
            .as_mut()
        {
            series.ids = found
                .ids
                .clone();
        } else if is_tv
            && !found
                .ids
                .is_empty()
        {
            found
                .meta
                .series = Some(Box::new(LocalMeta {
                ids: found
                    .ids
                    .clone(),
                ..Default::default()
            }));
        }
        let meta = ((prefer || !matched)
            && !found
                .meta
                .is_empty())
        .then(|| sqlx::types::Json(&found.meta));
        sqlx::query(
            "UPDATE opendal_files SET local_meta = ?, season = ?, episode = ?, \
             title = COALESCE(?, title) WHERE id = ?",
        )
        .bind(meta)
        .bind(season)
        .bind(episode)
        .bind(title)
        .bind(row.id)
        .execute(&ctx.db)
        .await?;
    }

    for (local_key, imdb) in resolved {
        let Some(imdb) = imdb else {
            continue;
        };
        info!(local_key, imdb, "opendal: sidecar id matched a local item");
        // Also moves the item's subtitles, which carry the same key.
        sqlx::query(
            "UPDATE opendal_files SET imdb_id = ?, local_key = NULL, \
             match_attempted_at = NULL, local_meta = CASE WHEN ? THEN local_meta END \
             WHERE addon_id = ? AND local_key = ?",
        )
        .bind(&imdb)
        .bind(prefer)
        .bind(addon_id)
        .bind(&local_key)
        .execute(&ctx.db)
        .await?;
    }

    Ok(unnumbered)
}

async fn fetch_existing_imdb(
    ctx: &AppContext,
    addon_id: Uuid,
    path: &str,
) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT imdb_id FROM opendal_files WHERE addon_id = ? AND path = ?",
    )
    .bind(addon_id)
    .bind(path)
    .fetch_optional(&ctx.db)
    .await?
    .flatten())
}

/// Ids of the addon's rows stored below any of `roots` (an empty root is the whole
/// share). Rows of `.strm` files store their target URL, so they cannot be placed
/// under a folder and are always included.
async fn rows_under(
    ctx: &AppContext,
    addon_id: Uuid,
    roots: &[String],
) -> Result<Vec<Uuid>> {
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id, path FROM opendal_files WHERE addon_id = ?")
            .bind(addon_id)
            .fetch_all(&ctx.db)
            .await?;
    Ok(rows
        .into_iter()
        .filter(|(_, path)| {
            path.starts_with("http://")
                || path.starts_with("https://")
                || roots
                    .iter()
                    .any(|root| path.starts_with(root.as_str()))
        })
        .map(|(id, _)| id)
        .collect())
}

async fn prune_stale_paths(
    ctx: &AppContext,
    addon_id: Uuid,
    seen: &[Uuid],
) -> Result<usize> {
    if seen.is_empty() {
        let result = sqlx::query("DELETE FROM opendal_files WHERE addon_id = ?")
            .bind(addon_id)
            .execute(&ctx.db)
            .await?;
        return Ok(result.rows_affected() as usize);
    }

    let mut tx = ctx
        .db
        .begin()
        .await?;
    sqlx::query(
        "CREATE TEMPORARY TABLE IF NOT EXISTS _opendal_seen (id BLOB NOT NULL PRIMARY KEY)",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM _opendal_seen")
        .execute(&mut *tx)
        .await?;

    for chunk in seen.chunks(500) {
        let mut qb =
            sqlx::QueryBuilder::new("INSERT OR IGNORE INTO _opendal_seen (id) ");
        qb.push_values(chunk.iter(), |mut b, id| {
            b.push_bind(*id);
        });
        qb.build()
            .execute(&mut *tx)
            .await?;
    }

    let result = sqlx::query(
        "DELETE FROM opendal_files \
         WHERE addon_id = ? AND id NOT IN (SELECT id FROM _opendal_seen)",
    )
    .bind(addon_id)
    .execute(&mut *tx)
    .await?;

    tx.commit()
        .await?;
    Ok(result.rows_affected() as usize)
}

#[cfg(test)]
mod tests {
    #[test]
    fn strm_urls_are_played_as_urls_on_every_backend() {
        use crate::stream::StreamDescriptor;
        let addon = |backend: &str| OpendalAddon {
            addon_id: Uuid::nil(),
            operator: Arc::new(
                opendal::Operator::new(opendal::services::Memory::default())
                    .unwrap()
                    .finish(),
            ),
            root: String::new(),
            backend: backend.to_string(),
            media_kind: OpendalKind::Movie,
            local_mode: LocalMetadataMode::Off,
            embedded: false,
        };
        let url = "https://user:pass@host/strm/e/token";
        for backend in ["webdav", "local"] {
            assert!(
                matches!(
                    addon(backend).descriptor_for(url),
                    StreamDescriptor::Http { url: ref u, .. } if u == url
                ),
                "{backend}"
            );
        }
        assert!(matches!(
            addon("webdav").descriptor_for("/movies/1917.mkv"),
            StreamDescriptor::Opendal { .. }
        ));
        assert!(matches!(
            addon("local").descriptor_for("/movies/1917.mkv"),
            StreamDescriptor::Local(_)
        ));
    }

    use std::sync::{Arc, atomic::AtomicU64};

    use chrono::Utc;
    use futures::StreamExt;
    use regex::Regex;
    use remux_sdks::stremio::ResourceType;
    use uuid::Uuid;

    use super::*;
    use crate::{
        Config,
        addons::{Addon, AddonPresetRef},
        common::{self, ProgressReporter},
        db,
        integration_test::{new_test_server, new_test_server_with_config},
        sdks,
        stream::StreamDescriptor,
    };

    #[test]
    fn webdav_dir_path_always_ends_with_slash() {
        assert_eq!(webdav_dir_path("/"), "/");
        assert_eq!(webdav_dir_path(""), "/");
        assert_eq!(
            webdav_dir_path("/Romeria (2025) [Bluray 1080p][Esp]"),
            "/Romeria (2025) [Bluray 1080p][Esp]/"
        );
        assert_eq!(webdav_dir_path("/a/b/"), "/a/b/");
    }

    fn propfind_body(entries: &[(&str, bool)]) -> String {
        let mut out =
            String::from(r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">"#);
        for (href, dir) in entries {
            let rt = if *dir {
                "<D:resourcetype><D:collection/></D:resourcetype>"
            } else {
                "<D:resourcetype/><D:getcontentlength>5</D:getcontentlength>"
            };
            out.push_str(&format!(
                "<D:response><D:href>{href}</D:href><D:propstat><D:prop>{rt}<D:getlastmodified>Mon, 01 Jan 2024 00:00:00 GMT</D:getlastmodified></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
            ));
        }
        out.push_str("</D:multistatus>");
        out
    }

    /// Minimal PROPFIND server: records every requested path.
    async fn mock_webdav(
        routes: Vec<(&'static str, String)>,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let base = format!(
            "http://{}",
            listener
                .local_addr()
                .unwrap()
        );
        let hits = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = hits.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener
                    .accept()
                    .await
                    .unwrap();
                let routes = routes.clone();
                let log = log.clone();
                tokio::spawn(async move {
                    // Read the headers up to the blank line, then any body the
                    // Content-Length announces, so the request is fully consumed.
                    let mut data: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 1024];
                    let header_end = loop {
                        if let Some(p) = data
                            .windows(4)
                            .position(|w| w == b"\r\n\r\n")
                        {
                            break p + 4;
                        }
                        match sock
                            .read(&mut chunk)
                            .await
                        {
                            Ok(0) | Err(_) => break data.len(),
                            Ok(n) => data.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let head = String::from_utf8_lossy(&data[..header_end]).to_string();
                    let content_length = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| {
                                    v.trim()
                                        .parse::<usize>()
                                        .ok()
                                })
                                .flatten()
                        })
                        .unwrap_or(0);
                    while data.len() < header_end + content_length {
                        match sock
                            .read(&mut chunk)
                            .await
                        {
                            Ok(0) | Err(_) => break,
                            Ok(n) => data.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let req = head;
                    let path = req
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("")
                        .to_string();
                    log.lock()
                        .unwrap()
                        .push(path.clone());
                    let (status, body) = match routes
                        .iter()
                        .find(|(p, _)| *p == path)
                    {
                        Some((_, b)) => ("207 Multi-Status", b.clone()),
                        None => ("404 Not Found", String::new()),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock
                        .write_all(resp.as_bytes())
                        .await;
                });
            }
        });
        (base, hits)
    }

    /// A server that answers every request with `status` and no body.
    async fn webdav_answering(status: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let base = format!(
            "http://{}",
            listener
                .local_addr()
                .unwrap()
        );
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener
                    .accept()
                    .await
                    .unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock
                        .read(&mut buf)
                        .await;
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock
                        .write_all(resp.as_bytes())
                        .await;
                });
            }
        });
        base
    }

    async fn serve_status(status: &'static str) -> axum::http::StatusCode {
        let base = webdav_answering(status).await;
        let addon = OpendalAddon {
            addon_id: Uuid::new_v4(),
            operator: Arc::new(
                opendal::Operator::new(
                    opendal::services::Webdav::default().endpoint(&base),
                )
                .unwrap()
                .finish(),
            ),
            root: base,
            backend: "webdav".to_string(),
            media_kind: OpendalKind::Movie,
            local_mode: LocalMetadataMode::Off,
            embedded: false,
        };
        let descriptor = crate::stream::StreamDescriptor::Opendal {
            addon_id: addon.addon_id,
            path: "movies/a.mkv".to_string(),
        };
        addon
            .serve_stream(&descriptor, &axum::http::HeaderMap::new())
            .await
            .err()
            .expect("the backend refused")
            .status()
    }

    /// Only a file that is really gone is a 404. A refused login or a failing
    /// server must not look like a missing file.
    #[tokio::test]
    async fn serving_a_file_reports_what_the_backend_said() {
        use axum::http::StatusCode;
        assert_eq!(serve_status("404 Not Found").await, StatusCode::NOT_FOUND);
        assert_eq!(
            serve_status("401 Unauthorized").await,
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(serve_status("403 Forbidden").await, StatusCode::BAD_GATEWAY);
        assert_eq!(
            serve_status("500 Internal Server Error").await,
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(
            serve_status("429 Too Many Requests").await,
            StatusCode::BAD_GATEWAY
        );
    }

    // A top-level WebDAV path configured without a trailing slash used to make opendal
    // walk the whole share from the parent ("/") and prefix-filter afterwards.
    #[tokio::test]
    async fn webdav_scan_path_does_not_walk_the_whole_share() {
        let (base, hits) = mock_webdav(vec![
            (
                "/",
                propfind_body(&[
                    ("/", true),
                    ("/Movie%20A/", true),
                    ("/Movie%20B/", true),
                ]),
            ),
            (
                "/Movie%20A/",
                propfind_body(&[("/Movie%20A/", true), ("/Movie%20A/a.mkv", false)]),
            ),
            ("/c.mkv", propfind_body(&[("/c.mkv", false)])),
        ])
        .await;
        let op = opendal::Operator::new(
            opendal::services::Webdav::default().endpoint(&base),
        )
        .unwrap()
        .finish();

        let (mut single, mut lister) =
            open_scan_source(&op, "/Movie A", false, None, &mut Vec::new())
                .await
                .unwrap();
        let mut seen = Vec::new();
        while let Some(e) = next_scan_entry(&mut single, &mut lister)
            .await
            .unwrap()
        {
            if e.metadata()
                .mode()
                == EntryMode::FILE
            {
                seen.push(
                    e.path()
                        .to_string(),
                );
            }
        }
        assert_eq!(seen, vec!["Movie A/a.mkv"]);
        assert!(
            hits.lock()
                .unwrap()
                .iter()
                .all(|p| p.starts_with("/Movie%20A")),
            "crawled outside the configured path: {:?}",
            hits.lock()
                .unwrap()
        );

        // A path that is itself a file is indexed as that one file.
        let (mut single, mut lister) =
            open_scan_source(&op, "/c.mkv", false, None, &mut Vec::new())
                .await
                .unwrap();
        let first = next_scan_entry(&mut single, &mut lister)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.path(), "c.mkv");
        assert_eq!(first.name(), "c.mkv");
        assert!(
            next_scan_entry(&mut single, &mut lister)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !hits
                .lock()
                .unwrap()
                .contains(&"/".to_string())
        );
    }

    // Some servers answer a depth-0 PROPFIND on a folder with the props of a file
    // inside it. The folder must still be listed, not taken for that one file.
    #[tokio::test]
    async fn webdav_folder_path_is_listed_when_the_server_stats_it_as_a_file() {
        let (base, _hits) = mock_webdav(vec![
            (
                "/Movie.2024.1080p.x265",
                propfind_body(&[("/Movie.2024.1080p.x265/m.mkv", false)]),
            ),
            (
                "/Movie.2024.1080p.x265/",
                propfind_body(&[
                    ("/Movie.2024.1080p.x265/", true),
                    ("/Movie.2024.1080p.x265/m.mkv", false),
                ]),
            ),
        ])
        .await;
        let op = opendal::Operator::new(
            opendal::services::Webdav::default().endpoint(&base),
        )
        .unwrap()
        .finish();

        let (mut single, mut lister) = open_scan_source(
            &op,
            "/Movie.2024.1080p.x265/",
            false,
            None,
            &mut Vec::new(),
        )
        .await
        .unwrap();
        let mut seen = Vec::new();
        while let Some(e) = next_scan_entry(&mut single, &mut lister)
            .await
            .unwrap()
        {
            if e.metadata()
                .mode()
                == EntryMode::FILE
            {
                seen.push(
                    e.path()
                        .to_string(),
                );
            }
        }
        assert_eq!(seen, vec!["Movie.2024.1080p.x265/m.mkv"]);
    }

    #[test]
    fn only_paths_with_a_media_extension_can_be_single_files() {
        assert!(has_media_extension("/a/Movie (2024).mkv/"));
        assert!(has_media_extension("/b.MP4"));
        assert!(has_media_extension("/c.strm"));
        assert!(!has_media_extension("/Movie.2024.1080p.x265/"));
        assert!(!has_media_extension("/Movie 2009 DTS-HD MA 5.1 x265-E/"));
        assert!(!has_media_extension("/"));
    }

    fn tmdb_test_client(base_url: &str) -> Option<sdks::RestClient<sdks::BearerAuth>> {
        Some(
            sdks::RestClient::new(base_url)
                .unwrap()
                .with_auth(sdks::BearerAuth {
                    token: String::new(),
                }),
        )
    }

    fn mock_tv_series(server: &httpmock::MockServer, tmdb_id: i64, imdb_id: &str) {
        let imdb = imdb_id.to_string();
        server.mock(|when, then| {
            when.path(format!("/tv/{tmdb_id}"));
            then.status(200)
                .json_body(serde_json::json!({
                    "id": tmdb_id,
                    "external_ids": { "imdb_id": imdb }
                }));
        });
    }

    fn register_all_shows(server: &httpmock::MockServer) {
        mock_tv_series(server, 157842, "tt21249100");
        mock_tv_series(server, 30984, "tt0434665");
        mock_tv_series(server, 43270, "tt1890725");
    }

    async fn test_server_with_tmdb(
        tmdb: &httpmock::MockServer,
    ) -> (crate::AppContext, crate::integration_test::TestGuard) {
        let (_, guard) = new_test_server_with_config(Config {
            database_url: Some("sqlite::memory:".into()),
            torrent_http_port: None,
            disable_dht: true,
            tmdb_base_url: tmdb.base_url(),
            // Artwork copies go here, not into the real data directory.
            data_dir: std::env::temp_dir()
                .join(format!("remux-opendal-test-{}", Uuid::new_v4())),
            ..Default::default()
        })
        .await
        .unwrap();
        let ctx = guard
            .0
            .clone();
        (ctx, guard)
    }

    fn noop_progress() -> ProgressReporter {
        ProgressReporter::new(Arc::new(AtomicU64::new(0)))
    }

    async fn make_local_addon(
        ctx: &AppContext,
        dir: &std::path::Path,
        media_kind: &str,
    ) -> (OpendalAddon, Addon) {
        make_local_addon_with(ctx, dir, media_kind, serde_json::json!({})).await
    }

    /// `make_local_addon` with `extra` merged into the addon config.
    async fn make_local_addon_with(
        ctx: &AppContext,
        dir: &std::path::Path,
        media_kind: &str,
        extra: serde_json::Value,
    ) -> (OpendalAddon, Addon) {
        let addon_id = Uuid::new_v4();
        let root = dir
            .to_str()
            .unwrap()
            .to_string();
        let now = Utc::now().naive_utc();

        let mut config = serde_json::json!({
            "media_kind": media_kind,
            "paths": [root],
        });
        if let (Some(cfg), Some(extra)) = (config.as_object_mut(), extra.as_object()) {
            cfg.extend(extra.clone());
        }
        let db_addon = Addon {
            id: addon_id,
            name: "test-local".to_string(),
            preset: AddonPresetRef {
                kind: "opendal-local".to_string(),
                config: config.into(),
            },
            resources: vec![ResourceType::Stream, ResourceType::Catalog],
            types: None,
            enabled: true,
            priority: 0,
            system: false,
            is_default: true,
            http_redirect_stream: false,
            subtitle_extraction: false,
            probe_on_scan: false,
            service_filter: vec![],
            created_at: now,
            updated_at: now,
        };
        db_addon
            .insert(&ctx.db)
            .await
            .unwrap();

        let operator =
            opendal::Operator::new(opendal::services::Fs::default().root(&root))
                .unwrap()
                .finish();
        let addon_kind = OpendalAddon {
            addon_id,
            operator: Arc::new(operator),
            root,
            backend: "local".to_string(),
            media_kind: media_kind
                .parse()
                .unwrap(),
            local_mode: LocalMetadataMode::for_addon(
                true,
                media_kind
                    .parse()
                    .unwrap(),
                db_addon
                    .preset
                    .config
                    .expose(),
            ),
            embedded: embedded_metadata_for(
                LocalMetadataMode::for_addon(
                    true,
                    media_kind
                        .parse()
                        .unwrap(),
                    db_addon
                        .preset
                        .config
                        .expose(),
                ),
                db_addon
                    .preset
                    .config
                    .expose(),
            ),
        };

        (addon_kind, db_addon)
    }

    fn write_files(dir: &std::path::Path, files: &[(&str, &[u8])]) {
        for (rel, content) in files {
            let full = dir.join(rel);
            std::fs::create_dir_all(
                full.parent()
                    .unwrap(),
            )
            .unwrap();
            std::fs::write(&full, content).unwrap();
        }
    }

    /// A rescan that finds the same files reports no change, so the task
    /// running it doesn't make clients refetch; an added or removed file does.
    #[tokio::test]
    async fn rescan_reports_whether_the_index_changed() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir
            .path()
            .join("[imdbid-tt0133093] The Matrix (1999).mkv");
        std::fs::write(&first, b"fake").unwrap();

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "movie").await;
        let scan = || addon.refresh_index(ctx, &db_addon, noop_progress());

        assert_eq!(
            scan()
                .await
                .unwrap(),
            LibraryChange::Changed,
            "first scan"
        );
        assert_eq!(
            scan()
                .await
                .unwrap(),
            LibraryChange::Unchanged,
            "same files"
        );

        std::fs::write(
            dir.path()
                .join("[imdbid-tt0816692] Interstellar (2014).mkv"),
            b"fake",
        )
        .unwrap();
        assert_eq!(
            scan()
                .await
                .unwrap(),
            LibraryChange::Changed,
            "added file"
        );
        assert_eq!(
            scan()
                .await
                .unwrap(),
            LibraryChange::Unchanged,
            "same files"
        );

        std::fs::remove_file(&first).unwrap();
        assert_eq!(
            scan()
                .await
                .unwrap(),
            LibraryChange::Changed,
            "removed file"
        );
        assert_eq!(
            scan()
                .await
                .unwrap(),
            LibraryChange::Unchanged,
            "same files"
        );
    }

    // -----------------------------------------------------------------------
    // E2E: movies — index multiple files with varied naming and verify
    // each is scanned and streams correctly.
    // -----------------------------------------------------------------------

    struct MovieFixture {
        /// Path relative to tempdir root (directories are created automatically).
        rel_path: &'static str,
        expected_imdb: &'static str,
    }

    #[tokio::test]
    async fn opendal_local_movie_index_and_stream() {
        // Each fixture exercises a different naming convention.
        // The [imdbid-...] tag may appear anywhere in the path — file name,
        // parent folder, or grandparent folder.
        let fixtures: &[MovieFixture] = &[
            // IMDB tag embedded in the file name itself
            MovieFixture {
                rel_path: "[imdbid-tt0133093] The Matrix (1999).mkv",
                expected_imdb: "tt0133093",
            },
            // IMDB tag in a parent folder; filename uses dot-separated title + year
            MovieFixture {
                rel_path: "[imdbid-tt0816692] Interstellar (2014)/Interstellar.2014.1080p.BluRay.x264.mkv",
                expected_imdb: "tt0816692",
            },
            // IMDB tag appended at the end of the file name (before extension)
            MovieFixture {
                rel_path: "The.Wolf.of.Wall.Street.2013 [imdbid-tt0993846].mp4",
                expected_imdb: "tt0993846",
            },
            // .avi extension
            MovieFixture {
                rel_path: "[imdbid-tt1375666] Inception (2010)/Inception.2010.BluRay.avi",
                expected_imdb: "tt1375666",
            },
            // .mov extension
            MovieFixture {
                rel_path: "A Beautiful Mind [imdbid-tt0268978].mov",
                expected_imdb: "tt0268978",
            },
            // Deeply nested folder, IMDB in grandparent
            MovieFixture {
                rel_path: "[imdbid-tt0109830] Forrest Gump (1994)/1080p/Forrest.Gump.1994.mkv",
                expected_imdb: "tt0109830",
            },
        ];

        let dir = tempfile::tempdir().unwrap();
        for f in fixtures {
            let full = dir
                .path()
                .join(f.rel_path);
            std::fs::create_dir_all(
                full.parent()
                    .unwrap(),
            )
            .unwrap();
            std::fs::write(&full, b"fake").unwrap();
        }

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "movie").await;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        for f in fixtures {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM opendal_files \
                 WHERE addon_id = ? AND media_kind = 'movie' AND imdb_id = ?",
            )
            .bind(db_addon.id)
            .bind(f.expected_imdb)
            .fetch_one(&ctx.db)
            .await
            .unwrap();
            assert_eq!(
                count, 1,
                "{}: expected 1 row for imdb {}",
                f.rel_path, f.expected_imdb
            );

            let stub = db::Media {
                id: common::get_stable_uuid(format!("movie:{}", f.expected_imdb)),
                kind: db::MediaKind::Movie,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new(
                        f.expected_imdb
                            .to_string(),
                    )
                    .ok(),
                    ..Default::default()
                },
                ..Default::default()
            };
            let streams = addon
                .get_streams(&stub, ctx, None)
                .await
                .unwrap();
            assert!(
                !streams.is_empty(),
                "{}: get_streams returned nothing for imdb {}",
                f.rel_path,
                f.expected_imdb
            );
            for s in &streams {
                assert!(
                    matches!(s.descriptor, StreamDescriptor::Local(_)),
                    "{}: expected Local descriptor",
                    f.rel_path
                );
                // Subtitle ranking compares sidecars against this name.
                assert_eq!(
                    s.filename
                        .as_deref(),
                    std::path::Path::new(f.rel_path)
                        .file_name()
                        .and_then(|n| n.to_str()),
                    "{}: stream should carry the file name",
                    f.rel_path
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // E2E: episodes — index multiple files with varied naming across two
    // series, verify scan results, catalog structure, and full tree from
    // get_children (Series → Seasons → Episodes).
    // -----------------------------------------------------------------------

    struct EpisodeFixture {
        rel_path: &'static str,
        expected_imdb: &'static str,
        expected_season: i64,
        expected_episode: i64,
    }

    #[tokio::test]
    async fn opendal_local_episode_index_has_seasons() {
        let fixtures: &[EpisodeFixture] = &[
            // --- Breaking Bad (tt0903747) ---
            // Standard SxxExx with quality suffix
            EpisodeFixture {
                rel_path: "[imdbid-tt0903747] Breaking Bad/Season 01/Breaking.Bad.S01E01.720p.BluRay.mkv",
                expected_imdb: "tt0903747",
                expected_season: 1,
                expected_episode: 1,
            },
            // Lowercase sXXeXX
            EpisodeFixture {
                rel_path: "[imdbid-tt0903747] Breaking Bad/Season 01/Breaking.Bad.s01e02.mkv",
                expected_imdb: "tt0903747",
                expected_season: 1,
                expected_episode: 2,
            },
            // NxNN alternative format
            EpisodeFixture {
                rel_path: "[imdbid-tt0903747] Breaking Bad/Season 01/Breaking.Bad.1x03.1080p.mkv",
                expected_imdb: "tt0903747",
                expected_season: 1,
                expected_episode: 3,
            },
            // Second season, .avi extension
            EpisodeFixture {
                rel_path: "[imdbid-tt0903747] Breaking Bad/Season 02/Breaking.Bad.S02E01.WEB-DL.mkv",
                expected_imdb: "tt0903747",
                expected_season: 2,
                expected_episode: 1,
            },
            // Underscore separators instead of dots
            EpisodeFixture {
                rel_path: "[imdbid-tt0903747] Breaking Bad/Season 02/Breaking_Bad_S02E02.avi",
                expected_imdb: "tt0903747",
                expected_season: 2,
                expected_episode: 2,
            },
            // --- Game of Thrones (tt0944947) — no Season sub-folders ---
            // Standard SxxExx
            EpisodeFixture {
                rel_path: "[imdbid-tt0944947] Game of Thrones/Game.of.Thrones.S01E01.mkv",
                expected_imdb: "tt0944947",
                expected_season: 1,
                expected_episode: 1,
            },
            // Mixed year + episode code
            EpisodeFixture {
                rel_path: "[imdbid-tt0944947] Game of Thrones/Game.of.Thrones.2011.S01E02.mkv",
                expected_imdb: "tt0944947",
                expected_season: 1,
                expected_episode: 2,
            },
            // [imdb-tt...] tag (no "id" suffix), title with year + episode title suffix
            EpisodeFixture {
                rel_path: "Derry Girls (2018) [imdb-tt7120662]/Season 01 [imdb-tt7120662]/Derry Girls (2018) - S01E01 - Episode 1 [WEBDL-1080p][EAC3 2.0][h265]-MZABI [imdb-tt7120662].mkv",
                expected_imdb: "tt7120662",
                expected_season: 1,
                expected_episode: 1,
            },
            // --- Black Summoner (2022) [tvdbid-416588] ---
            EpisodeFixture {
                rel_path: "[imdbid-tt21249100] Black Summoner (2022)/Season 01/Black.Summoner.S01E01.mkv",
                expected_imdb: "tt21249100",
                expected_season: 1,
                expected_episode: 1,
            },
            EpisodeFixture {
                rel_path: "[imdbid-tt21249100] Black Summoner (2022)/Season 01/Black.Summoner.S01E02.mkv",
                expected_imdb: "tt21249100",
                expected_season: 1,
                expected_episode: 2,
            },
            // --- Bleach (2004) [tvdbid-74796] ---
            EpisodeFixture {
                rel_path: "[imdbid-tt0434665] Bleach (2004)/Season 01/Bleach.S01E01.mkv",
                expected_imdb: "tt0434665",
                expected_season: 1,
                expected_episode: 1,
            },
            EpisodeFixture {
                rel_path: "[imdbid-tt0434665] Bleach (2004)/Season 01/Bleach.S01E02.mkv",
                expected_imdb: "tt0434665",
                expected_season: 1,
                expected_episode: 2,
            },
            EpisodeFixture {
                rel_path: "[imdbid-tt0434665] Bleach (2004)/Season 02/Bleach.S02E01.mkv",
                expected_imdb: "tt0434665",
                expected_season: 2,
                expected_episode: 1,
            },
            // --- Blood-C (2011) [tvdbid-249864] ---
            EpisodeFixture {
                rel_path: "[imdbid-tt1890725] Blood-C (2011)/Season 01/Blood-C.S01E01.mkv",
                expected_imdb: "tt1890725",
                expected_season: 1,
                expected_episode: 1,
            },
            EpisodeFixture {
                rel_path: "[imdbid-tt1890725] Blood-C (2011)/Season 01/Blood-C.S01E02.mkv",
                expected_imdb: "tt1890725",
                expected_season: 1,
                expected_episode: 2,
            },
        ];

        let dir = tempfile::tempdir().unwrap();
        for f in fixtures {
            let full = dir
                .path()
                .join(f.rel_path);
            std::fs::create_dir_all(
                full.parent()
                    .unwrap(),
            )
            .unwrap();
            std::fs::write(&full, b"fake ep").unwrap();
        }

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "episode").await;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        // Every fixture must produce exactly one opendal_files row.
        for f in fixtures {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM opendal_files \
                 WHERE addon_id = ? AND media_kind = 'episode' \
                   AND imdb_id = ? AND season = ? AND episode = ?",
            )
            .bind(db_addon.id)
            .bind(f.expected_imdb)
            .bind(f.expected_season)
            .bind(f.expected_episode)
            .fetch_one(&ctx.db)
            .await
            .unwrap();
            assert_eq!(
                count, 1,
                "{}: expected row with imdb={} s={} e={}",
                f.rel_path, f.expected_imdb, f.expected_season, f.expected_episode
            );
        }

        // Catalog must yield one Series per distinct IMDB.
        let stream = addon
            .catalog_stream(ctx, "files")
            .await
            .unwrap()
            .unwrap();
        let mut series_items: Vec<db::Media> = stream
            .collect()
            .await;
        series_items.sort_by(|a, b| {
            a.external_ids
                .imdb
                .cmp(
                    &b.external_ids
                        .imdb,
                )
        });
        assert_eq!(series_items.len(), 6, "catalog should contain six Series");
        assert!(
            series_items
                .iter()
                .all(|s| s.kind == db::MediaKind::Series)
        );

        // For each series verify full tree via get_children.
        for series in &series_items {
            let imdb = series
                .external_ids
                .imdb
                .as_deref()
                .unwrap();

            let seasons = addon
                .get_children(series, ctx)
                .await
                .unwrap()
                .unwrap_or_else(|| {
                    panic!("{imdb}: get_children(Series) returned None")
                });
            assert!(!seasons.is_empty(), "{imdb}: expected at least one Season");
            assert!(
                seasons
                    .iter()
                    .all(|s| s.kind == db::MediaKind::Season),
                "{imdb}: all children of a Series must be Seasons"
            );
            assert!(
                seasons
                    .iter()
                    .all(|s| s.kind == db::MediaKind::Season),
                "{imdb}: all children of a Series must be Seasons"
            );

            let expected_season_nums: Vec<i64> = {
                let mut v: Vec<i64> = fixtures
                    .iter()
                    .filter(|f| f.expected_imdb == imdb)
                    .map(|f| f.expected_season)
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect();
                v.sort();
                v
            };
            let mut got_season_nums: Vec<i64> = seasons
                .iter()
                .filter_map(|s| s.idx)
                .collect();
            got_season_nums.sort();
            assert_eq!(
                got_season_nums, expected_season_nums,
                "{imdb}: wrong set of season numbers"
            );

            for season in &seasons {
                let season_num = season
                    .idx
                    .unwrap();
                let episodes = addon
                    .get_children(season, ctx)
                    .await
                    .unwrap()
                    .unwrap_or_else(|| {
                        panic!(
                            "{imdb} s{season_num}: get_children(Season) returned None"
                        )
                    });
                assert!(
                    !episodes.is_empty(),
                    "{imdb} s{season_num}: expected episodes"
                );
                assert!(
                    episodes
                        .iter()
                        .all(|e| e.kind == db::MediaKind::Episode),
                    "{imdb} s{season_num}: all children of a Season must be Episodes"
                );
                assert!(
                    episodes
                        .iter()
                        .all(|e| e.kind == db::MediaKind::Episode),
                    "{imdb} s{season_num}: all children of a Season must be Episodes"
                );

                let expected_ep_nums: Vec<i64> = {
                    let mut v: Vec<i64> = fixtures
                        .iter()
                        .filter(|f| {
                            f.expected_imdb == imdb && f.expected_season == season_num
                        })
                        .map(|f| f.expected_episode)
                        .collect();
                    v.sort();
                    v
                };
                let mut got_ep_nums: Vec<i64> = episodes
                    .iter()
                    .filter_map(|e| e.idx)
                    .collect();
                got_ep_nums.sort();
                assert_eq!(
                    got_ep_nums, expected_ep_nums,
                    "{imdb} s{season_num}: wrong set of episode numbers"
                );

                // Every episode must carry a Local stream descriptor.
                for ep in &episodes {
                    let info = ep
                        .stream_info
                        .as_ref()
                        .unwrap_or_else(|| {
                            panic!("{imdb} s{season_num} e{:?}: no stream_info", ep.idx)
                        });
                    assert!(
                        matches!(info.descriptor, StreamDescriptor::Local(_)),
                        "{imdb} s{season_num} e{:?}: expected Local stream",
                        ep.idx
                    );
                }
            }
        }
    }

    // ---------------------------------------------------------------------------
    // Episode stream_supports + get_streams use the grandparent's IMDB (not the episode's own).
    // The existing tree-walk test only exercises get_children; this test covers
    // the separate path used when the server resolves streams for a known media row.
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn opendal_episode_stream_supports_and_get_streams() {
        let fixtures: &[(&str, &str, i64, i64)] = &[
            // (rel_path, series_imdb_for_filename, season, episode)
            (
                "[imdbid-tt0903747] Breaking Bad/Season 01/Breaking.Bad.S01E01.720p.mkv",
                "tt0903747",
                1,
                1,
            ),
            (
                "[imdbid-tt0903747] Breaking Bad/Season 01/Breaking.Bad.S01E02.mkv",
                "tt0903747",
                1,
                2,
            ),
        ];

        let dir = tempfile::tempdir().unwrap();
        for (rel, _, _, _) in fixtures {
            let full = dir
                .path()
                .join(rel);
            std::fs::create_dir_all(
                full.parent()
                    .unwrap(),
            )
            .unwrap();
            std::fs::write(&full, b"fake ep").unwrap();
        }

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "episode").await;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        // Walk Series → Season → Episodes to get real Episode rows with grandparent set.
        let stream = addon
            .catalog_stream(ctx, "files")
            .await
            .unwrap()
            .unwrap();
        let series_items: Vec<db::Media> = stream
            .collect()
            .await;
        assert_eq!(series_items.len(), 1);

        let seasons = addon
            .get_children(&series_items[0], ctx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(seasons.len(), 1);

        let episodes = addon
            .get_children(&seasons[0], ctx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(episodes.len(), 2);

        for ep in &episodes {
            // stream_supports must return true — episodes returned by get_children have
            // grandparent set (via DB lookup), so supports() correctly returns true.
            assert!(
                StreamAddon::supports(&addon, ep),
                "stream_supports must be true for episode with grandparent imdb set (e{:?})",
                ep.idx
            );

            let streams = addon
                .get_streams(ep, ctx, None)
                .await
                .unwrap();
            assert!(
                !streams.is_empty(),
                "get_streams must return at least one stream for e{:?}",
                ep.idx
            );
            for s in &streams {
                assert!(
                    matches!(s.descriptor, StreamDescriptor::Local(_)),
                    "expected Local stream descriptor for e{:?}",
                    ep.idx
                );
            }
        }

        // Negative: an Episode row without a grandparent (no series IMDB accessible)
        // must return false — the opendal_files table stores series IMDB, not episode IMDB.
        let ep_without_grandparent = db::Media {
            kind: db::MediaKind::Episode,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt0903747").ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            !StreamAddon::supports(&addon, &ep_without_grandparent),
            "stream_supports must be false for episode without grandparent"
        );
    }

    // A local "episode" source is a Series library, so catalogs_for_kinds must
    // admit its catalog when Series is requested (as RefreshLibraryTask does), but
    // not for an unrelated kind.
    #[tokio::test]
    async fn episode_catalog_admitted_when_series_requested() {
        let dir = tempfile::tempdir().unwrap();
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (_, db_addon) = make_local_addon(ctx, dir.path(), "episode").await;
        ctx.addons
            .reload(&ctx.db, &ctx.config)
            .await
            .unwrap();

        for (requested, should_admit) in
            [(db::MediaKind::Series, true), (db::MediaKind::Movie, false)]
        {
            let admitted = ctx
                .addons
                .catalogs_for_kinds(ctx, &[requested.clone()])
                .await
                .into_iter()
                .find(|(rt, _)| {
                    rt.row
                        .id
                        == db_addon.id
                })
                .is_some_and(|(_, cats)| !cats.is_empty());
            assert_eq!(
                admitted, should_admit,
                "episode catalog admission for {requested:?} should be {should_admit}"
            );
        }
    }

    // ---------------------------------------------------------------------------
    // Files inside special-feature subdirs (trailers/, extras/, etc.) must be
    // skipped — they are not episodes or movies.
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn opendal_skips_special_feature_subdirs() {
        // A valid episode alongside trailer and extras files for the same show.
        let valid =
            "[imdbid-tt0903747] Breaking Bad/Season 01/Breaking.Bad.S01E01.720p.mkv";
        let skip_cases = &[
            // directory-based skips
            "[imdbid-tt0903747] Breaking Bad/trailers/Final Trailer.mkv",
            "[imdbid-tt0903747] Breaking Bad/Trailers/Final Trailer 2.mkv", // capital T
            "[imdbid-tt0903747] Breaking Bad/extras/Gag Reel.mkv",
            "[imdbid-tt0903747] Breaking Bad/behind the scenes/Making Of.mkv",
            "[imdbid-tt0903747] Breaking Bad/featurettes/Chemistry.mkv",
            "[imdbid-tt0903747] Breaking Bad/interviews/Bryan Cranston.mkv",
            "[imdbid-tt0903747] Breaking Bad/deleted scenes/Cut S01E01.mkv",
            "[imdbid-tt0903747] Breaking Bad/backdrops/Backdrop.mkv",
            "[imdbid-tt0903747] Breaking Bad/clips/Clip.mkv",
            "[imdbid-tt0903747] Breaking Bad/other/Other.mkv",
            // filename exact-stem skips
            "[imdbid-tt0903747] Breaking Bad/Season 01/trailer.mkv",
            "[imdbid-tt0903747] Breaking Bad/Season 01/sample.mkv",
            // filename suffix skips
            "[imdbid-tt0903747] Breaking Bad/Season 01/Breaking.Bad.S01E01-trailer.mkv",
            "[imdbid-tt0903747] Breaking Bad/Season 01/Breaking.Bad.S01E01-sample.mkv",
            "[imdbid-tt0903747] Breaking Bad/Season 01/Breaking.Bad.S01E01-featurette.mkv",
            "[imdbid-tt0903747] Breaking Bad/Season 01/Breaking.Bad.S01E01-deleted.mkv",
        ];

        let dir = tempfile::tempdir().unwrap();
        for rel in std::iter::once(valid).chain(
            skip_cases
                .iter()
                .copied(),
        ) {
            let full = dir
                .path()
                .join(rel);
            std::fs::create_dir_all(
                full.parent()
                    .unwrap(),
            )
            .unwrap();
            std::fs::write(&full, b"fake").unwrap();
        }

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "episode").await;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        // Only the valid episode file must have a row.
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM opendal_files WHERE addon_id = ?")
                .bind(db_addon.id)
                .fetch_one(&ctx.db)
                .await
                .unwrap();
        assert_eq!(
            count, 1,
            "expected exactly 1 row (the valid episode); trailers/extras must be skipped"
        );
    }

    // ---------------------------------------------------------------------------
    // Non-video files (e.g. thumbnails) must be silently skipped — no error,
    // no opendal_files row.
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn opendal_mixed_root_each_kind_indexes_only_its_own_videos() {
        let dir = tempfile::tempdir().unwrap();
        for rel in [
            "[imdbid-tt0094012] Spaceballs (1987)/Spaceballs.1987.1080p.BluRay.mkv",
            "[imdbid-tt0903747] Breaking Bad/Season 01/Breaking.Bad.S01E01.720p.BluRay.mkv",
            "[imdbid-tt0903747] Breaking Bad/Season 01/Breaking.Bad.1x02.720p.BluRay.mkv",
        ] {
            let full = dir
                .path()
                .join(rel);
            std::fs::create_dir_all(
                full.parent()
                    .unwrap(),
            )
            .unwrap();
            std::fs::write(&full, b"fake").unwrap();
        }

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (shows, shows_row) = make_local_addon(ctx, dir.path(), "episode").await;
        shows
            .refresh_index(ctx, &shows_row, noop_progress())
            .await
            .unwrap();
        let (movies, movies_row) = make_local_addon(ctx, dir.path(), "movie").await;
        movies
            .refresh_index(ctx, &movies_row, noop_progress())
            .await
            .unwrap();

        let rows = |id: Uuid| {
            sqlx::query_scalar::<_, String>(
                "SELECT imdb_id FROM opendal_files WHERE addon_id = ? ORDER BY path",
            )
            .bind(id)
            .fetch_all(&ctx.db)
        };
        assert_eq!(
            rows(shows_row.id)
                .await
                .unwrap(),
            vec!["tt0903747", "tt0903747"],
            "the series addon must leave the movie out"
        );
        assert_eq!(
            rows(movies_row.id)
                .await
                .unwrap(),
            vec!["tt0094012"],
            "the movie addon must leave the episodes out"
        );

        // A movie indexed as an episode before this fix must not add a series
        // to the catalog until the next scan of its folder removes it.
        sqlx::query(
            "INSERT INTO opendal_files (id, addon_id, media_kind, path, name, title, imdb_id, scanned_at) \
             VALUES (?, ?, 'episode', 'Old/Old.Movie.2001.mkv', 'Old.Movie.2001.mkv', 'Old Movie', 'tt0000001', '2026-01-01')",
        )
        .bind(Uuid::new_v4())
        .bind(shows_row.id)
        .execute(&ctx.db)
        .await
        .unwrap();
        let series: Vec<db::Media> = shows
            .catalog_stream(ctx, "files")
            .await
            .unwrap()
            .unwrap()
            .collect()
            .await;
        let imdbs: Vec<_> = series
            .iter()
            .filter_map(|s| {
                s.external_ids
                    .imdb
                    .as_deref()
            })
            .collect();
        assert_eq!(imdbs, vec!["tt0903747"]);
    }

    #[tokio::test]
    async fn opendal_local_skips_thumbnail_jpg() {
        let rel_path = "3 Body Problem (2024) [imdb-tt13016388]/3 Body Problem (2024) - S01E01 - Countdown [HDTV-2160p][EAC3 5.1][h265] [imdb-tt13016388]-thumb.jpg";

        let dir = tempfile::tempdir().unwrap();
        let full = dir
            .path()
            .join(rel_path);
        std::fs::create_dir_all(
            full.parent()
                .unwrap(),
        )
        .unwrap();
        std::fs::write(&full, b"fake thumb").unwrap();

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "episode").await;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM opendal_files WHERE addon_id = ?")
                .bind(db_addon.id)
                .fetch_one(&ctx.db)
                .await
                .unwrap();
        assert_eq!(
            count, 0,
            "thumbnail jpg must not produce any opendal_files row"
        );
    }

    // ---------------------------------------------------------------------------
    // Movie filename parsing (title + year via hunch)
    // ---------------------------------------------------------------------------

    struct MovieCase {
        stem: &'static str,
        title: &'static str,
        year: Option<i32>,
    }

    #[test]
    fn movie_filename_parsing() {
        let cases = [
            MovieCase {
                stem: "The.Matrix.1999.1080p.BluRay.x264",
                title: "The Matrix",
                year: Some(1999),
            },
            MovieCase {
                stem: "3.Days.to.Kill.2014.720p.BluRay.x264-YIFY",
                title: "3 Days to Kill",
                year: Some(2014),
            },
            MovieCase {
                stem: "Brave (2006)",
                title: "Brave",
                year: Some(2006),
            },
            MovieCase {
                stem: "The Wolf of Wall Street (2013)",
                title: "The Wolf of Wall Street",
                year: Some(2013),
            },
            MovieCase {
                stem: "curse.of.chucky.2013.stv.unrated.multi.1080p",
                title: "curse of chucky",
                year: Some(2013),
            },
        ];

        for c in &cases {
            let parsed = hunch::hunch(c.stem);
            let title = movie_title_from_stem(
                c.stem,
                parsed.title(),
                parsed
                    .year()
                    .map(|y| y as i64),
            );
            assert_eq!(title, c.title, "title mismatch for {:?}", c.stem);
            assert_eq!(parsed.year(), c.year, "year mismatch for {:?}", c.stem);
        }
    }

    #[test]
    fn trash_guides_movie_path_preserves_part_title() {
        let path = "/media/movies/Dune Part Two (2024)/Dune Part Two (2024).mkv";
        let stem = std::path::Path::new(path)
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap();
        let parsed = hunch::hunch(stem);

        assert_eq!(
            movie_title_from_stem(
                stem,
                parsed.title(),
                parsed
                    .year()
                    .map(|y| y as i64),
            ),
            "Dune Part Two"
        );
        assert_eq!(parsed.year(), Some(2024));
        assert_eq!(parsed.part(), Some(2));
    }

    // ---------------------------------------------------------------------------
    // Episode filename parsing (title + season + episode via hunch)
    // ---------------------------------------------------------------------------

    struct EpisodeCase {
        stem: &'static str,
        title: &'static str,
        season: Option<i32>,
        episode: Option<i32>,
    }

    #[test]
    fn episode_filename_parsing() {
        let cases = [
            EpisodeCase {
                stem: "Breaking.Bad.S01E05.720p.BluRay",
                title: "Breaking Bad",
                season: Some(1),
                episode: Some(5),
            },
            EpisodeCase {
                stem: "The.Walking.Dead.4x01.720p",
                title: "The Walking Dead",
                season: Some(4),
                episode: Some(1),
            },
            EpisodeCase {
                stem: "anything_s01e02",
                title: "anything",
                season: Some(1),
                episode: Some(2),
            },
            EpisodeCase {
                stem: "Foo.2019.S04E03",
                title: "Foo",
                season: Some(4),
                episode: Some(3),
            },
            // Space-dash-space separators; episode title whose first token looks like a
            // timecode — reported as not producing streams.
            EpisodeCase {
                stem: "Chernobyl - S01E01 - 1 23 45",
                title: "Chernobyl",
                season: Some(1),
                episode: Some(1),
            },
            EpisodeCase {
                stem: "Chernobyl - S01E02 - Please Remain Calm",
                title: "Chernobyl",
                season: Some(1),
                episode: Some(2),
            },
        ];

        for c in &cases {
            let parsed = hunch::hunch(c.stem);
            assert_eq!(
                parsed
                    .title()
                    .unwrap_or(""),
                c.title,
                "title mismatch for {:?}",
                c.stem
            );
            assert_eq!(
                parsed.season(),
                c.season,
                "season mismatch for {:?}",
                c.stem
            );
            assert_eq!(
                parsed.episode(),
                c.episode,
                "episode mismatch for {:?}",
                c.stem
            );
        }
    }

    // ---------------------------------------------------------------------------
    // Track leading-number stripping (track_num_re)
    // ---------------------------------------------------------------------------

    struct TrackCase {
        stem: &'static str,
        track_number: Option<i64>,
        remainder: &'static str,
    }

    #[test]
    fn track_number_stripping() {
        let re = Regex::new(r"^(\d{1,3})[.\s\-_\[\]]+").unwrap();

        let cases = [
            TrackCase {
                stem: "01. Artist - Song",
                track_number: Some(1),
                remainder: "Artist - Song",
            },
            TrackCase {
                stem: "03 - Another Song",
                track_number: Some(3),
                remainder: "Another Song",
            },
            TrackCase {
                stem: "123_Track Name",
                track_number: Some(123),
                remainder: "Track Name",
            },
            TrackCase {
                stem: "Song Without Number",
                track_number: None,
                remainder: "Song Without Number",
            },
        ];

        for c in &cases {
            let track_number = re
                .captures(c.stem)
                .and_then(|cap| cap.get(1))
                .and_then(|m| {
                    m.as_str()
                        .parse::<i64>()
                        .ok()
                });

            let remainder = if track_number.is_some() {
                re.replace(c.stem, "")
                    .into_owned()
            } else {
                c.stem
                    .to_string()
            };

            assert_eq!(
                track_number, c.track_number,
                "track_number mismatch for {:?}",
                c.stem
            );
            assert_eq!(
                remainder.trim(),
                c.remainder,
                "remainder mismatch for {:?}",
                c.stem
            );
        }
    }

    // -----------------------------------------------------------------------
    // Subtitle stem splitter unit tests
    // -----------------------------------------------------------------------

    #[test]
    fn opendal_subtitle_suffix_parser() {
        struct Case {
            stem: &'static str,
            base: &'static str,
            lang: Option<&'static str>,
            is_forced: bool,
            is_hi: bool,
        }

        let cases = &[
            Case {
                stem: "The.Matrix.1999.en",
                base: "The.Matrix.1999",
                lang: Some("en"),
                is_forced: false,
                is_hi: false,
            },
            Case {
                stem: "The.Matrix.1999.fr.forced",
                base: "The.Matrix.1999",
                lang: Some("fr"),
                is_forced: true,
                is_hi: false,
            },
            Case {
                stem: "The.Matrix.1999.de.hi",
                base: "The.Matrix.1999",
                lang: Some("de"),
                is_forced: false,
                is_hi: true,
            },
            Case {
                stem: "The.Matrix.1999",
                base: "The.Matrix.1999",
                lang: None,
                is_forced: false,
                is_hi: false,
            },
            Case {
                stem: "The.Matrix.1999.en.forced.hi",
                base: "The.Matrix.1999",
                lang: Some("en"),
                is_forced: true,
                is_hi: true,
            },
            Case {
                stem: "Breaking.Bad.S01E01.en.forced",
                base: "Breaking.Bad.S01E01",
                lang: Some("en"),
                is_forced: true,
                is_hi: false,
            },
            Case {
                stem: "Movie.sdh",
                base: "Movie",
                lang: None,
                is_forced: false,
                is_hi: true,
            },
        ];

        for c in cases {
            let (base, lang, is_forced, is_hi) = split_subtitle_stem(c.stem);
            assert_eq!(base, c.base, "base mismatch for {:?}", c.stem);
            assert_eq!(lang.as_deref(), c.lang, "lang mismatch for {:?}", c.stem);
            assert_eq!(
                is_forced, c.is_forced,
                "is_forced mismatch for {:?}",
                c.stem
            );
            assert_eq!(is_hi, c.is_hi, "is_hi mismatch for {:?}", c.stem);
        }
    }

    // -----------------------------------------------------------------------
    // E2E: subtitle scan + subtitle_fetch
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn opendal_subtitle_scan_and_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let base = "[imdbid-tt0133093] The Matrix (1999)";
        // Subtitle files only — no video required.
        std::fs::write(
            dir.path()
                .join(format!("{base}.en.srt")),
            b"subtitle",
        )
        .unwrap();
        std::fs::write(
            dir.path()
                .join(format!("{base}.fr.forced.vtt")),
            b"subtitle",
        )
        .unwrap();
        std::fs::write(
            dir.path()
                .join(format!("{base}.de.hi.ass")),
            b"subtitle",
        )
        .unwrap();

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "movie").await;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        // Three subtitle rows should be indexed with the correct IMDB id.
        let sub_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM opendal_files \
             WHERE addon_id = ? AND media_kind = 'subtitle' AND imdb_id = 'tt0133093'",
        )
        .bind(db_addon.id)
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert_eq!(sub_count, 3, "expected 3 subtitle rows");

        // subtitle_fetch returns SubtitleInfo with Local descriptors for a local
        // backend: the operator is rooted at the library folder, so an Opendal
        // descriptor would resolve the absolute path under it a second time.
        let movie_media = db::Media {
            id: crate::common::get_stable_uuid("movie:tt0133093".to_string()),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt0133093".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        let infos = addon
            .subtitle_fetch(&movie_media, &SubtitleQuery::default(), &ctx.db)
            .await
            .unwrap();
        assert_eq!(infos.len(), 3, "subtitle_fetch should return 3 subtitles");

        for info in &infos {
            let Some(StreamDescriptor::Local(path)) = &info.url else {
                panic!("expected Local descriptor, got {:?}", info.url);
            };
            assert!(path.is_file(), "{path:?} should be a servable file");
        }

        let en = infos
            .iter()
            .find(|s| {
                s.lang
                    .as_deref()
                    == Some("en")
            })
            .expect("English subtitle not found");
        assert!(!en.is_forced);
        assert!(!en.is_hi);

        let fr = infos
            .iter()
            .find(|s| {
                s.lang
                    .as_deref()
                    == Some("fr")
            })
            .expect("French subtitle not found");
        assert!(fr.is_forced);
        assert!(!fr.is_hi);

        let de = infos
            .iter()
            .find(|s| {
                s.lang
                    .as_deref()
                    == Some("de")
            })
            .expect("German subtitle not found");
        assert!(!de.is_forced);
        assert!(de.is_hi);
    }

    // E2E: a subtitle takes the ids of the video beside it
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn opendal_subtitle_is_linked_to_its_video() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir
            .path()
            .to_str()
            .unwrap()
            .to_string();
        // Neither name carries an id, and a .strm keeps its target URL as path:
        // the only thing tying the subtitle to the film is the folder and name.
        let strm_url = "https://example.invalid/stream/obscure.mkv";
        for (folder, video, body) in [
            ("Obscure Film", "Obscure Film.mkv", "x"),
            ("Strm Film", "Strm Film.strm", strm_url),
            ("Saga", "Saw.mkv", "x"),
            ("Saga", "Saw.II.mkv", "y"),
        ] {
            let film = dir
                .path()
                .join(folder);
            std::fs::create_dir_all(&film).unwrap();
            std::fs::write(film.join(video), body).unwrap();
            let stem = video
                .rsplit_once('.')
                .unwrap()
                .0;
            std::fs::write(film.join(format!("{stem}.srt")), b"subtitle").unwrap();
        }
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "movie").await;

        // The films were identified by an earlier scan.
        for (video_path, name, imdb) in [
            (
                format!("{root}/Obscure Film/Obscure Film.mkv"),
                "Obscure Film.mkv",
                "tt0000001",
            ),
            (strm_url.to_string(), "Strm Film.strm", "tt0000002"),
            (format!("{root}/Saga/Saw.mkv"), "Saw.mkv", "tt0000003"),
            (format!("{root}/Saga/Saw.II.mkv"), "Saw.II.mkv", "tt0000004"),
        ] {
            sqlx::query(
                "INSERT INTO opendal_files (id, addon_id, media_kind, path, name, imdb_id, scanned_at) \
                 VALUES (?, ?, 'movie', ?, ?, ?, '2026-01-01 00:00:00')",
            )
            .bind(Uuid::new_v4())
            .bind(db_addon.id)
            .bind(&video_path)
            .bind(name)
            .bind(imdb)
            .execute(&ctx.db)
            .await
            .unwrap();
        }

        // A subtitle indexed earlier under the wrong id is relinked.
        let stale = format!("{root}/Obscure Film/Obscure Film.srt");
        sqlx::query(
            "INSERT INTO opendal_files (id, addon_id, media_kind, path, name, imdb_id, scanned_at) \
             VALUES (?, ?, 'subtitle', ?, 'Obscure Film.srt', 'tt9999999', '2026-01-01 00:00:00')",
        )
        .bind(crate::common::get_stable_uuid(format!(
            "{}:{}",
            db_addon.id, stale
        )))
        .bind(db_addon.id)
        .bind(&stale)
        .execute(&ctx.db)
        .await
        .unwrap();

        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT name, imdb_id FROM opendal_files \
             WHERE addon_id = ? AND media_kind = 'subtitle' ORDER BY path",
        )
        .bind(db_addon.id)
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                ("Obscure Film.srt".to_string(), "tt0000001".to_string()),
                ("Saw.II.srt".to_string(), "tt0000004".to_string()),
                ("Saw.srt".to_string(), "tt0000003".to_string()),
                ("Strm Film.srt".to_string(), "tt0000002".to_string()),
            ],
            "each subtitle takes the id of the video beside it, `Saw.II` not `Saw`'s"
        );
    }

    // -----------------------------------------------------------------------
    // -----------------------------------------------------------------------
    // E2E: subtitle without an IMDB id is not indexed
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn opendal_subtitle_no_orphan() {
        let dir = tempfile::tempdir().unwrap();
        // No [imdbid-...] tag and no TMDB client → cannot resolve IMDB → skipped.
        std::fs::write(
            dir.path()
                .join("unresolvable.en.srt"),
            b"subtitle",
        )
        .unwrap();
        // This one has an IMDB tag and must be indexed.
        std::fs::write(
            dir.path()
                .join("[imdbid-tt0133093] The Matrix (1999).en.srt"),
            b"subtitle",
        )
        .unwrap();

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "movie").await;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let sub_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM opendal_files WHERE addon_id = ? AND media_kind = 'subtitle'",
        )
        .bind(db_addon.id)
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert_eq!(
            sub_count, 1,
            "only the subtitle with an IMDB tag should be indexed"
        );
    }

    // -----------------------------------------------------------------------
    // E2E: stale subtitle rows are pruned on re-index
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn opendal_subtitle_stale_prune() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir
            .path()
            .join("[imdbid-tt0133093] The Matrix (1999).en.srt");
        std::fs::write(&sub, b"subtitle").unwrap();

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "movie").await;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let sub_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM opendal_files WHERE addon_id = ? AND media_kind = 'subtitle'",
        )
        .bind(db_addon.id)
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert_eq!(sub_count, 1, "subtitle should be indexed after first scan");

        // Delete the subtitle file and re-index.
        std::fs::remove_file(&sub).unwrap();
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let sub_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM opendal_files WHERE addon_id = ? AND media_kind = 'subtitle'",
        )
        .bind(db_addon.id)
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert_eq!(sub_count, 0, "stale subtitle row should be pruned");
    }

    // -----------------------------------------------------------------------
    // resolve_imdb: title-search fallback (live TMDB) — the path taken when a
    // file has no external-id tag at all and title+year are parsed from the name.
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn resolve_imdb_by_title_black_summoner() {
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.path("/search/tv")
                .query_param("query", "Black Summoner");
            then.status(200)
                .json_body(serde_json::json!({
                    "results": [{"id": 157842, "name": "Black Summoner"}]
                }));
        });
        mock_tv_series(&server, 157842, "tt21249100");

        let result: Option<String> = MediaResolveService::resolve_imdb_from_search(
            &tmdb_test_client(&server.base_url()).unwrap(),
            "Black Summoner",
            Some(2022),
            true,
        )
        .await
        .map(Into::into);
        assert_eq!(
            result.as_deref(),
            Some("tt21249100"),
            "Black Summoner title search"
        );
    }

    #[tokio::test]
    async fn resolve_imdb_by_title_bleach() {
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.path("/search/tv")
                .query_param("query", "Bleach");
            then.status(200)
                .json_body(serde_json::json!({
                    "results": [{"id": 30984, "name": "Bleach"}]
                }));
        });
        mock_tv_series(&server, 30984, "tt0434665");

        let result: Option<String> = MediaResolveService::resolve_imdb_from_search(
            &tmdb_test_client(&server.base_url()).unwrap(),
            "Bleach",
            Some(2004),
            true,
        )
        .await
        .map(Into::into);
        assert_eq!(result.as_deref(), Some("tt0434665"), "Bleach title search");
    }

    #[tokio::test]
    async fn resolve_imdb_by_title_blood_c() {
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.path("/search/tv")
                .query_param("query", "Blood-C");
            then.status(200)
                .json_body(serde_json::json!({
                    "results": [{"id": 43270, "name": "Blood-C"}]
                }));
        });
        mock_tv_series(&server, 43270, "tt1890725");

        let result: Option<String> = MediaResolveService::resolve_imdb_from_search(
            &tmdb_test_client(&server.base_url()).unwrap(),
            "Blood-C",
            Some(2011),
            true,
        )
        .await
        .map(Into::into);
        assert_eq!(result.as_deref(), Some("tt1890725"), "Blood-C title search");
    }

    // -----------------------------------------------------------------------
    // E2E: tvdbid-tagged episodes — scanner resolves tvdbid → imdbid via live
    // TMDB and stores the resolved imdb_id in opendal_files.
    // -----------------------------------------------------------------------

    struct ResolveFixture {
        rel_path: &'static str,
        expected_imdb: &'static str,
        expected_season: i64,
        expected_episode: i64,
    }

    #[tokio::test]
    async fn opendal_local_episode_tvdb_resolve() {
        let fixtures: &[ResolveFixture] = &[
            // --- Black Summoner (2022) [tvdbid-416588] → tt21249100 ---
            ResolveFixture {
                rel_path: "Black Summoner (2022) [tvdbid-416588]/Season 01/Black.Summoner.S01E01.mkv",
                expected_imdb: "tt21249100",
                expected_season: 1,
                expected_episode: 1,
            },
            ResolveFixture {
                rel_path: "Black Summoner (2022) [tvdbid-416588]/Season 01/Black.Summoner.S01E02.mkv",
                expected_imdb: "tt21249100",
                expected_season: 1,
                expected_episode: 2,
            },
            // --- Bleach (2004) [tvdbid-74796] → tt0434665 ---
            ResolveFixture {
                rel_path: "Bleach (2004) [tvdbid-74796]/Season 01/Bleach.S01E01.mkv",
                expected_imdb: "tt0434665",
                expected_season: 1,
                expected_episode: 1,
            },
            ResolveFixture {
                rel_path: "Bleach (2004) [tvdbid-74796]/Season 01/Bleach.S01E02.mkv",
                expected_imdb: "tt0434665",
                expected_season: 1,
                expected_episode: 2,
            },
            ResolveFixture {
                rel_path: "Bleach (2004) [tvdbid-74796]/Season 02/Bleach.S02E01.mkv",
                expected_imdb: "tt0434665",
                expected_season: 2,
                expected_episode: 1,
            },
            // --- Blood-C (2011) [tvdbid-249864] → tt1890725 ---
            ResolveFixture {
                rel_path: "Blood-C (2011) [tvdbid-249864]/Season 01/Blood-C.S01E01.mkv",
                expected_imdb: "tt1890725",
                expected_season: 1,
                expected_episode: 1,
            },
            ResolveFixture {
                rel_path: "Blood-C (2011) [tvdbid-249864]/Season 01/Blood-C.S01E02.mkv",
                expected_imdb: "tt1890725",
                expected_season: 1,
                expected_episode: 2,
            },
        ];

        let dir = tempfile::tempdir().unwrap();
        for f in fixtures {
            let full = dir
                .path()
                .join(f.rel_path);
            std::fs::create_dir_all(
                full.parent()
                    .unwrap(),
            )
            .unwrap();
            std::fs::write(&full, b"fake ep").unwrap();
        }

        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/find/416588")
                .query_param("external_source", "tvdb_id");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [{"id": 157842, "name": "Black Summoner"}],
                    "movie_results": []
                }));
        });
        tmdb.mock(|when, then| {
            when.path("/find/74796")
                .query_param("external_source", "tvdb_id");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [{"id": 30984, "name": "Bleach"}],
                    "movie_results": []
                }));
        });
        tmdb.mock(|when, then| {
            when.path("/find/249864")
                .query_param("external_source", "tvdb_id");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [{"id": 43270, "name": "Blood-C"}],
                    "movie_results": []
                }));
        });
        register_all_shows(&tmdb);

        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;

        let (addon, db_addon) = make_local_addon(&ctx, dir.path(), "episode").await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        for f in fixtures {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM opendal_files \
                 WHERE addon_id = ? AND media_kind = 'episode' \
                   AND imdb_id = ? AND season = ? AND episode = ?",
            )
            .bind(db_addon.id)
            .bind(f.expected_imdb)
            .bind(f.expected_season)
            .bind(f.expected_episode)
            .fetch_one(&ctx.db)
            .await
            .unwrap();
            assert_eq!(
                count, 1,
                "{}: expected imdb={} s={} e={} after tvdbid→imdb resolution",
                f.rel_path, f.expected_imdb, f.expected_season, f.expected_episode
            );
        }
    }

    #[tokio::test]
    async fn plex_brace_ids_in_paths_resolve() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Bleach {tvdb-74796}/Season 01/Bleach - S01E01.mkv", b"fake"),
                (
                    "Bleach {tvdb-74796}/Season 01/S01E02 - The Shinigami.mkv",
                    b"fake",
                ),
            ],
        );
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/find/74796")
                .query_param("external_source", "tvdb_id");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [{"id": 30984, "name": "Bleach"}],
                    "movie_results": []
                }));
        });
        register_all_shows(&tmdb);
        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;
        let (addon, db_addon) = make_local_addon(&ctx, dir.path(), "episode").await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let rows: Vec<(Option<String>, Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT imdb_id, title, episode FROM opendal_files \
             WHERE addon_id = ? ORDER BY episode",
        )
        .bind(db_addon.id)
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (Some("tt0434665".into()), Some("Bleach".into()), Some(1)),
                (Some("tt0434665".into()), Some("Bleach".into()), Some(2)),
            ],
            "the id tag is neither missed nor kept in the series title"
        );
    }

    // A show's tmdb id sits on every file in its folder. Under a movie addon it
    // goes to the movie endpoint and 404s; that miss must be asked once per
    // scan, not once per file.
    #[tokio::test]
    async fn opendal_movie_scan_asks_a_missing_tmdb_id_once() {
        let dir = tempfile::tempdir().unwrap();
        for quality in ["720p", "1080p", "2160p"] {
            let full = dir
                .path()
                .join(format!(
                    "Some Movie (2005) [tmdbid-2710]/Some.Movie.2005.{quality}.mkv"
                ));
            std::fs::create_dir_all(
                full.parent()
                    .unwrap(),
            )
            .unwrap();
            std::fs::write(&full, b"fake").unwrap();
        }

        let tmdb = httpmock::MockServer::start();
        let movie = tmdb.mock(|when, then| {
            when.path("/movie/2710");
            then.status(404);
        });

        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;
        let (addon, db_addon) = make_local_addon(&ctx, dir.path(), "movie").await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        assert_eq!(movie.hits(), 1);
    }

    // -----------------------------------------------------------------------
    // E2E: tmdbid-tagged episodes — scanner resolves tmdbid → imdbid via
    // SeriesEndpoint and stores the result.
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn opendal_local_episode_tmdbid_resolve() {
        let fixtures: &[ResolveFixture] = &[
            // --- Black Summoner (2022) [tmdbid-157842] → tt21249100 ---
            ResolveFixture {
                rel_path: "Black Summoner (2022) [tmdbid-157842]/Season 01/Black.Summoner.S01E01.mkv",
                expected_imdb: "tt21249100",
                expected_season: 1,
                expected_episode: 1,
            },
            ResolveFixture {
                rel_path: "Black Summoner (2022) [tmdbid-157842]/Season 01/Black.Summoner.S01E02.mkv",
                expected_imdb: "tt21249100",
                expected_season: 1,
                expected_episode: 2,
            },
            // --- Bleach (2004) [tmdbid-30984] → tt0434665 ---
            ResolveFixture {
                rel_path: "Bleach (2004) [tmdbid-30984]/Season 01/Bleach.S01E01.mkv",
                expected_imdb: "tt0434665",
                expected_season: 1,
                expected_episode: 1,
            },
            ResolveFixture {
                rel_path: "Bleach (2004) [tmdbid-30984]/Season 02/Bleach.S02E01.mkv",
                expected_imdb: "tt0434665",
                expected_season: 2,
                expected_episode: 1,
            },
            // --- Blood-C (2011) [tmdbid-43270] → tt1890725 ---
            ResolveFixture {
                rel_path: "Blood-C (2011) [tmdbid-43270]/Season 01/Blood-C.S01E01.mkv",
                expected_imdb: "tt1890725",
                expected_season: 1,
                expected_episode: 1,
            },
            ResolveFixture {
                rel_path: "Blood-C (2011) [tmdbid-43270]/Season 01/Blood-C.S01E02.mkv",
                expected_imdb: "tt1890725",
                expected_season: 1,
                expected_episode: 2,
            },
        ];

        let dir = tempfile::tempdir().unwrap();
        for f in fixtures {
            let full = dir
                .path()
                .join(f.rel_path);
            std::fs::create_dir_all(
                full.parent()
                    .unwrap(),
            )
            .unwrap();
            std::fs::write(&full, b"fake ep").unwrap();
        }

        let tmdb = httpmock::MockServer::start();
        register_all_shows(&tmdb);

        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;

        let (addon, db_addon) = make_local_addon(&ctx, dir.path(), "episode").await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        for f in fixtures {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM opendal_files \
                 WHERE addon_id = ? AND media_kind = 'episode' \
                   AND imdb_id = ? AND season = ? AND episode = ?",
            )
            .bind(db_addon.id)
            .bind(f.expected_imdb)
            .bind(f.expected_season)
            .bind(f.expected_episode)
            .fetch_one(&ctx.db)
            .await
            .unwrap();
            assert_eq!(
                count, 1,
                "{}: expected imdb={} s={} e={} after tmdbid→imdb resolution",
                f.rel_path, f.expected_imdb, f.expected_season, f.expected_episode
            );
        }
    }

    // -----------------------------------------------------------------------
    // E2E: no-label episodes — no external ID tag anywhere in the path; scanner
    // falls back to title+year search (resolve_imdb) to find the imdbid.
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn opendal_local_episode_no_label_resolve() {
        let fixtures: &[ResolveFixture] = &[
            // --- Black Summoner — parsed title: "Black Summoner" → tt21249100 ---
            ResolveFixture {
                rel_path: "Black Summoner/Season 01/Black.Summoner.S01E01.mkv",
                expected_imdb: "tt21249100",
                expected_season: 1,
                expected_episode: 1,
            },
            ResolveFixture {
                rel_path: "Black Summoner/Season 01/Black.Summoner.S01E02.mkv",
                expected_imdb: "tt21249100",
                expected_season: 1,
                expected_episode: 2,
            },
            // --- Bleach — parsed title: "Bleach" → tt0434665 ---
            ResolveFixture {
                rel_path: "Bleach/Season 01/Bleach.S01E01.mkv",
                expected_imdb: "tt0434665",
                expected_season: 1,
                expected_episode: 1,
            },
            ResolveFixture {
                rel_path: "Bleach/Season 02/Bleach.S02E01.mkv",
                expected_imdb: "tt0434665",
                expected_season: 2,
                expected_episode: 1,
            },
            // --- Blood-C — parsed title: "Blood-C" → tt1890725 ---
            ResolveFixture {
                rel_path: "Blood-C/Season 01/Blood-C.S01E01.mkv",
                expected_imdb: "tt1890725",
                expected_season: 1,
                expected_episode: 1,
            },
            ResolveFixture {
                rel_path: "Blood-C/Season 01/Blood-C.S01E02.mkv",
                expected_imdb: "tt1890725",
                expected_season: 1,
                expected_episode: 2,
            },
        ];

        let dir = tempfile::tempdir().unwrap();
        for f in fixtures {
            let full = dir
                .path()
                .join(f.rel_path);
            std::fs::create_dir_all(
                full.parent()
                    .unwrap(),
            )
            .unwrap();
            std::fs::write(&full, b"fake ep").unwrap();
        }

        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/search/tv")
                .query_param("query", "Black Summoner");
            then.status(200)
                .json_body(serde_json::json!({
                    "results": [{"id": 157842, "name": "Black Summoner"}]
                }));
        });
        tmdb.mock(|when, then| {
            when.path("/search/tv")
                .query_param("query", "Bleach");
            then.status(200)
                .json_body(serde_json::json!({
                    "results": [{"id": 30984, "name": "Bleach"}]
                }));
        });
        tmdb.mock(|when, then| {
            when.path("/search/tv")
                .query_param("query", "Blood-C");
            then.status(200)
                .json_body(serde_json::json!({
                    "results": [{"id": 43270, "name": "Blood-C"}]
                }));
        });
        register_all_shows(&tmdb);

        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;

        let (addon, db_addon) = make_local_addon(&ctx, dir.path(), "episode").await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        for f in fixtures {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM opendal_files \
                 WHERE addon_id = ? AND media_kind = 'episode' \
                   AND imdb_id = ? AND season = ? AND episode = ?",
            )
            .bind(db_addon.id)
            .bind(f.expected_imdb)
            .bind(f.expected_season)
            .bind(f.expected_episode)
            .fetch_one(&ctx.db)
            .await
            .unwrap();
            assert_eq!(
                count, 1,
                "{}: expected imdb={} s={} e={} after title-search resolution",
                f.rel_path, f.expected_imdb, f.expected_season, f.expected_episode
            );
        }
    }

    // -----------------------------------------------------------------------
    // E2E: track indexing — track_number extraction, catalog, and get_streams.
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn opendal_local_track_index_and_stream() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("01 - First Song.mp3", b"audio"),
                ("02. Second Song.flac", b"audio"),
                ("Track Without Number.ogg", b"audio"),
            ],
        );

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "track").await;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        // Verify track_number and title are stored correctly.
        let rows: Vec<(Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT title, track_number FROM opendal_files \
             WHERE addon_id = ? AND media_kind = 'track' ORDER BY COALESCE(track_number, 999)",
        )
        .bind(db_addon.id)
        .fetch_all(&ctx.db)
        .await
        .unwrap();

        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], (Some("First Song".to_string()), Some(1)));
        assert_eq!(rows[1], (Some("Second Song".to_string()), Some(2)));
        assert_eq!(
            rows[2].1, None,
            "unnumbered track must have track_number=NULL"
        );

        // catalog_stream must return one Track per file.
        let catalog: Vec<db::Media> = addon
            .catalog_stream(ctx, "files")
            .await
            .unwrap()
            .unwrap()
            .collect()
            .await;
        assert_eq!(catalog.len(), 3);
        assert!(
            catalog
                .iter()
                .all(|m| m.kind == db::MediaKind::Track)
        );

        // get_streams must return a Local stream for each track (matched by title).
        for item in &catalog {
            let streams = addon
                .get_streams(item, ctx, None)
                .await
                .unwrap();
            assert!(
                !streams.is_empty(),
                "get_streams empty for track {:?}",
                item.title
            );
            assert!(
                streams
                    .iter()
                    .all(|s| matches!(s.descriptor, StreamDescriptor::Local(_))),
                "expected Local descriptor for track {:?}",
                item.title
            );
        }
    }

    // -----------------------------------------------------------------------
    // E2E: .strm files — the URL inside the file is stored as path, not the
    // filesystem path of the .strm file itself.
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn opendal_strm_stores_url_as_path() {
        let url = "https://example.com/videos/matrix.mkv";
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[("[imdbid-tt0133093] The Matrix (1999).strm", url.as_bytes())],
        );

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "movie").await;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let stored_path: String = sqlx::query_scalar(
            "SELECT path FROM opendal_files WHERE addon_id = ? AND imdb_id = 'tt0133093'",
        )
        .bind(db_addon.id)
        .fetch_one(&ctx.db)
        .await
        .unwrap();

        assert_eq!(
            stored_path, url,
            ".strm path must be the URL from file contents"
        );

        // get_streams must also return the URL as the stream path.
        let stub = db::Media {
            id: common::get_stable_uuid("movie:tt0133093".to_string()),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt0133093".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        let streams = addon
            .get_streams(&stub, ctx, None)
            .await
            .unwrap();
        assert_eq!(streams.len(), 1);
        // ...and it is played as that URL, not opened as a file on the backend.
        let played = match &streams[0].descriptor {
            StreamDescriptor::Http { url, .. } => url.clone(),
            other => panic!("expected Http descriptor, got {other:?}"),
        };
        assert_eq!(played, url, "stream must play the URL from the .strm file");
    }

    // -----------------------------------------------------------------------
    // Regression: two `.strm` files that resolve to the same URL must not
    // abort the whole scan with a UNIQUE(addon_id, path) error.
    //
    // `id` is derived from the .strm file's own filesystem path, while the
    // stored `path` is the URL read from inside the file — two different
    // files can therefore produce different ids but an identical path. That
    // used to hit a plain INSERT (ON CONFLICT(id) doesn't fire, since the
    // ids differ) which violated the UNIQUE(addon_id, path) index and
    // propagated an error out of the whole scan via `?`, which in turn meant
    // `prune_stale_paths` never ran — a single collision permanently wedged
    // every future scan of the addon on the same row.
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn opendal_strm_url_collision_does_not_abort_scan() {
        let url = "https://example.com/videos/shared.mkv";
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("[imdbid-tt0133093] The Matrix (1999).strm", url.as_bytes()),
                ("[imdbid-tt0106977] Heat (1995).strm", url.as_bytes()),
            ],
        );

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "movie").await;

        // Must complete without error even though the two files collide on path.
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        // The UNIQUE(addon_id, path) index means only one of the two rows can
        // hold that path — the other is skipped, not silently duplicated.
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM opendal_files WHERE addon_id = ?")
                .bind(db_addon.id)
                .fetch_one(&ctx.db)
                .await
                .unwrap();
        assert_eq!(
            count, 1,
            "exactly one of the two colliding .strm files should be indexed"
        );

        // Running it again must still succeed (no permanent deadlock).
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();
    }

    // -----------------------------------------------------------------------
    // Regression: a stale row from a file that has since been renamed (e.g.
    // VOD2MLIB regenerating a `.strm` under a new filename for the same
    // proxy URL) must eventually be cleared and the current file indexed —
    // not just "scan doesn't crash", but genuine recovery.
    //
    // A single rescan right after the rename still collides (the stale row
    // hasn't been pruned yet), so the new file's insert is skipped that
    // pass; the collision-skip fix lets the scan reach `prune_stale_paths`
    // regardless, which removes the stale row since its id is no longer
    // seen. The following rescan then has a clear path and indexes the
    // current file, preserving its IMDb id throughout.
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn opendal_strm_rename_recovers_from_stale_row_collision() {
        let url = "https://example.com/videos/shared.mkv";
        let dir = tempfile::tempdir().unwrap();
        let old_name = "[imdbid-tt0133093] The Matrix (1999).strm";
        write_files(dir.path(), &[(old_name, url.as_bytes())]);

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "movie").await;

        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let stale_id: Uuid = sqlx::query_scalar(
            "SELECT id FROM opendal_files WHERE addon_id = ? AND path = ?",
        )
        .bind(db_addon.id)
        .bind(url)
        .fetch_one(&ctx.db)
        .await
        .unwrap();

        // Simulate VOD2MLIB regenerating the `.strm` under a new filename
        // that still resolves to the same proxy URL — a different fs path
        // (and therefore a different derived id) colliding on `path`.
        std::fs::remove_file(
            dir.path()
                .join(old_name),
        )
        .unwrap();
        let new_name = "[imdbid-tt0133093] The Matrix (1999) [2160p].strm";
        write_files(dir.path(), &[(new_name, url.as_bytes())]);

        // First rescan: the stale row still occupies `path`, so the new
        // file's insert collides and is skipped — but must not abort, and
        // must still reach prune_stale_paths to clear the stale row out.
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let after_first_rescan: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM opendal_files WHERE addon_id = ?")
                .bind(db_addon.id)
                .fetch_all(&ctx.db)
                .await
                .unwrap();
        assert!(
            !after_first_rescan.contains(&stale_id),
            "stale row must be pruned even though this pass's insert collided"
        );

        // Second rescan: no more collision, the current file is indexed.
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let (current_id, imdb_id, name): (Uuid, Option<String>, String) = sqlx::query_as(
            "SELECT id, imdb_id, name FROM opendal_files WHERE addon_id = ? AND path = ?",
        )
        .bind(db_addon.id)
        .bind(url)
        .fetch_one(&ctx.db)
        .await
        .unwrap();

        assert_ne!(
            current_id, stale_id,
            "surviving row must be the current file, not the stale one"
        );
        assert_eq!(name, new_name);
        assert_eq!(imdb_id.as_deref(), Some("tt0133093"));
    }

    // -----------------------------------------------------------------------
    // E2E: stale video rows are pruned when files are deleted and re-indexed.
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn opendal_stale_video_prune() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir
            .path()
            .join("[imdbid-tt0133093] The Matrix (1999).mkv");
        std::fs::write(&file, b"fake").unwrap();

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "movie").await;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM opendal_files WHERE addon_id = ? AND media_kind = 'movie'",
        )
        .bind(db_addon.id)
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert_eq!(count, 1, "file should be indexed on first scan");

        std::fs::remove_file(&file).unwrap();
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM opendal_files WHERE addon_id = ? AND media_kind = 'movie'",
        )
        .bind(db_addon.id)
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert_eq!(
            count, 0,
            "stale video row must be pruned after file is deleted"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression: episode files whose filename starts with "S01E07 - Episode Title"
    // must store the *series* name (from the parent directory) as their title,
    // not the episode title extracted from the filename.
    //
    // Reproduces: user report where "Wallace & Gromit's Cracking Contraptions"
    // appeared as "S01E07 - The 525 CrackerVac" in the catalog.
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn opendal_episode_title_comes_from_series_dir_not_filename() {
        // File that starts with SxxExx — hunch parses nothing useful as a series
        // title from the filename alone; the series name lives in the parent dir.
        let rel_path = "Wallace & Gromit's Cracking Contraptions (2002) [imdbid-tt0103584]/\
                        Season 01/\
                        S01E07 - The 525 CrackerVac [DVD][AC3 2.0][h265].mkv";

        let dir = tempfile::tempdir().unwrap();
        write_files(&dir.path(), &[(rel_path, b"fake")]);

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "episode").await;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let row: Option<(Option<String>, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT title, season, episode FROM opendal_files \
             WHERE addon_id = ? AND media_kind = 'episode' AND imdb_id = 'tt0103584'",
        )
        .bind(db_addon.id)
        .fetch_optional(&ctx.db)
        .await
        .unwrap();

        let (title, season, episode) = row.expect(
            "expected one opendal_files row for imdbid-tt0103584 — file was not indexed",
        );

        assert_eq!(season, Some(1), "season must be 1");
        assert_eq!(episode, Some(7), "episode must be 7");

        let title = title.unwrap_or_default();
        // The series directory is the source of truth for the title.
        // It must NOT contain the episode-filename portion ("The 525 CrackerVac")
        // and must contain the actual series name.
        assert!(
            !title
                .to_lowercase()
                .contains("crackvac")
                && !title
                    .to_lowercase()
                    .contains("crackervac")
                && !title
                    .to_lowercase()
                    .contains("s01e07"),
            "title must not be the episode filename; got: {title:?}"
        );
        assert!(
            title
                .to_lowercase()
                .contains("wallace"),
            "title must contain the series name from the directory; got: {title:?}"
        );
    }

    // --- probe on scan -------------------------------------------------

    const PROBE_MOVIE: &str = "[imdbid-tt0133093] The Matrix (1999).mp4";

    fn make_probeable_mp4(path: &std::path::Path) -> bool {
        std::process::Command::new(crate::tools::ffmpeg())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1:size=64x64:rate=5",
                "-pix_fmt",
                "yuv420p",
                "-y",
            ])
            .arg(path)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    async fn stored_probe(ctx: &AppContext, addon_id: Uuid) -> bool {
        sqlx::query_scalar::<_, bool>(
            "SELECT probe_data IS NOT NULL FROM opendal_files WHERE addon_id = ?",
        )
        .bind(addon_id)
        .fetch_one(&ctx.db)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn probe_on_scan_stores_probe_data_and_serves_it() {
        let dir = tempfile::tempdir().unwrap();
        if !make_probeable_mp4(
            &dir.path()
                .join(PROBE_MOVIE),
        ) {
            eprintln!("ffmpeg unavailable, skipping");
            return;
        }
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (addon, mut db_addon) = make_local_addon(ctx, dir.path(), "movie").await;

        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        assert!(!stored_probe(ctx, db_addon.id).await, "off by default");

        db_addon.probe_on_scan = true;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        assert!(stored_probe(ctx, db_addon.id).await);

        let media = db::Media {
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt0133093".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        let streams = addon
            .get_streams(&media, ctx, None)
            .await
            .unwrap();
        assert_eq!(streams.len(), 1);
        assert!(
            streams[0]
                .probe_data
                .as_ref()
                .and_then(|p| p.video_stream())
                .is_some()
        );
    }

    #[tokio::test]
    async fn probe_on_scan_drops_stale_probe_when_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir
            .path()
            .join(PROBE_MOVIE);
        if !make_probeable_mp4(&file) {
            eprintln!("ffmpeg unavailable, skipping");
            return;
        }
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (addon, mut db_addon) = make_local_addon(ctx, dir.path(), "movie").await;
        db_addon.probe_on_scan = true;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        assert!(stored_probe(ctx, db_addon.id).await);

        std::fs::write(&file, b"no longer a video").unwrap();
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        assert!(!stored_probe(ctx, db_addon.id).await);
    }

    #[tokio::test]
    async fn probing_disabled_keeps_probe_until_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir
            .path()
            .join(PROBE_MOVIE);
        if !make_probeable_mp4(&file) {
            eprintln!("ffmpeg unavailable, skipping");
            return;
        }
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (addon, mut db_addon) = make_local_addon(ctx, dir.path(), "movie").await;
        db_addon.probe_on_scan = true;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        assert!(stored_probe(ctx, db_addon.id).await);

        db_addon.probe_on_scan = false;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        assert!(stored_probe(ctx, db_addon.id).await);

        std::fs::write(&file, b"no longer a video").unwrap();
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        assert!(!stored_probe(ctx, db_addon.id).await);
    }

    #[tokio::test]
    async fn probe_on_scan_failure_does_not_abort_the_scan() {
        let dir = tempfile::tempdir().unwrap();
        write_files(dir.path(), &[(PROBE_MOVIE, b"fake")]);
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (addon, mut db_addon) = make_local_addon(ctx, dir.path(), "movie").await;
        db_addon.probe_on_scan = true;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        assert!(!stored_probe(ctx, db_addon.id).await);
    }

    #[test]
    fn webdav_probe_job_encodes_path_and_adds_basic_auth() {
        let base = WebdavProbeBase::from_cfg(&serde_json::json!({
            "endpoint": "https://dav.example/remote.php/",
            "username": "u",
            "password": "p",
        }))
        .unwrap();
        let job = base.job(Uuid::nil(), "/Movies/The Matrix #1.mkv", String::new());
        assert_eq!(
            job.input
                .expose(),
            "https://dav.example/remote.php/Movies/The%20Matrix%20%231.mkv"
        );
        assert_eq!(
            job.headers
                .as_deref(),
            Some("Authorization: Basic dTpw\r\n")
        );
    }

    #[test]
    fn probe_version_changes_with_strm_target_even_at_same_size() {
        let meta = opendal::Metadata::new(EntryMode::FILE).with_content_length(24);
        let a = probe_version_of("http://host/aaaaaaaaa.mkv", &meta);
        let b = probe_version_of("http://host/bbbbbbbbb.mkv", &meta);
        assert_ne!(a, b);
        assert_eq!(a, probe_version_of("http://host/aaaaaaaaa.mkv", &meta));
        let tagged = meta
            .clone()
            .with_etag("\"v2\"".to_string());
        assert_ne!(a, probe_version_of("http://host/aaaaaaaaa.mkv", &tagged));
    }

    #[tokio::test]
    async fn probe_on_scan_drops_stale_probe_when_same_size_file_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir
            .path()
            .join(PROBE_MOVIE);
        if !make_probeable_mp4(&file) {
            eprintln!("ffmpeg unavailable, skipping");
            return;
        }
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (addon, mut db_addon) = make_local_addon(ctx, dir.path(), "movie").await;
        db_addon.probe_on_scan = true;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        assert!(stored_probe(ctx, db_addon.id).await);

        let len = std::fs::metadata(&file)
            .unwrap()
            .len() as usize;
        tokio::time::sleep(Duration::from_millis(50)).await;
        std::fs::write(&file, vec![b'x'; len]).unwrap();
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        assert!(!stored_probe(ctx, db_addon.id).await);
    }

    // -----------------------------------------------------------------------
    // Local music (Jellyfin layout): Artist/Album/Track folders, album-only
    // folders and loose tracks. See
    // https://jellyfin.org/docs/general/server/media/music/
    // -----------------------------------------------------------------------

    async fn index_track_fixtures(
        ctx: &crate::AppContext,
        dir: &std::path::Path,
        fixtures: &[&str],
    ) -> (OpendalAddon, Addon) {
        write_files(
            dir,
            &fixtures
                .iter()
                .map(|p| (*p, b"fake" as &[u8]))
                .collect::<Vec<_>>(),
        );
        let (addon, db_addon) = make_local_addon(ctx, dir, "track").await;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        (addon, db_addon)
    }

    /// Scan parses artist/album from the Jellyfin folder layout and track
    /// number + title from the filename.
    #[tokio::test]
    async fn opendal_track_scan_parses_jellyfin_music_layout() {
        let dir = tempfile::tempdir().unwrap();
        let fixtures = [
            // {Artist}/{Album}/{NN - Title}
            "Steely Dan/Two Against Nature/03 - Two Against Nature.flac",
            // album-only folder; without embedded tags the folder name is the album
            "Incubus - Morning View XXIII (2024) [FLAC]/03. Wish You Were Here.flac",
            // {Artist}/{Album}/{NN Title}
            "Various Artists/Now That's What I Call Music/01 Uptown Funk.mp3",
            // loose track at the root
            "Loose Track.mp3",
        ];
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (_, db_addon) = index_track_fixtures(ctx, dir.path(), &fixtures).await;

        #[derive(Debug, sqlx::FromRow)]
        struct Row {
            path: String,
            title: Option<String>,
            track_number: Option<i64>,
            artist: Option<String>,
            album: Option<String>,
        }
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT path, title, track_number, artist, album FROM opendal_files              WHERE addon_id = ? AND media_kind = 'track' ORDER BY path",
        )
        .bind(db_addon.id)
        .fetch_all(&ctx.db)
        .await
        .unwrap();

        assert_eq!(
            rows.len(),
            4,
            "every fixture file must be indexed; got: {rows:?}"
        );
        for r in &rows {
            let rel = r
                .path
                .rsplit('/')
                .next()
                .unwrap();
            match rel {
                "03 - Two Against Nature.flac" => {
                    assert_eq!(
                        r.artist
                            .as_deref(),
                        Some("Steely Dan")
                    );
                    assert_eq!(
                        r.album
                            .as_deref(),
                        Some("Two Against Nature")
                    );
                    assert_eq!(
                        r.title
                            .as_deref(),
                        Some("Two Against Nature")
                    );
                    assert_eq!(r.track_number, Some(3));
                }
                "03. Wish You Were Here.flac" => {
                    // album-only folder: the folder name is the album; artist is
                    // unknown without embedded tags
                    assert_eq!(
                        r.album
                            .as_deref(),
                        Some("Incubus - Morning View XXIII (2024) [FLAC]")
                    );
                    assert_eq!(r.artist, None);
                    assert_eq!(
                        r.title
                            .as_deref(),
                        Some("Wish You Were Here")
                    );
                    assert_eq!(r.track_number, Some(3));
                }
                "01 Uptown Funk.mp3" => {
                    assert_eq!(
                        r.artist
                            .as_deref(),
                        Some("Various Artists")
                    );
                    assert_eq!(
                        r.album
                            .as_deref(),
                        Some("Now That's What I Call Music")
                    );
                    assert_eq!(
                        r.title
                            .as_deref(),
                        Some("Uptown Funk")
                    );
                    assert_eq!(r.track_number, Some(1));
                }
                "Loose Track.mp3" => {
                    assert_eq!(r.artist, None);
                    assert_eq!(r.album, None);
                    assert_eq!(
                        r.title
                            .as_deref(),
                        Some("Loose Track")
                    );
                    assert_eq!(r.track_number, None);
                }
                other => panic!("unexpected fixture path: {other}"),
            }
        }
    }

    /// Catalog builds the Artist -> Album -> Track hierarchy with per-file ids:
    /// tracks with the same title in different albums/artists must not collide.
    #[tokio::test]
    async fn opendal_track_catalog_builds_music_hierarchy() {
        let dir = tempfile::tempdir().unwrap();
        let fixtures = [
            "Artist A/Album One/Intro.flac",
            "Artist A/Album Two/Intro.flac",
            "Artist B/Album One/Intro.flac",
        ];
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (addon, _) = index_track_fixtures(ctx, dir.path(), &fixtures).await;

        let catalog: Vec<db::Media> = addon
            .catalog_stream(ctx, "files")
            .await
            .unwrap()
            .unwrap()
            .collect()
            .await;

        let tracks: Vec<&db::Media> = catalog
            .iter()
            .filter(|m| m.kind == db::MediaKind::Track)
            .collect();
        let albums: Vec<&db::Media> = catalog
            .iter()
            .filter(|m| m.kind == db::MediaKind::Album)
            .collect();
        let artists: Vec<&db::Media> = catalog
            .iter()
            .filter(|m| m.kind == db::MediaKind::Artist)
            .collect();

        assert_eq!(
            tracks.len(),
            3,
            "each file must produce its own track; got: {:?}",
            tracks
                .iter()
                .map(|m| &m.title)
                .collect::<Vec<_>>()
        );
        let track_ids: std::collections::HashSet<_> = tracks
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            track_ids.len(),
            3,
            "same-titled tracks in different albums/artists must have distinct ids"
        );

        assert_eq!(albums.len(), 3, "one album row per distinct artist+album");
        assert_eq!(artists.len(), 2, "one artist row per distinct artist");

        for t in &tracks {
            assert!(
                t.parent_id
                    .is_some(),
                "track must link to its album"
            );
            assert!(
                t.grandparent_id
                    .is_some(),
                "track must link to its artist"
            );
        }
    }

    /// Streams resolve to the exact file for the track, not a same-titled file
    /// from another album.
    #[tokio::test]
    async fn opendal_track_streams_resolve_exact_file() {
        let dir = tempfile::tempdir().unwrap();
        let fixtures = [
            "Artist A/Album One/Intro.flac",
            "Artist A/Album Two/Intro.flac",
            "Artist B/Album One/Intro.flac",
        ];
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (addon, _) = index_track_fixtures(ctx, dir.path(), &fixtures).await;

        let catalog: Vec<db::Media> = addon
            .catalog_stream(ctx, "files")
            .await
            .unwrap()
            .unwrap()
            .collect()
            .await;

        let artist_a_id: uuid::Uuid = catalog
            .iter()
            .find(|m| m.kind == db::MediaKind::Artist && m.title == "Artist A")
            .expect("Artist A row in catalog")
            .id;
        let target = catalog
            .iter()
            .find(|m| {
                m.kind == db::MediaKind::Track
                    && m.title == "Intro"
                    && m.grandparent_id == Some(artist_a_id)
            })
            .expect("track under Artist A");

        let streams = addon
            .get_streams(target, ctx, None)
            .await
            .unwrap();
        assert_eq!(streams.len(), 1, "exactly one stream for the track");
        match &streams[0].descriptor {
            crate::stream::StreamDescriptor::Local(p) => {
                assert!(
                    p.to_string_lossy()
                        .ends_with("Artist A/Album One/Intro.flac"),
                    "must resolve the exact file; got: {p:?}"
                );
            }
            other => panic!("expected Local descriptor, got {other:?}"),
        }
    }

    #[test]
    fn music_layout_follows_jellyfin_folders() {
        let l = |p: &str, d: &str| music_layout(p, d);
        let some = |s: &str| Some(s.to_string());
        assert_eq!(
            l("Steely Dan/Two Against Nature/03 - Two.flac", "/"),
            (some("Steely Dan"), some("Two Against Nature"), None)
        );
        // album-only folder and a loose track
        assert_eq!(l("Album/01 Song.flac", "/"), (None, some("Album"), None));
        assert_eq!(l("Song.flac", "/"), (None, None, None));
        // WebDAV paths are relative to the operator root, not the scan directory
        assert_eq!(
            l("Music/Steely Dan/Two Against Nature/03.flac", "/Music/"),
            (some("Steely Dan"), some("Two Against Nature"), None)
        );
        // `Disc N` / `CD N` folders carry the disc number; look-alike album names do not
        assert_eq!(
            l("Artist/Album/Disc 2/01.flac", "/"),
            (some("Artist"), some("Album"), Some(2))
        );
        assert_eq!(
            l("Artist/Album/CD1/01.flac", "/"),
            (some("Artist"), some("Album"), Some(1))
        );
        assert_eq!(
            l("Artist/CD Singles/01 Song.flac", "/"),
            (some("Artist"), some("CD Singles"), None)
        );
        assert_eq!(
            l("Disc World/01 Song.flac", "/"),
            (None, some("Disc World"), None)
        );
    }

    /// A `Disc N` folder is not an album: both discs share the album, and each
    /// track carries its disc number so clients can tell `01` on disc 1 from
    /// `01` on disc 2.
    #[tokio::test]
    async fn opendal_track_catalog_keeps_disc_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let fixtures = [
            "Artist/Album/Disc 1/01 Song.flac",
            "Artist/Album/Disc 2/01 Song.flac",
        ];
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (addon, _) = index_track_fixtures(ctx, dir.path(), &fixtures).await;

        let catalog: Vec<db::Media> = addon
            .catalog_stream(ctx, "files")
            .await
            .unwrap()
            .unwrap()
            .collect()
            .await;
        let albums = catalog
            .iter()
            .filter(|m| m.kind == db::MediaKind::Album)
            .count();
        assert_eq!(albums, 1, "both discs belong to one album");
        let mut discs: Vec<(Option<i64>, Option<i64>)> = catalog
            .iter()
            .filter(|m| m.kind == db::MediaKind::Track)
            .map(|m| (m.parent_idx, m.idx))
            .collect();
        discs.sort();
        assert_eq!(discs, vec![(Some(1), Some(1)), (Some(2), Some(1))]);
    }

    /// Every music addon supports every track, so a track's stored stream must
    /// only be served by the addon that indexed that file.
    #[tokio::test]
    async fn opendal_track_stream_belongs_to_the_indexing_addon() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (addon_a, _) =
            index_track_fixtures(ctx, dir_a.path(), &["Artist/Album/Song.flac"]).await;
        let (addon_b, _) = index_track_fixtures(
            ctx,
            dir_b.path(),
            &["Other/Elsewhere/Different.flac"],
        )
        .await;

        let catalog: Vec<db::Media> = addon_a
            .catalog_stream(ctx, "files")
            .await
            .unwrap()
            .unwrap()
            .collect()
            .await;
        let track = catalog
            .iter()
            .find(|m| m.kind == db::MediaKind::Track)
            .unwrap();

        assert_eq!(
            addon_a
                .get_streams(track, ctx, None)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            addon_b
                .get_streams(track, ctx, None)
                .await
                .unwrap()
                .is_empty(),
            "another addon must not serve this addon's file"
        );
    }

    #[test]
    fn music_album_keys_are_unambiguous() {
        let addon = Uuid::nil();
        assert_ne!(
            music_album_key(addon, Some("A:B"), "C"),
            music_album_key(addon, Some("A"), "B:C")
        );
        assert_ne!(
            music_album_key(addon, None, "A:B"),
            music_album_key(addon, Some("A"), "B")
        );
        assert_eq!(
            music_album_key(addon, Some("A"), "B"),
            music_album_key(addon, Some("A"), "B")
        );
    }

    /// Playback resolves from the row the import persisted, not from the
    /// in-memory catalog item: the stored track keeps its stream, so two
    /// identically titled tracks in different albums play their own files.
    #[tokio::test]
    async fn opendal_persisted_tracks_resolve_their_own_files() {
        let dir = tempfile::tempdir().unwrap();
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (addon, db_addon) = index_track_fixtures(
            ctx,
            dir.path(),
            &["Artist/Album One/Intro.flac", "Artist/Album Two/Intro.flac"],
        )
        .await;

        let collection_id = Uuid::new_v4();
        let catalog = crate::addons::ResolvedCatalog {
            provider_catalog_id: "files".into(),
            catalog_id: format!("addon:{}:files", db_addon.id),
            collection_id,
            name: "files".into(),
            media_kind: Some(db::MediaKind::Track),
            collection_media_kind: None,
            enabled: true,
            max_items: None,
            tags: vec![],
            collection: false,
            window: None,
        };
        db::Media {
            id: collection_id,
            kind: db::MediaKind::Collection,
            title: "files".into(),
            ..Default::default()
        }
        .save(&ctx.db)
        .await
        .unwrap();
        let stream = addon
            .catalog_stream(ctx, "files")
            .await
            .unwrap()
            .unwrap();
        crate::tasks::catalog_import_shared::import_catalog_items(
            ctx,
            &catalog,
            &catalog.catalog_id,
            100,
            crate::addons::CatalogStream::from(stream),
            &noop_progress(),
        )
        .await
        .unwrap();

        let track_ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM media WHERE CAST(kind AS TEXT) = 'track'",
        )
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        assert_eq!(track_ids.len(), 2, "both same-titled tracks are persisted");

        let mut resolved = Vec::new();
        for id in track_ids {
            let track = db::Media::get_by_id(&ctx.db, &id)
                .await
                .unwrap()
                .unwrap();
            let streams = addon
                .get_streams(&track, ctx, None)
                .await
                .unwrap();
            assert_eq!(streams.len(), 1, "one stream per persisted track");
            match &streams[0].descriptor {
                crate::stream::StreamDescriptor::Local(p) => {
                    resolved.push(
                        p.to_string_lossy()
                            .into_owned(),
                    );
                }
                other => panic!("expected Local descriptor, got {other:?}"),
            }
        }
        resolved.sort();
        assert!(
            resolved[0].ends_with("Artist/Album One/Intro.flac"),
            "{resolved:?}"
        );
        assert!(
            resolved[1].ends_with("Artist/Album Two/Intro.flac"),
            "{resolved:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Incremental WebDAV scans: a folder that has not changed since it was
    // indexed is not listed again.
    // -----------------------------------------------------------------------

    const OLD: &str = "Mon, 01 Jan 2024 00:00:00 GMT";
    const FUTURE: &str = "Fri, 01 Jan 2100 00:00:00 GMT";
    const MOVIE: &str = "%5Bimdbid-tt0133093%5D%20The%20Matrix%20(1999).mkv";
    const MOVIE2: &str = "%5Bimdbid-tt0106977%5D%20Heat%20(1995).mkv";

    type DavRoutes = Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>;
    type DavHits = Arc<std::sync::Mutex<Vec<String>>>;

    fn dav_entry(href: &str, dir: bool, modified: &str) -> String {
        let rt = if dir {
            "<D:resourcetype><D:collection/></D:resourcetype>"
        } else {
            "<D:resourcetype/><D:getcontentlength>5</D:getcontentlength>"
        };
        format!(
            "<D:response><D:href>{href}</D:href><D:propstat><D:prop>{rt}<D:getlastmodified>{modified}</D:getlastmodified></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
        )
    }

    fn dav_body(entries: &[String]) -> String {
        format!(
            r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">{}</D:multistatus>"#,
            entries.concat()
        )
    }

    /// PROPFIND mock whose routes can be edited between scans. Records every
    /// requested path.
    async fn mutable_webdav() -> (String, DavRoutes, DavHits) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let base = format!(
            "http://{}",
            listener
                .local_addr()
                .unwrap()
        );
        let routes: DavRoutes = Default::default();
        let hits: DavHits = Default::default();
        let (r, h) = (routes.clone(), hits.clone());
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener
                    .accept()
                    .await
                    .unwrap();
                let (routes, hits) = (r.clone(), h.clone());
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock
                        .read(&mut buf)
                        .await
                        .unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("")
                        .to_string();
                    hits.lock()
                        .unwrap()
                        .push(path.clone());
                    let body = routes
                        .lock()
                        .unwrap()
                        .get(&path)
                        .cloned();
                    let (status, body) = match body {
                        Some(b) => ("207 Multi-Status", b),
                        None => ("404 Not Found", String::new()),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock
                        .write_all(resp.as_bytes())
                        .await;
                });
            }
        });
        (base, routes, hits)
    }

    /// Registers a folder's own listing and returns its entry for the root listing.
    fn set_dav_dir(
        routes: &DavRoutes,
        name: &str,
        modified: &str,
        files: &[&str],
    ) -> String {
        let mut entries = vec![dav_entry(&format!("/{name}/"), true, modified)];
        entries.extend(
            files
                .iter()
                .map(|f| dav_entry(&format!("/{name}/{f}"), false, modified)),
        );
        routes
            .lock()
            .unwrap()
            .insert(format!("/{name}/"), dav_body(&entries));
        dav_entry(&format!("/{name}/"), true, modified)
    }

    fn set_dav_root(routes: &DavRoutes, dirs: &[String]) {
        let mut entries = vec![dav_entry("/", true, OLD)];
        entries.extend_from_slice(dirs);
        routes
            .lock()
            .unwrap()
            .insert("/".to_string(), dav_body(&entries));
    }

    async fn make_webdav_addon(ctx: &AppContext, endpoint: &str) -> Addon {
        let now = Utc::now().naive_utc();
        let addon = Addon {
            id: Uuid::new_v4(),
            name: "test-webdav".to_string(),
            preset: AddonPresetRef {
                kind: "opendal-webdav".to_string(),
                config: serde_json::json!({
                    "media_kind": "movie",
                    "endpoint": endpoint,
                    "paths": ["/"],
                    "incremental_scan": true,
                })
                .into(),
            },
            resources: vec![ResourceType::Stream, ResourceType::Catalog],
            types: None,
            enabled: true,
            priority: 0,
            system: false,
            is_default: true,
            http_redirect_stream: false,
            subtitle_extraction: false,
            probe_on_scan: false,
            service_filter: vec![],
            created_at: now,
            updated_at: now,
        };
        addon
            .insert(&ctx.db)
            .await
            .unwrap();
        addon
    }

    async fn indexed_paths(ctx: &AppContext, addon: &Addon) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT path FROM opendal_files WHERE addon_id = ? ORDER BY path",
        )
        .bind(addon.id)
        .fetch_all(&ctx.db)
        .await
        .unwrap()
    }

    /// Two folders indexed by a first scan; the request log is cleared after it.
    async fn scanned_share() -> (
        crate::integration_test::TestGuard,
        Addon,
        DavRoutes,
        DavHits,
    ) {
        let (base, routes, hits) = mutable_webdav().await;
        let a = set_dav_dir(&routes, "A", OLD, &[MOVIE]);
        let b = set_dav_dir(&routes, "B", OLD, &[MOVIE2]);
        set_dav_root(&routes, &[a, b]);
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let addon = make_webdav_addon(&guard.0, &base).await;
        scan_addon(&guard.0, &None, &addon)
            .await
            .unwrap();
        assert_eq!(
            indexed_paths(&guard.0, &addon)
                .await
                .len(),
            2
        );
        hits.lock()
            .unwrap()
            .clear();
        (guard, addon, routes, hits)
    }

    #[tokio::test]
    async fn webdav_rescan_skips_unchanged_folders() {
        let (guard, addon, _routes, hits) = scanned_share().await;
        scan_addon(&guard.0, &None, &addon)
            .await
            .unwrap();
        assert_eq!(
            *hits
                .lock()
                .unwrap(),
            vec!["/".to_string()],
            "unchanged folders must not be listed"
        );
        assert_eq!(
            indexed_paths(&guard.0, &addon)
                .await
                .len(),
            2,
            "rows of skipped folders must survive the prune"
        );
    }

    #[tokio::test]
    async fn webdav_rescan_indexes_new_folder() {
        let (guard, addon, routes, hits) = scanned_share().await;
        let a = set_dav_dir(&routes, "A", OLD, &[MOVIE]);
        let b = set_dav_dir(&routes, "B", OLD, &[MOVIE2]);
        let c = set_dav_dir(&routes, "C", OLD, &[MOVIE]);
        set_dav_root(&routes, &[a, b, c]);
        scan_addon(&guard.0, &None, &addon)
            .await
            .unwrap();
        let hits = hits
            .lock()
            .unwrap()
            .clone();
        assert!(hits.contains(&"/C/".to_string()), "{hits:?}");
        assert!(!hits.contains(&"/A/".to_string()), "{hits:?}");
        assert!(!hits.contains(&"/B/".to_string()), "{hits:?}");
        assert_eq!(
            indexed_paths(&guard.0, &addon)
                .await
                .len(),
            3
        );
    }

    #[tokio::test]
    async fn webdav_rescan_prunes_removed_folder() {
        let (guard, addon, routes, _hits) = scanned_share().await;
        let a = set_dav_dir(&routes, "A", OLD, &[MOVIE]);
        set_dav_root(&routes, &[a]);
        scan_addon(&guard.0, &None, &addon)
            .await
            .unwrap();
        assert_eq!(
            indexed_paths(&guard.0, &addon).await,
            vec!["A/[imdbid-tt0133093] The Matrix (1999).mkv".to_string()]
        );
    }

    /// What a TorBox WebDAV share answers for a folder that no longer exists:
    /// a 207 whose only response has a status but no propstat.
    const NO_PROPSTAT: &str = r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:"><D:response><D:href>/</D:href><D:status>HTTP/1.1 200 OK</D:status></D:response></D:multistatus>"#;

    #[tokio::test]
    async fn webdav_scan_survives_a_folder_that_fails_to_list() {
        let (guard, addon, routes, _hits) = scanned_share().await;
        // A changed and is walked again, but its listing can't be read; C is new.
        let a = set_dav_dir(&routes, "A", FUTURE, &[MOVIE]);
        let b = set_dav_dir(&routes, "B", OLD, &[MOVIE2]);
        let c = set_dav_dir(&routes, "C", OLD, &[MOVIE]);
        routes
            .lock()
            .unwrap()
            .insert("/A/".to_string(), NO_PROPSTAT.to_string());
        set_dav_root(&routes, &[a, b, c]);
        scan_addon(&guard.0, &None, &addon)
            .await
            .unwrap();
        assert_eq!(
            indexed_paths(&guard.0, &addon).await,
            vec![
                "A/[imdbid-tt0133093] The Matrix (1999).mkv".to_string(),
                "B/[imdbid-tt0106977] Heat (1995).mkv".to_string(),
                "C/[imdbid-tt0133093] The Matrix (1999).mkv".to_string(),
            ],
            "the folders after the failing one are indexed, and the failing one keeps its rows"
        );
    }

    #[tokio::test]
    async fn webdav_scan_survives_a_configured_path_that_fails_to_list() {
        let (base, routes, _hits) = mutable_webdav().await;
        set_dav_dir(&routes, "A", OLD, &[MOVIE]);
        set_dav_dir(&routes, "B", OLD, &[MOVIE2]);
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let mut addon = make_webdav_addon(&guard.0, &base).await;
        addon
            .preset
            .config = serde_json::json!({
            "media_kind": "movie",
            "endpoint": base,
            "paths": ["/A/", "/B/"],
        })
        .into();
        scan_addon(&guard.0, &None, &addon)
            .await
            .unwrap();
        assert_eq!(
            indexed_paths(&guard.0, &addon)
                .await
                .len(),
            2
        );

        // A is gone and answers without a propstat; B lost its file.
        routes
            .lock()
            .unwrap()
            .insert("/A/".to_string(), NO_PROPSTAT.to_string());
        set_dav_dir(&routes, "B", OLD, &[]);
        scan_addon(&guard.0, &None, &addon)
            .await
            .unwrap();
        assert_eq!(
            indexed_paths(&guard.0, &addon).await,
            vec!["A/[imdbid-tt0133093] The Matrix (1999).mkv".to_string()],
            "B is still pruned, A keeps its row until it lists again"
        );
    }

    #[tokio::test]
    async fn webdav_rescan_walks_folder_with_newer_mtime() {
        let (guard, addon, routes, hits) = scanned_share().await;
        let a = set_dav_dir(&routes, "A", FUTURE, &[MOVIE, MOVIE2]);
        let b = set_dav_dir(&routes, "B", OLD, &[MOVIE2]);
        set_dav_root(&routes, &[a, b]);
        scan_addon(&guard.0, &None, &addon)
            .await
            .unwrap();
        let hits = hits
            .lock()
            .unwrap()
            .clone();
        assert!(hits.contains(&"/A/".to_string()), "{hits:?}");
        assert!(!hits.contains(&"/B/".to_string()), "{hits:?}");
        assert_eq!(
            indexed_paths(&guard.0, &addon)
                .await
                .len(),
            3
        );
    }

    #[tokio::test]
    async fn webdav_rescan_walks_everything_by_default() {
        let (guard, mut addon, _routes, hits) = scanned_share().await;
        addon
            .preset
            .config = serde_json::json!({
            "media_kind": "movie",
            "endpoint": addon.preset.config.expose()["endpoint"],
            "paths": ["/"],
        })
        .into();
        scan_addon(&guard.0, &None, &addon)
            .await
            .unwrap();
        let hits = hits
            .lock()
            .unwrap()
            .clone();
        assert!(hits.contains(&"/A/".to_string()), "{hits:?}");
        assert!(hits.contains(&"/B/".to_string()), "{hits:?}");
    }

    #[tokio::test]
    async fn webdav_rescan_walks_everything_after_a_week() {
        let (guard, addon, _routes, hits) = scanned_share().await;
        sqlx::query("UPDATE opendal_files SET scanned_at = ? WHERE path LIKE 'A/%'")
            .bind((Utc::now().naive_utc() - chrono::Duration::days(8)).to_string())
            .execute(
                &guard
                    .0
                    .db,
            )
            .await
            .unwrap();
        scan_addon(&guard.0, &None, &addon)
            .await
            .unwrap();
        let hits = hits
            .lock()
            .unwrap()
            .clone();
        assert!(hits.contains(&"/A/".to_string()), "{hits:?}");
        assert!(hits.contains(&"/B/".to_string()), "{hits:?}");
    }

    #[tokio::test]
    async fn webdav_rescan_walks_folder_with_unresolved_row() {
        let (guard, addon, _routes, hits) = scanned_share().await;
        sqlx::query("UPDATE opendal_files SET imdb_id = NULL WHERE path LIKE 'A/%'")
            .execute(
                &guard
                    .0
                    .db,
            )
            .await
            .unwrap();
        scan_addon(&guard.0, &None, &addon)
            .await
            .unwrap();
        let hits = hits
            .lock()
            .unwrap()
            .clone();
        assert!(hits.contains(&"/A/".to_string()), "{hits:?}");
        assert!(!hits.contains(&"/B/".to_string()), "{hits:?}");
    }

    #[test]
    fn incremental_index_finds_only_rows_below_the_folder() {
        let at = Utc::now().naive_utc() - chrono::Duration::days(1);
        let row = |path: &str| IndexedRow {
            id: Uuid::new_v4(),
            path: path.to_string(),
            scanned_at: at,
            unresolved: false,
        };
        let (a, ab, b) = (
            row("Movies/A/x.mkv"),
            row("Movies/AB/x.mkv"),
            row("Movies/B/x.mkv"),
        );
        let a_id = a.id;
        let mut rows = vec![b, a, ab];
        rows.sort_unstable_by(|x, y| {
            x.path
                .cmp(&y.path)
        });
        let index = IncrementalIndex { rows };
        let old = Some(Utc::now() - chrono::Duration::days(30));
        assert_eq!(index.unchanged_rows("Movies/A/", old), Some(vec![a_id]));
        assert_eq!(index.unchanged_rows("Movies/C/", old), None);
        assert_eq!(index.unchanged_rows("Movies/A/", None), None);
    }

    // -----------------------------------------------------------------------
    // Unmatched files under a local identity (`local_metadata`)
    // -----------------------------------------------------------------------

    /// A TMDB mock whose searches find nothing.
    fn tmdb_finding_nothing() -> httpmock::MockServer {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path_contains("/search/");
            then.status(200)
                .json_body(serde_json::json!({
                    "page": 1,
                    "results": [],
                    "total_pages": 0,
                    "total_results": 0
                }));
        });
        tmdb
    }

    fn fallback_cfg() -> serde_json::Value {
        serde_json::json!({ "local_metadata": "fallback" })
    }

    async fn file_count(ctx: &AppContext, addon_id: Uuid) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM opendal_files WHERE addon_id = ?")
            .bind(addon_id)
            .fetch_one(&ctx.db)
            .await
            .unwrap()
    }

    #[test]
    fn titles_ignore_plex_id_tags() {
        for (stem, expected) in [
            ("The Matrix (1999) {tmdb-603}", "The Matrix"),
            ("The Matrix {imdb-tt0133093}", "The Matrix"),
            ("Some Film [tmdbid-603]", "Some Film"),
        ] {
            let stem = without_id_tags(stem);
            let parsed = hunch::hunch(&stem);
            let year = parsed
                .year()
                .map(|y| y as i64);
            assert_eq!(
                movie_title_from_stem(&stem, parsed.title(), year),
                expected,
                "{stem}"
            );
        }
        assert_eq!(
            local_series_title(&["Show (2005) {tvdb-81189}", "S01E01.mkv"]).as_deref(),
            Some("Show")
        );
    }

    #[test]
    fn year_season_episode_codes() {
        assert_eq!(
            year_season_episode("Formula 1 - S2026E91 - Singapore Grand Prix - Race"),
            Some((2026, 91))
        );
        assert_eq!(
            year_season_episode("Formula.1.s2026.e07.Race"),
            Some((2026, 7))
        );
        assert_eq!(year_season_episode("Show S01E02"), None);
        assert_eq!(year_season_episode("XS2026E91"), None);
        assert_eq!(year_season_episode("S2026E91234"), None);
    }

    #[tokio::test]
    async fn unmatched_movie_is_skipped_by_default() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[("Home Videos/Birthday Party 2026.mkv", b"fake")],
        );
        let tmdb = tmdb_finding_nothing();
        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;
        let (addon, db_addon) = make_local_addon(&ctx, dir.path(), "movie").await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        assert_eq!(file_count(&ctx, db_addon.id).await, 0);
    }

    #[tokio::test]
    async fn unmatched_movie_is_indexed_under_a_local_identity() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Home Videos/Birthday Party 2026.mkv", b"fake"),
                ("Home Videos/Birthday Party 2026.en.srt", b"sub"),
            ],
        );
        let tmdb = tmdb_finding_nothing();
        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;
        let (addon, db_addon) =
            make_local_addon_with(&ctx, dir.path(), "movie", fallback_cfg()).await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let root = dir
            .path()
            .to_str()
            .unwrap();
        let key = local_movie_key(
            db_addon.id,
            &format!("{root}/Home Videos"),
            "Birthday Party 2026",
        );
        let items: Vec<db::Media> = addon
            .catalog_stream(&ctx, "files")
            .await
            .unwrap()
            .unwrap()
            .collect()
            .await;
        assert_eq!(items.len(), 1);
        let movie = &items[0];
        assert_eq!(movie.kind, db::MediaKind::Movie);
        assert_eq!(
            movie
                .external_ids
                .custom_stremio_id
                .as_deref(),
            Some(key.as_str())
        );
        assert_eq!(
            movie.id,
            common::stable_media_uuid(&db::MediaKind::Movie, &key)
        );
        assert_eq!(movie.title, "Birthday Party");
        assert!(is_local_only(movie));
        assert!(StreamAddon::supports(&addon, movie));

        let streams = addon
            .get_streams(movie, &ctx, None)
            .await
            .unwrap();
        assert_eq!(streams.len(), 1);
        assert!(
            matches!(&streams[0].descriptor, StreamDescriptor::Local(p) if p.ends_with("Birthday Party 2026.mkv"))
        );

        let subs = addon
            .subtitle_fetch(movie, &SubtitleQuery::default(), &ctx.db)
            .await
            .unwrap();
        assert_eq!(subs.len(), 1);
        assert_eq!(
            subs[0]
                .lang
                .as_deref(),
            Some("en")
        );
    }

    #[tokio::test]
    async fn unmatched_series_builds_a_local_tree() {
        let dir = tempfile::tempdir().unwrap();
        let race = "Formula 1/Season 2026/Formula 1 - S2026E91 - Singapore Grand Prix - Race - WEBDL-2160p [gofile] sportarr-ev-174552";
        let race_mkv = format!("{race}.mkv");
        let race_srt = format!("{race}.en.srt");
        let race_nfo = format!("{race}.nfo");
        write_files(
            dir.path(),
            &[
                (race_mkv.as_str(), b"fake"),
                (race_srt.as_str(), b"sub"),
                (race_nfo.as_str(), b"<episodedetails/>"),
                (
                    "Formula 1/Season 2026/Formula 1 - S2026E90 - Singapore Grand Prix - Qualifying - WEBDL-2160p [gofile] sportarr-ev-174551.mkv",
                    b"fake",
                ),
                (
                    "Formula 1/Season 2025/Formula 1 - S2025E12 - Monaco Grand Prix - Race.mkv",
                    b"fake",
                ),
            ],
        );
        let tmdb = tmdb_finding_nothing();
        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;
        let (addon, db_addon) =
            make_local_addon_with(&ctx, dir.path(), "episode", fallback_cfg()).await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let root = dir
            .path()
            .to_str()
            .unwrap();
        let key = format!("opendal:{}:series:{root}/Formula 1", db_addon.id);
        let dbg: Vec<(
            String,
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<i64>,
        )> = sqlx::query_as(
            "SELECT path, imdb_id, local_key, season, episode FROM opendal_files",
        )
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        eprintln!("DBG rows {dbg:#?}");
        let items: Vec<db::Media> = addon
            .catalog_stream(&ctx, "files")
            .await
            .unwrap()
            .unwrap()
            .collect()
            .await;
        assert_eq!(items.len(), 1, "one series for the whole folder");
        let series = &items[0];
        assert_eq!(series.kind, db::MediaKind::Series);
        assert_eq!(series.title, "Formula 1");
        assert_eq!(
            series
                .external_ids
                .custom_stremio_id
                .as_deref(),
            Some(key.as_str())
        );
        assert!(is_local_only(series));

        let seasons = addon
            .get_children(series, &ctx)
            .await
            .unwrap()
            .expect("seasons");
        let season_nums: Vec<i64> = seasons
            .iter()
            .filter_map(|s| s.idx)
            .collect();
        assert_eq!(season_nums, vec![2025, 2026]);

        let season_2026 = seasons
            .iter()
            .find(|s| s.idx == Some(2026))
            .unwrap();
        let episodes = addon
            .get_children(season_2026, &ctx)
            .await
            .unwrap()
            .expect("episodes");
        let episode_nums: Vec<i64> = episodes
            .iter()
            .filter_map(|e| e.idx)
            .collect();
        assert_eq!(episode_nums, vec![90, 91]);

        let race_episode = episodes
            .iter()
            .find(|e| e.idx == Some(91))
            .unwrap();
        assert!(is_local_only(race_episode));
        assert!(StreamAddon::supports(&addon, race_episode));
        let streams = addon
            .get_streams(race_episode, &ctx, None)
            .await
            .unwrap();
        assert_eq!(streams.len(), 1);
        assert!(
            matches!(&streams[0].descriptor, StreamDescriptor::Local(p) if p.ends_with(&race_mkv))
        );
        let subs = addon
            .subtitle_fetch(race_episode, &SubtitleQuery::default(), &ctx.db)
            .await
            .unwrap();
        assert_eq!(subs.len(), 1);
    }

    #[tokio::test]
    async fn unmatched_file_is_looked_up_again_only_after_the_retry_interval() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[("Home Videos/Birthday Party 2026.mkv", b"fake")],
        );
        let tmdb = tmdb_finding_nothing();
        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;
        let (addon, db_addon) =
            make_local_addon_with(&ctx, dir.path(), "movie", fallback_cfg()).await;
        let attempted_at = || async {
            sqlx::query_scalar::<_, chrono::NaiveDateTime>(
                "SELECT match_attempted_at FROM opendal_files WHERE addon_id = ?",
            )
            .bind(db_addon.id)
            .fetch_one(&ctx.db)
            .await
            .unwrap()
        };

        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        let first = attempted_at().await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        assert_eq!(attempted_at().await, first, "a recent miss is not retried");

        let stale = Utc::now().naive_utc() - chrono::Duration::days(8);
        sqlx::query(
            "UPDATE opendal_files SET match_attempted_at = ? WHERE addon_id = ?",
        )
        .bind(stale)
        .bind(db_addon.id)
        .execute(&ctx.db)
        .await
        .unwrap();
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        assert!(attempted_at().await > stale, "an old miss is retried");
    }

    async fn scan_local(
        dir: &std::path::Path,
        media_kind: &str,
        extra: serde_json::Value,
    ) -> (
        AppContext,
        crate::integration_test::TestGuard,
        httpmock::MockServer,
        OpendalAddon,
        Addon,
    ) {
        let tmdb = tmdb_finding_nothing();
        let (ctx, guard) = test_server_with_tmdb(&tmdb).await;
        let mut cfg = fallback_cfg();
        if let (Some(cfg), Some(extra)) = (cfg.as_object_mut(), extra.as_object()) {
            cfg.extend(extra.clone());
        }
        let (addon, db_addon) = make_local_addon_with(&ctx, dir, media_kind, cfg).await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        (ctx, guard, tmdb, addon, db_addon)
    }

    async fn catalog_items(addon: &OpendalAddon, ctx: &AppContext) -> Vec<db::Media> {
        addon
            .catalog_stream(ctx, "files")
            .await
            .unwrap()
            .unwrap()
            .collect()
            .await
    }

    const SPORTARR_RACE_NFO: &[u8] =
        b"\xEF\xBB\xBF<?xml version=\"1.0\" encoding=\"utf-8\"?>
<episodedetails>
  <title>Singapore Grand Prix - Race</title>
  <showtitle>Formula 1</showtitle>
  <season>2026</season>
  <episode>91</episode>
  <aired>2026-10-04</aired>
  <plot>Round 18 at Marina Bay.</plot>
  <genre>Motorsport</genre>
  <uniqueid type=\"sportarr\" default=\"true\">ev-174552</uniqueid>
</episodedetails>";

    #[tokio::test]
    async fn kodi_sidecars_describe_an_unmatched_series() {
        let dir = tempfile::tempdir().unwrap();
        let race = "Formula 1/Season 2026/Formula 1 - S2026E91 - Singapore Grand Prix - Race - WEBDL-2160p";
        let race_mkv = format!("{race}.mkv");
        let race_nfo = format!("{race}.nfo");
        write_files(
            dir.path(),
            &[
                (race_mkv.as_str(), b"fake"),
                (race_nfo.as_str(), SPORTARR_RACE_NFO),
                (
                    "Formula 1/tvshow.nfo",
                    b"<tvshow><title>Formula 1</title><plot>The pinnacle of motorsport.</plot>\
                      <genre>Motorsport</genre><studio>FIA</studio>\
                      <uniqueid type=\"sportarr\">lg-1</uniqueid>\
                      <namedseason number=\"2026\">2026 World Championship</namedseason></tvshow>",
                ),
                // Numbered only by its NFO.
                ("Formula 1/Season 2026/Singapore Sprint.mkv", b"fake"),
                (
                    "Formula 1/Season 2026/Singapore Sprint.nfo",
                    b"<episodedetails><title>Sprint</title><season>2026</season><episode>89</episode></episodedetails>",
                ),
                // Numbered by nothing, so dropped.
                ("Formula 1/Season 2026/Paddock Walk.mkv", b"fake"),
            ],
        );
        let (ctx, _guard, _tmdb, addon, _db_addon) =
            scan_local(dir.path(), "episode", serde_json::json!({})).await;

        let items = catalog_items(&addon, &ctx).await;
        assert_eq!(items.len(), 1);
        let series = &items[0];
        assert_eq!(series.title, "Formula 1");
        assert_eq!(
            series
                .description
                .as_deref()
                .map(String::as_str),
            Some("The pinnacle of motorsport.")
        );
        let rel_kinds: Vec<(db::MediaKind, &str)> = series
            .relations
            .as_ref()
            .unwrap()
            .iter()
            .map(|(_, m)| {
                (
                    m.kind
                        .clone(),
                    m.title
                        .as_str(),
                )
            })
            .collect();
        assert_eq!(
            rel_kinds,
            vec![
                (db::MediaKind::Genre, "Motorsport"),
                (db::MediaKind::Studio, "FIA")
            ]
        );

        let series_patch = addon
            .meta_fetch(series, &ctx, &Default::default())
            .await
            .unwrap()
            .expect("series meta");
        assert_eq!(
            series_patch
                .description
                .as_deref()
                .map(String::as_str),
            Some("The pinnacle of motorsport.")
        );

        let seasons = addon
            .get_children(series, &ctx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(seasons.len(), 1);
        assert_eq!(seasons[0].title, "2026 World Championship");

        let episodes = addon
            .get_children(&seasons[0], &ctx)
            .await
            .unwrap()
            .unwrap();
        let numbered: Vec<(Option<i64>, &str)> = episodes
            .iter()
            .map(|e| {
                (
                    e.idx,
                    e.title
                        .as_str(),
                )
            })
            .collect();
        assert_eq!(
            numbered,
            vec![
                (Some(89), "Sprint"),
                (Some(91), "Singapore Grand Prix - Race")
            ]
        );
        let race_episode = &episodes[1];
        assert_eq!(
            race_episode
                .description
                .as_deref()
                .map(String::as_str),
            Some("Round 18 at Marina Bay.")
        );
        assert_eq!(
            race_episode.released_at,
            chrono::NaiveDate::from_ymd_opt(2026, 10, 4)
                .and_then(|d| d.and_hms_opt(0, 0, 0))
        );

        assert!(MetaAddon::supports(&addon, race_episode).await);
        let episode_patch = addon
            .meta_fetch(race_episode, &ctx, &Default::default())
            .await
            .unwrap()
            .expect("episode meta");
        assert_eq!(episode_patch.title, "Singapore Grand Prix - Race");
        let season_patch = addon
            .meta_fetch(&seasons[0], &ctx, &Default::default())
            .await
            .unwrap()
            .expect("season meta");
        assert_eq!(season_patch.title, "2026 World Championship");
    }

    /// Registers `db_addon` as a meta addon too, as a local addon with local
    /// metadata on is created, and reloads the addon service.
    async fn serve_local_meta(ctx: &AppContext, db_addon: &Addon) {
        sqlx::query("UPDATE addons SET resources = ? WHERE id = ?")
            .bind(r#"["stream","catalog","meta"]"#)
            .bind(db_addon.id)
            .execute(&ctx.db)
            .await
            .unwrap();
        ctx.addons
            .reload(&ctx.db, &ctx.config)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_refresh_keeps_the_season_name_from_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Show/Season 1/Show - S01E01.mkv", b"fake"),
                ("Show/Season 2/Show - S02E01.mkv", b"fake"),
                (
                    "Show/Season 1/season.nfo",
                    b"<season><title>The Beginning</title><seasonnumber>1</seasonnumber></season>",
                ),
            ],
        );
        let (ctx, _guard, _tmdb, addon, db_addon) =
            scan_local(dir.path(), "episode", serde_json::json!({})).await;
        serve_local_meta(&ctx, &db_addon).await;
        let mut series = catalog_items(&addon, &ctx)
            .await
            .remove(0);
        series
            .save(&ctx.db)
            .await
            .unwrap();

        ctx.addons
            .process_meta_batch(vec![series.clone()], &ctx, true, None)
            .await
            .unwrap();

        let seasons: Vec<(i64, String)> = sqlx::query_as(
            "SELECT idx, title FROM media WHERE kind = 'season' AND parent_id = ? ORDER BY idx",
        )
        .bind(series.id)
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        assert_eq!(
            seasons,
            [
                (1, "The Beginning".to_string()),
                (2, "Season 2".to_string())
            ]
        );
    }

    #[tokio::test]
    async fn a_rescan_lists_a_new_episode_of_a_local_series() {
        let dir = tempfile::tempdir().unwrap();
        write_files(dir.path(), &[("Show/Season 1/Show - S01E01.mkv", b"fake")]);
        let (ctx, _guard, _tmdb, addon, db_addon) =
            scan_local(dir.path(), "episode", serde_json::json!({})).await;
        serve_local_meta(&ctx, &db_addon).await;
        let mut series = catalog_items(&addon, &ctx)
            .await
            .remove(0);
        series
            .save(&ctx.db)
            .await
            .unwrap();
        ctx.addons
            .process_meta_batch(vec![series.clone()], &ctx, false, None)
            .await
            .unwrap();
        let episodes = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT idx FROM media WHERE kind = 'episode' AND grandparent_id = ? ORDER BY idx",
            )
            .bind(series.id)
            .fetch_all(&ctx.db)
            .await
            .unwrap()
        };
        assert_eq!(episodes().await, [1]);

        write_files(dir.path(), &[("Show/Season 1/Show - S01E02.mkv", b"fake")]);
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        assert_eq!(episodes().await, [1, 2]);
    }

    #[tokio::test]
    async fn sidecar_formats_read_only_their_own_files() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Show/Season 1/Show - S01E01.mkv", b"fake"),
                (
                    "Show/Season 1/season.nfo",
                    b"<season><title>The Beginning</title><seasonnumber>1</seasonnumber></season>",
                ),
                ("Show/Season 1/Bonus.mkv", b"fake"),
                ("Show/.plexmatch", b"Title: Plex Show\nep: S01E02: Season 1/Bonus.mkv\n"),
            ],
        );

        let (ctx, _guard, _tmdb, addon, _) = scan_local(
            dir.path(),
            "episode",
            serde_json::json!({ "sidecar_format": "jellyfin" }),
        )
        .await;
        let series = catalog_items(&addon, &ctx)
            .await
            .remove(0);
        assert_eq!(series.title, "Show");
        let seasons = addon
            .get_children(&series, &ctx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(seasons[0].title, "The Beginning");
        let episodes = addon
            .get_children(&seasons[0], &ctx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(episodes.len(), 1, "Jellyfin does not read .plexmatch");

        let (ctx, _guard, _tmdb, addon, _) = scan_local(
            dir.path(),
            "episode",
            serde_json::json!({ "sidecar_format": "plex" }),
        )
        .await;
        let series = catalog_items(&addon, &ctx)
            .await
            .remove(0);
        assert_eq!(series.title, "Plex Show");
        let seasons = addon
            .get_children(&series, &ctx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            seasons[0].title, "Season 1",
            "Plex does not read season.nfo"
        );
        let episodes: Vec<Option<i64>> = addon
            .get_children(&seasons[0], &ctx)
            .await
            .unwrap()
            .unwrap()
            .iter()
            .map(|e| e.idx)
            .collect();
        assert_eq!(episodes, vec![Some(1), Some(2)]);
    }

    #[tokio::test]
    async fn an_nfo_id_moves_an_unmatched_movie_to_its_imdb_id() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Films/Some Film.mkv", b"fake"),
                ("Films/Some Film.en.srt", b"sub"),
                (
                    "Films/Some Film.nfo",
                    b"<movie><title>Some Film</title></movie>",
                ),
                ("Films/Other Film.mkv", b"fake"),
            ],
        );
        let (ctx, _guard, _tmdb, addon, db_addon) =
            scan_local(dir.path(), "movie", serde_json::json!({})).await;
        let movie = catalog_items(&addon, &ctx)
            .await
            .into_iter()
            .find(|m| m.title == "Some Film")
            .unwrap();
        assert!(is_local_only(&movie));

        // An id added later is used even though the TMDB lookup is throttled.
        write_files(
            dir.path(),
            &[(
                "Films/Some Film.nfo",
                b"<movie><title>Some Film</title><imdbid>tt0111161</imdbid></movie>",
            )],
        );
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        let items = catalog_items(&addon, &ctx).await;
        let matched = items
            .iter()
            .find(|m| m.title == "Some Film")
            .unwrap();
        assert_eq!(
            matched
                .external_ids
                .imdb
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("tt0111161")
        );
        assert!(
            items
                .iter()
                .any(|m| m.title == "Other Film" && is_local_only(m)),
            "a movie without ids stays local"
        );
        let subs = addon
            .subtitle_fetch(matched, &SubtitleQuery::default(), &ctx.db)
            .await
            .unwrap();
        assert_eq!(subs.len(), 1, "the subtitle moves with its movie");
    }

    fn image_path(media: &db::Media, kind: db::ImageKind) -> Option<String> {
        media
            .images
            .get_path(kind)
            .map(str::to_string)
    }

    #[tokio::test]
    async fn movie_artwork_is_copied_into_the_local_art_store() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Films/Some Film.mkv", b"fake"),
                ("Films/Some Film-poster.jpg", b"poster-1"),
                ("Films/fanart.png", b"fanart"),
                (
                    "Films/Some Film.nfo",
                    b"<movie><title>Some Film</title>\
                      <thumb aspect=\"clearlogo\">https://img.example/logo.png</thumb>\
                      <thumb aspect=\"poster\">https://img.example/poster.jpg</thumb></movie>",
                ),
            ],
        );
        let (ctx, _guard, _tmdb, addon, db_addon) =
            scan_local(dir.path(), "movie", serde_json::json!({})).await;
        let art_dir = local_meta::local_art_dir(
            &ctx.config
                .data_dir,
        );

        let movie = catalog_items(&addon, &ctx)
            .await
            .remove(0);
        let poster = image_path(&movie, db::ImageKind::Primary).unwrap();
        assert!(
            poster.starts_with(
                art_dir
                    .to_str()
                    .unwrap()
            ),
            "{poster}"
        );
        assert_eq!(std::fs::read(&poster).unwrap(), b"poster-1");
        let fanart = image_path(&movie, db::ImageKind::Backdrop).unwrap();
        assert!(fanart.ends_with(".png"));
        assert_eq!(
            image_path(&movie, db::ImageKind::Logo).as_deref(),
            Some("https://img.example/logo.png"),
            "an NFO link fills a kind with no local file"
        );

        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        let again = catalog_items(&addon, &ctx)
            .await
            .remove(0);
        assert_eq!(image_path(&again, db::ImageKind::Primary).unwrap(), poster);

        // A changed poster is a new copy, so a new image row and tag.
        std::fs::write(
            dir.path()
                .join("Films/Some Film-poster.jpg"),
            b"poster-2 longer",
        )
        .unwrap();
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        let changed = catalog_items(&addon, &ctx)
            .await
            .remove(0);
        let new_poster = image_path(&changed, db::ImageKind::Primary).unwrap();
        assert_ne!(new_poster, poster);
        assert_eq!(std::fs::read(&new_poster).unwrap(), b"poster-2 longer");
    }

    #[tokio::test]
    async fn series_season_and_episode_artwork() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Show/Season 01/Show - S01E01.mkv", b"fake"),
                ("Show/Season 01/Show - S01E01-thumb.jpg", b"thumb"),
                ("Show/poster.jpg", b"series-poster"),
                ("Show/fanart.jpg", b"series-fanart"),
                ("Show/season01-poster.jpg", b"season-poster"),
            ],
        );
        let (ctx, _guard, _tmdb, addon, _) =
            scan_local(dir.path(), "episode", serde_json::json!({})).await;
        let read = |path: Option<String>| std::fs::read(path.unwrap()).unwrap();

        let series = catalog_items(&addon, &ctx)
            .await
            .remove(0);
        assert_eq!(
            read(image_path(&series, db::ImageKind::Primary)),
            b"series-poster"
        );
        assert_eq!(
            read(image_path(&series, db::ImageKind::Backdrop)),
            b"series-fanart"
        );

        let season = addon
            .get_children(&series, &ctx)
            .await
            .unwrap()
            .unwrap()
            .remove(0);
        assert_eq!(season.title, "Season 1");
        assert_eq!(
            read(image_path(&season, db::ImageKind::Primary)),
            b"season-poster"
        );
        let season_patch = addon
            .meta_fetch(&season, &ctx, &Default::default())
            .await
            .unwrap()
            .expect("season meta");
        assert_eq!(
            read(image_path(&season_patch, db::ImageKind::Primary)),
            b"season-poster"
        );

        let episode = addon
            .get_children(&season, &ctx)
            .await
            .unwrap()
            .unwrap()
            .remove(0);
        assert_eq!(read(image_path(&episode, db::ImageKind::Primary)), b"thumb");
    }

    #[tokio::test]
    async fn unused_artwork_copies_are_collected() {
        let tmdb = tmdb_finding_nothing();
        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;
        let art_dir = local_meta::local_art_dir(
            &ctx.config
                .data_dir,
        );
        std::fs::create_dir_all(&art_dir).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        let write = |name: &str, aged: bool| {
            let path = art_dir.join(name);
            std::fs::write(&path, b"x").unwrap();
            if aged {
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(old)
                    .unwrap();
            }
            path
        };
        let referenced = write("referenced.jpg", true);
        let stale = write("stale.jpg", true);
        let fresh = write("fresh.jpg", false);

        let media_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO media (id, title, kind, created_at, updated_at) \
             VALUES (?, 'stub', 'movie', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        )
        .bind(media_id)
        .execute(&ctx.db)
        .await
        .unwrap();
        db::MediaImage::save(
            &ctx.db,
            media_id,
            db::ImageKind::Primary,
            referenced
                .to_str()
                .unwrap(),
            None,
            None,
        )
        .await
        .unwrap();

        let deleted = local_meta::collect_art_garbage(
            &ctx.db,
            &ctx.config
                .data_dir,
        )
        .await
        .unwrap();
        assert_eq!(deleted, 1);
        assert!(referenced.exists());
        assert!(!stale.exists());
        assert!(
            fresh.exists(),
            "a copy a running scan may have just made is kept"
        );
    }

    #[tokio::test]
    async fn local_metadata_adds_the_meta_resource() {
        let dir = tempfile::tempdir().unwrap();
        let tmdb = tmdb_finding_nothing();
        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;
        for (cfg, expected) in [(serde_json::json!({}), false), (fallback_cfg(), true)]
        {
            let (addon, _) =
                make_local_addon_with(&ctx, dir.path(), "movie", cfg).await;
            let (resources, _) = addon
                .available_info()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                resources
                    .iter()
                    .any(|r| r.name == ResourceType::Meta),
                expected
            );
        }
    }

    #[tokio::test]
    async fn turning_local_metadata_off_drops_unmatched_files() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[("Home Videos/Birthday Party 2026.mkv", b"fake")],
        );
        let tmdb = tmdb_finding_nothing();
        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;
        let (addon, mut db_addon) =
            make_local_addon_with(&ctx, dir.path(), "movie", fallback_cfg()).await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        assert_eq!(file_count(&ctx, db_addon.id).await, 1);

        let mut cfg = db_addon
            .preset
            .config
            .expose()
            .clone();
        cfg["local_metadata"] = serde_json::json!("off");
        db_addon
            .preset
            .config = cfg.into();
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        assert_eq!(file_count(&ctx, db_addon.id).await, 0);
    }

    #[tokio::test]
    async fn prefer_mode_describes_matched_files_too() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                (
                    "Films/The Shawshank Redemption (1994) [imdbid-tt0111161]/The Shawshank Redemption (1994).mkv",
                    b"fake",
                ),
                (
                    "Films/The Shawshank Redemption (1994) [imdbid-tt0111161]/movie.nfo",
                    b"<movie><title>Shawshank (Director's Notes)</title><plot>Curated.</plot></movie>",
                ),
            ],
        );
        let (ctx, _guard, _tmdb, addon, mut db_addon) = scan_local(
            dir.path(),
            "movie",
            serde_json::json!({ "local_metadata": "prefer" }),
        )
        .await;
        let movie = db::Media {
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt0111161".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(MetaAddon::supports(&addon, &movie).await);
        let patch = addon
            .meta_fetch(&movie, &ctx, &Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(patch.title, "Shawshank (Director's Notes)");
        assert_eq!(
            patch
                .description
                .as_deref()
                .map(String::as_str),
            Some("Curated.")
        );
        assert!(
            patch
                .external_ids
                .imdb
                .is_none(),
            "ids are never overridden"
        );
        let other = db::Media {
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt0068646".to_string()).ok(),
                ..Default::default()
            },
            ..movie.clone()
        };
        assert!(
            addon
                .meta_fetch(&other, &ctx, &Default::default())
                .await
                .unwrap()
                .is_none(),
            "a movie this addon has no files for gets nothing"
        );

        // Back in fallback mode, matched files lose their sidecar metadata.
        let mut cfg = db_addon
            .preset
            .config
            .expose()
            .clone();
        cfg["local_metadata"] = serde_json::json!("fallback");
        db_addon
            .preset
            .config = cfg.into();
        let addon = OpendalAddon {
            local_mode: LocalMetadataMode::Fallback,
            ..addon
        };
        assert!(!MetaAddon::supports(&addon, &movie).await);
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        let stored: Option<String> = sqlx::query_scalar(
            "SELECT local_meta FROM opendal_files WHERE addon_id = ?",
        )
        .bind(db_addon.id)
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert_eq!(stored, None);
    }

    /// A one-second MP4 with format tags and a JPEG cover; false without
    /// ffmpeg.
    fn make_tagged_mp4(path: &std::path::Path, cover: &[u8]) -> bool {
        let ffmpeg = std::env::var("FFMPEG_PATH").unwrap_or_else(|_| "ffmpeg".into());
        let cover_path = path.with_extension("cover.jpg");
        let plain = path.with_extension("plain.mp4");
        std::fs::write(&cover_path, cover).unwrap();
        let ok = make_probeable_mp4(&plain)
            && std::process::Command::new(&ffmpeg)
                .args(["-v", "error", "-y", "-i"])
                .arg(&plain)
                .arg("-i")
                .arg(&cover_path)
                .args([
                    "-map",
                    "0",
                    "-map",
                    "1",
                    "-c",
                    "copy",
                    "-disposition:v:1",
                    "attached_pic",
                    "-metadata",
                    "title=Monaco Grand Prix",
                    "-metadata",
                    "synopsis=Race day.",
                    "-metadata",
                    "date=2026-06-07",
                    "-metadata",
                    "genre=Motorsport",
                ])
                .arg(path)
                .status()
                .is_ok_and(|s| s.success());
        let _ = std::fs::remove_file(&cover_path);
        let _ = std::fs::remove_file(&plain);
        ok
    }

    #[tokio::test]
    async fn embedded_tags_and_cover_describe_an_unmatched_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(
            dir.path()
                .join("Recordings"),
        )
        .unwrap();
        // A real JPEG, so ffmpeg accepts it as a cover.
        let cover_src = dir
            .path()
            .join("src.jpg");
        let made_cover = std::process::Command::new(
            std::env::var("FFMPEG_PATH").unwrap_or_else(|_| "ffmpeg".into()),
        )
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=red:s=32x48",
            "-frames:v",
            "1",
            "-y",
        ])
        .arg(&cover_src)
        .status()
        .is_ok_and(|s| s.success());
        if !made_cover {
            eprintln!("ffmpeg not available, skipping");
            return;
        }
        let cover = std::fs::read(&cover_src).unwrap();
        std::fs::remove_file(&cover_src).unwrap();
        let video = dir
            .path()
            .join("Recordings/Some Recording.mp4");
        if !make_tagged_mp4(&video, &cover) {
            eprintln!("ffmpeg not available, skipping");
            return;
        }

        let (ctx, _guard, _tmdb, addon, db_addon) = scan_local(
            dir.path(),
            "movie",
            serde_json::json!({ "embedded_metadata": true }),
        )
        .await;
        let movie = catalog_items(&addon, &ctx)
            .await
            .remove(0);
        assert!(is_local_only(&movie));
        assert_eq!(movie.title, "Monaco Grand Prix");
        assert_eq!(
            movie
                .description
                .as_deref()
                .map(String::as_str),
            Some("Race day.")
        );
        assert_eq!(
            movie.released_at,
            chrono::NaiveDate::from_ymd_opt(2026, 6, 7)
                .and_then(|d| d.and_hms_opt(0, 0, 0))
        );
        let poster = image_path(&movie, db::ImageKind::Primary).unwrap();
        assert!(
            poster.starts_with(
                local_meta::local_art_dir(
                    &ctx.config
                        .data_dir
                )
                .to_str()
                .unwrap()
            ),
            "{poster}"
        );
        assert_eq!(std::fs::read(&poster).unwrap(), cover);
        assert!(
            sqlx::query_scalar::<_, bool>(
                "SELECT probe_data IS NOT NULL FROM opendal_files WHERE addon_id = ?"
            )
            .bind(db_addon.id)
            .fetch_one(&ctx.db)
            .await
            .unwrap(),
            "embedded metadata probes the file even with probing on scan off"
        );

        // A sidecar beats the tags field by field.
        write_files(
            dir.path(),
            &[(
                "Recordings/Some Recording.nfo",
                b"<movie><title>Monaco GP - Race</title></movie>",
            )],
        );
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        let movie = catalog_items(&addon, &ctx)
            .await
            .remove(0);
        assert_eq!(movie.title, "Monaco GP - Race");
        assert_eq!(
            movie
                .description
                .as_deref()
                .map(String::as_str),
            Some("Race day.")
        );
        let patch = addon
            .meta_fetch(&movie, &ctx, &Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(image_path(&patch, db::ImageKind::Primary), Some(poster));

        // With the option off, the tags are no longer used.
        let addon = OpendalAddon {
            embedded: false,
            ..addon
        };
        let movie = catalog_items(&addon, &ctx)
            .await
            .remove(0);
        assert_eq!(movie.description, None, "the NFO has no plot of its own");
    }

    #[tokio::test]
    async fn a_movie_sharing_a_series_root_is_not_searched_as_a_series() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("The Matrix (1999).mkv", b"fake"),
                ("Formula 1/Season 2026/Singapore Sprint.mkv", b"fake"),
                (
                    "Formula 1/Season 2026/Singapore Sprint.nfo",
                    b"<episodedetails><title>Sprint</title><season>2026</season><episode>89</episode></episodedetails>",
                ),
            ],
        );
        let tmdb = httpmock::MockServer::start();
        let search = tmdb.mock(|when, then| {
            when.path("/search/tv");
            then.status(200)
                .json_body(serde_json::json!({
                    "results": [{"id": 603, "name": "The Matrix"}]
                }));
        });
        mock_tv_series(&tmdb, 603, "tt0133093");
        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;
        let (addon, db_addon) =
            make_local_addon_with(&ctx, dir.path(), "episode", fallback_cfg()).await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        search.assert_hits(0);
        let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT name, imdb_id, local_key FROM opendal_files WHERE addon_id = ?",
        )
        .bind(db_addon.id)
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "the movie is dropped: {rows:?}");
        assert_eq!(rows[0].0, "Singapore Sprint.mkv");
        assert_eq!(rows[0].1, None);
        assert!(
            rows[0]
                .2
                .is_some()
        );
    }

    #[test]
    fn only_local_video_libraries_read_local_metadata() {
        let cfg = fallback_cfg();
        assert_eq!(
            LocalMetadataMode::for_addon(true, OpendalKind::Episode, &cfg),
            LocalMetadataMode::Fallback
        );
        assert_eq!(
            LocalMetadataMode::for_addon(false, OpendalKind::Episode, &cfg),
            LocalMetadataMode::Off
        );
        assert_eq!(
            LocalMetadataMode::for_addon(true, OpendalKind::Track, &cfg),
            LocalMetadataMode::Off
        );
        let webdav_options: Vec<String> = OpendalWebdavPreset
            .metadata()
            .options
            .into_iter()
            .map(|o| o.id)
            .collect();
        assert!(!webdav_options.contains(&"local_metadata".to_string()));
    }

    #[test]
    fn year_seasons_and_air_dates_number_an_episode() {
        for name in [
            "Formula 1 - S2026E91 - Race.mkv",
            "The Daily Show 2026-10-22.mkv",
        ] {
            assert!(!is_other_kind(OpendalKind::Episode, name), "{name}");
        }
        assert!(is_other_kind(
            OpendalKind::Movie,
            "Formula 1 - S2026E91 - Race.mkv"
        ));
        assert!(!is_other_kind(OpendalKind::Movie, "The Matrix (1999).mkv"));
    }

    #[tokio::test]
    async fn an_off_provider_nfo_undoes_a_title_search_match() {
        let dir = tempfile::tempdir().unwrap();
        let race = "Formula 1/Season 2026/Formula 1 - S2026E91 - Singapore Grand Prix - Race - WEBDL-2160p";
        write_files(
            dir.path(),
            &[
                (
                    "Formula 1/tvshow.nfo",
                    b"<tvshow><title>Formula 1</title><plot>The pinnacle of motorsport.</plot>\
                      <uniqueid type=\"sportarr\" default=\"true\">lg-4370</uniqueid></tvshow>",
                ),
                (&format!("{race}.mkv"), b"fake"),
                (&format!("{race}.nfo"), SPORTARR_RACE_NFO),
                (&format!("{race}.en.srt"), b"sub"),
                ("Bleach/Season 01/Bleach.S01E01.mkv", b"fake"),
                (
                    "Bleach/Season 01/Bleach.S01E01.nfo",
                    b"<episodedetails><uniqueid type=\"sonarr\">9</uniqueid>\
                      <uniqueid type=\"tvdb\">123</uniqueid></episodedetails>",
                ),
            ],
        );
        let tmdb = httpmock::MockServer::start();
        let f1_search = tmdb.mock(|when, then| {
            when.path("/search/tv")
                .query_param("query", "Formula 1");
            then.status(200)
                .json_body(serde_json::json!({
                    "results": [{"id": 89523, "name": "Formula 1: Drive to Survive"}]
                }));
        });
        tmdb.mock(|when, then| {
            when.path("/search/tv")
                .query_param("query", "Bleach");
            then.status(200)
                .json_body(serde_json::json!({
                    "results": [{"id": 30984, "name": "Bleach"}]
                }));
        });
        mock_tv_series(&tmdb, 89523, "tt8289930");
        mock_tv_series(&tmdb, 30984, "tt0434665");
        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;

        // Indexed before local metadata was turned on: the title search
        // matched the wrong show.
        let (addon, mut db_addon) =
            make_local_addon_with(&ctx, dir.path(), "episode", serde_json::json!({}))
                .await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        let imdb_of = |kind: &'static str, like: &'static str| {
            let db = ctx
                .db
                .clone();
            let addon_id = db_addon.id;
            async move {
                sqlx::query_as::<_, (Option<String>, Option<String>)>(
                    "SELECT imdb_id, local_key FROM opendal_files \
                     WHERE addon_id = ? AND media_kind = ? AND path LIKE ?",
                )
                .bind(addon_id)
                .bind(kind)
                .bind(like)
                .fetch_one(&db)
                .await
                .unwrap()
            }
        };
        assert_eq!(
            imdb_of("episode", "%Formula 1%")
                .await
                .0
                .as_deref(),
            Some("tt8289930")
        );
        let searches = f1_search.hits();

        let mut cfg = db_addon
            .preset
            .config
            .expose()
            .clone();
        cfg["local_metadata"] = serde_json::json!("fallback");
        db_addon
            .preset
            .config = cfg.into();
        let addon = OpendalAddon {
            local_mode: LocalMetadataMode::Fallback,
            ..addon
        };
        for _ in 0..2 {
            addon
                .refresh_index(&ctx, &db_addon, noop_progress())
                .await
                .unwrap();
            let (imdb, key) = imdb_of("episode", "%Formula 1%").await;
            assert_eq!(imdb, None);
            let key = key.unwrap();
            assert_eq!(
                imdb_of("subtitle", "%Formula 1%")
                    .await
                    .1
                    .as_deref(),
                Some(key.as_str()),
                "the subtitle moves with its episode"
            );
            assert_eq!(
                imdb_of("episode", "%Bleach%")
                    .await
                    .0
                    .as_deref(),
                Some("tt0434665"),
                "an NFO with provider ids keeps its match"
            );
        }
        assert_eq!(
            f1_search.hits(),
            searches,
            "the moved file is not searched again within the retry interval"
        );

        let series = catalog_items(&addon, &ctx)
            .await
            .into_iter()
            .find(|m| is_local_only(m))
            .unwrap();
        assert_eq!(series.title, "Formula 1");
        assert_eq!(
            series
                .description
                .as_deref()
                .map(String::as_str),
            Some("The pinnacle of motorsport.")
        );
    }

    #[tokio::test]
    async fn local_items_always_carry_a_release_date() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Home Videos/Birthday Party.mkv", b"fake"),
                (
                    "Formula 1/Season 2026/Formula 1 - S2026E91 - Singapore Grand Prix - Race.mkv",
                    b"fake",
                ),
                (
                    "Formula 1/Season 2026/Formula 1 - S2026E91 - Singapore Grand Prix - Race.nfo",
                    SPORTARR_RACE_NFO,
                ),
                (
                    "Formula 1/Season 2026/Formula 1 - S2026E92 - Abu Dhabi Grand Prix - Race.mkv",
                    b"fake",
                ),
            ],
        );
        let (ctx, _guard, _tmdb, movies, _) =
            scan_local(dir.path(), "movie", serde_json::json!({})).await;
        let video = catalog_items(&movies, &ctx)
            .await
            .into_iter()
            .find(|m| {
                m.title
                    .contains("Birthday")
            })
            .unwrap();
        assert_eq!(video.released_at, None);
        assert!(
            video
                .digital_released_at
                .is_some(),
            "an undated file is available now"
        );

        let (ctx, _guard, _tmdb, shows, _) =
            scan_local(dir.path(), "episode", serde_json::json!({})).await;
        let aired = chrono::NaiveDate::from_ymd_opt(2026, 10, 4)
            .and_then(|d| d.and_hms_opt(0, 0, 0));
        let series = catalog_items(&shows, &ctx)
            .await
            .into_iter()
            .find(|m| m.title == "Formula 1")
            .unwrap();
        assert_eq!(series.released_at, aired, "the earliest episode's date");
        assert_eq!(series.digital_released_at, aired);
        let seasons = shows
            .get_children(&series, &ctx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(seasons[0].released_at, aired);
        let episodes = shows
            .get_children(&seasons[0], &ctx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(episodes.len(), 2);
        assert_eq!(episodes[0].digital_released_at, aired);
        assert!(
            episodes[1]
                .digital_released_at
                .is_some()
        );
    }

    #[test]
    fn air_dates_in_daily_show_names() {
        assert_eq!(
            air_date_in(
                "Match of the Day - 2026-10-11 - MOTD - 11th of October 2026 - S2026E12 - HDTV-1080p"
            ),
            chrono::NaiveDate::from_ymd_opt(2026, 10, 11)
        );
        assert_eq!(
            air_date_in("The.Daily.Show.2026.03.05.720p"),
            chrono::NaiveDate::from_ymd_opt(2026, 3, 5)
        );
        assert_eq!(air_date_in("Show - S01E02 - Pilot"), None);
        assert_eq!(
            air_date_in("Show 12026-10-11"),
            None,
            "not part of a longer number"
        );
        assert_eq!(air_date_in("Show - 2026-13-40"), None);
    }

    #[tokio::test]
    async fn daily_show_files_take_tmdb_numbers_by_air_date() {
        let dir = tempfile::tempdir().unwrap();
        let season = "Match of the Day (1964) [tvdbid-109411]/Season 2026";
        write_files(
            dir.path(),
            &[
                (
                    &format!(
                        "{season}/Match of the Day - 2026-10-10 - MOTD - 10th of October 2026 - S63E11 - HDTV-1080p.mkv"
                    ),
                    b"fake",
                ),
                (
                    &format!(
                        "{season}/Match of the Day - 2026-10-11 - MOTD - 11th of October 2026 - S2026E12 - HDTV-1080p.mkv"
                    ),
                    b"fake",
                ),
                (
                    &format!(
                        "{season}/Match of the Day - 2026-10-11 - MOTD - 11th of October 2026 - S2026E12 - HDTV-1080p.en.srt"
                    ),
                    b"sub",
                ),
                // Two TMDB episodes aired that day: the file's own numbers stay.
                (
                    &format!(
                        "{season}/Match of the Day - 2026-08-01 - Double Bill - S2026E01 - HDTV-1080p.mkv"
                    ),
                    b"fake",
                ),
                // Last season's final show, before season 63 started.
                (
                    &format!(
                        "{season}/Match of the Day - 2026-05-24 - Final Day - S2025E38 - HDTV-1080p.mkv"
                    ),
                    b"fake",
                ),
            ],
        );
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path_contains("/find/");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [{"id": 224, "name": "Match of the Day"}],
                    "movie_results": []
                }));
        });
        tmdb.mock(|when, then| {
            when.path("/tv/224");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 224,
                    "name": "Match of the Day",
                    "external_ids": { "imdb_id": "tt0135733" },
                    "seasons": [
                        {"id": 1, "name": "Season 62", "season_number": 62, "air_date": "2025-08-16"},
                        {"id": 2, "name": "Season 63", "season_number": 63, "air_date": "2026-08-01"},
                        {"id": 3, "name": "Season 64", "season_number": 64, "air_date": "2027-08-14"}
                    ]
                }));
        });
        let episode = |n: i64, date: &str| serde_json::json!({"id": n, "name": "", "episode_number": n, "season_number": 0, "air_date": date});
        tmdb.mock(|when, then| {
            when.path("/tv/224/season/63");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 2, "name": "Season 63", "season_number": 63,
                    "episodes": [
                        episode(1, "2026-08-01"), episode(2, "2026-08-01"),
                        episode(11, "2026-10-10"), episode(12, "2026-10-11")
                    ]
                }));
        });
        tmdb.mock(|when, then| {
            when.path("/tv/224/season/62");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 1, "name": "Season 62", "season_number": 62,
                    "episodes": [episode(38, "2026-05-24")]
                }));
        });
        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;
        let (addon, db_addon) =
            make_local_addon_with(&ctx, dir.path(), "episode", serde_json::json!({}))
                .await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();
        let rows: Vec<(String, String, Option<String>, Option<i64>, Option<i64>)> =
            sqlx::query_as(
                "SELECT media_kind, name, imdb_id, season, episode FROM opendal_files \
             WHERE addon_id = ? ORDER BY name",
            )
            .bind(db_addon.id)
            .fetch_all(&ctx.db)
            .await
            .unwrap();
        let numbers = |needle: &str, kind: &str| {
            rows.iter()
                .find(|r| {
                    r.0 == kind
                        && r.1
                            .contains(needle)
                })
                .map(|r| (r.2.clone(), r.3, r.4))
                .unwrap()
        };
        let motd = Some("tt0135733".to_string());
        assert_eq!(
            numbers("2026-10-10", "episode"),
            (motd.clone(), Some(63), Some(11))
        );
        assert_eq!(
            numbers("2026-10-11", "episode"),
            (motd.clone(), Some(63), Some(12))
        );
        assert_eq!(
            numbers("2026-10-11", "subtitle"),
            (motd.clone(), Some(63), Some(12)),
            "the subtitle follows its episode"
        );
        assert_eq!(
            numbers("2026-08-01", "episode"),
            (motd.clone(), Some(2026), Some(1))
        );
        assert_eq!(numbers("2026-05-24", "episode"), (motd, Some(62), Some(38)));
    }
}
