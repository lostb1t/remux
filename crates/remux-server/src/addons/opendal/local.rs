//! Movies and episodes of a local-folder library that no provider matches,
//! indexed under a local identity and described by the Jellyfin-style NFO
//! files and artwork next to them (the `local_metadata` option).

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use anyhow::Result;
use async_trait::async_trait;
use chrono::Utc;
use regex::Regex;
use sqlx::types::Json;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::{
    OpendalAddon, OpendalKind, is_extra_stem, parse_series_folder, stem_without_ext,
};
use crate::{
    AppContext,
    addons::{AddonOption, AddonOptionType, MetaAddon},
    common, db,
    local_meta::{
        self, LocalImage, LocalMeta, SidecarIds,
        artwork::{ArtDirs, ArtLevel},
        nfo::{self, Nfo, NfoKind},
    },
};

const OPTION_ID: &str = "local_metadata";

/// Largest NFO file that is read.
const MAX_NFO_BYTES: u64 = 1 << 20;

/// Largest artwork file that is copied.
const MAX_ART_BYTES: u64 = 32 << 20;

pub(super) fn option() -> AddonOption {
    AddonOption {
        id: OPTION_ID.to_string(),
        name: "Unmatched Files".to_string(),
        description: Some(
            "Also list movies and episodes that have no TMDB or IMDb match, named and \
             described by their NFO files and artwork, or by their folder and file names."
                .to_string(),
        ),
        required: false,
        default: Some(serde_json::Value::Bool(false)),
        kind: AddonOptionType::Boolean,
    }
}

/// Whether a local library with this config lists unmatched files.
pub(super) fn enabled(cfg: &serde_json::Value, media_kind: OpendalKind) -> bool {
    media_kind != OpendalKind::Track && cfg[OPTION_ID].as_bool() == Some(true)
}

/// Prefix of every local identity an addon mints.
fn key_prefix(addon_id: Uuid) -> String {
    format!("opendal:{addon_id}:")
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
            .and_then(nfo::parse_date)
            .and_then(|d| d.and_hms_opt(0, 0, 0));
    }
    media.digital_released_at = media
        .released_at
        .or_else(|| Some(Utc::now().naive_utc()));
}

/// The part of a file's stored metadata that describes an item of `kind`: the
/// file's own for a movie or episode, its series' or season's otherwise.
/// `None` when the sidecars say nothing about it.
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

/// The movie or series that owns `media`: itself, or a season's or episode's
/// series.
fn owner_of(media: &db::Media) -> Option<&db::Media> {
    match media.kind {
        db::MediaKind::Movie | db::MediaKind::Series => Some(media),
        db::MediaKind::Season | db::MediaKind::Episode => media
            .grandparent
            .as_deref(),
        _ => None,
    }
}

/// Title of a series from its folder name.
fn folder_title(folder: &str) -> String {
    static ID_TAGS: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?i)\s*\[(?:tmdb|imdb|tvdb)(?:id)?-[^\]]*\]").unwrap()
    });
    let folder = ID_TAGS.replace_all(folder, "");
    let folder = folder.trim();
    parse_series_folder(folder)
        .title()
        .filter(|t| !t.is_empty())
        .unwrap_or(folder)
        .to_string()
}

/// Whether the video `stem` names a version of the film of the folder
/// `folder`, by Jellyfin's rule: the folder name, then nothing, or `-`, `_`,
/// `.` or a `[label]`.
fn is_version_of(folder: &str, stem: &str) -> bool {
    if folder
        .chars()
        .count()
        < 2
    {
        return false;
    }
    let Some(rest) = stem
        .get(..folder.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(folder))
        .map(|_| stem[folder.len()..].trim_start())
    else {
        return false;
    };
    rest.is_empty()
        || rest.starts_with(['-', '_', '.'])
        || (rest.starts_with('[') && rest.contains(']'))
}

fn parent_of(path: &str) -> &str {
    path.rsplit_once('/')
        .map_or("", |(dir, _)| dir)
}

fn join(dir: &str, name: &str) -> String {
    format!("{}/{name}", dir.trim_end_matches('/'))
}

/// Local identity, title, metadata and earliest premiere of a catalog item.
type CatalogRow = (
    String,
    Option<String>,
    Option<Json<LocalMeta>>,
    Option<String>,
);

impl OpendalAddon {
    /// The local identity this addon gave `media`, if any.
    fn own_local_key<'a>(&self, media: &'a db::Media) -> Option<&'a str> {
        media
            .external_ids
            .custom_stremio_id
            .as_deref()
            .filter(|id| id.starts_with(&key_prefix(self.addon_id)))
    }

    /// Column and value that select the files of a movie or series: its IMDb
    /// id, or the local identity this addon gave it.
    pub(super) fn files_key<'a>(
        &self,
        media: &'a db::Media,
    ) -> Option<(&'static str, &'a str)> {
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
    pub(super) async fn local_catalog_items(
        &self,
        ctx: &AppContext,
    ) -> Result<Vec<db::Media>> {
        let (file_kind, kind) = match self.media_kind {
            OpendalKind::Movie => ("movie", db::MediaKind::Movie),
            OpendalKind::Episode => ("episode", db::MediaKind::Series),
            _ => return Ok(Vec::new()),
        };
        if !self.local_metadata {
            return Ok(Vec::new());
        }
        // Every episode row of a series carries the same series metadata, so
        // any one of them will do.
        let rows: Vec<CatalogRow> = sqlx::query_as(
            "SELECT local_key, MIN(title), MAX(local_meta), \
                        MIN(json_extract(local_meta, '$.premiered')) \
                 FROM opendal_files \
                 WHERE addon_id = ? AND media_kind = ? AND local_key IS NOT NULL \
                 GROUP BY local_key",
        )
        .bind(self.addon_id)
        .bind(file_kind)
        .fetch_all(&ctx.db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(key, title, meta, earliest)| {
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
                if let Some(meta) = meta.and_then(|m| item_meta(m.0, &kind)) {
                    meta.apply_to(&mut media);
                }
                mark_available(&mut media, earliest.as_deref());
                media
            })
            .collect())
    }

    /// The seasons of a series this addon indexed under a local identity.
    pub(super) async fn local_seasons(
        &self,
        root: &db::Media,
        ctx: &AppContext,
    ) -> Result<Option<Vec<db::Media>>> {
        let Some(series_key) = self.own_local_key(root) else {
            return Ok(None);
        };
        let rows: Vec<(i64, Option<Json<LocalMeta>>, Option<String>)> = sqlx::query_as(
            "SELECT season, MAX(local_meta), MIN(json_extract(local_meta, '$.premiered')) \
             FROM opendal_files \
             WHERE addon_id = ? AND media_kind = 'episode' \
               AND local_key = ? AND season IS NOT NULL \
             GROUP BY season ORDER BY season",
        )
        .bind(self.addon_id)
        .bind(series_key)
        .fetch_all(&ctx.db)
        .await?;
        if rows.is_empty() {
            return Ok(None);
        }

        let gp = Some(Arc::new(root.clone()));
        Ok(Some(
            rows.into_iter()
                .map(|(s, meta, earliest)| {
                    let mut season = db::Media {
                        id: common::get_stable_uuid(format!("season:{series_key}:{s}")),
                        title: crate::addons::season_title(s),
                        kind: db::MediaKind::Season,
                        parent_id: Some(root.id),
                        grandparent_id: Some(root.id),
                        idx: Some(s),
                        parent_idx: Some(s),
                        grandparent: gp.clone(),
                        ..Default::default()
                    };
                    // Every episode row of a season carries the same season
                    // metadata, so any one of them will do.
                    if let Some(meta) =
                        meta.and_then(|m| item_meta(m.0, &db::MediaKind::Season))
                    {
                        meta.apply_to(&mut season);
                    }
                    mark_available(&mut season, earliest.as_deref());
                    season
                })
                .collect(),
        ))
    }

    /// The episodes of a season of a series this addon indexed under a local
    /// identity.
    pub(super) async fn local_episodes(
        &self,
        root: &db::Media,
        gp: &Arc<db::Media>,
        ctx: &AppContext,
    ) -> Result<Option<Vec<db::Media>>> {
        let (Some(series_key), Some(season_num)) = (self.own_local_key(gp), root.idx)
        else {
            return Ok(None);
        };
        let series_id = root
            .parent_id
            .unwrap_or(root.id);
        let files: Vec<(String, String, i64, Option<Json<LocalMeta>>)> =
            sqlx::query_as(
                "SELECT path, name, episode, local_meta FROM opendal_files \
             WHERE addon_id = ? AND media_kind = 'episode' \
               AND local_key = ? AND season = ? AND episode IS NOT NULL \
             ORDER BY episode",
            )
            .bind(self.addon_id)
            .bind(series_key)
            .bind(season_num)
            .fetch_all(&ctx.db)
            .await?;
        if files.is_empty() {
            return Ok(None);
        }

        Ok(Some(
            files
                .into_iter()
                .map(|(path, name, ep_num, meta)| {
                    let mut episode = db::Media {
                        id: common::get_stable_uuid(format!(
                            "episode:{series_key}:{season_num}:{ep_num}"
                        )),
                        kind: db::MediaKind::Episode,
                        parent_id: Some(root.id),
                        grandparent_id: Some(series_id),
                        grandparent: Some(gp.clone()),
                        idx: Some(ep_num),
                        parent_idx: Some(season_num),
                        stream_info: Some(crate::stream::StreamInfo {
                            descriptor: self.descriptor_for(&path),
                            name: Some(name),
                            service_cached: Some(true),
                            ..Default::default()
                        }),
                        ..Default::default()
                    };
                    if let Some(meta) =
                        meta.and_then(|m| item_meta(m.0, &db::MediaKind::Episode))
                    {
                        meta.apply_to(&mut episode);
                    }
                    mark_available(&mut episode, None);
                    episode
                })
                .collect(),
        ))
    }

    /// The stored metadata of a movie, series, season or episode this addon
    /// indexed under a local identity.
    async fn local_meta_of(
        &self,
        ctx: &AppContext,
        media: &db::Media,
    ) -> Result<Option<LocalMeta>> {
        let Some(key) = owner_of(media).and_then(|o| self.own_local_key(o)) else {
            return Ok(None);
        };
        let (season, episode) = match media.kind {
            db::MediaKind::Season => (media.idx, None),
            db::MediaKind::Episode => (media.parent_idx, media.idx),
            _ => (None, None),
        };
        let meta: Option<Json<LocalMeta>> = sqlx::query_scalar(
            "SELECT local_meta FROM opendal_files \
             WHERE addon_id = ? AND local_key = ? AND media_kind IN ('movie', 'episode') \
               AND local_meta IS NOT NULL \
               AND (? IS NULL OR season = ?) AND (? IS NULL OR episode = ?) \
             ORDER BY path LIMIT 1",
        )
        .bind(self.addon_id)
        .bind(key)
        .bind(season)
        .bind(season)
        .bind(episode)
        .bind(episode)
        .fetch_optional(&ctx.db)
        .await?;
        Ok(meta.and_then(|m| item_meta(m.0, &media.kind)))
    }

    /// Wraps a rescan: refreshes the local series whose episodes it changed
    /// and deletes artwork copies nothing refers to any more.
    pub(super) async fn local_rescan<F>(
        &self,
        ctx: &AppContext,
        scan: F,
    ) -> Result<crate::tasks::LibraryChange>
    where
        F: std::future::Future<Output = Result<crate::tasks::LibraryChange>>,
    {
        if !self.local_metadata {
            return scan.await;
        }
        let before = local_series_episodes(ctx, self.addon_id).await?;
        let change = scan.await?;
        let after = local_series_episodes(ctx, self.addon_id).await?;
        refresh_changed_local_series(ctx, &before, &after).await;
        match local_meta::collect_art_garbage(
            &ctx.db,
            &ctx.config
                .data_dir,
        )
        .await
        {
            Ok(0) => {}
            Ok(deleted) => debug!(deleted, "opendal: deleted unused artwork copies"),
            Err(e) => warn!(error = %e, "opendal: failed to collect unused artwork"),
        }
        Ok(change)
    }
}

#[async_trait]
impl MetaAddon for OpendalAddon {
    async fn supports(&self, media: &db::Media) -> bool {
        self.local_metadata
            && owner_of(media).is_some_and(|m| {
                is_local_only(m)
                    && self
                        .own_local_key(m)
                        .is_some()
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
            .map(|meta| {
                let mut patch = meta.patch_for(media);
                // A refresh clears what the patch leaves out, so it carries
                // the date the item became available.
                patch.digital_released_at = patch
                    .released_at
                    .or(media.digital_released_at)
                    .or_else(|| Some(Utc::now().naive_utc()));
                patch
            }))
    }
}

type EpisodeNumbers =
    HashMap<String, std::collections::BTreeSet<(Option<i64>, Option<i64>)>>;

/// The episode numbers indexed for each local series of an addon, keyed by
/// the series' local identity.
async fn local_series_episodes(
    ctx: &AppContext,
    addon_id: Uuid,
) -> Result<EpisodeNumbers> {
    let rows: Vec<(String, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT local_key, season, episode FROM opendal_files \
         WHERE addon_id = ? AND media_kind = 'episode' AND local_key IS NOT NULL",
    )
    .bind(addon_id)
    .fetch_all(&ctx.db)
    .await?;
    let mut series = EpisodeNumbers::new();
    for (key, season, episode) in rows {
        series
            .entry(key)
            .or_default()
            .insert((season, episode));
    }
    Ok(series)
}

/// Refreshes the metadata of each local series already in the library whose
/// episodes changed, so its new episodes are listed now rather than at its
/// next scheduled refresh. A series not in the library yet is imported with
/// its episodes by the catalog import.
async fn refresh_changed_local_series(
    ctx: &AppContext,
    before: &EpisodeNumbers,
    after: &EpisodeNumbers,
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
        if let Some(id) = id
            && let Ok(Some(media)) = db::Media::get_by_id(&ctx.db, &id).await
        {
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

// ---------------------------------------------------------------------------
// Scanning
// ---------------------------------------------------------------------------

/// What a file's sidecars say, read before it is matched.
pub(super) struct LocalFile {
    /// The file's own NFO says it is a movie in a series library, or an
    /// episode in a movie library (`Some(true)`), or that it is of this
    /// library's kind (`Some(false)`).
    pub(super) other_kind: Option<bool>,
    /// The NFO gives the item ids of its own and none of a provider, so
    /// neither a title search nor an earlier match is to be trusted.
    pub(super) off_provider: bool,
    /// Provider ids the NFO names; for an episode, its series'.
    ids: SidecarIds,
    title: Option<String>,
    season: Option<i64>,
    episode: Option<i64>,
    series_dir: Option<String>,
    season_dir: Option<String>,
    /// The movie folder whose videos are all versions of one film.
    versions_dir: Option<String>,
    meta: LocalMeta,
}

impl LocalFile {
    /// `ids` with the provider ids the NFO names added where they are missing.
    pub(super) fn add_ids(
        file: Option<&Self>,
        mut ids: db::ExternalIds,
    ) -> db::ExternalIds {
        if let Some(nfo) = file.map(|f| {
            f.ids
                .to_external_ids()
        }) {
            ids.imdb = ids
                .imdb
                .or(nfo.imdb);
            ids.tmdb = ids
                .tmdb
                .or(nfo.tmdb);
            ids.tvdb = ids
                .tvdb
                .or(nfo.tvdb);
        }
        ids
    }
}

/// The local identity and metadata of an unmatched file's row.
pub(super) struct LocalRow {
    pub(super) key: String,
    pub(super) meta: Option<Json<LocalMeta>>,
}

/// Reads the sidecars of the files of one scan, each folder listing, NFO and
/// image once.
pub(super) struct LocalScan {
    addon_id: Uuid,
    media_kind: OpendalKind,
    art_dir: PathBuf,
    /// Store paths of the copies earlier scans made, by their `source`.
    previous_art: HashMap<String, String>,
    /// File names of each folder by their lowercased form.
    listings: HashMap<String, Arc<HashMap<String, String>>>,
    /// Whether each movie folder holds versions of one film.
    versions: HashMap<String, bool>,
    nfo: HashMap<String, Arc<Vec<Nfo>>>,
    /// Copies made this scan, by the image's path.
    art: HashMap<String, Option<LocalImage>>,
}

impl LocalScan {
    /// The reader for a scan of `addon`, or `None` when it does not list
    /// unmatched files; then the files it listed before are dropped.
    pub(super) async fn start(
        ctx: &AppContext,
        addon_id: Uuid,
        cfg: &serde_json::Value,
        media_kind: OpendalKind,
        is_local: bool,
    ) -> Result<Option<Self>> {
        if !is_local || !enabled(cfg, media_kind) {
            sqlx::query(
                "DELETE FROM opendal_files WHERE addon_id = ? AND local_key IS NOT NULL",
            )
            .bind(addon_id)
            .execute(&ctx.db)
            .await?;
            return Ok(None);
        }
        let stored: Vec<Json<LocalMeta>> = sqlx::query_scalar(
            "SELECT local_meta FROM opendal_files \
             WHERE addon_id = ? AND local_meta IS NOT NULL",
        )
        .bind(addon_id)
        .fetch_all(&ctx.db)
        .await?;
        let previous_art = stored
            .iter()
            .flat_map(|meta| meta.all_images())
            .map(|image| {
                (
                    image
                        .source
                        .clone(),
                    image
                        .path
                        .clone(),
                )
            })
            .collect();
        Ok(Some(Self {
            addon_id,
            media_kind,
            art_dir: local_meta::local_art_dir(
                &ctx.config
                    .data_dir,
            ),
            previous_art,
            listings: Default::default(),
            versions: Default::default(),
            nfo: Default::default(),
            art: Default::default(),
        }))
    }

    /// The real path of the file `name` in `dir`, matched case-insensitively.
    async fn find(&mut self, dir: &str, name: &str) -> Option<String> {
        self.listing(dir)
            .await
            .get(&name.to_lowercase())
            .map(|real| join(dir, real))
    }

    /// Whether every video in the movie folder `dir`, extras aside, is a
    /// version of the one film the folder is named after.
    async fn is_versions_dir(&mut self, dir: &str) -> bool {
        if let Some(known) = self
            .versions
            .get(dir)
        {
            return *known;
        }
        let folder = dir
            .rsplit('/')
            .next()
            .unwrap_or(dir);
        let versions = self
            .listing(dir)
            .await
            .values()
            .filter_map(|name| name.rsplit_once('.'))
            .filter(|(stem, ext)| {
                let ext = ext.to_ascii_lowercase();
                (ext == "strm"
                    || remux_sdks::remux::VideoContainer::parse_known(&ext).is_some())
                    && !is_extra_stem(stem)
            })
            .all(|(stem, _)| is_version_of(folder, stem));
        self.versions
            .insert(dir.to_string(), versions);
        versions
    }

    /// The file names of `dir` by their lowercased form.
    async fn listing(&mut self, dir: &str) -> Arc<HashMap<String, String>> {
        match self
            .listings
            .get(dir)
        {
            Some(listing) => listing.clone(),
            None => {
                let mut names = HashMap::new();
                if let Ok(mut entries) = tokio::fs::read_dir(dir).await {
                    while let Ok(Some(entry)) = entries
                        .next_entry()
                        .await
                    {
                        if let Some(name) = entry
                            .file_name()
                            .to_str()
                        {
                            names.insert(name.to_lowercase(), name.to_string());
                        }
                    }
                }
                let listing = Arc::new(names);
                self.listings
                    .insert(dir.to_string(), listing.clone());
                listing
            }
        }
    }

    async fn nfo(&mut self, dir: &str, name: &str) -> Option<Arc<Vec<Nfo>>> {
        let path = self
            .find(dir, name)
            .await?;
        if let Some(docs) = self
            .nfo
            .get(&path)
        {
            return Some(docs.clone());
        }
        let docs = Arc::new(
            read_limited(&path, MAX_NFO_BYTES)
                .await
                .map(|bytes| nfo::parse(&bytes))
                .unwrap_or_default(),
        );
        self.nfo
            .insert(path, docs.clone());
        Some(docs)
    }

    /// Reads the NFO files of the video at `path`, which was listed below the
    /// library folder `root`.
    pub(super) async fn identify(&mut self, root: &str, path: &str) -> LocalFile {
        let dir = parent_of(path).to_string();
        let file_name = path
            .rsplit('/')
            .next()
            .unwrap_or(path);
        let stem = stem_without_ext(file_name).to_string();
        let own = self
            .nfo(&dir, &format!("{stem}.nfo"))
            .await;
        let has = |kind| {
            own.as_deref()
                .is_some_and(|docs| {
                    docs.iter()
                        .any(|d| d.kind == kind)
                })
        };
        let (mine, other) = match self.media_kind {
            OpendalKind::Episode => (NfoKind::Episode, NfoKind::Movie),
            _ => (NfoKind::Movie, NfoKind::Episode),
        };
        let other_kind = if has(mine) {
            Some(false)
        } else if has(other) {
            Some(true)
        } else {
            None
        };

        if self.media_kind != OpendalKind::Episode {
            let docs = match own {
                Some(docs) => Some(docs),
                None => {
                    self.nfo(&dir, "movie.nfo")
                        .await
                }
            };
            let doc = docs
                .as_deref()
                .and_then(|docs| nfo::first_of(docs, NfoKind::Movie));
            let meta = doc
                .map(|d| {
                    d.meta
                        .clone()
                })
                .unwrap_or_default();
            let in_library_root =
                dir.trim_end_matches('/') == root.trim_end_matches('/');
            let versions_dir = (!in_library_root
                && self
                    .is_versions_dir(&dir)
                    .await)
                .then(|| dir.clone());
            return LocalFile {
                other_kind,
                off_provider: doc.is_some_and(Nfo::is_off_provider),
                ids: meta
                    .ids
                    .clone(),
                title: meta
                    .title
                    .clone(),
                season: None,
                episode: None,
                series_dir: None,
                season_dir: None,
                versions_dir,
                meta,
            };
        }

        // The series folder is the first folder below the library folder; a
        // file directly in the library folder has none.
        let below = path
            .strip_prefix(root.trim_end_matches('/'))
            .unwrap_or(path)
            .trim_start_matches('/');
        let series_dir = below
            .split_once('/')
            .map(|(folder, _)| join(root, folder));
        let season_dir = series_dir
            .as_deref()
            .filter(|series| *series != dir)
            .map(|_| dir.clone());

        let show = match &series_dir {
            Some(series_dir) => {
                self.nfo(series_dir, "tvshow.nfo")
                    .await
            }
            None => None,
        };
        let show = show
            .as_deref()
            .and_then(|docs| nfo::first_of(docs, NfoKind::TvShow))
            .cloned();
        let ep = own
            .as_deref()
            .and_then(|docs| nfo::episode(docs));
        let mut season = ep
            .as_ref()
            .and_then(|e| e.season);
        let mut season_title = None;
        if let Some(season_dir) = &season_dir
            && let Some(docs) = self
                .nfo(season_dir, "season.nfo")
                .await
            && let Some(doc) = nfo::first_of(&docs, NfoKind::Season)
        {
            season = season.or(doc.season);
            season_title = doc
                .meta
                .title
                .clone();
        }

        let mut series = show
            .as_ref()
            .map(|s| {
                s.meta
                    .clone()
            })
            .unwrap_or_default();
        if series
            .title
            .is_none()
        {
            series.title = ep
                .as_ref()
                .and_then(|e| {
                    e.show_title
                        .clone()
                })
                .or_else(|| {
                    below
                        .split_once('/')
                        .map(|(folder, _)| folder_title(folder))
                });
        }
        let ids = std::mem::take(&mut series.ids);
        let episode = LocalMeta {
            // Ids in an episode NFO are the episode's, not the series'.
            ids: Default::default(),
            ..ep.as_ref()
                .map(|e| {
                    e.meta
                        .clone()
                })
                .unwrap_or_default()
        };
        LocalFile {
            other_kind,
            off_provider: ep
                .as_ref()
                .is_some_and(Nfo::is_off_provider)
                || show
                    .as_ref()
                    .is_some_and(Nfo::is_off_provider),
            ids,
            title: series
                .title
                .clone(),
            season,
            episode: ep.and_then(|e| e.episode),
            series_dir,
            season_dir,
            versions_dir: None,
            meta: LocalMeta {
                season_title,
                series: Some(Box::new(series)),
                ..episode
            },
        }
    }

    /// The row fields of a file that no provider matched: its title, season
    /// and episode (the NFO's when it gives them) and its local identity.
    /// `None` for an episode with no season and episode number.
    pub(super) async fn unmatched(
        &mut self,
        file: LocalFile,
        path: &str,
        title: Option<String>,
        season: Option<i64>,
        episode: Option<i64>,
    ) -> Option<(Option<String>, Option<i64>, Option<i64>, LocalRow)> {
        let title = file
            .title
            .clone()
            .or(title);
        let dir = parent_of(path);
        let stem = stem_without_ext(
            path.rsplit('/')
                .next()
                .unwrap_or(path),
        );
        let mut meta = file.meta;

        if self.media_kind != OpendalKind::Episode {
            // Versions of one film share the identity of their folder.
            let key = match &file.versions_dir {
                Some(folder) => format!("{}movie:{folder}", key_prefix(self.addon_id)),
                None => format!("{}movie:{dir}/{stem}", key_prefix(self.addon_id)),
            };
            meta.images = self
                .artwork(
                    ArtLevel::Movie,
                    stem,
                    ArtDirs {
                        file_dir: dir,
                        series_dir: None,
                        season_dir: None,
                    },
                )
                .await;
            let row = LocalRow {
                key,
                meta: (!meta.is_empty()).then_some(Json(meta)),
            };
            return Some((title, None, None, row));
        }

        let season = file
            .season
            .or(season);
        let episode = file
            .episode
            .or(episode);
        let (Some(season_num), Some(_)) = (season, episode) else {
            return None;
        };
        let key = match &file.series_dir {
            Some(series_dir) => {
                format!("{}series:{series_dir}", key_prefix(self.addon_id))
            }
            None => {
                let root = parent_of(path);
                format!(
                    "{}series:{root}/{}",
                    key_prefix(self.addon_id),
                    title
                        .as_deref()
                        .unwrap_or(stem)
                )
            }
        };
        let dirs = ArtDirs {
            file_dir: dir,
            series_dir: file
                .series_dir
                .as_deref(),
            season_dir: file
                .season_dir
                .as_deref(),
        };
        let series_images = self
            .artwork(ArtLevel::Series, stem, dirs)
            .await;
        if let Some(series) = meta
            .series
            .as_mut()
        {
            series.images = series_images;
        }
        meta.season_images = self
            .artwork(ArtLevel::Season(season_num), stem, dirs)
            .await;
        meta.images = self
            .artwork(ArtLevel::Episode, stem, dirs)
            .await;
        if meta
            .series
            .as_ref()
            .is_some_and(|s| s.is_empty())
        {
            meta.series = None;
        }
        let row = LocalRow {
            key,
            meta: (!meta.is_empty()).then_some(Json(meta)),
        };
        Some((title, season, episode, row))
    }

    /// The artwork of `level`: the first image found per image kind.
    async fn artwork(
        &mut self,
        level: ArtLevel,
        stem: &str,
        dirs: ArtDirs<'_>,
    ) -> Vec<LocalImage> {
        let mut images: Vec<LocalImage> = Vec::new();
        for candidate in local_meta::artwork::candidates(level, stem, dirs) {
            if images
                .iter()
                .any(|i| i.kind == candidate.kind)
            {
                continue;
            }
            let mut found = None;
            for ext in local_meta::artwork::IMAGE_EXTENSIONS {
                found = self
                    .find(&candidate.dir, &format!("{}.{ext}", candidate.base))
                    .await;
                if found.is_some() {
                    break;
                }
            }
            let Some(path) = found else {
                continue;
            };
            let copied = match self
                .art
                .get(&path)
            {
                Some(copied) => copied.clone(),
                None => {
                    let copied = self
                        .copy_art(&path, candidate.kind)
                        .await;
                    self.art
                        .insert(path, copied.clone());
                    copied
                }
            };
            if let Some(image) = copied {
                images.push(LocalImage {
                    kind: candidate.kind,
                    ..image
                });
            }
        }
        images
    }

    /// A copy of the image at `path` in the local-art store, made when the
    /// image is new or changed.
    async fn copy_art(&self, path: &str, kind: db::ImageKind) -> Option<LocalImage> {
        let meta = tokio::fs::metadata(path)
            .await
            .ok()?;
        let modified = meta
            .modified()
            .ok()
            .and_then(|m| {
                m.duration_since(std::time::UNIX_EPOCH)
                    .ok()
            })
            .map_or(0, |d| d.as_secs());
        let source = format!("{path}|{}|{modified}", meta.len());
        if let Some(stored) = self
            .previous_art
            .get(&source)
            .filter(|stored| std::path::Path::new(stored).exists())
        {
            return Some(LocalImage {
                kind,
                path: stored.clone(),
                source,
            });
        }
        let bytes = read_limited(path, MAX_ART_BYTES).await?;
        let stored = local_meta::store_art(&self.art_dir, path, &bytes)
            .await
            .inspect_err(|e| warn!(path, error = %e, "opendal: failed to copy artwork"))
            .ok()?;
        Some(LocalImage {
            kind,
            path: stored,
            source,
        })
    }
}

async fn read_limited(path: &str, limit: u64) -> Option<Vec<u8>> {
    match tokio::fs::metadata(path).await {
        Ok(meta) if meta.len() > limit => {
            debug!(path, "opendal: sidecar too large, ignoring");
            return None;
        }
        Ok(_) => {}
        Err(e) => {
            warn!(path, error = %e, "opendal: failed to read sidecar");
            return None;
        }
    }
    tokio::fs::read(path)
        .await
        .inspect_err(|e| warn!(path, error = %e, "opendal: failed to read sidecar"))
        .ok()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use futures::StreamExt;
    use remux_sdks::stremio::ResourceType;

    use super::*;
    use crate::{
        Config,
        addons::{
            Addon, AddonPresetRef, CatalogAddon, IndexAddon, StreamAddon,
            SubtitleAddon, SubtitleQuery, TreeAddon,
        },
        common::ProgressReporter,
        integration_test::{TestGuard, new_test_server_with_config},
    };

    fn write_files(dir: &std::path::Path, files: &[(&str, &[u8])]) {
        for (rel, content) in files {
            let full = dir.join(rel);
            std::fs::create_dir_all(
                full.parent()
                    .unwrap(),
            )
            .unwrap();
            std::fs::write(full, content).unwrap();
        }
    }

    fn tmdb_finding_nothing() -> httpmock::MockServer {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path_contains("/search/");
            then.status(200)
                .json_body(serde_json::json!({
                    "page": 1, "results": [], "total_pages": 0, "total_results": 0
                }));
        });
        tmdb
    }

    struct Library {
        ctx: AppContext,
        _guard: TestGuard,
        _data: tempfile::TempDir,
        addon: OpendalAddon,
        db_addon: Addon,
    }

    impl Library {
        async fn new(
            tmdb: &httpmock::MockServer,
            dir: &std::path::Path,
            media_kind: &str,
            local_metadata: bool,
        ) -> Self {
            let data = tempfile::tempdir().unwrap();
            let (_, guard) = new_test_server_with_config(Config {
                database_url: Some("sqlite::memory:".into()),
                torrent_http_port: None,
                disable_dht: true,
                tmdb_base_url: tmdb.base_url(),
                data_dir: data
                    .path()
                    .to_path_buf(),
                ..Default::default()
            })
            .await
            .unwrap();
            let ctx = guard
                .0
                .clone();
            let root = dir
                .to_str()
                .unwrap()
                .to_string();
            let now = Utc::now().naive_utc();
            let db_addon = Addon {
                id: Uuid::new_v4(),
                name: "test-local".to_string(),
                preset: AddonPresetRef {
                    kind: "opendal-local".to_string(),
                    config: serde_json::json!({
                        "media_kind": media_kind,
                        "paths": [root],
                        "local_metadata": local_metadata,
                    })
                    .into(),
                },
                resources: vec![
                    ResourceType::Stream,
                    ResourceType::Catalog,
                    ResourceType::Meta,
                ],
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
            let media_kind: OpendalKind = media_kind
                .parse()
                .unwrap();
            let addon = OpendalAddon {
                addon_id: db_addon.id,
                operator: Arc::new(
                    opendal::Operator::new(
                        opendal::services::Fs::default().root(&root),
                    )
                    .unwrap()
                    .finish(),
                ),
                root,
                backend: "local".to_string(),
                media_kind,
                local_metadata: local_metadata && media_kind != OpendalKind::Track,
            };
            let library = Self {
                ctx,
                _guard: guard,
                _data: data,
                addon,
                db_addon,
            };
            library
                .scan()
                .await;
            library
        }

        async fn scan(&self) {
            self.addon
                .refresh_index(
                    &self.ctx,
                    &self.db_addon,
                    ProgressReporter::new(Arc::new(AtomicU64::new(0))),
                )
                .await
                .unwrap();
        }

        async fn catalog(&self) -> Vec<db::Media> {
            self.addon
                .catalog_stream(&self.ctx, "files")
                .await
                .unwrap()
                .unwrap()
                .collect()
                .await
        }

        async fn children(&self, root: &db::Media) -> Vec<db::Media> {
            self.addon
                .get_children(root, &self.ctx)
                .await
                .unwrap()
                .unwrap_or_default()
        }

        async fn rows(&self) -> Vec<(String, Option<String>, Option<String>)> {
            sqlx::query_as(
                "SELECT name, imdb_id, local_key FROM opendal_files \
                 WHERE addon_id = ? ORDER BY name",
            )
            .bind(
                self.db_addon
                    .id,
            )
            .fetch_all(
                &self
                    .ctx
                    .db,
            )
            .await
            .unwrap()
        }
    }

    fn image_path(media: &db::Media, kind: db::ImageKind) -> Option<String> {
        media
            .images
            .iter()
            .find(|i| i.image_type == kind.to_string())
            .map(|i| {
                i.path
                    .clone()
            })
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
  <uniqueid type=\"sportarr\" default=\"true\">ev-174552</uniqueid>
</episodedetails>";

    const F1_TVSHOW_NFO: &[u8] = b"<tvshow><title>Formula 1</title>\
        <plot>The pinnacle of motorsport.</plot><genre>Motorsport</genre>\
        <uniqueid type=\"sportarr\" default=\"true\">lg-4370</uniqueid></tvshow>";

    const RACE: &str = "Formula 1/Season 2026/Formula 1 - S2026E91 - Singapore Grand Prix - Race - WEBDL-2160p";

    #[tokio::test]
    async fn unmatched_files_are_skipped_when_off() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[("Home Videos/Birthday Party 2026.mkv", b"fake")],
        );
        let lib =
            Library::new(&tmdb_finding_nothing(), dir.path(), "movie", false).await;
        assert!(
            lib.rows()
                .await
                .is_empty()
        );
        assert!(
            lib.catalog()
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_failed_title_search_does_not_list_a_file_as_local() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[("Home Videos/Birthday Party 2026.mkv", b"fake")],
        );
        let tmdb = httpmock::MockServer::start();
        let mut failing = tmdb.mock(|when, then| {
            when.path_contains("/search/");
            then.status(503);
        });
        let lib = Library::new(&tmdb, dir.path(), "movie", true).await;
        assert!(
            lib.rows()
                .await
                .is_empty()
        );

        failing.delete();
        tmdb.mock(|when, then| {
            when.path_contains("/search/");
            then.status(200)
                .json_body(serde_json::json!({
                    "page": 1, "results": [], "total_pages": 0, "total_results": 0
                }));
        });
        lib.scan()
            .await;
        let rows = lib
            .rows()
            .await;
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0]
                .2
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_failed_title_search_keeps_a_listed_local_file() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[("Home Videos/Birthday Party 2026.mkv", b"fake")],
        );
        let tmdb = httpmock::MockServer::start();
        let lib =
            Library::new(&tmdb_finding_nothing(), dir.path(), "movie", true).await;
        let before = lib
            .rows()
            .await;
        assert_eq!(before.len(), 1);

        // A server that is down, in place of the one that answered.
        let mut ctx = lib
            .ctx
            .clone();
        ctx.config
            .tmdb_base_url = tmdb.base_url();
        let failing = tmdb.mock(|when, then| {
            when.path_contains("/search/");
            then.status(503);
        });
        lib.addon
            .refresh_index(
                &ctx,
                &lib.db_addon,
                ProgressReporter::new(Arc::new(AtomicU64::new(0))),
            )
            .await
            .unwrap();
        assert!(failing.hits() > 0);
        assert_eq!(
            lib.rows()
                .await,
            before
        );
    }

    #[tokio::test]
    async fn versions_of_a_film_in_its_folder_are_one_movie() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Our Wedding (2019)/Our Wedding (2019) - 1080p.mkv", b"fake"),
                (
                    "Our Wedding (2019)/Our Wedding (2019) [Director's Cut].mkv",
                    b"fake",
                ),
                ("Our Wedding (2019)/Our Wedding (2019)-trailer.mkv", b"fake"),
                ("Holidays/Beach.mkv", b"fake"),
                ("Holidays/Holidays - Mountains.mkv", b"fake"),
            ],
        );
        let lib =
            Library::new(&tmdb_finding_nothing(), dir.path(), "movie", true).await;
        let rows = lib
            .rows()
            .await;
        assert_eq!(rows.len(), 4);
        let key_of = |name: &str| {
            rows.iter()
                .find(|r| r.0 == name)
                .and_then(|r| {
                    r.2.clone()
                })
                .unwrap()
        };
        assert_eq!(
            key_of("Our Wedding (2019) - 1080p.mkv"),
            key_of("Our Wedding (2019) [Director's Cut].mkv")
        );
        // A folder with a video that is not named after it holds separate films.
        assert_ne!(key_of("Beach.mkv"), key_of("Holidays - Mountains.mkv"));
        assert_eq!(
            lib.catalog()
                .await
                .len(),
            3
        );
    }

    #[tokio::test]
    async fn unmatched_movie_is_listed_under_a_local_identity() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Home Videos/Birthday Party 2026.mkv", b"fake"),
                ("Home Videos/Birthday Party 2026.en.srt", b"sub"),
                (
                    "Home Videos/Birthday Party 2026.nfo",
                    b"<movie><title>Ella's Birthday</title><plot>Cake.</plot>\
                      <premiered>2026-05-02</premiered><genre>Family</genre></movie>",
                ),
                ("Home Videos/Birthday Party 2026-poster.jpg", b"poster"),
                ("Home Videos/fanart.PNG", b"fanart"),
                ("Home Videos/Unrelated Clip.mkv", b"fake"),
            ],
        );
        let lib =
            Library::new(&tmdb_finding_nothing(), dir.path(), "movie", true).await;

        let items = lib
            .catalog()
            .await;
        assert_eq!(items.len(), 2);
        let movie = items
            .iter()
            .find(|m| m.title == "Ella's Birthday")
            .unwrap();
        let root = dir
            .path()
            .to_str()
            .unwrap();
        let key = format!(
            "opendal:{}:movie:{root}/Home Videos/Birthday Party 2026",
            lib.db_addon
                .id
        );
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
        assert!(is_local_only(movie));
        assert_eq!(
            movie
                .description
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("Cake.")
        );
        assert_eq!(
            movie
                .released_at
                .map(|d| d.date()),
            chrono::NaiveDate::from_ymd_opt(2026, 5, 2)
        );
        let art_dir = local_meta::local_art_dir(
            &lib.ctx
                .config
                .data_dir,
        );
        let poster = image_path(movie, db::ImageKind::Primary).unwrap();
        assert!(
            poster.starts_with(
                art_dir
                    .to_str()
                    .unwrap()
            ),
            "{poster}"
        );
        assert_eq!(std::fs::read(&poster).unwrap(), b"poster");
        assert!(image_path(movie, db::ImageKind::Backdrop).is_some());

        let other = items
            .iter()
            .find(|m| m.title == "Unrelated Clip")
            .unwrap();
        assert!(
            other
                .digital_released_at
                .is_some(),
            "a dateless item is available"
        );

        let streams = lib
            .addon
            .get_streams(movie, &lib.ctx, None)
            .await
            .unwrap();
        assert_eq!(streams.len(), 1);
        let subs = lib
            .addon
            .subtitle_fetch(
                movie,
                &SubtitleQuery::default(),
                &lib.ctx
                    .db,
            )
            .await
            .unwrap();
        assert_eq!(subs.len(), 1);

        assert!(MetaAddon::supports(&lib.addon, movie).await);
        let patch = lib
            .addon
            .meta_fetch(movie, &lib.ctx, &Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(patch.title, "Ella's Birthday");
    }

    #[tokio::test]
    async fn unmatched_series_is_described_by_its_nfo_files() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Formula 1/tvshow.nfo", F1_TVSHOW_NFO),
                ("Formula 1/poster.jpg", b"show poster"),
                ("Formula 1/season2026-poster.jpg", b"season poster"),
                (
                    "Formula 1/Season 2026/season.nfo",
                    b"<season><title>2026 World Championship</title><seasonnumber>2026</seasonnumber></season>",
                ),
                (&format!("{RACE}.mkv"), b"fake"),
                (&format!("{RACE}.nfo"), SPORTARR_RACE_NFO),
                (&format!("{RACE}.en.srt"), b"sub"),
                (&format!("{RACE}-thumb.jpg"), b"thumb"),
                ("Formula 1/Season 2026/Paddock Walk.mkv", b"fake"),
            ],
        );
        let lib =
            Library::new(&tmdb_finding_nothing(), dir.path(), "episode", true).await;

        let rows = lib
            .rows()
            .await;
        assert!(
            !rows
                .iter()
                .any(|(name, ..)| name == "Paddock Walk.mkv"),
            "an episode without a number has no place in the series"
        );

        let series = lib
            .catalog()
            .await
            .remove(0);
        assert_eq!(series.title, "Formula 1");
        assert_eq!(
            series
                .description
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("The pinnacle of motorsport.")
        );
        assert!(image_path(&series, db::ImageKind::Primary).is_some());
        assert!(is_local_only(&series));

        let seasons = lib
            .children(&series)
            .await;
        assert_eq!(seasons.len(), 1);
        assert_eq!(seasons[0].idx, Some(2026));
        assert_eq!(seasons[0].title, "2026 World Championship");
        assert!(image_path(&seasons[0], db::ImageKind::Primary).is_some());

        let episodes = lib
            .children(&seasons[0])
            .await;
        assert_eq!(episodes.len(), 1);
        let race = &episodes[0];
        assert_eq!(race.idx, Some(91));
        assert_eq!(race.title, "Singapore Grand Prix - Race");
        assert!(image_path(race, db::ImageKind::Primary).is_some());

        assert!(StreamAddon::supports(&lib.addon, race));
        assert_eq!(
            lib.addon
                .get_streams(race, &lib.ctx, None)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(SubtitleAddon::supports(&lib.addon, race));
        assert_eq!(
            lib.addon
                .subtitle_fetch(
                    race,
                    &SubtitleQuery::default(),
                    &lib.ctx
                        .db
                )
                .await
                .unwrap()
                .len(),
            1
        );
        let patch = lib
            .addon
            .meta_fetch(&seasons[0], &lib.ctx, &Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(patch.title, "2026 World Championship");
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
            ],
        );
        let lib =
            Library::new(&tmdb_finding_nothing(), dir.path(), "movie", true).await;
        assert!(is_local_only(
            &lib.catalog()
                .await[0]
        ));

        write_files(
            dir.path(),
            &[(
                "Films/Some Film.nfo",
                b"<movie><title>Some Film</title><uniqueid type=\"imdb\">tt0111161</uniqueid></movie>",
            )],
        );
        lib.scan()
            .await;
        let items = lib
            .catalog()
            .await;
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0]
                .external_ids
                .imdb
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("tt0111161")
        );
        let subs = lib
            .addon
            .subtitle_fetch(
                &items[0],
                &SubtitleQuery::default(),
                &lib.ctx
                    .db,
            )
            .await
            .unwrap();
        assert_eq!(subs.len(), 1, "the subtitle moves with its movie");
    }

    #[tokio::test]
    async fn an_off_provider_nfo_overrules_a_title_search_match() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Formula 1/tvshow.nfo", F1_TVSHOW_NFO),
                ("Formula 1/Season 1/Formula 1 - S01E01.mkv", b"fake"),
                (
                    "Formula 1/Season 1/Formula 1 - S01E01.nfo",
                    SPORTARR_RACE_NFO,
                ),
            ],
        );
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/search/tv");
            then.status(200)
                .json_body(serde_json::json!({
                    "results": [{"id": 89523, "name": "Formula 1: Drive to Survive"}]
                }));
        });
        tmdb.mock(|when, then| {
            when.path("/tv/89523");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 89523, "external_ids": { "imdb_id": "tt8289930" }
                }));
        });

        // Without local metadata the title search matches the wrong show.
        let mut lib = Library::new(&tmdb, dir.path(), "episode", false).await;
        let rows = lib
            .rows()
            .await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]
                .1
                .as_deref(),
            Some("tt8289930")
        );

        lib.addon
            .local_metadata = true;
        lib.db_addon
            .preset
            .config = serde_json::json!({
            "media_kind": "episode",
            "paths": [dir.path().to_str().unwrap()],
            "local_metadata": true,
        })
        .into();
        lib.scan()
            .await;
        let rows = lib
            .rows()
            .await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, None);
        assert!(
            rows[0]
                .2
                .is_some()
        );
        let numbers: (Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT season, episode FROM opendal_files WHERE addon_id = ?",
        )
        .bind(
            lib.db_addon
                .id,
        )
        .fetch_one(
            &lib.ctx
                .db,
        )
        .await
        .unwrap();
        assert_eq!(numbers, (Some(2026), Some(91)), "numbered by the NFO");
        assert_eq!(
            lib.catalog()
                .await[0]
                .title,
            "Formula 1"
        );
    }

    #[tokio::test]
    async fn turning_local_metadata_off_drops_unmatched_files() {
        let dir = tempfile::tempdir().unwrap();
        write_files(dir.path(), &[("Show/Season 1/Show - S01E01.mkv", b"fake")]);
        let mut lib =
            Library::new(&tmdb_finding_nothing(), dir.path(), "episode", true).await;
        assert_eq!(
            lib.rows()
                .await
                .len(),
            1
        );

        lib.addon
            .local_metadata = false;
        lib.db_addon
            .preset
            .config = serde_json::json!({
            "media_kind": "episode",
            "paths": [dir.path().to_str().unwrap()],
        })
        .into();
        lib.scan()
            .await;
        assert!(
            lib.rows()
                .await
                .is_empty()
        );
        assert!(
            lib.catalog()
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_movie_nfo_keeps_a_file_out_of_a_series_library() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Mixed/Show - S01E01.mkv", b"fake"),
                ("Mixed/Show - S01E02.mkv", b"fake"),
                (
                    "Mixed/Show - S01E02.nfo",
                    b"<movie><title>Show: The Movie</title></movie>",
                ),
            ],
        );
        let lib =
            Library::new(&tmdb_finding_nothing(), dir.path(), "episode", true).await;
        let names: Vec<String> = lib
            .rows()
            .await
            .into_iter()
            .map(|(name, ..)| name)
            .collect();
        assert_eq!(names, ["Show - S01E01.mkv"]);
    }

    async fn serve_local_meta(lib: &Library) {
        lib.ctx
            .addons
            .reload(
                &lib.ctx
                    .db,
                &lib.ctx
                    .config,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_refresh_keeps_the_season_name_from_its_nfo() {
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
        let lib =
            Library::new(&tmdb_finding_nothing(), dir.path(), "episode", true).await;
        serve_local_meta(&lib).await;
        let mut series = lib
            .catalog()
            .await
            .remove(0);
        series
            .save(
                &lib.ctx
                    .db,
            )
            .await
            .unwrap();
        lib.ctx
            .addons
            .process_meta_batch(vec![series.clone()], &lib.ctx, true, None)
            .await
            .unwrap();

        let seasons: Vec<(i64, String)> = sqlx::query_as(
            "SELECT idx, title FROM media WHERE kind = 'season' AND parent_id = ? ORDER BY idx",
        )
        .bind(series.id)
        .fetch_all(&lib.ctx.db)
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
    async fn a_refresh_keeps_an_undated_movie_available() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Home Videos/Birthday Party.mkv", b"fake"),
                (
                    "Home Videos/Birthday Party.nfo",
                    b"<movie><title>Ella's Birthday</title><plot>Cake.</plot></movie>",
                ),
            ],
        );
        let lib =
            Library::new(&tmdb_finding_nothing(), dir.path(), "movie", true).await;
        serve_local_meta(&lib).await;
        let mut movie = lib
            .catalog()
            .await
            .remove(0);
        let listed = movie.digital_released_at;
        assert!(listed.is_some());
        movie
            .save(
                &lib.ctx
                    .db,
            )
            .await
            .unwrap();
        lib.ctx
            .addons
            .process_meta_batch(vec![movie.clone()], &lib.ctx, true, None)
            .await
            .unwrap();

        let stored: (Option<chrono::NaiveDateTime>, Option<String>) = sqlx::query_as(
            "SELECT digital_released_at, description FROM media WHERE id = ?",
        )
        .bind(movie.id)
        .fetch_one(
            &lib.ctx
                .db,
        )
        .await
        .unwrap();
        assert_eq!(stored, (listed, Some("Cake.".to_string())));
    }

    #[tokio::test]
    async fn a_rescan_lists_a_new_episode_of_a_local_series() {
        let dir = tempfile::tempdir().unwrap();
        write_files(dir.path(), &[("Show/Season 1/Show - S01E01.mkv", b"fake")]);
        let lib =
            Library::new(&tmdb_finding_nothing(), dir.path(), "episode", true).await;
        serve_local_meta(&lib).await;
        let mut series = lib
            .catalog()
            .await
            .remove(0);
        series
            .save(
                &lib.ctx
                    .db,
            )
            .await
            .unwrap();
        lib.ctx
            .addons
            .process_meta_batch(vec![series.clone()], &lib.ctx, false, None)
            .await
            .unwrap();
        let episodes = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT idx FROM media WHERE kind = 'episode' AND grandparent_id = ? ORDER BY idx",
            )
            .bind(series.id)
            .fetch_all(&lib.ctx.db)
            .await
            .unwrap()
        };
        assert_eq!(episodes().await, [1]);

        write_files(dir.path(), &[("Show/Season 1/Show - S01E02.mkv", b"fake")]);
        lib.scan()
            .await;
        assert_eq!(episodes().await, [1, 2]);
    }

    #[tokio::test]
    async fn unused_artwork_copies_are_collected() {
        let dir = tempfile::tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Films/Some Film.mkv", b"fake"),
                ("Films/Some Film-poster.jpg", b"old poster"),
            ],
        );
        let lib =
            Library::new(&tmdb_finding_nothing(), dir.path(), "movie", true).await;
        let old = image_path(
            &lib.catalog()
                .await[0],
            db::ImageKind::Primary,
        )
        .unwrap();

        write_files(
            dir.path(),
            &[("Films/Some Film-poster.jpg", b"a newer poster")],
        );
        // Ages the old copy past the grace period a running scan gets.
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(past)
            .unwrap();
        lib.scan()
            .await;
        let new = image_path(
            &lib.catalog()
                .await[0],
            db::ImageKind::Primary,
        )
        .unwrap();
        assert_ne!(new, old);
        assert_eq!(std::fs::read(&new).unwrap(), b"a newer poster");
        assert!(!std::path::Path::new(&old).exists());
    }

    #[test]
    fn only_local_video_libraries_list_unmatched_files() {
        let cfg = serde_json::json!({ "local_metadata": true });
        assert!(enabled(&cfg, OpendalKind::Movie));
        assert!(enabled(&cfg, OpendalKind::Episode));
        assert!(!enabled(&cfg, OpendalKind::Track));
        assert!(!enabled(&serde_json::json!({}), OpendalKind::Movie));
    }

    #[test]
    fn version_names_follow_jellyfin() {
        for stem in [
            "Film (2010)",
            "Film (2010) - 1080p",
            "film (2010)_extended",
            "Film (2010).3D",
            "Film (2010) [Director's Cut]",
        ] {
            assert!(is_version_of("Film (2010)", stem), "{stem}");
        }
        for stem in [
            "Film (2010) Extended",
            "Film (2011)",
            "Other",
            "Film (2010) [cut",
        ] {
            assert!(!is_version_of("Film (2010)", stem), "{stem}");
        }
        assert!(!is_version_of("F", "F - 1080p"));
    }

    #[test]
    fn series_folder_titles_drop_id_tags() {
        assert_eq!(folder_title("Show (2005) [tvdbid-81189]"), "Show");
        assert_eq!(folder_title("Formula 1"), "Formula 1");
        assert_eq!(folder_title("Show (2017) [FLAC] [tvdbid-81189]"), "Show");
    }
}
