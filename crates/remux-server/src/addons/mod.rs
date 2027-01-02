//! Unified addon abstraction. Each addon kind declares which resources ×
//! media types it serves; user-added instances are rows in the `addons` table.

pub mod addon;
pub mod anilist;
pub mod betterposters;
pub mod catalog_window;
pub mod deezer;
pub mod eclipse;
pub mod introdb;
pub mod iptv;
pub mod lrclib;
pub mod media_tracker;
pub mod opendal;
pub mod probe;
pub mod stremio;
pub mod theintrodb;
pub mod tmdb;
pub mod torznab;
pub mod trakt;
pub mod ytdlp;

use anyhow::{Result, anyhow};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use futures::{FutureExt, Stream};
use sqlx::SqlitePool;
use std::{
    collections::HashMap,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::keyed_lock::KeyedLock;
use tracing::{Instrument, debug, error, info, trace, warn};
use uuid::Uuid;

use crate::{
    AppContext, api,
    common::{ItemProgress, ProgressReporter},
    db, sdks,
    services::MediaResolveService,
    tasks::catalog_import_shared::catalog_collection_id,
};
pub use addon::{Addon, CatalogState, set_user_addon_override, user_addon_override};
use remux_sdks::remuxdb;

pub use remux_sdks::remux::AddonPresetRef;
use remux_sdks::remux::{LyricDto, MediaSegments, RemoteLyricInfoDto};

pub use remux_sdks::{
    remux::{
        AddonCatalogDto, AddonDto, AddonMetadata, AddonOption, AddonOptionType,
        AddonSelectOption, CreateAddonRequest, MediaKind, UpdateAddonCatalogRequest,
        UpdateAddonRequest,
    },
    stremio::ResourceType,
};

#[derive(Debug, Clone)]
pub struct CatalogInfo {
    pub provider_catalog_id: String,
    pub name: String,
    /// Whether this catalog should be enabled by default (before the user changes it).
    pub default_enabled: bool,
    /// Default per-catalog item limit (before the user changes it).
    pub default_max_items: Option<i64>,
    /// Media kind for auto-created collections backed by this catalog.
    pub collection_media_kind: Option<db::CollectionMediaKind>,
    /// The MediaKind of items this specific catalog yields.
    pub media_kind: Option<db::MediaKind>,
}

impl CatalogInfo {
    pub fn new(
        provider_catalog_id: impl Into<String>,
        name: impl Into<String>,
    ) -> Self {
        Self {
            provider_catalog_id: provider_catalog_id.into(),
            name: name.into(),
            default_enabled: false,
            default_max_items: None,
            collection_media_kind: None,
            media_kind: None,
        }
    }
}

/// A `CatalogInfo` merged with its persisted `CatalogState` override (if any) —
/// the single, fully-resolved view of a catalog that callers should use. Avoids
/// every caller re-implementing "use the stored override, else fall back to the
/// provider's declared default" itself.
#[derive(Debug, Clone)]
pub struct ResolvedCatalog {
    pub provider_catalog_id: String,
    /// Full "addon:{addon_id}:{provider_catalog_id}" id, usable with `make_catalog_stream()`.
    pub catalog_id: String,
    /// Deterministic collection id for this catalog's `media_relations` membership.
    pub collection_id: Uuid,
    pub name: String,
    pub media_kind: Option<db::MediaKind>,
    pub collection_media_kind: Option<db::CollectionMediaKind>,
    pub enabled: bool,
    pub max_items: Option<i64>,
    pub tags: Vec<String>,
    /// Keep a manual collection in sync with this catalog.
    pub collection: bool,
    /// Days of the year the catalog is in season; `None` is all year.
    pub window: Option<catalog_window::YearlyWindow>,
}

impl ResolvedCatalog {
    /// Whether the catalog is in season on `date`. An out-of-season catalog
    /// is not imported and its members are dropped.
    pub fn in_season(&self, date: chrono::NaiveDate) -> bool {
        catalog_window::in_season(
            self.window
                .as_ref(),
            date,
        )
    }
}

/// Whether a catalog stream ran to a genuine end. A source flips it to
/// incomplete when it stops early on an unexpected failure (not on a normal
/// end-of-catalog), so the importer can tell a truncated set from a complete
/// one before removing members it didn't see.
#[derive(Clone, Debug, Default)]
pub struct CatalogCompleteness(Arc<std::sync::atomic::AtomicBool>);

impl CatalogCompleteness {
    pub fn mark_incomplete(&self) {
        self.0
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn is_complete(&self) -> bool {
        !self
            .0
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// A catalog's items plus whether they are the whole catalog. Streams as the
/// plain item stream; read `completeness()` after it has been consumed.
pub struct CatalogStream {
    stream: Pin<Box<dyn Stream<Item = db::Media> + Send>>,
    completeness: CatalogCompleteness,
}

impl CatalogStream {
    pub fn new(
        stream: Pin<Box<dyn Stream<Item = db::Media> + Send>>,
        completeness: CatalogCompleteness,
    ) -> Self {
        Self {
            stream,
            completeness,
        }
    }

    /// Wraps a stream that cannot fail partway, so it is always complete.
    pub fn complete(stream: impl Stream<Item = db::Media> + Send + 'static) -> Self {
        Self::new(Box::pin(stream), CatalogCompleteness::default())
    }

    pub fn completeness(&self) -> CatalogCompleteness {
        self.completeness
            .clone()
    }

    pub fn into_boxed(self) -> Pin<Box<dyn Stream<Item = db::Media> + Send>> {
        self.stream
    }
}

/// A stream with no way to fail partway counts as complete.
impl From<Pin<Box<dyn Stream<Item = db::Media> + Send>>> for CatalogStream {
    fn from(stream: Pin<Box<dyn Stream<Item = db::Media> + Send>>) -> Self {
        Self::new(stream, CatalogCompleteness::default())
    }
}

impl Stream for CatalogStream {
    type Item = db::Media;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.stream
            .as_mut()
            .poll_next(cx)
    }
}

#[async_trait]
pub trait RemoteMediaStream: Send + Sync {
    async fn stream(&self, ctx: &AppContext) -> Result<CatalogStream>;
}

#[derive(Debug)]
pub struct LyricSearchRequest {
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration_secs: Option<f64>,
}

/// Save relation links that were deferred onto `media.relations` by `apply_meta`.
/// Must be called after `db::Media::upsert` so `left_media_id` FK constraints are satisfied.
pub(crate) async fn save_pending_relations(ctx: &AppContext, items: &[db::Media]) {
    // TMDB ID is the canonical key for person rows.  Name-keyed person stubs
    // (produced by Stremio/Jellyfin addons when no TMDB ID is available) must NOT
    // be persisted — the TMDB addon will insert them with the correct TMDB-keyed UUID
    // when it enriches the parent movie/series.  Storing them now would create
    // duplicate rows alongside any existing TMDB-keyed row for the same person.
    let name_keyed_person_ids: std::collections::HashSet<Uuid> = items
        .iter()
        .filter_map(|m| {
            m.relations
                .as_ref()
        })
        .flatten()
        .filter(|(_, m)| {
            m.kind == db::MediaKind::Person
                && m.external_ids
                    .tmdb
                    .is_none()
        })
        .map(|(_, m)| m.id)
        .collect();

    // One batched upsert for all relation media (persons/genres) across the whole slice —
    // avoids opening a separate transaction per item (N items → N transactions otherwise).
    let all_rel_media: Vec<db::Media> = items
        .iter()
        .filter_map(|m| {
            m.relations
                .as_ref()
        })
        .flatten()
        .map(|(_, m)| m.clone())
        .filter(|m| !name_keyed_person_ids.contains(&m.id))
        .collect();
    if !all_rel_media.is_empty() {
        if let Err(e) = db::Media::upsert(&ctx.db, &all_rel_media).await {
            warn!(error = %e, "failed to upsert relation media batch");
        }
    }

    // Collect items that have relations, then batch delete + batch upsert
    // (replaces N×delete + N×upsert with 1 delete + 1 upsert).
    let items_with_rels: Vec<&db::Media> = items
        .iter()
        .filter(|m| {
            m.relations
                .as_ref()
                .map_or(false, |r| !r.is_empty())
        })
        .collect();
    if items_with_rels.is_empty() {
        return;
    }

    let all_ids: Vec<uuid::Uuid> = items_with_rels
        .iter()
        .map(|m| m.id)
        .collect();
    // Always use m.id as left_media_id — relations may have been built against a
    // temporary UUID (e.g. before IMDB resolution in stremio_search) that was later
    // recomputed to the stable UUID. m.id is the authoritative current identity.
    let all_rels: Vec<db::MediaRelation> = items_with_rels
        .iter()
        .flat_map(|m| {
            let current_id = m.id;
            m.relations
                .as_ref()
                .unwrap()
                .iter()
                .map(move |(r, _)| db::MediaRelation {
                    left_media_id: current_id,
                    ..r.clone()
                })
        })
        // Don't link relations that point to name-keyed person stubs.
        .filter(|r| !name_keyed_person_ids.contains(&r.right_media_id))
        .collect();

    // Fetch existing relations and only write the delta — avoids the WAL pressure
    // of a full delete+reinsert on steady-state runs where nothing changed.
    let existing = db::MediaRelation::get_by_left_ids(&ctx.db, &all_ids)
        .await
        .unwrap_or_default();

    // `apply_meta` deliberately omits provider genre relations when Genres is
    // locked, and provider Person (cast/crew) relations when Cast is locked.
    // If another relation type is still pending, the replacement logic below
    // must not interpret those omitted genres/people as deletions. Resolve
    // the existing right-hand media kinds once and retain genre links for
    // every item whose Genres field is locked, and person links for every
    // item whose Cast field is locked.
    let genre_locked_ids: std::collections::HashSet<Uuid> = items_with_rels
        .iter()
        .filter(|item| item.is_field_locked(&db::MetadataField::Genres))
        .map(|item| item.id)
        .collect();
    let cast_locked_ids: std::collections::HashSet<Uuid> = items_with_rels
        .iter()
        .filter(|item| item.is_field_locked(&db::MetadataField::Cast))
        .map(|item| item.id)
        .collect();
    let locked_relation_right_ids: Vec<Uuid> = existing
        .iter()
        .filter(|relation| {
            genre_locked_ids.contains(&relation.left_media_id)
                || cast_locked_ids.contains(&relation.left_media_id)
        })
        .map(|relation| relation.right_media_id)
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    // `None` means "failed to resolve; preserve everything for locked items"
    // (fail safe, since resolving genre/person kinds requires a DB round-trip).
    let locked_right_kinds: Option<std::collections::HashMap<Uuid, db::MediaKind>> =
        if locked_relation_right_ids.is_empty() {
            Some(std::collections::HashMap::new())
        } else {
            match db::Media::get_by_ids(&ctx.db, &locked_relation_right_ids).await {
                Ok(media) => Some(
                    media
                        .into_iter()
                        .map(|right| (right.id, right.kind))
                        .collect(),
                ),
                Err(e) => {
                    warn!(error = %e, "failed to resolve locked relation kinds; preserving all locked-item relations");
                    None
                }
            }
        };

    type RelKey = (Uuid, Uuid, Option<db::RelationRole>);

    let existing_map: std::collections::HashMap<RelKey, &db::MediaRelation> = existing
        .iter()
        .map(|r| ((r.left_media_id, r.right_media_id, r.role), r))
        .collect();

    let desired_keys: std::collections::HashSet<RelKey> = all_rels
        .iter()
        .map(|r| (r.left_media_id, r.right_media_id, r.role))
        .collect();

    let to_delete: Vec<Uuid> = existing
        .iter()
        .filter(|r| {
            if desired_keys.contains(&(r.left_media_id, r.right_media_id, r.role)) {
                return false;
            }
            let is_genre_locked = genre_locked_ids.contains(&r.left_media_id);
            let is_cast_locked = cast_locked_ids.contains(&r.left_media_id);
            if !is_genre_locked && !is_cast_locked {
                return true;
            }
            match &locked_right_kinds {
                Some(kinds) => match kinds.get(&r.right_media_id) {
                    Some(db::MediaKind::Genre | db::MediaKind::MusicGenre) => {
                        !is_genre_locked
                    }
                    Some(db::MediaKind::Person) => !is_cast_locked,
                    _ => true,
                },
                None => false,
            }
        })
        .map(|r| r.relation_id)
        .collect();

    let to_upsert: Vec<db::MediaRelation> = all_rels
        .into_iter()
        .filter(|r| {
            let key = (r.left_media_id, r.right_media_id, r.role);
            match existing_map.get(&key) {
                None => true,
                Some(ex) => ex.weight != r.weight || ex.character != r.character,
            }
        })
        .collect();

    if !to_delete.is_empty() {
        db::MediaRelation::delete_by_ids(&ctx.db, &to_delete)
            .await
            .ok();
    }
    if !to_upsert.is_empty() {
        if let Err(e) = db::MediaRelation::upsert(&ctx.db, &to_upsert).await {
            warn!(error = %e, "failed to upsert relations batch");
        }
    }
}

/// Persist `provider:` tags collected from meta addons. Only `provider:`-prefixed
/// tags are touched — user-set tags with other prefixes are left intact.
pub(crate) async fn save_pending_tags(ctx: &AppContext, items: &[db::Media]) {
    // Collect (media_id, tag) pairs for all items with provider tags.
    let mut rows: Vec<(uuid::Uuid, &str)> = Vec::new();
    let mut ids_with_tags: Vec<uuid::Uuid> = Vec::new();
    for item in items {
        let provider_tags: Vec<&str> = item
            .tags
            .iter()
            .filter(|t| t.starts_with("provider:"))
            .map(String::as_str)
            .collect();
        if provider_tags.is_empty() {
            continue;
        }
        ids_with_tags.push(item.id);
        for tag in provider_tags {
            rows.push((item.id, tag));
        }
    }

    if rows.is_empty() {
        return;
    }

    // One DELETE for the provider tags the items no longer have, one batch
    // INSERT OR IGNORE for the rest, so tags that stay are not rewritten.
    let mut delete_qb = sqlx::QueryBuilder::new(
        "DELETE FROM media_tags WHERE tag LIKE 'provider:%' AND media_id IN (",
    );
    let mut sep = delete_qb.separated(", ");
    for id in &ids_with_tags {
        sep.push_bind(id);
    }
    // BINARY: a tag whose case changed is still replaced, as before.
    delete_qb.push(") AND (media_id, tag COLLATE BINARY) NOT IN (");
    delete_qb.push_values(&rows, |mut b, (id, tag)| {
        b.push_bind(id)
            .push_bind(tag);
    });
    delete_qb.push(")");

    let mut insert_qb =
        sqlx::QueryBuilder::new("INSERT OR IGNORE INTO media_tags (media_id, tag) ");
    insert_qb.push_values(&rows, |mut b, (id, tag)| {
        b.push_bind(id)
            .push_bind(tag);
    });

    if let Err(e) = delete_qb
        .build()
        .execute(&ctx.db)
        .await
    {
        warn!(error = %e, "failed to clear provider tags");
        return;
    }
    if let Err(e) = insert_qb
        .build()
        .execute(&ctx.db)
        .await
    {
        warn!(error = %e, "failed to insert provider tags");
    }
}

pub(crate) fn merge_media(target: &mut db::Media, source: &db::Media, replace: bool) {
    use remux_utils::merge_option;

    for src in &source.translations {
        match target
            .translations
            .iter_mut()
            .find(|t| t.language == src.language)
        {
            Some(dst) => {
                merge_option(&mut dst.title, &src.title, replace);
                merge_option(&mut dst.description, &src.description, replace);
                merge_option(&mut dst.primary_image, &src.primary_image, replace);
            }
            None => target
                .translations
                .push(src.clone()),
        }
    }

    if !target.is_field_locked(&db::MetadataField::Name)
        && (replace
            || target
                .title
                .is_empty())
        && !source
            .title
            .is_empty()
    {
        target.title = source
            .title
            .clone();
    }

    if !target.is_field_locked(&db::MetadataField::Overview) {
        merge_option(&mut target.description, &source.description, replace);
    }
    merge_option(&mut target.released_at, &source.released_at, replace);
    if !target.is_field_locked(&db::MetadataField::Runtime) {
        merge_option(&mut target.runtime, &source.runtime, replace);
    }
    merge_option(
        &mut target.rating_audience,
        &source.rating_audience,
        replace,
    );
    if !target.is_field_locked(&db::MetadataField::OfficialRating) {
        merge_option(&mut target.certification, &source.certification, replace);
        merge_option(
            &mut target.certification_age,
            &source.certification_age,
            replace,
        );
    }
    if !target.is_field_locked(&db::MetadataField::ProductionLocations) {
        merge_option(&mut target.country, &source.country, replace);
    }
    merge_option(
        &mut target.original_language,
        &source.original_language,
        replace,
    );
    // Joined rather than first-wins: one addon's YouTube trailers and another's
    // direct videos are different trailers, not competing values.
    match (&mut target.trailers, &source.trailers) {
        (_, None) => {}
        (Some(existing), Some(new)) if !replace => db::merge_trailers(existing, new),
        (target, Some(new)) => *target = Some(new.clone()),
    }
    merge_option(
        &mut target.digital_released_at,
        &source.digital_released_at,
        replace,
    );
    merge_option(&mut target.status, &source.status, replace);
    merge_option(&mut target.end_date, &source.end_date, replace);
    merge_option(&mut target.idx, &source.idx, replace);
    merge_option(&mut target.parent_idx, &source.parent_idx, replace);

    target
        .external_ids
        .merge(&source.external_ids, replace);
    if let Some(source_ratings) = &source.external_ratings {
        target
            .external_ratings
            .get_or_insert_default()
            .merge(source_ratings, replace);
        merge_option(&mut target.rating_audience, &source.rating_audience, true);
    }
    // A patch only carries its own provider's score (TMDB's, or a Stremio
    // addon's imdbRating), so it must not replace the RemuxDB average the
    // daily popularity sync set: otherwise every refresh drops the rating to
    // that one score until the next sync puts it back.
    if let Some(average) = target
        .external_ratings
        .as_ref()
        .and_then(db::ExternalRatings::remuxdb_average)
    {
        target.rating_audience = Some(average);
    }
}

/// Clears the fields of `target` that `source`, everything the addons
/// returned, leaves empty, unless the field is locked. Trailers become an
/// empty list, so their rows are deleted too.
fn clear_missing(target: &mut db::Media, source: &db::Media) {
    use db::{ClearedField as F, MetadataField as Locked};

    fn clear<T>(
        target: &mut Option<T>,
        source: &Option<T>,
        field: F,
        cleared: &mut Vec<F>,
    ) {
        if source.is_none() && target.is_some() {
            *target = None;
            cleared.push(field);
        }
    }

    let mut cleared = Vec::new();
    if !target.is_field_locked(&Locked::Overview) {
        clear(
            &mut target.description,
            &source.description,
            F::Description,
            &mut cleared,
        );
    }
    if !target.is_field_locked(&Locked::Runtime) {
        clear(
            &mut target.runtime,
            &source.runtime,
            F::Runtime,
            &mut cleared,
        );
    }
    if !target.is_field_locked(&Locked::ProductionLocations) {
        clear(
            &mut target.country,
            &source.country,
            F::Country,
            &mut cleared,
        );
    }
    clear(
        &mut target.released_at,
        &source.released_at,
        F::ReleasedAt,
        &mut cleared,
    );
    clear(
        &mut target.digital_released_at,
        &source.digital_released_at,
        F::DigitalReleasedAt,
        &mut cleared,
    );
    clear(
        &mut target.original_language,
        &source.original_language,
        F::OriginalLanguage,
        &mut cleared,
    );
    clear(&mut target.status, &source.status, F::Status, &mut cleared);
    clear(
        &mut target.end_date,
        &source.end_date,
        F::EndDate,
        &mut cleared,
    );
    target
        .cleared
        .extend(cleared);

    if source
        .trailers
        .is_none()
    {
        target.trailers = Some(Vec::new());
    }
}

/// An addon not asked because a rate limit outlasts the fetch timeout.
#[derive(Debug, thiserror::Error)]
#[error("shared rate limit cooldown ({0:?}) exceeds the fetch timeout")]
struct CooldownSkipped(Duration);

/// Default display title for a season: Jellyfin calls season 0 "Specials"
/// (a per-library-configurable name there; a fixed default here).
pub(crate) fn season_title(idx: i64) -> String {
    if idx == 0 {
        "Specials".to_string()
    } else {
        format!("Season {idx}")
    }
}

pub(crate) fn apply_title_format(media: &mut db::Media) {
    // A local-only season's name comes from its sidecars (the local addon
    // supplies the default name when they have none).
    if media.kind == db::MediaKind::Season
        && !media.is_field_locked(&db::MetadataField::Name)
        && !opendal::is_local_only(media)
    {
        media.title = season_title(
            media
                .idx
                .unwrap_or(1),
        );
    }
    if media.kind == db::MediaKind::Episode {
        // Stored episode titles are kept clean: Jellyfin clients render the
        // season/episode from IndexNumber/ParentIndexNumber, so embedding a
        // "SxxExx - " prefix here double-prints it. Any prefix that slipped in
        // from a raw source is stripped so this stays the single invariant for
        // episode titles.
        if let Some(stripped) = strip_episode_title_prefix(&media.title) {
            media.title = stripped;
        }
    }
}

/// Remove a leading `S<season>E<episode> - ` / `E<episode> - ` prefix (optionally
/// space-separated, e.g. `S01 E07`) from an episode title. Returns `None` when
/// there's nothing to strip.
fn strip_episode_title_prefix(title: &str) -> Option<String> {
    let t = title.trim_start();
    let mut after = t;

    if after.starts_with('S') {
        after = take_digits(&after[1..]);
        after = after.trim_start();
        if !after.starts_with('E') {
            return None;
        }
    } else if !after.starts_with('E') {
        return None;
    }
    after = take_digits(&after[1..]);
    after = after.trim_start();

    match after.strip_prefix('-') {
        Some(rest) => {
            let rest = rest.trim_start();
            (!rest.is_empty()).then(|| rest.to_string())
        }
        None => None,
    }
}

/// The leading run of ASCII digits.
fn take_digits(s: &str) -> &str {
    let n = s
        .as_bytes()
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count();
    &s[n..]
}

fn series_is_active(status: &Option<db::MediaStatus>) -> bool {
    !matches!(
        status,
        Some(db::MediaStatus::Ended) | Some(db::MediaStatus::Unreleased)
    )
}

/// Whether an episode is still recent (or upcoming) enough to be re-fetched on
/// every pass instead of only until it has been refreshed once.
///
/// The row coming out of a tree fetch is freshly parsed, so it usually has no
/// `digital_released_at` (TMDB episodes only carry their air date in
/// `released_at`). Look at the stored digital date first, then the fetched one,
/// then the air date; an episode with no date at all is treated as active.
fn episode_in_active_window(child: &db::Media) -> bool {
    episode_in_active_window_with(child, None)
}

fn episode_in_active_window_with(
    child: &db::Media,
    stored_digital: Option<chrono::NaiveDateTime>,
) -> bool {
    match stored_digital
        .or(child.digital_released_at)
        .or(child.released_at)
    {
        None => true,
        Some(dt) => {
            let cutoff = chrono::Utc::now().naive_utc() - chrono::Duration::days(180);
            dt > cutoff
        }
    }
}

fn child_refresh_force(
    force_refresh: bool,
    in_active_window: bool,
    child: &db::Media,
) -> Option<bool> {
    if force_refresh || in_active_window {
        Some(true)
    } else if child
        .refreshed_at
        .is_none()
    {
        Some(false)
    } else {
        None
    }
}

static SEASON_LOCKS: crate::keyed_lock::KeyedLock<Uuid> =
    crate::keyed_lock::KeyedLock::new();

/// Which seasons' episodes a partial walk of a series stores.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SeasonScope {
    /// The first season: the lowest numbered one, not counting specials.
    First,
    /// One season, by number.
    Only(i64),
    /// Every season that has no stored episodes yet.
    Missing,
}

/// How far a metadata batch walks a series' seasons and episodes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SeriesWalk {
    /// Every season.
    Full,
    /// A scheduled refresh: closed seasons are left out (see
    /// [`closed_seasons`]), and so is a series that is stored partially while
    /// nobody has state on it.
    Scheduled,
    /// A catalog import of new items: what `catalog_series_episodes` asks for.
    NewCatalogItem,
    /// Some seasons of a series that is stored partially. Every season is
    /// stored as a row, only these get their own metadata and episodes.
    Seasons(SeasonScope),
}

/// The seasons a scheduled refresh of a series leaves out: every season
/// except the last one whose stored episodes all aired more than
/// [`db::CLOSED_SEASON_DAYS`] ago. A season with no stored episodes, or with
/// one that has no air date, is walked. `last_aired` maps a season id to the
/// latest air date of its stored episodes (`None` when one has no date).
fn closed_seasons(
    seasons: &[&db::Media],
    last_aired: &HashMap<Uuid, Option<chrono::NaiveDateTime>>,
    now: chrono::NaiveDateTime,
) -> std::collections::HashSet<Uuid> {
    let last_idx = seasons
        .iter()
        .filter(|s| s.kind == db::MediaKind::Season)
        .filter_map(|s| s.idx)
        .max();
    let cutoff = now - chrono::Duration::days(db::CLOSED_SEASON_DAYS);
    seasons
        .iter()
        .filter(|s| {
            s.kind == db::MediaKind::Season
                && s.idx
                    .is_some()
                && s.idx != last_idx
        })
        .filter(
            |s| matches!(last_aired.get(&s.id), Some(Some(aired)) if *aired < cutoff),
        )
        .map(|s| s.id)
        .collect()
}

/// Merges remote results from several addons (each in its own order, in
/// priority order) into one list: stored titles get their row's id, and a
/// title more than one addon returned is kept once, the higher-priority copy
/// at the best rank any addon gave it.
async fn merge_remote_results(
    ctx: &AppContext,
    per_addon: Vec<Vec<db::Media>>,
) -> Vec<db::Media> {
    let (mut results, ranks) = interleaved_ranks(per_addon);
    // Adopt before deduping: two addons' copies of a stored item end up
    // with the same id even when they carry different external ids.
    db::Media::adopt_existing_rows(&ctx.db, &mut results).await;
    let earliest = |kept: &mut usize, dropped: usize| *kept = (*kept).min(dropped);
    let mut ranked = db::Media::dedupe_by_title_year_with(
        db::Media::dedupe_by_identity_with(
            results
                .into_iter()
                .zip(ranks)
                .collect(),
            earliest,
        ),
        earliest,
    );
    ranked.sort_by_key(|(_, rank)| *rank);
    ranked
        .into_iter()
        .map(|(m, _)| m)
        .collect()
}

/// Holds remote stubs for an hour, so opening one imports it.
pub(crate) fn stash_remote_stubs(ctx: &AppContext, stubs: &[db::Media]) {
    for m in stubs {
        ctx.store
            .save(m.id.to_string(), m.clone(), Duration::from_secs(3600));
    }
}

/// Flattens the addons' search answers in priority order, with each result's
/// rank in a round robin over the addons: every addon's first result, then
/// every addon's second, and so on. Appended one addon after another, a lower
/// priority addon's best match ranked below the other's loosest one.
fn interleaved_ranks(per_addon: Vec<Vec<db::Media>>) -> (Vec<db::Media>, Vec<usize>) {
    let addons = per_addon.len();
    let mut results = Vec::new();
    let mut ranks = Vec::new();
    for (addon, list) in per_addon
        .into_iter()
        .enumerate()
    {
        for (position, media) in list
            .into_iter()
            .enumerate()
        {
            results.push(media);
            ranks.push(position * addons + addon);
        }
    }
    (results, ranks)
}

fn apply_meta(media: &mut db::Media, mut patch: db::Media, replace: bool) {
    // Merge images onto the in-memory struct; db::Media::upsert persists them via
    // sync_from_media after the media row is committed, avoiding FK violations.
    if !patch
        .images
        .is_empty()
    {
        use remux_utils::merge_vec;
        let patch_images = std::mem::take(&mut patch.images);
        let imgs = &mut media.images;
        merge_vec(&mut imgs.primary, patch_images.primary, replace);
        merge_vec(&mut imgs.backdrop, patch_images.backdrop, replace);
        merge_vec(&mut imgs.logo, patch_images.logo, replace);
        merge_vec(&mut imgs.thumb, patch_images.thumb, replace);
    }

    if !patch
        .tags
        .is_empty()
        && !media.is_field_locked(&db::MetadataField::Tags)
    {
        media
            .tags
            .extend(std::mem::take(&mut patch.tags));
        media
            .tags
            .sort_unstable();
        media
            .tags
            .dedup();
    }

    merge_media(media, &patch, replace);

    if let Some(relations) = patch.relations {
        if !relations.is_empty()
            && matches!(
                media.kind,
                db::MediaKind::Movie
                    | db::MediaKind::Series
                    | db::MediaKind::Episode
                    | db::MediaKind::Album
            )
        {
            let pending: Vec<(db::MediaRelation, db::Media)> = relations
                .into_iter()
                .filter(|(_, right_media)| match right_media.kind {
                    db::MediaKind::Person => {
                        !media.is_field_locked(&db::MetadataField::Cast)
                    }
                    db::MediaKind::Genre | db::MediaKind::MusicGenre => {
                        !media.is_field_locked(&db::MetadataField::Genres)
                    }
                    _ => true,
                })
                .collect();
            if !pending.is_empty() {
                match &mut media.relations {
                    Some(existing) => existing.extend(pending),
                    None => media.relations = Some(pending),
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
impl From<crate::stream::StreamInfo> for db::Media {
    fn from(si: crate::stream::StreamInfo) -> Self {
        let title = si
            .name
            .clone()
            .or_else(|| {
                si.description
                    .clone()
            })
            .unwrap_or_default();
        let probe_data = si
            .probe_data
            .clone();
        db::Media {
            kind: db::MediaKind::Stream,
            title,
            stream_info: Some(si),
            probe_data,
            ..Default::default()
        }
    }
}

// Preset registry
// ---------------------------------------------------------------------------

pub struct AddonPresetRegistration(pub fn() -> Box<dyn AddonPreset>);
inventory::collect!(AddonPresetRegistration);

pub(super) fn make_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("remux-server/1.0")
        .build()
        .expect("failed to build HTTP client")
}

pub fn registered_presets() -> Vec<Box<dyn AddonPreset>> {
    inventory::iter::<AddonPresetRegistration>
        .into_iter()
        .map(|r| (r.0)())
        .collect()
}

// ---------------------------------------------------------------------------
// AddonPreset trait — kind descriptor + factory
// ---------------------------------------------------------------------------

pub trait AddonPreset: Send + Sync {
    fn id(&self) -> &'static str;
    fn metadata(&self) -> AddonMetadata;

    fn from_cfg(
        &self,
        addon_id: Uuid,
        cfg: &serde_json::Value,
        config: &crate::Config,
    ) -> Result<AddonCapabilities>;

    /// Transform the config before it is persisted to the DB.
    /// Use this to convert inline secrets into file references, strip write-only fields, etc.
    /// The default is a no-op.
    fn normalize_cfg(
        &self,
        cfg: serde_json::Value,
        _config: &crate::Config,
    ) -> Result<serde_json::Value> {
        Ok(cfg)
    }
}

// ---------------------------------------------------------------------------
// AddonKind — lean identity + manifest trait
// ---------------------------------------------------------------------------

#[async_trait]
pub trait AddonKind: Send + Sync {
    fn id(&self) -> &'static str;

    /// Returns `Ok(Some((resources, types)))` when the addon can determine its
    /// own capabilities (e.g. by fetching a remote manifest).
    /// Returns `Ok(None)` to signal "no override — caller should fall back to
    /// the preset's `metadata().supported_*`".
    /// Returns `Err` when a required remote fetch fails and the addon cannot
    /// be used (the error propagates to the API caller).
    async fn available_info(
        &self,
    ) -> Result<
        Option<(
            Vec<remux_sdks::stremio::ResourceRef>,
            Vec<remux_sdks::stremio::MediaType>,
        )>,
    > {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Capability traits
// ---------------------------------------------------------------------------

#[async_trait]
pub trait IndexAddon: Send + Sync {
    /// Rescans the addon's files. Reports `Changed` when a file was added or
    /// removed.
    async fn refresh_index(
        &self,
        ctx: &AppContext,
        addon: &Addon,
        progress: ProgressReporter,
    ) -> Result<crate::tasks::LibraryChange>;
    async fn purge_index(&self, ctx: &AppContext, addon: &Addon) -> Result<()>;

    /// Best-available estimate of how many items this addon's index holds —
    /// used to size `RefreshLibrary`'s overall progress total before this
    /// addon's own `refresh_index` has run, and again afterward to correct
    /// that estimate against the real count. `None` when nothing is known
    /// yet (e.g. this addon has never completed a scan).
    async fn index_estimate(&self, _ctx: &AppContext, _addon: &Addon) -> Option<usize> {
        None
    }
}

#[async_trait]
pub trait CatalogAddon: Send + Sync {
    async fn catalog_list(&self, ctx: &AppContext) -> Result<Vec<CatalogInfo>>;
    async fn refresh_catalog_guides(
        &self,
        _ctx: &AppContext,
        _catalogs: &[ResolvedCatalog],
    ) -> Result<usize> {
        Ok(0)
    }

    /// Rebuild what this source's stream lookups read from, e.g. an IPTV
    /// provider's VOD list, so lookups never download it. Run by Refresh
    /// IPTV; returns how many entries it stored.
    async fn refresh_stream_index(&self, _ctx: &AppContext) -> Result<usize> {
        Ok(0)
    }

    async fn catalog_stream(
        &self,
        ctx: &AppContext,
        local_id: &str,
    ) -> Result<Option<Pin<Box<dyn Stream<Item = db::Media> + Send>>>>;

    /// Same as `catalog_stream`, but reports whether the stream ended
    /// normally. Sources that can stop partway on a failure override this;
    /// the default treats every stream as complete.
    async fn catalog_stream_tracked(
        &self,
        ctx: &AppContext,
        local_id: &str,
    ) -> Result<Option<CatalogStream>> {
        Ok(self
            .catalog_stream(ctx, local_id)
            .await?
            .map(CatalogStream::from))
    }
}

#[derive(Debug, Clone, Default)]
pub struct ImageFetchOptions {
    pub image_type: Option<api::ImageType>,
    pub include_all_languages: bool,
}

#[async_trait]
pub trait MetaAddon: Send + Sync {
    async fn supports(&self, media: &db::Media) -> bool;
    /// Fetch metadata for `media` and return a partial `db::Media` patch.
    /// Only the fields the addon knows about need to be populated; the caller
    /// merges the patch into the existing record via `merge_media`.
    /// Populate `patch.images` for images, `patch.relations` for people/genres.
    async fn meta_fetch(
        &self,
        media: &db::Media,
        ctx: &AppContext,
        config: &api::ServerConfiguration,
    ) -> Result<Option<db::Media>>;
    /// Called after all items for a given meta_id have been processed.
    /// Addons can use this to evict per-series caches they built during the run.
    fn on_series_done(&self, _meta_id: &str) {}
    /// Called when `meta_fetch` was cancelled by the caller's own timeout
    /// rather than returning an `Err` on its own. `tokio::time::timeout`
    /// drops the in-flight future instead of letting it run to completion,
    /// so the addon's own error-handling code inside `meta_fetch` never runs
    /// and never gets a chance to remember the failure — this is the only
    /// place that can tell the addon a timeout happened for `media`.
    fn on_meta_fetch_timeout(&self, _media: &db::Media) {}
    /// Time left before this addon's shared upstream cooldown (see
    /// `SharedRateLimit`) clears, or `Duration::ZERO` if it has none or isn't
    /// currently blocked. `refresh_meta` checks this before starting a
    /// timeout-bounded `meta_fetch` call: a cooldown longer than the timeout
    /// would otherwise consume the entire budget just waiting, and the call
    /// gets killed before ever sending a request — indistinguishable from a
    /// genuinely hung addon, but really just the rate limiter working as
    /// intended.
    async fn rate_limit_cooldown(&self) -> Duration {
        Duration::ZERO
    }
    /// Fetch remote image candidates for manual image selection in the UI.
    async fn images_fetch(
        &self,
        _media: &db::Media,
        _ctx: &AppContext,
        _options: ImageFetchOptions,
    ) -> Result<Vec<crate::api::RemoteImageInfo>> {
        Ok(vec![])
    }
}

#[async_trait]
pub trait TreeAddon: Send + Sync {
    fn supports(&self, root: &db::Media) -> bool;
    async fn get_children(
        &self,
        root: &db::Media,
        ctx: &AppContext,
    ) -> Result<Option<Vec<db::Media>>>;
    /// Time left before this addon's shared upstream cooldown clears. See
    /// `MetaAddon::rate_limit_cooldown` — the same reasoning applies here:
    /// `get_direct_children` bounds this call with a timeout, and without
    /// this check a long cooldown would consume that whole budget waiting,
    /// indistinguishable from a genuinely hung tree fetch.
    async fn rate_limit_cooldown(&self) -> Duration {
        Duration::ZERO
    }
}

#[async_trait]
pub trait SearchAddon: Send + Sync {
    async fn search_supports(&self, kind: &db::MediaKind) -> bool;
    async fn search(
        &self,
        kind: &db::MediaKind,
        query: &str,
        limit: usize,
        ctx: &AppContext,
    ) -> Result<Option<Vec<db::Media>>>;

    /// Titles of this query's results in `language`, keyed by the id
    /// `search` gives each result. For readers whose metadata language isn't
    /// the server default; results missing from the map keep their title.
    async fn search_titles_in(
        &self,
        _kind: &db::MediaKind,
        _query: &str,
        _ctx: &AppContext,
        _language: &remux_sdks::remux::MetadataLanguage,
    ) -> std::collections::HashMap<Uuid, String> {
        std::collections::HashMap::new()
    }

    /// Titles `person` is credited on, as remote stubs like `search` returns,
    /// with their titles in `language` where they differ (like
    /// `search_titles_in`). Only asked when the person's own page lists
    /// their titles.
    async fn person_credits(
        &self,
        _person: &db::Media,
        _ctx: &AppContext,
        _language: Option<&remux_sdks::remux::MetadataLanguage>,
    ) -> Result<(Vec<db::Media>, std::collections::HashMap<Uuid, String>)> {
        Ok(Default::default())
    }
}

#[derive(Clone)]
pub struct SubtitleInfo {
    pub id: String,
    pub url: Option<crate::stream::StreamDescriptor>,
    pub lang: Option<String>,
    pub is_forced: bool,
    pub is_hi: bool,
    /// Release name supplied by the subtitle provider, if any.
    pub filename: Option<String>,
    pub from_trusted: Option<bool>,
    pub ai_translated: Option<bool>,
}

/// The release being played, so an addon can return subtitles made for that
/// exact file instead of a generic list for the title. All fields are optional;
/// addons that can't use them ignore the query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubtitleQuery {
    pub filename: Option<String>,
    pub video_size: Option<i64>,
    pub video_hash: Option<String>,
}

impl SubtitleQuery {
    fn cache_suffix(&self) -> String {
        if self == &Self::default() {
            return String::new();
        }
        format!(
            ":{}:{}:{}",
            self.filename
                .as_deref()
                .unwrap_or(""),
            self.video_size
                .map_or(String::new(), |size| size.to_string()),
            self.video_hash
                .as_deref()
                .unwrap_or("")
        )
    }
}

#[async_trait]
pub trait SubtitleAddon: Send + Sync {
    fn supports(&self, media: &db::Media) -> bool;
    /// Its subtitles are files next to the library's videos, read from the
    /// database rather than a provider over the network.
    fn is_local(&self) -> bool {
        false
    }
    async fn subtitle_fetch(
        &self,
        media: &db::Media,
        query: &SubtitleQuery,
        db: &SqlitePool,
    ) -> Result<Vec<SubtitleInfo>>;
}

#[async_trait]
pub trait StreamAddon: Send + Sync {
    fn supports(&self, media: &db::Media) -> bool;
    async fn get_streams(
        &self,
        media: &db::Media,
        ctx: &AppContext,
        id_prefixes: Option<&[String]>,
    ) -> Result<Vec<crate::stream::StreamInfo>>;
    /// Serve bytes for a stream that requires this addon's config (e.g. credentials).
    /// Only called when `StreamDescriptor::addon_id()` points to this addon.
    async fn serve_stream(
        &self,
        _descriptor: &crate::stream::StreamDescriptor,
        _headers: &axum::http::HeaderMap,
    ) -> axum_anyhow::ApiResult<axum::response::Response> {
        Err(axum_anyhow::ApiError::builder()
            .status(axum::http::StatusCode::BAD_REQUEST)
            .title("stream")
            .detail("serve_stream not implemented for this addon")
            .build())
    }

    /// How many streams from this addon may play at once (an IPTV account's
    /// connection limit). While that many sessions play its versions, its
    /// versions are left out of other titles' lists. `None` or 0: no limit.
    async fn max_concurrent_streams(&self, _ctx: &AppContext) -> Option<usize> {
        None
    }
}

#[async_trait]
pub trait SegmentAddon: Send + Sync {
    fn supports(&self, media: &db::Media) -> bool;
    async fn segment_fetch(
        &self,
        media: &db::Media,
        ctx: &AppContext,
    ) -> Result<MediaSegments>;
    /// The segments of one release of `media`, the one a client was given to
    /// play. Addons that mark the title rather than a file (IntroDb's
    /// timestamps for an episode) answer as for the title.
    async fn segment_fetch_for_release(
        &self,
        media: &db::Media,
        _release: Uuid,
        ctx: &AppContext,
    ) -> Result<MediaSegments> {
        self.segment_fetch(media, ctx)
            .await
    }
}

/// Something to tell an addon, sent as
/// `/{resource}/{type_}/{id}/{extra}.json`.
#[derive(Debug, Clone, PartialEq)]
pub struct AddonEvent {
    pub resource: ResourceType,
    pub type_: remux_sdks::stremio::MediaType,
    pub id: String,
    pub extra: Vec<(&'static str, String)>,
}

/// An addon that can be told what users watch.
#[async_trait]
pub trait EventAddon: Send + Sync {
    /// Sends it once. The addon's answer isn't used.
    async fn send_event(&self, event: &AddonEvent) -> Result<()>;
}

#[async_trait]
pub trait LyricAddon: Send + Sync {
    fn provider_id(&self) -> String;
    async fn lyric_fetch(&self, req: &LyricSearchRequest) -> Result<Option<LyricDto>>;
    async fn lyric_search(
        &self,
        req: &LyricSearchRequest,
    ) -> Result<Vec<RemoteLyricInfoDto>>;
    async fn lyric_get_by_id(&self, id: &str) -> Result<Option<LyricDto>>;
}

// ---------------------------------------------------------------------------
// AddonCapabilities — produced by AddonPreset::from_cfg
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
pub struct AddonCapabilities {
    pub metadata: AddonMetadata,
    /// The live manifest could not be fetched when the addon was loaded, so
    /// `metadata` is the preset's static fallback. Such an addon re-checks its
    /// manifest per request (see `AddonRuntime::live_id_prefixes`) and is
    /// skipped while that still fails.
    pub manifest_unreachable: bool,
    pub kind: Option<Arc<dyn AddonKind>>,
    pub catalog: Option<Arc<dyn CatalogAddon>>,
    pub meta: Option<Arc<dyn MetaAddon>>,
    pub stream: Option<Arc<dyn StreamAddon>>,
    pub search: Option<Arc<dyn SearchAddon>>,
    pub subtitle: Option<Arc<dyn SubtitleAddon>>,
    pub tree: Option<Arc<dyn TreeAddon>>,
    pub segment: Option<Arc<dyn SegmentAddon>>,
    pub lyric: Option<Arc<dyn LyricAddon>>,
    pub index: Option<Arc<dyn IndexAddon>>,
    pub media_tracker: Option<Arc<dyn media_tracker::MediaTrackerAddon>>,
    pub event: Option<Arc<dyn EventAddon>>,
}

// ---------------------------------------------------------------------------
// AddonRuntime — one entry in the service Vec
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct AddonRuntime {
    pub row: Addon,
    pub caps: AddonCapabilities,
}

impl std::ops::Deref for AddonRuntime {
    type Target = AddonCapabilities;
    fn deref(&self) -> &Self::Target {
        &self.caps
    }
}

impl AddonRuntime {
    /// Fetches this addon's live catalog list and merges in its persisted
    /// per-catalog overrides (enabled/max_items/tags). Catalogs without a
    /// stored override fall back to the provider's own declared defaults.
    pub async fn resolve_catalogs(
        &self,
        ctx: &AppContext,
    ) -> Result<Vec<ResolvedCatalog>> {
        let Some(catalog) = self
            .catalog
            .as_ref()
        else {
            return Ok(vec![]);
        };
        let available = catalog
            .catalog_list(ctx)
            .await?;
        let states = self
            .row
            .catalog_states();
        let addon_id = self
            .row
            .id;
        Ok(available
            .into_iter()
            .map(|info| {
                let state = states.get(&info.provider_catalog_id);
                ResolvedCatalog {
                    catalog_id: make_media_id(addon_id, &info.provider_catalog_id),
                    collection_id: Uuid::new_v5(
                        &addon_id,
                        info.provider_catalog_id
                            .as_bytes(),
                    ),
                    enabled: state
                        .map(|s| s.enabled)
                        .unwrap_or(info.default_enabled),
                    max_items: state
                        .and_then(|s| s.max_items)
                        .or(info.default_max_items),
                    tags: state
                        .map(|s| {
                            s.tags
                                .clone()
                        })
                        .unwrap_or_default(),
                    collection: state.is_some_and(|s| s.collection),
                    provider_catalog_id: info.provider_catalog_id,
                    name: info.name,
                    media_kind: info.media_kind,
                    collection_media_kind: info.collection_media_kind,
                    window: state.and_then(|s| s.window),
                }
            })
            .collect())
    }

    pub fn supports_type(&self, kind: &db::MediaKind) -> bool {
        // Manifest types (live metadata) are the authoritative upper bound.
        // "Series" in a type list covers Episode and Season too (Stremio model).
        let mt: Vec<db::MediaKind> = self
            .caps
            .metadata
            .supported_types
            .iter()
            .cloned()
            .map(db::MediaKind::from)
            .collect();
        if !mt.is_empty() && !kind_in_type_list(kind, &mt) {
            return false;
        }
        self.row
            .types
            .as_deref()
            .is_none_or(|types| kind_in_type_list(kind, types))
    }

    /// Returns the `idPrefixes` declared for a resource in the live manifest metadata,
    /// or `None` if the resource has no prefix restriction.
    fn resource_id_prefixes(&self, kind: &ResourceType) -> Option<&[String]> {
        self.caps
            .metadata
            .supported_resources
            .iter()
            .find(|r| &r.name == kind)
            .and_then(|r| {
                r.id_prefixes
                    .as_deref()
            })
    }

    /// `kind` as the addon's manifest declares it, `None` when it doesn't or
    /// can't be loaded.
    async fn live_resource(
        &self,
        kind: &ResourceType,
    ) -> Option<remux_sdks::stremio::ResourceRef> {
        let find = |resources: &[remux_sdks::stremio::ResourceRef]| {
            resources
                .iter()
                .find(|r| &r.name == kind)
                .cloned()
        };
        if !self
            .caps
            .manifest_unreachable
        {
            return find(
                &self
                    .caps
                    .metadata
                    .supported_resources,
            );
        }
        let (resources, _) = self
            .caps
            .kind
            .as_ref()?
            .available_info()
            .await
            .ok()??;
        find(&resources)
    }

    /// The id prefixes `kind` is limited to, or `Err` when the addon's manifest
    /// couldn't be loaded and it should be skipped. An addon whose manifest
    /// failed at load is asked again here; it answers from its cache, and
    /// after a failure only retries once per cooldown.
    async fn live_id_prefixes(
        &self,
        kind: &ResourceType,
    ) -> Result<Option<std::borrow::Cow<'_, [String]>>> {
        if !self
            .caps
            .manifest_unreachable
        {
            return Ok(self
                .resource_id_prefixes(kind)
                .map(std::borrow::Cow::Borrowed));
        }
        let info = match &self
            .caps
            .kind
        {
            Some(k) => {
                k.available_info()
                    .await?
            }
            None => None,
        };
        let Some((resources, _)) = info else {
            return Ok(None);
        };
        let resource = resources
            .iter()
            .find(|r| &r.name == kind)
            .ok_or_else(|| anyhow!("manifest does not declare {kind}"))?;
        Ok(resource
            .id_prefixes
            .clone()
            .map(std::borrow::Cow::Owned))
    }
}

/// How long an addon's empty or failed stream fetch for an item is reused,
/// at most: a minute, whatever `stream_ttl_secs` is, so raising the TTL
/// makes fewer calls for lists that have streams without hiding a new release
/// behind an empty answer for longer. Its own value, not the TTL default, so
/// changing that default doesn't change this.
const EMPTY_STREAMS_RETRY_SECS: i64 = 60;

/// How long one addon may take to list an item's streams, retries included.
/// Kept under 30 s because most clients time out a request after 30 s (Moonfin
/// and the Jellyfin Kotlin SDK, so Jellyfin for Android TV, do): an addon that
/// hangs has to be left out before that, with time to spare to store and send
/// what the other addons found.
#[cfg(not(test))]
const STREAM_FETCH_TIMEOUT: Duration = Duration::from_secs(25);
#[cfg(test)]
const STREAM_FETCH_TIMEOUT: Duration = Duration::from_secs(2);

/// The addons among `addons` with no streams fetched for `media_id`, or
/// fetched `ttl_secs` or more ago (the server's `stream_ttl_secs`). A fetch
/// that returned nothing counts for [`EMPTY_STREAMS_RETRY_SECS`] at most.
fn stale_stream_addons(media_id: Uuid, addons: &[Uuid], ttl_secs: i64) -> Vec<Uuid> {
    let fresh = db::Media::stream_addons_refreshed(media_id);
    let empty = db::Media::stream_addons_empty(media_id);
    let now = chrono::Utc::now().naive_utc();
    addons
        .iter()
        .copied()
        .filter(|id| {
            let ttl_secs = if empty.contains(id) {
                ttl_secs.min(EMPTY_STREAMS_RETRY_SECS)
            } else {
                ttl_secs
            };
            !fresh
                .get(id)
                .is_some_and(|r| (now - *r).num_seconds() < ttl_secs)
        })
        .collect()
}

/// [`stream_ids`] without the addons whose concurrent-stream limit
/// ([`StreamAddon::max_concurrent_streams`]) is used up by sessions playing
/// other titles, so a full IPTV account's versions are not offered. Sessions
/// on `item_id` itself are not counted: a client asking again about the title
/// it plays keeps its version. Scans sessions only when a limit is set.
async fn stream_ids_with_capacity(
    addons: &[AddonRuntime],
    item_id: Uuid,
    ctx: &AppContext,
) -> Arc<[Uuid]> {
    let ids = stream_ids(addons);
    let mut limits: HashMap<Uuid, usize> = HashMap::new();
    for r in addons {
        let Some(stream) = r
            .caps
            .stream
            .as_ref()
        else {
            continue;
        };
        if let Some(max) = stream
            .max_concurrent_streams(ctx)
            .await
            .filter(|max| *max > 0)
        {
            limits.insert(
                r.row
                    .id,
                max,
            );
        }
    }
    if limits.is_empty() {
        return ids;
    }
    let used = playing_sessions(&limits, Some(item_id), ctx).await;
    ids.iter()
        .copied()
        .filter(|id| {
            limits
                .get(id)
                .is_none_or(|max| {
                    used.get(id)
                        .copied()
                        .unwrap_or(0)
                        + ctx
                            .recordings
                            .connections(*id)
                        < *max
                })
        })
        .collect()
}

/// Takes a connection of the IPTV account behind live channel `channel` for
/// recording `timer_id`. `false` if the account has none left.
pub(crate) async fn claim_live_connection(
    ctx: &AppContext,
    channel: &db::Media,
    timer_id: Uuid,
) -> bool {
    let Some(addon_id) = playing_addon(channel) else {
        return true;
    };
    let addon = ctx
        .addons
        .inner
        .load()
        .iter()
        .find(|r| {
            r.row
                .id
                == addon_id
        })
        .and_then(|r| {
            r.caps
                .stream
                .clone()
        });
    let Some(addon) = addon else {
        return true;
    };
    let Some(max) = addon
        .max_concurrent_streams(ctx)
        .await
        .filter(|max| *max > 0)
    else {
        return true;
    };
    let limits = HashMap::from([(addon_id, max)]);
    let playing = playing_sessions(&limits, None, ctx)
        .await
        .get(&addon_id)
        .copied()
        .unwrap_or(0);
    ctx.recordings
        .claim_connection(timer_id, addon_id, max.saturating_sub(playing))
}

/// How many sessions, other than those playing `except_item`, use a connection
/// of each addon in `limits`.
async fn playing_sessions(
    limits: &HashMap<Uuid, usize>,
    except_item: Option<Uuid>,
    ctx: &AppContext,
) -> HashMap<Uuid, usize> {
    let mut playing: HashMap<Uuid, usize> = HashMap::new();
    for session in ctx
        .sessions
        .get_all()
        .into_iter()
        .filter(|s| Some(s.item_id) != except_item)
    {
        // The version played, else the item itself: a live channel's
        // session has no separate version.
        let release = crate::services::StreamService::played_release(
            ctx,
            &session.play_session_id,
            session.item_id,
            session
                .media_source_id
                .as_deref(),
        );
        let mut addon = None;
        for id in release
            .into_iter()
            .chain((release != Some(session.item_id)).then_some(session.item_id))
        {
            addon = db::Media::get_by_id(&ctx.db, &id)
                .await
                .ok()
                .flatten()
                .as_ref()
                .and_then(playing_addon);
            if addon.is_some() {
                break;
            }
        }
        if let Some(addon) = addon.filter(|a| limits.contains_key(a)) {
            *playing
                .entry(addon)
                .or_default() += 1;
        }
    }
    playing
}

/// The addon whose connection playing `media` uses: a version's own addon,
/// or for a live channel (saved without one) the IPTV addon it came from.
fn playing_addon(media: &db::Media) -> Option<Uuid> {
    media
        .stream_info
        .as_ref()
        .and_then(|si| si.addon_id)
        .or_else(|| {
            if media.kind != db::MediaKind::TvChannel {
                return None;
            }
            Uuid::parse_str(
                media
                    .external_ids
                    .iptv_source_id
                    .as_deref()?,
            )
            .ok()
        })
}

/// The ids of the stream addons among `addons`, in the same order.
fn stream_ids(addons: &[AddonRuntime]) -> Arc<[Uuid]> {
    addons
        .iter()
        .filter(|r| {
            r.row
                .resources
                .contains(&ResourceType::Stream)
        })
        .map(|r| {
            r.row
                .id
        })
        .collect()
}

/// Returns true when `runtime` should run for the given user context.
///
/// `override_ids = None`        → no override active; only `is_default` addons run (background
///                                tasks and users whose addon list hasn't been customised).
/// `override_ids = Some(ids)`   → user has a custom addon list; only those addon IDs run,
///                                plus system addons which always run unconditionally.
fn user_scoped(runtime: &AddonRuntime, override_ids: Option<&[Uuid]>) -> bool {
    if runtime
        .row
        .system
    {
        return true;
    }
    match override_ids {
        None => {
            runtime
                .row
                .is_default
        }
        Some(ids) => ids.contains(
            &runtime
                .row
                .id,
        ),
    }
}

/// Returns `None` for a manifest type with no recognized `MediaKind`
/// equivalent (e.g. fankai's "anime") instead of collapsing it to `Movie`
/// like the default `From<stremio::MediaType>` impl does — that would make
/// `supports_type` believe an anime/series-only addon serves only movies,
/// excluding it from `addons_for::<dyn StreamAddon>` for every
/// Series/Season/Episode lookup.
pub(crate) fn recognized_manifest_media_kind(
    t: sdks::stremio::MediaType,
) -> Option<sdks::remux::MediaKind> {
    use sdks::{remux::MediaKind as MK, stremio::MediaType as MT};
    Some(match t {
        MT::Movie => MK::Movie,
        MT::Series => MK::Series,
        MT::Tv | MT::Channel => MK::TvChannel,
        MT::Album => MK::Album,
        MT::Artist => MK::Artist,
        MT::Track => MK::Track,
        MT::Events => MK::TvChannel,
        MT::Other(s) => match s.as_str() {
            t if crate::db::is_live_tv_type_alias(t) => MK::TvChannel,
            "episode" => MK::Episode,
            "season" => MK::Season,
            "person" => MK::Person,
            "genre" => MK::Genre,
            "studio" => MK::Studio,
            "collection" => MK::Collection,
            "folder" => MK::Folder,
            "stream" => MK::Stream,
            "playlist" => MK::Playlist,
            _ => return None,
        },
    })
}

fn kind_in_type_list(kind: &db::MediaKind, list: &[db::MediaKind]) -> bool {
    list.contains(kind)
        || (matches!(kind, db::MediaKind::Episode | db::MediaKind::Season)
            && list.contains(&db::MediaKind::Series))
}

pub(crate) type ManifestInfo = (
    Vec<remux_sdks::stremio::ResourceRef>,
    Vec<remux_sdks::stremio::MediaType>,
);

const MANIFEST_FAILURE_COOLDOWN: Duration = Duration::from_secs(30);

enum ManifestState {
    Empty,
    Loaded(ManifestInfo),
    Failed { at: Instant, error: String },
}

/// Remembers an addon's manifest once it loaded, and after a failure answers
/// from the failure until the cooldown passes, so an unreachable addon is
/// retried at most once per cooldown however often it is asked.
pub(crate) struct ManifestCache {
    state: tokio::sync::Mutex<ManifestState>,
}

impl Default for ManifestCache {
    fn default() -> Self {
        Self {
            state: tokio::sync::Mutex::new(ManifestState::Empty),
        }
    }
}

impl ManifestCache {
    pub(crate) async fn get_or_fetch<F, Fut>(&self, fetch: F) -> Result<ManifestInfo>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<ManifestInfo>>,
    {
        let mut state = self
            .state
            .lock()
            .await;
        match &*state {
            ManifestState::Loaded(info) => return Ok(info.clone()),
            ManifestState::Failed { at, error }
                if at.elapsed() < MANIFEST_FAILURE_COOLDOWN =>
            {
                return Err(anyhow!("{error}"));
            }
            _ => {}
        }
        match fetch().await {
            Ok(info) => {
                *state = ManifestState::Loaded(info.clone());
                Ok(info)
            }
            Err(e) => {
                *state = ManifestState::Failed {
                    at: Instant::now(),
                    error: format!("{e:#}"),
                };
                Err(e)
            }
        }
    }
}

fn apply_manifest_info(
    caps: &mut AddonCapabilities,
    resource_refs: Vec<remux_sdks::stremio::ResourceRef>,
    raw_types: Vec<remux_sdks::stremio::MediaType>,
) {
    caps.metadata
        .supported_resources = resource_refs;
    if !raw_types.is_empty() {
        caps.metadata
            .supported_types = raw_types
            .into_iter()
            .filter_map(recognized_manifest_media_kind)
            .collect();
    }
}

// ---------------------------------------------------------------------------
// AddonService
// ---------------------------------------------------------------------------

/// How long a search waits for a reader's translated titles after its
/// server-language results arrive.
const TRANSLATED_SEARCH_GRACE: Duration = Duration::from_secs(1);

/// Below this many results a search tries a looser form of the query.
pub(crate) const SEARCH_FEW_RESULTS: usize = 5;

/// `main`'s output, and `extra`'s if it is done by then or within
/// [`TRANSLATED_SEARCH_GRACE`] after.
async fn with_grace<A, B: Default>(
    main: impl std::future::Future<Output = A>,
    extra: impl std::future::Future<Output = B>,
) -> (A, B) {
    let main = main.fuse();
    let extra = extra.fuse();
    futures::pin_mut!(main, extra);
    let mut early = None;
    let a = loop {
        futures::select! {
            a = main => break a,
            b = extra => early = Some(b),
        }
    };
    let b = match early {
        Some(b) => b,
        None => tokio::time::timeout(TRANSLATED_SEARCH_GRACE, extra)
            .await
            .unwrap_or_default(),
    };
    (a, b)
}

#[derive(Clone)]
pub struct AddonService {
    inner: Arc<ArcSwap<Vec<AddonRuntime>>>,
}

#[async_trait]
trait PickCap<T: ?Sized + Send + Sync> {
    async fn pick(&self, media: &db::Media) -> bool;
}

#[async_trait]
impl PickCap<dyn MetaAddon> for AddonRuntime {
    async fn pick(&self, media: &db::Media) -> bool {
        if !self
            .row
            .resources
            .contains(&ResourceType::Meta)
        {
            return false;
        }
        let Some(cap) = self
            .caps
            .meta
            .as_ref()
        else {
            return false;
        };
        let Ok(prefixes) = self
            .live_id_prefixes(&ResourceType::Meta)
            .await
        else {
            return false;
        };
        if let Some(prefixes) = prefixes.as_deref() {
            let gp_ext = media
                .grandparent
                .as_deref()
                .map(|gp| &gp.external_ids);
            let candidates = media.candidate_ids(gp_ext);
            if candidates.is_empty() {
                return false;
            }
            return candidates
                .iter()
                .any(|id| {
                    prefixes
                        .iter()
                        .any(|p| id.starts_with(p.as_str()))
                });
        }
        cap.supports(media)
            .await
    }
}

#[async_trait]
impl PickCap<dyn StreamAddon> for AddonRuntime {
    async fn pick(&self, media: &db::Media) -> bool {
        if !self
            .row
            .resources
            .contains(&ResourceType::Stream)
        {
            return false;
        }
        let Ok(prefixes) = self
            .live_id_prefixes(&ResourceType::Stream)
            .await
        else {
            return false;
        };
        if let Some(prefixes) = prefixes.as_deref() {
            let gp_ext = media
                .grandparent
                .as_deref()
                .map(|gp| &gp.external_ids);
            let candidates = media.candidate_ids(gp_ext);
            if candidates.is_empty() {
                return false;
            }
            return candidates
                .iter()
                .any(|id| {
                    prefixes
                        .iter()
                        .any(|p| id.starts_with(p.as_str()))
                });
        }
        match self
            .caps
            .stream
            .as_ref()
        {
            Some(cap) => cap.supports(media),
            None => false,
        }
    }
}

#[async_trait]
impl PickCap<dyn SubtitleAddon> for AddonRuntime {
    async fn pick(&self, media: &db::Media) -> bool {
        if !self
            .row
            .resources
            .contains(&ResourceType::Subtitles)
        {
            return false;
        }
        let Ok(prefixes) = self
            .live_id_prefixes(&ResourceType::Subtitles)
            .await
        else {
            return false;
        };
        if let Some(prefixes) = prefixes.as_deref() {
            let gp_ext = media
                .grandparent
                .as_deref()
                .map(|gp| &gp.external_ids);
            let candidates = media.candidate_ids(gp_ext);
            if candidates.is_empty() {
                return false;
            }
            return candidates
                .iter()
                .any(|id| {
                    prefixes
                        .iter()
                        .any(|p| id.starts_with(p.as_str()))
                });
        }
        match self
            .caps
            .subtitle
            .as_ref()
        {
            Some(cap) => cap.supports(media),
            None => false,
        }
    }
}

impl AddonService {
    async fn addons_for<T>(
        &self,
        media: &db::Media,
        db: &SqlitePool,
        user_id: Option<Uuid>,
    ) -> Vec<AddonRuntime>
    where
        T: ?Sized + Send + Sync + 'static,
        AddonRuntime: PickCap<T>,
    {
        let candidates = self
            .scoped_for(media, db, user_id)
            .await;
        let picks = futures::future::join_all(
            candidates
                .iter()
                .map(|r| PickCap::<T>::pick(r, media)),
        )
        .await;
        candidates
            .into_iter()
            .zip(picks)
            .filter_map(|(r, picked)| picked.then_some(r))
            .collect()
    }

    /// The addons `user_id` is scoped to for `media`, before the per-capability
    /// pick: [`Self::scoped`] narrowed to the addons that serve `media`'s kind.
    async fn scoped_for(
        &self,
        media: &db::Media,
        db: &SqlitePool,
        user_id: Option<Uuid>,
    ) -> Vec<AddonRuntime> {
        let mut out = self
            .scoped(db, user_id)
            .await;
        out.retain(|r| r.supports_type(&media.kind));
        out
    }

    /// The addons `user_id` is scoped to: system addons plus the user's
    /// `addon_users` override (or the defaults), in override priority order.
    /// Empty when the override can't be loaded.
    async fn scoped(
        &self,
        db: &SqlitePool,
        user_id: Option<Uuid>,
    ) -> Vec<AddonRuntime> {
        let override_ids = match user_id {
            Some(uid) => match addon::user_addon_override(db, uid).await {
                Ok(ids) => ids,
                Err(e) => {
                    tracing::error!(error = %e, "failed to load user addon override");
                    return Vec::new();
                }
            },
            None => None,
        };
        let mut out: Vec<AddonRuntime> = self
            .inner
            .load()
            .iter()
            .filter(|r| user_scoped(r, override_ids.as_deref()))
            .cloned()
            .collect();
        if let Some(ids) = &override_ids {
            out.sort_by_key(|r| {
                ids.iter()
                    .position(|id| {
                        *id == r
                            .row
                            .id
                    })
                    .unwrap_or(usize::MAX)
            });
        }
        out
    }

    /// The stream addons `user_id` is scoped to, in priority order. A user is
    /// only served stream rows from these (see [`db::Media::streams`]).
    pub async fn stream_scope(
        &self,
        db: &SqlitePool,
        user_id: Option<Uuid>,
    ) -> Arc<[Uuid]> {
        stream_ids(
            &self
                .scoped(db, user_id)
                .await,
        )
    }

    /// The addons to tell what `user_id` does, with the types and ids each one
    /// takes: those the user is scoped to with `resource` switched on and in
    /// their manifest.
    pub async fn event_addons(
        &self,
        db: &SqlitePool,
        user_id: Uuid,
        resource: &ResourceType,
    ) -> Vec<(AddonRuntime, remux_sdks::stremio::ResourceRef)> {
        let wants = |r: &AddonRuntime| {
            r.row
                .resources
                .contains(resource)
                && r.caps
                    .event
                    .is_some()
        };
        // Usually there is none, which needs no query.
        if !self
            .inner
            .load()
            .iter()
            .any(wants)
        {
            return Vec::new();
        }
        let mut out = Vec::new();
        for runtime in self
            .scoped(db, Some(user_id))
            .await
        {
            if !wants(&runtime) {
                continue;
            }
            if let Some(declared) = runtime
                .live_resource(resource)
                .await
            {
                out.push((runtime, declared));
            }
        }
        out
    }

    /// The media tracker capability of one enabled addon, if it has one. Returns
    /// `None` once an addon is disabled or deleted, which is why queued
    /// deliveries treat that as permanent rather than retrying forever.
    pub fn media_tracker_for(
        &self,
        addon_id: Uuid,
    ) -> Option<Arc<dyn media_tracker::MediaTrackerAddon>> {
        self.inner
            .load()
            .iter()
            .find(|r| {
                r.row
                    .id
                    == addon_id
                    && r.row
                        .enabled
            })
            .and_then(|r| {
                r.caps
                    .media_tracker
                    .clone()
            })
    }

    /// Whether any enabled addon can track at all. Nothing can be connected to
    /// an addon that is not installed, so this answers without a query.
    pub fn has_media_tracker(&self) -> bool {
        self.inner
            .load()
            .iter()
            .any(|r| {
                r.row
                    .enabled
                    && r.caps
                        .media_tracker
                        .is_some()
            })
    }

    /// Swaps the live runtime list. Test-only: the real list is built from
    /// `registered_presets()`, which has no way to carry a stub addon, so
    /// without this seam the delivery path can only be exercised by shipping a
    /// provider.
    #[cfg(test)]
    pub fn replace_runtimes_for_test(&self, runtimes: Vec<AddonRuntime>) {
        self.inner
            .store(Arc::new(runtimes));
    }

    pub async fn list_for_user(
        &self,
        db: &SqlitePool,
        user_id: Option<Uuid>,
    ) -> Vec<AddonRuntime> {
        let override_ids = match user_id {
            Some(uid) => match addon::user_addon_override(db, uid).await {
                Ok(ids) => ids,
                Err(e) => {
                    tracing::error!(error = %e, "failed to load user addon override");
                    return Vec::new();
                }
            },
            None => None,
        };
        let mut out: Vec<AddonRuntime> = self
            .inner
            .load()
            .iter()
            .filter(|r| user_scoped(r, override_ids.as_deref()))
            .cloned()
            .collect();
        if let Some(ids) = &override_ids {
            out.sort_by_key(|r| {
                ids.iter()
                    .position(|id| {
                        *id == r
                            .row
                            .id
                    })
                    .unwrap_or(usize::MAX)
            });
        }
        out
    }

    pub async fn from_db(db: &SqlitePool, config: &crate::Config) -> Result<Self> {
        let runtimes = Self::load_runtimes(db, config).await?;
        Ok(Self {
            inner: Arc::new(ArcSwap::from_pointee(runtimes)),
        })
    }

    async fn load_runtimes(
        db: &SqlitePool,
        config: &crate::Config,
    ) -> Result<Vec<AddonRuntime>> {
        let presets = registered_presets();
        let addons = Addon::list(db).await?;
        let mut pending = Vec::new();

        for addon in addons
            .into_iter()
            .filter(|a| a.enabled)
        {
            let Some(preset) = presets
                .iter()
                .find(|p| {
                    p.id()
                        == addon
                            .preset
                            .kind
                })
            else {
                warn!(
                    addon_id = %addon.id,
                    kind = %addon.preset.kind,
                    "skipping addon with unknown preset kind"
                );
                continue;
            };
            match preset.from_cfg(
                addon.id,
                addon
                    .preset
                    .config
                    .expose(),
                config,
            ) {
                Ok(mut caps) => {
                    // Start with the preset's static metadata, then upgrade with live manifest data.
                    caps.metadata = preset.metadata();
                    pending.push((addon, caps));
                }
                Err(e) => warn!(
                    addon_id = %addon.id,
                    kind = %addon.preset.kind,
                    error = %e,
                    "failed to instantiate addon"
                ),
            }
        }

        // Manifests are fetched concurrently so N stalled addons cost one
        // timeout window, not N.
        let runtimes = futures::future::join_all(
            pending
                .into_iter()
                .map(|(addon, mut caps)| async move {
                    if let Some(kind) = caps
                        .kind
                        .clone()
                    {
                        match kind
                            .available_info()
                            .await
                        {
                            Ok(Some((resource_refs, raw_types))) => {
                                apply_manifest_info(
                                    &mut caps,
                                    resource_refs,
                                    raw_types,
                                );
                            }
                            Ok(None) => {}
                            Err(e) => {
                                caps.manifest_unreachable = true;
                                warn!(
                                    addon_id = %addon.id,
                                    name = %addon.name,
                                    error = %e,
                                    "failed to fetch addon manifest at load time"
                                );
                            }
                        }
                    }
                    AddonRuntime { row: addon, caps }
                }),
        )
        .await;
        Ok(runtimes)
    }

    pub async fn reload(&self, db: &SqlitePool, config: &crate::Config) -> Result<()> {
        let runtimes = Self::load_runtimes(db, config).await?;
        self.inner
            .store(Arc::new(runtimes));
        Ok(())
    }

    pub fn list(&self) -> arc_swap::Guard<Arc<Vec<AddonRuntime>>> {
        self.inner
            .load()
    }

    pub fn get(&self, id: Uuid) -> Option<AddonRuntime> {
        self.inner
            .load()
            .iter()
            .find(|r| {
                r.row
                    .id
                    == id
            })
            .cloned()
    }

    /// Whether `collection_id` is the manual collection an addon keeps in sync
    /// with one of its catalogs.
    pub fn syncs_collection(&self, collection_id: Uuid) -> bool {
        self.inner
            .load()
            .iter()
            .any(|r| {
                r.row
                    .catalog_states()
                    .iter()
                    .filter(|(_, state)| state.collection)
                    .any(|(provider_catalog_id, _)| {
                        let catalog = Uuid::new_v5(
                            &r.row
                                .id,
                            provider_catalog_id.as_bytes(),
                        );
                        catalog_collection_id(&catalog) == collection_id
                    })
            })
    }

    /// The addons with catalogs that have Catalog ticked.
    pub fn catalog_addons(&self) -> Vec<AddonRuntime> {
        self.inner
            .load()
            .iter()
            .filter(|r| {
                r.catalog
                    .is_some()
                    && r.row
                        .resources
                        .contains(&ResourceType::Catalog)
            })
            .cloned()
            .collect()
    }

    /// Returns `(addon, catalogs)` pairs for every catalog-capable addon that could
    /// produce any of `kinds`, with each addon's catalog list already filtered down to
    /// catalogs whose own `media_kind` is one of `kinds`. Addons are pre-filtered via
    /// `supports_type` as a cheap upper-bound check before calling `catalog_list()`
    /// (which may hit the network); per-addon listing errors are logged and skipped.
    pub async fn catalogs_for_kinds(
        &self,
        ctx: &AppContext,
        kinds: &[db::MediaKind],
    ) -> Vec<(AddonRuntime, Vec<ResolvedCatalog>)> {
        let mut out = Vec::new();
        for runtime in self
            .catalog_addons()
            .into_iter()
            .filter(|r| {
                kinds
                    .iter()
                    .any(|k| r.supports_type(k))
            })
        {
            let addon_id = runtime
                .row
                .id;
            let resolved = match runtime
                .resolve_catalogs(ctx)
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    warn!(addon = %addon_id, error = %e, "failed to list addon catalogs, skipping");
                    continue;
                }
            };
            // An addon serving several kinds (live TV channels and movie
            // streams) only contributes the catalogs of the asked-for kinds.
            let resolved: Vec<_> = resolved
                .into_iter()
                .filter(|c| {
                    c.media_kind
                        .as_ref()
                        .is_none_or(|k| kind_in_type_list(k, kinds))
                })
                .collect();
            if resolved.is_empty() {
                continue;
            }
            out.push((runtime, resolved));
        }
        out
    }

    pub async fn purge_indexes(&self, ctx: &AppContext) -> Result<()> {
        let addons: Vec<AddonRuntime> = self
            .inner
            .load()
            .iter()
            .cloned()
            .collect();
        for runtime in &addons {
            if let Some(index) = &runtime.index {
                if let Err(e) = index
                    .purge_index(ctx, &runtime.row)
                    .await
                {
                    warn!(addon = %runtime.row.name, error = %e, "purge_index failed");
                }
            }
        }
        Ok(())
    }

    /// Rough per-addon item-count guess when an addon has never been scanned
    /// before (so `IndexAddon::index_estimate` has nothing to go on yet) —
    /// just enough to size the progress total sensibly; corrected against the
    /// real count as soon as that addon's own scan completes.
    const INDEX_ESTIMATE_FALLBACK: usize = 250;

    fn indexable_addons(&self) -> Vec<AddonRuntime> {
        self.inner
            .load()
            .iter()
            .filter(|r| {
                r.row
                    .enabled
                    && r.index
                        .is_some()
            })
            .cloned()
            .collect()
    }

    /// Sum of each indexable addon's best-known item count (its last real
    /// scan size, or a fallback guess when it's never been scanned) — sizes
    /// `RefreshLibrary`'s overall progress total before `refresh_indexes` has
    /// actually run.
    pub async fn estimate_index_items(&self, ctx: &AppContext) -> usize {
        let mut total = 0usize;
        for runtime in self.indexable_addons() {
            let Some(index) = &runtime.index else {
                continue;
            };
            total += index
                .index_estimate(ctx, &runtime.row)
                .await
                .unwrap_or(Self::INDEX_ESTIMATE_FALLBACK);
        }
        total
    }

    /// Refreshes every enabled addon's index, weighting each addon's slice of
    /// `item_progress` by its own item-count estimate (correcting that
    /// estimate against the real count once its scan completes) rather than
    /// splitting the range evenly — an addon that's disabled or has nothing to
    /// do no longer eats an equal share of the bar regardless of its actual
    /// size. Returns the real total item count indexed, for the caller to use
    /// as the base offset for the next phase, and whether any index changed (a
    /// failed scan counts as changed, since it may have written part of one).
    pub async fn refresh_indexes(
        &self,
        ctx: &AppContext,
        item_progress: &ItemProgress,
        base: usize,
    ) -> Result<(usize, crate::tasks::LibraryChange)> {
        let addons = self.indexable_addons();
        let mut change = crate::tasks::LibraryChange::Unchanged;
        info!(addons = addons.len(), "starting index refresh");
        let start = std::time::Instant::now();
        let mut offset = base;
        for runtime in &addons {
            let Some(index) = &runtime.index else {
                continue;
            };
            let estimate = index
                .index_estimate(ctx, &runtime.row)
                .await
                .unwrap_or(Self::INDEX_ESTIMATE_FALLBACK);
            let sub = item_progress.child(offset, estimate);
            match index
                .refresh_index(ctx, &runtime.row, sub.clone())
                .await
            {
                Ok(addon_change) => change |= addon_change,
                Err(e) => {
                    change = crate::tasks::LibraryChange::Changed;
                    warn!(addon = %runtime.row.name, error = %e, "refresh_index failed");
                }
            }
            // Always finish this addon's own slice, whether it succeeded or
            // failed — otherwise a failure can leave the bar sitting at this
            // addon's starting point until unrelated later work moves it.
            sub.set(100.0);
            let actual = index
                .index_estimate(ctx, &runtime.row)
                .await
                .unwrap_or(estimate);
            item_progress.adjust_total(actual as i64 - estimate as i64);
            offset += actual;
        }
        info!(addons = addons.len(), elapsed = ?start.elapsed(), items = offset - base, ?change, "index refresh complete");
        Ok((offset - base, change))
    }

    pub fn get_catalog(&self, id: Uuid) -> Option<Arc<dyn CatalogAddon>> {
        self.inner
            .load()
            .iter()
            .find(|r| {
                r.row
                    .id
                    == id
            })
            .and_then(|r| {
                r.catalog
                    .clone()
            })
    }

    /// Return the tags configured for a specific catalog within an addon.
    pub fn catalog_tags(&self, addon_uuid: &str, local_cat_id: &str) -> Vec<String> {
        let Ok(id) = Uuid::parse_str(addon_uuid) else {
            return vec![];
        };
        self.inner
            .load()
            .iter()
            .find(|r| {
                r.row
                    .id
                    == id
            })
            .map(|r| {
                r.row
                    .catalog_states()
                    .get(local_cat_id)
                    .map(|s| {
                        s.tags
                            .clone()
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    }

    pub fn make_catalog_stream(
        &self,
        media_id: &str,
    ) -> Option<Box<dyn RemoteMediaStream>> {
        let rest = media_id.strip_prefix("addon:")?;
        let (uuid_str, local_id) = rest.split_once(':')?;
        let id = Uuid::parse_str(uuid_str).ok()?;
        let addon = self
            .inner
            .load()
            .iter()
            .find(|r| {
                r.row
                    .id
                    == id
            })
            .and_then(|r| {
                r.catalog
                    .clone()
            })?;
        Some(Box::new(AddonCatalogStream {
            addon,
            local_id: local_id.to_string(),
        }))
    }

    #[tracing::instrument(level = "debug", target = "remux_server::metadata_refresh", skip_all, fields(id = %media.id, title = %media.title, kind = %media.kind, force_refresh))]
    pub async fn refresh_meta(
        &self,
        media: &mut db::Media,
        ctx: &AppContext,
        force_refresh: bool,
        config: &api::ServerConfiguration,
    ) -> Result<()> {
        media
            .grandparent(&ctx.db)
            .instrument(tracing::debug_span!(target: "remux_server::metadata_refresh", "grandparent_lookup"))
            .await
            .ok();

        // Fill in whatever external ids we can before any addon runs, so
        // every addon in this batch sees the fuller id set rather than each
        // doing its own partial, addon-specific resolution.
        //
        // Seasons and episodes already carry the TMDB identity needed by their
        // metadata providers. Do not turn a metadata tree refresh into a
        // per-child external-ID enrichment job; that remains available to
        // explicit callers of `resolve_external_ids` when it is actually needed.
        let resolves_external_ids =
            !matches!(media.kind, db::MediaKind::Season | db::MediaKind::Episode);
        if resolves_external_ids {
            MediaResolveService::resolve_external_ids(media, ctx, false)
                .instrument(tracing::debug_span!(target: "remux_server::metadata_refresh", "resolve_external_ids"))
                .await;
        }

        let applicable = self
            .addons_for::<dyn MetaAddon>(media, &ctx.db, None)
            .await;

        trace!(
            target: "remux_server::metadata_refresh",
            id = %media.id,
            title = %media.title,
            kind = %media.kind,
            addons = %applicable.iter().map(|r| r.row.name.as_str()).collect::<Vec<_>>().join(", "),
            "metadata refresh addons selected"
        );

        if applicable.is_empty() {
            return Ok(());
        }

        // Cap on a single addon's `meta_fetch` call, below. Some addons
        // (observed: AIO, proxying to a third-party `aiometadata` backend)
        // hang up to their own ~30s upstream timeout under load; without
        // this, one bad addon stalls the whole item even though the other
        // addons in the same fan-out already finished.
        let addon_fetch_timeout = config.addon_fetch_timeout();
        let media_ref: &db::Media = media;
        let results = async {
        futures::future::join_all(
            applicable
                .iter()
                .map(|r| {
                    let addon = r
                        .row
                        .name
                        .clone();
                    let span = tracing::debug_span!(target: "remux_server::metadata_refresh", "addon_meta_fetch", addon = %addon);
                    async move {
                        let meta_addon = r
                            .meta
                            .as_ref()
                            .unwrap();
                        // A shared upstream cooldown (see `SharedRateLimit`) that outlasts
                        // our own timeout would otherwise consume the entire budget just
                        // waiting for it to clear, dying before a request is ever sent —
                        // indistinguishable from a genuinely hung addon, but really just
                        // the rate limiter doing its job. Skip the attempt entirely rather
                        // than let that masquerade as a failure.
                        let cooldown = meta_addon
                            .rate_limit_cooldown()
                            .await;
                        if cooldown >= addon_fetch_timeout {
                            return Err(anyhow::Error::new(CooldownSkipped(cooldown)));
                        }
                        fetch_meta_with_retry(
                            meta_addon.as_ref(),
                            &addon,
                            media_ref,
                            ctx,
                            config,
                            addon_fetch_timeout,
                        )
                        .await
                    }
                    .instrument(span)
                }),
        )
        .await
        }
        .instrument(tracing::debug_span!(target: "remux_server::metadata_refresh", "addon_meta_fetch_all", addons = applicable.len()))
        .await;

        // Accumulate all addon patches into a fresh empty object so the
        // highest-priority addon (first in list, lowest priority number) wins
        // each field — later addons only fill gaps. The real `media` stays
        // untouched until the combined result is applied once at the end,
        // where `force_refresh` controls whether existing values are replaced.
        let mut combined: Option<db::Media> = None;
        // Every addon answered, even if only to say it doesn't know the item.
        let mut all_answered = true;
        // At least one addon answered. When none did (every addon errored or
        // was skipped), the refresh didn't happen and must not count as done.
        let mut any_answered = false;
        for (r, result) in applicable
            .iter()
            .zip(results)
        {
            match result {
                Ok(Some(patch)) => {
                    any_answered = true;
                    let acc = combined.get_or_insert_with(db::Media::default);
                    apply_meta(acc, patch, false);
                }
                Ok(None) => any_answered = true,
                // The addon simply doesn't know this item; not worth an error
                // per item on every refresh.
                Err(e) if is_not_found(&e) => {
                    any_answered = true;
                    debug!(addon = %r.row.name, error = %e, "meta addon has no entry")
                }
                Err(e) if e.is::<CooldownSkipped>() => {
                    all_answered = false;
                    debug!(addon = %r.row.name, error = %e, "meta addon skipped")
                }
                Err(e) => {
                    all_answered = false;
                    warn!(addon = %r.row.name, error = %e, "meta addon error")
                }
            }
        }
        if let Some(combined) = combined {
            // A forced refresh replaces everything, so what no addon returns
            // any more goes too. Only when every addon answered: one that
            // failed would otherwise lose its fields until the next refresh.
            if force_refresh && all_answered {
                clear_missing(media, &combined);
            }
            apply_meta(media, combined, force_refresh);
        }

        // Apply SxxExx / "Season N" title formatting once, after all patches are merged.
        // Calling it inside apply_meta would re-apply the prefix on every patch.
        apply_title_format(media);

        // External IDs resolved by meta enrichment may now match a row already
        // in the DB under a different id (e.g. discovered via a different
        // addon first) — adopt it rather than drifting into a duplicate.
        // Season/Episode identity is anchored to parent_id, not external IDs —
        // skip them.
        if matches!(media.kind, db::MediaKind::Movie | db::MediaKind::Series) {
            if let Some(existing_id) =
                db::Media::find_existing_id_by_ext(&ctx.db, media)
                    .instrument(tracing::debug_span!(target: "remux_server::metadata_refresh", "find_existing_id_by_ext"))
                    .await
            {
                media.id = existing_id;
            }
        }
        if media.kind == db::MediaKind::Person {
            if let Some(tmdb_id) = media
                .external_ids
                .tmdb
            {
                media.id = crate::common::stable_media_uuid(
                    &db::MediaKind::Person,
                    &tmdb_id.to_string(),
                );
            }
        }

        // Left unset when no addon answered, so the item is picked up again on
        // the next refresh instead of waiting out the backoff window.
        if any_answered {
            media.refreshed_at = Some(chrono::Utc::now().naive_utc());
        }

        Ok(())
    }

    pub fn get_tree(
        &self,
        root: db::Media,
        ctx: &AppContext,
    ) -> impl futures::Stream<Item = db::Media> + 'static {
        let svc = self.clone();
        let ctx = ctx.clone();
        async_stream::stream! {
            let mut seen = std::collections::HashSet::new();
            seen.insert(root.id);
            let mut queue = vec![root];

            while let Some(node) = queue.pop() {
                let applicable: Vec<Arc<dyn TreeAddon>> = svc
                    .inner
                    .load()
                    .iter()
                    .filter_map(|r| {
                        if !r
                            .tree
                            .as_ref()
                            .map(|t| t.supports(&node))
                            .unwrap_or(false)
                        {
                            return None;
                        }
                        if let Some(prefixes) = r.resource_id_prefixes(&ResourceType::Meta)
                        {
                            let gp_ext = node
                                .grandparent
                                .as_deref()
                                .map(|gp| &gp.external_ids);
                            let candidates = node.candidate_ids(gp_ext);
                            if candidates.is_empty()
                                || !candidates
                                    .iter()
                                    .any(|id| prefixes.iter().any(|p| id.starts_with(p.as_str())))
                            {
                                return None;
                            }
                        }
                        r.tree
                            .as_ref()
                            .cloned()
                    })
                    .collect();

                for addon in &applicable {
                    match addon
                        .get_children(&node, &ctx)
                        .await
                    {
                        Ok(Some(children)) if !children.is_empty() => {
                            for child in children {
                                if seen.insert(child.id) {
                                    let is_leaf = matches!(
                                        child.kind,
                                        db::MediaKind::Episode | db::MediaKind::Track
                                    );
                                    if !is_leaf {
                                        queue.push(child.clone());
                                    }
                                    yield child;
                                }
                            }
                            break;
                        }
                        Ok(_) => continue,
                        Err(e) => {
                            debug!(id = %node.id, error = %e, "get_children failed");
                            continue;
                        }
                    }
                }
            }
        }
    }

    /// Processes each item's metadata/tree and upserts it, returning the map of
    /// `original_id -> final_id` for every item that was passed in.
    ///
    /// The two ids differ whenever `process_meta_item_inner` adopts an existing
    /// row's UUID via `find_existing_id_by_ext` (dedup by external ID) instead of
    /// writing under the caller-computed id. Callers that recorded anything keyed
    /// on the pre-call id (catalog membership rows, stale-member diffs, etc.) MUST
    /// remap through this before using it — the row was upserted under `final_id`,
    /// not `original_id`.
    #[tracing::instrument(level = "debug", target = "remux_server::metadata_refresh", skip_all, fields(items = media.len(), force_refresh))]
    pub async fn process_meta_batch(
        &self,
        media: Vec<db::Media>,
        ctx: &AppContext,
        force_refresh: bool,
        on_item_done: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<HashMap<Uuid, Uuid>> {
        self.process_meta_batch_with(
            media,
            ctx,
            force_refresh,
            on_item_done,
            SeriesWalk::Full,
        )
        .await
    }

    /// [`Self::process_meta_batch`] for a scheduled refresh that isn't
    /// forced: a series' closed seasons (see [`closed_seasons`]) are not
    /// walked, except once every [`db::SEASONS_WALK_DAYS`]. The series and
    /// its season list are still fetched, so a new season is walked at once.
    pub async fn process_scheduled_batch(
        &self,
        media: Vec<db::Media>,
        ctx: &AppContext,
    ) -> Result<HashMap<Uuid, Uuid>> {
        self.process_meta_batch_with(media, ctx, false, None, SeriesWalk::Scheduled)
            .await
    }

    /// [`Self::process_meta_batch`] for the new items of a catalog import. With
    /// `catalog_series_episodes` set to less than `all`, a series is stored
    /// without some or all of its seasons and episodes; they are walked when it
    /// is opened (see `MediaResolveService::walk_deferred_children`).
    pub async fn process_new_catalog_batch(
        &self,
        media: Vec<db::Media>,
        ctx: &AppContext,
    ) -> Result<HashMap<Uuid, Uuid>> {
        self.process_meta_batch_with(media, ctx, true, None, SeriesWalk::NewCatalogItem)
            .await
    }

    async fn process_meta_batch_with(
        &self,
        media: Vec<db::Media>,
        ctx: &AppContext,
        force_refresh: bool,
        on_item_done: Option<Arc<dyn Fn() + Send + Sync>>,
        walk: SeriesWalk,
    ) -> Result<HashMap<Uuid, Uuid>> {
        use futures::StreamExt;

        let config = db::Settings::get_config_or_default(&ctx.db).await;
        // Clamp before casting: a persisted/API-set 0 or negative value would
        // otherwise stall `buffer_unordered` (0) or wrap around to near
        // `usize::MAX` (negative), not just fail to throttle.
        let concurrency = config
            .meta_concurrency
            .max(1) as usize;
        trace!(
            target: "remux_server::metadata_refresh",
            items = media.len(),
            force_refresh,
            concurrency,
            "processing metadata batch"
        );
        let config = Arc::new(config);
        // Shared across this whole batch — top-level items, and every season/
        // episode any of them refreshes — so nested fan-out inside a single
        // item's own tree walk can't multiply past this budget. See
        // `process_meta_item_inner` for where seasons/episodes acquire from it.
        let semaphore = Arc::new(tokio::sync::Semaphore::new(concurrency));

        let svc = self.clone();
        let ctx_owned = ctx.clone();

        let mut stream = std::pin::pin!(
            futures::stream::iter(media)
                .map(move |m| {
                    let svc = svc.clone();
                    let ctx = ctx_owned.clone();
                    let cfg = Arc::clone(&config);
                    let sem = Arc::clone(&semaphore);
                    let original_id = m.id;
                    async move {
                        let final_id = svc
                            .process_meta_item_inner(
                                m,
                                ctx,
                                force_refresh,
                                cfg,
                                sem,
                                walk,
                            )
                            .await;
                        (original_id, final_id)
                    }
                })
                .buffer_unordered(concurrency)
        );

        let mut id_map = HashMap::new();
        while let Some((original_id, final_id)) = stream
            .next()
            .await
        {
            if let Some(ref f) = on_item_done {
                f();
            }
            id_map.insert(original_id, final_id);
        }

        Ok(id_map)
    }

    /// Fetch the direct children of `node` from the first applicable tree addon.
    /// Returns an empty vec if no addon supports this node or none return children.
    #[tracing::instrument(level = "debug", target = "remux_server::metadata_refresh", skip_all, fields(node_id = %node.id, node_kind = %node.kind))]
    async fn get_direct_children(
        &self,
        node: &db::Media,
        ctx: &AppContext,
        config: &api::ServerConfiguration,
    ) -> Vec<db::Media> {
        let fetch_timeout = config.addon_fetch_timeout();
        let applicable: Vec<Arc<dyn TreeAddon>> = self
            .inner
            .load()
            .iter()
            .filter_map(|r| {
                if !r
                    .row
                    .resources
                    .contains(&ResourceType::Meta)
                {
                    return None;
                }
                if !r
                    .tree
                    .as_ref()
                    .map(|t| t.supports(node))
                    .unwrap_or(false)
                {
                    return None;
                }
                if let Some(prefixes) = r.resource_id_prefixes(&ResourceType::Meta) {
                    let gp_ext = node
                        .grandparent
                        .as_deref()
                        .map(|gp| &gp.external_ids);
                    let candidates = node.candidate_ids(gp_ext);
                    if candidates.is_empty()
                        || !candidates
                            .iter()
                            .any(|id| {
                                prefixes
                                    .iter()
                                    .any(|p| id.starts_with(p.as_str()))
                            })
                    {
                        return None;
                    }
                }
                r.tree
                    .as_ref()
                    .cloned()
            })
            .collect();

        for addon in &applicable {
            let cooldown = addon
                .rate_limit_cooldown()
                .await;
            if cooldown >= fetch_timeout {
                debug!(
                    id = %node.id,
                    cooldown = ?cooldown,
                    "skipping tree fetch: shared rate limit cooldown exceeds timeout"
                );
                continue;
            }
            let result = tokio::time::timeout(
                fetch_timeout,
                addon
                    .get_children(node, ctx)
                    .instrument(tracing::debug_span!(target: "remux_server::metadata_refresh", "addon_get_children")),
            )
            .await
            .unwrap_or_else(|_| {
                Err(anyhow!(
                    "addon get_children timed out after {:?}",
                    fetch_timeout
                ))
            });
            match result {
                Ok(Some(children)) if !children.is_empty() => {
                    debug!(children = children.len(), "get_direct_children fetched");
                    return children;
                }
                Ok(_) => continue,
                Err(e) => debug!(error = %e, "get_children failed"),
            }
        }
        vec![]
    }

    /// Load a map of `(kind_str, idx) → existing_uuid` for all direct children
    /// of `parent_id` that have a non-null idx. Used to adopt existing UUIDs
    /// for children arriving with a different computed UUID.
    /// Maps `(kind, idx)` -> `(id, refreshed_at)` for existing children of `parent_id`.
    /// Callers must adopt *both* fields when re-matching a freshly-parsed child from
    /// an addon to an existing row — the addon has no concept of `refreshed_at`, so a
    /// child that only adopts `id` always looks unrefreshed to `child_refresh_force`,
    /// forcing every episode to be refetched on every single pass.
    async fn child_uuid_map(
        &self,
        db: &sqlx::SqlitePool,
        parent_id: Uuid,
    ) -> std::collections::HashMap<(String, i64), (Uuid, Option<chrono::NaiveDateTime>)>
    {
        sqlx::query_as::<_, (String, Option<i64>, Uuid, Option<chrono::NaiveDateTime>)>(
            "SELECT CAST(kind AS TEXT), idx, id, refreshed_at FROM media WHERE parent_id = ? AND idx IS NOT NULL",
        )
        .bind(parent_id)
        .fetch_all(db)
        .await
        .inspect_err(|e| error!(parent_id = %parent_id, error = %e, "child_uuid_map query failed"))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, idx, id, refreshed_at)| idx.map(|i| ((k, i), (id, refreshed_at))))
        .collect()
    }

    pub(crate) async fn process_meta_item(
        &self,
        media: db::Media,
        ctx: AppContext,
        force_refresh: bool,
        config: Arc<api::ServerConfiguration>,
        semaphore: Arc<tokio::sync::Semaphore>,
    ) -> Uuid {
        self.process_meta_item_inner(
            media,
            ctx,
            force_refresh,
            config,
            semaphore,
            SeriesWalk::Full,
        )
        .await
    }

    /// [`Self::process_meta_item`] for the part of a partially stored series
    /// that `scope` names.
    pub(crate) async fn process_meta_seasons(
        &self,
        media: db::Media,
        ctx: AppContext,
        config: Arc<api::ServerConfiguration>,
        semaphore: Arc<tokio::sync::Semaphore>,
        scope: SeasonScope,
    ) -> Uuid {
        self.process_meta_item_inner(
            media,
            ctx,
            false,
            config,
            semaphore,
            SeriesWalk::Seasons(scope),
        )
        .await
    }

    /// Total elapsed here (via span close) covers the whole tree walk for one
    /// root item — root refresh plus every child/grandchild — see the
    /// `children_refresh`/`children_upsert`/`grandchildren`/
    /// `grandchildren_refresh`/`grandchildren_upsert` spans below for the
    /// breakdown.
    #[tracing::instrument(level = "debug", target = "remux_server::metadata_refresh", skip_all, fields(id = %media.id, title = %media.title, kind = %media.kind, force_refresh))]
    async fn process_meta_item_inner(
        &self,
        mut media: db::Media,
        ctx: AppContext,
        force_refresh: bool,
        config: Arc<api::ServerConfiguration>,
        semaphore: Arc<tokio::sync::Semaphore>,
        walk: SeriesWalk,
    ) -> Uuid {
        use futures::StreamExt;

        // Bounds how many season/episode tasks are polled concurrently within
        // this one item's own tree walk; actual network concurrency is capped
        // by `semaphore` regardless, so this only needs to be "large enough
        // to not artificially serialize" — reusing the same configured value
        // keeps it consistent with the outer batch's own concurrency knob.
        let concurrency = config
            .meta_concurrency
            .max(1) as usize;

        let original_id = media.id;

        let root_refresh_result = {
            let _permit = semaphore
                .acquire()
                .instrument(tracing::debug_span!(target: "remux_server::metadata_refresh", "root_permit_wait"))
                .await
                .expect("semaphore is never closed");
            self.refresh_meta(&mut media, &ctx, force_refresh, &config)
                .await
        };
        if let Err(e) = root_refresh_result {
            warn!(id = %media.id, error = %e, "failed to refresh metadata, keeping as-is");
            if let Err(e) = db::Media::upsert(&ctx.db, &[media.clone()]).await {
                error!(id = %media.id, error = %e, "failed to upsert media");
            } else {
                save_pending_relations(&ctx, &[media.clone()]).await;
                save_pending_tags(&ctx, &[media.clone()]).await;
            }
            // Evict per-series caches/failure markers here too, not just on
            // the success paths below — `medias_cache` and `failed` are
            // scoped to the addon's own lifetime, not one refresh run, so a
            // series that hits this path and never reaches the eviction call
            // stays cached (or permanently blacklisted) across every future
            // refresh until the server restarts.
            self.notify_series_done(&media);
            return media.id;
        }

        // If this Person's ID was rewritten (name-keyed → tmdb-keyed) by refresh_meta,
        // delete the stale name-keyed row so it doesn't linger as a duplicate.
        if media.kind == db::MediaKind::Person && media.id != original_id {
            if let Err(e) = db::Media::delete(&ctx.db, &original_id).await {
                warn!(
                    old_id = %original_id,
                    new_id = %media.id,
                    error = %e,
                    "failed to delete stale name-keyed person row"
                );
            }
        }

        // Resolve actual UUID: adopt an existing DB row that shares any external ID.
        // Cascades stale parent_id / grandparent_id references in existing children
        // before adopting, so those rows stay attached to the correct parent UUID.
        let computed_id = media.id;
        let mut root_was_remapped = false;
        if let Some(existing_id) =
            db::Media::find_existing_id_by_ext(&ctx.db, &media).await
        {
            if existing_id != computed_id {
                if let Err(e) = db::Media::cascade_update_parent_refs(
                    &ctx.db,
                    computed_id,
                    existing_id,
                )
                .await
                {
                    warn!(old = %computed_id, new = %existing_id, error = %e,
                        "cascade_update_parent_refs failed");
                }
                media.id = existing_id;
                root_was_remapped = true;
            }
        }
        // Upsert root. Images are held back and attached separately below:
        // `Media::upsert` inserts `media_images` rows keyed on the item's own
        // `id` in the *same* transaction as the root row's insert, but a
        // per-kind external-id unique index violation (see the migration
        // that added them) can redirect that root insert onto a different
        // existing row via `ON CONFLICT DO UPDATE` — leaving an images
        // insert keyed on an id that was never actually written, which
        // fails the deferred `media_images.media_id` foreign key. Inserting
        // images after the id below is confirmed avoids that entirely.
        let pending_images = std::mem::take(&mut media.images);
        if let Err(e) = db::Media::upsert(&ctx.db, &[media.clone()]).await {
            // A unique-index violation here (rather than a plain PK conflict)
            // means one of `media`'s external IDs is already owned by a
            // *different* row than the one we just adopted — the ambiguous-
            // match resolver can only redirect onto one row, so a second,
            // disjoint match is left dangling. Merge that row into ours and
            // retry once instead of failing identically on every future
            // refresh.
            let is_unique_violation = matches!(
                e.downcast_ref::<sqlx::Error>(),
                Some(sqlx::Error::Database(db_err)) if db_err.is_unique_violation()
            );
            let merged = is_unique_violation
                && db::Media::merge_conflicting_duplicate(&ctx.db, &media).await;
            if !merged {
                error!(id = %media.id, error = %e, "failed to upsert root media");
                self.notify_series_done(&media);
                return media.id;
            }
            if let Err(e2) = db::Media::upsert(&ctx.db, &[media.clone()]).await {
                error!(id = %media.id, error = %e2,
                    "failed to upsert root media after duplicate merge");
                self.notify_series_done(&media);
                return media.id;
            }
        }

        // The upsert above may have silently landed on a different row than
        // `media.id`: `Media::upsert`'s `ON CONFLICT DO UPDATE` has no
        // conflict target, so SQLite fires it for ANY unique index
        // violation, not just the primary key — including the per-kind
        // external-id unique indexes. If another concurrent task committed
        // a row under a different id with the same external id between our
        // dedup check above and this upsert, our own insert gets silently
        // redirected onto that row instead of failing or creating a
        // duplicate. Re-check now (authoritative, since our own write just
        // committed) and correct our bookkeeping before anything downstream
        // (season/episode trees, catalog relations) keys off the wrong id.
        if let Some(existing_id) =
            db::Media::find_existing_id_by_ext(&ctx.db, &media).await
        {
            if existing_id != media.id {
                if let Err(e) = db::Media::cascade_update_parent_refs(
                    &ctx.db,
                    media.id,
                    existing_id,
                )
                .await
                {
                    warn!(old = %media.id, new = %existing_id, error = %e,
                        "cascade_update_parent_refs failed after post-upsert id correction");
                }
                media.id = existing_id;
                root_was_remapped = true;
            }
        }
        let actual_root_id = media.id;

        if !pending_images.is_empty() {
            media.images = pending_images;
            if let Err(e) = db::Media::upsert(&ctx.db, &[media.clone()]).await {
                warn!(id = %actual_root_id, error = %e, "failed to attach images to root media");
            }
        }

        // Build in-memory grandparent stub so children's refresh_meta calls can read
        // the series TMDB/IMDB ID and genres without hitting the DB.
        let gp_stub = {
            let mut gp = db::Media::default();
            gp.id = actual_root_id;
            gp.external_ids = media
                .external_ids
                .clone();
            if let Some(rels) = media
                .relations
                .as_ref()
            {
                let genre_rels: Vec<(db::MediaRelation, db::Media)> = rels
                    .iter()
                    .filter(|(_, m)| m.kind == db::MediaKind::Genre)
                    .cloned()
                    .collect();
                if !genre_rels.is_empty() {
                    gp.relations = Some(genre_rels);
                }
            }
            gp
        };
        // Shared as one Arc, not deep-cloned per child: every level-1 and
        // level-2 child below gets its own `.grandparent`, and cloning a
        // `Media` (including any embedded genre relations) into each of
        // potentially thousands of children is exactly what made large-tree
        // refreshes memory-heavy.
        let gp_stub = Arc::new(gp_stub);

        db::UserMediaState::remap_orphaned_for(&ctx.db, &[media.clone()]).await;
        save_pending_relations(&ctx, &[media.clone()]).await;
        save_pending_tags(&ctx, &[media.clone()]).await;

        let is_continuing = series_is_active(&media.status);

        // A series stored partially: see `catalog_series_episodes`. What is
        // stored here is decided by the mode and the kind of walk; the rest
        // comes when the series is opened.
        let mut scope = None;
        if media.kind == db::MediaKind::Series
            && config.catalog_series_episodes != api::CatalogSeriesEpisodes::All
        {
            match walk {
                SeriesWalk::Full => {}
                SeriesWalk::NewCatalogItem => {
                    if db::Media::children_partial(&ctx.db, actual_root_id).await {
                        if config.catalog_series_episodes
                            == api::CatalogSeriesEpisodes::None
                        {
                            self.notify_series_done(&media);
                            return actual_root_id;
                        }
                        scope = Some(SeasonScope::First);
                    }
                }
                SeriesWalk::Scheduled => {
                    if db::Media::children_partial(&ctx.db, actual_root_id).await
                        && !db::Media::has_user_state(&ctx.db, actual_root_id).await
                    {
                        self.notify_series_done(&media);
                        return actual_root_id;
                    }
                }
                SeriesWalk::Seasons(s) => scope = Some(s),
            }
        }

        // Level 1: direct children (Seasons, Albums, etc.) — see
        // `get_direct_children`'s own span for fetch timing.
        let raw_level1 = self
            .get_direct_children(&media, &ctx, &config)
            .await;
        if raw_level1.is_empty() {
            self.notify_series_done(&media);
            return actual_root_id;
        }
        // The season number a partial walk stores episodes for.
        let only_season: Option<i64> = match scope {
            Some(SeasonScope::Only(n)) => Some(n),
            Some(SeasonScope::First) => {
                let numbers = raw_level1
                    .iter()
                    .filter(|c| c.kind == db::MediaKind::Season)
                    .filter_map(|c| c.idx);
                numbers
                    .clone()
                    .filter(|&n| n > 0)
                    .min()
                    .or_else(|| numbers.min())
            }
            _ => None,
        };
        // A season this partial walk does not store episodes for is kept as a
        // row only.
        let skip_season = |child: &db::Media| {
            child.kind == db::MediaKind::Season
                && matches!(scope, Some(SeasonScope::First | SeasonScope::Only(_)))
                && child.idx != only_season
        };

        // Always load existing level-1 UUIDs by (kind, idx) position. This lets us adopt
        // the stored UUID for any child whose UUID scheme changed (e.g. old series_imdb-
        // anchored → new parent_id-anchored). Also handles root-remap cases.
        let existing_l1 = self
            .child_uuid_map(&ctx.db, actual_root_id)
            .await;

        // Load ALL grandchild UUIDs (and refreshed_at) in one query keyed by
        // (parent_id, kind, idx). Avoids one query per season (O(n_seasons) → O(1)
        // queries). refreshed_at must travel with the id — see child_uuid_map's
        // doc comment for why leaving it behind defeats child_refresh_force.
        let existing_l2: std::collections::HashMap<
            (Uuid, String, i64),
            (
                Uuid,
                Option<chrono::NaiveDateTime>,
                Option<chrono::NaiveDateTime>,
                Option<chrono::NaiveDateTime>,
            ),
        > = sqlx::query_as::<
            _,
            (
                Uuid,
                String,
                Option<i64>,
                Uuid,
                Option<chrono::NaiveDateTime>,
                Option<chrono::NaiveDateTime>,
                Option<chrono::NaiveDateTime>,
            ),
        >(
            "SELECT parent_id, CAST(kind AS TEXT), idx, id, refreshed_at, digital_released_at, released_at
             FROM media WHERE grandparent_id = ? AND idx IS NOT NULL",
        )
        .bind(actual_root_id)
        .fetch_all(&ctx.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(pid, k, idx, id, refreshed_at, digital, released)| {
            idx.map(|i| ((pid, k, i), (id, refreshed_at, digital, released)))
        })
        .collect();

        // Their ids from before the writes below: a renumbered episode's row can
        // be taken over by another episode, which leaves nothing to match it by.
        let stored_episodes = db::Media::stored_episode_ids(&ctx.db, actual_root_id)
            .await
            .inspect_err(|e| warn!(id = %actual_root_id, error = %e, "failed to load stored episodes"))
            .unwrap_or_default();

        // Seasons/albums fan out concurrently — each one's own `refresh_meta`
        // still throttles through `semaphore` (shared for the whole batch),
        // so this can't multiply past the configured budget the way an
        // independent per-level concurrency cap would.
        let level1: Vec<db::Media> = async {
        futures::stream::iter(raw_level1)
            .map(|mut child| {
                let svc = self.clone();
                let ctx = ctx.clone();
                let config = Arc::clone(&config);
                let semaphore = Arc::clone(&semaphore);
                let gp_stub = gp_stub.clone();
                let existing_l1 = &existing_l1;
                let skip_season = &skip_season;
                async move {
                    child.parent_id = Some(actual_root_id);
                    child.grandparent = Some(gp_stub);

                    // Adopt the existing DB UUID (and refreshed_at) for this (kind, idx)
                    // position if found. The new child UUID may differ from what's stored
                    // (due to UUID scheme changes or root remapping) — adopting the stored
                    // UUID avoids duplicate rows and keeps grandchild parent_id references
                    // intact. `refreshed_at` must also be adopted: this `child` was just
                    // freshly parsed from the addon's raw response, which has no concept
                    // of it, so leaving it unset makes `child_refresh_force` below treat
                    // an already-refreshed child as brand new every single pass.
                    if let Some(idx) = child.idx {
                        let key = (
                            child
                                .kind
                                .to_string(),
                            idx,
                        );
                        if let Some(&(existing_id, existing_refreshed_at)) =
                            existing_l1.get(&key)
                        {
                            child.refreshed_at = existing_refreshed_at;
                            if existing_id != child.id {
                                // When the root was remapped, cascade any references to the new
                                // child UUID (which was never in the DB) before adopting.
                                if root_was_remapped {
                                    if let Err(e) = db::Media::cascade_update_parent_refs(
                                        &ctx.db,
                                        child.id,
                                        existing_id,
                                    )
                                    .await
                                    {
                                        warn!(old = %child.id, new = %existing_id, error = %e,
                                            "cascade for child failed");
                                    }
                                }
                                child.id = existing_id;
                            }
                        }
                    }

                    let in_active_window = is_continuing
                        && matches!(child.kind, db::MediaKind::Episode)
                        && episode_in_active_window(&child);
                    if let Some(effective_force) =
                        child_refresh_force(force_refresh, in_active_window, &child)
                            .filter(|_| !skip_season(&child))
                    {
                        let _permit = semaphore
                            .acquire()
                            .instrument(tracing::debug_span!(target: "remux_server::metadata_refresh", "permit_wait"))
                            .await
                            .expect("semaphore is never closed");
                        if let Err(e) = svc
                            .refresh_meta(&mut child, &ctx, effective_force, &config)
                            .await
                        {
                            warn!(id = %child.id, error = %e, "failed to refresh child meta");
                        }
                    }
                    child
                }
            })
            .buffer_unordered(concurrency)
            .collect()
            .await
        }
        .instrument(tracing::debug_span!(target: "remux_server::metadata_refresh", "children_refresh"))
        .await;

        // A season that is already stored and not part of this walk stays as
        // it is.
        let level1: Vec<db::Media> = level1
            .into_iter()
            .filter(|c| {
                !(skip_season(c)
                    && c.idx
                        .is_some_and(|i| {
                            existing_l1.contains_key(&(
                                c.kind
                                    .to_string(),
                                i,
                            ))
                        }))
            })
            .collect();
        let mut level1_ok: Vec<&db::Media> = Vec::with_capacity(level1.len());
        async {
            for chunk in level1.chunks(db::CHUNK_SIZE) {
                if let Err(e) = db::Media::upsert(&ctx.db, chunk).await {
                    error!(error = %e, "failed to upsert children");
                } else {
                    db::UserMediaState::remap_orphaned_for(&ctx.db, chunk).await;
                    save_pending_relations(&ctx, chunk).await;
                    save_pending_tags(&ctx, chunk).await;
                    level1_ok.extend(chunk);
                }
            }
        }
        .instrument(tracing::debug_span!(
            target: "remux_server::metadata_refresh",
            "children_upsert",
            children = level1.len()
        ))
        .await;

        // Level 2: grandchildren (Episodes, Tracks, etc.) — one fetch+upsert
        // per level-1 child. Only process children whose level-1 upsert
        // succeeded to avoid orphaned rows. Different seasons' episode
        // batches fan out concurrently for the same reason level 1 does;
        // `semaphore` still bounds the real cost regardless.
        //
        // Each season's fetch/refresh/write are already their own spans
        // (`get_direct_children`, `refresh_meta`, `level2_write` below) —
        // `level2_season` just gives them a common per-season parent so a
        // trace viewer groups one season's work together.
        // A scheduled refresh leaves out closed seasons, except on the
        // series' monthly full walk. Any other refresh walks every season.
        let walk_all = scope.is_none()
            && (walk != SeriesWalk::Scheduled
                || media.kind != db::MediaKind::Series
                || db::Media::seasons_walk_due(&ctx.db, actual_root_id).await);
        let closed = if walk_all || scope.is_some() {
            std::collections::HashSet::new()
        } else {
            let mut last_aired: HashMap<Uuid, Option<chrono::NaiveDateTime>> =
                HashMap::new();
            for ((season_id, kind, _), &(_, _, _, released)) in &existing_l2 {
                if kind == "episode" {
                    let entry = last_aired
                        .entry(*season_id)
                        .or_insert(released);
                    *entry = match (*entry, released) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        _ => None,
                    };
                }
            }
            closed_seasons(&level1_ok, &last_aired, chrono::Utc::now().naive_utc())
        };
        if !closed.is_empty() {
            debug!(
                target: "remux_server::metadata_refresh",
                id = %actual_root_id,
                skipped = closed.len(),
                "closed seasons left out of the scheduled refresh"
            );
        }
        let written_episodes = std::sync::Mutex::new(Vec::<db::Media>::new());
        futures::stream::iter(
            level1_ok
                .into_iter()
                .filter(|child| !closed.contains(&child.id))
                .filter(|child| {
                    scope.is_none()
                        || scope == Some(SeasonScope::Missing)
                        || (child.kind == db::MediaKind::Season
                            && child.idx == only_season)
                }),
        )
            .for_each_concurrent(concurrency, |child| {
                let svc = self.clone();
                let ctx = ctx.clone();
                let config = Arc::clone(&config);
                let semaphore = Arc::clone(&semaphore);
                let gp_stub = gp_stub.clone();
                let existing_l2 = &existing_l2;
                let written_episodes = &written_episodes;
                async move {
                    // Created here (first poll), not synchronously in the
                    // `for_each_concurrent` closure — a season stuck waiting
                    // for a concurrency slot before this future's first poll
                    // must not have that queue time counted as if it were
                    // this span's own idle time.
                    let child_span = tracing::debug_span!(target: "remux_server::metadata_refresh", "grandchildren", child_id = %child.id);
                    async move {
                    let actual_child_id = child.id;
                    // A partial walk and another walk of the same season
                    // (the rest of the series in the background, a request
                    // for that season) store it once.
                    let _season_guard = if scope.is_some() {
                        Some(SEASON_LOCKS.lock(actual_child_id).await)
                    } else {
                        None
                    };
                    if scope.is_some()
                        && db::Media::season_has_episodes(&ctx.db, actual_child_id).await
                    {
                        return;
                    }
                    let raw_level2 = svc
                        .get_direct_children(child, &ctx, &config)
                        .await;
                    if raw_level2.is_empty() {
                        return;
                    }

                    let episode_count = raw_level2.len();
                    let mut level2: Vec<db::Media> = Vec::with_capacity(episode_count);
                    async {
                    for mut gc in raw_level2 {
                        gc.parent_id = Some(actual_child_id);
                        gc.grandparent_id = Some(actual_root_id);
                        gc.grandparent = Some(gp_stub.clone());

                        // Adopt existing UUID + refreshed_at from the pre-loaded grandchild
                        // map. `gc` is freshly parsed from the addon's raw response, which
                        // has no concept of refreshed_at — without adopting it here too,
                        // child_refresh_force below always treats this episode as never
                        // refreshed, refetching it on every single pass.
                        let mut stored_digital = None;
                        if let Some(idx) = gc.idx {
                            let key = (
                                actual_child_id,
                                gc.kind
                                    .to_string(),
                                idx,
                            );
                            if let Some(&(
                                existing_id,
                                existing_refreshed_at,
                                existing_digital,
                                _,
                            )) = existing_l2.get(&key)
                            {
                                gc.id = existing_id;
                                gc.refreshed_at = existing_refreshed_at;
                                stored_digital = existing_digital;
                            }
                        }

                        let in_active_window = is_continuing
                            && matches!(gc.kind, db::MediaKind::Episode)
                            && episode_in_active_window_with(&gc, stored_digital);
                        if let Some(effective_force) =
                            child_refresh_force(force_refresh, in_active_window, &gc)
                        {
                            let _permit = semaphore
                                .acquire()
                                .instrument(tracing::debug_span!(target: "remux_server::metadata_refresh", "permit_wait"))
                                .await
                                .expect("semaphore is never closed");
                            if let Err(e) = svc
                                .refresh_meta(&mut gc, &ctx, effective_force, &config)
                                .await
                            {
                                warn!(id = %gc.id, error = %e, "failed to refresh grandchild meta");
                            }
                        }
                        level2.push(gc);
                    }
                    }
                    .instrument(tracing::debug_span!(target: "remux_server::metadata_refresh", "grandchildren_refresh", grandchildren = episode_count))
                    .await;

                    async {
                        for chunk in level2.chunks(db::CHUNK_SIZE) {
                            if let Err(e) = db::Media::upsert(&ctx.db, chunk).await {
                                error!(error = %e, "failed to upsert grandchildren");
                            } else {
                                written_episodes
                                    .lock()
                                    .expect("written episodes lock")
                                    .extend(
                                        chunk
                                            .iter()
                                            .filter(|gc| gc.kind == db::MediaKind::Episode)
                                            .map(|gc| db::Media {
                                                id: gc.id,
                                                kind: db::MediaKind::Episode,
                                                idx: gc.idx,
                                                parent_idx: gc.parent_idx,
                                                external_ids: gc.external_ids.clone(),
                                                ..Default::default()
                                            }),
                                    );
                                db::UserMediaState::remap_orphaned_for(&ctx.db, chunk).await;
                                save_pending_relations(&ctx, chunk).await;
                                save_pending_tags(&ctx, chunk).await;
                            }
                        }
                    }
                    .instrument(tracing::debug_span!(target: "remux_server::metadata_refresh", "grandchildren_upsert", grandchildren = level2.len()))
                    .await;
                    }
                    .instrument(child_span)
                    .await
                }
            })
            .await;

        let written_episodes = written_episodes
            .into_inner()
            .expect("written episodes lock");
        match db::Media::move_renumbered_episodes(
            &ctx.db,
            &media.external_ids,
            &stored_episodes,
            &written_episodes,
        )
        .await
        {
            Ok(0) => {}
            Ok(moved) => {
                info!(id = %actual_root_id, moved, "moved renumbered episodes")
            }
            Err(e) => {
                warn!(id = %actual_root_id, error = %e, "failed to move renumbered episodes")
            }
        }

        if (walk_all || scope == Some(SeasonScope::Missing))
            && media.kind == db::MediaKind::Series
        {
            if let Err(e) =
                db::Media::mark_seasons_walked(&ctx.db, actual_root_id).await
            {
                warn!(id = %actual_root_id, error = %e, "failed to record the full season walk");
            }
        }

        self.notify_series_done(&media);
        actual_root_id
    }

    fn notify_series_done(&self, media: &db::Media) {
        if let Some(meta_id) = media
            .external_ids
            .stremio_lookup_id()
        {
            for r in self
                .inner
                .load()
                .iter()
            {
                if let Some(ref meta_addon) = r.meta {
                    meta_addon.on_series_done(&meta_id);
                }
            }
        }
    }

    /// Search results in the server language, with their titles in
    /// `language` when the addons have them, by result id.
    pub async fn search(
        &self,
        kind: &db::MediaKind,
        query: &str,
        limit: usize,
        ctx: &AppContext,
        user_id: Option<Uuid>,
        language: Option<&remux_sdks::remux::MetadataLanguage>,
    ) -> Result<(Vec<db::Media>, HashMap<Uuid, String>)> {
        let addons = self
            .search_addons(kind, ctx, user_id)
            .await;
        let (mut merged, mut translated) =
            Self::search_merged(&addons, kind, query, limit, ctx, language).await;
        // Few results for "The Materialists"? Providers match every word, so
        // ask again without the leading article ("Materialists"). Only then:
        // a query that already found enough costs no extra calls.
        if merged.len() < SEARCH_FEW_RESULTS.min(limit)
            && let Some(stripped) = db::title_search::strip_leading_article(query)
        {
            let (more, titles) =
                Self::search_merged(&addons, kind, stripped, limit, ctx, language)
                    .await;
            for media in more {
                if !merged
                    .iter()
                    .any(|m| m.id == media.id)
                {
                    merged.push(media);
                }
            }
            for (id, title) in titles {
                translated
                    .entry(id)
                    .or_insert(title);
            }
        }
        merged.truncate(limit);
        stash_remote_stubs(ctx, &merged);
        translated.retain(|id, _| {
            merged
                .iter()
                .any(|m| m.id == *id)
        });
        Ok((merged, translated))
    }

    /// One query's results from every search addon in `addons`, merged and
    /// deduped, with their titles in `language` by result id.
    async fn search_merged(
        addons: &[AddonRuntime],
        kind: &db::MediaKind,
        query: &str,
        limit: usize,
        ctx: &AppContext,
        language: Option<&remux_sdks::remux::MetadataLanguage>,
    ) -> (Vec<db::Media>, HashMap<Uuid, String>) {
        // Ask every eligible addon concurrently and merge, so an empty answer
        // (Stremio addons always answer) can't hide the others' results.
        // Every addon gets the full configured timeout, even once others have
        // answered, so which results show up doesn't depend on timing races.
        let config = db::Settings::get_config_or_default(&ctx.db).await;
        let addon_fetch_timeout = config.addon_fetch_timeout();
        let mut searches = Vec::with_capacity(addons.len());
        for r in addons {
            if let Some(search) = &r.search
                && search
                    .search_supports(kind)
                    .await
            {
                searches.push((r, search));
            }
        }
        // `join_all` keeps priority order; on a duplicate the higher-priority
        // copy's data wins below.
        let per_addon: Vec<(Vec<db::Media>, HashMap<Uuid, String>)> = futures::future::join_all(
            searches
                .iter()
                .map(|(r, search)| async move {
                    let answer = tokio::time::timeout(
                        addon_fetch_timeout,
                        search.search(kind, query, limit, ctx),
                    );
                    let titles = async {
                        match language {
                            Some(language) => {
                                search
                                    .search_titles_in(kind, query, ctx, language)
                                    .await
                            }
                            None => HashMap::new(),
                        }
                    };
                    let (answer, titles) = with_grace(answer, titles).await;
                    let results = match answer {
                        Ok(Ok(results)) => results.unwrap_or_default(),
                        Ok(Err(e)) => {
                            warn!(addon = %r.row.name, error = %e, "search addon error");
                            vec![]
                        }
                        Err(_) => {
                            warn!(addon = %r.row.name, "search addon timed out");
                            vec![]
                        }
                    };
                    (results, titles)
                }),
        )
        .await;
        let mut translated: HashMap<Uuid, String> = HashMap::new();
        let per_addon: Vec<Vec<db::Media>> = per_addon
            .into_iter()
            .map(|(results, titles)| {
                for (id, title) in titles {
                    translated
                        .entry(id)
                        .or_insert(title);
                }
                results
            })
            .collect();
        // Deduped here; the caller truncates, so duplicates don't eat into
        // the limit.
        (merge_remote_results(ctx, per_addon).await, translated)
    }

    /// The search-capable addons for `kind` that `user_id` may use, in
    /// priority order.
    async fn search_addons(
        &self,
        kind: &db::MediaKind,
        ctx: &AppContext,
        user_id: Option<Uuid>,
    ) -> Vec<AddonRuntime> {
        let override_ids = match user_id {
            Some(uid) => addon::user_addon_override(&ctx.db, uid)
                .await
                .unwrap_or(None),
            None => None,
        };
        self.inner
            .load()
            .iter()
            .filter(|r| {
                r.supports_type(kind)
                    && r.row
                        .resources
                        .contains(&ResourceType::Search)
                    && r.search
                        .is_some()
                    && user_scoped(r, override_ids.as_deref())
            })
            .cloned()
            .collect()
    }

    /// The titles `person` is credited on that aren't stored yet, as remote
    /// stubs. The caller stashes the ones it lists (`stash_remote_stubs`), so
    /// opening one imports it, the same as a remote search result.
    /// Also returns their titles in `language` where they differ. Asks the
    /// person addons the user may search with; nothing is fetched for anyone
    /// who isn't opening a person page.
    /// A stored title the page doesn't list from the library comes back as
    /// its library row ([`Self::unlisted_person_credits`]).
    pub async fn person_credits(
        &self,
        person: &db::Media,
        ctx: &AppContext,
        user_id: Option<Uuid>,
        language: Option<&remux_sdks::remux::MetadataLanguage>,
    ) -> (Vec<db::Media>, HashMap<Uuid, String>) {
        let addons = self
            .search_addons(&db::MediaKind::Person, ctx, user_id)
            .await;
        if addons.is_empty() {
            return Default::default();
        }
        let timeout = db::Settings::get_config_or_default(&ctx.db)
            .await
            .addon_fetch_timeout();
        let per_addon = futures::future::join_all(
            addons
                .iter()
                .filter_map(|r| {
                    r.search
                        .as_ref()
                        .map(|s| (r, s))
                })
                .map(|(r, search)| async move {
                    match tokio::time::timeout(
                        timeout,
                        search.person_credits(person, ctx, language),
                    )
                    .await
                    {
                        Ok(Ok(credits)) => credits,
                        Ok(Err(e)) => {
                            warn!(addon = %r.row.name, error = %e, "person credits error");
                            Default::default()
                        }
                        Err(_) => {
                            warn!(addon = %r.row.name, "person credits timed out");
                            Default::default()
                        }
                    }
                }),
        )
        .await;
        let mut translated: HashMap<Uuid, String> = HashMap::new();
        let per_addon: Vec<Vec<db::Media>> = per_addon
            .into_iter()
            .map(|(credits, titles)| {
                for (id, title) in titles {
                    translated
                        .entry(id)
                        .or_insert(title);
                }
                credits
            })
            .collect();
        let credits = merge_remote_results(ctx, per_addon).await;
        let (credits, stored) =
            Self::unlisted_person_credits(person, credits, ctx, user_id).await;
        translated.retain(|id, _| {
            !stored.contains(id)
                && credits
                    .iter()
                    .any(|m| m.id == *id)
        });
        (credits, translated)
    }

    /// Leaves out the credits the library part of the person's page already
    /// lists: stored titles linked to the person. A stored title they aren't
    /// linked to (a guest role is linked to the episode, not the show) is
    /// listed nowhere else, so it stays, as the library row (with `user_id`'s
    /// state) in place of its stub. Also returns the stored ids it kept.
    async fn unlisted_person_credits(
        person: &db::Media,
        mut credits: Vec<db::Media>,
        ctx: &AppContext,
        user_id: Option<Uuid>,
    ) -> (Vec<db::Media>, std::collections::HashSet<Uuid>) {
        let ids: Vec<Uuid> = credits
            .iter()
            .map(|m| m.id)
            .collect();
        let linked = db::Media::related_to(&ctx.db, person.id, &ids)
            .await
            .unwrap_or_default();
        credits.retain(|m| !linked.contains(&m.id));
        let unlinked: Vec<Uuid> = credits
            .iter()
            .map(|m| m.id)
            .collect();
        let mut stored: HashMap<Uuid, db::Media> = HashMap::new();
        for chunk in unlinked.chunks(db::SQLITE_VAR_LIMIT) {
            let rows = db::Media::get_by_filter(
                &ctx.db,
                &db::MediaFilter {
                    id: Some(chunk.to_vec()),
                    user_id,
                    include_user_state: user_id.is_some(),
                    ..Default::default()
                },
            )
            .await
            .map(|r| r.records)
            .unwrap_or_default();
            stored.extend(
                rows.into_iter()
                    .map(|m| (m.id, m)),
            );
        }
        let kept = stored
            .keys()
            .copied()
            .collect();
        for m in &mut credits {
            if let Some(row) = stored.remove(&m.id) {
                *m = row;
            }
        }
        (credits, kept)
    }

    #[tracing::instrument(skip_all, fields(title = %media.title, kind = %media.kind))]
    pub async fn fetch_images(
        &self,
        media: &db::Media,
        ctx: &AppContext,
        options: ImageFetchOptions,
    ) -> Result<Vec<crate::api::RemoteImageInfo>> {
        let addons = self
            .addons_for::<dyn MetaAddon>(media, &ctx.db, None)
            .await;

        let mut out = Vec::new();
        for r in addons {
            match r
                .meta
                .as_ref()
                .unwrap()
                .images_fetch(media, ctx, options.clone())
                .await
            {
                Ok(images) => out.extend(images),
                Err(e) => {
                    warn!(addon = %r.row.name, error = %e, "images_fetch failed")
                }
            }
        }
        Ok(out)
    }

    /// Subtitle addon calls are slow network round-trips with no coalescing
    /// of their own (unlike `refresh_streams`' TTL + `STREAM_LOCKS`), so an
    /// Items detail fetch racing a PlaybackInfo call for the same item used
    /// to each pay the full addon fetch independently and concurrently.
    /// Cache the result briefly and serialize concurrent callers the same way.
    /// `query` asks addons for subtitles made for one release; the default
    /// query asks for the title's generic list. Each distinct query is cached
    /// on its own.
    #[tracing::instrument(skip_all, fields(title = %media.title, kind = %media.kind))]
    pub async fn fetch_subtitles(
        &self,
        media: &mut db::Media,
        query: &SubtitleQuery,
        ctx: &AppContext,
        background: bool,
        user_id: Option<Uuid>,
    ) -> Vec<SubtitleInfo> {
        self.fetch_named_subtitles(media, query, ctx, background, user_id)
            .await
            .into_iter()
            .map(|(_, sub)| sub)
            .collect()
    }

    /// [`Self::fetch_subtitles`], each with the name of the addon it is from.
    pub async fn fetch_named_subtitles(
        &self,
        media: &mut db::Media,
        query: &SubtitleQuery,
        ctx: &AppContext,
        background: bool,
        user_id: Option<Uuid>,
    ) -> Vec<(String, SubtitleInfo)> {
        const SUBTITLES_TTL: Duration = Duration::from_secs(5 * 60);
        const SUBTITLE_ADDON_TIMEOUT: Duration = Duration::from_secs(5);
        static SUBTITLE_LOCKS: KeyedLock<String> = KeyedLock::new();

        if media.kind == db::MediaKind::Episode {
            media
                .grandparent(&ctx.db)
                .await
                .ok();
        }

        let cache_key = format!(
            "addon-subtitles:{}:{}{}",
            media.id,
            user_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "anon".to_string()),
            query.cache_suffix()
        );
        if let Some(cached) = ctx
            .store
            .get::<Vec<(String, SubtitleInfo)>>(&cache_key)
        {
            return (*cached).clone();
        }

        let _guard = SUBTITLE_LOCKS
            .lock(cache_key.clone())
            .await;
        // Re-check after acquiring the lock — another task may have just
        // populated the cache while this one was waiting.
        if let Some(cached) = ctx
            .store
            .get::<Vec<(String, SubtitleInfo)>>(&cache_key)
        {
            return (*cached).clone();
        }

        let addons = self
            .addons_for::<dyn SubtitleAddon>(media, &ctx.db, user_id)
            .await;

        debug!(count = addons.len(), "subtitle addons matched");
        let instant = Instant::now();
        // Addons are queried concurrently so the slowest one sets the wait
        // instead of the sum, and each is capped so one hung addon can't
        // stall playback. Results keep addon order.
        let media_ref: &db::Media = media;
        let fetched = futures::future::join_all(
            addons
                .iter()
                .map(|r| async move {
                    debug!(addon = %r.row.name, "fetching subtitles from addon");
                    let result = tokio::time::timeout(
                        SUBTITLE_ADDON_TIMEOUT,
                        r.subtitle
                            .as_ref()
                            .unwrap()
                            .subtitle_fetch(media_ref, query, &ctx.db),
                    )
                    .await;
                    (r, result)
                }),
        )
        .await;
        let mut subs = vec![];
        for (r, result) in fetched {
            match result {
                Ok(Ok(s)) => {
                    debug!(addon = %r.row.name, count = s.len(), "subtitle addon returned results");
                    subs.extend(
                        s.into_iter()
                            .map(|sub| {
                                (
                                    r.row
                                        .name
                                        .clone(),
                                    sub,
                                )
                            }),
                    );
                }
                Ok(Err(e)) => {
                    warn!(addon = %r.row.name, error = %e, "subtitle addon failed")
                }
                Err(_) => {
                    warn!(addon = %r.row.name, timeout = ?SUBTITLE_ADDON_TIMEOUT, "subtitle addon timed out")
                }
            }
        }
        if background {
            debug!(subs = subs.len(), addons = addons.len(), elapsed = ?instant.elapsed(), "subtitles fetched");
        } else {
            info!(subs = subs.len(), addons = addons.len(), elapsed = ?instant.elapsed(), "subtitles fetched");
        }
        // An addon skipped while its manifest is unreachable would be missing
        // from this result until the cache expires, even once it recovers.
        let mut skipped_unreachable = false;
        for r in self
            .inner
            .load()
            .iter()
            .filter(|r| {
                r.caps
                    .manifest_unreachable
                    && r.row
                        .resources
                        .contains(&ResourceType::Subtitles)
            })
        {
            if r.live_id_prefixes(&ResourceType::Subtitles)
                .await
                .is_err()
            {
                skipped_unreachable = true;
                break;
            }
        }
        if !skipped_unreachable {
            ctx.store
                .save(cache_key, subs.clone(), SUBTITLES_TTL);
        }
        subs
    }

    /// The subtitle files next to the library's videos of `media`: only the
    /// local addons, read fresh from the database, so cheap enough for an
    /// item listing and the same in every response that numbers them.
    pub async fn fetch_local_subtitles(
        &self,
        media: &mut db::Media,
        ctx: &AppContext,
        user_id: Option<Uuid>,
    ) -> Vec<SubtitleInfo> {
        if media.kind == db::MediaKind::Episode {
            media
                .grandparent(&ctx.db)
                .await
                .ok();
        }
        let addons = self
            .addons_for::<dyn SubtitleAddon>(media, &ctx.db, user_id)
            .await;
        let mut subs = vec![];
        for r in &addons {
            let Some(addon) = r
                .subtitle
                .as_ref()
                .filter(|a| a.is_local())
            else {
                continue;
            };
            match addon
                .subtitle_fetch(media, &SubtitleQuery::default(), &ctx.db)
                .await
            {
                Ok(s) => subs.extend(s),
                Err(e) => {
                    warn!(addon = %r.row.name, error = %e, "local subtitles failed")
                }
            }
        }
        subs
    }

    pub async fn get_streams(
        &self,
        media: &db::Media,
        ctx: &AppContext,
        user_id: Option<Uuid>,
    ) -> Result<Vec<db::Media>> {
        let addons = self
            .addons_for::<dyn StreamAddon>(media, &ctx.db, user_id)
            .await;
        Ok(Self::fetch_streams(addons, media, ctx)
            .await
            .into_iter()
            .flat_map(|(_, streams)| streams.unwrap_or_default())
            .collect())
    }

    /// Fetches `media`'s streams from each of `addons`, kept per addon in the
    /// given order, with the error of an addon that failed.
    async fn fetch_streams(
        addons: Vec<AddonRuntime>,
        media: &db::Media,
        ctx: &AppContext,
    ) -> Vec<(Uuid, Result<Vec<db::Media>>)> {
        debug!(
            media_id = %media.id,
            media_kind = ?media.kind,
            addon_count = addons.len(),
            "resolving streams"
        );

        let tasks: Vec<_> = addons
            .into_iter()
            .map(|r| async move {
                let addon_id = r
                    .row
                    .id;
                let streams = tokio::time::timeout(
                    STREAM_FETCH_TIMEOUT,
                    Self::fetch_addon_streams(&r, media, ctx),
                )
                .await
                .unwrap_or_else(|_| {
                    warn!(
                        addon = %r.row.name,
                        timeout = ?STREAM_FETCH_TIMEOUT,
                        "stream addon timed out"
                    );
                    Err(anyhow!("no answer within {STREAM_FETCH_TIMEOUT:?}"))
                })
                .map(|streams| {
                    streams
                        .into_iter()
                        .map(db::Media::from)
                        .collect()
                });
                (addon_id, streams)
            })
            .collect();
        futures::future::join_all(tasks).await
    }

    async fn fetch_addon_streams(
        r: &AddonRuntime,
        media: &db::Media,
        ctx: &AppContext,
    ) -> Result<Vec<crate::stream::StreamInfo>> {
        let name = &r
            .row
            .name;
        let t = std::time::Instant::now();
        let id_prefixes = match r
            .live_id_prefixes(&ResourceType::Stream)
            .await
        {
            Ok(p) => p.map(|p| p.into_owned()),
            Err(e) => {
                warn!(addon = %name, error = %e, "stream addon manifest unavailable");
                return Err(e);
            }
        };
        match r
            .stream
            .as_ref()
            .unwrap()
            .get_streams(media, ctx, id_prefixes.as_deref())
            .instrument(tracing::info_span!("stream_addon", addon = %name))
            .await
        {
            Ok(mut streams) => {
                let elapsed = t.elapsed();
                if streams.is_empty() {
                    debug!(addon = %name, ?elapsed, "addon: no streams");
                } else {
                    let sf = &r
                        .row
                        .service_filter;
                    if !sf.is_empty() {
                        streams.retain(|s| {
                            let service_match = s
                                .service_id
                                .as_deref()
                                .map(|id| {
                                    sf.iter()
                                        .any(|f| f.eq_ignore_ascii_case(id))
                                })
                                .unwrap_or(false);
                            let addon_match = s
                                .stream_addon
                                .as_deref()
                                .map(|a| {
                                    sf.iter()
                                        .any(|f| f.eq_ignore_ascii_case(a))
                                })
                                .unwrap_or(false);
                            service_match || addon_match
                        });
                    }
                    debug!(addon = %name, count = streams.len(), ?elapsed, "addon: streams found");
                    let addon_id = r
                        .row
                        .id;
                    for s in &mut streams {
                        s.source = Some(name.clone());
                        s.addon_id = Some(addon_id);
                    }
                }
                Ok(streams)
            }
            Err(e) => {
                warn!(addon = %name, error = %e, elapsed = ?t.elapsed(), "stream addon failed");
                Err(e)
            }
        }
    }

    pub(crate) fn stream_dedup_key(s: &db::Media) -> Option<String> {
        let si = s
            .stream_info
            .as_ref()?;
        match &si.descriptor {
            crate::stream::StreamDescriptor::Torrent {
                info_hash,
                file_hint,
                file_idx,
                ..
            } => {
                let file_key = file_hint
                    .as_deref()
                    .or(si
                        .filename
                        .as_deref())
                    .filter(|name| !name.is_empty())
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_else(|| {
                        file_idx
                            .map(|index| format!("#{index}"))
                            .unwrap_or_default()
                    });
                Some(format!("torrent:{}:{file_key}", info_hash.to_lowercase()))
            }
            crate::stream::StreamDescriptor::Http { url, .. } => {
                let filename = si
                    .filename
                    .as_deref()
                    .unwrap_or("");
                let size = si
                    .size
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                let binge_group = si
                    .binge_group
                    .as_deref()
                    .unwrap_or("");
                let service_id = si
                    .service_id
                    .as_deref()
                    .unwrap_or("");
                let addon_id = si
                    .addon_id
                    .map(|id| id.to_string())
                    .unwrap_or_default();

                // The addon id alone doesn't tell two streams apart: every
                // addon stream carries it. With nothing else to go on (an
                // IPTV provider's copies of a title, say) fall back to the
                // URL path, or every copy gets the same key and only the
                // first is kept.
                if filename.is_empty()
                    && size.is_empty()
                    && binge_group.is_empty()
                    && service_id.is_empty()
                {
                    let stable = url
                        .split('?')
                        .next()
                        .unwrap_or(url.as_str());
                    return Some(format!("http:{stable}"));
                }

                Some(format!(
                    "http:{}:{}:{}:{}:{}",
                    filename, size, binge_group, service_id, addon_id
                ))
            }
            crate::stream::StreamDescriptor::Local(path) => {
                Some(format!("local:{}", path.display()))
            }
            crate::stream::StreamDescriptor::Rtsp { url } => {
                Some(format!("rtsp:{url}"))
            }
            crate::stream::StreamDescriptor::Opendal { addon_id, path } => {
                Some(format!("opendal:{addon_id}:{path}"))
            }
        }
    }

    fn deduplicate_streams(streams: Vec<db::Media>) -> Vec<db::Media> {
        let mut seen = std::collections::HashSet::new();
        streams
            .into_iter()
            .filter(|stream| match Self::stream_dedup_key(stream) {
                Some(key) => seen.insert(key),
                None => true,
            })
            .collect()
    }
}

fn strip_video_ext(name: &str) -> &str {
    if let Some((stem, ext)) = name.rsplit_once('.') {
        if remux_sdks::remux::VideoContainer::parse_known(ext).is_some() {
            return stem;
        }
    }
    name
}

fn match_probe_version<'a>(
    versions: &'a [remuxdb::MediaInfo],
    stream: &db::Media,
) -> Option<&'a remuxdb::MediaInfo> {
    let si = stream
        .stream_info
        .as_ref()?;

    // Torrent: match by info_hash + file_idx. Covers both raw Torrent descriptors and
    // debrid Http streams where the hash comes from AIOStreams streamData.
    if let Some((hash, hash_file_idx)) = si.torrent_identity() {
        // RemuxDB can tie a hash to a probe of another file (a client that
        // failed over to another release reported it under this hash). Its
        // tracks then map to the wrong input streams, so a version whose size
        // the listing cannot explain is never this release.
        let versions: Vec<&remuxdb::MediaInfo> = versions
            .iter()
            .filter(|v| !crate::stream::sizes_disagree(si.size, v.size))
            .collect();
        if let Some(v) = versions
            .iter()
            .copied()
            .find(|v| {
                v.sources
                    .iter()
                    .any(|s| {
                        s.torrent_info_hash
                            .as_deref()
                            == Some(hash)
                            && s.torrent_file_idx == hash_file_idx
                    })
            })
        {
            return Some(v);
        }
        // The file index is not always known on both sides, so fall back to size
        // or filename, but only among versions of the same release (same hash).
        // Sizes from scrapers are often rounded; another release never matches.
        let same_release: Vec<&remuxdb::MediaInfo> = versions
            .iter()
            .copied()
            .filter(|v| {
                v.sources
                    .iter()
                    .any(|s| {
                        s.torrent_info_hash
                            .as_deref()
                            == Some(hash)
                    })
            })
            .collect();
        return match_probe_version_by_size_or_name(&same_release, si);
    }

    // Usenet: match by indexer_guid (+ indexer name when available) against version sources
    if let Some(ref guid) = si.usenet_guid {
        if let Some(v) = versions
            .iter()
            .find(|v| {
                v.sources
                    .iter()
                    .any(|s| {
                        s.indexer_guid
                            .as_deref()
                            == Some(guid.as_str())
                            && (si
                                .usenet_indexer
                                .is_none()
                                || s.indexer == si.usenet_indexer)
                    })
            })
        {
            return Some(v);
        }
    }

    let all: Vec<&remuxdb::MediaInfo> = versions
        .iter()
        .collect();
    match_probe_version_by_size_or_name(&all, si)
}

fn match_probe_version_by_size_or_name<'a>(
    versions: &[&'a remuxdb::MediaInfo],
    si: &crate::stream::StreamInfo,
) -> Option<&'a remuxdb::MediaInfo> {
    // HTTP: match by exact file size
    if let Some(size) = si.size {
        if let Some(v) = versions
            .iter()
            .copied()
            .find(|v| v.size == Some(size))
        {
            return Some(v);
        }
    }

    // Fallback: match by filename (with and without video extension) against version sources
    let filename = si
        .filename
        .as_deref()?;
    let stem = strip_video_ext(filename);
    versions
        .iter()
        .copied()
        .find(|v| {
            v.sources
                .iter()
                .any(|s| {
                    s.filename
                        .as_deref()
                        .map(|sf| sf == filename || strip_video_ext(sf) == stem)
                        .unwrap_or(false)
                })
        })
}

impl AddonService {
    /// Fetches `media`'s streams from the user's stream addons whose rows for
    /// it are missing or older than the server's `stream_ttl_secs`
    /// ([`api::ServerConfiguration::stream_ttl_secs`]), and leaves the
    /// user's scope on `media` so [`db::Media::streams`] serves only those
    /// addons' rows. Freshness is kept per (item, addon) in memory
    /// (`db::Media::record_stream_fetches`), so users whose addon sets
    /// overlap share the fetches of the addons they have in common.
    #[tracing::instrument(skip_all, fields(title = %media.title, kind = %media.kind))]
    pub async fn refresh_streams(
        &self,
        media: &mut db::Media,
        ctx: &AppContext,
        user_id: Option<Uuid>,
    ) -> Result<()> {
        static STREAM_LOCKS: KeyedLock<Uuid> = KeyedLock::new();

        let scoped = self
            .scoped(&ctx.db, user_id)
            .await;
        media.stream_scope =
            Some(stream_ids_with_capacity(&scoped, media.id, ctx).await);

        // A trailer plays its own URL and a recording its own file; no addon has
        // streams for them.
        if matches!(
            media.kind,
            db::MediaKind::Trailer | db::MediaKind::Recording
        ) {
            return Ok(());
        }

        let candidates: Vec<Uuid> = stream_ids(&scoped)
            .iter()
            .copied()
            .filter(|id| {
                scoped
                    .iter()
                    .any(|r| {
                        r.row
                            .id
                            == *id
                            && r.supports_type(&media.kind)
                    })
            })
            .collect();

        let ttl_secs = db::Settings::get_config_or_default(&ctx.db)
            .await
            .stream_ttl_secs();

        // Fast path: every addon in scope fetched recently — skip the lock.
        if stale_stream_addons(media.id, &candidates, ttl_secs).is_empty() {
            return Ok(());
        }

        // Acquire per-media lock to prevent concurrent refreshes.
        let asked_at = chrono::Utc::now().naive_utc();
        let _guard = STREAM_LOCKS
            .lock(media.id)
            .await;

        // Re-check after acquiring lock — another task may have just fetched
        // some of these addons. One whose fetch failed while this request
        // waited is not asked again here: this request takes that answer, so
        // requests queued behind a slow failure don't each wait for it again.
        let failed_meanwhile = db::Media::stream_addons_failed_at(media.id);
        let stale: Vec<Uuid> = stale_stream_addons(media.id, &candidates, ttl_secs)
            .into_iter()
            .filter(|id| {
                !failed_meanwhile
                    .get(id)
                    .is_some_and(|at| *at >= asked_at)
            })
            .collect();
        if stale.is_empty() {
            return Ok(());
        }

        media
            .grandparent(&ctx.db)
            .await
            .ok();

        let instant = Instant::now();
        let probe_versions_fut = async {
            let Some(url) = ctx
                .config
                .remuxdb_url
                .clone()
            else {
                return None;
            };
            // RemuxDB stores episodes under the series id, so an episode's own
            // id would look up the wrong thing: no series id, no lookup.
            let external_id = if media.kind == db::MediaKind::Episode {
                media
                    .grandparent
                    .as_deref()
                    .and_then(|gp| {
                        gp.external_ids
                            .stremio_lookup_id()
                    })
            } else {
                media
                    .external_ids
                    .stremio_lookup_id()
            };
            let Some(external_id) = external_id else {
                return None;
            };
            let cfg = db::Settings::get_config_or_default(&ctx.db).await;
            if !cfg
                .remuxdb_enabled
                .unwrap_or(true)
            {
                return None;
            }
            let (season, episode) = if media.kind == db::MediaKind::Episode {
                // By TMDB's numbers, as the probes were submitted.
                let Some((season, episode)) = media.tmdb_numbers() else {
                    // Without both, the lookup would be series-wide.
                    return None;
                };
                (Some(season as i32), Some(episode as i32))
            } else {
                (None, None)
            };
            remuxdb::fetch_probe(
                &url,
                cfg.remuxdb_token
                    .as_deref(),
                Some(crate::common::server_id().as_str()),
                &external_id,
                season,
                episode,
            )
            .await
        };
        let addons: Vec<AddonRuntime> = self
            .addons_for::<dyn StreamAddon>(media, &ctx.db, user_id)
            .await
            .into_iter()
            .filter(|r| {
                stale.contains(
                    &r.row
                        .id,
                )
            })
            .collect();
        let addon_names: HashMap<Uuid, String> = addons
            .iter()
            .map(|r| {
                (
                    r.row
                        .id,
                    r.row
                        .name
                        .clone(),
                )
            })
            .collect();
        let (fetched, (probe_versions, remuxdb_elapsed)) =
            tokio::join!(Self::fetch_streams(addons, media, ctx), async {
                let t = Instant::now();
                let versions =
                    tokio::time::timeout(Duration::from_secs(5), probe_versions_fut)
                        .await;
                (versions, t.elapsed())
            });
        let probe_versions = match probe_versions {
            Ok(v) => v,
            Err(_) => {
                debug!(?remuxdb_elapsed, "remuxdb probe timed out");
                None
            }
        };

        let now = chrono::Utc::now().naive_utc();
        let mut sources: Vec<db::Media> = Vec::new();
        let mut empty: Vec<Uuid> = Vec::new();
        let mut failed: Vec<(Uuid, anyhow::Error)> = Vec::new();
        for (addon_id, raw) in fetched {
            let raw = raw.unwrap_or_else(|e| {
                failed.push((addon_id, e));
                Vec::new()
            });
            if raw.is_empty() {
                empty.push(addon_id);
            }
            // Dedup by descriptor content within the addon; first occurrence
            // wins. Duplicates across addons are dropped when serving, by the
            // user's addon priority.
            let deduped = Self::deduplicate_streams(raw);
            sources.extend(
                deduped
                    .into_iter()
                    .enumerate()
                    .map(|(idx, mut s)| {
                        // Stable ID derived from the addon and the content, so
                        // the same stream always maps to the same UUID across
                        // refreshes (safe upserts) and two addons returning the
                        // same stream each keep their own row.
                        let id_key = Self::stream_dedup_key(&s)
                            .unwrap_or_else(|| format!("source_{idx}"));
                        s.id = Uuid::new_v5(
                            &media.id,
                            format!("{addon_id}/{id_key}").as_bytes(),
                        );
                        s.parent_id = Some(media.id);
                        s.runtime = media.runtime;
                        s.idx = Some(idx as i64);
                        s.created_at = now;
                        s.updated_at = now;
                        s
                    }),
            );
        }
        let source_names: Vec<&str> = {
            let mut seen = std::collections::HashSet::new();
            sources
                .iter()
                .filter_map(|m| {
                    m.stream_info
                        .as_ref()?
                        .source
                        .as_deref()
                })
                .filter(|s| seen.insert(*s))
                .collect()
        };
        info!(
            streams = sources.len(),
            sources = ?source_names,
            addons = stale.len(),
            ?remuxdb_elapsed,
            elapsed = ?instant.elapsed(),
            "streams synced"
        );

        if let Some(ref versions) = probe_versions {
            for source in &mut sources {
                if source
                    .probe_data
                    .is_some()
                {
                    continue;
                }
                if let Some(version) = match_probe_version(versions, source) {
                    source.probe_data = Some(version.into());
                    debug!(id = %source.id, "remuxdb: probe data applied from version");
                }
            }
        }

        if !sources.is_empty() {
            db::Media::upsert(&ctx.db, &sources).await?;
        }
        // Stamp every addon that answered, including those that returned
        // nothing: their older rows stop being served, and they are asked
        // again once the TTL runs out (sooner for an empty answer, see
        // `stale_stream_addons`) rather than on every request. A failed fetch
        // (a timeout, a 429, a 5xx) is not stamped: its older rows stop being
        // served too (except its torrents, see `Media::streams`), but the next
        // request asks the addon again instead of reusing a failure as if it
        // were an answer.
        let failed_ids: Vec<Uuid> = failed
            .iter()
            .map(|(id, _)| *id)
            .collect();
        let answered: Vec<Uuid> = stale
            .iter()
            .copied()
            .filter(|id| !failed_ids.contains(id))
            .collect();
        db::Media::record_failed_stream_fetches(media.id, &stale, &failed_ids);
        db::Media::record_stream_fetches(media.id, &answered, now);
        db::Media::record_empty_stream_fetches(media.id, &stale, &empty);
        media.sources = None;

        // delete stale items
        sqlx::query(
            "DELETE FROM media WHERE kind = 'stream' AND parent_id = ? AND updated_at < datetime('now', '-1 days')",
        )
        .bind(media.id)
        .execute(&ctx.db)
        .await?;

        if !failed.is_empty() {
            let served = media
                .streams(&ctx.db)
                .await?;
            for (addon_id, error) in &failed {
                let kept: Vec<&db::Media> = served
                    .iter()
                    .filter(|s| {
                        s.stream_info
                            .as_ref()
                            .and_then(|si| si.addon_id)
                            == Some(*addon_id)
                    })
                    .collect();
                let Some(oldest) = kept
                    .iter()
                    .map(|s| s.updated_at)
                    .min()
                else {
                    continue;
                };
                warn!(
                    addon = addon_names
                        .get(addon_id)
                        .map(String::as_str)
                        .unwrap_or_default(),
                    media_id = %media.id,
                    title = %media.title,
                    streams = kept.len(),
                    age_secs = (now - oldest).num_seconds(),
                    error = %error,
                    "stream addon failed, serving its previous torrent streams"
                );
            }
            media.sources = None;
        }
        // Stamped last, still under the lock, so every request that queued
        // behind this fetch sees it (see `asked_at` above).
        db::Media::record_failed_stream_attempts(
            media.id,
            &failed_ids,
            chrono::Utc::now().naive_utc(),
        );
        Ok(())
    }

    pub async fn fetch_segments(
        &self,
        media: &db::Media,
        ctx: &AppContext,
        background: bool,
    ) -> MediaSegments {
        self.fetch_segments_for(media, None, ctx, background)
            .await
    }

    /// The item's segments as `release` marks them, where a client was given
    /// that release to play: a film's cuts and an episode's releases put the
    /// intro and credits at different times, so another release's chapters
    /// would put Skip Credits in the middle of the film. Without a release,
    /// every addon's answer for the item.
    pub async fn fetch_segments_for(
        &self,
        media: &db::Media,
        release: Option<Uuid>,
        ctx: &AppContext,
        background: bool,
    ) -> MediaSegments {
        let addons: Vec<(String, Arc<dyn SegmentAddon>)> = self
            .inner
            .load()
            .iter()
            .filter(|r| {
                r.row
                    .resources
                    .contains(&ResourceType::Segment)
            })
            .filter_map(|r| {
                r.segment
                    .as_ref()
                    .and_then(|s| {
                        let supports = s.supports(media);
                        debug!(
                            addon = %r.row.name,
                            media_kind = ?media.kind,
                            supports,
                            "segment addon filter"
                        );
                        if supports {
                            Some((
                                r.row
                                    .name
                                    .clone(),
                                s.clone(),
                            ))
                        } else {
                            None
                        }
                    })
            })
            .collect();

        let addon_count = addons.len();
        let instant = Instant::now();
        let mut merged = MediaSegments::default();
        for (name, addon) in addons {
            let fetched = match release {
                Some(release) => {
                    addon
                        .segment_fetch_for_release(media, release, ctx)
                        .await
                }
                None => {
                    addon
                        .segment_fetch(media, ctx)
                        .await
                }
            };
            match fetched {
                Ok(segs) if !segs.is_empty() => merged.merge_from(segs),
                Ok(_) => {}
                Err(e) => {
                    error!(addon = %name, item = %media.id, error = %e, "segment addon failed")
                }
            }
        }
        let found = [
            &merged.intro,
            &merged.outro,
            &merged.recap,
            &merged.preview,
            &merged.commercial,
        ]
        .iter()
        .filter(|s| s.is_some())
        .count();
        if background {
            debug!(segments = found, addons = addon_count, elapsed = ?instant.elapsed(), "segments fetched");
        } else {
            info!(segments = found, addons = addon_count, elapsed = ?instant.elapsed(), "segments fetched");
        }
        merged
    }

    pub async fn lyric_fetch(
        &self,
        req: &LyricSearchRequest,
    ) -> Result<Option<LyricDto>> {
        let addons: Vec<(String, Arc<dyn LyricAddon>)> = self
            .inner
            .load()
            .iter()
            .filter(|r| {
                r.row
                    .resources
                    .contains(&ResourceType::Lyrics)
            })
            .filter_map(|r| {
                r.lyric
                    .as_ref()
                    .map(|l| {
                        (
                            r.row
                                .name
                                .clone(),
                            l.clone(),
                        )
                    })
            })
            .collect();

        for (name, addon) in addons {
            match addon
                .lyric_fetch(req)
                .await
            {
                Ok(Some(l)) => return Ok(Some(l)),
                Ok(None) => continue,
                Err(e) => {
                    warn!(addon = %name, error = %e, "lyric addon fetch failed")
                }
            }
        }
        Ok(None)
    }

    pub async fn lyric_search(
        &self,
        req: &LyricSearchRequest,
    ) -> Result<Vec<RemoteLyricInfoDto>> {
        let addons: Vec<(String, Arc<dyn LyricAddon>)> = self
            .inner
            .load()
            .iter()
            .filter(|r| {
                r.row
                    .resources
                    .contains(&ResourceType::Lyrics)
            })
            .filter_map(|r| {
                r.lyric
                    .as_ref()
                    .map(|l| {
                        (
                            r.row
                                .name
                                .clone(),
                            l.clone(),
                        )
                    })
            })
            .collect();

        let mut out = Vec::new();
        for (name, addon) in addons {
            match addon
                .lyric_search(req)
                .await
            {
                Ok(items) => out.extend(items),
                Err(e) => {
                    warn!(addon = %name, error = %e, "lyric addon search failed")
                }
            }
        }
        Ok(out)
    }

    pub async fn lyric_get_by_composite_id(
        &self,
        composite_id: &str,
    ) -> Result<Option<LyricDto>> {
        let addons: Vec<Arc<dyn LyricAddon>> = self
            .inner
            .load()
            .iter()
            .filter_map(|r| {
                r.lyric
                    .clone()
            })
            .collect();

        for addon in addons {
            let prefix = format!("{}_", addon.provider_id());
            if let Some(inner) = composite_id.strip_prefix(&prefix) {
                return addon
                    .lyric_get_by_id(inner)
                    .await;
            }
        }
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// AddonCatalogStream
// ---------------------------------------------------------------------------

struct AddonCatalogStream {
    addon: Arc<dyn CatalogAddon>,
    local_id: String,
}

#[async_trait]
impl RemoteMediaStream for AddonCatalogStream {
    async fn stream(&self, ctx: &AppContext) -> Result<CatalogStream> {
        self.addon
            .catalog_stream_tracked(ctx, &self.local_id)
            .await?
            .ok_or_else(|| {
                anyhow!("catalog addon does not serve catalog '{}'", self.local_id)
            })
    }
}

/// Runs one addon's `meta_fetch` under `timeout`, and tries once more if that
/// first attempt timed out.
///
/// A single flaky addon (observed: AIO/aiometadata hanging up to its own 30s
/// upstream timeout) must not stall an entire item's refresh, hence the cap.
/// But a timeout is final for the item, not just the call:
/// `on_meta_fetch_timeout` blacklists the whole series for the rest of the
/// run, so every episode under it silently skips the addon. During a large
/// library refresh a burst of fetches can stall for a few seconds at once
/// while the runtime is busy (Cinemeta answers in ~0.1s when idle), and one
/// slow moment shouldn't cost a series its metadata. The second attempt gets
/// the same timeout, so a genuinely hung addon costs at most twice the cap.
/// Whether `e` is, or was caused by, an addon answering HTTP 404.
fn is_not_found(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|cause| cause.downcast_ref::<remux_sdks::ClientError>())
        .any(|err| matches!(err, remux_sdks::ClientError::Http { status: 404, .. }))
}

async fn fetch_meta_with_retry(
    addon: &dyn MetaAddon,
    addon_name: &str,
    media: &db::Media,
    ctx: &AppContext,
    config: &api::ServerConfiguration,
    timeout: Duration,
) -> Result<Option<db::Media>> {
    if let Ok(result) =
        tokio::time::timeout(timeout, addon.meta_fetch(media, ctx, config)).await
    {
        return result;
    }

    // The cooldown can have started while the first attempt was waiting.
    // Same reasoning as the check before the first attempt: a retry that
    // would only sit out the cooldown is a guaranteed timeout, so don't.
    let cooldown = addon
        .rate_limit_cooldown()
        .await;
    if cooldown >= timeout {
        debug!(
            id = %media.id,
            addon = %addon_name,
            cooldown = ?cooldown,
            "not retrying addon meta_fetch: shared rate limit cooldown exceeds timeout"
        );
    } else {
        let started = std::time::Instant::now();
        let retried =
            tokio::time::timeout(timeout, addon.meta_fetch(media, ctx, config)).await;
        info!(
            id = %media.id,
            addon = %addon_name,
            outcome = if retried.is_ok() { "answered" } else { "timed out again" },
            elapsed = ?started.elapsed(),
            "addon meta_fetch timed out, retried once"
        );
        if let Ok(result) = retried {
            return result;
        }
    }
    addon.on_meta_fetch_timeout(media);
    Err(anyhow!("addon meta_fetch timed out after {:?}", timeout))
}

pub fn make_media_id(addon_id: Uuid, local_id: &str) -> String {
    format!("addon:{addon_id}:{local_id}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_404_from_the_addon_counts_as_not_found() {
        let http = |status| remux_sdks::ClientError::Http {
            status,
            message: "http error".into(),
            endpoint: None,
            body: None,
        };
        assert!(super::is_not_found(&anyhow::anyhow!(http(404))));
        assert!(super::is_not_found(
            &anyhow::anyhow!(http(404)).context("fetching meta")
        ));
        assert!(!super::is_not_found(&anyhow::anyhow!(http(500))));
        assert!(!super::is_not_found(&anyhow::anyhow!("boom")));
    }

    use super::*;

    fn torrent_stream(hash: &str, file_hint: &str, file_idx: usize) -> db::Media {
        db::Media {
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Torrent {
                    info_hash: hash.to_string(),
                    file_hint: Some(file_hint.to_string()),
                    file_idx: Some(file_idx),
                    trackers: Vec::new(),
                },
                filename: Some(file_hint.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    // Regression test for the duplicate-row race: two independent "new"
    // stubs for the exact same content (same tmdb id, as if discovered via
    // two different addon catalogs at once) must converge on a single row
    // even when their `process_meta_item` calls genuinely race, because
    // neither's pre-upsert dedup check can see the other's not-yet-committed
    // insert. Correctness here depends on the per-kind external-id unique
    // indexes (migrations/202609080002_media_external_id_unique_indexes.sql)
    // plus the post-upsert id-correction check in `process_meta_item_inner`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_new_items_with_same_external_id_do_not_duplicate() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let ext = db::ExternalIds {
            imdb: db::NonEmptyString::try_new("tt9999999").ok(),
            tmdb: Some(999999),
            ..Default::default()
        };

        let config = Arc::new(db::Settings::get_config_or_default(&ctx.db).await);
        let semaphore = Arc::new(tokio::sync::Semaphore::new(4));

        let a = db::Media {
            id: uuid::Uuid::new_v4(),
            kind: db::MediaKind::Movie,
            title: "Race Movie".into(),
            external_ids: ext.clone(),
            ..Default::default()
        };
        let b = db::Media {
            id: uuid::Uuid::new_v4(),
            kind: db::MediaKind::Movie,
            title: "Race Movie".into(),
            external_ids: ext,
            ..Default::default()
        };

        let task_a = tokio::spawn({
            let addons = ctx
                .addons
                .clone();
            let ctx = ctx.clone();
            let config = config.clone();
            let semaphore = semaphore.clone();
            async move {
                addons
                    .process_meta_item(a, ctx, false, config, semaphore)
                    .await
            }
        });
        let task_b = tokio::spawn({
            let addons = ctx
                .addons
                .clone();
            let ctx = ctx.clone();
            let config = config.clone();
            let semaphore = semaphore.clone();
            async move {
                addons
                    .process_meta_item(b, ctx, false, config, semaphore)
                    .await
            }
        });

        let (id_a, id_b) = tokio::join!(task_a, task_b);
        let id_a = id_a.unwrap();
        let id_b = id_b.unwrap();

        assert_eq!(
            id_a, id_b,
            "both concurrent imports of the same content must converge on one row"
        );

        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM media WHERE kind = 'movie' AND json_extract(external_ids, '$.tmdb') = 999999",
        )
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert_eq!(count, 1, "exactly one row should survive the race");
    }

    #[test]
    fn torrent_dedup_preserves_distinct_files_in_a_bundle() {
        let first = torrent_stream("abc", "Bundle/Movie.One.mkv", 0);
        let duplicate = torrent_stream("ABC", "Bundle/Movie.One.mkv", 7);
        let second = torrent_stream("abc", "Bundle/Movie.Two.mkv", 1);

        assert_eq!(
            AddonService::stream_dedup_key(&first),
            AddonService::stream_dedup_key(&duplicate)
        );
        assert_ne!(
            AddonService::stream_dedup_key(&first),
            AddonService::stream_dedup_key(&second)
        );
    }

    #[test]
    fn stream_dedup_preserves_addon_load_order() {
        let first = torrent_stream("aaa", "Movie.2026.720p.WEBRip.mkv", 0);
        let duplicate = torrent_stream("AAA", "Movie.2026.720p.WEBRip.mkv", 9);
        let second = torrent_stream("bbb", "Movie.2026.2160p.BluRay.Remux.mkv", 0);
        let expected = vec![
            first
                .stream_info
                .as_ref()
                .unwrap()
                .filename
                .clone(),
            second
                .stream_info
                .as_ref()
                .unwrap()
                .filename
                .clone(),
        ];

        let deduped = AddonService::deduplicate_streams(vec![first, duplicate, second]);
        let filenames: Vec<_> = deduped
            .iter()
            .map(|stream| {
                stream
                    .stream_info
                    .as_ref()
                    .unwrap()
                    .filename
                    .clone()
            })
            .collect();

        assert_eq!(filenames, expected);
    }

    fn make_image(path: &str) -> db::MediaImage {
        db::MediaImage {
            id: uuid::Uuid::new_v4(),
            media_id: uuid::Uuid::nil(),
            image_type: db::ImageKind::Primary.to_string(),
            image_index: 0,
            path: path.into(),
            width: None,
            height: None,
            ..Default::default()
        }
    }

    // Simulates the refresh_meta accumulation: patch multiple addon results
    // into a fresh db::Media with replace=false, then apply once to `media`.
    fn accumulate(patches: Vec<db::Media>, force_refresh: bool) -> db::Media {
        let mut combined: Option<db::Media> = None;
        for patch in patches {
            let acc = combined.get_or_insert_with(db::Media::default);
            apply_meta(acc, patch, false);
        }
        let mut media = db::Media::default();
        if let Some(c) = combined {
            apply_meta(&mut media, c, force_refresh);
        }
        media
    }

    #[test]
    fn highest_priority_addon_wins_description() {
        let high = db::Media {
            description: db::NonEmptyString::try_new("from high priority").ok(),
            ..Default::default()
        };
        let low = db::Media {
            description: db::NonEmptyString::try_new("from low priority").ok(),
            ..Default::default()
        };
        // high priority addon is first (lower priority number, ORDER BY priority ASC)
        let result = accumulate(vec![high, low], true);
        assert_eq!(
            result
                .description
                .as_deref()
                .map(String::as_str),
            Some("from high priority")
        );
    }

    #[test]
    fn lower_priority_addon_fills_gaps_left_by_higher() {
        let high = db::Media {
            description: None, // high priority addon has no description
            ..Default::default()
        };
        let low = db::Media {
            description: db::NonEmptyString::try_new("fallback").ok(),
            ..Default::default()
        };
        let result = accumulate(vec![high, low], true);
        assert_eq!(
            result
                .description
                .as_deref()
                .map(String::as_str),
            Some("fallback")
        );
    }

    #[test]
    fn highest_priority_addon_wins_primary_image() {
        let mut high = db::Media::default();
        high.images
            .primary = vec![make_image("https://high.example/poster.jpg")];

        let mut low = db::Media::default();
        low.images
            .primary = vec![make_image("https://low.example/poster.jpg")];

        let result = accumulate(vec![high, low], true);
        assert_eq!(
            result
                .images
                .primary[0]
                .path,
            "https://high.example/poster.jpg"
        );
    }

    #[test]
    fn lower_priority_fills_missing_image_type() {
        let mut high = db::Media::default();
        high.images
            .primary = vec![make_image("https://high.example/poster.jpg")];
        // high priority has no backdrop

        let mut low = db::Media::default();
        low.images
            .backdrop = vec![make_image("https://low.example/backdrop.jpg")];

        let result = accumulate(vec![high, low], true);
        assert_eq!(
            result
                .images
                .primary[0]
                .path,
            "https://high.example/poster.jpg"
        );
        assert_eq!(
            result
                .images
                .backdrop[0]
                .path,
            "https://low.example/backdrop.jpg"
        );
    }

    /// What the addons no longer return is cleared, unless locked; what they
    /// return is left to the merge. Trailers become an empty list.
    #[test]
    fn clear_missing_clears_what_no_addon_returns() {
        let mut media = db::Media {
            description: db::NonEmptyString::try_new("Old.").ok(),
            runtime: Some(5400),
            country: Some("US".into()),
            original_language: Some("en".into()),
            trailers: Some(vec![db::Trailer {
                source: db::TrailerSource::Url(
                    "https://trailerio.example/a.mp4".into(),
                ),
                name: None,
            }]),
            locked_fields: vec![db::MetadataField::Runtime],
            ..Default::default()
        };
        let returned = db::Media {
            original_language: Some("fr".into()),
            ..Default::default()
        };
        clear_missing(&mut media, &returned);

        assert_eq!(media.description, None);
        assert_eq!(media.country, None);
        assert_eq!(media.runtime, Some(5400));
        assert_eq!(
            media
                .original_language
                .as_deref(),
            Some("en")
        );
        assert_eq!(media.trailers, Some(vec![]));
        assert_eq!(
            media.cleared,
            [db::ClearedField::Description, db::ClearedField::Country]
        );
    }

    #[test]
    fn force_refresh_replaces_existing_media_values() {
        let patch = db::Media {
            description: db::NonEmptyString::try_new("new description").ok(),
            ..Default::default()
        };
        let mut media = db::Media {
            description: db::NonEmptyString::try_new("old description").ok(),
            ..Default::default()
        };
        apply_meta(&mut media, patch, true);
        assert_eq!(
            media
                .description
                .as_deref()
                .map(String::as_str),
            Some("new description")
        );
    }

    #[test]
    fn no_force_refresh_preserves_existing_media_values() {
        let patch = db::Media {
            description: db::NonEmptyString::try_new("new description").ok(),
            ..Default::default()
        };
        let mut media = db::Media {
            description: db::NonEmptyString::try_new("old description").ok(),
            ..Default::default()
        };
        apply_meta(&mut media, patch, false);
        assert_eq!(
            media
                .description
                .as_deref()
                .map(String::as_str),
            Some("old description")
        );
    }

    fn days_ago(n: i64) -> chrono::NaiveDateTime {
        (chrono::Utc::now() - chrono::Duration::days(n)).naive_utc()
    }

    fn days_from_now(n: i64) -> chrono::NaiveDateTime {
        (chrono::Utc::now() + chrono::Duration::days(n)).naive_utc()
    }

    fn child_with(
        refreshed_at: Option<chrono::NaiveDateTime>,
        digital_released_at: Option<chrono::NaiveDateTime>,
    ) -> db::Media {
        db::Media {
            refreshed_at,
            digital_released_at,
            ..Default::default()
        }
    }

    // --- child_refresh_force ---

    #[test]
    fn active_window_episode_returns_some_true() {
        let child = child_with(Some(days_ago(1)), None);
        assert_eq!(child_refresh_force(false, true, &child), Some(true));
    }

    #[test]
    fn active_window_episode_no_refreshed_at_returns_some_true() {
        let child = child_with(None, None);
        assert_eq!(child_refresh_force(false, true, &child), Some(true));
    }

    #[test]
    fn inactive_episode_with_refreshed_at_returns_none() {
        let child = child_with(Some(days_ago(1)), None);
        assert_eq!(child_refresh_force(false, false, &child), None);
    }

    #[test]
    fn inactive_episode_no_refreshed_at_returns_some_false() {
        let child = child_with(None, None);
        assert_eq!(child_refresh_force(false, false, &child), Some(false));
    }

    #[test]
    fn force_refresh_overrides_everything() {
        let child = child_with(Some(days_ago(1)), Some(days_ago(300)));
        assert_eq!(child_refresh_force(true, false, &child), Some(true));
    }

    // --- episode_in_active_window ---

    #[test]
    fn no_released_at_is_active() {
        let child = child_with(None, None);
        assert!(episode_in_active_window(&child));
    }

    #[test]
    fn future_released_at_is_active() {
        let child = child_with(None, Some(days_from_now(30)));
        assert!(episode_in_active_window(&child));
    }

    #[test]
    fn recent_released_at_is_active() {
        let child = child_with(None, Some(days_ago(30)));
        assert!(episode_in_active_window(&child));
    }

    #[test]
    fn old_released_at_is_inactive() {
        let child = child_with(None, Some(days_ago(200)));
        assert!(!episode_in_active_window(&child));
    }

    // A freshly fetched TMDB episode carries its air date in `released_at` and
    // never a digital date, so an old episode must read as inactive from the
    // air date alone, not be refreshed every night forever.
    #[test]
    fn old_air_date_without_digital_date_is_inactive() {
        let child = db::Media {
            released_at: Some(days_ago(400)),
            ..Default::default()
        };
        assert!(!episode_in_active_window(&child));
    }

    #[test]
    fn recent_air_date_without_digital_date_is_active() {
        let child = db::Media {
            released_at: Some(days_ago(10)),
            ..Default::default()
        };
        assert!(episode_in_active_window(&child));
    }

    #[test]
    fn upcoming_air_date_without_digital_date_is_active() {
        let child = db::Media {
            released_at: Some(days_from_now(7)),
            ..Default::default()
        };
        assert!(episode_in_active_window(&child));
    }

    // The stored digital date wins over the freshly fetched row, which has none.
    #[test]
    fn stored_old_digital_date_makes_fresh_row_inactive() {
        let child = db::Media::default();
        assert!(!episode_in_active_window_with(&child, Some(days_ago(300))));
    }

    #[test]
    fn stored_recent_digital_date_makes_fresh_row_active() {
        let child = db::Media {
            released_at: Some(days_ago(400)),
            ..Default::default()
        };
        assert!(episode_in_active_window_with(&child, Some(days_ago(5))));
    }

    // --- series_is_active ---

    #[test]
    fn series_active_when_status_none() {
        assert!(series_is_active(&None));
    }

    #[test]
    fn series_active_when_continuing() {
        assert!(series_is_active(&Some(db::MediaStatus::Continuing)));
    }

    #[test]
    fn series_inactive_when_ended() {
        assert!(!series_is_active(&Some(db::MediaStatus::Ended)));
    }

    #[test]
    fn series_inactive_when_unreleased() {
        assert!(!series_is_active(&Some(db::MediaStatus::Unreleased)));
    }

    // --- apply_title_format idempotency ---

    #[test]
    fn apply_title_format_strips_episode_prefix() {
        let mut media = db::Media {
            kind: db::MediaKind::Episode,
            title: "S3E4 - Tumbleton".into(),
            idx: Some(4),
            parent_idx: Some(3),
            ..Default::default()
        };
        apply_title_format(&mut media);
        assert_eq!(media.title, "Tumbleton");
    }

    #[test]
    fn apply_title_format_names_a_provider_season_by_number() {
        let mut media = db::Media {
            kind: db::MediaKind::Season,
            title: "Series 2: The Return".into(),
            idx: Some(2),
            grandparent: Some(std::sync::Arc::new(db::Media {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    tmdb: Some(1399),
                    ..Default::default()
                },
                ..Default::default()
            })),
            ..Default::default()
        };
        apply_title_format(&mut media);
        assert_eq!(media.title, "Season 2");
    }

    #[test]
    fn apply_title_format_keeps_a_local_season_name() {
        let mut media = db::Media {
            kind: db::MediaKind::Season,
            title: "The Beginning".into(),
            idx: Some(1),
            grandparent: Some(std::sync::Arc::new(db::Media {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    custom_stremio_id: Some("opendal:addon:series:/Show".into()),
                    ..Default::default()
                },
                ..Default::default()
            })),
            ..Default::default()
        };
        apply_title_format(&mut media);
        assert_eq!(media.title, "The Beginning");
    }

    #[test]
    fn apply_title_format_keeps_clean_episode_title() {
        let mut media = db::Media {
            kind: db::MediaKind::Episode,
            title: "Tumbleton".into(),
            idx: Some(4),
            parent_idx: Some(3),
            ..Default::default()
        };
        apply_title_format(&mut media);
        assert_eq!(media.title, "Tumbleton");
    }

    /// Re:Zero: RemuxDB averages IMDb 8.3, MAL 8.2, Trakt 8.3, ... to 8.3;
    /// TMDB alone, weighted towards the 6.5 prior, gives 7.49. A refresh must
    /// keep the average the daily sync set, also with "replace all metadata".
    #[test]
    fn refresh_keeps_the_remuxdb_audience_rating() {
        let mut stored = db::Media {
            rating_audience: Some(8.3),
            external_ratings: Some(db::ExternalRatings {
                tmdb: Some(db::Rating {
                    score: 8.1,
                    vote_count: Some(819),
                }),
                remuxdb: Some(db::RemuxDbRatings {
                    score_average: Some(8.3),
                    ..Default::default()
                }),
            }),
            ..Default::default()
        };
        let tmdb = db::ExternalRatings {
            tmdb: Some(db::Rating {
                score: 8.1,
                vote_count: Some(822),
            }),
            ..Default::default()
        };
        let patch = db::Media {
            rating_audience: tmdb.audience_rating(),
            external_ratings: Some(tmdb),
            ..Default::default()
        };
        for replace in [false, true] {
            let mut item = stored.clone();
            merge_media(&mut item, &patch, replace);
            assert_eq!(item.rating_audience, Some(8.3), "replace={replace}");
            assert_eq!(
                item.external_ratings
                    .as_ref()
                    .and_then(|r| r
                        .tmdb
                        .as_ref())
                    .and_then(|r| r.vote_count),
                Some(if replace { 822 } else { 819 })
            );
        }

        // Nor may a Stremio addon's imdbRating when TMDB sent nothing, e.g.
        // because it timed out.
        let cinemeta = db::Media {
            rating_audience: Some(7.9),
            ..Default::default()
        };
        let mut item = stored.clone();
        merge_media(&mut item, &cinemeta, true);
        assert_eq!(item.rating_audience, Some(8.3));

        // Without a RemuxDB average the provider's score is used, as before.
        stored.external_ratings = None;
        stored.rating_audience = None;
        merge_media(&mut stored, &patch, false);
        assert!(
            (stored
                .rating_audience
                .unwrap()
                - 7.49)
                .abs()
                < 0.01
        );
    }

    #[test]
    fn merge_media_merges_translations_by_language_and_field() {
        let text = |language: &str, title: Option<&str>, description: Option<&str>| {
            db::TranslatedText {
                language: language
                    .parse()
                    .unwrap(),
                title: title.map(str::to_string),
                description: description.map(str::to_string),
                primary_image: None,
            }
        };
        let mut target = db::Media {
            translations: vec![
                text("es", Some("A es"), None),
                text("fr", Some("A fr"), Some("A fr overview")),
            ],
            ..Default::default()
        };
        let source = db::Media {
            translations: vec![
                text("es", Some("B es"), Some("B es overview")),
                text("de", Some("B de"), None),
            ],
            ..Default::default()
        };
        merge_media(&mut target, &source, false);
        assert_eq!(
            target.translations,
            vec![
                text("es", Some("A es"), Some("B es overview")),
                text("fr", Some("A fr"), Some("A fr overview")),
                text("de", Some("B de"), None),
            ]
        );

        merge_media(&mut target, &source, true);
        assert_eq!(
            target.translations[0],
            text("es", Some("B es"), Some("B es overview"))
        );
    }

    #[test]
    fn merge_media_respects_locked_name() {
        let mut target = db::Media {
            title: "User Title".to_string(),
            locked_fields: vec![db::MetadataField::Name],
            ..Default::default()
        };
        let source = db::Media {
            title: "Provider Title".to_string(),
            ..Default::default()
        };
        merge_media(&mut target, &source, true);
        assert_eq!(
            target.title, "User Title",
            "locked Name must not be overwritten"
        );
    }

    #[test]
    fn merge_media_respects_is_locked() {
        let mut target = db::Media {
            title: "User Title".to_string(),
            description: db::NonEmptyString::try_new("User Overview").ok(),
            is_locked: true,
            ..Default::default()
        };
        let source = db::Media {
            title: "Provider Title".to_string(),
            description: db::NonEmptyString::try_new("Provider Overview").ok(),
            ..Default::default()
        };
        merge_media(&mut target, &source, true);
        assert_eq!(target.title, "User Title");
        assert_eq!(
            target
                .description
                .as_deref()
                .map(String::as_str),
            Some("User Overview")
        );
    }

    #[test]
    fn merge_media_unlocked_fields_still_update() {
        let mut target = db::Media {
            locked_fields: vec![db::MetadataField::Name],
            ..Default::default()
        };
        let source = db::Media {
            description: db::NonEmptyString::try_new("Provider Overview").ok(),
            ..Default::default()
        };
        merge_media(&mut target, &source, true);
        assert_eq!(
            target
                .description
                .as_deref()
                .map(String::as_str),
            Some("Provider Overview"),
            "unlocked Overview must still be updated"
        );
    }

    #[test]
    fn trailers_of_several_addons_are_joined() {
        let youtube = db::Trailer {
            source: db::TrailerSource::Youtube("cdx31ak4KbQ".into()),
            name: None,
        };
        let direct = db::Trailer {
            source: db::TrailerSource::Url("https://cdn.example/a.mp4".into()),
            name: Some("A 1080p".into()),
        };
        let with = |trailers: Vec<db::Trailer>| db::Media {
            trailers: Some(trailers),
            ..Default::default()
        };

        let mut target = with(vec![youtube.clone()]);
        merge_media(
            &mut target,
            &with(vec![youtube.clone(), direct.clone()]),
            false,
        );
        assert_eq!(target.trailers, Some(vec![youtube.clone(), direct.clone()]));

        // A forced refresh replaces them with what the addons list now.
        merge_media(&mut target, &with(vec![direct.clone()]), true);
        assert_eq!(target.trailers, Some(vec![direct.clone()]));

        // An addon that says nothing about trailers keeps them.
        merge_media(&mut target, &db::Media::default(), true);
        assert_eq!(target.trailers, Some(vec![direct]));
    }

    #[tokio::test]
    async fn save_pending_relations_preserves_locked_genres() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let item = db::Media {
            id: Uuid::new_v4(),
            title: "Locked Genres Series".to_string(),
            kind: db::MediaKind::Series,
            locked_fields: vec![db::MetadataField::Genres],
            ..Default::default()
        };
        let genre = db::Media {
            id: Uuid::new_v4(),
            title: "Acoustic".to_string(),
            kind: db::MediaKind::Genre,
            ..Default::default()
        };
        let actor = db::Media {
            id: Uuid::new_v4(),
            title: "Actor".to_string(),
            kind: db::MediaKind::Person,
            external_ids: db::ExternalIds {
                tmdb: Some(42),
                ..Default::default()
            },
            ..Default::default()
        };
        let item_id = item.id;
        let genre_id = genre.id;
        db::Media::upsert(&ctx.db, &[item.clone(), genre.clone(), actor.clone()])
            .await
            .unwrap();
        db::MediaRelation::upsert(
            &ctx.db,
            &[db::MediaRelation {
                left_media_id: item.id,
                right_media_id: genre.id,
                ..Default::default()
            }],
        )
        .await
        .unwrap();

        let refreshed = db::Media {
            relations: Some(vec![(
                db::MediaRelation {
                    left_media_id: item.id,
                    right_media_id: actor.id,
                    role: Some(db::RelationRole::Actor),
                    ..Default::default()
                },
                actor,
            )]),
            ..item
        };
        save_pending_relations(ctx, &[refreshed]).await;

        let relations = db::MediaRelation::get_by_left_ids(&ctx.db, &[item_id])
            .await
            .unwrap();
        assert!(
            relations
                .iter()
                .any(|relation| relation.right_media_id == genre_id)
        );
    }

    #[tokio::test]
    async fn save_pending_relations_preserves_locked_cast() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let item = db::Media {
            id: Uuid::new_v4(),
            title: "Locked Cast Series".to_string(),
            kind: db::MediaKind::Series,
            locked_fields: vec![db::MetadataField::Cast],
            ..Default::default()
        };
        let actor_tmdb_id = 42i64;
        let director_tmdb_id = 43i64;
        let actor = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Person,
                &actor_tmdb_id.to_string(),
            ),
            title: "Actor".to_string(),
            kind: db::MediaKind::Person,
            external_ids: db::ExternalIds {
                tmdb: Some(actor_tmdb_id),
                ..Default::default()
            },
            ..Default::default()
        };
        let director = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Person,
                &director_tmdb_id.to_string(),
            ),
            title: "Director".to_string(),
            kind: db::MediaKind::Person,
            external_ids: db::ExternalIds {
                tmdb: Some(director_tmdb_id),
                ..Default::default()
            },
            ..Default::default()
        };
        let genre = db::Media {
            id: Uuid::new_v4(),
            title: "Drama".to_string(),
            kind: db::MediaKind::Genre,
            ..Default::default()
        };
        let item_id = item.id;
        let actor_id = actor.id;
        let director_id = director.id;
        db::Media::upsert(
            &ctx.db,
            &[item.clone(), actor.clone(), director.clone(), genre.clone()],
        )
        .await
        .unwrap();
        db::MediaRelation::upsert(
            &ctx.db,
            &[
                db::MediaRelation {
                    left_media_id: item.id,
                    right_media_id: actor.id,
                    role: Some(db::RelationRole::Actor),
                    ..Default::default()
                },
                db::MediaRelation {
                    left_media_id: item.id,
                    right_media_id: director.id,
                    role: Some(db::RelationRole::Director),
                    ..Default::default()
                },
            ],
        )
        .await
        .unwrap();

        // Simulate a RefreshLibrary patch that only carries genre relations —
        // `apply_meta` deliberately omits Person relations when Cast is locked
        // (see the merge-time filter above), so the refreshed item's pending
        // relations never include the existing actor/director.
        let refreshed = db::Media {
            relations: Some(vec![(
                db::MediaRelation {
                    left_media_id: item.id,
                    right_media_id: genre.id,
                    ..Default::default()
                },
                genre,
            )]),
            ..item
        };
        save_pending_relations(ctx, &[refreshed]).await;

        let relations = db::MediaRelation::get_by_left_ids(&ctx.db, &[item_id])
            .await
            .unwrap();
        assert!(
            relations
                .iter()
                .any(|relation| relation.right_media_id == actor_id),
            "Cast-locked actor relation must survive a refresh that omits it"
        );
        assert!(
            relations
                .iter()
                .any(|relation| relation.right_media_id == director_id),
            "Cast-locked crew (director) relation must survive a refresh that omits it"
        );
    }

    #[test]
    fn recognized_manifest_media_kind_drops_unrecognized_custom_type() {
        assert_eq!(
            recognized_manifest_media_kind(sdks::stremio::MediaType::Other(
                "anime".to_string()
            )),
            None
        );
        assert_eq!(
            recognized_manifest_media_kind(sdks::stremio::MediaType::Series),
            Some(sdks::remux::MediaKind::Series)
        );
        assert_eq!(
            recognized_manifest_media_kind(sdks::stremio::MediaType::Other(
                "episode".to_string()
            )),
            Some(sdks::remux::MediaKind::Episode)
        );
    }

    // --- get_direct_children resource guard ---

    struct SpyTree {
        called: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl TreeAddon for SpyTree {
        fn supports(&self, root: &db::Media) -> bool {
            matches!(root.kind, db::MediaKind::Series)
        }

        async fn get_children(
            &self,
            _root: &db::Media,
            _ctx: &AppContext,
        ) -> anyhow::Result<Option<Vec<db::Media>>> {
            self.called
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(Some(vec![]))
        }
    }

    struct NoCatalogs;

    #[async_trait]
    impl CatalogAddon for NoCatalogs {
        async fn catalog_list(&self, _ctx: &AppContext) -> Result<Vec<CatalogInfo>> {
            Ok(vec![])
        }

        async fn catalog_stream(
            &self,
            _ctx: &AppContext,
            _local_id: &str,
        ) -> Result<Option<Pin<Box<dyn Stream<Item = db::Media> + Send>>>> {
            Ok(None)
        }
    }

    fn catalog_runtime(
        resources: Vec<ResourceType>,
        types: Option<Vec<db::MediaKind>>,
    ) -> AddonRuntime {
        let now = chrono::Utc::now().naive_utc();
        AddonRuntime {
            row: addon::Addon {
                id: uuid::Uuid::new_v4(),
                name: "catalogs".into(),
                preset: AddonPresetRef {
                    kind: "scripted".into(),
                    config: serde_json::Value::Null.into(),
                },
                resources,
                types,
                enabled: true,
                priority: 0,
                created_at: now,
                updated_at: now,
                system: false,
                is_default: true,
                http_redirect_stream: false,
                subtitle_extraction: false,
                probe_on_scan: false,
                seek_previews: false,
                service_filter: vec![],
            },
            caps: AddonCapabilities {
                catalog: Some(std::sync::Arc::new(NoCatalogs)),
                ..Default::default()
            },
        }
    }

    #[test]
    fn no_types_means_all_and_an_empty_list_means_none() {
        let tv = db::MediaKind::TvChannel;
        assert!(catalog_runtime(vec![], None).supports_type(&tv));
        assert!(!catalog_runtime(vec![], Some(vec![])).supports_type(&tv));
        assert!(catalog_runtime(vec![], Some(vec![tv.clone()])).supports_type(&tv));
        assert!(
            !catalog_runtime(vec![], Some(vec![db::MediaKind::Movie]))
                .supports_type(&tv)
        );
    }

    #[test]
    fn only_addons_with_catalog_ticked_import_catalogs() {
        let ticked = catalog_runtime(vec![ResourceType::Catalog], None);
        let unticked = catalog_runtime(vec![ResourceType::Stream], None);
        let service = AddonService {
            inner: std::sync::Arc::new(arc_swap::ArcSwap::from_pointee(vec![
                ticked.clone(),
                unticked,
            ])),
        };
        let ids: Vec<_> = service
            .catalog_addons()
            .into_iter()
            .map(|r| {
                r.row
                    .id
            })
            .collect();
        assert_eq!(
            ids,
            [ticked
                .row
                .id]
        );
    }

    /// Lists a series as two seasons; once `renumbered`, its S1E13 is S2E1.
    struct RenumberingTree {
        renumbered: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl TreeAddon for RenumberingTree {
        fn supports(&self, root: &db::Media) -> bool {
            matches!(root.kind, db::MediaKind::Series | db::MediaKind::Season)
        }

        async fn get_children(
            &self,
            root: &db::Media,
            _ctx: &AppContext,
        ) -> anyhow::Result<Option<Vec<db::Media>>> {
            let series_key = "renumbering";
            if root.kind == db::MediaKind::Series {
                return Ok(Some(
                    [1, 2]
                        .map(|idx| db::Media {
                            id: db::Media::season_id(series_key, idx),
                            kind: db::MediaKind::Season,
                            title: format!("Season {idx}"),
                            idx: Some(idx),
                            parent_id: Some(root.id),
                            grandparent_id: Some(root.id),
                            ..Default::default()
                        })
                        .into(),
                ));
            }
            let renumbered = self
                .renumbered
                .load(std::sync::atomic::Ordering::SeqCst);
            let episodes: &[(i64, i64, i64)] = match (root.idx, renumbered) {
                (Some(1), false) => &[(1, 12, 112), (1, 13, 113)],
                (Some(1), true) => &[(1, 12, 112)],
                (Some(2), false) => &[(2, 2, 202)],
                (Some(2), true) => &[(2, 1, 113), (2, 2, 202)],
                _ => &[],
            };
            Ok(Some(
                episodes
                    .iter()
                    .map(|&(season, idx, tvdb)| db::Media {
                        id: db::Media::episode_id(series_key, season, idx),
                        kind: db::MediaKind::Episode,
                        title: format!("Episode {tvdb}"),
                        idx: Some(idx),
                        parent_idx: Some(season),
                        parent_id: Some(root.id),
                        grandparent_id: root.parent_id,
                        external_ids: db::ExternalIds {
                            tvdb: Some(tvdb),
                            ..Default::default()
                        },
                        ..Default::default()
                    })
                    .collect(),
            ))
        }
    }

    /// Answers every item with itself.
    struct EchoMeta;

    #[async_trait]
    impl MetaAddon for EchoMeta {
        async fn supports(&self, _media: &db::Media) -> bool {
            true
        }

        async fn meta_fetch(
            &self,
            media: &db::Media,
            _ctx: &AppContext,
            _config: &crate::api::ServerConfiguration,
        ) -> Result<Option<db::Media>> {
            Ok(Some(media.clone()))
        }
    }

    #[tokio::test]
    async fn a_refresh_removes_the_episode_its_source_renumbered() {
        let renumbered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let now = chrono::Utc::now().naive_utc();
        let runtime = AddonRuntime {
            row: addon::Addon {
                id: uuid::Uuid::new_v4(),
                name: "renumbering".into(),
                preset: AddonPresetRef {
                    kind: "scripted".into(),
                    config: serde_json::Value::Null.into(),
                },
                resources: vec![ResourceType::Meta],
                types: None,
                enabled: true,
                priority: 0,
                created_at: now,
                updated_at: now,
                system: false,
                is_default: false,
                http_redirect_stream: false,
                subtitle_extraction: false,
                probe_on_scan: false,
                seek_previews: false,
                service_filter: vec![],
            },
            caps: AddonCapabilities {
                tree: Some(std::sync::Arc::new(RenumberingTree {
                    renumbered: renumbered.clone(),
                })),
                meta: Some(std::sync::Arc::new(EchoMeta)),
                ..Default::default()
            },
        };
        let service = AddonService {
            inner: std::sync::Arc::new(arc_swap::ArcSwap::from_pointee(vec![runtime])),
        };
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = guard
            .0
            .clone();
        let config = Arc::new(db::Settings::get_config_or_default(&ctx.db).await);
        let semaphore = Arc::new(tokio::sync::Semaphore::new(4));
        let series = db::Media {
            id: uuid::Uuid::new_v4(),
            kind: db::MediaKind::Series,
            title: "Renumbered Series".into(),
            external_ids: db::ExternalIds {
                tmdb: Some(424242),
                ..Default::default()
            },
            ..Default::default()
        };
        let episode_by_tvdb = |tvdb: i64| {
            let db = ctx
                .db
                .clone();
            async move {
                sqlx::query_as::<_, (uuid::Uuid, i64, i64)>(
                    "SELECT id, parent_idx, idx FROM media \
                     WHERE kind = 'episode' AND json_extract(external_ids, '$.tvdb') = ?",
                )
                .bind(tvdb)
                .fetch_all(&db)
                .await
                .unwrap()
            }
        };

        let series_id = service
            .process_meta_item(
                series.clone(),
                ctx.clone(),
                false,
                config.clone(),
                semaphore.clone(),
            )
            .await;
        let before = episode_by_tvdb(113).await;
        assert_eq!(before.len(), 1);
        let (old_id, _, _) = before[0];
        let user = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO user_media_state (user_id, media_id, play_count) VALUES (?, ?, 1)",
        )
        .bind(user)
        .bind(old_id)
        .execute(&ctx.db)
        .await
        .unwrap();

        renumbered.store(true, std::sync::atomic::Ordering::SeqCst);
        service
            .process_meta_item(
                db::Media {
                    id: series_id,
                    ..series
                },
                ctx.clone(),
                false,
                config,
                semaphore,
            )
            .await;

        let after = episode_by_tvdb(113).await;
        assert_eq!(after.len(), 1, "the episode shows up once: {after:?}");
        let (new_id, season, episode) = after[0];
        assert_eq!((season, episode), (2, 1));
        assert_ne!(new_id, old_id);
        let watched: Vec<uuid::Uuid> = sqlx::query_scalar(
            "SELECT media_id FROM user_media_state WHERE user_id = ?",
        )
        .bind(user)
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        assert_eq!(watched, [new_id]);
        // The episodes that kept their number are untouched.
        assert_eq!(
            episode_by_tvdb(112)
                .await
                .len(),
            1
        );
        assert_eq!(
            episode_by_tvdb(202)
                .await
                .len(),
            1
        );
    }

    /// Lists `seasons` (season number, days since its last episode aired) and
    /// records which seasons' episodes were fetched.
    struct SeasonsTree {
        seasons: std::sync::Mutex<Vec<(i64, i64)>>,
        walked: std::sync::Mutex<Vec<i64>>,
    }

    impl SeasonsTree {
        fn take_walked(&self) -> Vec<i64> {
            let mut walked = std::mem::take(
                &mut *self
                    .walked
                    .lock()
                    .unwrap(),
            );
            walked.sort();
            walked
        }
    }

    #[async_trait]
    impl TreeAddon for SeasonsTree {
        fn supports(&self, root: &db::Media) -> bool {
            matches!(root.kind, db::MediaKind::Series | db::MediaKind::Season)
        }

        async fn get_children(
            &self,
            root: &db::Media,
            _ctx: &AppContext,
        ) -> anyhow::Result<Option<Vec<db::Media>>> {
            let series_key = "closed-seasons";
            let seasons = self
                .seasons
                .lock()
                .unwrap()
                .clone();
            if root.kind == db::MediaKind::Series {
                return Ok(Some(
                    seasons
                        .iter()
                        .map(|&(idx, _)| db::Media {
                            id: db::Media::season_id(series_key, idx),
                            kind: db::MediaKind::Season,
                            title: format!("Season {idx}"),
                            idx: Some(idx),
                            parent_id: Some(root.id),
                            grandparent_id: Some(root.id),
                            ..Default::default()
                        })
                        .collect(),
                ));
            }
            let season = root
                .idx
                .unwrap();
            self.walked
                .lock()
                .unwrap()
                .push(season);
            let aired_days_ago = seasons
                .iter()
                .find(|&&(idx, _)| idx == season)
                .map(|&(_, days)| days)
                .unwrap();
            let now = chrono::Utc::now().naive_utc();
            Ok(Some(
                (1..=2)
                    .map(|idx| db::Media {
                        id: db::Media::episode_id(series_key, season, idx),
                        kind: db::MediaKind::Episode,
                        title: format!("Episode {season}x{idx}"),
                        idx: Some(idx),
                        parent_idx: Some(season),
                        parent_id: Some(root.id),
                        grandparent_id: root.parent_id,
                        released_at: Some(
                            now - chrono::Duration::days(
                                aired_days_ago + 7 * (2 - idx),
                            ),
                        ),
                        ..Default::default()
                    })
                    .collect(),
            ))
        }
    }

    #[tokio::test]
    async fn a_scheduled_refresh_leaves_out_closed_seasons_except_monthly() {
        let tree = std::sync::Arc::new(SeasonsTree {
            // Season 1 aired long ago, season 2 ten days ago, season 3 (the
            // last) long ago too.
            seasons: std::sync::Mutex::new(vec![(1, 400), (2, 10), (3, 300)]),
            walked: Default::default(),
        });
        let now = chrono::Utc::now().naive_utc();
        let runtime = AddonRuntime {
            row: addon::Addon {
                id: uuid::Uuid::new_v4(),
                name: "seasons".into(),
                preset: AddonPresetRef {
                    kind: "scripted".into(),
                    config: serde_json::Value::Null.into(),
                },
                resources: vec![ResourceType::Meta],
                types: None,
                enabled: true,
                priority: 0,
                created_at: now,
                updated_at: now,
                system: false,
                is_default: false,
                http_redirect_stream: false,
                subtitle_extraction: false,
                probe_on_scan: false,
                seek_previews: false,
                service_filter: vec![],
            },
            caps: AddonCapabilities {
                tree: Some(tree.clone()),
                meta: Some(std::sync::Arc::new(EchoMeta)),
                ..Default::default()
            },
        };
        let service = AddonService {
            inner: std::sync::Arc::new(arc_swap::ArcSwap::from_pointee(vec![runtime])),
        };
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = guard
            .0
            .clone();
        let mut series = db::Media {
            id: uuid::Uuid::new_v4(),
            kind: db::MediaKind::Series,
            title: "Long Running Series".into(),
            status: Some(db::MediaStatus::Continuing),
            external_ids: db::ExternalIds {
                tmdb: Some(434343),
                ..Default::default()
            },
            ..Default::default()
        };
        let ids = service
            .process_scheduled_batch(vec![series.clone()], &ctx)
            .await
            .unwrap();
        series.id = ids[&series.id];
        assert_eq!(
            tree.take_walked(),
            [1, 2, 3],
            "first walk covers every season"
        );

        service
            .process_scheduled_batch(vec![series.clone()], &ctx)
            .await
            .unwrap();
        assert_eq!(
            tree.take_walked(),
            [2, 3],
            "season 1 is closed; season 2 aired recently and season 3 is the last"
        );

        service
            .process_meta_batch(vec![series.clone()], &ctx, false, None)
            .await
            .unwrap();
        assert_eq!(
            tree.take_walked(),
            [1, 2, 3],
            "a manual refresh walks every season"
        );

        sqlx::query(
            "UPDATE media SET seasons_walked_at = datetime('now', '-31 days') WHERE id = ?",
        )
        .bind(series.id)
        .execute(&ctx.db)
        .await
        .unwrap();
        service
            .process_scheduled_batch(vec![series.clone()], &ctx)
            .await
            .unwrap();
        assert_eq!(tree.take_walked(), [1, 2, 3], "every season once a month");

        tree.seasons
            .lock()
            .unwrap()
            .push((4, -30));
        service
            .process_scheduled_batch(vec![series.clone()], &ctx)
            .await
            .unwrap();
        assert_eq!(
            tree.take_walked(),
            [2, 4],
            "a new season is walked at once and season 3 is closed now"
        );
    }

    /// A test server whose only addon is a [`SeasonsTree`] with two seasons,
    /// with `catalog_series_episodes` set as asked.
    async fn deferred_children_fixture(
        mode: api::CatalogSeriesEpisodes,
    ) -> (
        std::sync::Arc<SeasonsTree>,
        AppContext,
        impl Sized,
        db::Media,
    ) {
        let tree = std::sync::Arc::new(SeasonsTree {
            seasons: std::sync::Mutex::new(vec![(1, 400), (2, 10)]),
            walked: Default::default(),
        });
        let now = chrono::Utc::now().naive_utc();
        let runtime = AddonRuntime {
            row: addon::Addon {
                id: uuid::Uuid::new_v4(),
                name: "seasons".into(),
                preset: AddonPresetRef {
                    kind: "scripted".into(),
                    config: serde_json::Value::Null.into(),
                },
                resources: vec![ResourceType::Meta],
                types: None,
                enabled: true,
                priority: 0,
                created_at: now,
                updated_at: now,
                system: false,
                is_default: false,
                http_redirect_stream: false,
                subtitle_extraction: false,
                probe_on_scan: false,
                service_filter: vec![],
            },
            caps: AddonCapabilities {
                tree: Some(tree.clone()),
                meta: Some(std::sync::Arc::new(EchoMeta)),
                ..Default::default()
            },
        };
        let (server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = guard
            .0
            .clone();
        ctx.addons
            .inner
            .store(std::sync::Arc::new(vec![runtime]));
        let mut config = db::Settings::get_config_or_default(&ctx.db).await;
        config.catalog_series_episodes = mode;
        db::Settings::set_config(&ctx.db, &config)
            .await
            .unwrap();
        let series = db::Media {
            id: uuid::Uuid::new_v4(),
            kind: db::MediaKind::Series,
            title: "Catalog Series".into(),
            status: Some(db::MediaStatus::Continuing),
            external_ids: db::ExternalIds {
                tmdb: Some(545454),
                ..Default::default()
            },
            ..Default::default()
        };
        (tree, ctx, (server, guard), series)
    }

    async fn stored_children(ctx: &AppContext, series: Uuid) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM media WHERE parent_id = ? OR grandparent_id = ?",
        )
        .bind(series)
        .bind(series)
        .fetch_one(&ctx.db)
        .await
        .unwrap()
    }

    async fn import_series(ctx: &AppContext, series: &db::Media) -> uuid::Uuid {
        let ids = ctx
            .addons
            .process_new_catalog_batch(vec![series.clone()], ctx)
            .await
            .unwrap();
        ids[&series.id]
    }

    /// Waits for the background walk of a series' remaining seasons.
    async fn wait_until_stored_in_full(ctx: &AppContext, id: uuid::Uuid) {
        for _ in 0..200 {
            if !db::Media::children_partial(&ctx.db, id).await {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("the rest of the series was not stored");
    }

    use api::CatalogSeriesEpisodes as Episodes;

    #[tokio::test]
    async fn a_catalog_import_stores_new_series_by_mode() {
        for (mode, walked, rows) in [
            (Episodes::All, vec![1, 2], 6),
            (Episodes::FirstSeason, vec![1], 4),
            (Episodes::None, vec![], 0),
        ] {
            let (tree, ctx, _guard, series) = deferred_children_fixture(mode).await;
            let id = import_series(&ctx, &series).await;
            assert!(
                db::Media::get_by_id(&ctx.db, &id)
                    .await
                    .unwrap()
                    .is_some(),
                "the series itself is stored ({mode:?})"
            );
            assert_eq!(tree.take_walked(), walked, "{mode:?}");
            assert_eq!(stored_children(&ctx, id).await, rows, "{mode:?}");
        }
    }

    #[tokio::test]
    async fn a_scheduled_refresh_does_not_walk_a_partial_series() {
        for mode in [Episodes::FirstSeason, Episodes::None] {
            let (tree, ctx, _guard, series) = deferred_children_fixture(mode).await;
            let id = import_series(&ctx, &series).await;
            let before = stored_children(&ctx, id).await;
            tree.take_walked();
            let mut stored = db::Media::get_by_id(&ctx.db, &id)
                .await
                .unwrap()
                .unwrap();
            ctx.addons
                .process_scheduled_batch(vec![stored.clone()], &ctx)
                .await
                .unwrap();
            assert!(
                tree.take_walked()
                    .is_empty(),
                "{mode:?}"
            );
            assert_eq!(stored_children(&ctx, id).await, before, "{mode:?}");

            // A series someone has state on is walked in full.
            sqlx::query(
                "INSERT INTO user_media_state (user_id, media_id, favorite) VALUES (?, ?, 1)",
            )
            .bind(uuid::Uuid::new_v4())
            .bind(id)
            .execute(&ctx.db)
            .await
            .unwrap();
            stored.id = id;
            ctx.addons
                .process_scheduled_batch(vec![stored], &ctx)
                .await
                .unwrap();
            assert_eq!(tree.take_walked(), [1, 2], "{mode:?}");
            assert_eq!(stored_children(&ctx, id).await, 6, "{mode:?}");
        }
    }

    #[tokio::test]
    async fn opening_a_none_series_stores_its_first_season_then_the_rest() {
        let (tree, ctx, _guard, series) =
            deferred_children_fixture(Episodes::None).await;
        let id = import_series(&ctx, &series).await;
        assert!(db::Media::children_partial(&ctx.db, id).await);

        crate::services::MediaResolveService::walk_deferred_children(
            id,
            crate::services::ChildrenWanted::First,
            &ctx,
        )
        .await;
        assert_eq!(
            tree.take_walked(),
            [1],
            "the request waits for season 1 only"
        );
        assert_eq!(stored_children(&ctx, id).await, 4);

        wait_until_stored_in_full(&ctx, id).await;
        assert_eq!(tree.take_walked(), [2]);
        assert_eq!(stored_children(&ctx, id).await, 6);

        crate::services::MediaResolveService::walk_deferred_children(
            id,
            crate::services::ChildrenWanted::All,
            &ctx,
        )
        .await;
        assert!(
            tree.take_walked()
                .is_empty(),
            "walked once"
        );
    }

    #[tokio::test]
    async fn opening_a_first_season_series_answers_at_once_and_fills_the_rest() {
        let (tree, ctx, _guard, series) =
            deferred_children_fixture(Episodes::FirstSeason).await;
        let id = import_series(&ctx, &series).await;
        tree.take_walked();

        crate::services::MediaResolveService::walk_deferred_children(
            id,
            crate::services::ChildrenWanted::First,
            &ctx,
        )
        .await;
        assert!(
            tree.take_walked()
                .is_empty(),
            "season 1 is stored, nothing to wait for"
        );
        wait_until_stored_in_full(&ctx, id).await;
        assert_eq!(tree.take_walked(), [2]);
        assert_eq!(stored_children(&ctx, id).await, 6);
    }

    #[tokio::test]
    async fn a_request_for_a_season_not_stored_walks_that_season() {
        let (tree, ctx, _guard, series) =
            deferred_children_fixture(Episodes::FirstSeason).await;
        let id = import_series(&ctx, &series).await;
        tree.take_walked();
        assert_eq!(stored_children(&ctx, id).await, 4);

        crate::services::MediaResolveService::walk_deferred_children(
            id,
            crate::services::ChildrenWanted::Season(2),
            &ctx,
        )
        .await;
        assert_eq!(tree.take_walked(), [2]);
        assert_eq!(stored_children(&ctx, id).await, 6);
        wait_until_stored_in_full(&ctx, id).await;
        assert!(
            tree.take_walked()
                .is_empty(),
            "season 2 is not walked again"
        );
    }

    #[tokio::test]
    async fn a_request_for_every_episode_waits_for_all_of_them() {
        let (tree, ctx, _guard, series) =
            deferred_children_fixture(Episodes::None).await;
        let id = import_series(&ctx, &series).await;

        crate::services::MediaResolveService::walk_deferred_children(
            id,
            crate::services::ChildrenWanted::All,
            &ctx,
        )
        .await;
        assert_eq!(tree.take_walked(), [1, 2]);
        assert_eq!(stored_children(&ctx, id).await, 6);
        assert!(!db::Media::children_partial(&ctx.db, id).await);
    }

    #[test]
    fn closed_seasons_keep_the_last_recent_and_undated_ones() {
        let now = chrono::Utc::now().naive_utc();
        let ago = |d: i64| Some(now - chrono::Duration::days(d));
        let season = |idx: i64| db::Media {
            id: uuid::Uuid::new_v4(),
            kind: db::MediaKind::Season,
            idx: Some(idx),
            ..Default::default()
        };
        let seasons: Vec<db::Media> = (0..=5)
            .map(season)
            .collect();
        let last_aired: HashMap<Uuid, Option<chrono::NaiveDateTime>> = [
            (seasons[0].id, ago(900)), // specials, long ago
            (seasons[1].id, ago(400)),
            (seasons[2].id, None),    // an episode with no air date
            (seasons[3].id, ago(20)), // aired within 30 days
            // seasons[4] has no stored episodes
            (seasons[5].id, ago(400)), // the last season
        ]
        .into();
        let refs: Vec<&db::Media> = seasons
            .iter()
            .collect();
        let closed = closed_seasons(&refs, &last_aired, now);
        assert_eq!(closed, [seasons[0].id, seasons[1].id].into(),);
    }

    fn stream_only_runtime_with_tree(
        called: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> AddonRuntime {
        let now = chrono::Utc::now().naive_utc();
        AddonRuntime {
            row: addon::Addon {
                id: uuid::Uuid::new_v4(),
                name: "stream-only".into(),
                preset: AddonPresetRef {
                    kind: "scripted".into(),
                    config: serde_json::Value::Null.into(),
                },
                resources: vec![ResourceType::Stream], // no Meta
                types: None,
                enabled: true,
                priority: 0,
                created_at: now,
                updated_at: now,
                system: false,
                is_default: false,
                http_redirect_stream: false,
                subtitle_extraction: false,
                probe_on_scan: false,
                seek_previews: false,
                service_filter: vec![],
            },
            caps: AddonCapabilities {
                tree: Some(std::sync::Arc::new(SpyTree { called })),
                ..Default::default()
            },
        }
    }

    #[tokio::test]
    async fn get_direct_children_skips_addons_without_meta_resource() {
        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runtime = stream_only_runtime_with_tree(called.clone());

        let service = AddonService {
            inner: std::sync::Arc::new(arc_swap::ArcSwap::from_pointee(vec![runtime])),
        };

        let series = db::Media {
            kind: db::MediaKind::Series,
            ..Default::default()
        };

        // AppContext is required by the trait signature but is never reached when the
        // addon is filtered out before get_children is called. Use new_test_server so
        // port binding is handled correctly (same as all other integration tests).
        let (_, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = guard
            .0
            .clone();

        let children = service
            .get_direct_children(&series, &ctx, &api::ServerConfiguration::default())
            .await;

        assert!(
            children.is_empty(),
            "stream-only addon should not contribute children"
        );
        assert!(
            !called.load(std::sync::atomic::Ordering::SeqCst),
            "stream-only addon's get_children should never be called"
        );
    }

    #[test]
    fn subtitle_query_cache_suffix_keeps_default_keys_and_separates_releases() {
        let release = |filename: &str, size, hash: Option<&str>| SubtitleQuery {
            filename: Some(filename.into()),
            video_size: size,
            video_hash: hash.map(String::from),
        };
        assert_eq!(SubtitleQuery::default().cache_suffix(), "");
        assert_ne!(
            release("a.mkv", Some(1), None).cache_suffix(),
            release("b.mkv", Some(1), None).cache_suffix()
        );
        assert_ne!(
            release("a.mkv", Some(1), None).cache_suffix(),
            release("a.mkv", Some(2), None).cache_suffix()
        );
        assert_ne!(
            release("a.mkv", Some(1), Some("0123456789abcdef")).cache_suffix(),
            release("a.mkv", Some(1), None).cache_suffix()
        );
        assert_ne!(
            release("a.mkv", None, None).cache_suffix(),
            SubtitleQuery::default().cache_suffix()
        );
    }

    struct CountingSubtitleAddon {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl SubtitleAddon for CountingSubtitleAddon {
        fn supports(&self, _media: &db::Media) -> bool {
            true
        }

        async fn subtitle_fetch(
            &self,
            _media: &db::Media,
            _query: &SubtitleQuery,
            _db: &SqlitePool,
        ) -> Result<Vec<SubtitleInfo>> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // Give a concurrent second caller a chance to reach the cache
            // check while this one is still "in flight".
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok(vec![SubtitleInfo {
                id: "sub".into(),
                url: None,
                lang: Some("eng".into()),
                is_forced: false,
                is_hi: false,
                filename: None,
                from_trusted: None,
                ai_translated: None,
            }])
        }
    }

    /// Two near-simultaneous callers for the same item/user (e.g. an Items
    /// detail fetch racing a PlaybackInfo call) must not each pay the full
    /// addon round-trip — that's real duplicated latency and addon load, not
    /// just a log artifact.
    #[tokio::test]
    async fn fetch_subtitles_coalesces_concurrent_calls_for_the_same_item() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let now = chrono::Utc::now().naive_utc();
        let runtime = AddonRuntime {
            row: addon::Addon {
                id: uuid::Uuid::new_v4(),
                name: "counting-subtitle".into(),
                preset: AddonPresetRef {
                    kind: "scripted".into(),
                    config: serde_json::Value::Null.into(),
                },
                resources: vec![ResourceType::Subtitles],
                types: None,
                enabled: true,
                priority: 0,
                created_at: now,
                updated_at: now,
                system: true,
                is_default: false,
                http_redirect_stream: false,
                subtitle_extraction: false,
                probe_on_scan: false,
                seek_previews: false,
                service_filter: vec![],
            },
            caps: AddonCapabilities {
                subtitle: Some(std::sync::Arc::new(CountingSubtitleAddon {
                    calls: calls.clone(),
                })),
                ..Default::default()
            },
        };

        let service = AddonService {
            inner: std::sync::Arc::new(arc_swap::ArcSwap::from_pointee(vec![runtime])),
        };

        let (_, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = guard
            .0
            .clone();

        let mut media_a = db::Media {
            id: uuid::Uuid::new_v4(),
            kind: db::MediaKind::Movie,
            title: "Concurrent Fetch Test".into(),
            ..Default::default()
        };
        let mut media_b = media_a.clone();
        let user_id = uuid::Uuid::new_v4();

        let query = SubtitleQuery::default();
        let (subs_a, subs_b) = tokio::join!(
            service.fetch_subtitles(&mut media_a, &query, &ctx, false, Some(user_id),),
            service.fetch_subtitles(&mut media_b, &query, &ctx, false, Some(user_id),),
        );

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "concurrent fetches for the same item/user must coalesce into a single addon call"
        );
        assert_eq!(subs_a.len(), 1);
        assert_eq!(subs_b.len(), 1);
    }

    fn unreachable_runtime(
        resources: Vec<ResourceType>,
        kind: Option<Arc<dyn AddonKind>>,
    ) -> AddonRuntime {
        let now = chrono::Utc::now().naive_utc();
        AddonRuntime {
            row: addon::Addon {
                id: uuid::Uuid::new_v4(),
                name: "unreachable".into(),
                preset: AddonPresetRef {
                    kind: "scripted".into(),
                    config: serde_json::Value::Null.into(),
                },
                resources,
                types: None,
                enabled: true,
                priority: 0,
                created_at: now,
                updated_at: now,
                system: true,
                is_default: false,
                http_redirect_stream: false,
                subtitle_extraction: false,
                probe_on_scan: false,
                seek_previews: false,
                service_filter: vec![],
            },
            caps: AddonCapabilities {
                manifest_unreachable: true,
                kind,
                ..Default::default()
            },
        }
    }

    struct RecoveredManifestKind;

    #[async_trait]
    impl AddonKind for RecoveredManifestKind {
        fn id(&self) -> &'static str {
            "recovered"
        }

        async fn available_info(
            &self,
        ) -> Result<
            Option<(
                Vec<remux_sdks::stremio::ResourceRef>,
                Vec<remux_sdks::stremio::MediaType>,
            )>,
        > {
            Ok(Some((
                vec![remux_sdks::stremio::ResourceRef {
                    name: ResourceType::Meta,
                    types: vec![],
                    id_prefixes: Some(vec!["tt".into()]),
                }],
                vec![],
            )))
        }
    }

    struct FailingManifestKind;

    #[async_trait]
    impl AddonKind for FailingManifestKind {
        fn id(&self) -> &'static str {
            "failing"
        }

        async fn available_info(&self) -> Result<Option<ManifestInfo>> {
            Err(anyhow!("manifest unreachable"))
        }
    }

    fn media_with_imdb(imdb: &str) -> db::Media {
        db::Media {
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new(imdb.to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn unreachable_addon_is_skipped_until_its_manifest_loads() {
        let mut runtime = unreachable_runtime(
            vec![ResourceType::Meta],
            Some(Arc::new(FailingManifestKind)),
        );
        runtime
            .caps
            .meta = Some(Arc::new(AlwaysMeta));
        let media = media_with_imdb("tt0111161");
        assert!(!PickCap::<dyn MetaAddon>::pick(&runtime, &media).await);
    }

    #[tokio::test]
    async fn recovered_addon_applies_its_manifest_id_prefixes() {
        let mut runtime = unreachable_runtime(
            vec![ResourceType::Meta],
            Some(Arc::new(RecoveredManifestKind)),
        );
        runtime
            .caps
            .meta = Some(Arc::new(AlwaysMeta));
        assert!(
            PickCap::<dyn MetaAddon>::pick(&runtime, &media_with_imdb("tt0111161"))
                .await
        );
        assert!(
            !PickCap::<dyn MetaAddon>::pick(&runtime, &media_with_imdb("xx0111161"))
                .await
        );
    }

    /// Fails every request, like an addon whose credentials were revoked.
    struct FailingMeta;

    #[async_trait]
    impl MetaAddon for FailingMeta {
        async fn supports(&self, _media: &db::Media) -> bool {
            true
        }

        async fn meta_fetch(
            &self,
            _media: &db::Media,
            _ctx: &AppContext,
            _config: &crate::api::ServerConfiguration,
        ) -> Result<Option<db::Media>> {
            Err(anyhow::anyhow!("401 Unauthorized"))
        }
    }

    fn meta_service(meta: Arc<dyn MetaAddon>) -> AddonService {
        let now = chrono::Utc::now().naive_utc();
        let runtime = AddonRuntime {
            row: addon::Addon {
                id: uuid::Uuid::new_v4(),
                name: "meta".into(),
                preset: AddonPresetRef {
                    kind: "scripted".into(),
                    config: serde_json::Value::Null.into(),
                },
                resources: vec![ResourceType::Meta],
                types: None,
                enabled: true,
                priority: 0,
                created_at: now,
                updated_at: now,
                system: false,
                is_default: true,
                http_redirect_stream: false,
                subtitle_extraction: false,
                probe_on_scan: false,
                seek_previews: false,
                service_filter: vec![],
            },
            caps: AddonCapabilities {
                meta: Some(meta),
                ..Default::default()
            },
        };
        AddonService {
            inner: Arc::new(arc_swap::ArcSwap::from_pointee(vec![runtime])),
        }
    }

    #[tokio::test]
    async fn a_refresh_no_addon_answered_is_not_marked_done() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let config = db::Settings::get_config_or_default(&ctx.db).await;
        let episode = db::Media {
            kind: db::MediaKind::Episode,
            title: "Pilot".into(),
            ..Default::default()
        };

        let mut failed = episode.clone();
        meta_service(Arc::new(FailingMeta))
            .refresh_meta(&mut failed, ctx, true, &config)
            .await
            .unwrap();
        assert_eq!(
            failed.refreshed_at, None,
            "a refresh where every addon failed must be retried"
        );

        let mut answered = episode;
        meta_service(Arc::new(AlwaysMeta))
            .refresh_meta(&mut answered, ctx, true, &config)
            .await
            .unwrap();
        assert!(
            answered
                .refreshed_at
                .is_some(),
            "an addon that answers, even with nothing, completes the refresh"
        );
    }

    struct AlwaysMeta;

    #[async_trait]
    impl MetaAddon for AlwaysMeta {
        async fn supports(&self, _media: &db::Media) -> bool {
            true
        }

        async fn meta_fetch(
            &self,
            _media: &db::Media,
            _ctx: &AppContext,
            _config: &crate::api::ServerConfiguration,
        ) -> Result<Option<db::Media>> {
            Ok(None)
        }
    }

    /// Hangs on the first call, answers on the next ones: a stall that is
    /// over by the time the call is repeated.
    struct StallsOnce {
        calls: std::sync::atomic::AtomicUsize,
        timeouts: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl MetaAddon for StallsOnce {
        async fn supports(&self, _media: &db::Media) -> bool {
            true
        }

        async fn meta_fetch(
            &self,
            media: &db::Media,
            _ctx: &AppContext,
            _config: &crate::api::ServerConfiguration,
        ) -> Result<Option<db::Media>> {
            let n = self
                .calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                std::future::pending::<()>().await;
            }
            Ok(Some(db::Media {
                title: media
                    .title
                    .clone(),
                ..Default::default()
            }))
        }

        fn on_meta_fetch_timeout(&self, _media: &db::Media) {
            self.timeouts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn a_single_stalled_meta_fetch_is_retried_instead_of_failing_the_item() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let config = db::Settings::get_config_or_default(&ctx.db).await;
        let addon = StallsOnce {
            calls: Default::default(),
            timeouts: Default::default(),
        };
        let media = db::Media {
            kind: db::MediaKind::Episode,
            title: "Pilot".into(),
            ..Default::default()
        };

        let patch = fetch_meta_with_retry(
            &addon,
            "stalls-once",
            &media,
            ctx,
            &config,
            Duration::from_millis(100),
        )
        .await
        .expect("second attempt succeeds")
        .expect("addon returned a patch");

        assert_eq!(patch.title, "Pilot");
        assert_eq!(
            addon
                .timeouts
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a recovered fetch must not blacklist the series"
        );
    }

    #[tokio::test]
    async fn a_meta_fetch_that_keeps_stalling_still_times_out() {
        struct Hangs {
            calls: std::sync::atomic::AtomicUsize,
            timeouts: std::sync::atomic::AtomicUsize,
        }

        #[async_trait]
        impl MetaAddon for Hangs {
            async fn supports(&self, _media: &db::Media) -> bool {
                true
            }
            async fn meta_fetch(
                &self,
                _media: &db::Media,
                _ctx: &AppContext,
                _config: &crate::api::ServerConfiguration,
            ) -> Result<Option<db::Media>> {
                self.calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::pending().await
            }
            fn on_meta_fetch_timeout(&self, _media: &db::Media) {
                self.timeouts
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let config = db::Settings::get_config_or_default(&ctx.db).await;
        let addon = Hangs {
            calls: Default::default(),
            timeouts: Default::default(),
        };
        let err = fetch_meta_with_retry(
            &addon,
            "hangs",
            &db::Media::default(),
            ctx,
            &config,
            Duration::from_millis(50),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("timed out")
        );
        assert_eq!(
            addon
                .calls
                .load(std::sync::atomic::Ordering::SeqCst),
            2,
            "a first timeout is retried once"
        );
        assert_eq!(
            addon
                .timeouts
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test]
    async fn no_retry_when_the_rate_limit_cooldown_outlasts_the_timeout() {
        struct Cooling {
            calls: std::sync::atomic::AtomicUsize,
            timeouts: std::sync::atomic::AtomicUsize,
        }

        #[async_trait]
        impl MetaAddon for Cooling {
            async fn supports(&self, _media: &db::Media) -> bool {
                true
            }
            async fn meta_fetch(
                &self,
                _media: &db::Media,
                _ctx: &AppContext,
                _config: &crate::api::ServerConfiguration,
            ) -> Result<Option<db::Media>> {
                self.calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::pending().await
            }
            fn on_meta_fetch_timeout(&self, _media: &db::Media) {
                self.timeouts
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            async fn rate_limit_cooldown(&self) -> Duration {
                Duration::from_secs(60)
            }
        }

        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let config = db::Settings::get_config_or_default(&ctx.db).await;
        let addon = Cooling {
            calls: Default::default(),
            timeouts: Default::default(),
        };
        let err = fetch_meta_with_retry(
            &addon,
            "cooling",
            &db::Media::default(),
            ctx,
            &config,
            Duration::from_millis(50),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("timed out")
        );
        assert_eq!(
            addon
                .calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the retry must be skipped during a cooldown"
        );
        assert_eq!(
            addon
                .timeouts
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[tokio::test]
    async fn manifest_cache_remembers_success_and_throttles_failure() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let failing = ManifestCache::default();
        for _ in 0..3 {
            let res = failing
                .get_or_fetch(|| async {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err(anyhow!("down"))
                })
                .await;
            assert!(res.is_err());
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let loaded = ManifestCache::default();
        for _ in 0..3 {
            loaded
                .get_or_fetch(|| async {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok((vec![], vec![]))
                })
                .await
                .unwrap();
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn subtitles_are_not_cached_while_a_subtitle_addon_is_unreachable() {
        let mut runtime = unreachable_runtime(
            vec![ResourceType::Subtitles],
            Some(Arc::new(FailingManifestKind)),
        );
        runtime
            .caps
            .manifest_unreachable = true;
        let service = AddonService {
            inner: Arc::new(ArcSwap::from_pointee(vec![runtime])),
        };
        let (_, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = guard
            .0
            .clone();
        let mut media = db::Media {
            id: uuid::Uuid::new_v4(),
            kind: db::MediaKind::Movie,
            title: "Unreachable Subtitles".into(),
            ..Default::default()
        };

        service
            .fetch_subtitles(&mut media, &SubtitleQuery::default(), &ctx, false, None)
            .await;

        assert!(
            ctx.store
                .get::<Vec<SubtitleInfo>>(&format!("addon-subtitles:{}:anon", media.id))
                .is_none()
        );
    }

    /// Remote search mints a fresh id (and fresh, possibly-drifted data) per
    /// request. A result that already exists locally must be replaced with
    /// the stored row wholesale — not just its id — or a client that keeps
    /// the id (next episode, continue watching) gets 404 on it once the
    /// store entry is gone, and in the meantime sees data that can differ
    /// from what it actually has. Unknown items keep their own id and data.
    #[tokio::test]
    async fn search_results_adopt_existing_rows() {
        use crate::integration_test::{authenticated_server, seed_movie};
        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let stored = seed_movie(ctx).await;
        let mut results = vec![
            db::Media {
                id: Uuid::new_v4(),
                // Deliberately different from the stored row's title, to
                // prove the whole item is replaced, not just its id.
                title: "Heat (remote addon's stale title)".into(),
                kind: db::MediaKind::Movie,
                external_ids: db::ExternalIds {
                    imdb: stored
                        .external_ids
                        .imdb
                        .clone(),
                    ..Default::default()
                },
                // Transient, caller-attached bookkeeping unrelated to which
                // row is correct — must survive the swap.
                relations: Some(vec![]),
                ..Default::default()
            },
            db::Media {
                id: Uuid::new_v4(),
                title: "Unknown".into(),
                kind: db::MediaKind::Movie,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new("tt0000001".to_string()).ok(),
                    ..Default::default()
                },
                ..Default::default()
            },
        ];
        let unknown_id = results[1].id;
        results.push(db::Media {
            id: Uuid::new_v4(),
            title: stored
                .title
                .clone(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                tmdb: stored
                    .external_ids
                    .tmdb,
                ..Default::default()
            },
            ..Default::default()
        });
        db::Media::adopt_existing_rows(&ctx.db, &mut results).await;
        assert_eq!(
            results[0].id, stored.id,
            "known item takes the stored row's id"
        );
        assert_eq!(
            results[0].title, stored.title,
            "known item is replaced wholesale with the stored row, not just its id"
        );
        assert!(
            results[0]
                .relations
                .is_some(),
            "caller-attached relations survive the swap"
        );
        assert_eq!(results[1].id, unknown_id, "unknown item keeps its own id");
        assert_eq!(
            results[1].title, "Unknown",
            "unknown item keeps its own data"
        );
        assert_eq!(
            results[2].id, stored.id,
            "a match on a lower-priority id adopts the stored row's id too"
        );
        assert_eq!(
            results[2].title, stored.title,
            "a match on a lower-priority id is also replaced wholesale"
        );
    }

    // Regression test: `ExternalIds::is_empty()` only looks at
    // imdb/tmdb/tvdb/custom_stremio_id, so gating kind-detection on it (as
    // opposed to the kind-aware `external_id_fields`) silently skipped
    // Artist/Album/Track adoption entirely — their only identity is
    // deezer_*/youtube_id.
    #[tokio::test]
    async fn search_results_adopt_existing_rows_for_music_kinds() {
        use crate::integration_test::authenticated_server;
        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;

        let mut stored = db::Media {
            id: Uuid::new_v4(),
            title: "Actual Album".into(),
            kind: db::MediaKind::Album,
            external_ids: db::ExternalIds {
                deezer_album: Some(42),
                ..Default::default()
            },
            ..Default::default()
        };
        stored
            .save(&ctx.db)
            .await
            .unwrap();

        let mut results = vec![db::Media {
            id: Uuid::new_v4(),
            title: "Remote Album (stale)".into(),
            kind: db::MediaKind::Album,
            external_ids: db::ExternalIds {
                deezer_album: Some(42),
                ..Default::default()
            },
            ..Default::default()
        }];
        db::Media::adopt_existing_rows(&ctx.db, &mut results).await;
        assert_eq!(
            results[0].id, stored.id,
            "a deezer-only match still adopts the stored row"
        );
        assert_eq!(
            results[0].title, stored.title,
            "a deezer-only match is replaced wholesale too"
        );
    }

    /// Answers with its hits (or an error if `fail`) after sleeping `delay`
    /// and, if gated, once the test opens the gate.
    #[derive(Default)]
    struct FixedSearch {
        hits: Vec<db::Media>,
        fail: bool,
        delay: Duration,
        gate: Option<Arc<tokio::sync::Notify>>,
    }

    #[async_trait]
    impl SearchAddon for FixedSearch {
        async fn search_supports(&self, _kind: &db::MediaKind) -> bool {
            true
        }

        async fn search(
            &self,
            _kind: &db::MediaKind,
            _query: &str,
            _limit: usize,
            _ctx: &AppContext,
        ) -> Result<Option<Vec<db::Media>>> {
            tokio::time::sleep(self.delay).await;
            if let Some(gate) = &self.gate {
                gate.notified()
                    .await;
            }
            if self.fail {
                return Err(anyhow!("search addon down"));
            }
            Ok(Some(
                self.hits
                    .clone(),
            ))
        }
    }

    fn search_runtime(results: Vec<db::Media>) -> AddonRuntime {
        fixed_search_runtime(Arc::new(FixedSearch {
            hits: results,
            ..Default::default()
        }))
    }

    fn fixed_search_runtime(search: Arc<FixedSearch>) -> AddonRuntime {
        let mut runtime = unreachable_runtime(vec![ResourceType::Search], None);
        runtime
            .caps
            .search = Some(search);
        runtime
    }

    fn search_hit(title: &str, imdb: &str) -> db::Media {
        db::Media {
            id: Uuid::new_v4(),
            title: title.into(),
            ..media_with_imdb(imdb)
        }
    }

    async fn search_titles(
        service: &AddonService,
        ctx: &AppContext,
        query: &str,
        limit: usize,
    ) -> Vec<String> {
        service
            .search(&db::MediaKind::Movie, query, limit, ctx, None, None)
            .await
            .unwrap()
            .0
            .into_iter()
            .map(|m| m.title)
            .collect()
    }

    async fn search_with(runtimes: Vec<AddonRuntime>, limit: usize) -> Vec<String> {
        let service = AddonService {
            inner: Arc::new(ArcSwap::from_pointee(runtimes)),
        };
        let (_, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        search_titles(&service, &guard.0, "query", limit).await
    }

    /// Answers with the hits listed for the exact query, logging each query.
    #[derive(Default)]
    struct QueryLogSearch {
        hits: HashMap<String, Vec<db::Media>>,
        queries: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl SearchAddon for QueryLogSearch {
        async fn search_supports(&self, _kind: &db::MediaKind) -> bool {
            true
        }

        async fn search(
            &self,
            _kind: &db::MediaKind,
            query: &str,
            _limit: usize,
            _ctx: &AppContext,
        ) -> Result<Option<Vec<db::Media>>> {
            self.queries
                .lock()
                .unwrap()
                .push(query.to_string());
            Ok(self
                .hits
                .get(query)
                .cloned())
        }
    }

    async fn cascade_search(
        hits: Vec<(&str, Vec<db::Media>)>,
        query: &str,
    ) -> (Vec<String>, Vec<String>) {
        let search = Arc::new(QueryLogSearch {
            hits: hits
                .into_iter()
                .map(|(q, h)| (q.to_string(), h))
                .collect(),
            ..Default::default()
        });
        let mut runtime = unreachable_runtime(vec![ResourceType::Search], None);
        runtime
            .caps
            .search = Some(search.clone());
        let service = AddonService {
            inner: Arc::new(ArcSwap::from_pointee(vec![runtime])),
        };
        let (_, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let titles = search_titles(&service, &guard.0, query, 20).await;
        let queries = search
            .queries
            .lock()
            .unwrap()
            .clone();
        (titles, queries)
    }

    /// "The Materialists" finds nothing (providers want every word), so the
    /// search asks again without the article, after the exact query.
    #[tokio::test]
    async fn search_retries_without_leading_article_when_few_results() {
        let (titles, queries) = cascade_search(
            vec![(
                "Materialists",
                vec![search_hit("Materialists", "tt9900101")],
            )],
            "The Materialists",
        )
        .await;
        assert_eq!(queries, ["The Materialists", "Materialists"]);
        assert_eq!(titles, ["Materialists"]);
    }

    /// A query that already finds enough asks each addon once.
    #[tokio::test]
    async fn search_makes_no_extra_calls_on_an_exact_hit() {
        let hits: Vec<db::Media> = (0..SEARCH_FEW_RESULTS)
            .map(|i| {
                search_hit(&format!("The Godfather {i}"), &format!("tt99002{i:02}"))
            })
            .collect();
        let (titles, queries) =
            cascade_search(vec![("The Godfather", hits)], "The Godfather").await;
        assert_eq!(queries, ["The Godfather"]);
        assert_eq!(titles.len(), SEARCH_FEW_RESULTS);
    }

    /// Without a leading article there's nothing looser to ask.
    #[tokio::test]
    async fn search_without_article_is_not_retried() {
        let (titles, queries) = cascade_search(vec![], "Godfater").await;
        assert_eq!(queries, ["Godfater"]);
        assert!(titles.is_empty());
    }

    /// Results from every search addon are interleaved in priority order; the
    /// same item from two addons (shared imdb id) appears once, as the
    /// higher-priority copy.
    #[tokio::test]
    async fn search_interleaves_addons_in_priority_order_and_dedupes() {
        let titles = search_with(
            vec![
                search_runtime(vec![]),
                search_runtime(vec![
                    search_hit("Shared (high)", "tt9900001"),
                    search_hit("High 2", "tt9900002"),
                    search_hit("High 3", "tt9900004"),
                ]),
                search_runtime(vec![
                    search_hit("Shared (low)", "tt9900001"),
                    search_hit("Low 2", "tt9900003"),
                ]),
            ],
            20,
        )
        .await;
        assert_eq!(titles, ["Shared (high)", "High 2", "Low 2", "High 3"]);
    }

    /// A lower-priority addon's best match isn't ranked below the other
    /// addon's loosest ones. Found by both, an item takes the better of its
    /// two ranks and the higher-priority addon's copy.
    #[tokio::test]
    async fn search_ranks_a_shared_item_by_its_best_rank_with_the_higher_priority_copy()
    {
        let titles = search_with(
            vec![
                search_runtime(vec![
                    search_hit("High 1", "tt9900001"),
                    search_hit("High 2", "tt9900002"),
                    search_hit("Shared (high)", "tt9900003"),
                ]),
                search_runtime(vec![
                    search_hit("Shared (low)", "tt9900003"),
                    search_hit("Low 2", "tt9900004"),
                ]),
            ],
            20,
        )
        .await;
        assert_eq!(titles, ["High 1", "Shared (high)", "High 2", "Low 2"]);
    }

    /// A higher-priority addon having answered doesn't cut off a slower
    /// lower-priority one: every addon is awaited up to the timeout.
    #[tokio::test]
    async fn search_waits_for_slower_lower_priority_addon() {
        let titles = search_with(
            vec![
                search_runtime(vec![search_hit("Fast", "tt9900001")]),
                fixed_search_runtime(Arc::new(FixedSearch {
                    hits: vec![search_hit("Slow", "tt9900002")],
                    delay: Duration::from_millis(300),
                    ..Default::default()
                })),
            ],
            20,
        )
        .await;
        assert_eq!(titles, ["Fast", "Slow"]);
    }

    /// An addon that doesn't answer within the configured
    /// `addon_fetch_timeout_secs` is left out of the results.
    #[tokio::test]
    async fn search_leaves_out_addon_exceeding_timeout() {
        let service = AddonService {
            inner: Arc::new(ArcSwap::from_pointee(vec![
                fixed_search_runtime(Arc::new(FixedSearch {
                    hits: vec![search_hit("Never", "tt9900002")],
                    gate: Some(Arc::new(tokio::sync::Notify::new())),
                    ..Default::default()
                })),
                search_runtime(vec![search_hit("Fast", "tt9900001")]),
            ])),
        };
        let (_, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        db::Settings::set_config(
            &guard
                .0
                .db,
            &crate::api::ServerConfiguration {
                addon_fetch_timeout_secs: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let started = tokio::time::Instant::now();
        assert_eq!(
            search_titles(&service, &guard.0, "query", 20).await,
            ["Fast"]
        );
        assert!(started.elapsed() >= Duration::from_secs(1));
    }

    /// Results that share an external id only through a chain are one item:
    /// `{tmdb}`, `{tmdb, imdb}`, `{imdb}` collapses to the first, also when
    /// the linking result comes last and joins two earlier groups. An
    /// unrelated result stays separate.
    #[tokio::test]
    async fn search_dedupes_results_linked_through_a_chain_of_ids() {
        let hit = |title: &str, tmdb: Option<i64>, imdb: Option<&str>| db::Media {
            id: Uuid::new_v4(),
            title: title.into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                tmdb,
                imdb: imdb
                    .and_then(|i| db::NonEmptyString::try_new(i.to_string()).ok()),
                ..Default::default()
            },
            ..Default::default()
        };
        let tmdb_only = hit("First", Some(9900101), None);
        let both = hit("Both", Some(9900101), Some("tt9900101"));
        let imdb_only = hit("Imdb", None, Some("tt9900101"));
        let other = hit("Other", Some(9900102), Some("tt9900102"));
        for chain in [
            [tmdb_only.clone(), both.clone(), imdb_only.clone()],
            [tmdb_only.clone(), imdb_only.clone(), both.clone()],
        ] {
            let mut runtimes: Vec<AddonRuntime> = chain
                .into_iter()
                .map(|m| search_runtime(vec![m]))
                .collect();
            runtimes.push(search_runtime(vec![other.clone()]));
            assert_eq!(search_with(runtimes, 20).await, ["First", "Other"]);
        }
    }

    /// An addon whose search failed doesn't hide the others' results.
    #[tokio::test]
    async fn failed_search_addon_does_not_hide_other_results() {
        let titles = search_with(
            vec![
                fixed_search_runtime(Arc::new(FixedSearch {
                    fail: true,
                    ..Default::default()
                })),
                search_runtime(vec![search_hit("Found", "tt9900001")]),
            ],
            20,
        )
        .await;
        assert_eq!(titles, ["Found"]);
    }

    /// A TMDB result and a Stremio result for the same title (a `tmdb:` id, as
    /// AIOStreams' search sends) collapse to the first occurrence.
    #[tokio::test]
    async fn search_dedupes_tmdb_and_stremio_copies() {
        let tmdb = db::Media {
            id: Uuid::new_v4(),
            title: "Inception (TMDB)".into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                tmdb: Some(27205),
                ..Default::default()
            },
            ..Default::default()
        };
        let meta: remux_sdks::stremio::Meta =
            serde_json::from_value(serde_json::json!({
                "id": "tmdb:27205",
                "type": "movie",
                "name": "Inception (Stremio)",
            }))
            .unwrap();
        let stremio = db::Media::try_from(meta).unwrap();
        let titles = search_with(
            vec![search_runtime(vec![tmdb]), search_runtime(vec![stremio])],
            20,
        )
        .await;
        assert_eq!(titles, ["Inception (TMDB)"]);
    }

    /// Stream addon that serves one fixed URL, or nothing, or an error (see
    /// [`FixedStream::mode`]), and counts its fetches.
    struct FixedStream {
        url: &'static str,
        /// 0 serves `url`, 1 serves nothing, 2 fails, 3 serves two copies
        /// (`url` and a second path) with no filename or size, like an IPTV
        /// provider listing two versions of a title, 4 serves a torrent with
        /// `url` as its info hash, 5 fails after 200 ms, like a timeout.
        mode: std::sync::atomic::AtomicU8,
        calls: std::sync::atomic::AtomicUsize,
        /// [`StreamAddon::max_concurrent_streams`]; 0: none.
        max_streams: std::sync::atomic::AtomicUsize,
    }

    impl FixedStream {
        fn calls(&self) -> usize {
            self.calls
                .load(std::sync::atomic::Ordering::SeqCst)
        }
        fn set_mode(&self, mode: u8) {
            self.mode
                .store(mode, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl StreamAddon for FixedStream {
        fn supports(&self, _media: &db::Media) -> bool {
            true
        }
        async fn max_concurrent_streams(&self, _ctx: &AppContext) -> Option<usize> {
            Some(
                self.max_streams
                    .load(std::sync::atomic::Ordering::SeqCst),
            )
        }
        async fn get_streams(
            &self,
            _media: &db::Media,
            _ctx: &AppContext,
            _id_prefixes: Option<&[String]>,
        ) -> Result<Vec<crate::stream::StreamInfo>> {
            use std::sync::atomic::Ordering::SeqCst;
            self.calls
                .fetch_add(1, SeqCst);
            match self
                .mode
                .load(SeqCst)
            {
                0 => Ok(vec![crate::stream::StreamInfo {
                    descriptor: crate::stream::StreamDescriptor::http(self.url),
                    ..Default::default()
                }]),
                1 => Ok(vec![]),
                3 => Ok([
                    self.url
                        .to_string(),
                    format!("{}.copy", self.url),
                ]
                .into_iter()
                .map(|url| crate::stream::StreamInfo {
                    descriptor: crate::stream::StreamDescriptor::http(url),
                    ..Default::default()
                })
                .collect()),
                4 => Ok(vec![crate::stream::StreamInfo {
                    descriptor: crate::stream::StreamDescriptor::Torrent {
                        info_hash: self
                            .url
                            .into(),
                        file_hint: None,
                        file_idx: None,
                        trackers: vec![],
                    },
                    ..Default::default()
                }]),
                5 => {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    Err(anyhow!("addon timed out"))
                }
                6 => std::future::pending().await,
                _ => Err(anyhow!("addon down")),
            }
        }
    }

    /// Stream addons serving one URL each, registered in the DB and as the
    /// only runtimes, plus a movie to fetch streams for.
    async fn stream_fixture(
        ctx: &AppContext,
        urls: &[&'static str],
    ) -> (Vec<Uuid>, Vec<Arc<FixedStream>>, Uuid) {
        let now = chrono::Utc::now().naive_utc();
        let mut runtimes = Vec::new();
        let mut stubs = Vec::new();
        for url in urls {
            let row = Addon {
                id: crate::common::get_uuid(),
                name: (*url).into(),
                preset: AddonPresetRef {
                    kind: "scripted".into(),
                    config: serde_json::Value::Null.into(),
                },
                resources: vec![ResourceType::Stream],
                types: None,
                enabled: true,
                priority: 0,
                created_at: now,
                updated_at: now,
                system: false,
                is_default: true,
                http_redirect_stream: false,
                subtitle_extraction: false,
                probe_on_scan: false,
                seek_previews: false,
                service_filter: vec![],
            };
            row.insert(&ctx.db)
                .await
                .unwrap();
            let stub = Arc::new(FixedStream {
                url,
                mode: Default::default(),
                calls: Default::default(),
                max_streams: Default::default(),
            });
            runtimes.push(AddonRuntime {
                row,
                caps: AddonCapabilities {
                    stream: Some(stub.clone()),
                    ..Default::default()
                },
            });
            stubs.push(stub);
        }
        let ids = runtimes
            .iter()
            .map(|r| {
                r.row
                    .id
            })
            .collect();
        ctx.addons
            .replace_runtimes_for_test(runtimes);
        // Its own id, not `seed_movie`'s fixed one: the fetch times are kept
        // per process, and tests running at the same time must not share them.
        let mut movie = db::Media {
            title: "Coco".into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new(format!(
                    "tt-coco-{}",
                    Uuid::new_v4()
                ))
                .ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        movie
            .save(&ctx.db)
            .await
            .unwrap();
        (ids, stubs, movie.id)
    }

    // Regression: every addon stream carries its addon id, so a stream with no
    // filename, size, binge group or service never fell back to its URL for
    // its key. Two copies an addon listed got the same key, and only the
    // first was kept (an IPTV provider's versions of a title, for one).
    #[tokio::test]
    async fn an_addons_copies_without_filenames_are_all_kept() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, stubs, movie) =
            stream_fixture(ctx, &["http://iptv/movie/7.mkv"]).await;
        let user = user_with_addons(ctx, "copies", &ids).await;
        stubs[0].set_mode(3);
        assert_eq!(
            urls_for(ctx, movie, user).await,
            ["http://iptv/movie/7.mkv", "http://iptv/movie/7.mkv.copy"]
        );
    }

    /// A user whose `addon_users` override is `addons`, in that priority.
    async fn user_with_addons(ctx: &AppContext, name: &str, addons: &[Uuid]) -> Uuid {
        let mut user =
            db::User::new_with_password(String::new(), name.into(), "pw", None)
                .unwrap();
        user.save(&ctx.db)
            .await
            .unwrap();
        set_user_addon_override(&ctx.db, user.id, addons)
            .await
            .unwrap();
        user.id
    }

    /// The stream URLs `user_id` is served for `movie_id`, after a refresh.
    async fn urls_for(ctx: &AppContext, movie_id: Uuid, user_id: Uuid) -> Vec<String> {
        let mut media = db::Media::get_by_id(&ctx.db, &movie_id)
            .await
            .unwrap()
            .unwrap();
        ctx.addons
            .refresh_streams(&mut media, ctx, Some(user_id))
            .await
            .unwrap();
        media
            .streams(&ctx.db)
            .await
            .unwrap()
            .into_iter()
            .map(|s| {
                match s
                    .stream_info
                    .unwrap()
                    .descriptor
                {
                    crate::stream::StreamDescriptor::Http { url, .. } => url,
                    crate::stream::StreamDescriptor::Torrent { info_hash, .. } => {
                        info_hash
                    }
                    other => panic!("unexpected descriptor {other:?}"),
                }
            })
            .collect()
    }

    /// Ages one addon's fetch for `movie_id` past the default TTL.
    fn expire_addon(movie_id: Uuid, addon_id: Uuid) {
        age_addon_fetch(
            movie_id,
            addon_id,
            api::ServerConfiguration::DEFAULT_STREAM_TTL_SECS + 1,
        );
    }

    /// Records one addon's fetch for `movie_id` as `secs` seconds old.
    fn age_addon_fetch(movie_id: Uuid, addon_id: Uuid, secs: i64) {
        db::Media::record_stream_fetches(
            movie_id,
            &[addon_id],
            chrono::Utc::now().naive_utc() - chrono::Duration::seconds(secs),
        );
    }

    // Regression: stream rows hang off the item, so the 60 s TTL used to hand
    // whoever came next the last fetcher's list, even when an `addon_users`
    // override scoped them to different addons. Same addons still share.
    #[tokio::test]
    async fn stream_cache_is_per_addon_set() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, stubs, movie) =
            stream_fixture(ctx, &["http://en/coco.mkv", "http://es/coco.mkv"]).await;
        let earl = user_with_addons(ctx, "earl", &[ids[0]]).await;
        let carl = user_with_addons(ctx, "carl", &[ids[0]]).await;
        let annette = user_with_addons(ctx, "annette", &[ids[1]]).await;

        assert_eq!(urls_for(ctx, movie, earl).await, ["http://en/coco.mkv"]);
        // Same addons within the TTL: served from the cache, no refetch.
        assert_eq!(urls_for(ctx, movie, carl).await, ["http://en/coco.mkv"]);
        assert_eq!(stubs[0].calls(), 1);
        // Different addons within the TTL: their own list, not the cached one.
        assert_eq!(urls_for(ctx, movie, annette).await, ["http://es/coco.mkv"]);
        assert_eq!(stubs[1].calls(), 1);
        // And back again: the ES list is not served to an EN user, and EN's
        // own fetch is still current, so it isn't asked again.
        assert_eq!(urls_for(ctx, movie, earl).await, ["http://en/coco.mkv"]);
        assert_eq!(stubs[0].calls(), 1);
    }

    // An addon with a concurrent-stream limit (an IPTV account's connections)
    // is left out of other titles' version lists while that many sessions play
    // its streams, and comes back once one stops. Sessions on the title itself
    // don't count, so a client asking again keeps the version it plays.
    #[tokio::test]
    async fn a_full_addon_is_left_out_of_other_titles_versions() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, stubs, movie) =
            stream_fixture(ctx, &["http://iptv/coco.mkv", "http://other/coco.mkv"])
                .await;
        let user = user_with_addons(ctx, "earl", &ids).await;
        stubs[0]
            .max_streams
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let both = ["http://iptv/coco.mkv", "http://other/coco.mkv"];
        assert_eq!(urls_for(ctx, movie, user).await, both);

        // One session plays the IPTV version of another title.
        let playing = db::Media::get_by_id(&ctx.db, &movie)
            .await
            .unwrap()
            .unwrap()
            .streams(&ctx.db)
            .await
            .unwrap()
            .into_iter()
            .find(|s| {
                s.stream_info
                    .as_ref()
                    .and_then(|si| si.addon_id)
                    == Some(ids[0])
            })
            .unwrap();
        let elsewhere = Uuid::new_v4();
        ctx.sessions
            .insert(crate::playback_session::PlaybackSession::playing_for_test(
                "ps-iptv",
                elsewhere,
                Some(
                    playing
                        .id
                        .to_string(),
                ),
            ))
            .await;
        assert_eq!(urls_for(ctx, movie, user).await, ["http://other/coco.mkv"]);

        // A session on this title itself is not counted against it.
        ctx.sessions
            .stop("ps-iptv")
            .await;
        ctx.sessions
            .insert(crate::playback_session::PlaybackSession::playing_for_test(
                "ps-same",
                movie,
                Some(
                    playing
                        .id
                        .to_string(),
                ),
            ))
            .await;
        assert_eq!(urls_for(ctx, movie, user).await, both);

        // No limit: offered whatever plays.
        stubs[0]
            .max_streams
            .store(0, std::sync::atomic::Ordering::SeqCst);
        ctx.sessions
            .insert(crate::playback_session::PlaybackSession::playing_for_test(
                "ps-iptv",
                elsewhere,
                Some(
                    playing
                        .id
                        .to_string(),
                ),
            ))
            .await;
        assert_eq!(urls_for(ctx, movie, user).await, both);
    }

    // A live channel uses one of the account's connections too: channel rows
    // carry no addon in their stream info, so the session is matched to the
    // addon through the channel's IPTV source.
    #[tokio::test]
    async fn a_live_channel_counts_towards_its_addons_limit() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, stubs, movie) =
            stream_fixture(ctx, &["http://iptv/coco.mkv", "http://other/coco.mkv"])
                .await;
        let user = user_with_addons(ctx, "earl", &ids).await;
        stubs[0]
            .max_streams
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let channel = db::Media {
            id: Uuid::new_v4(),
            title: "News".to_string(),
            kind: db::MediaKind::TvChannel,
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::http(
                    "http://iptv/live/1.ts".to_string(),
                ),
                ..Default::default()
            }),
            external_ids: db::ExternalIds {
                iptv_source_id: Some(
                    ids[0]
                        .simple()
                        .to_string(),
                ),
                ..Default::default()
            },
            enabled: true,
            ..Default::default()
        };
        db::Media::upsert(&ctx.db, &[channel.clone()])
            .await
            .unwrap();
        ctx.sessions
            .insert(crate::playback_session::PlaybackSession::playing_for_test(
                "ps-live", channel.id, None,
            ))
            .await;
        assert_eq!(urls_for(ctx, movie, user).await, ["http://other/coco.mkv"]);

        ctx.sessions
            .stop("ps-live")
            .await;
        assert_eq!(
            urls_for(ctx, movie, user).await,
            ["http://iptv/coco.mkv", "http://other/coco.mkv"]
        );
    }

    // With nothing configured, an addon's streams are reused for 60 s.
    #[tokio::test]
    async fn stream_ttl_defaults_to_60_seconds() {
        assert_eq!(api::ServerConfiguration::default().stream_ttl_secs(), 60);
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, stubs, movie) = stream_fixture(ctx, &["http://a/coco.mkv"]).await;
        let user = user_with_addons(ctx, "a", &[ids[0]]).await;

        urls_for(ctx, movie, user).await;
        assert_eq!(stubs[0].calls(), 1);
        age_addon_fetch(movie, ids[0], 59);
        urls_for(ctx, movie, user).await;
        assert_eq!(stubs[0].calls(), 1);
        age_addon_fetch(movie, ids[0], 60);
        urls_for(ctx, movie, user).await;
        assert_eq!(stubs[0].calls(), 2);
    }

    // An admin-set `stream_ttl_secs` decides when the addons are asked
    // again, kept within its bounds.
    #[tokio::test]
    async fn configured_stream_ttl_is_honoured() {
        let clamped = |secs| {
            api::ServerConfiguration {
                stream_ttl_secs: Some(secs),
                ..Default::default()
            }
            .stream_ttl_secs()
        };
        assert_eq!(clamped(1), 10);
        assert_eq!(clamped(86_400), 3600);

        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, stubs, movie) = stream_fixture(ctx, &["http://a/coco.mkv"]).await;
        let user = user_with_addons(ctx, "a", &[ids[0]]).await;
        let mut cfg = db::Settings::get_config_or_default(&ctx.db).await;
        cfg.stream_ttl_secs = Some(300);
        db::Settings::set_config(&ctx.db, &cfg)
            .await
            .unwrap();

        urls_for(ctx, movie, user).await;
        assert_eq!(stubs[0].calls(), 1);
        // Past the default 60 s but within the configured 300 s: reused.
        age_addon_fetch(movie, ids[0], 120);
        urls_for(ctx, movie, user).await;
        assert_eq!(stubs[0].calls(), 1);
        age_addon_fetch(movie, ids[0], 300);
        urls_for(ctx, movie, user).await;
        assert_eq!(stubs[0].calls(), 2);

        // A shorter TTL takes effect on the next request.
        cfg.stream_ttl_secs = Some(10);
        db::Settings::set_config(&ctx.db, &cfg)
            .await
            .unwrap();
        age_addon_fetch(movie, ids[0], 30);
        urls_for(ctx, movie, user).await;
        assert_eq!(stubs[0].calls(), 3);
    }

    // An addon that returns nothing, or fails, stops serving its older rows,
    // to every scope, and the addons that answered aren't asked again.
    #[tokio::test]
    async fn empty_or_failing_addon_hides_its_old_rows() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, stubs, movie) =
            stream_fixture(ctx, &["http://a/coco.mkv", "http://b/coco.mkv"]).await;
        let both = user_with_addons(ctx, "both", &[ids[0], ids[1]]).await;
        let only_b = user_with_addons(ctx, "only_b", &[ids[1]]).await;
        let only_a = user_with_addons(ctx, "only_a", &[ids[0]]).await;

        assert_eq!(
            urls_for(ctx, movie, both).await,
            ["http://a/coco.mkv", "http://b/coco.mkv"]
        );

        for mode in [1, 2] {
            // B's fetch runs out and B now has nothing (1) or is down (2).
            expire_addon(movie, ids[1]);
            stubs[1].set_mode(mode);
            let b_calls = stubs[1].calls();
            assert!(
                urls_for(ctx, movie, only_b)
                    .await
                    .is_empty(),
                "mode {mode}"
            );
            assert_eq!(stubs[1].calls(), b_calls + 1);
            // B's old row is gone for the users who share B too, and A, still
            // current, is not fetched again. An empty answer is reused; a
            // failure is not, so the next request that has B asks it again.
            assert_eq!(urls_for(ctx, movie, both).await, ["http://a/coco.mkv"]);
            assert_eq!(urls_for(ctx, movie, only_a).await, ["http://a/coco.mkv"]);
            assert_eq!(stubs[0].calls(), 1);
            let asked_again = usize::from(mode == 2);
            assert_eq!(stubs[1].calls(), b_calls + 1 + asked_again, "mode {mode}");
            // B answers again after its TTL.
            expire_addon(movie, ids[1]);
            stubs[1].set_mode(0);
            assert_eq!(urls_for(ctx, movie, only_b).await, ["http://b/coco.mkv"]);
        }
        assert_eq!(stubs[0].calls(), 1);
    }

    // An addon that fails (a timeout, a 429) keeps serving the torrents of the
    // fetch before, however often it fails, until it answers again: an info
    // hash has nothing that expires. An empty answer hides them.
    #[tokio::test]
    async fn a_failing_addon_keeps_serving_its_last_torrents() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, stubs, movie) =
            stream_fixture(ctx, &["http://a/coco.mkv", "c0c0"]).await;
        let both = user_with_addons(ctx, "both", &[ids[0], ids[1]]).await;
        stubs[1].set_mode(4);
        assert_eq!(
            urls_for(ctx, movie, both).await,
            ["http://a/coco.mkv", "c0c0"]
        );

        stubs[1].set_mode(2);
        for attempt in 2..=3 {
            expire_addon(movie, ids[1]);
            assert_eq!(
                urls_for(ctx, movie, both).await,
                ["http://a/coco.mkv", "c0c0"],
                "attempt {attempt}"
            );
            assert_eq!(stubs[1].calls(), attempt);
        }

        expire_addon(movie, ids[1]);
        stubs[1].set_mode(1);
        assert_eq!(urls_for(ctx, movie, both).await, ["http://a/coco.mkv"]);
        // Failing after an empty answer has nothing older to fall back to.
        // (`expire_addon` back-dates the empty fetch by a TTL, so back-date
        // the torrent's row further, to keep it older than that fetch.)
        sqlx::query(
            "UPDATE media SET updated_at = ? WHERE kind = 'stream' AND parent_id = ? AND stream_info LIKE '%c0c0%'",
        )
        .bind(chrono::Utc::now().naive_utc() - chrono::Duration::minutes(10))
        .bind(movie)
        .execute(&ctx.db)
        .await
        .unwrap();
        expire_addon(movie, ids[1]);
        stubs[1].set_mode(2);
        assert_eq!(urls_for(ctx, movie, both).await, ["http://a/coco.mkv"]);
        assert_eq!(stubs[0].calls(), 1);
    }

    // A failed or timed-out fetch is not reused as if it were an answer: the
    // next request asks the addon again, so a play right after a detail view
    // whose fetch timed out doesn't get "no streams" from that failure. Once
    // the addon answers, its list holds for the TTL as usual.
    #[tokio::test]
    async fn a_failed_fetch_is_asked_again_on_the_next_request() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, stubs, movie) = stream_fixture(ctx, &["http://a/coco.mkv"]).await;
        let user = user_with_addons(ctx, "user", &ids).await;

        stubs[0].set_mode(5);
        assert!(
            urls_for(ctx, movie, user)
                .await
                .is_empty()
        );
        assert_eq!(stubs[0].calls(), 1);
        stubs[0].set_mode(0);
        assert_eq!(urls_for(ctx, movie, user).await, ["http://a/coco.mkv"]);
        assert_eq!(stubs[0].calls(), 2);
        urls_for(ctx, movie, user).await;
        assert_eq!(stubs[0].calls(), 2);
    }

    // An addon that never answers is left out in time for the client to still
    // get what the others found.
    #[tokio::test]
    async fn an_addon_that_hangs_does_not_hold_up_the_others() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, stubs, movie) =
            stream_fixture(ctx, &["http://a/coco.mkv", "http://b/coco.mkv"]).await;
        let user = user_with_addons(ctx, "user", &ids).await;

        stubs[1].set_mode(6);
        let urls =
            tokio::time::timeout(STREAM_FETCH_TIMEOUT * 5, urls_for(ctx, movie, user))
                .await
                .expect("the hanging addon held up the request");
        assert_eq!(urls, ["http://a/coco.mkv"]);

        // It counts as failed, not as empty: the next request asks it again.
        stubs[1].set_mode(0);
        assert_eq!(
            urls_for(ctx, movie, user).await,
            ["http://a/coco.mkv", "http://b/coco.mkv"]
        );
        assert_eq!(stubs[0].calls(), 1);
    }

    // Requests that queued behind a fetch that then failed take that answer
    // instead of each asking the addon again, one after the other.
    #[tokio::test]
    async fn requests_waiting_on_a_failing_fetch_share_its_answer() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, stubs, movie) = stream_fixture(ctx, &["http://a/coco.mkv"]).await;
        let user = user_with_addons(ctx, "user", &ids).await;

        stubs[0].set_mode(5);
        let (a, b, c) = tokio::join!(
            urls_for(ctx, movie, user),
            urls_for(ctx, movie, user),
            urls_for(ctx, movie, user)
        );
        assert!(a.is_empty() && b.is_empty() && c.is_empty());
        assert_eq!(stubs[0].calls(), 1);
        // A request that comes after the failure asks again.
        stubs[0].set_mode(0);
        assert_eq!(urls_for(ctx, movie, user).await, ["http://a/coco.mkv"]);
        assert_eq!(stubs[0].calls(), 2);
    }

    // A failed addon's torrents are kept for a day at most, the age stream
    // rows are deleted at.
    #[tokio::test]
    async fn a_failing_addons_torrents_older_than_a_day_are_hidden() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, stubs, movie) = stream_fixture(ctx, &["c0c0"]).await;
        let user = user_with_addons(ctx, "user", &ids).await;
        stubs[0].set_mode(4);
        assert_eq!(urls_for(ctx, movie, user).await, ["c0c0"]);

        let day_ago = chrono::Utc::now().naive_utc() - chrono::Duration::hours(25);
        sqlx::query(
            "UPDATE media SET updated_at = ? WHERE kind = 'stream' AND parent_id = ?",
        )
        .bind(day_ago)
        .bind(movie)
        .execute(&ctx.db)
        .await
        .unwrap();
        db::Media::record_stream_fetches(movie, &[ids[0]], day_ago);
        stubs[0].set_mode(2);
        assert!(
            urls_for(ctx, movie, user)
                .await
                .is_empty()
        );
        assert_eq!(stubs[0].calls(), 2);
    }

    // With a long stream TTL, an addon that returned nothing or failed is
    // asked again after the default TTL rather than the whole TTL, so a
    // release that appears meanwhile shows up. An addon with streams keeps
    // its list for the whole TTL, and so does the empty one once it answers.
    #[tokio::test]
    async fn empty_or_failing_addon_is_asked_again_before_the_ttl() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, stubs, movie) =
            stream_fixture(ctx, &["http://a/coco.mkv", "http://b/coco.mkv"]).await;
        let user = user_with_addons(ctx, "both", &[ids[0], ids[1]]).await;
        let mut cfg = db::Settings::get_config_or_default(&ctx.db).await;
        cfg.stream_ttl_secs = Some(900);
        db::Settings::set_config(&ctx.db, &cfg)
            .await
            .unwrap();
        let calls = || {
            stubs
                .iter()
                .map(|s| s.calls())
                .collect::<Vec<_>>()
        };
        let age_both = |secs| {
            for id in &ids {
                age_addon_fetch(movie, *id, secs);
            }
        };

        assert_eq!(
            urls_for(ctx, movie, user).await,
            ["http://a/coco.mkv", "http://b/coco.mkv"]
        );
        for mode in [1, 2] {
            // After the TTL, B has nothing (1) or is down (2).
            stubs[1].set_mode(mode);
            age_both(900);
            assert_eq!(urls_for(ctx, movie, user).await, ["http://a/coco.mkv"]);
            let before = calls();
            // Within the default TTL, B's empty answer is reused.
            age_both(59);
            urls_for(ctx, movie, user).await;
            assert_eq!(calls(), before, "mode {mode}");
            // Past it, only B is asked again.
            age_both(60);
            assert_eq!(urls_for(ctx, movie, user).await, ["http://a/coco.mkv"]);
            assert_eq!(calls(), [before[0], before[1] + 1], "mode {mode}");
            // B's streams appear and the next retry serves them...
            stubs[1].set_mode(0);
            age_both(60);
            assert_eq!(
                urls_for(ctx, movie, user).await,
                ["http://a/coco.mkv", "http://b/coco.mkv"]
            );
            // ...after which B's list holds for the whole TTL again.
            age_both(899);
            urls_for(ctx, movie, user).await;
            assert_eq!(calls(), [before[0], before[1] + 2], "mode {mode}");
        }
    }

    // Freshness is per (item, addon), so overlapping addon sets share the
    // fetches of the addons they have in common, in each user's own priority.
    #[tokio::test]
    async fn overlapping_addon_sets_share_fetches() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, stubs, movie) = stream_fixture(
            ctx,
            &[
                "http://a/coco.mkv",
                "http://b/coco.mkv",
                "http://c/coco.mkv",
            ],
        )
        .await;
        let ab = user_with_addons(ctx, "ab", &[ids[0], ids[1]]).await;
        let a = user_with_addons(ctx, "a", &[ids[0]]).await;
        let ba = user_with_addons(ctx, "ba", &[ids[1], ids[0]]).await;
        let ac = user_with_addons(ctx, "ac", &[ids[0], ids[2]]).await;
        let calls = || {
            stubs
                .iter()
                .map(|s| s.calls())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            urls_for(ctx, movie, ab).await,
            ["http://a/coco.mkv", "http://b/coco.mkv"]
        );
        assert_eq!(calls(), [1, 1, 0]);
        // {A} reuses A's fetch from {A, B}.
        assert_eq!(urls_for(ctx, movie, a).await, ["http://a/coco.mkv"]);
        assert_eq!(calls(), [1, 1, 0]);
        // {B, A} reuses both, in its own order.
        assert_eq!(
            urls_for(ctx, movie, ba).await,
            ["http://b/coco.mkv", "http://a/coco.mkv"]
        );
        assert_eq!(calls(), [1, 1, 0]);
        // {A, C} only fetches C.
        assert_eq!(
            urls_for(ctx, movie, ac).await,
            ["http://a/coco.mkv", "http://c/coco.mkv"]
        );
        assert_eq!(calls(), [1, 1, 1]);
    }

    // The admin refresh expires every addon's fetch for the item.
    #[tokio::test]
    async fn invalidate_streams_refetches_every_addon() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, stubs, movie) =
            stream_fixture(ctx, &["http://a/coco.mkv", "http://b/coco.mkv"]).await;
        let ab = user_with_addons(ctx, "ab", &[ids[0], ids[1]]).await;
        urls_for(ctx, movie, ab).await;
        db::Media::invalidate_streams(&ctx.db, movie)
            .await
            .unwrap();
        assert_eq!(
            urls_for(ctx, movie, ab).await,
            ["http://a/coco.mkv", "http://b/coco.mkv"]
        );
        assert_eq!(stubs[0].calls(), 2);
        assert_eq!(stubs[1].calls(), 2);
    }

    // The fetch times live in memory. After a restart, a caller that reads
    // without refreshing first still gets each addon's newest rows.
    #[tokio::test]
    async fn streams_are_served_from_the_newest_rows_after_a_restart() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (ids, _stubs, movie) =
            stream_fixture(ctx, &["http://a/coco.mkv", "http://b/coco.mkv"]).await;
        let ab = user_with_addons(ctx, "ab", &[ids[0], ids[1]]).await;
        urls_for(ctx, movie, ab).await;
        // What a restart forgets.
        db::Media::invalidate_streams(&ctx.db, movie)
            .await
            .unwrap();

        let mut media = db::Media::get_by_id(&ctx.db, &movie)
            .await
            .unwrap()
            .unwrap();
        media.stream_scope = Some(
            ctx.addons
                .stream_scope(&ctx.db, Some(ab))
                .await,
        );
        assert_eq!(
            media
                .streams(&ctx.db)
                .await
                .unwrap()
                .len(),
            2
        );
    }

    fn probe_version(
        hash: &str,
        file_idx: i32,
        filename: &str,
        size: i64,
    ) -> remuxdb::MediaInfo {
        remuxdb::MediaInfo {
            content_hash: None,
            container: None,
            duration: None,
            size: Some(size),
            bitrate: None,
            virtual_chapters: false,
            chapters: Vec::new(),
            sources: vec![remuxdb::ProbeSource {
                kind: "torrent".to_string(),
                filename: Some(filename.to_string()),
                indexer: None,
                indexer_guid: None,
                torrent_info_hash: Some(hash.to_string()),
                torrent_file_idx: Some(file_idx),
            }],
            tracks: Vec::new(),
        }
    }

    fn sized(mut media: db::Media, size: i64) -> db::Media {
        if let Some(si) = media
            .stream_info
            .as_mut()
        {
            si.size = Some(size);
        }
        media
    }

    #[test]
    fn probe_version_matches_a_torrent_by_hash() {
        let versions = vec![
            probe_version("aaa", 0, "Show.S01E01.mkv", 3_575_560_274),
            probe_version("bbb", 0, "Show.S01E01.mkv", 3_575_560_274),
        ];
        let stream = sized(torrent_stream("bbb", "Show.S01E01.mkv", 0), 3_575_560_274);
        let found = match_probe_version(&versions, &stream).unwrap();
        assert_eq!(
            found.sources[0]
                .torrent_info_hash
                .as_deref(),
            Some("bbb")
        );
    }

    // Scraper sizes are often rounded (e.g. "3.33 GB"), so unrelated releases of
    // the same episode share a size and a filename. A torrent whose hash RemuxDB
    // has never seen must not borrow another release's probe.
    #[test]
    fn probe_version_does_not_match_another_torrent_by_size_or_filename() {
        let versions = vec![probe_version("aaa", 0, "Show.S01E01.mkv", 3_575_560_274)];
        let stream = sized(torrent_stream("ccc", "Show.S01E01.mkv", 0), 3_575_560_274);
        assert!(match_probe_version(&versions, &stream).is_none());
    }

    // The same release can arrive with a different or unknown file index (some
    // debrid HTTP streams carry none); the filename then picks the episode.
    #[test]
    fn probe_version_matches_same_hash_when_file_idx_is_unknown() {
        let versions = vec![
            probe_version("aaa", 3, "Show.S01E02.mkv", 2_000_000_000),
            probe_version("aaa", 4, "Show.S01E03.mkv", 3_575_560_274),
        ];
        let stream = db::Media {
            stream_info: Some(crate::stream::StreamInfo {
                torrent_info_hash: Some("aaa".to_string()),
                torrent_file_idx: None,
                filename: Some("Show.S01E03.mkv".to_string()),
                size: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        };
        let found = match_probe_version(&versions, &stream).unwrap();
        assert_eq!(found.sources[0].torrent_file_idx, Some(4));
    }

    // The Odyssey (2026): RemuxDB tied hash 43a8f04c, file 0 (45 270 005 987 B,
    // four Russian dubs then English) to a 45 767 690 727 B probe with five, so
    // ffmpeg was told to map `0:a:5`, which does not exist.
    #[test]
    fn probe_version_rejects_same_hash_with_another_files_size() {
        let versions = vec![probe_version(
            "aaa",
            0,
            "Movie.2026.1080p.Remux.mkv",
            45_767_690_727,
        )];
        let stream = sized(
            torrent_stream("aaa", "Movie.2026.1080p.Remux.mkv", 0),
            45_270_005_987,
        );
        assert!(match_probe_version(&versions, &stream).is_none());
        // Listing rounding (three significant digits) still matches.
        let rounded = sized(
            torrent_stream("aaa", "Movie.2026.1080p.Remux.mkv", 0),
            45_800_000_000,
        );
        assert!(match_probe_version(&versions, &rounded).is_some());
    }

    #[test]
    fn probe_version_still_matches_a_plain_http_stream_by_size() {
        let versions = vec![probe_version("aaa", 0, "Show.S01E01.mkv", 3_575_560_274)];
        let stream = db::Media {
            stream_info: Some(crate::stream::StreamInfo {
                size: Some(3_575_560_274),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(match_probe_version(&versions, &stream).is_some());
    }
}
