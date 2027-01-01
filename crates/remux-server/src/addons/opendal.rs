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
    IndexAddon, MediaKind, ProgressReporter, ResourceType, StreamAddon, SubtitleAddon,
    SubtitleInfo, SubtitleQuery, TreeAddon,
};
use crate::{
    AppContext, addons::Addon, common, db, sdks, services::MediaResolveService,
    tasks::LibraryChange,
};

mod local;
mod tags;
pub(crate) use local::is_local_only;
use tags::SongTags;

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
                local::option(),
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
            media_kind,
            local_metadata: local::enabled(cfg, media_kind),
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
            media_kind,
            local_metadata: false,
        });
        Ok(AddonCapabilities {
            kind: Some(addon.clone()),
            catalog: Some(addon.clone()),
            stream: Some(addon.clone()),
            tree: Some(addon.clone()),
            index: Some(addon.clone()),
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
    /// Unmatched files are listed under a local identity.
    local_metadata: bool,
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
        if self.local_metadata {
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

        let mut items: Vec<db::Media> = match self.media_kind {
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
                    tags: Option<sqlx::types::Json<SongTags>>,
                }
                let files: Vec<FileRow> = sqlx::query_as(
                    "SELECT path, title, track_number, artist, album, disc_number, tags FROM opendal_files \
                     WHERE addon_id = ? AND media_kind = 'track' ORDER BY artist, album, \
                     COALESCE(tags ->> '$.disc', disc_number), COALESCE(tags ->> '$.track', track_number)",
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
                    // The tags only change what is shown. Artist, album and all ids
                    // come from the folders.
                    let no_tags = SongTags::default();
                    let tags = f
                        .tags
                        .as_ref()
                        .map_or(&no_tags, |t| &t.0);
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
                        title: tags.title_or(
                            f.title
                                .as_deref()
                                .unwrap_or_default(),
                        ),
                        kind: db::MediaKind::Track,
                        idx: tags
                            .track
                            .or(f.track_number),
                        parent_idx: tags
                            .disc
                            .or(f.disc_number),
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
                .collect()
            }
        };
        items.extend(
            self.local_catalog_items(ctx)
                .await?,
        );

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
        let change = self
            .local_rescan(ctx, scan_addon(ctx, &tmdb, addon))
            .await?;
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
                        .map_or(false, |gp| {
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
            let Some((column, imdb_id)) = media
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
                 AND {column} = ? AND season = ? AND episode = ?",
            ))
            .bind(self.addon_id)
            .bind(imdb_id)
            .bind(season)
            .bind(episode)
            .fetch_all(db)
            .await?
        } else {
            let Some((column, imdb_id)) = self.files_key(media) else {
                return Ok(vec![]);
            };
            sqlx::query_as(&format!(
                "SELECT path, name, title, imdb_id, season, episode, track_number, year, size \
                 FROM opendal_files \
                 WHERE addon_id = ? AND media_kind = 'subtitle' AND {column} = ?",
            ))
            .bind(self.addon_id)
            .bind(imdb_id)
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
                        .map_or(false, |gp| {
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
            let imdb_id = if self.media_kind == OpendalKind::Episode {
                media
                    .grandparent
                    .as_deref()
                    .and_then(|gp| self.files_key(gp))
            } else {
                self.files_key(media)
            };
            let (column, imdb_id) = match imdb_id {
                Some(id) => id,
                None => return Ok(vec![]),
            };
            sqlx::query_as(&format!(
                "SELECT path, name, title, imdb_id, season, episode, track_number, year, size, probe_data \
                 FROM opendal_files \
                 WHERE addon_id = ? AND media_kind = ? AND {column} = ?",
            ))
            .bind(self.addon_id)
            .bind(self.media_kind.as_ref())
            .bind(imdb_id)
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
                let Some(imdb_id) = root
                    .external_ids
                    .imdb
                    .as_deref()
                else {
                    return self
                        .local_seasons(root, ctx)
                        .await;
                };
                let season_nums: Vec<i64> = sqlx::query_scalar(
                    "SELECT DISTINCT season FROM opendal_files \
                     WHERE addon_id = ? AND media_kind = 'episode' \
                       AND imdb_id = ? AND season IS NOT NULL \
                     ORDER BY season",
                )
                .bind(self.addon_id)
                .bind(imdb_id)
                .fetch_all(&ctx.db)
                .await?;

                if season_nums.is_empty() {
                    return Ok(None);
                }

                let gp_box = Some(Arc::new(root.clone()));
                let seasons = season_nums
                    .into_iter()
                    .map(|s| db::Media {
                        id: common::get_stable_uuid(format!(
                            "season:{}:{}",
                            imdb_id, s
                        )),
                        title: crate::addons::season_title(s),
                        kind: db::MediaKind::Season,
                        parent_id: Some(root.id),
                        grandparent_id: Some(root.id),
                        idx: Some(s),
                        parent_idx: Some(s),
                        grandparent: gp_box.clone(),
                        ..Default::default()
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
                let Some(series_imdb) = gp
                    .external_ids
                    .imdb
                    .as_deref()
                else {
                    return self
                        .local_episodes(root, &gp, ctx)
                        .await;
                };
                let Some(season_num) = root.idx else {
                    return Ok(None);
                };
                let series_id = root
                    .parent_id
                    .unwrap_or(root.id);

                let files: Vec<OpendalFile> = sqlx::query_as(
                    "SELECT path, name, title, imdb_id, season, episode, \
                            track_number, year, size \
                     FROM opendal_files \
                     WHERE addon_id = ? AND media_kind = 'episode' \
                       AND imdb_id = ? AND season = ? \
                     ORDER BY episode",
                )
                .bind(self.addon_id)
                .bind(series_imdb)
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
                        Some(db::Media {
                            id: common::get_stable_uuid(format!(
                                "episode:{}:{}:{}",
                                series_imdb, season_num, ep_num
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
                        })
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
/// catalog); a movie addon leaves out a file with both (an episode).
fn is_other_kind(media_kind: OpendalKind, folders: &str, stem: &str) -> bool {
    match media_kind {
        OpendalKind::Episode => {
            let parsed = parse_path(media_kind, folders, stem);
            parsed
                .season()
                .is_none()
                && parsed
                    .episode()
                    .is_none()
        }
        OpendalKind::Movie => {
            let parsed = parse_path(media_kind, folders, stem);
            parsed
                .season()
                .is_some()
                && parsed
                    .episode()
                    .is_some()
        }
        OpendalKind::Track | OpendalKind::Subtitle => false,
    }
}

/// Whether hunch calls a video a trailer, clip or sample, like `Night Ferry Official
/// Trailer`. It has the movie's title, so it would be listed as the movie.
///
/// Not every extra: hunch also calls a show's specials so.
fn is_trailer_or_sample(media_kind: OpendalKind, folders: &str, stem: &str) -> bool {
    if !matches!(media_kind, OpendalKind::Movie | OpendalKind::Episode) {
        return false;
    }
    let parsed = parse_path(media_kind, folders, stem);
    parsed.is_extra()
        && parsed
            .other()
            .iter()
            .any(|what| matches!(*what, "Trailer" | "Clip" | "Sample"))
}

/// Read a video's or subtitle's name together with its folders if they say what
/// it is: `Show/Season 1/03`, `Movie (2017)/movie`.
///
/// This sorts files. It doesn't tell hunch the addon's kind, because in a root that a
/// movie and a series addon share, each would then claim files of the other:
/// `Dark Harbor 205` as a movie, `Night Ferry 2` as an episode.
fn parse_path(
    media_kind: OpendalKind,
    folders: &str,
    stem: &str,
) -> hunch::HunchResult {
    parse_path_with(media_kind, folders, stem, |name| common::hunch().run(name))
}

/// Like [`parse_path`], but hunch is told what the addon holds, unless the file is of the
/// other kind: `Night Ferry 13` is a movie called that, not episode 13 of "Night Ferry".
fn parse_as_kind(
    media_kind: OpendalKind,
    folders: &str,
    stem: &str,
) -> hunch::HunchResult {
    let media_type = match media_kind {
        _ if is_other_kind(media_kind, folders, stem) => None,
        OpendalKind::Movie => Some(hunch::MediaType::Movie),
        OpendalKind::Episode => Some(hunch::MediaType::Episode),
        OpendalKind::Track | OpendalKind::Subtitle => None,
    };
    let Some(media_type) = media_type else {
        return parse_path(media_kind, folders, stem);
    };
    parse_path_with(media_kind, folders, stem, |name| {
        common::hunch().run_as(name, media_type)
    })
}

fn parse_path_with(
    media_kind: OpendalKind,
    folders: &str,
    stem: &str,
    parse: impl Fn(&str) -> hunch::HunchResult,
) -> hunch::HunchResult {
    static YEAR: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"[(\[](19|20)\d{2}[)\]]").expect("valid regex")
    });
    let path = parse(format!("{folders}/{stem}").trim_start_matches('/'));
    let has_season = path
        .season()
        .is_some();
    let has_episode = path
        .episode()
        .is_some();
    // A movie's own folder has its title, and the year in brackets. Any other, like
    // `Marvel/` or `Added 2024/`, could find another movie, and a wrong match stays.
    let is_movie_folder =
        |folder: &str| YEAR.is_match(folder) && parse(folder).title() == path.title();
    let use_folders = match media_kind {
        // A season folder alone doesn't make a file an episode.
        OpendalKind::Episode => has_episode,
        // With both numbers it is an episode, which a movie addon leaves out.
        _ if has_season || has_episode => has_season && has_episode,
        _ => folders
            .split('/')
            .any(is_movie_folder),
    };
    if use_folders { path } else { parse(stem) }
}

/// Read the name of a series folder. hunch takes `Show (2017) [FLAC]` for an album, which
/// has no title, so it is told then that this is a show. Only then, because it would also
/// take the 1 in `Formula 1` for an episode.
fn parse_series_folder(folder: &str) -> hunch::HunchResult {
    let parsed = common::hunch().run(folder);
    if parsed
        .title()
        .is_some()
    {
        parsed
    } else {
        common::hunch().run_as(folder, hunch::MediaType::Episode)
    }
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

/// `rel_path` without the configured directory it was listed from. A path that is itself
/// configured keeps its file name.
fn path_in_scan_dir<'a>(rel_path: &'a str, scan_dir: &str) -> &'a str {
    let rel = rel_path.trim_matches('/');
    let base = scan_dir.trim_matches('/');
    if rel == base {
        return rel
            .rsplit('/')
            .next()
            .unwrap_or(rel);
    }
    rel.strip_prefix(base)
        .map(|r| r.trim_start_matches('/'))
        .unwrap_or(rel)
}

/// What the path of a music file says about the song.
#[derive(Debug, PartialEq)]
struct Song {
    title: String,
    track: Option<i64>,
    disc: Option<i64>,
    artist: Option<String>,
    album: Option<String>,
}

/// Read a song's name with its folders, like `Artist/Album/1-04 Song (Live).flac`. The
/// folder names are the source of truth for artist and album, see [`music_layout`]. hunch
/// reads the rest, and needs the folders to know that it is a song. For title, track and
/// disc this is the fallback for a file without [`SongTags`].
fn parse_song(rel_path: &str, scan_dir: &str) -> Song {
    static LEADING_NUMBER: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| {
            Regex::new(r"^(\d{1,3})[.\s\-_\[\]]+(.+)$").expect("valid regex")
        });
    let (artist, album, folder_disc) = music_layout(rel_path, scan_dir);
    let path = path_in_scan_dir(rel_path, scan_dir);
    let stem = std::path::Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(path);
    let parsed = common::hunch().run_as(path, hunch::MediaType::Music);

    let shown = artist
        .as_deref()
        .or(album.as_deref())
        .unwrap_or_default();
    let mut title = match (parsed.artist(), parsed.title()) {
        // An artist that only the file names, as on a compilation, would be lost.
        (Some(by), Some(title)) if has_words(stem, by) && !has_words(shown, by) => {
            format!("{by} - {title}")
        }
        (_, title) => title
            .unwrap_or(stem)
            .to_string(),
    };
    let mut track = parsed
        .track()
        .map(i64::from);
    // hunch leaves the 7 in `7 Night Ferry`, because a title can start with a number, too.
    // Mostly it is the track.
    if track.is_none()
        && let Some(c) = LEADING_NUMBER.captures(&title)
    {
        track = c[1]
            .parse()
            .ok();
        title = c[2].to_string();
    }
    Song {
        title,
        track,
        disc: folder_disc.or(parsed
            .disc()
            .map(i64::from)),
        artist,
        album,
    }
}

/// Whether `text` has all of `words` in a row, whatever stands between them.
fn has_words(text: &str, words: &str) -> bool {
    let plain = |s: &str| {
        let words: Vec<String> = s
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
        format!(" {} ", words.join(" "))
    };
    plain(text).contains(&plain(words))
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
    let mut dirs: Vec<&str> = path_in_scan_dir(rel_path, scan_dir)
        .split('/')
        .filter(|c| !c.is_empty())
        .collect();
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
/// same relative folder under two scan roots stays distinct; `folders` is without that root.
struct PendingSub {
    dir: String,
    folders: String,
    path: String,
    name: String,
}

/// What the scan knows about an identified video, to hand on to its subtitles.
struct IndexedVideo {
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

    info!(addon = %addon.name, kind = %addon.preset.kind, media_kind = %media_kind, "opendal: scanning");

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
    let mut other_kind = 0usize;

    // Songs are always read, for their tags; videos only when asked to.
    let probe_on_scan = addon.probe_on_scan || media_kind == OpendalKind::Track;
    let probed = probed_column(media_kind);
    // With probing off, existing probe data is kept, but it must still be dropped
    // when its file changes, so changes are tracked while any probe data remains.
    let track_probes = probe_on_scan
        || sqlx::query_scalar::<_, bool>(&format!(
            "SELECT EXISTS(SELECT 1 FROM opendal_files WHERE addon_id = ? AND {probed} IS NOT NULL)",
        ))
        .bind(addon.id)
        .fetch_one(&ctx.db)
        .await?;
    let known_probes: std::collections::HashMap<Uuid, (Option<String>, bool)> =
        if track_probes {
            sqlx::query_as::<_, (Uuid, Option<String>, bool)>(&format!(
                "SELECT id, probe_version, {probed} IS NOT NULL FROM opendal_files WHERE addon_id = ?",
            ))
            .bind(addon.id)
            .fetch_all(&ctx.db)
            .await?
            .into_iter()
            .map(|(id, version, has)| (id, (version, has)))
            .collect()
        } else {
            Default::default()
        };
    let webdav_probe = if probe_on_scan && !is_local {
        WebdavProbeBase::from_cfg(cfg)
    } else {
        None
    };
    let mut probe_jobs: Vec<ProbeJob> = Vec::new();
    let mut path_id_memo = PathIdMemo::default();
    let mut videos: std::collections::HashMap<(String, String), IndexedVideo> =
        Default::default();
    let mut pending_subs: Vec<PendingSub> = Vec::new();
    let mut local =
        local::LocalScan::start(ctx, addon.id, cfg, media_kind, is_local).await?;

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
                pending_subs.push(PendingSub {
                    dir: parent_dir(&path),
                    folders: parent_dir(entry_rel),
                    path,
                    name: name.to_string(),
                });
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
                        // A show's are its season 0.
                        || (media_kind != OpendalKind::Episode
                            && normalized.eq_ignore_ascii_case("specials"))
                })
            {
                debug!(path, "opendal: skipping file in special-feature subdir");
                continue;
            }
            let stem = std::path::Path::new(name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if is_extra_stem(stem) {
                debug!(path, "opendal: skipping extra file by filename");
                continue;
            }

            if is_trailer_or_sample(media_kind, dir_part, stem) {
                debug!(path, "opendal: skipping a trailer, clip or sample");
                continue;
            }

            let local_file = match &mut local {
                Some(local) => Some(
                    local
                        .identify(&root, &path)
                        .await,
                ),
                None => None,
            };
            if local_file
                .as_ref()
                .and_then(|f| f.other_kind)
                .unwrap_or_else(|| is_other_kind(media_kind, dir_part, stem))
            {
                debug!(path, kind = %media_kind, "opendal: video is not of this addon's kind, skipping");
                // Addons that share a folder skip each other's files on every
                // scan, so above debug they are only counted.
                other_kind += 1;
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

            let jellyfin_ids = local::LocalFile::add_ids(
                local_file.as_ref(),
                db::ExternalIds::from_path(&path),
            );
            // An NFO that says the item is on no provider overrules a match.
            let off_provider = local_file
                .as_ref()
                .is_some_and(|f| f.off_provider);
            let no_tmdb = None;
            let tmdb = if off_provider { &no_tmdb } else { tmdb };

            let (mut artist, mut album, mut disc_number) = (None, None, None);
            let (title, season, episode, track_number, year, imdb_id) = match media_kind
            {
                OpendalKind::Track => {
                    let song = parse_song(entry_rel, &list_from);
                    (artist, album, disc_number) = (song.artist, song.album, song.disc);
                    (Some(song.title), None, None, song.track, None, None)
                }
                OpendalKind::Episode => {
                    let parsed = parse_as_kind(media_kind, dir_part, &stem);
                    let season = parsed
                        .season()
                        .map(|s| s as i64);
                    let episode = parsed
                        .episode()
                        .map(|e| e as i64);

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
                            let series_dir = entry_rel
                                .trim_end_matches('/')
                                .split('/')
                                .next()
                                .unwrap_or(entry_rel);
                            let dir_parsed = parse_series_folder(series_dir);
                            let title = dir_parsed
                                .title()
                                .filter(|t| !t.is_empty())
                                .unwrap_or(series_dir)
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
                            (stem.clone(), year)
                        }
                    };

                    let existing_imdb =
                        fetch_existing_imdb(ctx, addon.id, &stored_path)
                            .await?
                            .filter(|_| !off_provider);
                    let imdb_id = if let Some(id) = existing_imdb {
                        Ok(Some(id))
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
                            Ok(jellyfin_ids
                                .imdb
                                .clone()
                                .map(Into::into))
                        }
                    } else {
                        if let Some(client) = tmdb {
                            MediaResolveService::try_resolve_imdb_from_search(
                                client,
                                &clean_title,
                                None,
                                true,
                            )
                            .await
                            .map(|id| id.map(Into::into))
                        } else {
                            Ok(None)
                        }
                    };
                    let Some(imdb_id) = matched_or_skip(imdb_id, &path) else {
                        continue;
                    };

                    if imdb_id.is_none() && local_file.is_none() {
                        info!(path, title = %clean_title, "opendal: no TMDB match with an IMDB id, skipping");
                        continue;
                    }

                    (Some(clean_title), season, episode, None, year, imdb_id)
                }
                _ => {
                    // movie
                    let parsed = parse_as_kind(media_kind, dir_part, &stem);
                    let year = parsed
                        .year()
                        .map(|y| y as i64);
                    let clean_title = parsed
                        .title()
                        .unwrap_or(&stem)
                        .to_string();

                    let existing_imdb =
                        fetch_existing_imdb(ctx, addon.id, &stored_path)
                            .await?
                            .filter(|_| !off_provider);
                    let imdb_id = if let Some(id) = existing_imdb {
                        Ok(Some(id))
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
                            Ok(jellyfin_ids
                                .imdb
                                .clone()
                                .map(Into::into))
                        }
                    } else {
                        if let Some(client) = tmdb {
                            MediaResolveService::try_resolve_imdb_from_search(
                                client,
                                &clean_title,
                                year,
                                false,
                            )
                            .await
                            .map(|id| id.map(Into::into))
                        } else {
                            Ok(None)
                        }
                    };
                    let Some(imdb_id) = matched_or_skip(imdb_id, &path) else {
                        continue;
                    };

                    if imdb_id.is_none() && local_file.is_none() {
                        info!(path, title = %clean_title, "opendal: no TMDB match with an IMDB id, skipping");
                        continue;
                    }

                    (Some(clean_title), None, None, None, year, imdb_id)
                }
            };

            let (title, season, episode, local_row) = match (&mut local, local_file) {
                (Some(local), Some(file)) if imdb_id.is_none() => {
                    let searched = title.clone();
                    let Some((title, season, episode, row)) = local
                        .unmatched(file, &path, title, season, episode)
                        .await
                    else {
                        info!(
                            path,
                            title = searched,
                            "opendal: no TMDB match, and the season or episode number is missing, skipping"
                        );
                        continue;
                    };
                    (title, season, episode, Some(row))
                }
                _ => (title, season, episode, None),
            };
            let local_key = local_row
                .as_ref()
                .map(|row| {
                    row.key
                        .clone()
                });

            if imdb_id.is_some() || local_key.is_some() {
                videos.insert(
                    (parent_dir(&path), stem.to_lowercase()),
                    IndexedVideo {
                        imdb_id: imdb_id.clone(),
                        local_key: local_key.clone(),
                        title: title.clone(),
                        season,
                        episode,
                        year,
                    },
                );
            }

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
                 (id, addon_id, media_kind, path, name, title, imdb_id, season, episode, track_number, year, size, scanned_at, artist, album, disc_number, local_key, local_meta) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(id) DO UPDATE SET \
                   path = excluded.path, \
                   name = excluded.name, media_kind = excluded.media_kind, \
                   title = excluded.title, \
                   imdb_id = CASE WHEN excluded.local_key IS NOT NULL THEN NULL \
                     ELSE COALESCE(opendal_files.imdb_id, excluded.imdb_id) END, \
                   local_key = excluded.local_key, local_meta = excluded.local_meta, \
                   season = excluded.season, episode = excluded.episode, \
                   track_number = excluded.track_number, \
                   year = excluded.year, size = excluded.size, scanned_at = excluded.scanned_at, \
                   artist = excluded.artist, album = excluded.album, \
                   disc_number = excluded.disc_number, \
                   probe_data = CASE WHEN ? IS NOT NULL AND ? IS NOT opendal_files.probe_version THEN NULL ELSE opendal_files.probe_data END, \
                   tags = CASE WHEN ? IS NOT NULL AND ? IS NOT opendal_files.probe_version THEN NULL ELSE opendal_files.tags END",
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
            .bind(local_row.and_then(|row| row.meta))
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
                    let unchanged = known_probes
                        .get(&row_id)
                        .is_some_and(|(old_version, has_probe)| {
                            *has_probe && *old_version == probe_version
                        });
                    if let Some(version) =
                        probe_version.filter(|_| probe_on_scan && !unchanged)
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
                            })
                        } else if is_local {
                            Some(ProbeJob {
                                row_id,
                                input: stored_path
                                    .clone()
                                    .into(),
                                headers: None,
                                version: version.clone(),
                            })
                        } else {
                            webdav_probe
                                .as_ref()
                                .map(|base| base.job(row_id, &entry_rel, version))
                        };
                        probe_jobs.extend(target);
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
    }

    // Link each subtitle to the video beside it (same folder, same name up to
    // its language/flag suffixes), which has already been identified. Only a
    // subtitle with no such video falls back to identifying itself.
    for PendingSub {
        dir,
        folders,
        path,
        name,
    } in pending_subs
    {
        let stem = stem_without_ext(&name);
        let (base_stem, _, _, _) = split_subtitle_stem(&stem);
        // The video next to it already has the ids: no second lookup.
        let sibling = videos
            .get(&(dir.clone(), stem.to_lowercase()))
            .or_else(|| videos.get(&(dir.clone(), base_stem.to_lowercase())));
        let jellyfin_ids = db::ExternalIds::from_path(&path);
        let parsed = parse_as_kind(media_kind, &folders, &base_stem);

        let local_key = sibling.and_then(|video| {
            video
                .local_key
                .clone()
        });
        let (imdb_id, season, episode, year, title_str) = if let Some(video) = sibling {
            (
                video
                    .imdb_id
                    .clone(),
                video.season,
                video.episode,
                video.year,
                video
                    .title
                    .clone()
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
                            .ok()
                            .flatten()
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
                    (imdb_id, season, episode, year, clean_title)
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
                            .ok()
                            .flatten()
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
                    (imdb_id, None, None, year, clean_title)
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
                       imdb_id = excluded.imdb_id, local_key = excluded.local_key, \
                       season = excluded.season, episode = excluded.episode, \
                       year = excluded.year, scanned_at = excluded.scanned_at",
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
    run_probe_jobs(ctx, addon, media_kind, probe_jobs).await;

    // Rows are only ever pruned or added (an upsert keeps the count), so
    // with nothing pruned an unchanged count means no file was added.
    let change = LibraryChange::from(
        deleted > 0 || index_row_count(ctx, addon.id).await? != before,
    );

    info!(
        addon = %addon.name,
        upserted,
        deleted,
        other_kind,
        ?change,
        "opendal: scan complete"
    );

    Ok(change)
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
        }
    }
}

/// The column of `opendal_files` that a scan stores its reading of a file in.
/// `probe_version` says which version of the file that was.
fn probed_column(media_kind: OpendalKind) -> &'static str {
    match media_kind {
        OpendalKind::Track => "tags",
        _ => "probe_data",
    }
}

/// Read one file with ffprobe, as JSON for its [`probed_column`]. `None` when there is
/// nothing to play in it.
fn probe_file(
    media_kind: OpendalKind,
    job: &ProbeJob,
    timeout: Duration,
) -> Result<Option<String>> {
    let input = job
        .input
        .expose();
    let headers = job
        .headers
        .as_deref();
    if media_kind == OpendalKind::Track {
        // A song without tags is stored, too, so the next scan doesn't read it again.
        let tags = crate::playback::probe::probe_tags(input, headers, timeout)?;
        return Ok(Some(serde_json::to_string(&SongTags::from_ffprobe(&tags))?));
    }
    let (mut info, segments) =
        crate::playback::probe::probe_media_with(input, headers, Some(timeout))?;
    if info
        .video_stream()
        .is_none()
        && info
            .audio_stream()
            .is_none()
    {
        return Ok(None);
    }
    if !segments.is_empty() {
        info.segments = Some(segments);
    }
    Ok(Some(serde_json::to_string(&info)?))
}

/// Probes the queued files a few at a time and stores each result on its
/// `opendal_files` row. A failed probe is only logged: a video keeps no probe data
/// and playback probes it on demand as before, a song keeps the title of its name.
/// The next scan tries again.
async fn run_probe_jobs(
    ctx: &AppContext,
    addon: &Addon,
    media_kind: OpendalKind,
    jobs: Vec<ProbeJob>,
) {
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
    let column = probed_column(media_kind);
    let mut stored = 0usize;
    let mut results = futures::stream::iter(jobs)
        .map(|job| async move {
            let (row_id, version) = (
                job.row_id,
                job.version
                    .clone(),
            );
            let handle = tokio::task::spawn_blocking(move || {
                probe_file(media_kind, &job, probe_timeout)
            });
            let probed = match tokio::time::timeout(probe_timeout, handle).await {
                Ok(Ok(Ok(probed))) => probed,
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
            (row_id, version, probed)
        })
        .buffer_unordered(PROBE_CONCURRENCY);
    while let Some((row_id, version, probed)) = results
        .next()
        .await
    {
        let Some(probed) = probed else { continue };
        match sqlx::query(&format!(
            "UPDATE opendal_files SET {column} = ?, probe_version = ? WHERE id = ?",
        ))
        .bind(probed)
        .bind(version)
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
    /// A row that never got an IMDB id, or a song whose tags were never read.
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
        let raw: Vec<(Uuid, String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, path, scanned_at, \
                    CASE media_kind WHEN 'track' THEN tags ELSE imdb_id END \
             FROM opendal_files \
             WHERE addon_id = ?",
        )
        .bind(addon_id)
        .fetch_all(&ctx.db)
        .await?;
        let mut rows: Vec<IndexedRow> = Vec::with_capacity(raw.len());
        let mut oldest: Option<chrono::NaiveDateTime> = None;
        for (id, path, scanned_at, resolved) in raw {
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
            // A song without `tags` hasn't been read yet, or couldn't be.
            let unresolved = resolved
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

/// What this scan already learned about a path's tmdb/tvdb id, per kind. A
/// show's folder id sits on every file under it, so without this a miss (say
/// a series id sent to the movie endpoint) is asked again for every file.
#[derive(Default)]
struct PathIdMemo(
    std::collections::HashMap<(bool, Option<i64>, Option<i64>), Option<String>>,
);

/// A file stem Jellyfin's extra rules name a trailer, sample or other extra.
fn is_extra_stem(stem: &str) -> bool {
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
    SKIP_STEMS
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
}

/// The IMDb id a video's lookup found, or `None` when the file is to be left
/// as the last scan stored it: a TMDB request failed, which says nothing about
/// whether the file has a match.
fn matched_or_skip(
    found: Result<Option<String>>,
    path: &str,
) -> Option<Option<String>> {
    match found {
        Ok(found) => Some(found),
        Err(e) => {
            warn!(path, error = %e, "opendal: TMDB lookup failed, leaving the file to the next scan");
            None
        }
    }
}

/// `Err` when a TMDB request failed; only answers are remembered.
async fn resolve_path_ids(
    memo: &mut PathIdMemo,
    ids: &db::ExternalIds,
    is_tv: bool,
    client: &sdks::RestClient<sdks::BearerAuth>,
) -> Result<Option<String>> {
    if let Some(imdb) = &ids.imdb {
        return Ok(Some(
            imdb.clone()
                .into(),
        ));
    }
    let key = (is_tv, ids.tmdb, ids.tvdb);
    if let Some(known) = memo
        .0
        .get(&key)
    {
        return Ok(known.clone());
    }
    let resolved: Option<String> =
        MediaResolveService::try_resolve_imdb_from_ids(ids, is_tv, client)
            .await?
            .map(Into::into);
    memo.0
        .insert(key, resolved.clone());
    Ok(resolved)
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
            local_metadata: false,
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
            local_metadata: false,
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
        let addon_id = Uuid::new_v4();
        let root = dir
            .to_str()
            .unwrap()
            .to_string();
        let now = Utc::now().naive_utc();

        let db_addon = Addon {
            id: addon_id,
            name: "test-local".to_string(),
            preset: AddonPresetRef {
                kind: "opendal-local".to_string(),
                config: serde_json::json!({
                    "media_kind": media_kind,
                    "paths": [root],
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
            seek_previews: false,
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
            local_metadata: false,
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

    /// A TMDB mock that finds `title`, or anything if `None`, and answers 404 to
    /// any other search.
    fn mock_tmdb_search(
        kind: &str,
        title: Option<&str>,
        imdb_id: &str,
    ) -> httpmock::MockServer {
        let tmdb = httpmock::MockServer::start();
        let name = title.unwrap_or("Any");
        tmdb.mock(|when, then| {
            let when = when.path(format!("/search/{kind}"));
            if let Some(title) = title {
                when.query_param("query", title);
            }
            then.status(200)
                .json_body(serde_json::json!({ "results": [{ "id": 77, "name": name, "title": name }] }));
        });
        tmdb.mock(|when, then| {
            when.path(format!("/{kind}/77"));
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 77,
                    "title": name,
                    "adult": false,
                    "original_language": "en",
                    "imdb_id": imdb_id,
                    "external_ids": { "imdb_id": imdb_id }
                }));
        });
        tmdb
    }

    #[tokio::test]
    async fn opendal_scan_leaves_out_trailers_clips_and_samples() {
        let movies = [
            "[imdbid-tt0000077] Night Ferry (2017)/Night.Ferry.2017.1080p.mkv",
            // Movies that are only called so
            "[imdbid-tt0000078] Trailer Harbor (2006)/Trailer Harbor (2006).mkv",
            "[imdbid-tt0000079] The Sample (2017)/The.Sample.2017.1080p.mkv",
        ];
        let episodes = [
            "[imdbid-tt0000080] Dark Harbor/Season 1/Dark.Harbor.S01E05.The.Free.Sample.1080p.mkv",
        ];
        let left_out = [
            "[imdbid-tt0000077] Night Ferry (2017)/Night Ferry Official Trailer.mkv",
            "[imdbid-tt0000077] Night Ferry (2017)/Night Ferry (2017) Teaser Trailer.mkv",
            "[imdbid-tt0000077] Night Ferry (2017)/Night Ferry - Movie Clip.mkv",
            "[imdbid-tt0000080] Dark Harbor/Season 1/Dark Harbor S01 Official Trailer.mkv",
        ];
        let dir = tempfile::tempdir().unwrap();
        for rel in movies
            .iter()
            .chain(&episodes)
            .chain(&left_out)
        {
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
        for (kind, expected) in [("movie", &movies[..]), ("episode", &episodes[..])] {
            let (addon, row) = make_local_addon(ctx, dir.path(), kind).await;
            addon
                .refresh_index(ctx, &row, noop_progress())
                .await
                .unwrap();
            let mut names: Vec<String> = sqlx::query_scalar(
                "SELECT name FROM opendal_files WHERE addon_id = ? ORDER BY name",
            )
            .bind(row.id)
            .fetch_all(&ctx.db)
            .await
            .unwrap();
            let mut expected: Vec<_> = expected
                .iter()
                .filter_map(|path| {
                    path.rsplit('/')
                        .next()
                })
                .collect();
            names.sort();
            expected.sort();
            assert_eq!(names, expected, "{kind}");
        }
    }

    #[tokio::test]
    async fn opendal_scan_reads_show_and_season_from_the_folders() {
        let expected = [
            ("Dark Harbor/Season 1/03 - Low Tide.mkv", 1, 3),
            ("Dark Harbor/Season 1/03.mkv", 1, 3),
            ("Dark Harbor/Season 1/S01E04.mkv", 1, 4),
            ("Dark Harbor/S01/S01E05 - Low Tide.mkv", 1, 5),
            ("TV Shows/Dark Harbor/Season 02/02x05 - Low Tide.mkv", 2, 5),
            ("Drama/Dark Harbor/Season 1/08.mkv", 1, 8),
            ("Dark Harbor/Specials/01 - Low Tide.mkv", 0, 1),
            ("Dark Harbor/Specials/Dark Harbor - S00E02.mkv", 0, 2),
            // What the file name says itself wins.
            ("Dark Harbor/Episodes 1-10/Dark.Harbor.S01E06.mkv", 1, 6),
            ("Dark Harbor/Season 1/Dark.Harbor.S02E07.mkv", 2, 7),
        ];
        let dir = tempfile::tempdir().unwrap();
        let lib = dir
            .path()
            .join("lib");
        for (rel, ..) in expected {
            write_files(&lib, &[(rel, b"fake")]);
        }
        // A season folder alone doesn't make a file an episode, and a movie's number
        // doesn't either.
        write_files(
            &lib,
            &[
                ("Dark Harbor/Season 1/Making of Dark Harbor.mkv", b"fake"),
                ("Dark Harbor 2 (2017).mkv", b"fake"),
            ],
        );

        let tmdb = mock_tmdb_search("tv", Some("Dark Harbor"), "tt0000077");
        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;
        let (addon, db_addon) = make_local_addon(&ctx, &lib, "episode").await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let rows: Vec<(String, String, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT path, title, season, episode FROM opendal_files WHERE addon_id = ?",
        )
        .bind(db_addon.id)
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        let mut found: Vec<_> = rows
            .iter()
            .map(|(path, title, season, episode)| {
                let rel = path
                    .rsplit_once("/lib/")
                    .unwrap()
                    .1;
                (rel, title.as_str(), *season, *episode)
            })
            .collect();
        found.sort();
        let mut expected = expected.map(|(rel, season, episode)| {
            (rel, "Dark Harbor", Some(season), Some(episode))
        });
        expected.sort();
        assert_eq!(found, expected);
    }

    #[test]
    fn series_folders_have_a_title() {
        for (folder, title, year) in [
            ("Show (2017) [FLAC]", "Show", Some(2017)),
            ("Show (2017)", "Show", Some(2017)),
            ("Formula 1", "Formula 1", None),
            ("Formula 1 (2017)", "Formula 1", Some(2017)),
        ] {
            let parsed = parse_series_folder(folder);
            assert_eq!(parsed.title(), Some(title), "{folder}");
            assert_eq!(parsed.year(), year, "{folder}");
        }
    }

    #[tokio::test]
    async fn opendal_scan_reads_title_and_year_from_a_movies_own_folder() {
        let expected = [
            ("Night Ferry (2017)/movie.mkv", "Night Ferry", Some(2017)),
            (
                "Night Ferry (2017)/night.ferry.1080p.bluray.x264-grp.mkv",
                "Night Ferry",
                Some(2017),
            ),
            (
                "Night Ferry (2017)/Subs/English.srt",
                "Night Ferry",
                Some(2017),
            ),
            (
                "Harbor (2001)/Night Ferry (2017)/movie.mkv",
                "Night Ferry",
                Some(2017),
            ),
            (
                "Harbor (2001)/Night Ferry (2017).mkv",
                "Night Ferry",
                Some(2017),
            ),
            ("Night.Ferry.2017.mkv", "Night Ferry", Some(2017)),
            // Another folder's title or year would find another movie.
            ("Harbor (2001)/Night Ferry.mkv", "Night Ferry", None),
            ("Harbor/movie.mkv", "movie", None),
            ("Marvel/01 - Iron Man (2008).mkv", "Iron Man", Some(2008)),
            ("1980s/Blade Runner.mkv", "Blade Runner", None),
            ("Added 2024/Blade Runner.mkv", "Blade Runner", None),
            ("Added 2024/movie.mkv", "movie", None),
            // A number without a year is part of a movie's title.
            ("Night Ferry 13.mkv", "Night Ferry 13", None),
            ("Subs/Night Ferry 13.en.srt", "Night Ferry 13", None),
        ];
        let dir = tempfile::tempdir().unwrap();
        let lib = dir
            .path()
            .join("lib");
        for (rel, ..) in expected {
            write_files(&lib, &[(rel, b"fake")]);
        }
        // Left out: a movie's extras, unlike a show's, and an episode.
        write_files(
            &lib,
            &[
                ("Night Ferry (2017)/Specials/Low Tide.mkv", b"fake"),
                ("Dark Harbor/Season 1/03.mkv", b"fake"),
                ("Dark Harbor 205 HDTV x264-GRP.mkv", b"fake"),
            ],
        );

        let tmdb = mock_tmdb_search("movie", None, "tt0000077");
        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;
        let (addon, db_addon) = make_local_addon(&ctx, &lib, "movie").await;
        addon
            .refresh_index(&ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let rows: Vec<(String, String, Option<i64>)> = sqlx::query_as(
            "SELECT path, title, year FROM opendal_files WHERE addon_id = ?",
        )
        .bind(db_addon.id)
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        let mut found: Vec<_> = rows
            .iter()
            .map(|(path, title, year)| {
                let rel = path
                    .rsplit_once("/lib/")
                    .unwrap()
                    .1;
                (rel, title.as_str(), *year)
            })
            .collect();
        found.sort();
        let mut expected = expected.to_vec();
        expected.sort();
        assert_eq!(found, expected);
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
            assert_eq!(
                parsed.title(),
                Some(c.title),
                "title mismatch for {:?}",
                c.stem
            );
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

        assert_eq!(parsed.title(), Some("Dune Part Two"));
        assert_eq!(parsed.year(), Some(2024));
        // "Part Two" belongs to the title, so it is not a part number too.
        assert_eq!(parsed.part(), None);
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
    // Song names (title, track and disc number)
    // ---------------------------------------------------------------------------

    #[test]
    fn song_names_are_read_with_their_folders() {
        for (path, title, track, disc) in [
            // The whole title, not only what stands before a bracket or comma
            (
                "Paper Lanterns/Harbor Lights/04 - Night Ferry (Live).flac",
                "Night Ferry (Live)",
                Some(4),
                None,
            ),
            (
                "Paper Lanterns/Harbor Lights/05 - Night Ferry, Pt. 2.flac",
                "Night Ferry, Pt. 2",
                Some(5),
                None,
            ),
            (
                "Paper Lanterns/Harbor Lights/10 - Summer 2016.flac",
                "Summer 2016",
                Some(10),
                None,
            ),
            // The disc in the name or in a folder
            (
                "Paper Lanterns/Harbor Lights/1-04 Night Ferry.flac",
                "Night Ferry",
                Some(4),
                Some(1),
            ),
            (
                "Paper Lanterns/Harbor Lights/203 - Night Ferry.flac",
                "Night Ferry",
                Some(3),
                Some(2),
            ),
            (
                "Paper Lanterns/Harbor Lights/CD 2/04 Night Ferry.flac",
                "Night Ferry",
                Some(4),
                Some(2),
            ),
            // The folder's artist is shown already, any other stays in the title
            (
                "Paper Lanterns/Harbor Lights/03 - Paper Lanterns - Night Ferry.flac",
                "Night Ferry",
                Some(3),
                None,
            ),
            (
                "Paper Lanterns - Harbor Lights (2017) [FLAC]/03. Paper Lanterns - Night Ferry.flac",
                "Night Ferry",
                Some(3),
                None,
            ),
            (
                "Various Artists/Harbor Hits/07 - Paper Lanterns - Night Ferry.mp3",
                "Paper Lanterns - Night Ferry",
                Some(7),
                None,
            ),
            (
                "Various Artists/Quill Songs/08 - Quill - Night Ferry.mp3",
                "Quill - Night Ferry",
                Some(8),
                None,
            ),
            (
                "VA - Harbor Hits (2017)/1-19 Night Ferry.mp3",
                "Night Ferry",
                Some(19),
                Some(1),
            ),
            (
                "Paper Lanterns - Night Ferry.mp3",
                "Paper Lanterns - Night Ferry",
                None,
                None,
            ),
            // A number in front is the track, also where hunch isn't sure
            (
                "Paper Lanterns/Harbor Lights/7 Night Ferry.mp3",
                "Night Ferry",
                Some(7),
                None,
            ),
            (
                "Harbor Hits/16 Paper Lanterns - Night Ferry.mp3",
                "Paper Lanterns - Night Ferry",
                Some(16),
                None,
            ),
            // No title, or nothing else
            ("Paper Lanterns/Harbor Lights/01.flac", "01", Some(1), None),
            ("Night Ferry.mp3", "Night Ferry", None, None),
            // The ending doesn't say that it is a song
            (
                "Paper Lanterns/Harbor Lights/01 - Night Ferry.strm",
                "Night Ferry",
                Some(1),
                None,
            ),
        ] {
            let song = parse_song(path, "/");
            assert_eq!(
                (
                    song.title
                        .as_str(),
                    song.track,
                    song.disc
                ),
                (title, track, disc),
                "{path}"
            );
        }
    }

    #[test]
    fn scan_dir_is_no_part_of_a_songs_path() {
        for (path, scan_dir, expected) in [
            ("Artist/Album/01.flac", "/", "Artist/Album/01.flac"),
            (
                "Music/Artist/Album/01.flac",
                "/Music/",
                "Artist/Album/01.flac",
            ),
            // One file can be configured, too
            (
                "Music/Artist/01 Song.flac",
                "/Music/Artist/01 Song.flac",
                "01 Song.flac",
            ),
        ] {
            assert_eq!(path_in_scan_dir(path, scan_dir), expected);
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
            // a number, and a tag that says how the song is stored
            "Harbor Route 66.mp3",
            "Harbor Lights - Low Tide(MP3_160K).mp3",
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
            6,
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
                "Harbor Route 66.mp3" => {
                    assert_eq!(
                        r.title
                            .as_deref(),
                        Some("Harbor Route 66")
                    );
                }
                "Harbor Lights - Low Tide(MP3_160K).mp3" => {
                    assert_eq!(
                        r.title
                            .as_deref(),
                        Some("Harbor Lights - Low Tide")
                    );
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

    /// A `Disc N` folder is not an album: all discs share the album, and each
    /// track carries its disc number so clients can tell `01` on disc 1 from
    /// `01` on disc 2.
    #[tokio::test]
    async fn opendal_track_catalog_keeps_disc_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let fixtures = [
            "Artist/Album/Disc 1/01 Song.flac",
            "Artist/Album/Disc 2/01 Song.flac",
            "Artist/Album/3-01 Song.flac",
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
        assert_eq!(albums, 1, "all discs belong to one album");
        let mut discs: Vec<(Option<i64>, Option<i64>)> = catalog
            .iter()
            .filter(|m| m.kind == db::MediaKind::Track)
            .map(|m| (m.parent_idx, m.idx))
            .collect();
        discs.sort();
        assert_eq!(
            discs,
            vec![(Some(1), Some(1)), (Some(2), Some(1)), (Some(3), Some(1)),]
        );
    }

    /// Write a second of silence with these tags. `false` without ffmpeg.
    fn write_song(path: &std::path::Path, tags: &[&str]) -> bool {
        std::fs::create_dir_all(
            path.parent()
                .unwrap(),
        )
        .unwrap();
        std::process::Command::new(crate::tools::ffmpeg())
            .args(["-v", "error", "-f", "lavfi", "-i", "anullsrc", "-t", "1"])
            .args(
                tags.iter()
                    .flat_map(|t| ["-metadata", t]),
            )
            .arg("-y")
            .arg(path)
            .status()
            .is_ok_and(|s| s.success())
    }

    async fn catalog_tracks(addon: &OpendalAddon, ctx: &AppContext) -> Vec<db::Media> {
        let mut tracks: Vec<db::Media> = addon
            .catalog_stream(ctx, "files")
            .await
            .unwrap()
            .unwrap()
            .filter(|m| futures::future::ready(m.kind == db::MediaKind::Track))
            .collect()
            .await;
        tracks.sort_by_key(|t| (t.parent_idx, t.idx));
        tracks
    }

    /// The tags are shown first and the names are the fallback, in every format that
    /// keeps its tags in another place. No id changes.
    #[tokio::test]
    async fn opendal_track_tags_are_shown_before_the_names() {
        let dir = tempfile::tempdir().unwrap();
        let album = dir
            .path()
            .join("Marlow/Harbor Hits");
        let tags = [
            "title=Night Ferry (Live)",
            "track=7/12",
            "disc=2/2",
            "artist=Somebody Else",
            "album=Another Album",
        ];
        if !write_song(&album.join("01 - night_ferry.flac"), &tags) {
            eprintln!("ffmpeg unavailable, skipping");
            return;
        }
        let songs = ["01 - a.mp3", "01 - b.m4a", "01 - c.ogg", "01 - d.wv"];
        for song in songs {
            assert!(write_song(&album.join(song), &tags), "{song}");
        }
        assert!(write_song(&album.join("1-04 Low Tide.flac"), &[]));
        write_files(&album, &[("1-05 Not a Song.mp3", b"fake")]);

        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "track").await;
        addon
            .refresh_index(ctx, &db_addon, noop_progress())
            .await
            .unwrap();

        let tracks = catalog_tracks(&addon, ctx).await;
        let shown: Vec<_> = tracks
            .iter()
            .map(|t| {
                (
                    t.title
                        .as_str(),
                    t.parent_idx,
                    t.idx,
                )
            })
            .collect();
        assert_eq!(shown[0], ("Low Tide", Some(1), Some(4)));
        assert_eq!(shown[1], ("Not a Song", Some(1), Some(5)));
        assert_eq!(shown[2..], [("Night Ferry (Live)", Some(2), Some(7)); 5]);

        let album_id = common::get_stable_uuid(music_album_key(
            db_addon.id,
            Some("Marlow"),
            "Harbor Hits",
        ));
        for track in &tracks {
            let path = track
                .stream_info
                .as_ref()
                .unwrap()
                .name
                .as_deref()
                .unwrap();
            assert_eq!(
                track.id,
                common::get_stable_uuid(format!("{}:track:{path}", db_addon.id))
            );
            assert_eq!(track.parent_id, Some(album_id));
        }
    }

    /// A song is read once, with or without tags, and again when its file changes.
    #[tokio::test]
    async fn opendal_track_tags_are_read_again_only_for_changed_files() {
        let dir = tempfile::tempdir().unwrap();
        let song = dir
            .path()
            .join("01 - Night Ferry.mp3");
        if !write_song(&song, &[]) {
            eprintln!("ffmpeg unavailable, skipping");
            return;
        }
        let (_, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (addon, db_addon) = make_local_addon(ctx, dir.path(), "track").await;
        let title_after_scan = || async {
            addon
                .refresh_index(ctx, &db_addon, noop_progress())
                .await
                .unwrap();
            catalog_tracks(&addon, ctx).await[0]
                .title
                .clone()
        };
        assert_eq!(title_after_scan().await, "Night Ferry");

        // What an unchanged file has stored stays, so it wasn't read again.
        sqlx::query("UPDATE opendal_files SET tags = ? WHERE addon_id = ?")
            .bind(r#"{"title":"Stored"}"#)
            .bind(db_addon.id)
            .execute(&ctx.db)
            .await
            .unwrap();
        assert_eq!(title_after_scan().await, "Stored");

        assert!(write_song(&song, &["title=Night Ferry (Live)"]));
        assert_eq!(title_after_scan().await, "Night Ferry (Live)");

        // A changed file that can't be read loses the old tags.
        std::fs::write(&song, b"no longer a song").unwrap();
        assert_eq!(title_after_scan().await, "Night Ferry");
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
            seek_previews: false,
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

    /// The folders above the configured path are not part of the library.
    #[tokio::test]
    async fn webdav_scan_reads_only_folders_below_the_configured_path() {
        let (base, routes, _) = mutable_webdav().await;
        let show = "remote/shows/Dark%20Harbor";
        let season =
            set_dav_dir(&routes, &format!("{show}/Season%201"), OLD, &["S01E04.mkv"]);
        for (dir, entry) in [
            (show, season),
            ("remote/shows", dav_entry(&format!("/{show}/"), true, OLD)),
        ] {
            let href = format!("/{dir}/");
            let body = dav_body(&[dav_entry(&href, true, OLD), entry]);
            routes
                .lock()
                .unwrap()
                .insert(href, body);
        }

        let tmdb = mock_tmdb_search("tv", Some("Dark Harbor"), "tt0000077");
        let (ctx, _guard) = test_server_with_tmdb(&tmdb).await;
        let mut addon = make_webdav_addon(&ctx, &base).await;
        addon
            .preset
            .config = serde_json::json!({
            "media_kind": "episode",
            "endpoint": base,
            "paths": ["/remote/shows"],
        })
        .into();
        scan_addon(&ctx, &tmdb_test_client(&tmdb.base_url()), &addon)
            .await
            .unwrap();

        let rows: Vec<(String, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT title, season, episode FROM opendal_files WHERE addon_id = ?",
        )
        .bind(addon.id)
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        assert_eq!(rows, vec![("Dark Harbor".to_string(), Some(1), Some(4))]);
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
}
