use crate::{
    ids::{ItemId, StreamGroupId, UserId},
    services::{
        MediaResolveService, StreamService, image::ImageService,
        resolve::PlayableItemId,
    },
};
use axum::{
    Json,
    extract::{Path, State},
    response::IntoResponse,
};
use axum_extra::extract::Query;
use http::StatusCode;
use remux_macros::{delete, get, patch, post, query};
use remux_utils::merge_option;
use serde::Deserialize;
use std::collections::HashMap;

use crate::db::title_search::{MatchTier, match_title};
use tracing::{debug, info, warn};
use uuid::{Uuid, uuid};

use crate::{
    AppState, IntoApiError, OptionExt, ResultExt, api,
    common::{TickUnit, ToRunTimeTicks},
    db,
    db::auth,
    device_profile::SourceRankingContext,
    errors::LogErr,
    sdks,
};
use axum_anyhow::ApiResult as Result;
use chrono::Utc;
use sqlx::SqlitePool;

use super::{mock_items, stub_json};

pub struct ItemsQueryResult {
    pub items: Vec<api::BaseItemDto>,
    pub total_count: i64,
    fields: Option<Vec<api::ItemFields>>,
}

impl ItemsQueryResult {
    pub fn serialized_items(&self) -> Vec<serde_json::Value> {
        serialize_item_list(
            &self.items,
            self.fields
                .as_deref(),
        )
    }
}

pub fn serialize_item_list(
    items: &[api::BaseItemDto],
    fields: Option<&[api::ItemFields]>,
) -> Vec<serde_json::Value> {
    items
        .iter()
        .map(|item| item_to_list_value(item, fields))
        .collect()
}

fn apply_permissions(item: &mut api::BaseItemDto, user: &db::User) {
    item.can_delete = Some(
        db::Media::can_delete(user)
            && !matches!(
                item.type_,
                api::MediaType::TvChannel | api::MediaType::Program
            )
            && !crate::api::playlists::WatchlistPlaylist::is(&item.id),
    );
    let allow_download = user
        .policy
        .as_ref()
        .map_or(true, |p| p.enable_content_downloading);
    if !allow_download {
        item.can_download = Some(false);
    }
}

enum ItemsSource {
    Raw(Vec<db::Media>),
    Dtos(Vec<api::BaseItemDto>),
}

pub struct ItemsQueryResultBuilder {
    items: ItemsSource,
    total_count: i64,
    /// The user the list is for, whose permissions `with_permissions` applies.
    user: db::User,
    /// The calling device, whose client `with_client_patches` patches for.
    device: auth::Device,
    apply_permissions: bool,
    hide_sources: bool,
    /// Per-client override for CollectionType::Mixed. None = leave as Mixed.
    mixed_collection_type: Option<api::CollectionType>,
    fields: Option<Vec<api::ItemFields>>,
    /// Titles in the reader's language for raw items that have no stored
    /// translation (remote stubs).
    titles: HashMap<Uuid, String>,
}

impl ItemsQueryResultBuilder {
    pub fn with_items(
        user: &db::User,
        device: &auth::Device,
        media: Vec<db::Media>,
        total_count: i64,
    ) -> Self {
        Self {
            items: ItemsSource::Raw(media),
            total_count,
            user: user.clone(),
            device: device.clone(),
            apply_permissions: false,
            hide_sources: false,
            mixed_collection_type: None,
            fields: None,
            titles: HashMap::new(),
        }
    }

    pub fn with_dtos(
        user: &db::User,
        device: &auth::Device,
        dtos: Vec<api::BaseItemDto>,
        total_count: i64,
    ) -> Self {
        Self {
            items: ItemsSource::Dtos(dtos),
            total_count,
            user: user.clone(),
            device: device.clone(),
            apply_permissions: false,
            hide_sources: false,
            mixed_collection_type: None,
            fields: None,
            titles: HashMap::new(),
        }
    }

    pub fn with_permissions(mut self) -> Self {
        self.apply_permissions = true;
        self
    }

    /// Fill `run_time_ticks` for Playlist rows in the payload before DTO
    /// serialization. Playlists carry no runtime of their own in Remux;
    /// Jellyfin clients expect the summed runtime of the member items.
    /// Also fills Album rows from their child tracks.
    pub async fn preload_playlist_runtimes(mut self, db: &sqlx::SqlitePool) -> Self {
        if let ItemsSource::Raw(ref mut media) = self.items {
            db::Media::preload_playlist_runtimes(db, media).await;
        }
        self
    }

    pub fn with_client_patches(mut self) -> Self {
        let client = self
            .device
            .jellyfin_client();
        self.hide_sources = client.hide_sources();
        self.mixed_collection_type = client.mixed_collection_type();
        self
    }

    pub fn with_fields(mut self, fields: Option<Vec<api::ItemFields>>) -> Self {
        self.fields = fields;
        self
    }

    /// Titles the reader sees for remote stubs, as a remote search gives them.
    fn with_titles(mut self, titles: HashMap<Uuid, String>) -> Self {
        self.titles = titles;
        self
    }

    /// Raw items come out in the session user's metadata language.
    pub async fn build(self, db: &sqlx::SqlitePool) -> ItemsQueryResult {
        let fields = self
            .fields
            .as_deref();
        let translations = match &self.items {
            ItemsSource::Raw(media) => {
                let translations = self
                    .user
                    .translations(db, media)
                    .await;
                if self
                    .titles
                    .is_empty()
                {
                    translations
                } else {
                    translations.with_titles(self.titles)
                }
            }
            ItemsSource::Dtos(_) => db::Translations::none(),
        };
        let mut items: Vec<api::BaseItemDto> = match self.items {
            ItemsSource::Raw(media) => media
                .into_iter()
                .map(|m| {
                    let mut dto = api::db_media_to_item_for_list(
                        m,
                        self.hide_sources,
                        fields,
                        &translations,
                    );
                    if self.apply_permissions {
                        apply_permissions(&mut dto, &self.user);
                    }
                    dto
                })
                .collect(),
            ItemsSource::Dtos(dtos) => {
                if self.apply_permissions {
                    dtos.into_iter()
                        .map(|mut dto| {
                            apply_permissions(&mut dto, &self.user);
                            dto
                        })
                        .collect()
                } else {
                    dtos
                }
            }
        };
        for item in &mut items {
            if item.collection_type == Some(api::CollectionType::Mixed) {
                item.collection_type = self
                    .mixed_collection_type
                    .clone();
            }
        }
        ItemsQueryResult {
            items,
            total_count: self.total_count,
            fields: self.fields,
        }
    }
}

/// Lists include Jellyfin's basic fields by default, plus only the requested
/// `ItemFields`. Detail endpoints continue to serialize the full DTO.
fn item_to_list_value(
    item: &api::BaseItemDto,
    fields: Option<&[api::ItemFields]>,
) -> serde_json::Value {
    use api::ItemFields as F;
    let includes = |field| fields.is_some_and(|fields| fields.contains(&field));
    let mut value = serde_json::to_value(item).unwrap_or_default();
    let Some(object) = value.as_object_mut() else {
        return value;
    };

    for (field, names) in [
        (F::ExternalUrls, &["ExternalUrls"][..]),
        (F::Genres, &["Genres", "GenreItems"][..]),
        (F::MediaSources, &["MediaSources"][..]),
        (F::Overview, &["Overview"][..]),
        (F::Path, &["Path"][..]),
        (F::People, &["People"][..]),
        (F::ProductionLocations, &["ProductionLocations"][..]),
        (F::ProviderIds, &["ProviderIds"][..]),
        (F::Studios, &["Studios"][..]),
        (F::Taglines, &["Taglines"][..]),
        (F::Tags, &["Tags"][..]),
    ] {
        if !includes(field) {
            for name in names {
                object.remove(*name);
            }
        }
    }
    value
}

/// `GET /api/danmu/{item_id}/raw` — danmu not supported; return 404 so clients don't get SPA HTML.
#[get("/api/danmu/{item_id}/raw")]
pub async fn get_danmu_raw(
    _session: crate::db::auth::AuthSession,
    Path(_item_id): Path<String>,
) -> impl IntoResponse {
    StatusCode::NOT_FOUND
}

/// Per-kind cap on how many remote/local search results to request — a plain
/// `limit` is tuned for browsing a single kind, so a search fanning out
/// across many kinds at once would otherwise ask each one for the full
/// (typically page-sized) limit.
fn kind_limit(kind: &db::MediaKind, limit: usize) -> usize {
    match kind {
        db::MediaKind::Track => limit.min(1000),
        db::MediaKind::Artist | db::MediaKind::Album => limit.min(10),
        db::MediaKind::Person => limit.min(20),
        _ => limit,
    }
}

/// Whether a search for `kind` may be dispatched to a remote addon, or must
/// stay local-only.
fn is_remote_enabled(cfg: &api::ServerConfiguration, kind: &db::MediaKind) -> bool {
    match &cfg.search_remote_enabled {
        // IPTV/EPG content (channels and their program listings) is always
        // local-only: there's no remote addon concept of searching "for a
        // program," and dispatching one wastes a round trip at best, errors
        // at worst.
        None => !matches!(kind, db::MediaKind::TvChannel | db::MediaKind::TvProgram),
        Some(list) => list.contains(&kind.to_string()),
    }
}

/// How well an item's title matches the search query, best first: exact,
/// prefix, every word present, then anything else (a typo, or a title the
/// provider matched some other way).
///
/// Every title counts: the item's title and original title, `server_title`
/// (its title in the server language when the reader's differs) and
/// `stored`, the best match among the titles the library holds for it in any
/// language. Case, accents, punctuation and a leading article don't matter.
fn search_title_match_tier(
    query: &str,
    item: &api::BaseItemDto,
    server_title: Option<&str>,
    stored: Option<MatchTier>,
) -> usize {
    let titles = [
        item.name
            .as_deref(),
        item.original_title
            .as_deref(),
        server_title,
    ];
    let best = titles
        .into_iter()
        .flatten()
        .filter_map(|t| match_title(query, t).map(|(tier, _)| tier))
        .chain(stored)
        .min();
    match best {
        Some(MatchTier::Exact) => 0,
        Some(MatchTier::Prefix) => 1,
        Some(MatchTier::AllTokens) => 2,
        Some(MatchTier::Fuzzy) | None => 3,
    }
}

/// The library's title matches to list besides the providers' results, in
/// order: those not listed already, typo matches only when the providers and
/// the library found fewer than `SEARCH_FEW_RESULTS` closer ones.
fn library_search_extras(
    query: &str,
    listed: &[Vec<(api::BaseItemDto, String)>],
    library: &[db::title_search::LibraryTitleMatch],
    stored: &HashMap<Uuid, MatchTier>,
) -> Vec<Uuid> {
    let listed_ids: std::collections::HashSet<Uuid> = listed
        .iter()
        .flatten()
        .map(|(item, _)| item.id)
        .collect();
    let close_listed = listed
        .iter()
        .flatten()
        .filter(|(item, server_title)| {
            search_title_match_tier(
                query,
                item,
                Some(server_title),
                stored
                    .get(&item.id)
                    .copied(),
            ) < 3
        })
        .count();
    let unlisted: Vec<_> = library
        .iter()
        .filter(|m| !listed_ids.contains(&m.media_id))
        .collect();
    // Titles merely starting with a short query ("Here", "Hero" for "her")
    // are an arbitrary slice of hundreds, so for those only exact and
    // all-word matches are always listed.
    let short = db::title_search::is_short_query(query);
    let always = |tier: MatchTier| match tier {
        MatchTier::Exact | MatchTier::AllTokens => true,
        MatchTier::Prefix => !short,
        MatchTier::Fuzzy => false,
    };
    let close = close_listed
        + unlisted
            .iter()
            .filter(|m| always(m.tier))
            .count();
    unlisted
        .into_iter()
        .filter(|m| always(m.tier) || close < crate::addons::SEARCH_FEW_RESULTS)
        .map(|m| m.media_id)
        .collect()
}

/// Merge the per-kind search results into one relevance-ordered list.
///
/// Each input list is already in its source's own order (TMDB ranks within a
/// kind by popularity, library matches come by similarity then popularity),
/// so that order is kept. Items are grouped by title match tier (see
/// `search_title_match_tier`) and within a tier the lists are interleaved
/// round-robin. Appending the lists one kind after another put every movie
/// before the first series, which hid an exact series match (e.g. "Columbo")
/// behind a page of loosely matching movies. Each item comes with its
/// server-language title, which also counts for its tier, as do the
/// library's stored titles for it in `stored`.
fn rank_remote_search_results(
    query: &str,
    per_kind: Vec<Vec<(api::BaseItemDto, String)>>,
    stored: &HashMap<Uuid, MatchTier>,
) -> Vec<api::BaseItemDto> {
    let mut tiers: [Vec<std::collections::VecDeque<api::BaseItemDto>>; 4] =
        Default::default();
    for list in per_kind {
        let mut buckets: [std::collections::VecDeque<api::BaseItemDto>; 4] =
            Default::default();
        for (item, server_title) in list {
            let tier = search_title_match_tier(
                query,
                &item,
                Some(&server_title),
                stored
                    .get(&item.id)
                    .copied(),
            );
            buckets[tier].push_back(item);
        }
        for (tier, bucket) in buckets
            .into_iter()
            .enumerate()
        {
            if !bucket.is_empty() {
                tiers[tier].push(bucket);
            }
        }
    }

    let mut out = vec![];
    for mut lists in tiers {
        // Round-robin across kinds until every list in this tier is drained.
        while !lists.is_empty() {
            lists.retain_mut(|l| {
                if let Some(item) = l.pop_front() {
                    out.push(item);
                }
                !l.is_empty()
            });
        }
    }
    out
}

/// Episodes are navigated through their series and season containers rather
/// than being useful top-level search results. Keep them out of every search
/// path, including `local:` searches that bypass the remote-search fan-out.
fn exclude_episodes_from_search(q: &mut api::GetItemsQuery) {
    if q.search_term
        .is_none()
    {
        return;
    }

    if let Some(include_types) = &mut q.include_item_types {
        include_types.retain(|kind| *kind != api::MediaType::Episode);
    }

    let exclude_types = q
        .exclude_item_types
        .get_or_insert_with(Vec::new);
    if !exclude_types.contains(&api::MediaType::Episode) {
        exclude_types.push(api::MediaType::Episode);
    }
}

/// Search results: singles/EPs belong under Tracks, not surfaced as Albums
/// (Deezer `album_kind`). Applies to both live addon results and library hits.
pub async fn get_items(
    state: AppState,
    user: &db::User,
    device: &auth::Device,
    mut q: api::GetItemsQuery,
    want_count: bool,
) -> Result<ItemsQueryResultBuilder> {
    exclude_episodes_from_search(&mut q);
    // User data and user-state filters are always the listed user's.
    q.user_id = Some(user.id);
    if !want_count {
        q.enable_total_record_count = Some(false);
    }
    // Used only by pre-converting paths (search, playlist) that use with_dtos().
    // Raw-media paths delegate hide_sources to with_client_patches() on the builder.
    let client = device.jellyfin_client();
    let hide_sources = client.hide_sources();
    let metadata_language = user
        .metadata_language(
            &state
                .ctx
                .db,
        )
        .await;

    let parent = if let Some(parent_id) = q
        .parent_id
        .clone()
    {
        let resolved = MediaResolveService::resolve_item(parent_id, &state.ctx).await?;
        if let Some(ref m) = resolved {
            if m.id != parent_id {
                q.parent_id = Some(m.id);
            }
        }
        resolved
    } else {
        None
    };

    // Promoted media libraries are collection rows, but their BoxSets are
    // independent collection records rather than children of the library.
    // Shape the Collections-tab request into an ordinary BoxSet query here,
    // rather than passing the library into the collection-browse code below.
    let library_boxset_collection_media_kinds = parent
        .as_ref()
        .filter(|p| {
            p.kind == db::MediaKind::Collection
                && p.promoted
                && !p.is_group_container()
                && q.recursive
                // Only a BoxSet-only request (the Collections tab). One that
                // also asks for other types (`Movie,BoxSet`) keeps the
                // library's normal browse, which returns those types too.
                && q.include_item_types
                    .as_deref()
                    .is_some_and(|types| types == [api::MediaType::BoxSet])
        })
        .and_then(|p| match p.collection_media_kind {
            Some(db::CollectionMediaKind::Movie) => Some(vec![
                db::CollectionMediaKind::Movie,
                db::CollectionMediaKind::Mixed,
            ]),
            Some(db::CollectionMediaKind::Series) => Some(vec![
                db::CollectionMediaKind::Series,
                db::CollectionMediaKind::Mixed,
            ]),
            Some(db::CollectionMediaKind::Mixed) => Some(vec![
                db::CollectionMediaKind::Movie,
                db::CollectionMediaKind::Series,
                db::CollectionMediaKind::Mixed,
            ]),
            // Music, Playlist and undeclared libraries can't hold BoxSets. Keep
            // them on the BoxSet-query path with a kind filter that matches
            // nothing, rather than letting them fall through to the
            // collection-browse code below: that path treats the library as a
            // collection and answers with the library's own members instead of
            // BoxSets (and used to panic for manual libraries).
            _ => Some(Vec::new()),
        });
    let library_boxset_query = library_boxset_collection_media_kinds.is_some();
    let parent = if library_boxset_query {
        q.promoted = Some(false);
        q.parent_id = None;
        q.include_item_types = Some(vec![api::MediaType::BoxSet]);
        None
    } else {
        parent
    };

    // A genre listing, in a whole Movies or Shows library or across the
    // server, continues past the library with remote titles, like a person's
    // page. Decided on the client's own query: when it leaves the order to
    // the library, the library's default sort replaces it just below.
    let library_order = client.is_default_sort(&q)
        && parent
            .as_ref()
            .and_then(|p| {
                p.collection_default_sort
                    .as_ref()
            })
            .is_some_and(|s| !s.is_empty());
    let genre_listing = genre_listing_query(&q, parent.as_ref(), library_order);

    // Apply the collection's default sort override when the client sends no sort
    // preference or its built-in default sort (treated as "no preference").
    if let Some(ref p) = parent {
        if let Some(ref default_sort) = p.collection_default_sort {
            if !default_sort.is_empty() {
                if client.is_default_sort(&q) {
                    q.sort_by = Some(default_sort.clone());
                    q.sort_order = p
                        .collection_default_sort_order
                        .clone();
                }
            }
        }
    }

    let server_config = db::Settings::get_config_or_default(
        &state
            .ctx
            .db,
    )
    .await;
    let _show_ungrouped = server_config
        .stream_groups_show_ungrouped
        .unwrap_or(true);

    let search = q
        .search_term
        .clone();
    let skip = q
        .start_index
        .unwrap_or(0) as u32;

    // "local:" prefix bypasses AIO and falls through to the DB query path below,
    // enabling local title-contains search for any media kind (Genre, Studio, Person, …).
    if let Some(local_term) = search
        .as_deref()
        .and_then(|s| s.strip_prefix("local:"))
    {
        q.search_term = Some(local_term.to_string());
    } else if search.is_some()
        || parent
            .clone()
            .map_or(false, |p| p.kind == db::MediaKind::Collection)
    {
        let types = q.get_requested_item_types();
        let raw_types = q
            .include_item_types
            .as_deref()
            .unwrap_or(&[]);
        let cfg = server_config.clone();

        if let Some(ref s) = search {
            let limit = q
                .limit
                .unwrap_or(250) as usize;
            let fetch_limit = (skip as usize).saturating_add(limit);

            // Requested kinds: explicit from the client, or fall back to the computed
            // defaults (Movie + Series + Episode with exclude_item_types already applied).
            let requested_kinds: Vec<db::MediaKind> = if raw_types.is_empty() {
                types
                    .iter()
                    .filter_map(|t| db::MediaKind::try_from(t.clone()).ok())
                    .collect()
            } else {
                let exclude = q
                    .exclude_item_types
                    .as_deref()
                    .unwrap_or(&[]);
                raw_types
                    .iter()
                    .filter(|t| !exclude.contains(t))
                    .filter_map(|t| db::MediaKind::try_from(t.clone()).ok())
                    .collect()
            };

            let (mut remote_kinds, mut local_kinds): (Vec<_>, Vec<_>) = requested_kinds
                .into_iter()
                .partition(|k| is_remote_enabled(&cfg, k));

            let user_remote_enabled = user
                .policy
                .as_ref()
                .map(|p| p.enable_remote_search)
                .unwrap_or(true);
            if !user_remote_enabled {
                local_kinds.extend(remote_kinds.drain(..));
            }

            let search_start = std::time::Instant::now();

            // Remote: all in parallel.
            let remote_futs: Vec<_> = remote_kinds
                .iter()
                .map(|k| {
                    state
                        .ctx
                        .addons
                        .search(
                            k,
                            s,
                            kind_limit(k, fetch_limit),
                            &state.ctx,
                            Some(user.id),
                            metadata_language.as_ref(),
                        )
                })
                .collect();
            let remote_results = futures::future::join_all(remote_futs).await;

            // One list per remote kind, each in the addon's own relevance order.
            let mut remote_lists: Vec<Vec<(api::BaseItemDto, String)>> = vec![];
            let mut debug_counts: Vec<(String, usize)> = vec![];

            for (kind, result) in remote_kinds
                .iter()
                .zip(remote_results)
            {
                match result {
                    Ok((results, titles)) => {
                        let translations = db::Translations::load(
                            &state
                                .ctx
                                .db,
                            metadata_language.as_ref(),
                            &results,
                        )
                        .await
                        .with_titles(titles);
                        // A result that isn't stored was never added, so it
                        // has no date added. Its in-memory row is dated with
                        // the request time, new on every search, which sorts it
                        // ahead of every stored title by date added.
                        let ids: Vec<Uuid> = results
                            .iter()
                            .map(|m| m.id)
                            .collect();
                        let stored = db::Media::stored_ids(
                            &state
                                .ctx
                                .db,
                            &ids,
                        )
                        .await
                        .unwrap_or_else(|e| {
                            warn!(error = %e, "get_items: stored search results lookup failed");
                            ids.iter()
                                .copied()
                                .collect()
                        });
                        let items: Vec<_> = results
                            .into_iter()
                            .map(|m| {
                                let server_title = m
                                    .title
                                    .clone();
                                let is_stored = stored.contains(&m.id);
                                let mut item = api::db_media_to_item(
                                    m,
                                    hide_sources,
                                    &translations,
                                );
                                if !is_stored {
                                    item.date_created = None;
                                }
                                (item, server_title)
                            })
                            .filter(|(item, _)| {
                                q.media_types
                                    .as_ref()
                                    .map_or(true, |mt| mt.contains(&item.media_type))
                            })
                            .collect();
                        debug_counts.push((kind.to_string(), items.len()));
                        remote_lists.push(items);
                    }
                    Err(e) => {
                        warn!(error = %e, ?kind, "get_items: remote search failed");
                        debug_counts.push((kind.to_string(), 0));
                    }
                }
            }

            // Merge the per-kind lists by title relevance instead of stacking one kind
            // after another, so an exact series match is not buried under every movie
            // whose title merely contains the query.
            // Library: the stored movie and series titles in every language,
            // typos included. It's local, so it costs no provider calls. It
            // lifts an item a provider matched under another language's title
            // ("El Padrino" on an English server) and adds stored titles the
            // providers missed: exact, prefix and all-word matches always,
            // typo matches only when everything else found few.
            let title_kinds: Vec<db::MediaKind> = remote_kinds
                .iter()
                .chain(local_kinds.iter())
                .filter(|k| matches!(k, db::MediaKind::Movie | db::MediaKind::Series))
                .cloned()
                .collect();
            let library_matches = if title_kinds.is_empty() {
                vec![]
            } else {
                db::title_search::library_title_matches(
                    &state
                        .ctx
                        .db,
                    s,
                    &title_kinds,
                    fetch_limit,
                )
                .await
                .unwrap_or_else(|e| {
                    warn!(error = %e, "get_items: library title search failed");
                    vec![]
                })
            };
            let stored: HashMap<Uuid, MatchTier> = library_matches
                .iter()
                .map(|m| (m.media_id, m.tier))
                .collect();
            let extra_ids =
                library_search_extras(s, &remote_lists, &library_matches, &stored);
            if !extra_ids.is_empty() {
                let mut library_q = q.clone();
                library_q.search_term = None;
                library_q.ids = Some(extra_ids.clone());
                library_q.include_item_types = Some(
                    title_kinds
                        .iter()
                        .map(|k| {
                            k.clone()
                                .into()
                        })
                        .collect(),
                );
                library_q.parent_id = None;
                library_q.start_index = None;
                library_q.limit = Some(extra_ids.len() as u32);
                match db::Media::get_by_jellyfin_filter(
                    &state
                        .ctx
                        .db,
                    &library_q,
                    false,
                    Some(user),
                    Some(&server_config),
                    None,
                    None,
                    None,
                )
                .await
                {
                    Ok(r) => {
                        let translations = user
                            .translations(
                                &state
                                    .ctx
                                    .db,
                                &r.records,
                            )
                            .await;
                        let mut by_id: HashMap<Uuid, db::Media> = r
                            .records
                            .into_iter()
                            .map(|m| (m.id, m))
                            .collect();
                        let items: Vec<_> = extra_ids
                            .iter()
                            .filter_map(|id| by_id.remove(id))
                            .map(|m| {
                                let server_title = m
                                    .title
                                    .clone();
                                (
                                    api::db_media_to_item(
                                        m,
                                        hide_sources,
                                        &translations,
                                    ),
                                    server_title,
                                )
                            })
                            .filter(|(item, _)| {
                                q.media_types
                                    .as_ref()
                                    .map_or(true, |mt| mt.contains(&item.media_type))
                            })
                            .collect();
                        debug_counts.push(("library".to_string(), items.len()));
                        remote_lists.push(items);
                    }
                    Err(e) => {
                        warn!(error = %e, "get_items: library title search failed")
                    }
                }
            }

            let mut all_items = rank_remote_search_results(s, remote_lists, &stored);

            // Local: single DB query for all local kinds combined.
            if !local_kinds.is_empty() {
                let local_types: Vec<api::MediaType> = local_kinds
                    .iter()
                    .map(|k| {
                        k.clone()
                            .into()
                    })
                    .collect();
                let mut local_q = q.clone();
                local_q.search_term = Some(s.clone());
                local_q.include_item_types = Some(local_types);
                local_q.parent_id = None;
                local_q.start_index = None;
                local_q.limit = Some(fetch_limit.min(u32::MAX as usize) as u32);
                match db::Media::get_by_jellyfin_filter(
                    &state
                        .ctx
                        .db,
                    &local_q,
                    false,
                    Some(user),
                    Some(&server_config),
                    None,
                    None,
                    // A search in a library's Collections tab keeps to the
                    // library's kind of BoxSets.
                    library_boxset_collection_media_kinds.as_deref(),
                )
                .await
                {
                    Ok(r) => {
                        debug_counts.push((
                            "local".to_string(),
                            r.records
                                .len(),
                        ));
                        let translations = user
                            .translations(
                                &state
                                    .ctx
                                    .db,
                                &r.records,
                            )
                            .await;
                        all_items.extend(
                            r.records
                                .into_iter()
                                .map(|m| {
                                    api::db_media_to_item(
                                        m,
                                        hide_sources,
                                        &translations,
                                    )
                                }),
                        );
                    }
                    Err(e) => warn!(error = %e, "get_items: local search failed"),
                }
            }

            debug!(
                query = %s,
                counts = %debug_counts.iter().map(|(l, n)| format!("{l}={n}")).collect::<Vec<_>>().join(" "),
                elapsed_ms = search_start.elapsed().as_millis(),
                "search"
            );

            // The library lookups above can list an item twice.
            let mut seen = std::collections::HashSet::new();
            all_items.retain(|item| seen.insert(item.id));

            let total_count = all_items.len() as i64;
            let paged_items = all_items
                .into_iter()
                .skip(skip as usize)
                .take(limit)
                .collect();

            return Ok(ItemsQueryResultBuilder::with_dtos(
                user,
                device,
                paged_items,
                total_count,
            )
            .with_fields(
                q.fields
                    .clone(),
            ));
        }
    }

    // if q.filters.is_some() {
    //     return Ok(ItemsQueryResult {
    //         items: vec![],
    //         total_count: 0,
    //     });
    // }

    //let manifest = aio.get_manifest().await?;

    if let Some(parent) = &parent {
        // playlist browse
        if parent.kind == db::MediaKind::Playlist {
            // The same check as `GET /Playlists/{id}/Items`: another user's
            // private playlist is not readable by its id.
            crate::api::playlists::require_playlist_read(parent, user)?;
            if let Some(watchlist) =
                crate::api::playlists::WatchlistPlaylist::of(parent)
            {
                let (items, total) = watchlist
                    .items(&state, user, device, q.clone(), hide_sources)
                    .await?;
                return Ok(ItemsQueryResultBuilder::with_dtos(
                    user, device, items, total,
                )
                .with_fields(
                    q.fields
                        .clone(),
                ));
            }
            let relations = db::MediaRelation::get_playlist_items(
                &state
                    .ctx
                    .db,
                &parent.id,
            )
            .await?;
            let total = relations.len() as i64;
            let start = q
                .start_index
                .unwrap_or(0) as usize;
            let remaining = relations
                .len()
                .saturating_sub(start);
            // Jellyfin returns the whole playlist unless the client sets a limit.
            let limit = q
                .limit
                .filter(|l| *l != api::DEFAULT_ITEMS_LIMIT);
            let slice = match limit {
                Some(limit) => {
                    &relations[start.min(relations.len())..]
                        [..(limit as usize).min(remaining)]
                }
                None => &relations[start.min(relations.len())..],
            };
            let item_ids: Vec<Uuid> = slice
                .iter()
                .map(|r| r.right_media_id)
                .collect();
            let mut items = Vec::with_capacity(slice.len());
            if !item_ids.is_empty() {
                let rows = db::Media::get_by_ids(
                    &state
                        .ctx
                        .db,
                    &item_ids,
                )
                .await?;
                let translations = user
                    .translations(
                        &state
                            .ctx
                            .db,
                        &rows,
                    )
                    .await;
                let mut by_id: std::collections::HashMap<Uuid, db::Media> = rows
                    .into_iter()
                    .map(|m| (m.id, m))
                    .collect();
                for rel in slice {
                    if let Some(media) = by_id.remove(&rel.right_media_id) {
                        let mut dto =
                            api::db_media_to_item(media, hide_sources, &translations);
                        dto.playlist_item_id = Some(
                            rel.relation_id
                                .to_string(),
                        );
                        items.push(dto);
                    }
                }
            }
            return Ok(
                ItemsQueryResultBuilder::with_dtos(user, device, items, total)
                    .with_fields(
                        q.fields
                            .clone(),
                    ),
            );
        }

        // collection browse
        if parent.kind == db::MediaKind::Collection && !library_boxset_query {
            // Manual group container browse.
            if parent.is_group_container()
                && parent.collection_kind == Some(db::CollectionKind::Manual)
            {
                q.parent_id = Some(parent.id);
                q.include_item_types = Some(vec![api::MediaType::BoxSet]);
                q.include_childless = Some(true);
                let result = db::Media::get_by_jellyfin_filter(
                    &state
                        .ctx
                        .db,
                    &q,
                    true,
                    Some(user),
                    Some(&server_config),
                    None,
                    None,
                    None,
                )
                .await?;
                return Ok(ItemsQueryResultBuilder::with_items(
                    user,
                    device,
                    result.records,
                    result.total_count as i64,
                )
                .with_fields(
                    q.fields
                        .clone(),
                ));
            }

            // Smart group container browse.
            if parent.is_group_container()
                && parent.collection_kind == Some(db::CollectionKind::Smart)
            {
                q.promoted = Some(false);
                q.parent_id = None;
                q.include_item_types = Some(vec![api::MediaType::BoxSet]);
                q.include_childless = Some(true);
                let smart_filter = parent.parse_smart_filter();
                let result = db::Media::get_by_jellyfin_filter(
                    &state
                        .ctx
                        .db,
                    &q,
                    true,
                    Some(user),
                    Some(&server_config),
                    smart_filter,
                    None,
                    None,
                )
                .await?;
                return Ok(ItemsQueryResultBuilder::with_items(
                    user,
                    device,
                    result.records,
                    result.total_count as i64,
                )
                .with_fields(
                    q.fields
                        .clone(),
                ));
            }

            // Manual collections: use media_relations JOIN via the pre-fetched parent.
            if parent.collection_kind == Some(db::CollectionKind::Manual) {
                let result = db::Media::get_by_jellyfin_filter(
                    &state
                        .ctx
                        .db,
                    &q,
                    true,
                    Some(user),
                    Some(&server_config),
                    None,
                    Some(&parent),
                    None,
                )
                .await?;
                return Ok(ItemsQueryResultBuilder::with_items(
                    user,
                    device,
                    result.records,
                    result.total_count as i64,
                )
                .with_fields(
                    q.fields
                        .clone(),
                ));
            }

            // Smart collections: items float freely (no parent_id constraint).
            q.parent_id = None;

            // (A smart collection of kind `Collection` is handled above.)
            let media_kind_filter = if let Some(kind) = parent
                .collection_media_kind
                .as_ref()
            {
                kind.media_kinds()
            } else {
                vec![db::MediaKind::Movie, db::MediaKind::Series]
            };

            q.include_item_types = Some({
                let collection_types: Vec<api::MediaType> = media_kind_filter
                    .iter()
                    .map(|k| {
                        k.clone()
                            .into()
                    })
                    .collect();
                // Respect the client's IncludeItemTypes filter if provided,
                // but constrain it to what this collection actually holds.
                // When Recursive=true, expand the allowed set to include descendant
                // types: a Series collection also permits Season and Episode.
                // This lets child-type queries (Episode under Shows) through while
                // still blocking unrelated types (Movie under Shows). get_by_filter
                // then scopes descendants to the correct series via a grandparent
                // subquery on the smart filter rules.
                let allowed_types: Vec<api::MediaType> = if q.recursive {
                    let mut expanded = collection_types.clone();
                    if expanded.contains(&api::MediaType::Series) {
                        expanded.push(api::MediaType::Season);
                        expanded.push(api::MediaType::Episode);
                    }
                    expanded
                } else {
                    collection_types.clone()
                };
                if let Some(requested) = &q.include_item_types {
                    let intersection: Vec<_> = requested
                        .iter()
                        .filter(|t| allowed_types.contains(t))
                        .cloned()
                        .collect();
                    if intersection.is_empty() {
                        // A library of episodes is listed whatever item types
                        // the client asks for: a client browsing it as a TV
                        // library asks for series, which would leave it empty.
                        if parent.collection_media_kind
                            == Some(db::CollectionMediaKind::Episode)
                        {
                            collection_types
                        } else {
                            vec![]
                        }
                    } else {
                        intersection
                    }
                } else {
                    collection_types
                }
            });

            if q.limit
                .is_none()
            {
                q.limit = Some(250);
            }

            // Smart collection: extract stored filter rules so they are applied
            // alongside the Jellyfin query (sort, pagination, user-state, etc.).
            let smart_filter =
                if matches!(parent.collection_kind, Some(db::CollectionKind::Smart)) {
                    parent.parse_smart_filter()
                } else {
                    None
                };

            let lists_upcoming = smart_filter.is_some_and(|f| f.requires_upcoming());
            // Soonest first, unless the collection or the client chose an order.
            if lists_upcoming
                && parent
                    .collection_default_sort
                    .as_ref()
                    .is_none_or(|s| s.is_empty())
                && client.is_default_sort(&q)
            {
                q.sort_by = Some(vec![api::ItemSortBy::DigitalReleaseDate]);
                q.sort_order = Some(vec![api::SortOrder::Ascending]);
            }
            // Best match first, unless the collection or the client chose an
            // order.
            if smart_filter.is_some_and(|f| {
                f.for_you_rule()
                    .is_some()
            }) && !lists_upcoming
                && parent
                    .collection_default_sort
                    .as_ref()
                    .is_none_or(|s| s.is_empty())
                && client.is_default_sort(&q)
            {
                q.sort_by = Some(vec![api::ItemSortBy::SimilarityScore]);
                q.sort_order = Some(vec![api::SortOrder::Ascending]);
            }

            let mut result = db::Media::get_by_jellyfin_filter(
                &state
                    .ctx
                    .db,
                &q,
                q.enable_total_record_count
                    .unwrap_or(true),
                Some(user),
                Some(&server_config),
                smart_filter,
                Some(&parent),
                None,
            )
            .await?;

            // A genre listing: after the library's titles, the genre's other
            // titles as remote items, as a person's page lists theirs.
            if let Some(listing) = &genre_listing {
                continue_genre_listing(
                    &state,
                    user,
                    &server_config,
                    &q,
                    listing,
                    &mut result,
                )
                .await;
            }

            if lists_upcoming {
                let now = chrono::Utc::now().naive_utc();
                for media in &mut result.records {
                    if let Some(date) = media
                        .digital_released_at
                        .or(media.released_at)
                    {
                        media.title = format!(
                            "{} · {}",
                            media.title,
                            // Calendar days: a time-of-day must not turn tomorrow into today.
                            countdown_label((date.date() - now.date()).num_days())
                        );
                    }
                }
            }

            return Ok(ItemsQueryResultBuilder::with_items(
                user,
                device,
                result.records,
                result.total_count as i64,
            )
            .with_fields(
                q.fields
                    .clone(),
            ));
        }

        //  }
    }
    // Map season_id → parent_id if parent_id not already set
    if q.season_id
        .is_some()
        && q.parent_id
            .is_none()
    {
        q.parent_id = q
            .season_id
            .take();
    }

    // A person's page lists their remote titles after the library ones, so it
    // needs the library count to place them even when no total was asked for.
    let want_total = q
        .enable_total_record_count
        .unwrap_or(true)
        || person_filmography_query(&q).is_some();
    let mut result = db::Media::get_by_jellyfin_filter(
        &state
            .ctx
            .db,
        &q,
        want_total,
        Some(user),
        Some(&server_config),
        None,
        parent.as_ref(),
        library_boxset_collection_media_kinds.as_deref(),
    )
    .await?;

    // If result is empty, a parent/artist tree may still be mid-persist. Collect all candidate
    // IDs from the query and wait on whichever has (or needs) a persist lock, then retry once.
    if result
        .records
        .is_empty()
    {
        let candidates: Vec<Uuid> = q
            .parent_id
            .iter()
            .chain(
                q.artist_ids
                    .as_deref()
                    .unwrap_or(&[]),
            )
            .chain(
                q.album_artist_ids
                    .as_deref()
                    .unwrap_or(&[]),
            )
            .chain(
                q.contributing_artist_ids
                    .as_deref()
                    .unwrap_or(&[]),
            )
            .copied()
            .collect();

        if MediaResolveService::wait_for_persist(&candidates, &state.ctx).await? {
            result = db::Media::get_by_jellyfin_filter(
                &state
                    .ctx
                    .db,
                &q,
                want_total,
                Some(user),
                Some(&server_config),
                None,
                parent.as_ref(),
                library_boxset_collection_media_kinds.as_deref(),
            )
            .await?;
        }
    }

    // A person's page: after their titles in the library, the rest of their
    // filmography as remote items, the same as remote search results.
    let mut remote_titles = HashMap::new();
    if let Some(person_id) = person_filmography_query(&q) {
        let local_on_page = result
            .records
            .len();
        let start = q
            .start_index
            .unwrap_or(0) as usize;
        let limit = q
            .limit
            .map(|l| l as usize);
        let local_total = result.total_count;
        let (remote, titles) =
            remote_person_credits(&state, user, &q, &server_config, person_id).await;
        remote_titles = titles;
        result.total_count += remote.len();
        let page: Vec<db::Media> =
            remote_credits_page(remote, start, limit, local_total, local_on_page)
                .collect();
        // Only the listed stubs can be opened from this page.
        crate::addons::stash_remote_stubs(&state.ctx, &page);
        result
            .records
            .extend(page);
    }

    // A genre across the server (no library): the same as in a library.
    if let Some(listing) = &genre_listing {
        continue_genre_listing(&state, user, &server_config, &q, listing, &mut result)
            .await;
    }

    // handle details request
    if let Some(ids) = &q.ids {
        if ids.len() == 1 && !q.strict_item_filters {
            let media = item_for_user(
                state,
                user,
                device,
                ids[0],
                q.fields
                    .as_deref(),
                fields_want_sources(
                    q.fields
                        .as_deref(),
                ),
            )
            .await?;
            if let Some(media) = media {
                return Ok(ItemsQueryResultBuilder::with_dtos(
                    user,
                    device,
                    vec![media],
                    1,
                )
                .with_fields(
                    q.fields
                        .clone(),
                ));
            }
        }
    }

    Ok(ItemsQueryResultBuilder::with_items(
        user,
        device,
        result.records,
        result.total_count as i64,
    )
    .with_fields(
        q.fields
            .clone(),
    )
    .with_titles(remote_titles))
}

/// The person whose titles `q` lists, when it is a plain filmography request:
/// one person, and otherwise only the kinds, paging, sort and display
/// options. Any other parameter is a filter remote titles can't answer, so
/// this is an allow-list: a filter added later is never answered by mistake.
fn person_filmography_query(q: &api::GetItemsQuery) -> Option<Uuid> {
    let [person_id] = q
        .person_ids
        .as_deref()?
    else {
        return None;
    };
    let rest = api::GetItemsQuery {
        person_ids: None,
        include_item_types: None,
        exclude_item_types: None,
        sort_by: None,
        sort_order: None,
        ..q.clone()
    };
    if !only_paging_and_display_left(&rest) {
        return None;
    }
    person_id
        .parse()
        .ok()
}

/// Whether `rest`, a query with the parameters a remote listing answers
/// taken out, sets nothing but the user, paging and display options. Any
/// other parameter is a filter remote titles can't answer, so this is an
/// allow-list: a filter added later is never answered by mistake.
fn only_paging_and_display_left(rest: &api::GetItemsQuery) -> bool {
    let rest = api::GetItemsQuery {
        user_id: None,
        recursive: false,
        start_index: None,
        limit: None,
        fields: None,
        enable_images: None,
        image_type_limit: None,
        enable_image_types: None,
        enable_user_data: None,
        enable_total_record_count: None,
        ..rest.clone()
    };
    // What is set, leaving out empty lists (`Genres=`, serialized as "").
    let set = |q: &api::GetItemsQuery| match serde_json::to_value(q) {
        Ok(serde_json::Value::Object(map)) => Some(
            map.into_iter()
                .filter(|(_, v)| {
                    !(v.is_null()
                        || v.as_array()
                            .is_some_and(|a| a.is_empty())
                        || v.as_str()
                            .is_some_and(str::is_empty))
                })
                .collect::<serde_json::Map<_, _>>(),
        ),
        _ => None,
    };
    // `promoted` and `strict_item_filters` are internal and not serialized.
    rest.promoted
        .is_none()
        && !rest.strict_item_filters
        && set(&rest).is_some_and(|r| Some(r) == set(&api::GetItemsQuery::default()))
}

/// A genre listing that remote titles can continue: the genre and the kinds
/// of title that continue it.
#[derive(Debug, PartialEq)]
struct GenreListing {
    genre: GenreRef,
    kinds: Vec<db::MediaKind>,
}

/// What a listing remote titles can continue is of, as a request names it:
/// a genre, by id or name, or a run of years (a decade, say), first and last
/// included.
#[derive(Debug, PartialEq)]
enum GenreRef {
    Id(Uuid),
    Name(String),
    Years(i32, i32),
}

/// Longest run of years a listing by years is continued for: a decade.
const MAX_TAIL_YEARS: i64 = 10;

/// The run of years `years` names, when it is one: consecutive years, in any
/// order, at most [`MAX_TAIL_YEARS`] of them.
fn year_run(years: &[i64]) -> Option<(i32, i32)> {
    let mut sorted = years.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let (&first, &last) = (sorted.first()?, sorted.last()?);
    let consecutive = last - first + 1 == sorted.len() as i64;
    (consecutive && sorted.len() as i64 <= MAX_TAIL_YEARS)
        .then(|| Some((i32::try_from(first).ok()?, i32::try_from(last).ok()?)))
        .flatten()
}

/// The genre listing `q` asks for, when remote titles can follow the
/// library's own as they follow a person's: one genre, by id or name, or one
/// run of years with no genre (a decade's titles), of
/// movies or shows, in a whole Movies or Shows `library` (a library holds one
/// kind, so no kinds asked for means that one) or across the server (no
/// parent); in an order remote titles listed after the library's don't break
/// (`library_order`, the library's default sort replacing the client's
/// "no preference", or [`keeps_order_for_remote_titles`]); at most the
/// unplayed filter (a played title is always stored); and otherwise only
/// paging and display options. Anything else is answered from the library
/// alone.
fn genre_listing_query(
    q: &api::GetItemsQuery,
    library: Option<&db::Media>,
    library_order: bool,
) -> Option<GenreListing> {
    let one = |list: &Option<Vec<String>>| match list.as_deref() {
        None | Some([]) => Ok(None),
        Some([one]) => Ok(Some(one.clone())),
        Some(_) => Err(()),
    };
    let years = q
        .years
        .as_deref()
        .filter(|y| !y.is_empty());
    let genre = match (one(&q.genre_ids).ok()?, one(&q.genres).ok()?, years) {
        (Some(id), None, None) => GenreRef::Id(
            id.parse()
                .ok()?,
        ),
        (None, Some(name), None) => GenreRef::Name(name),
        (None, None, Some(years)) => {
            let (first, last) = year_run(years)?;
            GenreRef::Years(first, last)
        }
        _ => return None,
    };
    let types = q
        .include_item_types
        .as_deref()
        .unwrap_or(&[]);
    let asked = |kind: &db::MediaKind| {
        let t: api::MediaType = kind
            .clone()
            .into();
        types.contains(&t)
    };
    let (kinds, in_order) = match library {
        Some(library) => {
            let kind = whole_library_kind(library)?;
            if !(types.is_empty() || asked(&kind)) {
                return None;
            }
            (
                vec![kind],
                library_order || keeps_order_for_remote_titles(q),
            )
        }
        None => (
            [db::MediaKind::Movie, db::MediaKind::Series]
                .into_iter()
                .filter(asked)
                .collect(),
            keeps_order_for_remote_titles(q),
        ),
    };
    let filters_ok = q
        .filters
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .all(|f| *f == api::ItemFilter::IsUnplayed);
    if kinds.is_empty() || !in_order || !filters_ok {
        return None;
    }
    let rest = api::GetItemsQuery {
        // Without a library, a parent narrows the listing.
        parent_id: if library.is_some() { None } else { q.parent_id },
        genre_ids: None,
        genres: None,
        years: None,
        include_item_types: None,
        filters: None,
        sort_by: None,
        sort_order: None,
        ..q.clone()
    };
    only_paging_and_display_left(&rest).then_some(GenreListing { genre, kinds })
}

/// Whether the order `q` asks for still holds with remote titles listed
/// after the library's, most popular first: the most popular or trending
/// first, or the newest added first (remote titles were never added). A
/// name, date or rating order would be broken where the library's titles
/// end.
fn keeps_order_for_remote_titles(q: &api::GetItemsQuery) -> bool {
    let descending = q
        .sort_order
        .as_deref()
        .and_then(|o| o.first())
        == Some(&api::SortOrder::Descending);
    descending
        && matches!(
            q.sort_by
                .as_deref()
                .and_then(|s| s.first()),
            Some(
                api::ItemSortBy::DateCreated
                    | api::ItemSortBy::PopularityAllTime
                    | api::ItemSortBy::PopularityDay
                    | api::ItemSortBy::PopularityWeek
                    | api::ItemSortBy::PopularityMonth
                    | api::ItemSortBy::TrendingWeek
                    | api::ItemSortBy::TrendingMonth
            )
        )
}

/// The kind of title `library` holds when it is a whole Movies or Shows
/// library: a promoted smart collection of movies or series whose rules
/// leave nothing out.
fn whole_library_kind(library: &db::Media) -> Option<db::MediaKind> {
    let unfiltered = library
        .parse_smart_filter()
        .is_none_or(|f| {
            f.groups
                .iter()
                .all(|g| {
                    g.rules
                        .is_empty()
                })
        });
    if library.kind != db::MediaKind::Collection
        || !library.promoted
        || library.collection_kind != Some(db::CollectionKind::Smart)
        || !unfiltered
    {
        return None;
    }
    match library.collection_media_kind {
        Some(db::CollectionMediaKind::Movie) => Some(db::MediaKind::Movie),
        Some(db::CollectionMediaKind::Series) => Some(db::MediaKind::Series),
        _ => None,
    }
}

/// Continues `result`, a page of a genre listing from the library, with the
/// genre's titles that aren't stored, as a person's page continues with the
/// rest of their titles. The listed stubs are held so they open.
async fn continue_genre_listing(
    state: &AppState,
    user: &db::User,
    cfg: &api::ServerConfiguration,
    q: &api::GetItemsQuery,
    listing: &GenreListing,
    result: &mut db::FilterResult<db::Media>,
) {
    let want_total = q
        .enable_total_record_count
        .unwrap_or(true);
    let local_on_page = result
        .records
        .len();
    let start = q
        .start_index
        .unwrap_or(0) as usize;
    let Some(limit) = q
        .limit
        .map(|l| l as usize)
    else {
        return;
    };
    // Without a total, only a short page shows the library ran out.
    let local_total = if want_total {
        result.total_count
    } else if local_on_page < limit {
        start + local_on_page
    } else {
        return;
    };
    let upto = (start + limit).saturating_sub(local_total);
    // With a total asked for, the first remote page is read before the
    // listing reaches it, so the total counts the remote part from the first
    // page on.
    let upto = if want_total { upto.max(1) } else { upto };
    if upto == 0 {
        return;
    }
    let remote = remote_genre_titles(state, user, cfg, listing, upto).await;
    result.total_count += remote.total;
    let page: Vec<db::Media> = remote_credits_page(
        remote.items,
        start,
        Some(limit),
        local_total,
        local_on_page,
    )
    .collect();
    crate::addons::stash_remote_stubs(&state.ctx, &page);
    result
        .records
        .extend(page);
}

/// The genre's titles that aren't stored, from the start of the remote part
/// as far as `upto`, when the user and server allow remote search for the
/// kind and the user sees everything: remote stubs can't be checked against
/// a parental rating or tag rule. Movies and shows take turns, one of each,
/// each in its own order.
async fn remote_genre_titles(
    state: &AppState,
    user: &db::User,
    cfg: &api::ServerConfiguration,
    listing: &GenreListing,
    upto: usize,
) -> crate::addons::GenreTitles {
    let unrestricted = user
        .policy
        .as_ref()
        .is_none_or(|p| {
            p.enable_remote_search
                && p.max_parental_rating
                    .is_none()
                && p.blocked_tags
                    .is_empty()
                && p.allowed_tags
                    .is_empty()
                && p.filter_rules
                    .as_ref()
                    .is_none_or(|f| {
                        f.groups
                            .iter()
                            .flat_map(|g| {
                                g.rules
                                    .iter()
                            })
                            .all(|r| r.is_collection_visibility())
                    })
        });
    let kinds: Vec<&db::MediaKind> = listing
        .kinds
        .iter()
        .filter(|k| is_remote_enabled(cfg, k))
        .collect();
    if !unrestricted || kinds.is_empty() {
        return Default::default();
    }
    let genre = match &listing.genre {
        GenreRef::Years(..) => String::new(),
        GenreRef::Name(name) => name.clone(),
        GenreRef::Id(id) => match db::Media::get_by_id(
            &state
                .ctx
                .db,
            id,
        )
        .await
        {
            Ok(Some(genre)) if genre.kind == db::MediaKind::Genre => genre.title,
            _ => return Default::default(),
        },
    };
    let user_id = Some(user.id);
    let addons = &state
        .ctx
        .addons;
    let of = match listing.genre {
        GenreRef::Years(first, last) => crate::addons::TailOf::Years(first, last),
        _ => crate::addons::TailOf::Genre(&genre),
    };
    // An equal share each; a kind that runs out leaves its turns to the
    // others, which then read further.
    let share = upto.div_ceil(kinds.len());
    let mut tails = futures::future::join_all(
        kinds
            .iter()
            .map(|&kind| addons.tail_titles(kind, &of, share, &state.ctx, user_id)),
    )
    .await;
    let short: usize = tails
        .iter()
        .map(|t| {
            share
                - t.items
                    .len()
        })
        .sum();
    if short > 0 {
        for (kind, tail) in kinds
            .iter()
            .zip(&mut tails)
        {
            if tail
                .items
                .len()
                == share
            {
                *tail = addons
                    .tail_titles(kind, &of, share + short, &state.ctx, user_id)
                    .await;
            }
        }
    }
    crate::addons::GenreTitles {
        total: tails
            .iter()
            .map(|t| t.total)
            .sum(),
        items: take_turns(
            tails
                .into_iter()
                .map(|t| t.items)
                .collect(),
            upto,
        ),
    }
}

/// The items of several lists taken in turn, one from each, as far as
/// `upto`: a list that runs out leaves its turns to the others.
fn take_turns<T>(lists: Vec<Vec<T>>, upto: usize) -> Vec<T> {
    let mut lists: Vec<_> = lists
        .into_iter()
        .map(Vec::into_iter)
        .collect();
    let mut taken = Vec::new();
    while taken.len() < upto {
        let before = taken.len();
        for list in &mut lists {
            if taken.len() == upto {
                break;
            }
            taken.extend(list.next());
        }
        if taken.len() == before {
            break;
        }
    }
    taken
}

/// The person's credited titles that aren't stored, of the kinds `q` asks
/// for, when the user and server allow remote search for those kinds, with
/// their titles in the reader's language.
async fn remote_person_credits(
    state: &AppState,
    user: &db::User,
    q: &api::GetItemsQuery,
    cfg: &api::ServerConfiguration,
    person_id: Uuid,
) -> (Vec<db::Media>, HashMap<Uuid, String>) {
    let user_remote_enabled = user
        .policy
        .as_ref()
        .map_or(true, |p| p.enable_remote_search);
    if !user_remote_enabled {
        return Default::default();
    }
    let wanted = |kind: &db::MediaKind| {
        let t: api::MediaType = kind
            .clone()
            .into();
        is_remote_enabled(cfg, kind)
            && q.include_item_types
                .as_ref()
                .is_none_or(|i| i.is_empty() || i.contains(&t))
            && !q
                .exclude_item_types
                .as_ref()
                .is_some_and(|e| e.contains(&t))
    };
    if !wanted(&db::MediaKind::Movie) && !wanted(&db::MediaKind::Series) {
        return Default::default();
    }
    let Ok(Some(person)) = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &person_id,
    )
    .await
    else {
        return Default::default();
    };
    if person.kind != db::MediaKind::Person {
        return Default::default();
    }
    let language = user
        .metadata_language(
            &state
                .ctx
                .db,
        )
        .await;
    let (mut credits, mut titles) = state
        .ctx
        .addons
        .person_credits(&person, &state.ctx, Some(user.id), language.as_ref())
        .await;
    credits.retain(|m| wanted(&m.kind));
    titles.retain(|id, _| {
        credits
            .iter()
            .any(|m| m.id == *id)
    });
    (credits, titles)
}

/// The part of `remote` that falls on this page when it is listed after
/// `local_total` library titles, `local_on_page` of them on this page.
fn remote_credits_page<T>(
    remote: Vec<T>,
    start: usize,
    limit: Option<usize>,
    local_total: usize,
    local_on_page: usize,
) -> impl Iterator<Item = T> {
    let room = limit.map_or(usize::MAX, |l| l.saturating_sub(local_on_page));
    remote
        .into_iter()
        .skip(start.saturating_sub(local_total))
        .take(room)
}

/// How long until something comes out, for the name of an upcoming item.
fn countdown_label(days: i64) -> String {
    match days {
        ..=0 => "today".to_string(),
        1 => "tomorrow".to_string(),
        2..=13 => format!("in {days} days"),
        14..=59 => format!("in {} weeks", days / 7),
        _ => format!("in {} months", days / 30),
    }
}

#[get("/items/latest")]
pub async fn items_flat(
    State(state): State<AppState>,
    session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Query(latest): Query<api::ItemsLatestQuery>,
) -> Result<impl IntoResponse> {
    let explicit_played = latest.is_played;
    let mut q = api::GetItemsQuery::from(latest);
    // Jellyfin's GetLatestMedia defaults Limit to 20 when omitted.
    q.limit
        .get_or_insert(20);
    let client = session
        .device
        .jellyfin_client();
    let mut is_series_library = false;
    if let Some(parent_id) = q
        .parent_id
        .clone()
    {
        let resolved = MediaResolveService::resolve_item(parent_id, &state.ctx).await?;
        if let Some(ref parent) = resolved {
            is_series_library =
                parent.collection_media_kind == Some(db::CollectionMediaKind::Series);
            if parent.id != parent_id {
                q.parent_id = Some(parent.id);
            }
            if explicit_played.is_none()
                && parent.collection_latest_auto_unplayed == Some(true)
            {
                let mut filters = q
                    .filters
                    .clone()
                    .unwrap_or_default();
                if !filters.contains(&api::ItemFilter::IsUnplayed) {
                    filters.push(api::ItemFilter::IsUnplayed);
                }
                q.filters = Some(filters);
            }
            if parent.collection_latest_sort_digital == Some(true) {
                q.sort_by = Some(vec![api::ItemSortBy::DigitalReleaseDate]);
                q.sort_order = Some(vec![api::SortOrder::Descending]);
            } else if let Some(ref default_sort) = parent.collection_default_sort {
                if !default_sort.is_empty() {
                    if client.is_default_sort(&q) {
                        q.sort_by = Some(default_sort.clone());
                        q.sort_order = parent
                            .collection_default_sort_order
                            .clone();
                    }
                }
            }
        }
    }
    let explicit_include_types = q
        .include_item_types
        .clone();
    // Jellyfin's latest feeds the home screen from the libraries' items,
    // grouped into their series and albums, never from people, artists or
    // live TV. We don't group, so an unscoped query lists the kinds grouping
    // ends up showing, the same rows a library's own latest returns. Without
    // this, whatever a metadata or EPG refresh had just created (people,
    // artists, programs: their `created_at` is now) filled the rows where the
    // movies and shows belong.
    if q.parent_id
        .is_none()
        && q.include_item_types
            .is_none()
    {
        q.include_item_types = Some(vec![
            api::MediaType::Movie,
            api::MediaType::Series,
            api::MediaType::MusicAlbum,
        ]);
    }
    if q.sort_by
        .is_none()
    {
        let use_last_content_added = is_series_library
            || explicit_include_types
                .as_deref()
                .is_some_and(|types| types.contains(&api::MediaType::Series));
        q.sort_by = Some(vec![if use_last_content_added {
            api::ItemSortBy::DateLastContentAdded
        } else {
            api::ItemSortBy::DateCreated
        }]);
        q.sort_order = Some(vec![api::SortOrder::Descending]);
    }
    let items = get_items(state.clone(), &user, &session.device, q, false)
        .await?
        .with_permissions()
        .with_client_patches()
        .build(
            &state
                .ctx
                .db,
        )
        .await;
    Ok(Json(items.serialized_items()))
}

#[get("/items")]
pub async fn items(
    State(state): State<AppState>,
    session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Query(q): Query<api::GetItemsQuery>,
) -> Result<impl IntoResponse> {
    // Jellyfin lists the root (the user's views) when nothing narrows the query,
    // instead of walking the whole library.
    if !q.recursive
        && q.parent_id
            .is_none()
        && q.ids
            .is_none()
        && q.search_term
            .is_none()
        && q.include_item_types
            .is_none()
        && q.media_types
            .is_none()
    {
        return Ok(super::users::user_views(
            &state,
            &user,
            &session.device,
            super::users::UserViewsQuery {
                include_hidden: None,
            },
        )
        .await?
        .into_response());
    }

    //trace!(?q);
    let items = get_items(state.clone(), &user, &session.device, q.clone(), true)
        .await?
        .preload_playlist_runtimes(
            &state
                .ctx
                .db,
        )
        .await
        .with_permissions()
        .with_client_patches()
        .build(
            &state
                .ctx
                .db,
        )
        .await;

    Ok(Json(serde_json::json!({
        "Items": items.serialized_items(),
        "TotalRecordCount": items.total_count,
        "StartIndex": q.start_index.unwrap_or_default(),
    }))
    .into_response())
}

/// Return the virtual root folder
#[get("/items/root")]
pub async fn items_root(
    State(_state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    Ok(Json(api::BaseItemDto {
        id: uuid!("f47ac10b-58cc-4372-a567-0e02b2c3d479"),
        name: Some("Media Library".to_string()),
        type_: api::MediaType::CollectionFolder,
        is_folder: true,
        ..Default::default()
    }))
}

/// Get ancestor items walking up the parent chain
#[get("/items/{id}/ancestors")]
pub async fn items_ancestors(
    State(state): State<AppState>,
    session: auth::AuthSession,
    PlayableItemId { id, .. }: PlayableItemId,
) -> Result<impl IntoResponse> {
    let ancestors = db::Media::get_ancestors(
        &state
            .ctx
            .db,
        &id,
    )
    .await?;
    let translations = session
        .translations(
            &state
                .ctx
                .db,
            &ancestors,
        )
        .await;
    Ok(Json(
        ancestors
            .into_iter()
            .map(|m| api::db_media_to_item(m, false, &translations))
            .collect::<Vec<_>>(),
    ))
}

/// The seeded watchlist playlist is shared by every user, so it can't be deleted.
fn refuse_watchlist_delete(ids: &[Uuid]) -> Result<()> {
    if ids
        .iter()
        .any(crate::api::playlists::WatchlistPlaylist::is)
    {
        return Err(anyhow::anyhow!("The watchlist playlist can't be deleted")
            .context_forbidden("The watchlist playlist can't be deleted"));
    }
    Ok(())
}

/// Delete a media item
#[delete("/items/{id}")]
pub async fn delete_item(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Path(id): Path<Uuid>,
) -> Result<StatusCode> {
    refuse_watchlist_delete(std::slice::from_ref(&id))?;
    db::Media::delete(
        &state
            .ctx
            .db,
        &id,
    )
    .await?;
    state
        .ctx
        .signals
        .emit(crate::signals::Event::LibraryChanged);
    Ok(StatusCode::NO_CONTENT)
}

#[query]
#[derive(Debug)]
pub struct DeleteItemsQuery {
    #[serde(default)]
    pub ids: remux_sdks::CommaSeparatedList<Uuid>,
}

/// Delete several media items at once (`DELETE /Items?ids=a,b,c`).
///
/// Clients are told to refetch once for the whole batch, instead of once per
/// item as with repeated `DELETE /Items/{id}` calls.
#[delete("/items")]
pub async fn delete_items(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Query(q): Query<DeleteItemsQuery>,
) -> Result<StatusCode> {
    let ids: Vec<Uuid> = q
        .ids
        .to_vec();
    refuse_watchlist_delete(&ids)?;
    let deleted = db::Media::delete_many(
        &state
            .ctx
            .db,
        &ids,
    )
    .await?;
    if deleted > 0 {
        state
            .ctx
            .signals
            .emit(crate::signals::Event::LibraryChanged);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[post("/items/{id}/refresh")]
pub async fn refresh_item(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    PlayableItemId { id, .. }: PlayableItemId,
    Query(q): Query<api::RefreshItemQuery>,
) -> Result<StatusCode> {
    let mut media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await?
    .context_not_found("Item not found")?;

    // If the requested item is a Source (stream), navigate to its parent.
    if media.kind == db::MediaKind::Stream {
        let parent_id = media
            .parent_id
            .context_not_found("Source has no parent item")?;
        media = db::Media::get_by_id(
            &state
                .ctx
                .db,
            &parent_id,
        )
        .await?
        .context_not_found("Parent item not found")?;
    }

    let wants_meta_refresh =
        q.metadata_refresh_mode == api::MetadataRefreshMode::FullRefresh;
    let wants_image_refresh = q.image_refresh_mode
        == api::ImageRefreshMode::FullRefresh
        || q.replace_all_images;

    // new files
    if q.metadata_refresh_mode == api::MetadataRefreshMode::Default {
        // Invalidate the stream cache. The next request that hits this item
        // will re-fetch streams with the requesting user's addon scope.
        // Do NOT call refresh_streams here — this is an admin endpoint with no user context.
        db::Media::invalidate_streams(
            &state
                .ctx
                .db,
            media.id,
        )
        .await
        .ok();

        if matches!(media.kind, db::MediaKind::Movie | db::MediaKind::Episode) {
            warm_providers_cache(&state.ctx, &media);
        }
    }
    if wants_meta_refresh || wants_image_refresh {
        let force_refresh = wants_meta_refresh && q.replace_all_metadata;
        let target_id = media.id;
        let id_map = state
            .ctx
            .addons
            .process_meta_batch(vec![media], &state.ctx, force_refresh, None)
            .await?;
        if wants_image_refresh {
            let final_id = id_map
                .get(&target_id)
                .copied()
                .unwrap_or(target_id);
            let mut ids = vec![final_id];
            if q.recursive {
                let child_ids: Vec<Uuid> = sqlx::query_scalar(
                    "SELECT id FROM media WHERE parent_id = ? OR grandparent_id = ?",
                )
                .bind(final_id)
                .bind(final_id)
                .fetch_all(
                    &state
                        .ctx
                        .db,
                )
                .await?;
                ids.extend(child_ids);
            }
            db::MediaImage::rotate_remote_ids(
                &state
                    .ctx
                    .db,
                &ids,
            )
            .await?;
        }
    }

    state
        .ctx
        .signals
        .emit(crate::signals::Event::LibraryChanged);
    Ok(StatusCode::NO_CONTENT)
}

/// Get filter options (genres + tags) for the modern /Items/Filters2 endpoint
#[get("/items/filters2")]
pub async fn items_filters2(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Query(q): Query<api::GetItemsQuery>,
) -> Result<impl IntoResponse> {
    let kinds: Vec<db::MediaKind> = q
        .include_item_types
        .unwrap_or_default()
        .into_iter()
        .filter_map(|t| db::MediaKind::try_from(t).ok())
        .collect();
    let genres = db::Media::get_genres(
        &state
            .ctx
            .db,
        &kinds,
    )
    .await?;
    let tag_rows = sqlx::query("SELECT DISTINCT tag FROM media_tags ORDER BY tag")
        .fetch_all(
            &state
                .ctx
                .db,
        )
        .await?;
    Ok(Json(api::QueryFilters {
        genres: Some(
            genres
                .into_iter()
                .map(|g| api::NameIdPair {
                    id: g.id,
                    name: g.title,
                })
                .collect(),
        ),
        tags: Some(
            tag_rows
                .iter()
                .map(|r| {
                    use sqlx::Row;
                    r.get::<String, _>(0)
                })
                .collect(),
        ),
    }))
}

/// List distinct tags, optionally filtered by search_term (substring match)
#[get("/items/tags")]
pub async fn items_tags(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Query(q): Query<api::GetItemsQuery>,
) -> Result<impl IntoResponse> {
    let tags: Vec<String> = match q
        .search_term
        .as_deref()
    {
        Some(s) if !s.is_empty() => {
            let pattern = format!("%{}%", s.to_lowercase());
            sqlx::query(
                "SELECT DISTINCT tag FROM media_tags WHERE lower(tag) LIKE ? ORDER BY tag LIMIT 25",
            )
            .bind(&pattern)
            .fetch_all(&state.ctx.db)
            .await?
            .iter()
            .map(|r| {
                use sqlx::Row;
                r.get::<String, _>(0)
            })
            .collect()
        }
        _ => sqlx::query("SELECT DISTINCT tag FROM media_tags ORDER BY tag LIMIT 50")
            .fetch_all(
                &state
                    .ctx
                    .db,
            )
            .await?
            .iter()
            .map(|r| {
                use sqlx::Row;
                r.get::<String, _>(0)
            })
            .collect(),
    };
    Ok(Json(tags))
}

/// List distinct certifications, optionally filtered by search_term
#[get("/items/certifications")]
pub async fn items_certifications(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Query(q): Query<api::GetItemsQuery>,
) -> Result<impl IntoResponse> {
    let values: Vec<String> = match q
        .search_term
        .as_deref()
    {
        Some(s) if !s.is_empty() => {
            let pattern = format!("%{}%", s.to_lowercase());
            sqlx::query(
                "SELECT DISTINCT certification FROM media \
                 WHERE certification IS NOT NULL AND lower(certification) LIKE ? \
                 ORDER BY certification LIMIT 25",
            )
            .bind(&pattern)
            .fetch_all(
                &state
                    .ctx
                    .db,
            )
            .await?
            .iter()
            .map(|r| {
                use sqlx::Row;
                r.get::<String, _>(0)
            })
            .collect()
        }
        _ => sqlx::query(
            "SELECT DISTINCT certification FROM media \
                 WHERE certification IS NOT NULL ORDER BY certification LIMIT 50",
        )
        .fetch_all(
            &state
                .ctx
                .db,
        )
        .await?
        .iter()
        .map(|r| {
            use sqlx::Row;
            r.get::<String, _>(0)
        })
        .collect(),
    };
    Ok(Json(values))
}

/// List distinct production countries from media_relations, optionally filtered by search_term
#[get("/items/countries")]
pub async fn items_countries(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Query(q): Query<api::GetItemsQuery>,
) -> Result<impl IntoResponse> {
    let values: Vec<String> = match q
        .search_term
        .as_deref()
    {
        Some(s) if !s.is_empty() => {
            let pattern = format!("%{}%", s.to_lowercase());
            sqlx::query(
                "SELECT DISTINCT title FROM media \
                 WHERE kind = 'country' AND lower(title) LIKE ? \
                 ORDER BY title LIMIT 25",
            )
            .bind(&pattern)
            .fetch_all(&state.ctx.db)
            .await?
            .iter()
            .map(|r| {
                use sqlx::Row;
                r.get::<String, _>(0)
            })
            .collect()
        }
        _ => sqlx::query(
            "SELECT DISTINCT title FROM media WHERE kind = 'country' ORDER BY title LIMIT 50",
        )
        .fetch_all(&state.ctx.db)
        .await?
        .iter()
        .map(|r| {
            use sqlx::Row;
            r.get::<String, _>(0)
        })
        .collect(),
    };
    Ok(Json(values))
}

/// List distinct original_language codes from media, optionally filtered by search_term
#[get("/items/languages")]
pub async fn items_languages(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Query(q): Query<api::GetItemsQuery>,
) -> Result<impl IntoResponse> {
    let values: Vec<String> = match q
        .search_term
        .as_deref()
    {
        Some(s) if !s.is_empty() => {
            let pattern = format!("%{}%", s.to_lowercase());
            sqlx::query(
                "SELECT DISTINCT original_language FROM media \
                 WHERE original_language IS NOT NULL AND lower(original_language) LIKE ? \
                 ORDER BY original_language LIMIT 25",
            )
            .bind(&pattern)
            .fetch_all(&state.ctx.db)
            .await?
            .iter()
            .map(|r| {
                use sqlx::Row;
                r.get::<String, _>(0)
            })
            .collect()
        }
        _ => sqlx::query(
            "SELECT DISTINCT original_language FROM media \
             WHERE original_language IS NOT NULL \
             ORDER BY original_language LIMIT 50",
        )
        .fetch_all(
            &state
                .ctx
                .db,
        )
        .await?
        .iter()
        .map(|r| {
            use sqlx::Row;
            r.get::<String, _>(0)
        })
        .collect(),
    };
    Ok(Json(values))
}

/// Trigger a full library refresh (re-imports all enabled catalogs)
#[post("/library/refresh")]
pub async fn library_refresh(
    State(state): State<AppState>,
    _session: auth::AdminSession,
) -> Result<StatusCode> {
    let _ = state
        .tasks
        .run_task("RefreshLibrary")
        .await;
    Ok(StatusCode::NO_CONTENT)
}

/// The item's direct-URL trailers, each a playable `Trailer` item. Its
/// YouTube trailers are `RemoteTrailers` on the item itself.
#[get("/items/{id}/localtrailers")]
pub async fn items_local_trailers(
    State(state): State<AppState>,
    session: auth::AuthSession,
    PlayableItemId { id, .. }: PlayableItemId,
) -> Result<impl IntoResponse> {
    local_trailers_inner(state, session, id).await
}

pub(crate) async fn local_trailers_inner(
    state: AppState,
    session: auth::AuthSession,
    id: Uuid,
) -> Result<Json<Vec<api::BaseItemDto>>> {
    let db = &state
        .ctx
        .db;
    let owner = db::Media::get_by_id(db, &id).await?;
    let visible = match &owner {
        Some(owner) => {
            !owner
                .is_hidden_by_policy(db, &session.user)
                .await?
        }
        None => false,
    };
    let owner = owner
        .filter(|_| visible)
        .context_not_found("not found")?;
    let trailers = db::Media::trailer_rows(db, &owner.id).await?;
    Ok(Json(
        trailers
            .into_iter()
            .map(|trailer| {
                api::db_media_to_item(trailer, false, &db::Translations::none())
            })
            .collect::<Vec<_>>(),
    ))
}

/// Stubs — Jellyfin clients call these; we return empty lists so they don't 404

#[get("/items/{id}/specialfeatures")]
pub async fn items_special_features(
    _state: State<AppState>,
    _session: auth::AuthSession,
    _path: Path<Uuid>,
) -> Result<impl IntoResponse> {
    Ok(Json(Vec::<api::BaseItemDto>::new()))
}

#[get("/items/{id}/externalidinfos")]
pub async fn items_external_id_infos(
    _state: State<AppState>,
    _session: auth::AdminSession,
    _path: Path<Uuid>,
) -> Result<impl IntoResponse> {
    Ok(Json(Vec::<api::ExternalIdInfo>::new()))
}

#[get("/items/{id}/themevideos")]
pub async fn items_theme_videos(
    _state: State<AppState>,
    _session: auth::AuthSession,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    Ok(Json(api::ThemeMediaResult {
        owner_id: id.to_string(),
        ..Default::default()
    }))
}

#[get("/items/{id}/themesongs")]
pub async fn items_theme_songs(
    _state: State<AppState>,
    _session: auth::AuthSession,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    Ok(Json(api::ThemeMediaResult {
        owner_id: id.to_string(),
        ..Default::default()
    }))
}

#[get("/items/{id}/intros")]
pub async fn items_intros(
    State(state): State<AppState>,
    session: auth::AuthSession,
    PlayableItemId { id, .. }: PlayableItemId,
) -> Result<impl IntoResponse> {
    crate::api::intro::get_intros_inner(state, session, id).await
}

#[query]
#[derive(Debug, Default)]
pub struct RemoteImagesQuery {
    #[serde(rename = "type", alias = "Type")]
    pub kind: Option<String>,
    pub include_all_languages: Option<bool>,
    pub start_index: Option<i64>,
    pub limit: Option<i64>,
    pub provider: Option<String>,
}

/// Resolve high-resolution images from TMDB for any media kind.
/// The Jellyfin web client hits this endpoint to upgrade
/// AIO's hardcoded ~500w thumbnails to original-size posters / backdrops /
/// stills. Without this, episodes show pixelated banners.
#[get("/items/{id}/remoteimages")]
pub async fn items_remote_images(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    PlayableItemId { id, .. }: PlayableItemId,
    Query(q): Query<RemoteImagesQuery>,
) -> Result<impl IntoResponse> {
    let media = match db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await?
    {
        Some(m) => m,
        None => {
            return Ok(Json(api::RemoteImageResult {
                images: Some(vec![]),
                total_record_count: 0,
                providers: Some(vec!["TheMovieDb".to_string()]),
            }));
        }
    };

    let provider = q
        .provider
        .as_deref();
    let requested_image_type = q
        .kind
        .as_deref()
        .and_then(|kind| {
            kind.parse::<api::ImageType>()
                .ok()
        });
    let mut images = Vec::new();
    let mut queried_providers = Vec::new();

    if provider.is_none() || provider == Some("TheMovieDb") {
        queried_providers.push("TheMovieDb".to_string());
        match state
            .ctx
            .addons
            .fetch_images(
                &media,
                &state.ctx,
                crate::addons::ImageFetchOptions {
                    image_type: requested_image_type,
                    include_all_languages: q
                        .include_all_languages
                        .unwrap_or(false),
                },
            )
            .await
        {
            Ok(v) => images.extend(v),
            Err(e) => warn!(id = %id, error = %e, "tmdb remote images lookup failed"),
        }
    }

    // Optional client-side type filter (Backdrop / Primary / etc.).
    let images: Vec<api::RemoteImageInfo> = if let Some(want) = q
        .kind
        .as_deref()
    {
        let want = want.to_string();
        images
            .into_iter()
            .filter(|img| {
                img.type_
                    .as_deref()
                    == Some(&want)
            })
            .collect()
    } else {
        images
    };

    let start = q
        .start_index
        .unwrap_or(0)
        .max(0) as usize;
    let total = images.len() as i64;
    let limited: Vec<api::RemoteImageInfo> = images
        .into_iter()
        .skip(start)
        .take(
            q.limit
                .map(|n| n.max(0) as usize)
                .unwrap_or(usize::MAX),
        )
        .collect();

    Ok(Json(api::RemoteImageResult {
        images: Some(limited),
        total_record_count: total,
        providers: Some(queried_providers),
    }))
}

#[get("/items/{id}/remoteimages/providers")]
pub async fn items_remote_images_providers(
    _state: State<AppState>,
    _session: auth::AuthSession,
    _path: Path<Uuid>,
) -> Result<impl IntoResponse> {
    #[derive(serde::Serialize)]
    struct ImageProviderInfo {
        #[serde(rename = "Name")]
        name: &'static str,
        #[serde(rename = "SupportedImages")]
        supported_images: Vec<&'static str>,
    }
    Ok(Json(vec![ImageProviderInfo {
        name: "TheMovieDb",
        supported_images: vec!["Primary", "Backdrop", "Thumb", "Logo"],
    }]))
}

/// Get item counts
#[get("/items/counts")]
pub async fn items_counts(
    State(state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    let (
        movie_count,
        series_count,
        episode_count,
        song_count,
        album_count,
        artist_count,
    ) = tokio::try_join!(
        db::Media::count_by_kind(
            &state
                .ctx
                .db,
            &db::MediaKind::Movie
        ),
        db::Media::count_by_kind(
            &state
                .ctx
                .db,
            &db::MediaKind::Series
        ),
        db::Media::count_by_kind(
            &state
                .ctx
                .db,
            &db::MediaKind::Episode
        ),
        db::Media::count_by_kind(
            &state
                .ctx
                .db,
            &db::MediaKind::Track
        ),
        db::Media::count_by_kind(
            &state
                .ctx
                .db,
            &db::MediaKind::Album
        ),
        db::Media::count_by_kind(
            &state
                .ctx
                .db,
            &db::MediaKind::Artist
        ),
    )?;
    let (
        movie_count,
        series_count,
        episode_count,
        song_count,
        album_count,
        artist_count,
    ) = (
        movie_count as i32,
        series_count as i32,
        episode_count as i32,
        song_count as i32,
        album_count as i32,
        artist_count as i32,
    );
    let item_counts = api::ItemCounts {
        movie_count,
        series_count,
        episode_count,
        song_count,
        album_count,
        artist_count,
        item_count: movie_count
            + series_count
            + episode_count
            + song_count
            + album_count,
        ..Default::default()
    };

    Ok(Json(item_counts))
}

/// Query for the single-item routes (`/Items/{id}`, `/Users/{u}/Items/{id}`).
/// Jellyfin ignores `Fields` there and always returns every field, including
/// `MediaSources`, and clients rely on that. `RemuxSkipSources` is Remux's own
/// opt-out, used by the web client's fast first fetch of a detail page, which
/// loads the sources in a second request.
#[derive(Debug, Default, serde::Deserialize)]
pub struct SingleItemQuery {
    #[serde(rename = "RemuxSkipSources", default)]
    pub remux_skip_sources: bool,
}

/// Whether a list request (`/Items?Ids=…`) asked for `MediaSources`. Unlike the
/// single-item routes, list endpoints honour `Fields` in Jellyfin.
fn fields_want_sources(fields: Option<&[api::ItemFields]>) -> bool {
    fields
        .map(|f| f.contains(&api::ItemFields::MediaSources))
        .unwrap_or(true)
}

async fn rank_item_sources(
    db: &sqlx::SqlitePool,
    sources: &mut [db::Media],
    ranking: SourceRankingContext<'_>,
    user_cfg: &api::UserConfiguration,
    server_metadata_language: Option<&str>,
    original_language: Option<&str>,
    remembered_audio: Option<i64>,
    remembered_subtitle: Option<i64>,
    remembered_languages: &remux_sdks::remux::RememberedLanguages,
    include_groups: bool,
) {
    crate::services::StreamService::rank_media_sources_with_groups(
        db,
        sources,
        ranking,
        crate::services::DefaultStreamPrefs {
            user_cfg,
            server_metadata_language,
            original_language,
            requested_audio: None,
            requested_subtitle: None,
            remembered_audio,
            remembered_subtitle,
            remembered_languages,
            continuation: Default::default(),
        },
        include_groups,
    )
    .await;
}

/// The item as `user` sees it (user data, policy, preferences), with its
/// sources ranked for the calling `device`.
pub async fn item_for_user(
    state: AppState,
    user: &db::User,
    device: &auth::Device,
    id: Uuid,
    fields: Option<&[api::ItemFields]>,
    want_streams: bool,
) -> Result<Option<api::BaseItemDto>> {
    let server_config = db::Settings::get_config_or_default(
        &state
            .ctx
            .db,
    )
    .await;
    let show_ungrouped = server_config
        .stream_groups_show_ungrouped
        .unwrap_or(true);
    let list_grouped = server_config
        .stream_groups_list_grouped
        .unwrap_or(false);
    let encoding_cfg = db::Settings::get_encoding_config(
        &state
            .ctx
            .db,
    )
    .await
    .unwrap_or_default();
    let transcoding_enabled = encoding_cfg
        .enable_video_transcoding
        .unwrap_or(true);
    let subtitle_mode = encoding_cfg
        .subtitle_mode
        .unwrap_or_default();
    // Clients that switch versions (Android TV) refetch the item by MediaSource id
    // and then play MediaSources[0], so the requested group must end up first and
    // keep its own UUID instead of the item id stamped by `db_media_to_item`.
    let mut requested_group: Option<Uuid> = None;
    // Same for a plain stream picked as a version (no group covers it): the
    // parent's metadata, with that stream first. The response keeps the
    // stream's id as the item id, see the comment above `base_item.id = version`.
    let mut requested_stream: Option<Uuid> = None;
    // A group picked as a version of one title (see `VersionId`).
    let picked_version = match db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await?
    {
        Some(_) => None,
        None => {
            crate::services::VersionId::decode(
                &state
                    .ctx
                    .db,
                id,
            )
            .await
        }
    };
    let resolved_id = if let Some(version) = picked_version {
        requested_group = Some(version.group);
        version.owner
    } else {
        match MediaResolveService::resolve_item(id, &state.ctx).await? {
            Some(m) if m.kind == db::MediaKind::StreamGroup => {
                requested_group = Some(m.id);
                // Stream groups have no parent_id on the row (they're global). Look up the
                // group→item mapping written by the items pipeline and PlaybackInfo.
                StreamService::get_group_item(
                    &state
                        .ctx
                        .store,
                    UserId(user.id),
                    StreamGroupId(m.id),
                )
                .context_not_found("stream group not yet associated with an item")?
            }
            Some(m)
                if m.kind == db::MediaKind::Stream
                    && m.parent_id
                        .is_some() =>
            {
                requested_stream = Some(m.id);
                ItemId(
                    m.parent_id
                        .unwrap_or(m.id),
                )
            }
            Some(m) => ItemId(m.id),
            None => return Ok(None),
        }
        .uuid()
    };
    let mut media = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &db::MediaFilter {
            id: Some(vec![resolved_id]),
            include_user_state: true,
            include_child_count: true,
            include_recursive_item_count: fields
                .is_some_and(|f| f.contains(&api::ItemFields::RecursiveItemCount)),
            user_id: Some(user.id),
            ..Default::default()
        },
    )
    .await?
    .records
    .into_iter()
    .next()
    .context_not_found("item not found")?;
    // A title hidden from the user's library must not open by id either.
    if media
        .is_hidden_by_policy(
            &state
                .ctx
                .db,
            user,
        )
        .await?
    {
        return Ok(None);
    }

    db::Media::preload_playlist_runtimes(
        &state
            .ctx
            .db,
        std::slice::from_mut(&mut media),
    )
    .await;

    // Same remembered track selections PlaybackInfo resolves with, so both
    // endpoints rank and default sources identically.
    let (remembered_audio, remembered_subtitle, indexes_source) = media
        .user_state
        .as_ref()
        .map(db::UserMediaState::remembered_indexes)
        .unwrap_or_default();
    let mut remembered_languages = db::UserMediaState::remembered_languages(
        &state
            .ctx
            .db,
        &user.id,
        &media.id,
    )
    .await;
    remembered_languages.indexes_source = indexes_source;

    let needs_streams = want_streams
        && matches!(
            media.kind,
            db::MediaKind::Movie | db::MediaKind::Episode | db::MediaKind::Track
        );
    // Hoisted so both the ranking pass below and the real resolve_default_streams
    // pass further down use the same user config — language defaults must apply
    // even when the user has never saved a configuration (NULL for brand-new
    // users), so the server's global metadata language is the fallback.
    let user_cfg = user
        .configuration
        .as_ref()
        .map(|c| {
            c.0.clone()
        })
        .unwrap_or_default();
    let persisted_device_profile =
        crate::jellyfin_client::merge_device_profile_subtitles(
            device,
            device.parsed_device_profile(),
        );
    let ranking_ctx = SourceRankingContext {
        permissions: crate::playback::decision::PlaybackPermissions::for_user(
            &encoding_cfg,
            Some(user),
        ),
        mode: server_config
            .sort_media_sources
            .unwrap_or_default(),
        device_profile: persisted_device_profile.as_ref(),
        is_4k_capable: device.is_4k_capable == Some(true),
        subtitle_mode,
        explicit_subtitle_index: None,
        // MaxStaticBitrate is the most this device takes of a file as it is,
        // which is what picking a version asks; the streaming cap is the
        // transcode's. The user's bitrate limit caps both, as in PlaybackInfo.
        max_bitrate: persisted_device_profile
            .as_ref()
            .and_then(|p| {
                [
                    p.max_streaming_bitrate,
                    p.max_static_bitrate
                        .filter(|b| *b > 0),
                ]
                .into_iter()
                .flatten()
                .min()
            })
            .into_iter()
            .chain(user.bitrate_limit())
            .min(),
    };
    let sort_groups = server_config
        .stream_groups_auto_sort
        .unwrap_or(false);

    // Items detail itself never shows embedded or add-on subtitles (see the
    // media_streams-stripping block below), but it still warms the
    // segment cache in the background so the PlaybackInfo call that follows a
    // few seconds later doesn't pay the cold-fetch cost.
    if needs_streams {
        if matches!(media.kind, db::MediaKind::Movie | db::MediaKind::Episode) {
            warm_providers_cache(&state.ctx, &media);
        }
        // Already logged; the item is served with whatever sources it has.
        let _ = state
            .ctx
            .addons
            .refresh_streams(&mut media, &state.ctx, Some(user.id))
            .await
            .log_err("failed to refresh sources");
    }

    let user_stream_filter = user
        .policy
        .as_ref()
        .and_then(|p| {
            p.stream_filter
                .as_ref()
        })
        .filter(|sf| {
            !sf.rules
                .is_empty()
        })
        .cloned();
    // Same language PlaybackInfo uses, so DefaultAudioStreamIndex agrees.
    let original_language = if want_streams {
        media
            .inherited_original_language(
                &state
                    .ctx
                    .db,
            )
            .await
            .log_err("failed to load inherited original language")
            .ok()
            .flatten()
    } else {
        None
    };
    // A stream or trailer plays its own URL, so it is its own source.
    if want_streams
        && matches!(media.kind, db::MediaKind::Stream | db::MediaKind::Trailer)
    {
        media.sources = Some(vec![media.clone()]);
    } else if want_streams
        && matches!(media.kind, db::MediaKind::Movie | db::MediaKind::Episode)
    {
        if media
            .stream_scope
            .is_none()
        {
            media.stream_scope = Some(
                state
                    .ctx
                    .addons
                    .stream_scope(
                        &state
                            .ctx
                            .db,
                        Some(user.id),
                    )
                    .await,
            );
        }
        let raw = media
            .streams(
                &state
                    .ctx
                    .db,
            )
            .await?;
        // Best first before grouping, so a group's representative (its first
        // match) is its best stream for this device.
        let mut raw = raw;
        rank_item_sources(
            &state
                .ctx
                .db,
            &mut raw,
            ranking_ctx,
            &user_cfg,
            server_config
                .preferred_metadata_language
                .as_deref(),
            original_language.as_deref(),
            remembered_audio,
            remembered_subtitle,
            &remembered_languages,
            false,
        )
        .await;
        let grouped = db::StreamGroup::filter_sources(
            &state
                .ctx
                .db,
            raw,
            show_ungrouped,
            list_grouped,
        )
        .await;
        let filtered = if let Some(ref sf) = user_stream_filter {
            db::apply_stream_filter(sf, grouped)
        } else {
            grouped
        };
        for source in &filtered {
            if let Some(gid) = source.group_id {
                StreamService::save_group_item(
                    &state
                        .ctx
                        .store,
                    UserId(user.id),
                    StreamGroupId(gid),
                    ItemId(media.id),
                );
            }
        }
        // The other versions stay in the list so the version picker is complete.
        let mut filtered = filtered;
        if let Some(gid) = requested_group {
            match filtered
                .iter()
                .position(|s| s.group_id == Some(gid))
            {
                Some(pos) => {
                    let source = filtered.remove(pos);
                    filtered.insert(0, source);
                }
                None => {
                    warn!(%gid, item = %media.id, "requested stream group has no matching source");
                    requested_group = None;
                }
            }
        }
        if let Some(sid) = requested_stream {
            match filtered
                .iter()
                .position(|s| {
                    s.group_id
                        .is_none()
                        && s.id == sid
                }) {
                Some(pos) => {
                    let source = filtered.remove(pos);
                    filtered.insert(0, source);
                }
                None => {
                    warn!(%sid, item = %media.id, "requested stream is not among the item's sources");
                    requested_stream = None;
                }
            }
        }
        media.sources = Some(filtered);

        if requested_group.is_none() && requested_stream.is_none() {
            if let Some(sources) = media
                .sources
                .as_mut()
            {
                rank_item_sources(
                    &state
                        .ctx
                        .db,
                    sources,
                    ranking_ctx,
                    &user_cfg,
                    server_config
                        .preferred_metadata_language
                        .as_deref(),
                    original_language.as_deref(),
                    remembered_audio,
                    remembered_subtitle,
                    &remembered_languages,
                    sort_groups,
                )
                .await;
            }
        }

        media
            .user_state(
                &state
                    .ctx
                    .db,
                user,
            )
            .await?;
    } else if want_streams && media.kind == db::MediaKind::Track {
        if media
            .stream_scope
            .is_none()
        {
            media.stream_scope = Some(
                state
                    .ctx
                    .addons
                    .stream_scope(
                        &state
                            .ctx
                            .db,
                        Some(user.id),
                    )
                    .await,
            );
        }
        let raw = media
            .streams(
                &state
                    .ctx
                    .db,
            )
            .await?;
        // Best first before grouping, so a group's representative (its first
        // match) is its best stream for this device.
        let mut raw = raw;
        rank_item_sources(
            &state
                .ctx
                .db,
            &mut raw,
            ranking_ctx,
            &user_cfg,
            server_config
                .preferred_metadata_language
                .as_deref(),
            original_language.as_deref(),
            remembered_audio,
            remembered_subtitle,
            &remembered_languages,
            false,
        )
        .await;
        let grouped = db::StreamGroup::filter_sources(
            &state
                .ctx
                .db,
            raw,
            show_ungrouped,
            list_grouped,
        )
        .await;
        let filtered = if let Some(ref sf) = user_stream_filter {
            db::apply_stream_filter(sf, grouped)
        } else {
            grouped
        };
        for source in &filtered {
            if let Some(gid) = source.group_id {
                StreamService::save_group_item(
                    &state
                        .ctx
                        .store,
                    UserId(user.id),
                    StreamGroupId(gid),
                    ItemId(media.id),
                );
            }
        }
        media.sources = Some(filtered);

        if requested_group.is_none() {
            if let Some(sources) = media
                .sources
                .as_mut()
            {
                rank_item_sources(
                    &state
                        .ctx
                        .db,
                    sources,
                    ranking_ctx,
                    &user_cfg,
                    server_config
                        .preferred_metadata_language
                        .as_deref(),
                    original_language.as_deref(),
                    remembered_audio,
                    remembered_subtitle,
                    &remembered_languages,
                    sort_groups,
                )
                .await;
            }
        }

        media
            .user_state(
                &state
                    .ctx
                    .db,
                user,
            )
            .await?;
    }
    // info!("Seasons length: {:?}", media.seasons(&state.ctx.db).await?.len());
    media
        .load_relations(
            &state
                .ctx
                .db,
        )
        .await?;
    let translations = user
        .translations(
            &state
                .ctx
                .db,
            [&media],
        )
        .await;
    let mut base_item = api::db_media_to_item(media.clone(), false, &translations);

    if needs_streams {
        crate::conversions::apply_filename_probe_fallback(
            &mut base_item,
            media
                .sources
                .as_deref()
                .unwrap_or(&[]),
            &state
                .ctx
                .db,
        )
        .await;
    }

    // When streams were actually fetched but none found, replace the
    // listing-style stubs with a single "No streams found" stub. Must run
    // before the resolve/label blocks below so they operate on this final
    // source instead of the transient two-stub list from db_media_to_item
    // (whose second entry is an empty placeholder with no real streams).
    if needs_streams
        && matches!(media.kind, db::MediaKind::Movie | db::MediaKind::Episode)
        && media
            .sources
            .as_deref()
            .map_or(false, |s| s.is_empty())
    {
        let media_streams = media
            .probe_data
            .as_ref()
            .map(|p| {
                p.media_streams
                    .clone()
            })
            .unwrap_or_default();
        base_item.media_sources = Some(vec![api::MediaSourceInfo {
            id: media.id,
            e_tag: media.id,
            name: Some("No streams found".to_string()),
            protocol: api::MediaProtocol::File,
            path: Some(format!("/remux/{}", media.id)),
            media_streams,
            ..Default::default()
        }]);
    }

    // Items detail never advertises embedded or add-on subtitle tracks.
    // Addon subtitle fetches are the slow part of building this response
    // (multi-second network round trips per addon), and which embedded ones
    // PlaybackInfo keeps depends on the device; both get advertised there,
    // with indexes that stay consistent with the download endpoint. Strip
    // rather than just not-append, so a stale/cached embedded subtitle entry
    // from probe data doesn't leak through either.
    //
    // The subtitle files next to the video are the exception, as in
    // Jellyfin: a local lookup, at the indexes PlaybackInfo gives them (see
    // `local_sidecars`). Android TV hands an item to an external player
    // from this response alone.
    if want_streams
        && matches!(media.kind, db::MediaKind::Movie | db::MediaKind::Episode)
    {
        let rows = media
            .sources
            .clone()
            .unwrap_or_default();
        let local_subtitles = if rows.is_empty() {
            Vec::new()
        } else {
            let mut item = media.clone();
            state
                .ctx
                .addons
                .fetch_local_subtitles(&mut item, &state.ctx, Some(user.id))
                .await
        };
        if let Some(ref mut sources) = base_item.media_sources {
            for (i, source) in sources
                .iter_mut()
                .enumerate()
            {
                let sidecar_start = crate::api::subtitles::sidecar_block_start(source);
                source
                    .media_streams
                    .retain(|s| s.type_ != api::MediaStreamType::Subtitle);
                source.default_subtitle_stream_index = None;
                let (Some(start), Some(row)) = (sidecar_start, rows.get(i)) else {
                    continue;
                };
                let sidecars = crate::api::subtitles::local_sidecars(
                    &local_subtitles,
                    row.stream_info
                        .as_ref()
                        .and_then(|info| {
                            info.filename
                                .as_deref()
                        }),
                );
                crate::api::subtitles::push_local_sidecars(
                    source,
                    start,
                    &sidecars,
                    media.id,
                    device
                        .access_token
                        .expose(),
                );
            }
        }
    }

    if want_streams {
        if let Some(ref mut sources) = base_item.media_sources {
            // Default audio/subtitle stream indexes are per-request API values
            // (never persisted) — derive them here for the detail page. Must
            // run before the label block below, which needs to know the real
            // resolved subtitle to judge a possible burn-in.
            for source in sources.iter_mut() {
                source.resolve_default_streams_remembering(
                    &user_cfg,
                    server_config
                        .preferred_metadata_language
                        .as_deref(),
                    original_language.as_deref(),
                    None,
                    None,
                    remembered_audio,
                    remembered_subtitle,
                    &remembered_languages,
                );
            }
        }
    }

    // Append the Direct Play/Direct Stream/Transcode decision to the video
    // stream's DisplayTitle, same as PlaybackInfo — done here, after the
    // filename-guess fallback and default-stream resolution above, so both
    // the media_streams this endpoint ever gets (real ffprobe or guessed) and
    // the subtitle/bitrate checks compute_transcode_reasons needs are ready.
    // No live DeviceProfile exists on a plain GET, so this only runs when the
    // device has previously sent one that got persisted.
    if needs_streams
        && server_config
            .show_playback_decision_in_title
            .unwrap_or(true)
    {
        if let Some(device_profile) = persisted_device_profile.as_ref() {
            let ranking = SourceRankingContext {
                permissions: ranking_ctx.permissions,
                mode: server_config
                    .sort_media_sources
                    .unwrap_or_default(),
                device_profile: Some(device_profile),
                is_4k_capable: device.is_4k_capable == Some(true),
                subtitle_mode,
                explicit_subtitle_index: None,
                max_bitrate: device_profile.max_streaming_bitrate,
            };
            if let Some(sources) = base_item
                .media_sources
                .as_mut()
            {
                for source in sources.iter_mut() {
                    let assessment = // Subtitle streams were stripped above, so extraction feasibility is moot.
                    ranking.assess(source, false);
                    let source_bitrate = source.bitrate;
                    if let Some(video) = source
                        .media_streams
                        .iter_mut()
                        .find(|s| matches!(s.type_, api::MediaStreamType::Video))
                    {
                        crate::device_profile::annotate_video_display_title(
                            video,
                            source_bitrate,
                            &assessment.reasons,
                        );
                    }
                }
            }
        }
    }

    if !transcoding_enabled {
        if let Some(sources) = base_item
            .media_sources
            .as_mut()
        {
            for source in sources.iter_mut() {
                source.supports_transcoding = false;
            }
        }
    }

    // `db_media_to_item` stamps MediaSources[0].Id with the item id (clients rely on
    // that for auto-play). Undo it for a group request: the item id would resolve
    // back to the highest-priority group on PlaybackInfo (issue #220).
    let hoisted_group = requested_group.filter(|gid| {
        media
            .sources
            .as_ref()
            .and_then(|s| s.first())
            .and_then(|s| s.group_id)
            == Some(*gid)
    });
    // The source carries the group's version id for this title rather than the
    // shared group id, see `VersionId`.
    let hoisted_group =
        hoisted_group.map(|gid| crate::services::VersionId::new(media.id, gid).id());
    if let Some(version) = hoisted_group {
        if let Some(source) = base_item
            .media_sources
            .as_mut()
            .and_then(|s| s.first_mut())
        {
            source.id = version;
            source.e_tag = version;
        }
    }

    // Same for a plain stream request: keep its own id on the hoisted source.
    if let Some(sid) = requested_stream {
        if media
            .sources
            .as_ref()
            .and_then(|s| s.first())
            .map(|s| s.id)
            == Some(sid)
        {
            if let Some(source) = base_item
                .media_sources
                .as_mut()
                .and_then(|s| s.first_mut())
            {
                source.id = sid;
                source.e_tag = sid;
            }
        }
    }

    // A version fetched by its id (picked in a client's version list) must come
    // back as a FULL item whose Id is that version's id and whose first source
    // carries the same id. This is how Jellyfin does it: every version is an item
    // of its own. Two clients depend on both halves, and each regressed when we
    // answered differently:
    //  - Android TV's external player only plays a source whose id equals the
    //    item id, else it toasts "No playable items" (#661, #696). Returning the
    //    parent item here (the #673 change) broke exactly this.
    //  - jellyfin-web 12.x reloads the page from the picked version's item
    //    (`refreshSelectedVersion`). A bare stream row loses the poster, Play
    //    button and version list (#673), so it needs the parent's metadata.
    // Hence: parent's metadata, version's id. A picked stream group gets a
    // version id of its own per title (`VersionId`), never the shared group id:
    // the group is the same row for every title, so its id can't say which
    // title is meant once another title with that group is opened (#697).
    // Everything keyed by an item id
    // (playback, reporting, watch state) maps it back to the owner: see
    // `StreamService::version_target` and `MediaResolveService::playable_item_id`.
    // Do not special-case a client here, and do not return the parent's id.
    // Without MediaSources in `Fields` there is no source list to check, but the
    // item is still that version.
    let version = if needs_streams {
        hoisted_group.or(requested_stream.filter(|sid| {
            media
                .sources
                .as_ref()
                .and_then(|s| s.first())
                .map(|s| s.id)
                == Some(*sid)
        }))
    } else {
        requested_group
            .map(|gid| crate::services::VersionId::new(media.id, gid).id())
            .or(requested_stream)
    };
    if let Some(version) = version {
        base_item.id = version;
    }

    // For tracks, wrap the Source row(s) as HLS-transcoded MediaSources.
    // CDN URLs are IP-locked to the server; the client must go through the HLS pipeline.
    if media.kind == db::MediaKind::Track {
        let transcoding_url = format!(
            "/videos/{}/master.m3u8?MediaSourceId={}&VideoCodec=copy&AudioCodec=aac&ApiKey={}",
            media.id,
            media.id,
            device
                .access_token
                .expose()
        );
        let sources = media
            .sources
            .as_deref()
            .unwrap_or(&[]);
        let media_streams: Vec<api::MediaStream> = sources
            .first()
            .and_then(|s| {
                s.probe_data
                    .as_ref()
            })
            .map(|p| {
                let mut streams = p
                    .media_streams
                    .clone();
                for s in &mut streams {
                    if matches!(s.type_, api::MediaStreamType::Subtitle) {
                        s.is_text_subtitle_stream = s.is_text_subtitle_stream();
                    }
                }
                streams
            })
            .unwrap_or_else(|| {
                vec![api::MediaStream {
                    index: 0,
                    type_: api::MediaStreamType::Audio,
                    codec: Some("aac".to_string()),
                    channels: Some(2),
                    is_default: true,
                    display_title: Some("Audio".to_string()),
                    ..Default::default()
                }]
            });

        let mut source = api::MediaSourceInfo {
            id: media.id,
            e_tag: media.id,
            name: Some(
                media
                    .title
                    .clone(),
            ),
            protocol: api::MediaProtocol::Http,
            is_remote: true,
            supports_direct_play: true,
            supports_direct_stream: true,
            supports_transcoding: transcoding_enabled,
            transcoding_url: Some(transcoding_url),
            transcoding_sub_protocol: "hls".to_string(),
            transcoding_container: Some("ts".to_string()),
            run_time_ticks: sources
                .first()
                .and_then(|s| {
                    s.probe_data
                        .as_ref()
                })
                .and_then(|p| p.run_time_ticks)
                .or_else(|| {
                    media
                        .runtime
                        .and_then(|r| r.to_ticks(TickUnit::Seconds))
                }),
            media_streams,
            ..Default::default()
        };
        api::inject_lyric_stream(&mut source);
        base_item.media_sources = Some(vec![source]);
    }

    if media.kind == db::MediaKind::Episode {
        if let Some(sid) = media.grandparent_id {
            if let Ok(Some(s)) = db::Media::get_by_id(
                &state
                    .ctx
                    .db,
                &sid,
            )
            .await
            {
                base_item.series_name = Some(s.title);
                base_item.series_id = Some(s.id);
            }
        }
        if let Some(pid) = media.parent_id {
            if let Ok(Some(s)) = db::Media::get_by_id(
                &state
                    .ctx
                    .db,
                &pid,
            )
            .await
            {
                base_item.season_name = Some(s.title);
                base_item.season_id = Some(s.id);
            }
        }
    } else if media.kind == db::MediaKind::Season {
        if let Some(pid) = media.parent_id {
            if let Ok(Some(s)) = db::Media::get_by_id(
                &state
                    .ctx
                    .db,
                &pid,
            )
            .await
            {
                base_item.series_name = Some(s.title);
                base_item.series_id = Some(s.id);
            }
        }
    }
    if want_streams
        && media
            .sources
            .as_ref()
            .is_none_or(|s| s.is_empty())
        && !matches!(
            media.kind,
            db::MediaKind::TvChannel | db::MediaKind::TvProgram
        )
    {
        base_item.location_type = api::LocationType::Virtual;
        base_item.path = None;
        base_item.can_download = Some(false);
    }

    apply_permissions(&mut base_item, user);
    Ok(Some(base_item))
}

/// Jellyfin web requests `/Items/livetv` (literal string) when navigating to
/// the Live TV section — handle it before the `{id}` UUID route.
#[get("/items/livetv")]
pub async fn items_livetv(_session: auth::AuthSession) -> Result<impl IntoResponse> {
    Ok(Json(super::shows::livetv_view_item()))
}

#[get("/items/{id}")]
pub async fn items_get(
    State(state): State<AppState>,
    session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path(id): Path<Uuid>,
    Query(q): Query<api::GetItemsQuery>,
    Query(single): Query<SingleItemQuery>,
) -> Result<impl IntoResponse> {
    return Ok(Json(
        item_for_user(
            state,
            &user,
            &session.device,
            id,
            q.fields
                .as_deref(),
            !single.remux_skip_sources,
        )
        .await?
        .context_not_found("item not found")?,
    )
    .into_response());
}

#[get("/items/suggestions")]
pub async fn items_suggestions(
    State(_state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    //let b = state.tmdb.movie_popular_list().send().await.unwrap()
    //.into_inner()
    //.results
    //.map(|c| {
    //  api::BaseItemDto {
    //     name: c.title,
    //     ..Default::default()
    //   }
    //}
    //);
    //let tmdb_items = state.tmdb.movie_now_playing().send().await;
    Ok(Json(api::BaseItemDtoQueryResult {
        items: vec![],
        ..Default::default()
    }))
}

#[get("/persons")]
pub async fn persons(
    State(state): State<AppState>,
    session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Query(mut q): Query<api::GetItemsQuery>,
) -> Result<impl IntoResponse> {
    q.include_item_types = Some(vec![api::MediaType::Person]);
    let items = get_items(state.clone(), &user, &session.device, q.clone(), true)
        .await?
        .with_permissions()
        .with_client_patches()
        .build(
            &state
                .ctx
                .db,
        )
        .await;
    Ok(Json(serde_json::json!({
        "Items": items.serialized_items(),
        "TotalRecordCount": items.total_count,
        "StartIndex": q.start_index.unwrap_or_default(),
    })))
}

#[get("/items/filters")]
pub async fn items_filters(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Query(q): Query<api::GetItemsQuery>,
) -> Result<impl IntoResponse> {
    let kinds: Vec<db::MediaKind> = q
        .include_item_types
        .unwrap_or_default()
        .into_iter()
        .filter_map(|t| db::MediaKind::try_from(t).ok())
        .collect();

    let genres = db::Media::get_genres(
        &state
            .ctx
            .db,
        &kinds,
    )
    .await?;
    let years = db::Media::get_distinct_years(
        &state
            .ctx
            .db,
        &kinds,
    )
    .await?;

    Ok(Json(api::QueryFiltersLegacy {
        genres: Some(
            genres
                .into_iter()
                .map(|g| g.title)
                .collect(),
        ),
        years: Some(years),
        ..Default::default()
    }))
}

#[get("/library/mediafolders")]
pub async fn library_mediafolders(
    State(state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    let items = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &db::MediaFilter {
            kind: Some(vec![db::MediaKind::Collection, db::MediaKind::Folder]),
            promoted: Some(true),
            ..Default::default()
        },
    )
    .await?
    .records
    .into_iter()
    .map(|x| api::db_media_to_item(x, false, &db::Translations::none()))
    .collect::<Vec<_>>();

    let total = items.len() as i64;
    Ok(Json(api::BaseItemDtoQueryResult {
        items,
        total_record_count: total,
        ..Default::default()
    }))
}

#[get("/library/virtualfolders")]
pub async fn library_virtualfolders(
    State(state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    let folders = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &db::MediaFilter {
            kind: Some(vec![db::MediaKind::Collection, db::MediaKind::Folder]),
            promoted: Some(true),
            ..Default::default()
        },
    )
    .await?
    .records
    .into_iter()
    .map(media_to_virtual_folder)
    .collect::<Vec<_>>();

    Ok(Json(folders))
}

fn media_to_virtual_folder(m: db::Media) -> api::VirtualFolderInfo {
    let collection_type = m
        .collection_media_kind
        .clone()
        .and_then(api::db_media_kind_to_collection_type);
    api::VirtualFolderInfo {
        name: Some(
            m.title
                .clone(),
        ),
        item_id: Some(m.id.to_string()),
        collection_type,
        collection_kind: m
            .collection_kind
            .as_ref()
            .map(|k| k.to_string()),
        promoted: Some(m.is_promoted()),
        collection_max_items: m.collection_max_items,
        ..Default::default()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct VirtualFolderRequest {
    name: String,
    collection_type: Option<String>,
    collection_kind: Option<String>,
    promoted: Option<bool>,
    sort_order: Option<i64>,
}

#[post("/library/virtualfolders")]
pub async fn create_virtual_folder(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Json(payload): Json<VirtualFolderRequest>,
) -> Result<Json<api::VirtualFolderInfo>> {
    let collection_media_kind = payload
        .collection_type
        .as_deref()
        .and_then(|s| parse_collection_type(s));

    let collection_kind = payload
        .collection_kind
        .as_deref()
        .and_then(|s| db::CollectionKind::try_from(s).ok())
        .unwrap_or(db::CollectionKind::Smart);

    require_valid_group_kind(collection_media_kind.as_ref(), Some(&collection_kind))?;

    let promoted = payload
        .promoted
        .unwrap_or(false);

    let mut media = db::Media {
        title: payload.name,
        kind: db::MediaKind::Collection,
        collection_kind: Some(collection_kind.clone()),
        collection_media_kind,
        promoted,
        sort_order: payload.sort_order,
        ..Default::default()
    };

    media
        .save(
            &state
                .ctx
                .db,
        )
        .await?;

    Ok(Json(media_to_virtual_folder(media)))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UpdateVirtualFolderRequest {
    id: uuid::Uuid,
    name: String,
    collection_type: Option<String>,
    collection_kind: Option<String>,
    promoted: Option<bool>,
    collection_max_items: Option<i64>,
    sort_order: Option<i64>,
}

#[post("/library/virtualfolders/libraryoptions")]
pub async fn update_virtual_folder(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Json(payload): Json<UpdateVirtualFolderRequest>,
) -> Result<StatusCode> {
    let media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &payload.id,
    )
    .await?
    .context_not_found("Collection not found")?;

    if media.kind != db::MediaKind::Collection {
        return Err(anyhow::anyhow!("not a collection"))
            .context_bad_request("Item is not a collection");
    }

    let collection_media_kind = payload
        .collection_type
        .as_deref()
        .and_then(|s| parse_collection_type(s));

    let collection_kind = payload
        .collection_kind
        .as_deref()
        .and_then(|s| db::CollectionKind::try_from(s).ok());

    require_valid_group_kind(collection_media_kind.as_ref(), collection_kind.as_ref())?;

    let promoted = payload
        .promoted
        .unwrap_or(false);
    let updated_at = Utc::now().naive_utc();

    sqlx::query(
        "UPDATE media SET title = $1, promoted = $2, collection_media_kind = $3, collection_kind = $4, collection_max_items = $5, updated_at = $6, sort_order = $8 WHERE id = $7",
    )
    .bind(&payload.name)
    .bind(promoted)
    .bind(collection_media_kind.as_ref().map(|k| k.to_string()))
    .bind(collection_kind.as_ref().map(|k| k.to_string()))
    .bind(payload.collection_max_items)
    .bind(updated_at)
    .bind(payload.id)
    .bind(payload.sort_order)
    .execute(&state.ctx.db)
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

#[query]
#[derive(Debug)]
pub struct DeleteVirtualFolderQuery {
    name: String,
}

#[delete("/library/virtualfolders")]
pub async fn delete_virtual_folder(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Query(q): Query<DeleteVirtualFolderQuery>,
) -> Result<StatusCode> {
    let result = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &db::MediaFilter {
            kind: Some(vec![db::MediaKind::Collection]),
            ..Default::default()
        },
    )
    .await?
    .records
    .into_iter()
    .find(|m| m.title == q.name);

    let media = result.context_not_found("Collection not found")?;

    db::Media::delete(
        &state
            .ctx
            .db,
        &media.id,
    )
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

fn require_valid_group_kind(
    media_kind: Option<&db::CollectionMediaKind>,
    collection_kind: Option<&db::CollectionKind>,
) -> Result<()> {
    if media_kind == Some(&db::CollectionMediaKind::Collection)
        && !matches!(
            collection_kind,
            Some(&db::CollectionKind::Manual) | Some(&db::CollectionKind::Smart)
        )
    {
        return Err(anyhow::anyhow!(
            "collection_kind must be Manual or Smart when collection_type is collections"
        ))
        .context_bad_request(
            "Group containers must use Manual or Smart collection kind",
        );
    }
    Ok(())
}

fn parse_collection_type(s: &str) -> Option<db::CollectionMediaKind> {
    match s {
        "movies" => Some(db::CollectionMediaKind::Movie),
        "tvshows" => Some(db::CollectionMediaKind::Series),
        "episodes" => Some(db::CollectionMediaKind::Episode),
        "mixed" => Some(db::CollectionMediaKind::Mixed),
        "music" => Some(db::CollectionMediaKind::Music),
        "collections" => Some(db::CollectionMediaKind::Collection),
        "playlists" => Some(db::CollectionMediaKind::Playlist),
        _ => None,
    }
}

#[get("/genres")]
pub async fn genres(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Query(q): Query<api::GetItemsQuery>,
) -> Result<impl IntoResponse> {
    let parent = if let Some(pid) = q.parent_id {
        db::Media::get_by_id(
            &state
                .ctx
                .db,
            &pid,
        )
        .await?
    } else {
        None
    };

    // Smart collections have no parent_id-linked children; scope genres by content kind.
    let is_music = parent
        .as_ref()
        .map_or(false, |p| {
            p.collection_media_kind == Some(db::CollectionMediaKind::Music)
        });
    let genre_related_kinds = parent
        .as_ref()
        .and_then(|p| {
            if p.kind != db::MediaKind::Collection
                || p.collection_kind == Some(db::CollectionKind::Manual)
            {
                return None;
            }
            Some(match &p.collection_media_kind {
                Some(db::CollectionMediaKind::Music) => vec![
                    db::MediaKind::Track,
                    db::MediaKind::Album,
                    db::MediaKind::Artist,
                ],
                Some(db::CollectionMediaKind::Movie) => vec![db::MediaKind::Movie],
                Some(db::CollectionMediaKind::Series) => {
                    vec![db::MediaKind::Series, db::MediaKind::Episode]
                }
                Some(db::CollectionMediaKind::Mixed) => vec![
                    db::MediaKind::Movie,
                    db::MediaKind::Series,
                    db::MediaKind::Episode,
                ],
                _ => vec![
                    db::MediaKind::Movie,
                    db::MediaKind::Series,
                    db::MediaKind::Episode,
                ],
            })
        });

    let kind_filter = if is_music {
        vec![db::MediaKind::MusicGenre]
    } else {
        vec![db::MediaKind::Genre, db::MediaKind::MusicGenre]
    };
    let smart_filter = parent
        .as_ref()
        .and_then(|p| p.parse_smart_filter())
        .cloned();
    // Jellyfin only computes ItemCounts when asked — matches its own cost
    // tradeoff (four extra aggregate queries) and keeps the default response
    // shape unchanged for clients that don't request it.
    let want_item_counts = q
        .fields
        .as_deref()
        .map(|f| f.contains(&api::ItemFields::ItemCounts))
        .unwrap_or(false);
    let favorite = favorite_user_state(&q, user.id);
    let policy = user
        .policy
        .as_ref();

    let result = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &db::MediaFilter {
            kind: Some(kind_filter),
            limit: q.limit,
            offset: q.start_index,
            total_count: true,
            include_child_count: want_item_counts,
            include_relations: api::fields_include_relations(
                q.fields
                    .as_deref(),
            ),
            include_people: Some(api::fields_include_people(
                q.fields
                    .as_deref(),
            )),
            include_tags: Some(api::fields_include_tags(
                q.fields
                    .as_deref(),
            )),
            genre_related_kinds,
            parent_id: q.parent_id,
            parent,
            filter_rules: smart_filter,
            policy_filter: policy
                .and_then(|p| {
                    p.filter_rules
                        .as_ref()
                })
                .cloned(),
            user_id: Some(user.id),
            sort_by: q
                .sort_by
                .unwrap_or_default(),
            sort_order: q
                .sort_order
                .unwrap_or_default(),
            user_state: favorite,
            title_contains: q.search_term,
            metadata_language: user
                .metadata_language(
                    &state
                        .ctx
                        .db,
                )
                .await,
            ..Default::default()
        },
    )
    .await?;

    let translations = user
        .translations(
            &state
                .ctx
                .db,
            &result.records,
        )
        .await;
    let items = result
        .records
        .into_iter()
        .map(|m| {
            api::db_media_to_item_for_list(
                m,
                false,
                q.fields
                    .as_deref(),
                &translations,
            )
        })
        .collect::<Vec<_>>();
    Ok(Json(serde_json::json!({
        "Items": serialize_item_list(&items, q.fields.as_deref()),
        "TotalRecordCount": result.total_count,
        "StartIndex": q.start_index.unwrap_or_default(),
    })))
}

/// Favorite filter for the name-list endpoints (`/Studios`, `/Genres`), which
/// build their own `MediaFilter` instead of going through `get_items`. The
/// web client's Favorites tab sends `IsFavorite=true` (or `Filters=IsFavorite`)
/// to them; dropping it there lists every studio and genre as a favorite.
pub fn favorite_user_state(
    q: &api::GetItemsQuery,
    user_id: Uuid,
) -> Option<db::UserMediaStateFilter> {
    let favorite = q.favorite()?;
    Some(db::UserMediaStateFilter {
        user_id: Some(user_id),
        favorite: Some(favorite),
        ..Default::default()
    })
}

#[get("/musicgenres")]
pub async fn music_genres(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Query(q): Query<api::GetItemsQuery>,
) -> Result<impl IntoResponse> {
    let genre_related_kinds = if q
        .parent_id
        .is_some()
    {
        Some(vec![
            db::MediaKind::Track,
            db::MediaKind::Album,
            db::MediaKind::Artist,
        ])
    } else {
        None
    };
    let want_item_counts = q
        .fields
        .as_deref()
        .map(|f| f.contains(&api::ItemFields::ItemCounts))
        .unwrap_or(false);
    let policy = user
        .policy
        .as_ref();

    let result = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &db::MediaFilter {
            kind: Some(vec![db::MediaKind::MusicGenre]),
            limit: q.limit,
            offset: q.start_index,
            total_count: true,
            include_child_count: want_item_counts,
            include_relations: api::fields_include_relations(
                q.fields
                    .as_deref(),
            ),
            include_people: Some(api::fields_include_people(
                q.fields
                    .as_deref(),
            )),
            include_tags: Some(api::fields_include_tags(
                q.fields
                    .as_deref(),
            )),
            genre_related_kinds,
            policy_filter: policy
                .and_then(|p| {
                    p.filter_rules
                        .as_ref()
                })
                .cloned(),
            user_id: Some(user.id),
            sort_by: q
                .sort_by
                .unwrap_or_default(),
            sort_order: q
                .sort_order
                .unwrap_or_default(),
            title_contains: q.search_term,
            ..Default::default()
        },
    )
    .await?;

    let translations = user
        .translations(
            &state
                .ctx
                .db,
            &result.records,
        )
        .await;
    let items = result
        .records
        .into_iter()
        .map(|m| {
            api::db_media_to_item_for_list(
                m,
                false,
                q.fields
                    .as_deref(),
                &translations,
            )
        })
        .collect::<Vec<_>>();
    Ok(Json(serde_json::json!({
        "Items": serialize_item_list(&items, q.fields.as_deref()),
        "TotalRecordCount": result.total_count,
        "StartIndex": q.start_index.unwrap_or_default(),
    })))
}

/// `/MusicGenres/{name}` — returns a single music genre item by display name.
#[get("/musicgenres/{name}")]
pub async fn get_music_genre_by_name(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Path(name): Path<String>,
) -> Result<impl IntoResponse> {
    use crate::OptionExt;
    let id = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM media WHERE kind = 'genre' AND LOWER(title) = LOWER(?) LIMIT 1",
    )
    .bind(&name)
    .fetch_optional(
        &state
            .ctx
            .db,
    )
    .await?
    .context_not_found("Genre not found")?;
    let genre = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await?
    .context_not_found("Genre not found")?;
    Ok(Json(api::db_media_to_item(
        genre,
        false,
        &db::Translations::none(),
    )))
}

// Tailored per item kind, mirroring how real Jellyfin's built-in providers
// each declare a `Supports(item)`/`Type` — e.g. IMDb has no type
// restriction, TmdbSeriesExternalId only supports Series, etc. `ProviderIds`
// only ever carries `imdb`/`tmdb`/`tvdb` (see that struct in remux-sdks) —
// there's no separate collection/slug variant to key a
// `TmdbCollection`/`TvdbCollection`/`TvdbSlug` field off, so those are left
// out entirely rather than rendering as fields that can never hold a value.
// Collection is excluded entirely: `TmdbAddon::supports` (and every other
// meta addon) never fetches for `MediaKind::Collection`, so an id typed into
// that field here would never be acted on by anything.
fn external_id_infos_for_kind(kind: db::MediaKind) -> Vec<api::ExternalIdInfo> {
    let jellyfin_type = |t: &str| Some(t.to_string());
    match kind {
        db::MediaKind::Movie
        | db::MediaKind::Series
        | db::MediaKind::Season
        | db::MediaKind::Episode
        | db::MediaKind::Person => {
            let type_name = match kind {
                db::MediaKind::Movie => "Movie",
                db::MediaKind::Series => "Series",
                db::MediaKind::Season => "Season",
                db::MediaKind::Episode => "Episode",
                db::MediaKind::Person => "Person",
                _ => unreachable!(),
            };
            vec![
                api::ExternalIdInfo {
                    name: "IMDb".to_string(),
                    key: "Imdb".to_string(),
                    type_: None,
                    url_format_string: None,
                },
                api::ExternalIdInfo {
                    name: "TheMovieDb".to_string(),
                    key: "Tmdb".to_string(),
                    type_: jellyfin_type(type_name),
                    url_format_string: None,
                },
                api::ExternalIdInfo {
                    name: "TheTVDB".to_string(),
                    key: "Tvdb".to_string(),
                    type_: jellyfin_type(type_name),
                    url_format_string: None,
                },
            ]
        }
        _ => vec![],
    }
}

#[get("/items/{id}/metadataeditor")]
pub async fn items_metadata_editor(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    PlayableItemId { id, .. }: PlayableItemId,
) -> Result<impl IntoResponse> {
    let item = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await?
    .context_not_found("Item not found")?;

    let config = crate::db::Settings::get_config(
        &state
            .ctx
            .db,
    )
    .await?;
    let parental_rating_options =
        crate::localization::ratings::parental_ratings_for_country(
            config
                .metadata_country_code
                .as_deref(),
        );

    let countries: Vec<api::CountryInfo> = rust_iso3166::ALL
        .iter()
        .map(|c| api::CountryInfo {
            name: c
                .name
                .to_string(),
            display_name: c
                .name
                .to_string(),
            two_letter_iso_region_name: c
                .alpha2
                .to_string(),
            three_letter_iso_region_name: c
                .alpha3
                .to_string(),
        })
        .collect();

    let mut cultures: Vec<api::CultureDto> = isolang::languages()
        .filter_map(|lang| {
            let two = lang.to_639_1()?;
            Some(api::CultureDto {
                name: lang
                    .to_name()
                    .to_string(),
                display_name: lang
                    .to_name()
                    .to_string(),
                two_letter_iso_language_name: two.to_string(),
                three_letter_iso_language_name: lang
                    .to_639_3()
                    .to_string(),
                three_letter_iso_language_names: vec![
                    lang.to_639_3()
                        .to_string(),
                ],
            })
        })
        .collect();
    cultures.sort_by(|a, b| {
        a.display_name
            .cmp(&b.display_name)
    });

    let external_id_infos = external_id_infos_for_kind(item.kind);

    // Jellyfin only surfaces this when an item's containing library has no
    // configured content type at all (e.g. a "Mixed content" library) or the
    // item already has an explicit per-item override — it exists to resolve
    // an ambiguity Jellyfin's own file scanner can hit ("is this a movie or
    // an episode?"). Every `Media` row here already carries a definitively
    // resolved `kind` from the moment it's imported, regardless of which
    // addon produced it or how mixed that addon's source is, so this never
    // applies — stays empty like it does for the overwhelming majority of
    // real Jellyfin items too.
    Ok(Json(api::MetadataEditorInfo {
        parental_rating_options,
        countries,
        cultures,
        external_id_infos,
        content_type: None,
        content_type_options: vec![],
    }))
}

#[query]
#[derive(Debug, Default)]
pub struct GetSimilarItemsQuery {
    pub limit: Option<u32>,
    pub start_index: Option<u32>,
    #[serde(
        default,
        deserialize_with = "remux_sdks::remux::deserialize_separated_str"
    )]
    pub fields: Option<Vec<api::ItemFields>>,
}

#[get("/items/{id}/similar")]
pub async fn items_similar(
    State(state): State<AppState>,
    auth::TargetUser(user): auth::TargetUser,
    Path(requested): Path<Uuid>,
    Query(q): Query<GetSimilarItemsQuery>,
) -> Result<impl IntoResponse> {
    // A stream group's title is the one the named user browsed it under.
    let id =
        MediaResolveService::playable_item_id(&state.ctx, UserId(user.id), requested)
            .await;
    let limit = q
        .limit
        .unwrap_or(12)
        .min(50) as u32;
    let offset = q
        .start_index
        .unwrap_or(0);

    let (scored_ids, total) = db::Media::get_similar_by_genres(
        &state
            .ctx
            .db,
        &id,
        &user,
        limit,
        offset,
    )
    .await?;

    if scored_ids.is_empty() {
        return Ok(Json(serde_json::json!({
            "Items": [],
            "TotalRecordCount": total,
            "StartIndex": offset,
        })));
    }

    // Fetch full items in score order.
    let ids: Vec<Uuid> = scored_ids
        .iter()
        .map(|(id, _)| *id)
        .collect();
    let filter = db::MediaFilter {
        id: Some(ids),
        user_id: Some(user.id),
        include_user_state: true,
        include_relations: api::fields_include_relations(
            q.fields
                .as_deref(),
        ),
        include_people: Some(api::fields_include_people(
            q.fields
                .as_deref(),
        )),
        include_tags: Some(api::fields_include_tags(
            q.fields
                .as_deref(),
        )),
        ..Default::default()
    };
    let result = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &filter,
    )
    .await?;
    let translations = user
        .translations(
            &state
                .ctx
                .db,
            &result.records,
        )
        .await;
    // Reorder results to match score order.
    let rank: std::collections::HashMap<Uuid, usize> = scored_ids
        .into_iter()
        .enumerate()
        .map(|(i, (id, _))| (id, i))
        .collect();
    let mut items: Vec<api::BaseItemDto> = result
        .records
        .into_iter()
        .map(|m| {
            api::db_media_to_item_for_list(
                m,
                false,
                q.fields
                    .as_deref(),
                &translations,
            )
        })
        .collect();
    items.sort_by_key(|item| {
        rank.get(&item.id)
            .copied()
            .unwrap_or(usize::MAX)
    });

    Ok(Json(serde_json::json!({
        "Items": serialize_item_list(&items, q.fields.as_deref()),
        "TotalRecordCount": total,
        "StartIndex": offset,
    })))
}

#[get("/items/{id}/thememedia")]
pub async fn items_thememedia(
    State(state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    stub_json(State(state)).await
}

#[get("/channels")]
pub async fn channels(
    State(state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    mock_items(State(state)).await
}

async fn set_tags(db: &SqlitePool, id: Uuid, tags: &[String]) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM media_tags WHERE media_id = ?")
        .bind(id)
        .execute(db)
        .await?;
    for tag in tags {
        sqlx::query("INSERT OR IGNORE INTO media_tags (media_id, tag) VALUES (?, ?)")
            .bind(id)
            .bind(tag)
            .execute(db)
            .await?;
    }
    Ok(())
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
struct UpdateItemPerson {
    id: Option<Uuid>,
    name: String,
    #[serde(rename = "Type")]
    type_: Option<String>,
    role: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UpdateItemRequest {
    name: Option<String>,
    overview: Option<String>,
    premiere_date: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(
        default,
        deserialize_with = "remux_sdks::deserialize_option_i64_from_string"
    )]
    production_year: Option<i64>,
    official_rating: Option<String>,
    #[serde(
        default,
        deserialize_with = "remux_sdks::deserialize_option_number_from_string"
    )]
    community_rating: Option<f64>,
    #[serde(
        default,
        deserialize_with = "remux_sdks::deserialize_option_number_from_string"
    )]
    critic_rating: Option<f64>,
    tags: Option<Vec<String>>,
    genres: Option<Vec<String>>,
    people: Option<Vec<UpdateItemPerson>>,
    locked_fields: Option<Vec<db::MetadataField>>,
    lock_data: Option<bool>,
}

/// Remux extension: the metadata language an item edit's Name and Overview
/// are saved in, instead of the admin's own.
#[query]
#[derive(Debug)]
pub struct EditLanguageQuery {
    remux_metadata_language: Option<remux_sdks::remux::MetadataLanguage>,
}

#[post("/items/{id}")]
pub async fn update_item(
    State(state): State<AppState>,
    session: auth::AdminSession,
    PlayableItemId { id, .. }: PlayableItemId,
    Query(edit): Query<EditLanguageQuery>,
    Json(payload): Json<UpdateItemRequest>,
) -> Result<StatusCode> {
    let mut media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await?
    .context_not_found("Item not found")?;
    // Name and Overview are edited in the requested language, or else the
    // admin's own metadata language.
    let editor_language = session
        .editing_language(
            &state
                .ctx
                .db,
            edit.remux_metadata_language,
        )
        .await;

    // A generated collection cover shows the title in each language.
    let mut retitled_cover = false;
    if let Some(language) = &editor_language {
        retitled_cover = db::MediaTranslation::save_edit(
            &state
                .ctx
                .db,
            &media,
            language,
            payload
                .name
                .as_deref(),
            payload
                .overview
                .as_deref(),
        )
        .await
        .context_bad_request("Failed to save translation")?
            && media.kind == db::MediaKind::Collection;
    } else {
        if let Some(name) = payload.name {
            media.title = name;
        }
        if let Some(overview) = &payload.overview {
            media.description = db::NonEmptyString::try_new(overview.clone()).ok();
        }
    }
    // An empty overview is the editor clearing it.
    let clear_description = editor_language.is_none()
        && payload
            .overview
            .as_deref()
            .is_some_and(str::is_empty);
    if let Some(premiere_date) = payload.premiere_date {
        media.released_at = Some(premiere_date.naive_utc());
    } else if let Some(year) = payload.production_year {
        if let Some(dt) = chrono::NaiveDate::from_ymd_opt(year as i32, 1, 1)
            .and_then(|d| d.and_hms_opt(0, 0, 0))
        {
            media.released_at = Some(dt);
        }
    }
    merge_option(&mut media.certification, &payload.official_rating, true);
    merge_option(&mut media.rating_audience, &payload.community_rating, true);
    merge_option(&mut media.rating_critic, &payload.critic_rating, true);
    if let Some(locked_fields) = payload.locked_fields {
        media.locked_fields = locked_fields;
    }
    if let Some(lock_data) = payload.lock_data {
        media.is_locked = lock_data;
    }
    media
        .save(
            &state
                .ctx
                .db,
        )
        .await
        .context_bad_request("Failed to save item")?;
    if retitled_cover && let Some(language) = &editor_language {
        ImageService::retitle_language_cover(
            &state
                .ctx
                .config
                .data_dir,
            &media,
            language,
            &state
                .ctx
                .db,
        )
        .await
        .context_internal("Failed to regenerate collection image")?;
    }
    if clear_description {
        db::Media::clear_description(
            &state
                .ctx
                .db,
            &media.id,
        )
        .await?;
    }

    if let Some(tags) = &payload.tags {
        set_tags(
            &state
                .ctx
                .db,
            id,
            tags,
        )
        .await
        .context_bad_request("Failed to update tags")?;
    }

    if let Some(genres) = &payload.genres {
        // The form posts back the genre names it showed, which for a
        // translated admin are translations of existing genres.
        let genres = match &editor_language {
            Some(language) => db::MediaTranslation::server_genre_names(
                &state
                    .ctx
                    .db,
                id,
                genres,
                language,
            )
            .await
            .context_bad_request("Failed to resolve genres")?,
            None => genres.clone(),
        };
        let genres = &genres;
        db::MediaRelation::delete_by_right_kinds(
            &state
                .ctx
                .db,
            id,
            &[db::MediaKind::Genre, db::MediaKind::MusicGenre],
        )
        .await?;
        if !genres.is_empty() {
            let pairs =
                db::build_genre_relations_from_names(id, genres, db::MediaKind::Genre);
            let medias: Vec<_> = pairs
                .iter()
                .map(|(_, m)| m.clone())
                .collect();
            let rels: Vec<_> = pairs
                .into_iter()
                .map(|(r, _)| r)
                .collect();
            db::Media::upsert(
                &state
                    .ctx
                    .db,
                &medias,
            )
            .await
            .inspect_err(|e| warn!(error = %e, "failed to upsert genre media"))
            .ok();
            db::MediaRelation::upsert(
                &state
                    .ctx
                    .db,
                &rels,
            )
            .await
            .inspect_err(|e| warn!(error = %e, "failed to upsert genre relations"))
            .ok();
        }
    }

    if let Some(people) = &payload.people {
        let mut person_rels: Vec<db::MediaRelation> = Vec::new();
        if !people.is_empty() {
            // A supplied Id must point at an existing person; otherwise the
            // replace below would drop the old People for a bogus relation.
            let supplied_ids: Vec<Uuid> = people
                .iter()
                .filter_map(|p| p.id)
                .collect();
            let mut known_ids = std::collections::HashSet::new();
            for chunk in supplied_ids.chunks(50) {
                let mut qb = sqlx::QueryBuilder::new(
                    "SELECT id FROM media WHERE kind = 'person' AND id IN (",
                );
                let mut sep = qb.separated(", ");
                for pid in chunk {
                    sep.push_bind(*pid);
                }
                qb.push(")");
                let rows: Vec<Uuid> = qb
                    .build_query_scalar()
                    .fetch_all(
                        &state
                            .ctx
                            .db,
                    )
                    .await
                    .context_internal("Failed to look up people")?;
                known_ids.extend(rows);
            }
            if let Some(bad) = supplied_ids
                .iter()
                .find(|pid| !known_ids.contains(*pid))
            {
                return Err(anyhow::anyhow!("{bad} is not a person"))
                    .context_bad_request("People contains an Id that is not a person");
            }

            // Resolve person IDs: prefer the Id supplied by the client (which the
            // client echoes back from our own response), then fall back to a name
            // lookup so we don't create a duplicate record and lose images.
            let names_needing_lookup: Vec<&str> = people
                .iter()
                .filter(|p| {
                    p.id.is_none()
                })
                .map(|p| {
                    p.name
                        .as_str()
                })
                .collect();

            let name_to_id: std::collections::HashMap<String, Uuid> =
                if names_needing_lookup.is_empty() {
                    Default::default()
                } else {
                    let mut map = std::collections::HashMap::new();
                    for chunk in names_needing_lookup.chunks(50) {
                        let mut qb = sqlx::QueryBuilder::new(
                            "SELECT id, title FROM media WHERE kind = 'person' AND lower(title) IN (",
                        );
                        let mut sep = qb.separated(", ");
                        for name in chunk {
                            sep.push_bind(name.to_lowercase());
                        }
                        qb.push(")");
                        let rows: Vec<(Uuid, String)> = qb
                            .build_query_as()
                            .fetch_all(
                                &state
                                    .ctx
                                    .db,
                            )
                            .await
                            .context_internal("Failed to look up people")?;
                        for (pid, title) in rows {
                            map.insert(title.to_lowercase(), pid);
                        }
                    }
                    map
                };

            let mut person_medias: Vec<db::Media> = Vec::new();
            for (i, p) in people
                .iter()
                .enumerate()
            {
                let pid =
                    p.id.or_else(|| {
                        name_to_id
                            .get(
                                &p.name
                                    .to_lowercase(),
                            )
                            .copied()
                    })
                    .unwrap_or_else(|| {
                        crate::common::stable_media_uuid(
                            &db::MediaKind::Person,
                            &p.name
                                .to_lowercase(),
                        )
                    });
                let role = p
                    .type_
                    .as_deref()
                    .map(|t| match t {
                        "Director" => db::RelationRole::Director,
                        "Writer" => db::RelationRole::Writer,
                        "Producer" => db::RelationRole::Producer,
                        "Creator" => db::RelationRole::Creator,
                        _ => db::RelationRole::Actor,
                    });
                // Only push a media stub for truly new persons (no existing record).
                if p.id
                    .is_none()
                    && !name_to_id.contains_key(
                        &p.name
                            .to_lowercase(),
                    )
                {
                    person_medias.push(db::Media {
                        id: pid,
                        title: p
                            .name
                            .clone(),
                        kind: db::MediaKind::Person,
                        ..Default::default()
                    });
                }
                person_rels.push(db::MediaRelation {
                    left_media_id: id,
                    right_media_id: pid,
                    weight: Some(i as i64),
                    role,
                    character: p
                        .role
                        .clone(),
                    ..Default::default()
                });
            }
            if !person_medias.is_empty() {
                db::Media::upsert(
                    &state
                        .ctx
                        .db,
                    &person_medias,
                )
                .await
                .context_internal("Failed to save people")?;
            }
        }
        // Delete + insert in one transaction: dropping this request (client
        // disconnect/timeout) or a failed insert keeps the old People.
        db::MediaRelation::replace_by_right_kinds(
            &state
                .ctx
                .db,
            id,
            &[db::MediaKind::Person],
            &person_rels,
        )
        .await
        .context_internal("Failed to update people")?;
    }

    Ok(StatusCode::NO_CONTENT)
}

#[query]
#[derive(Debug, Default)]
pub struct ContentTypeQuery {
    content_type: Option<String>,
}

#[post("/items/{id}/contenttype")]
pub async fn update_item_content_type(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Path(id): Path<Uuid>,
    Query(q): Query<ContentTypeQuery>,
) -> Result<StatusCode> {
    let raw = q
        .content_type
        .unwrap_or_default();
    info!(id = %id, content_type = %raw, "update_item_content_type");
    if raw.is_empty() {
        return Ok(StatusCode::NO_CONTENT);
    }
    let kind = db::MediaKind::try_from(raw.as_str())
        .or_else(|_| db::MediaKind::try_from(raw.to_lowercase()))
        .map_err(|_| anyhow::anyhow!("invalid content type: {raw}"))
        .context_bad_request("Invalid content type")?;
    sqlx::query("UPDATE media SET kind = ? WHERE id = ?")
        .bind(kind.to_string())
        .bind(id)
        .execute(
            &state
                .ctx
                .db,
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PatchItemRequest {
    name: Option<String>,
    collection_type: Option<String>,
    collection_kind: Option<String>,
    smart_filter: Option<api::CollectionFilter>,
    promoted: Option<bool>,
    tags: Option<Vec<String>>,
    digital_released_at: Option<chrono::DateTime<chrono::Utc>>,
    sort_order: Option<i64>,
    latest_auto_unplayed: Option<bool>,
    latest_sort_digital: Option<bool>,
    collection_default_sort: Option<Vec<api::ItemSortBy>>,
    collection_default_sort_order: Option<Vec<api::SortOrder>>,
    image_config: Option<sdks::remux::CollectionImageConfig>,
}

#[patch("/items/{id}")]
pub async fn patch_item(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Path(id): Path<Uuid>,
    Json(payload): Json<PatchItemRequest>,
) -> Result<StatusCode> {
    if payload.latest_auto_unplayed == Some(true)
        || payload.latest_sort_digital == Some(true)
    {
        let effective_kind = if let Some(ct) = &payload.collection_type {
            parse_collection_type(ct)
        } else {
            let item = db::Media::get_by_id(
                &state
                    .ctx
                    .db,
                &id,
            )
            .await?
            .ok_or_else(|| anyhow::anyhow!("item not found"))
            .context_not_found("Item not found")?;
            item.collection_media_kind
        };
        if effective_kind == Some(db::CollectionMediaKind::Collection) {
            return Err(anyhow::anyhow!(
                "latest_auto_unplayed and latest_sort_digital are not valid for group containers"
            ))
            .context_bad_request("Latest settings cannot be applied to group containers");
        }
    }

    // A collection's first image config keeps the cover it already has as
    // the configurator's source; the invalidation below drops that Primary.
    if payload
        .image_config
        .is_some()
    {
        if let Some(item) = db::Media::get_by_id(
            &state
                .ctx
                .db,
            &id,
        )
        .await?
        {
            ImageService::adopt_existing_cover(
                &state
                    .ctx
                    .config
                    .data_dir,
                &item,
                &state
                    .ctx
                    .db,
            )
            .await
            .context_internal("failed to keep the existing collection image")?;
        }
    }

    let updated_at = Utc::now().naive_utc();
    let mut qb = sqlx::QueryBuilder::new("UPDATE media SET updated_at = ");
    qb.push_bind(updated_at);

    if let Some(name) = &payload.name {
        qb.push(", title = ")
            .push_bind(name);
    }
    if let Some(ct) = &payload.collection_type {
        let media_kind = parse_collection_type(ct);
        {
            let parsed_kind = payload
                .collection_kind
                .as_deref()
                .and_then(|s| db::CollectionKind::try_from(s).ok());
            require_valid_group_kind(media_kind.as_ref(), parsed_kind.as_ref())?;
        }
        qb.push(", collection_media_kind = ")
            .push_bind(
                media_kind
                    .as_ref()
                    .map(|k| k.to_string()),
            );
    }
    if let Some(ck) = &payload.collection_kind {
        qb.push(", collection_kind = ")
            .push_bind(ck);
    }
    if let Some(sf) = &payload.smart_filter {
        qb.push(", collection_smart_filter = ")
            .push_bind(sqlx::types::Json(sf));
    }
    if let Some(prm) = payload.promoted {
        qb.push(", promoted = ")
            .push_bind(if prm { 1i64 } else { 0i64 });
    }
    if let Some(dra) = payload.digital_released_at {
        qb.push(", digital_released_at = ")
            .push_bind(dra.naive_utc());
    }
    if let Some(so) = payload.sort_order {
        qb.push(", sort_order = ")
            .push_bind(so);
    }
    if let Some(v) = payload.latest_auto_unplayed {
        qb.push(", collection_latest_auto_unplayed = ")
            .push_bind(v);
    }
    if let Some(v) = payload.latest_sort_digital {
        qb.push(", collection_latest_sort_digital = ")
            .push_bind(v);
    }
    if let Some(ref v) = payload.collection_default_sort {
        qb.push(", collection_default_sort = ")
            .push_bind(sqlx::types::Json(v));
    }
    if let Some(ref v) = payload.collection_default_sort_order {
        qb.push(", collection_default_sort_order = ")
            .push_bind(sqlx::types::Json(v));
    }
    if let Some(ref cfg) = payload.image_config {
        qb.push(", collection_image_config = ")
            .push_bind(sqlx::types::Json(cfg));
    }

    qb.push(" WHERE id = ")
        .push_bind(id);
    qb.build()
        .execute(
            &state
                .ctx
                .db,
        )
        .await?;

    // Invalidate cached generated image when image config changes.
    if payload
        .image_config
        .is_some()
    {
        let _ = ImageService::invalidate_collection_image(
            &state
                .ctx
                .config
                .data_dir,
            id,
            &state
                .ctx
                .db,
        )
        .await;
    }

    if let Some(tags) = &payload.tags {
        set_tags(
            &state
                .ctx
                .db,
            id,
            tags,
        )
        .await
        .context_bad_request("Failed to update tags")?;
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Background-warms the caches PlaybackInfo will hit right after this item is
/// opened. Subtitles aren't warmed: they're fetched per release while the
/// stream is probed, so there's nothing item-level to warm.
fn warm_providers_cache(ctx: &crate::AppContext, media: &db::Media) {
    // Live TV sources do not have intro markers or a parent metadata tree to
    // warm. Avoid a pointless addon fan-out whenever
    // a client opens a channel/program detail page.
    if media.is_live() {
        return;
    }
    let mut media = media.clone();
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let _ = media
            .grandparent(&ctx.db)
            .await;
        let _ = ctx
            .addons
            .fetch_segments(&media, &ctx, true)
            .await;
    });
}

#[query]
#[derive(Default)]
pub struct SegmentQuery {
    #[serde(rename = "includeSegmentTypes", default)]
    include_segment_types: Vec<remux_sdks::remux::MediaSegmentType>,
}

fn segments_to_dtos(
    item_id: Uuid,
    source_id: Uuid,
    segs: &remux_sdks::remux::MediaSegments,
    type_filter: Option<&[remux_sdks::remux::MediaSegmentType]>,
) -> Vec<remux_sdks::remux::MediaSegmentDto> {
    use remux_sdks::remux::MediaSegmentDto;
    use uuid::Uuid;

    segs.to_pairs()
        .into_iter()
        .filter(|(t, _)| type_filter.map_or(true, |f| f.contains(t)))
        .map(|(t, seg)| {
            // Derive a stable UUID from (source_id, type discriminant).
            let mut bytes = [0u8; 16];
            let src = source_id.as_bytes();
            for (i, b) in src
                .iter()
                .enumerate()
            {
                bytes[i] ^= b;
            }
            bytes[15] ^= t as u8;
            MediaSegmentDto {
                id: Uuid::from_bytes(bytes),
                item_id,
                r#type: t,
                start_ticks: seg.start_ticks,
                end_ticks: seg.end_ticks,
            }
        })
        .collect()
}

/// The release whose segments `/MediaSegments` answers with for `item_id`:
/// the one this user's playback session for the item is playing (this
/// device's first), as `StreamService::played_release` finds it, which covers
/// auto-play and a fallback to another release; else the release PlaybackInfo
/// last gave this device for it (`device_stream`). `None` when neither is
/// known, or the session only names the item itself.
fn segment_release(
    ctx: &crate::AppContext,
    device_id: &str,
    user_id: Uuid,
    item_id: Uuid,
) -> Option<Uuid> {
    ctx.sessions
        .get_all()
        .into_iter()
        .filter(|s| {
            s.item_id == item_id && (s.device_id == device_id || s.user_id == user_id)
        })
        .max_by_key(|s| (s.device_id == device_id, s.last_activity))
        .and_then(|s| {
            StreamService::played_release(
                ctx,
                &s.play_session_id,
                s.item_id,
                s.media_source_id
                    .as_deref(),
            )
        })
        .filter(|release| *release != item_id)
        .or_else(|| {
            ctx.store
                .get::<Uuid>(crate::store_keys::device_stream(item_id, device_id))
                .map(|id| *id)
        })
}

#[get("/mediasegments/{id}")]
pub async fn media_segments(
    session: auth::AuthSession,
    PlayableItemId { id, requested }: PlayableItemId,
    Query(q): Query<SegmentQuery>,
    State(state): State<crate::AppState>,
) -> Result<impl IntoResponse> {
    let type_filter = if q
        .include_segment_types
        .is_empty()
    {
        None
    } else {
        Some(q.include_segment_types)
    };
    let filter_ref = type_filter.as_deref();

    let mut media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await?
    .unwrap_or_else(|| db::Media {
        id,
        ..Default::default()
    });
    let _ = media
        .grandparent(
            &state
                .ctx
                .db,
        )
        .await;

    // The release being played, so the segments are that file's and not
    // another cut's.
    let release = segment_release(
        &state.ctx,
        &session
            .device
            .id,
        session
            .user
            .id,
        media.id,
    );
    let segs = state
        .ctx
        .addons
        .fetch_segments_for(&media, release, &state.ctx, false)
        .await;
    let dtos = segments_to_dtos(requested, requested, &segs, filter_ref);

    let count = dtos.len();
    Ok(Json(serde_json::json!({
        "Items": dtos,
        "TotalRecordCount": count,
        "StartIndex": 0,
    })))
}

#[cfg(test)]
mod tests {
    use crate::ids::{ItemId, StreamGroupId, UserId};
    use std::collections::HashMap;

    /// Segments follow the release being played: auto-play (the session
    /// names the item, PlaybackInfo's pick is kept per session), a version the
    /// device chose (`device_stream`), and nothing known.
    #[tokio::test]
    async fn segments_come_from_the_release_being_played() {
        use crate::playback_session::PlaybackSession;
        use uuid::Uuid;
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let (film, user) = (Uuid::new_v4(), Uuid::new_v4());
        let (picked, chosen) = (Uuid::new_v4(), Uuid::new_v4());
        let day = std::time::Duration::from_secs(24 * 3600);

        // Nothing known: the title's segments, as before.
        assert_eq!(super::segment_release(ctx, "tv", user, film), None);

        // A version the device chose, with no session playing.
        ctx.store
            .save(crate::store_keys::device_stream(film, "tv"), chosen, day);
        assert_eq!(super::segment_release(ctx, "tv", user, film), Some(chosen));

        // Auto-play: the session reports the item as its source, and
        // PlaybackInfo's pick for that session is the release playing.
        let mut playing =
            PlaybackSession::playing_for_test("ps-auto", film, Some(film.to_string()));
        playing.device_id = "tv".into();
        playing.user_id = user;
        ctx.sessions
            .insert(playing)
            .await;
        assert_eq!(
            super::segment_release(ctx, "tv", user, film),
            Some(chosen),
            "a session that only names the item falls back to the device's release"
        );
        ctx.store
            .save(
                crate::store_keys::session_selected_stream("ps-auto", film),
                picked,
                day,
            );
        assert_eq!(super::segment_release(ctx, "tv", user, film), Some(picked));

        // The same user on another device, and another user, for the item.
        assert_eq!(
            super::segment_release(ctx, "phone", user, film),
            Some(picked)
        );
        assert_eq!(
            super::segment_release(ctx, "phone", Uuid::new_v4(), film),
            None
        );
    }

    #[test]
    fn batch_delete_refuses_the_watchlist_playlist() {
        use super::refuse_watchlist_delete;
        use axum::response::IntoResponse;
        let other = uuid::Uuid::new_v4();
        assert!(refuse_watchlist_delete(&[other]).is_ok());
        assert!(refuse_watchlist_delete(&[]).is_ok());
        for ids in [
            vec![crate::db::WATCHLIST_PLAYLIST_ID],
            vec![other, crate::db::WATCHLIST_PLAYLIST_ID],
        ] {
            let err = refuse_watchlist_delete(&ids).unwrap_err();
            assert_eq!(
                err.into_response()
                    .status(),
                axum::http::StatusCode::FORBIDDEN
            );
        }
    }

    #[test]
    fn person_filmography_query_is_one_person_without_other_filters() {
        use super::person_filmography_query;
        use crate::api;
        let id = uuid::Uuid::new_v4();
        let person = api::GetItemsQuery {
            person_ids: Some(vec![id.to_string()]),
            include_item_types: Some(vec![api::MediaType::Movie]),
            ..Default::default()
        };
        assert_eq!(person_filmography_query(&person), Some(id));
        for narrowed in [
            api::GetItemsQuery {
                is_favorite: Some(true),
                ..person.clone()
            },
            api::GetItemsQuery {
                genres: Some(vec!["Drama".into()]),
                ..person.clone()
            },
            api::GetItemsQuery {
                search_term: Some("x".into()),
                ..person.clone()
            },
            api::GetItemsQuery {
                person_ids: Some(vec![
                    id.to_string(),
                    uuid::Uuid::new_v4().to_string(),
                ]),
                ..person.clone()
            },
            // Filters the old check let through.
            api::GetItemsQuery {
                media_types: Some(vec![api::MediaType::Movie]),
                ..person.clone()
            },
            api::GetItemsQuery {
                max_official_rating: Some("PG".into()),
                ..person.clone()
            },
            api::GetItemsQuery {
                has_theme_song: Some(true),
                ..person.clone()
            },
            api::GetItemsQuery {
                adjacent_to: Some(id.to_string()),
                ..person.clone()
            },
            api::GetItemsQuery {
                parent_index_number: Some(1),
                ..person.clone()
            },
            api::GetItemsQuery {
                is_ignored: Some(false),
                ..person.clone()
            },
            api::GetItemsQuery {
                promoted: Some(true),
                ..person.clone()
            },
        ] {
            assert_eq!(person_filmography_query(&narrowed), None, "{narrowed:?}");
        }
        // Paging, sort, display options and empty lists keep it plain.
        let paged = api::GetItemsQuery {
            recursive: true,
            start_index: Some(20),
            limit: Some(20),
            sort_by: Some(vec![api::ItemSortBy::PremiereDate]),
            sort_order: Some(vec![api::SortOrder::Descending]),
            fields: Some(vec![api::ItemFields::Overview]),
            enable_total_record_count: Some(true),
            genres: Some(vec![]),
            exclude_item_types: Some(vec![api::MediaType::Episode]),
            ..person.clone()
        };
        assert_eq!(person_filmography_query(&paged), Some(id));
        assert_eq!(
            person_filmography_query(&api::GetItemsQuery::default()),
            None
        );
    }

    #[test]
    fn remote_credits_follow_the_library_titles_across_pages() {
        use super::remote_credits_page;
        let page = |start, local_total, local_on_page| -> Vec<u32> {
            remote_credits_page(
                vec![1, 2, 3, 4, 5],
                start,
                Some(3),
                local_total,
                local_on_page,
            )
            .collect()
        };
        // 4 library titles, 3 per page: page 1 is all library, page 2 is the
        // last library title then remote ones, page 3 only remote ones.
        assert!(page(0, 4, 3).is_empty());
        assert_eq!(page(3, 4, 1), vec![1, 2]);
        assert_eq!(page(6, 4, 0), vec![3, 4, 5]);
        let all: Vec<u32> = remote_credits_page(vec![1, 2], 0, None, 4, 4).collect();
        assert_eq!(all, vec![1, 2]);
    }

    #[test]
    fn year_run_is_consecutive_years_up_to_a_decade() {
        use super::year_run;
        let decade: Vec<i64> = (1920..=1929).collect();
        assert_eq!(year_run(&decade), Some((1920, 1929)));
        assert_eq!(
            year_run(&[1929, 1920, 1921, 1922, 1923, 1924, 1925, 1926, 1927, 1928]),
            Some((1920, 1929))
        );
        assert_eq!(year_run(&[1999]), Some((1999, 1999)));
        assert_eq!(year_run(&[1990, 1990, 1991]), Some((1990, 1991)));
        assert_eq!(year_run(&[1990, 1992]), None, "a gap");
        let two_decades: Vec<i64> = (1920..=1939).collect();
        assert_eq!(year_run(&two_decades), None, "longer than a decade");
        assert_eq!(year_run(&[]), None);
    }

    #[test]
    fn genre_listing_query_takes_a_decade_without_a_genre() {
        use super::{GenreListing, GenreRef, genre_listing_query};
        use crate::{api, db};
        use remux_sdks::remux::{CollectionFilter, FilterGroup};
        let library = db::Media {
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Smart),
            collection_media_kind: Some(db::CollectionMediaKind::Movie),
            collection_smart_filter: Some(CollectionFilter {
                groups: vec![FilterGroup::default()],
                ..Default::default()
            }),
            promoted: true,
            ..Default::default()
        };
        // A client's decade grid: the decade's years, the kind, paging and
        // the newest added first.
        let decade = api::GetItemsQuery {
            years: Some((1920..=1929).collect()),
            include_item_types: Some(vec![api::MediaType::Movie]),
            recursive: true,
            start_index: Some(0),
            limit: Some(42),
            enable_total_record_count: Some(true),
            sort_by: Some(vec![api::ItemSortBy::DateCreated]),
            sort_order: Some(vec![api::SortOrder::Descending]),
            ..Default::default()
        };
        let twenties = Some(GenreListing {
            genre: GenreRef::Years(1920, 1929),
            kinds: vec![db::MediaKind::Movie],
        });
        assert_eq!(
            genre_listing_query(&decade, Some(&library), false),
            twenties
        );
        // Across the server, the kinds asked for.
        assert_eq!(genre_listing_query(&decade, None, false), twenties);
        // A decade and a genre together stay library-only, as do years that
        // aren't one run, and an order the remote titles would break.
        let with_genre = api::GetItemsQuery {
            genres: Some(vec!["Horror".into()]),
            ..decade.clone()
        };
        assert_eq!(
            genre_listing_query(&with_genre, Some(&library), false),
            None
        );
        let gappy = api::GetItemsQuery {
            years: Some(vec![1920, 1925]),
            ..decade.clone()
        };
        assert_eq!(genre_listing_query(&gappy, Some(&library), false), None);
        let by_name = api::GetItemsQuery {
            sort_by: Some(vec![api::ItemSortBy::SortName]),
            sort_order: Some(vec![api::SortOrder::Ascending]),
            ..decade.clone()
        };
        assert_eq!(genre_listing_query(&by_name, Some(&library), false), None);
        // No years at all is no listing (and no genre either).
        let nothing = api::GetItemsQuery {
            years: Some(vec![]),
            ..decade.clone()
        };
        assert_eq!(genre_listing_query(&nothing, Some(&library), false), None);
    }

    #[test]
    fn genre_listing_query_is_one_genre_of_movies_or_shows() {
        use super::{GenreListing, GenreRef, genre_listing_query};
        use crate::{api, db};
        use remux_sdks::remux::{CollectionFilter, FilterGroup, FilterRule};
        let library = db::Media {
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Smart),
            collection_media_kind: Some(db::CollectionMediaKind::Series),
            collection_smart_filter: Some(CollectionFilter {
                groups: vec![FilterGroup::default()],
                ..Default::default()
            }),
            promoted: true,
            ..Default::default()
        };
        let genre = uuid::Uuid::new_v4();
        // Jellyfin web's genre page in a library: the kinds a genre can
        // hold, paging, display options and its default order.
        let listing = api::GetItemsQuery {
            user_id: Some(uuid::Uuid::new_v4()),
            parent_id: Some(library.id),
            genre_ids: Some(vec![genre.to_string()]),
            include_item_types: Some(vec![
                api::MediaType::AudioBook,
                api::MediaType::Book,
                api::MediaType::BoxSet,
                api::MediaType::Movie,
                api::MediaType::Series,
                api::MediaType::Video,
            ]),
            recursive: true,
            start_index: Some(100),
            limit: Some(100),
            fields: Some(vec![
                api::ItemFields::PrimaryImageAspectRatio,
                api::ItemFields::SortName,
            ]),
            image_type_limit: Some(1),
            sort_by: Some(vec![api::ItemSortBy::IsFolder, api::ItemSortBy::SortName]),
            sort_order: Some(vec![api::SortOrder::Ascending]),
            ..Default::default()
        };
        let reality = Some(GenreListing {
            genre: GenreRef::Id(genre),
            kinds: vec![db::MediaKind::Series],
        });
        // Listed in the library's own order, as that order leaves the
        // client's "no preference"...
        assert_eq!(genre_listing_query(&listing, Some(&library), true), reality);
        // ...but by name in a library without one.
        assert_eq!(genre_listing_query(&listing, Some(&library), false), None);
        // Unwatched keeps it: a played title is always stored.
        let unplayed = api::GetItemsQuery {
            filters: Some(vec![api::ItemFilter::IsUnplayed]),
            ..listing.clone()
        };
        assert_eq!(
            genre_listing_query(&unplayed, Some(&library), true),
            reality
        );
        // No kinds, or only the library's, mean the library's.
        for types in [None, Some(vec![]), Some(vec![api::MediaType::Series])] {
            let sorted = api::GetItemsQuery {
                include_item_types: types,
                ..listing.clone()
            };
            assert_eq!(
                genre_listing_query(&sorted, Some(&library), true),
                reality,
                "{sorted:?}"
            );
        }
        let by_name = api::GetItemsQuery {
            genre_ids: None,
            genres: Some(vec!["Reality".into()]),
            ..listing.clone()
        };
        assert_eq!(
            genre_listing_query(&by_name, Some(&library), true),
            Some(GenreListing {
                genre: GenreRef::Name("Reality".into()),
                kinds: vec![db::MediaKind::Series],
            })
        );
        // The most popular or trending first, or the newest added first,
        // keep it in any library.
        for order in [
            api::ItemSortBy::PopularityWeek,
            api::ItemSortBy::TrendingWeek,
            api::ItemSortBy::DateCreated,
        ] {
            let sorted = api::GetItemsQuery {
                sort_by: Some(vec![order]),
                sort_order: Some(vec![api::SortOrder::Descending]),
                ..listing.clone()
            };
            assert_eq!(
                genre_listing_query(&sorted, Some(&library), false),
                reality,
                "{sorted:?}"
            );
        }
        // A name, date or rating order the client chose would be broken
        // where the library's titles end, and so would the oldest added
        // first.
        for order in [
            (api::ItemSortBy::SortName, api::SortOrder::Ascending),
            (api::ItemSortBy::PremiereDate, api::SortOrder::Descending),
            (api::ItemSortBy::CommunityRating, api::SortOrder::Descending),
            (api::ItemSortBy::DateCreated, api::SortOrder::Ascending),
        ] {
            let sorted = api::GetItemsQuery {
                sort_by: Some(vec![order.0]),
                sort_order: Some(vec![order.1]),
                ..listing.clone()
            };
            assert_eq!(
                genre_listing_query(&sorted, Some(&library), false),
                None,
                "{sorted:?}"
            );
        }
        for narrowed in [
            api::GetItemsQuery {
                filters: Some(vec![api::ItemFilter::IsPlayed]),
                ..listing.clone()
            },
            api::GetItemsQuery {
                filters: Some(vec![
                    api::ItemFilter::IsUnplayed,
                    api::ItemFilter::IsFavorite,
                ]),
                ..listing.clone()
            },
            api::GetItemsQuery {
                years: Some(vec![1990]),
                ..listing.clone()
            },
            api::GetItemsQuery {
                genre_ids: Some(vec![
                    genre.to_string(),
                    uuid::Uuid::new_v4().to_string(),
                ]),
                ..listing.clone()
            },
            api::GetItemsQuery {
                genres: Some(vec!["Reality".into()]),
                ..listing.clone()
            },
            api::GetItemsQuery {
                genre_ids: Some(vec!["not-an-id".into()]),
                ..listing.clone()
            },
            api::GetItemsQuery {
                genre_ids: None,
                ..listing.clone()
            },
            api::GetItemsQuery {
                include_item_types: Some(vec![api::MediaType::Movie]),
                ..listing.clone()
            },
            api::GetItemsQuery {
                exclude_item_types: Some(vec![api::MediaType::Episode]),
                ..listing.clone()
            },
            api::GetItemsQuery {
                tags: Some(vec!["kids".into()]),
                ..listing.clone()
            },
            api::GetItemsQuery {
                official_ratings: Some(vec!["PG".into()]),
                ..listing.clone()
            },
            api::GetItemsQuery {
                search_term: Some("x".into()),
                ..listing.clone()
            },
            api::GetItemsQuery {
                name_starts_with_or_greater: Some("M".into()),
                ..listing.clone()
            },
            api::GetItemsQuery {
                is_watchlist: Some(true),
                ..listing.clone()
            },
            api::GetItemsQuery {
                person_ids: Some(vec![uuid::Uuid::new_v4().to_string()]),
                ..listing.clone()
            },
        ] {
            assert_eq!(
                genre_listing_query(&narrowed, Some(&library), true),
                None,
                "{narrowed:?}"
            );
        }
        // Only a whole Movies or Shows library.
        for other in [
            db::Media {
                collection_smart_filter: Some(CollectionFilter {
                    groups: vec![FilterGroup {
                        rules: vec![FilterRule::Upcoming { value: true }],
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..library.clone()
            },
            db::Media {
                promoted: false,
                ..library.clone()
            },
            db::Media {
                collection_kind: Some(db::CollectionKind::Manual),
                ..library.clone()
            },
            db::Media {
                collection_media_kind: Some(db::CollectionMediaKind::Music),
                ..library.clone()
            },
        ] {
            assert_eq!(
                genre_listing_query(&listing, Some(&other), true),
                None,
                "{other:?}"
            );
        }

        // remux-client's Discover narrowed to a genre: across the server,
        // the genre by name, every kind on offer, the most popular first.
        let discover = api::GetItemsQuery {
            user_id: Some(uuid::Uuid::new_v4()),
            genres: Some(vec!["Western".into()]),
            include_item_types: Some(vec![
                api::MediaType::Movie,
                api::MediaType::Series,
                api::MediaType::Audio,
                api::MediaType::MusicAlbum,
                api::MediaType::MusicArtist,
                api::MediaType::Person,
            ]),
            recursive: true,
            start_index: Some(25),
            limit: Some(25),
            fields: Some(vec![
                api::ItemFields::ProviderIds,
                api::ItemFields::Genres,
                api::ItemFields::Overview,
            ]),
            sort_by: Some(vec![api::ItemSortBy::PopularityWeek]),
            sort_order: Some(vec![api::SortOrder::Descending]),
            ..Default::default()
        };
        let westerns = |kinds: Vec<db::MediaKind>| {
            Some(GenreListing {
                genre: GenreRef::Name("Western".into()),
                kinds,
            })
        };
        assert_eq!(
            genre_listing_query(&discover, None, false),
            westerns(vec![db::MediaKind::Movie, db::MediaKind::Series])
        );
        let shows_only = api::GetItemsQuery {
            include_item_types: Some(vec![
                api::MediaType::Series,
                api::MediaType::Audio,
            ]),
            ..discover.clone()
        };
        assert_eq!(
            genre_listing_query(&shows_only, None, false),
            westerns(vec![db::MediaKind::Series])
        );
        for narrowed in [
            // No movies or shows asked for, or no kinds at all.
            api::GetItemsQuery {
                include_item_types: Some(vec![api::MediaType::Audio]),
                ..discover.clone()
            },
            api::GetItemsQuery {
                include_item_types: None,
                ..discover.clone()
            },
            // A parent that isn't a whole library narrows it.
            api::GetItemsQuery {
                parent_id: Some(uuid::Uuid::new_v4()),
                ..discover.clone()
            },
            // Without a library there is no order of its own to fall back
            // on: by name, by release date, or no order.
            api::GetItemsQuery {
                sort_by: Some(vec![api::ItemSortBy::SortName]),
                sort_order: Some(vec![api::SortOrder::Ascending]),
                ..discover.clone()
            },
            api::GetItemsQuery {
                sort_by: Some(vec![api::ItemSortBy::PremiereDate]),
                ..discover.clone()
            },
            api::GetItemsQuery {
                sort_by: None,
                sort_order: None,
                ..discover.clone()
            },
        ] {
            assert_eq!(
                genre_listing_query(&narrowed, None, false),
                None,
                "{narrowed:?}"
            );
        }
    }

    #[test]
    fn take_turns_leaves_a_finished_lists_turns_to_the_others() {
        use super::take_turns;
        assert_eq!(
            take_turns(vec![vec![1, 3, 5], vec![2, 4, 6]], 5),
            vec![1, 2, 3, 4, 5]
        );
        assert_eq!(
            take_turns(vec![vec![1], vec![2, 3, 4]], 9),
            vec![1, 2, 3, 4]
        );
        assert_eq!(take_turns(vec![vec![1, 2], vec![]], 2), vec![1, 2]);
        assert_eq!(take_turns::<u8>(vec![], 2), Vec::<u8>::new());
    }

    #[test]
    fn search_ranking_interleaves_kinds_and_prefers_exact_titles() {
        use super::rank_remote_search_results;
        use crate::api;
        fn item(name: &str, kind: api::MediaType) -> api::BaseItemDto {
            api::BaseItemDto {
                name: Some(name.to_string()),
                type_: kind,
                ..Default::default()
            }
        }
        let movies = vec![
            item("Chris Columbo", api::MediaType::Movie),
            item("Peter Falk versus Columbo", api::MediaType::Movie),
            item("Columbo: Murder by the Book", api::MediaType::Movie),
        ];
        let series = vec![
            item("Columbo", api::MediaType::Series),
            item("Mrs. Columbo", api::MediaType::Series),
        ];

        let with_server_titles =
            |items: Vec<api::BaseItemDto>| -> Vec<(api::BaseItemDto, String)> {
                items
                    .into_iter()
                    .map(|i| {
                        let title = i
                            .name
                            .clone()
                            .unwrap_or_default();
                        (i, title)
                    })
                    .collect()
            };
        let ranked = rank_remote_search_results(
            "columbo",
            vec![with_server_titles(movies), with_server_titles(series)],
            &HashMap::new(),
        );
        let names: Vec<_> = ranked
            .iter()
            .map(|i| {
                i.name
                    .as_deref()
                    .unwrap_or_default()
            })
            .collect();

        assert_eq!(
            names,
            vec![
                // exact title first
                "Columbo",
                // then titles starting with the query
                "Columbo: Murder by the Book",
                // then the rest, movies and series interleaved in their own order
                "Chris Columbo",
                "Mrs. Columbo",
                "Peter Falk versus Columbo",
            ]
        );
    }

    #[test]
    fn search_ranking_matches_the_title_in_either_language() {
        use super::rank_remote_search_results;
        use crate::api;
        fn item(name: &str, server_title: &str) -> (api::BaseItemDto, String) {
            (
                api::BaseItemDto {
                    name: Some(name.to_string()),
                    type_: api::MediaType::Movie,
                    ..Default::default()
                },
                server_title.to_string(),
            )
        }
        // A Spanish reader on an English server.
        let movies = vec![
            item("Lejos de casa", "Away from Home"),
            item("El viaje de Chihiro", "Spirited Away"),
            item("Viaje al centro de la Tierra", "Journey to the Center"),
        ];
        let names = |ranked: Vec<api::BaseItemDto>| -> Vec<String> {
            ranked
                .into_iter()
                .filter_map(|i| i.name)
                .collect()
        };
        assert_eq!(
            names(rank_remote_search_results(
                "spirited away",
                vec![movies.clone()],
                &HashMap::new()
            ))[0],
            "El viaje de Chihiro",
            "the server-language title still counts"
        );
        assert_eq!(
            names(rank_remote_search_results(
                "el viaje de chihiro",
                vec![movies],
                &HashMap::new()
            ))[0],
            "El viaje de Chihiro",
            "and so does the reader's"
        );
    }

    #[test]
    fn search_ranking_keeps_each_kinds_order_and_handles_empty_lists() {
        use super::rank_remote_search_results;
        use crate::api;
        fn item(name: &str, kind: api::MediaType) -> api::BaseItemDto {
            api::BaseItemDto {
                name: Some(name.to_string()),
                type_: kind,
                ..Default::default()
            }
        }
        let movies = vec![
            item("Alpha Primer", api::MediaType::Movie),
            item("Beta Primer", api::MediaType::Movie),
        ];
        let movies = movies
            .into_iter()
            .map(|i| {
                let title = i
                    .name
                    .clone()
                    .unwrap_or_default();
                (i, title)
            })
            .collect();
        let ranked =
            rank_remote_search_results("primer", vec![movies, vec![]], &HashMap::new());
        let names: Vec<_> = ranked
            .iter()
            .map(|i| {
                i.name
                    .as_deref()
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(names, vec!["Alpha Primer", "Beta Primer"]);
        assert!(
            rank_remote_search_results("primer", vec![], &HashMap::new()).is_empty()
        );
    }
    fn ranked_item(name: &str) -> (crate::api::BaseItemDto, String) {
        (
            crate::api::BaseItemDto {
                id: Uuid::new_v4(),
                name: Some(name.to_string()),
                type_: crate::api::MediaType::Movie,
                ..Default::default()
            },
            name.to_string(),
        )
    }

    /// Exact titles first, then prefixes, then every word present, then the
    /// rest; a leading article and accents don't count.
    #[test]
    fn search_ranking_orders_exact_prefix_all_words_then_the_rest() {
        use super::rank_remote_search_results;
        let movies = vec![
            ranked_item("Wedding of the Godfather"),
            ranked_item("Godfather of Harlem"),
            ranked_item("Godfather Wedding"),
            ranked_item("Gödfather"),
        ];
        let ranked: Vec<_> =
            rank_remote_search_results("The Godfather", vec![movies], &HashMap::new())
                .into_iter()
                .filter_map(|i| i.name)
                .collect();
        assert_eq!(
            ranked,
            [
                "Gödfather",
                "Godfather of Harlem",
                "Godfather Wedding",
                "Wedding of the Godfather"
            ]
        );
    }

    /// A title the provider matched in another language ("El Padrino" for
    /// "The Godfather") ranks by the library's stored translation.
    #[test]
    fn search_ranking_counts_stored_titles_in_any_language() {
        use super::rank_remote_search_results;
        let godfather = ranked_item("The Godfather");
        let stored = HashMap::from([(
            godfather
                .0
                .id,
            super::MatchTier::Exact,
        )]);
        let movies = vec![ranked_item("El Padrino: The Latin Godfather"), godfather];
        let ranked: Vec<_> =
            rank_remote_search_results("El Padrino", vec![movies], &stored)
                .into_iter()
                .filter_map(|i| i.name)
                .collect();
        assert_eq!(ranked, ["The Godfather", "El Padrino: The Latin Godfather"]);
    }

    /// Typo matches from the library are added only when the rest found few.
    #[test]
    fn library_typo_matches_only_fill_in_few_results() {
        use super::{MatchTier, library_search_extras};
        use crate::db::title_search::LibraryTitleMatch;
        let typo = LibraryTitleMatch {
            media_id: Uuid::new_v4(),
            tier: MatchTier::Fuzzy,
            score: 0.7,
        };
        let prefix = LibraryTitleMatch {
            media_id: Uuid::new_v4(),
            tier: MatchTier::Prefix,
            score: 0.5,
        };
        let library = [typo.clone(), prefix.clone()];
        let stored = HashMap::new();
        assert_eq!(
            library_search_extras("Godfater", &[], &library, &stored),
            [typo.media_id, prefix.media_id]
        );
        let plenty: Vec<_> = (0..crate::addons::SEARCH_FEW_RESULTS)
            .map(|i| ranked_item(&format!("Godfater {i}")))
            .collect();
        assert_eq!(
            library_search_extras("Godfater", &[plenty], &library, &stored),
            [prefix.media_id]
        );
    }

    /// For a query under 4 characters ("her"), titles that merely start with
    /// it fill in only when results are few, like typo matches.
    #[test]
    fn short_query_prefix_matches_only_fill_in_few_results() {
        use super::{MatchTier, library_search_extras};
        use crate::db::title_search::LibraryTitleMatch;
        let matched = |tier| LibraryTitleMatch {
            media_id: Uuid::new_v4(),
            tier,
            score: 0.5,
        };
        let (exact, words, prefix) = (
            matched(MatchTier::Exact),
            matched(MatchTier::AllTokens),
            matched(MatchTier::Prefix),
        );
        let library = [exact.clone(), words.clone(), prefix.clone()];
        let stored = HashMap::new();
        assert_eq!(
            library_search_extras("Her", &[], &library, &stored),
            [exact.media_id, words.media_id, prefix.media_id]
        );
        let plenty: Vec<_> = (0..crate::addons::SEARCH_FEW_RESULTS)
            .map(|i| ranked_item(&format!("Her {i}")))
            .collect();
        assert_eq!(
            library_search_extras("Her", &[plenty.clone()], &library, &stored),
            [exact.media_id, words.media_id]
        );
        assert_eq!(
            library_search_extras("Here", &[plenty], &library, &stored),
            [exact.media_id, words.media_id, prefix.media_id],
            "4 characters keep prefix matches"
        );
    }

    #[test]
    fn countdown_label_reads_naturally() {
        use super::countdown_label;
        assert_eq!(countdown_label(-3), "today");
        assert_eq!(countdown_label(0), "today");
        assert_eq!(countdown_label(1), "tomorrow");
        assert_eq!(countdown_label(4), "in 4 days");
        assert_eq!(countdown_label(13), "in 13 days");
        assert_eq!(countdown_label(14), "in 2 weeks");
        assert_eq!(countdown_label(59), "in 8 weeks");
        assert_eq!(countdown_label(60), "in 2 months");
    }

    use super::{
        RemoteImagesQuery, exclude_episodes_from_search, external_id_infos_for_kind,
        is_remote_enabled,
    };
    use chrono::Utc;
    use http::header::HeaderValue;
    use remux_sdks::remux::{
        CollectionFilter, FilterGroup, FilterMatchMode, FilterRule, GetItemsQuery,
        MediaType, NumericOp, ServerConfiguration, SetOp, VideoContainer,
    };
    use uuid::Uuid;

    use crate::{
        db,
        db::{ExternalIds, MediaIdRaw, NonEmptyString},
        integration_test::{
            assert_api_keys_are_real, auth_header_with_token, authenticated_server,
            insert_test_source_of_kind,
        },
    };

    #[test]
    fn remote_images_query_accepts_include_all_languages() {
        let query: RemoteImagesQuery = serde_urlencoded::from_str(
            "type=Primary&startIndex=0&limit=6&IncludeAllLanguages=true",
        )
        .unwrap();

        assert_eq!(
            query
                .kind
                .as_deref(),
            Some("Primary")
        );
        assert_eq!(query.include_all_languages, Some(true));
    }

    /// An unscoped search (no explicit `IncludeItemTypes`) must consider IPTV
    /// channels and their EPG program listings — otherwise they're silently
    /// unsearchable outside an explicit type-filtered query (#474).
    #[test]
    fn default_requested_item_types_include_tv_channels_and_programs() {
        let types = GetItemsQuery::default().get_requested_item_types();
        assert!(types.contains(&MediaType::TvChannel));
        assert!(types.contains(&MediaType::TvProgram));
    }

    /// IPTV/EPG content must never be dispatched to a remote addon search —
    /// there's no remote-addon concept of "search for a program", and it
    /// should always resolve from the local library instead (#474).
    #[test]
    fn tv_channel_and_program_search_is_never_remote_by_default() {
        let cfg = ServerConfiguration::default();
        assert!(!is_remote_enabled(&cfg, &db::MediaKind::TvChannel));
        assert!(!is_remote_enabled(&cfg, &db::MediaKind::TvProgram));
        // Sanity check the function isn't just always false.
        assert!(is_remote_enabled(&cfg, &db::MediaKind::Movie));
    }

    #[test]
    fn search_excludes_episodes_without_changing_non_search_queries() {
        let mut search = GetItemsQuery {
            search_term: Some("term".to_string()),
            include_item_types: Some(vec![MediaType::Movie, MediaType::Episode]),
            ..Default::default()
        };

        exclude_episodes_from_search(&mut search);

        assert_eq!(search.include_item_types, Some(vec![MediaType::Movie]));
        assert_eq!(search.exclude_item_types, Some(vec![MediaType::Episode]));

        let mut browse = GetItemsQuery {
            include_item_types: Some(vec![MediaType::Episode]),
            ..Default::default()
        };
        exclude_episodes_from_search(&mut browse);
        assert_eq!(browse.include_item_types, Some(vec![MediaType::Episode]));
        assert_eq!(browse.exclude_item_types, None);
    }

    #[test]
    fn external_id_infos_tailored_to_movie() {
        let infos = external_id_infos_for_kind(db::MediaKind::Movie);
        let keys: Vec<&str> = infos
            .iter()
            .map(|i| {
                i.key
                    .as_str()
            })
            .collect();
        assert_eq!(keys, vec!["Imdb", "Tmdb", "Tvdb"]);
        assert_eq!(
            infos
                .iter()
                .find(|i| i.key == "Tmdb")
                .unwrap()
                .type_,
            Some("Movie".to_string())
        );
        assert_eq!(
            infos
                .iter()
                .find(|i| i.key == "Imdb")
                .unwrap()
                .type_,
            None
        );
    }

    #[test]
    fn external_id_infos_tailored_to_person() {
        let infos = external_id_infos_for_kind(db::MediaKind::Person);
        assert_eq!(
            infos
                .iter()
                .find(|i| i.key == "Tvdb")
                .unwrap()
                .type_,
            Some("Person".to_string())
        );
    }

    #[test]
    fn external_id_infos_empty_for_collection() {
        // TmdbAddon::supports (and every other meta addon) never fetches
        // for MediaKind::Collection, so a BoxSet's tmdb/tvdb id would be a
        // dead-end field with no downstream effect.
        assert!(external_id_infos_for_kind(db::MediaKind::Collection).is_empty());
    }

    #[test]
    fn external_id_infos_empty_for_unsupported_kinds() {
        assert!(external_id_infos_for_kind(db::MediaKind::Track).is_empty());
        assert!(external_id_infos_for_kind(db::MediaKind::Album).is_empty());
        assert!(external_id_infos_for_kind(db::MediaKind::Artist).is_empty());
    }

    async fn get_user_id(server: &axum_test::TestServer, auth: &str) -> String {
        let resp: serde_json::Value = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(auth).unwrap(),
            )
            .await
            .json();
        resp["Id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn tag_filter(tag: &str) -> CollectionFilter {
        CollectionFilter {
            match_mode: FilterMatchMode::All,
            groups: vec![FilterGroup {
                match_mode: FilterMatchMode::All,
                rules: vec![FilterRule::Tag {
                    op: SetOp::In,
                    values: vec![tag.to_string()],
                }],
            }],
        }
    }

    fn catalog_filter(catalog_id: Uuid) -> CollectionFilter {
        CollectionFilter {
            match_mode: FilterMatchMode::All,
            groups: vec![FilterGroup {
                match_mode: FilterMatchMode::All,
                rules: vec![FilterRule::Catalog {
                    op: SetOp::In,
                    catalog_ids: vec![catalog_id],
                }],
            }],
        }
    }

    async fn insert_smart_collection_with_filter(
        db: &sqlx::SqlitePool,
        title: &str,
        media_kind: db::CollectionMediaKind,
        filter: Option<CollectionFilter>,
    ) -> db::Media {
        let now = Utc::now().naive_utc();
        let mut c = db::Media {
            title: title.to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Smart),
            collection_media_kind: Some(media_kind),
            collection_smart_filter: filter,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        c.save(db)
            .await
            .unwrap();
        c
    }

    fn make_content_ids(kind: db::MediaKind, imdb: &str) -> (Uuid, ExternalIds) {
        let ext = ExternalIds {
            imdb: Some(NonEmptyString::try_new(imdb.to_string()).unwrap()),
            ..Default::default()
        };
        let id = Uuid::from(&MediaIdRaw {
            kind: kind.clone(),
            external_ids: ext.clone(),
            season: None,
            episode: None,
        });
        (id, ext)
    }

    async fn insert_media(
        db: &sqlx::SqlitePool,
        title: &str,
        kind: db::MediaKind,
        imdb: &str,
    ) -> db::Media {
        let now = Utc::now().naive_utc();
        let (id, ext) = make_content_ids(kind.clone(), imdb);
        let mut m = db::Media {
            id,
            title: title.to_string(),
            kind,
            external_ids: ext,
            created_at: now,
            updated_at: now,
            released_at: Some(now - chrono::Duration::days(365)),
            ..Default::default()
        };
        m.save(db)
            .await
            .expect("insert_media failed");
        m
    }

    /// Another user reading `language`, so a test user choosing it doesn't
    /// make it newly active and start a full metadata refresh.
    async fn add_reader(db: &sqlx::SqlitePool, language: &str) {
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, configuration) \
             VALUES (?, ?, '', json_object('remux', json_object('metadata_language', ?)))",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(format!("reader-{language}"))
        .bind(language)
        .execute(db)
        .await
        .unwrap();
    }

    async fn add_genre(db: &sqlx::SqlitePool, media_id: Uuid, genre: &str) {
        let pairs = db::build_genre_relations_from_names(
            media_id,
            &[genre.to_string()],
            db::MediaKind::Genre,
        );
        let genres: Vec<_> = pairs
            .iter()
            .map(|(_, media)| media.clone())
            .collect();
        let relations: Vec<_> = pairs
            .into_iter()
            .map(|(relation, _)| relation)
            .collect();
        db::Media::upsert(db, &genres)
            .await
            .unwrap();
        db::MediaRelation::upsert(db, &relations)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn user_metadata_language_translates_search_and_detail() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let auth = HeaderValue::from_str(&auth).unwrap();
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(
            &server,
            auth.to_str()
                .unwrap(),
        )
        .await;
        add_reader(db, "es").await;

        let movie =
            insert_media(db, "Spirited Away", db::MediaKind::Movie, "tt0245429").await;
        sqlx::query("UPDATE media SET digital_released_at = released_at WHERE id = ?")
            .bind(movie.id)
            .execute(db)
            .await
            .unwrap();
        add_genre(db, movie.id, "Animation").await;
        let es: remux_sdks::remux::MetadataLanguage = "es"
            .parse()
            .unwrap();
        let genre_id =
            crate::common::stable_media_uuid(&db::MediaKind::Genre, "animation");
        db::MediaTranslation::upsert_provider(
            db,
            &[
                (
                    movie.id,
                    db::TranslatedText {
                        language: es.clone(),
                        title: Some("El viaje de Chihiro".into()),
                        description: Some("Chihiro se muda…".into()),
                        primary_image: None,
                    },
                ),
                (
                    genre_id,
                    db::TranslatedText {
                        language: es.clone(),
                        title: Some("Animación".into()),
                        description: None,
                        primary_image: None,
                    },
                ),
            ],
        )
        .await
        .unwrap();

        server
            .post(&format!("/users/{user_id}/configuration"))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&serde_json::json!({ "remux": { "metadata_language": "es" } }))
            .await;
        // A Jellyfin client saving its own settings omits the remux extension.
        server
            .post("/users/configuration")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&serde_json::json!({ "SubtitleMode": "Always" }))
            .await;
        let me: serde_json::Value = server
            .get("/users/me")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .json();
        assert_eq!(me["Configuration"]["remux"]["metadata_language"], "es");

        // An invalid language is refused, not saved as one that does nothing.
        server
            .post(&format!("/users/{user_id}/configuration"))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&serde_json::json!({ "remux": { "metadata_language": "english" } }))
            .expect_failure()
            .await
            .assert_status(http::StatusCode::BAD_REQUEST);
        let me: serde_json::Value = server
            .get("/users/me")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .json();
        assert_eq!(me["Configuration"]["remux"]["metadata_language"], "es");

        for term in ["local:chihiro", "local:spirited"] {
            let search: serde_json::Value = server
                .get("/items")
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .add_query_param("searchTerm", term)
                .add_query_param("IncludeItemTypes", "Movie")
                .add_query_param("Recursive", "true")
                .await
                .json();
            let names: Vec<&str> = search["Items"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|i| i["Name"].as_str())
                .collect();
            assert_eq!(names, vec!["El viaje de Chihiro"], "{term}");
        }

        let detail: serde_json::Value = server
            .get(&format!("/items/{}", movie.id))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .json();
        assert_eq!(detail["Name"], "El viaje de Chihiro");
        assert_eq!(detail["Overview"], "Chihiro se muda…");
        assert_eq!(detail["Genres"], serde_json::json!(["Animación"]));

        // Clearing the preference returns the server-language text.
        server
            .post(&format!("/users/{user_id}/configuration"))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&serde_json::json!({ "remux": { "metadata_language": "" } }))
            .await;
        let detail: serde_json::Value = server
            .get(&format!("/items/{}", movie.id))
            .add_header(http::header::AUTHORIZATION, auth)
            .await
            .json();
        assert_eq!(detail["Name"], "Spirited Away");
    }

    #[tokio::test]
    async fn translated_reader_can_filter_items_by_genre_name() {
        let (server, guard, token) = authenticated_server().await;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(
            &server,
            auth.to_str()
                .unwrap(),
        )
        .await;
        add_reader(db, "es").await;

        let movie = insert_media(db, "Heat", db::MediaKind::Movie, "tt0113277").await;
        sqlx::query("UPDATE media SET digital_released_at = released_at WHERE id = ?")
            .bind(movie.id)
            .execute(db)
            .await
            .unwrap();
        add_genre(db, movie.id, "Action").await;
        let es: remux_sdks::remux::MetadataLanguage = "es"
            .parse()
            .unwrap();
        let genre_id =
            crate::common::stable_media_uuid(&db::MediaKind::Genre, "action");
        db::MediaTranslation::upsert_provider(
            db,
            &[(
                genre_id,
                db::TranslatedText {
                    language: es,
                    title: Some("Acción".into()),
                    description: None,
                    primary_image: None,
                },
            )],
        )
        .await
        .unwrap();
        server
            .post(&format!("/users/{user_id}/configuration"))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&serde_json::json!({ "remux": { "metadata_language": "es" } }))
            .await;

        for genre in ["Acción", "Action"] {
            let res = server
                .get("/items")
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .add_query_param("Genres", genre)
                .add_query_param("IncludeItemTypes", "Movie")
                .add_query_param("Recursive", "true")
                .await;
            res.assert_status_ok();
            let body: serde_json::Value = res.json();
            let names: Vec<&str> = body["Items"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|i| i["Name"].as_str())
                .collect();
            assert_eq!(names, vec!["Heat"], "{genre}");
        }
    }

    #[tokio::test]
    async fn translated_reader_gets_their_language_poster() {
        let images = httpmock::MockServer::start();
        images.mock(|when, then| {
            when.path("/server.jpg");
            then.status(200)
                .header("content-type", "image/jpeg")
                .body("server poster");
        });
        images.mock(|when, then| {
            when.path("/es.jpg");
            then.status(200)
                .header("content-type", "image/jpeg")
                .body("es poster");
        });
        let (server, guard, token) = authenticated_server().await;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(
            &server,
            auth.to_str()
                .unwrap(),
        )
        .await;
        add_reader(db, "es").await;
        let movie =
            insert_media(db, "Spirited Away", db::MediaKind::Movie, "tt0245429").await;
        let server_image_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO media_images (id, media_id, image_type, image_index, path) \
             VALUES (?, ?, 'primary', 0, ?)",
        )
        .bind(server_image_id)
        .bind(movie.id)
        .bind(images.url("/server.jpg"))
        .execute(db)
        .await
        .unwrap();
        let es_url = images.url("/es.jpg");
        db::MediaTranslation::upsert_provider(
            db,
            &[(
                movie.id,
                db::TranslatedText {
                    language: "es"
                        .parse()
                        .unwrap(),
                    title: None,
                    description: None,
                    primary_image: Some(es_url.clone()),
                },
            )],
        )
        .await
        .unwrap();
        async fn primary_tag(
            server: &axum_test::TestServer,
            auth: &HeaderValue,
            user_id: &str,
            item: Uuid,
            language: &str,
        ) -> String {
            server
                .post(&format!("/users/{user_id}/configuration"))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .json(
                    &serde_json::json!({ "remux": { "metadata_language": language } }),
                )
                .await;
            let detail: serde_json::Value = server
                .get(&format!("/items/{item}"))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .await
                .json();
            detail["ImageTags"]["Primary"]
                .as_str()
                .unwrap()
                .to_string()
        }
        async fn image(
            server: &axum_test::TestServer,
            item: Uuid,
            tag: &str,
        ) -> String {
            server
                .get(&format!("/items/{item}/images/primary"))
                .add_query_param("tag", tag)
                .await
                .text()
        }

        let es_row: Uuid = sqlx::query_scalar(
            "SELECT id FROM media_images WHERE media_id = ? AND language = 'es'",
        )
        .bind(movie.id)
        .fetch_one(db)
        .await
        .unwrap();
        let es_tag = primary_tag(&server, &auth, &user_id, movie.id, "es").await;
        assert_eq!(es_tag, es_row.to_string());
        assert_eq!(image(&server, movie.id, &es_tag).await, "es poster");

        let server_tag = primary_tag(&server, &auth, &user_id, movie.id, "").await;
        assert_eq!(server_tag, server_image_id.to_string());
        assert_eq!(image(&server, movie.id, &server_tag).await, "server poster");

        // A translated poster that fails to load falls back to the stored one.
        sqlx::query("UPDATE media_images SET path = ? WHERE id = ?")
            .bind(images.url("/gone.jpg"))
            .bind(es_row)
            .execute(db)
            .await
            .unwrap();
        assert_eq!(image(&server, movie.id, &es_tag).await, "server poster");
    }

    #[tokio::test]
    async fn translated_admin_edits_text_in_their_language() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let auth = HeaderValue::from_str(&auth).unwrap();
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(
            &server,
            auth.to_str()
                .unwrap(),
        )
        .await;
        add_reader(db, "es").await;

        let movie =
            insert_media(db, "Spirited Away", db::MediaKind::Movie, "tt0245429").await;
        sqlx::query("UPDATE media SET locked_fields = '[\"Name\"]' WHERE id = ?")
            .bind(movie.id)
            .execute(db)
            .await
            .unwrap();
        add_genre(db, movie.id, "Animation").await;
        let es: remux_sdks::remux::MetadataLanguage = "es"
            .parse()
            .unwrap();
        let genre_id =
            crate::common::stable_media_uuid(&db::MediaKind::Genre, "animation");
        db::MediaTranslation::upsert_provider(
            db,
            &[(
                genre_id,
                db::TranslatedText {
                    language: es.clone(),
                    title: Some("Animación".into()),
                    description: None,
                    primary_image: None,
                },
            )],
        )
        .await
        .unwrap();
        server
            .post(&format!("/users/{user_id}/configuration"))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&serde_json::json!({ "remux": { "metadata_language": "es" } }))
            .await;

        let detail: serde_json::Value = server
            .get(&format!("/items/{}", movie.id))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .json();
        assert_eq!(
            detail["LockedFields"],
            serde_json::json!(["Name"]),
            "locks are the item's, the same in every language"
        );

        server
            .post(&format!("/items/{}", movie.id))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&serde_json::json!({
                "Name": "El viaje de Chihiro",
                "Overview": detail["Overview"],
                "Genres": ["Animación"],
                "LockedFields": ["Name", "Genres"],
            }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);

        let stored = db::Media::get_by_id(db, &movie.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.title, "Spirited Away");
        assert_eq!(
            stored.locked_fields,
            vec![db::MetadataField::Name, db::MetadataField::Genres]
        );
        let genre_rels: Vec<Uuid> = sqlx::query_scalar(
            "SELECT r.right_media_id FROM media_relations r \
             JOIN media g ON g.id = r.right_media_id \
             WHERE r.left_media_id = ? AND g.kind = 'genre'",
        )
        .bind(movie.id)
        .fetch_all(db)
        .await
        .unwrap();
        assert_eq!(genre_rels, vec![genre_id], "no genre named Animación");

        let detail: serde_json::Value = server
            .get(&format!("/items/{}", movie.id))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .json();
        assert_eq!(detail["Name"], "El viaje de Chihiro");
        assert_eq!(detail["Genres"], serde_json::json!(["Animación"]));
        assert_eq!(
            detail["LockedFields"],
            serde_json::json!(["Name", "Genres"])
        );
        let es_row = &db::MediaTranslation::get_for_media_ids(db, &[movie.id], &es)
            .await
            .unwrap()[&movie.id];
        assert_eq!(es_row.source, db::TranslationSource::Manual);

        // A server-language admin still edits the flat columns.
        server
            .post(&format!("/users/{user_id}/configuration"))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&serde_json::json!({ "remux": { "metadata_language": "" } }))
            .await;
        server
            .post(&format!("/items/{}", movie.id))
            .add_header(http::header::AUTHORIZATION, auth)
            .json(&serde_json::json!({ "Name": "Spirited Away (2001)" }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);
        let stored = db::Media::get_by_id(db, &movie.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.title, "Spirited Away (2001)");
    }

    #[tokio::test]
    async fn genres_for_smart_collection_only_include_matching_items() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let catalog_id = Uuid::new_v4();

        let collection = insert_smart_collection_with_filter(
            db,
            "Music Videos",
            db::CollectionMediaKind::Series,
            Some(catalog_filter(catalog_id)),
        )
        .await;
        let included =
            insert_media(db, "Included Series", db::MediaKind::Series, "tt1000001")
                .await;
        let unrelated =
            insert_media(db, "Unrelated Series", db::MediaKind::Series, "tt1000002")
                .await;
        db::MediaRelation::upsert(
            db,
            &[db::MediaRelation {
                left_media_id: catalog_id,
                right_media_id: included.id,
                role: Some(db::RelationRole::Catalog),
                ..Default::default()
            }],
        )
        .await
        .unwrap();
        add_genre(db, included.id, "Live").await;
        add_genre(db, unrelated.id, "Gaming").await;

        let response: serde_json::Value = server
            .get("/genres")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_param(
                "ParentId",
                collection
                    .id
                    .to_string(),
            )
            .await
            .json();
        let names: Vec<&str> = response["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["Name"].as_str())
            .collect();

        assert_eq!(names, vec!["Live"]);
        assert_eq!(response["TotalRecordCount"], 1);
    }

    #[tokio::test]
    async fn genres_for_smart_collection_scope_user_rules_to_requester() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let requester = db::User::get_by_username(db, "test")
            .await
            .unwrap()
            .unwrap();
        let mut other_user = db::User::new_with_password(
            String::new(),
            "other-user".into(),
            "test",
            None,
        )
        .unwrap();
        other_user
            .save(db)
            .await
            .unwrap();

        let collection = insert_smart_collection_with_filter(
            db,
            "Favorite Videos",
            db::CollectionMediaKind::Series,
            Some(CollectionFilter {
                match_mode: FilterMatchMode::All,
                groups: vec![FilterGroup {
                    match_mode: FilterMatchMode::All,
                    rules: vec![FilterRule::Favorite { value: true }],
                }],
            }),
        )
        .await;
        let requester_item =
            insert_media(db, "Requester Video", db::MediaKind::Series, "tt1000003")
                .await;
        let other_user_item =
            insert_media(db, "Other User Video", db::MediaKind::Series, "tt1000004")
                .await;
        add_genre(db, requester_item.id, "Official Video").await;
        add_genre(db, other_user_item.id, "Tutorials").await;

        let mut requester_state =
            db::UserMediaState::get_or_new(db, &requester, &requester_item)
                .await
                .unwrap();
        requester_state.favorite = true;
        requester_state
            .save(db)
            .await
            .unwrap();
        let mut other_user_state =
            db::UserMediaState::get_or_new(db, &other_user, &other_user_item)
                .await
                .unwrap();
        other_user_state.favorite = true;
        other_user_state
            .save(db)
            .await
            .unwrap();

        let response: serde_json::Value = server
            .get("/genres")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_param(
                "ParentId",
                collection
                    .id
                    .to_string(),
            )
            .await
            .json();
        let names: Vec<&str> = response["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["Name"].as_str())
            .collect();

        assert_eq!(names, vec!["Official Video"]);
        assert_eq!(response["TotalRecordCount"], 1);
    }

    /// Jellyfin web's Favorites tab asks `/Studios` and `/Genres` for
    /// `IsFavorite=true`; both must return only the requester's favorites
    /// rather than every studio/genre.
    #[tokio::test]
    async fn studios_and_genres_honor_is_favorite() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let requester = db::User::get_by_username(db, "test")
            .await
            .unwrap()
            .unwrap();
        let mut other_user = db::User::new_with_password(
            String::new(),
            "other-user".into(),
            "test",
            None,
        )
        .unwrap();
        other_user
            .save(db)
            .await
            .unwrap();

        let item =
            insert_media(db, "Some Show", db::MediaKind::Series, "tt1000010").await;
        let mut rows = Vec::new();
        for (kind, names) in [
            (db::MediaKind::Genre, ["Drama", "Comedy"]),
            (db::MediaKind::Studio, ["Studio A", "Studio B"]),
        ] {
            let names: Vec<String> = names
                .iter()
                .map(|n| n.to_string())
                .collect();
            let pairs = db::build_genre_relations_from_names(item.id, &names, kind);
            let media: Vec<_> = pairs
                .iter()
                .map(|(_, m)| m.clone())
                .collect();
            db::Media::upsert(db, &media)
                .await
                .unwrap();
            rows.extend(media);
        }
        let row = |title: &str| {
            rows.iter()
                .find(|m| m.title == title)
                .unwrap()
                .clone()
        };
        for (user, title) in [
            (&requester, "Drama"),
            (&requester, "Studio A"),
            (&other_user, "Comedy"),
            (&other_user, "Studio B"),
        ] {
            let mut state = db::UserMediaState::get_or_new(db, user, &row(title))
                .await
                .unwrap();
            state.favorite = true;
            state
                .save(db)
                .await
                .unwrap();
        }

        for (path, query, expected) in [
            ("/genres", ("IsFavorite", "true"), "Drama"),
            ("/genres", ("Filters", "IsFavorite"), "Drama"),
            ("/studios", ("IsFavorite", "true"), "Studio A"),
            ("/studios", ("Filters", "IsFavorite"), "Studio A"),
        ] {
            let response: serde_json::Value = server
                .get(path)
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .add_query_param(query.0, query.1)
                .await
                .json();
            let names: Vec<&str> = response["Items"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|item| item["Name"].as_str())
                .collect();
            assert_eq!(names, vec![expected], "{path}?{}={}", query.0, query.1);
            assert_eq!(response["TotalRecordCount"], 1);
        }

        let response: serde_json::Value = server
            .get("/studios")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json();
        assert_eq!(response["TotalRecordCount"], 2);

        let response: serde_json::Value = server
            .get("/studios")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_param("StartIndex", "1")
            .add_query_param("Limit", "1")
            .await
            .json();
        assert_eq!(
            response["Items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(response["TotalRecordCount"], 2);
        assert_eq!(response["StartIndex"], 1);
    }

    /// Jellyfin web's search page asks `/Studios` for `searchTerm`; only
    /// matching studios may come back, so an unmatched term yields none.
    #[tokio::test]
    async fn studios_honor_search_term() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let item =
            insert_media(db, "Some Show", db::MediaKind::Series, "tt1000011").await;
        let names = vec!["A24 Search".to_string(), "Other Search".to_string()];
        let pairs = db::build_genre_relations_from_names(
            item.id,
            &names,
            db::MediaKind::Studio,
        );
        let media: Vec<_> = pairs
            .iter()
            .map(|(_, m)| m.clone())
            .collect();
        db::Media::upsert(db, &media)
            .await
            .unwrap();

        for (term, expected) in [("A24", vec!["A24 Search"]), ("nomatch", vec![])] {
            let response: serde_json::Value = server
                .get("/studios")
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .add_query_param("searchTerm", term)
                .await
                .json();
            let names: Vec<&str> = response["Items"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|item| item["Name"].as_str())
                .collect();
            assert_eq!(names, expected, "searchTerm={term}");
            assert_eq!(response["TotalRecordCount"], expected.len());
        }
    }

    #[tokio::test]
    async fn genres_populate_movie_and_series_item_counts() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        // Genre rows key off `stable_media_uuid(kind, name)`, which is
        // deterministic and process-wide (in-memory SQLite tests run inside
        // the same process) — a common name like "Action" can land on the
        // same row another parallel test's fixtures also tag, inflating the
        // count this test observes. A unique name avoids that collision.
        let genre_name = format!("ItemCountsAction-{}", Uuid::new_v4());
        let movie_a =
            insert_media(db, "Movie A", db::MediaKind::Movie, "tt2000001").await;
        let movie_b =
            insert_media(db, "Movie B", db::MediaKind::Movie, "tt2000002").await;
        let series_a =
            insert_media(db, "Series A", db::MediaKind::Series, "tt2000003").await;
        add_genre(db, movie_a.id, &genre_name).await;
        add_genre(db, movie_b.id, &genre_name).await;
        add_genre(db, series_a.id, &genre_name).await;

        let response: serde_json::Value = server
            .get("/genres")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_param("Fields", "ItemCounts")
            .await
            .json();
        let action = response["Items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["Name"] == genre_name)
            .expect("genre missing from response");

        assert_eq!(action["ChildCount"], 3);
        assert_eq!(action["MovieCount"], 2);
        assert_eq!(action["SeriesCount"], 1);
    }

    #[tokio::test]
    async fn genres_item_counts_default_to_zero_not_null() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        // Movie-only genre: SeriesCount must come back as 0, not null —
        // there's simply no relation row for the aggregate query to return.
        let genre_name = format!("ItemCountsMovieOnly-{}", Uuid::new_v4());
        let movie_a =
            insert_media(db, "Movie A", db::MediaKind::Movie, "tt2100001").await;
        add_genre(db, movie_a.id, &genre_name).await;

        let response: serde_json::Value = server
            .get("/genres")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_param("Fields", "ItemCounts")
            .await
            .json();
        let genre = response["Items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["Name"] == genre_name)
            .expect("genre missing from response");

        assert_eq!(genre["MovieCount"], 1);
        assert_eq!(
            genre["SeriesCount"], 0,
            "a genre with no series should report 0, not null: {genre}"
        );
        assert_eq!(genre["ChildCount"], 1);
    }

    #[tokio::test]
    async fn genres_omit_item_counts_without_fields_param() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let genre_name = format!("ItemCountsUnrequested-{}", Uuid::new_v4());
        let movie_a =
            insert_media(db, "Movie A", db::MediaKind::Movie, "tt2100002").await;
        add_genre(db, movie_a.id, &genre_name).await;

        // No Fields=ItemCounts this time.
        let response: serde_json::Value = server
            .get("/genres")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json();
        let genre = response["Items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["Name"] == genre_name)
            .expect("genre missing from response");

        assert!(
            genre["ChildCount"].is_null(),
            "counts should stay null when the client didn't ask for them: {genre}"
        );
        assert!(genre["MovieCount"].is_null());
    }

    #[tokio::test]
    async fn genres_scoped_to_smart_collection_only_count_matching_items() {
        // Mirrors genres_for_smart_collection_only_include_matching_items'
        // setup (catalog-filtered smart collection), but checks the *count*
        // rather than just which genres are returned: a genre shared by an
        // item inside and an item outside the collection's filter must only
        // count the one inside it, not both.
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let catalog_id = Uuid::new_v4();

        let genre_name = format!("ItemCountsScoped-{}", Uuid::new_v4());
        let collection = insert_smart_collection_with_filter(
            db,
            "Scoped Movies",
            db::CollectionMediaKind::Movie,
            Some(catalog_filter(catalog_id)),
        )
        .await;
        let in_scope =
            insert_media(db, "In Scope", db::MediaKind::Movie, "tt2100003").await;
        let out_of_scope =
            insert_media(db, "Out Of Scope", db::MediaKind::Movie, "tt2100004").await;
        db::MediaRelation::upsert(
            db,
            &[db::MediaRelation {
                left_media_id: catalog_id,
                right_media_id: in_scope.id,
                role: Some(db::RelationRole::Catalog),
                ..Default::default()
            }],
        )
        .await
        .unwrap();
        add_genre(db, in_scope.id, &genre_name).await;
        add_genre(db, out_of_scope.id, &genre_name).await;

        let response: serde_json::Value = server
            .get("/genres")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_param(
                "ParentId",
                collection
                    .id
                    .to_string(),
            )
            .add_query_param("Fields", "ItemCounts")
            .await
            .json();
        let genre = response["Items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["Name"] == genre_name)
            .expect("genre missing from response");

        assert_eq!(
            genre["MovieCount"], 1,
            "count must be scoped to the collection's filter, not global: {genre}"
        );
        assert_eq!(genre["ChildCount"], 1);
    }

    /// Tracks/albums validate on `deezer_track`/`deezer_album` (or
    /// `youtube_id`), not `imdb` like `insert_media` assumes — a distinct
    /// helper avoids threading kind-specific external IDs through it.
    async fn insert_music_media(
        db: &sqlx::SqlitePool,
        title: &str,
        kind: db::MediaKind,
        deezer_id: i64,
    ) -> db::Media {
        let now = Utc::now().naive_utc();
        let ext = match kind {
            db::MediaKind::Track => ExternalIds {
                deezer_track: Some(deezer_id),
                ..Default::default()
            },
            db::MediaKind::Album => ExternalIds {
                deezer_album: Some(deezer_id),
                ..Default::default()
            },
            _ => panic!("insert_music_media only supports Track/Album"),
        };
        let mut m = db::Media {
            id: Uuid::new_v4(),
            title: title.to_string(),
            kind,
            external_ids: ext,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        m.save(db)
            .await
            .expect("insert_music_media failed");
        m
    }

    async fn add_music_genre(db: &sqlx::SqlitePool, media_id: Uuid, genre: &str) {
        let pairs = db::build_genre_relations_from_names(
            media_id,
            &[genre.to_string()],
            db::MediaKind::MusicGenre,
        );
        let genres: Vec<_> = pairs
            .iter()
            .map(|(_, media)| media.clone())
            .collect();
        let relations: Vec<_> = pairs
            .into_iter()
            .map(|(relation, _)| relation)
            .collect();
        db::Media::upsert(db, &genres)
            .await
            .unwrap();
        db::MediaRelation::upsert(db, &relations)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn music_genres_populate_song_and_album_item_counts() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        // See the comment in genres_populate_movie_and_series_item_counts:
        // genre rows are keyed by a deterministic, process-wide UUID, so a
        // common name like "Synthwave" risks colliding with another
        // parallel test's fixtures. A unique name avoids that.
        let genre_name = format!("ItemCountsSynthwave-{}", Uuid::new_v4());
        let track_a =
            insert_music_media(db, "Track A", db::MediaKind::Track, 2000001).await;
        let track_b =
            insert_music_media(db, "Track B", db::MediaKind::Track, 2000002).await;
        let album_a =
            insert_music_media(db, "Album A", db::MediaKind::Album, 2000003).await;
        add_music_genre(db, track_a.id, &genre_name).await;
        add_music_genre(db, track_b.id, &genre_name).await;
        add_music_genre(db, album_a.id, &genre_name).await;

        let response: serde_json::Value = server
            .get("/musicgenres")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_param("Fields", "ItemCounts")
            .await
            .json();
        let synthwave = response["Items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["Name"] == genre_name)
            .expect("genre missing from response");

        assert_eq!(synthwave["ChildCount"], 3);
        assert_eq!(synthwave["SongCount"], 2);
        assert_eq!(synthwave["AlbumCount"], 1);
    }

    async fn insert_smart_collection(
        db: &sqlx::SqlitePool,
        title: &str,
        media_kind: db::CollectionMediaKind,
    ) -> db::Media {
        let now = Utc::now().naive_utc();
        let mut c = db::Media {
            title: title.to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Smart),
            collection_media_kind: Some(media_kind),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        c.save(db)
            .await
            .expect("insert_smart_collection failed");
        c
    }

    async fn movie_with_trailers(db: &sqlx::SqlitePool) -> db::Media {
        let mut movie =
            insert_media(db, "Inception", db::MediaKind::Movie, "tt1375666").await;
        movie.trailers = Some(vec![
            db::Trailer {
                source: db::TrailerSource::Youtube("cdx31ak4KbQ".into()),
                name: Some("Official Trailer".into()),
            },
            db::Trailer {
                source: db::TrailerSource::Url(
                    "https://cdn.example/inception.mp4".into(),
                ),
                name: Some("Rotten Tomatoes 1080p".into()),
            },
        ]);
        movie
            .save(db)
            .await
            .unwrap();
        movie
    }

    #[tokio::test]
    async fn direct_trailers_are_local_trailers_and_youtube_ones_remote() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let movie = movie_with_trailers(
            &guard
                .0
                .db,
        )
        .await;
        let get = |path: String| {
            server
                .get(&path)
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
        };

        let item: serde_json::Value = get(format!(
            "/items/{}?fields=RemoteTrailers,LocalTrailerCount",
            movie.id
        ))
        .await
        .json();
        assert_eq!(item["LocalTrailerCount"], 1);
        assert_eq!(
            item["RemoteTrailers"],
            serde_json::json!([{"Name": "Official Trailer", "Url": "https://www.youtube.com/watch?v=cdx31ak4KbQ"}])
        );

        for path in [
            format!("/items/{}/localtrailers", movie.id),
            format!("/users/{}/items/{}/localtrailers", Uuid::new_v4(), movie.id),
        ] {
            let trailers: serde_json::Value = get(path)
                .await
                .json();
            let trailers = trailers
                .as_array()
                .unwrap();
            assert_eq!(trailers.len(), 1);
            assert_eq!(trailers[0]["Name"], "Rotten Tomatoes 1080p");
            assert_eq!(trailers[0]["Type"], "Trailer");
            assert_eq!(trailers[0]["ExtraType"], "Trailer");
            assert_eq!(trailers[0]["MediaType"], "Video");
            assert_eq!(
                trailers[0]["ParentId"],
                movie
                    .id
                    .simple()
                    .to_string()
            );
        }

        // A trailer is not one of the movie's children or a library item.
        for path in [
            format!("/items?ParentId={}", movie.id),
            format!("/items?ParentId={}&Recursive=true", movie.id),
            "/items?Recursive=true".to_string(),
            "/items?Recursive=true&IncludeItemTypes=Trailer".to_string(),
        ] {
            let items: serde_json::Value = get(path.clone())
                .await
                .json();
            assert!(
                items["Items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|item| item["Type"] != "Trailer"),
                "{path}: {items}"
            );
        }
    }

    /// `SeriesStatus` narrows `/Items` to series with any of the given
    /// statuses, as Jellyfin's does.
    #[tokio::test]
    async fn items_filter_by_series_status() {
        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        for (title, imdb, status) in [
            ("Running Show", "tt9100001", db::MediaStatus::Continuing),
            ("Finished Show", "tt9100002", db::MediaStatus::Ended),
            ("Coming Show", "tt9100003", db::MediaStatus::Unreleased),
        ] {
            let mut series = insert_media(db, title, db::MediaKind::Series, imdb).await;
            series.status = Some(status);
            series
                .save(db)
                .await
                .unwrap();
        }
        let names = |filter: &'static str| {
            let request = server
                .get(&format!(
                    "/items?IncludeItemTypes=Series&Recursive=true&SortBy=SortName&{filter}"
                ))
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
                );
            async move {
                let body: serde_json::Value = request
                    .await
                    .json();
                body["Items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| {
                        item["Name"]
                            .as_str()
                            .unwrap()
                            .to_string()
                    })
                    .collect::<Vec<_>>()
            }
        };

        assert_eq!(names("SeriesStatus=Ended").await, ["Finished Show"]);
        assert_eq!(names("SeriesStatus=Continuing").await, ["Running Show"]);
        assert_eq!(
            names("SeriesStatus=Continuing,Ended").await,
            ["Finished Show", "Running Show"]
        );
        // The TypeScript SDK sends a list as repeated camel-case keys.
        assert_eq!(
            names("seriesStatus=Continuing&seriesStatus=Ended").await,
            ["Finished Show", "Running Show"]
        );
    }

    #[tokio::test]
    async fn local_trailers_of_an_unknown_item_are_not_found() {
        let (server, _guard, token) = authenticated_server().await;
        server
            .get(&format!("/items/{}/localtrailers", Uuid::new_v4()))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .expect_failure()
            .await
            .assert_status(http::StatusCode::NOT_FOUND);
    }

    async fn insert_library(
        db: &sqlx::SqlitePool,
        title: &str,
        media_kind: Option<db::CollectionMediaKind>,
        collection_kind: db::CollectionKind,
    ) -> db::Media {
        let now = Utc::now().naive_utc();
        let mut library = db::Media {
            title: title.to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(collection_kind),
            collection_media_kind: media_kind,
            promoted: true,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        library
            .save(db)
            .await
            .unwrap();
        library
    }

    #[tokio::test]
    async fn items_boxsets_work_unscoped_and_scoped_to_library_ids() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let movie_library = insert_library(
            db,
            "Test BoxSet Browse Movies",
            Some(db::CollectionMediaKind::Movie),
            db::CollectionKind::Smart,
        )
        .await;
        let series_library = insert_library(
            db,
            "Test BoxSet Browse Shows",
            Some(db::CollectionMediaKind::Series),
            db::CollectionKind::Smart,
        )
        .await;
        let empty_library = insert_library(
            db,
            "Test BoxSet Browse Music",
            Some(db::CollectionMediaKind::Music),
            db::CollectionKind::Smart,
        )
        .await;

        let movie =
            insert_media(db, "Movie in library", db::MediaKind::Movie, "tt2000001")
                .await;
        let series =
            insert_media(db, "Show in library", db::MediaKind::Series, "tt2000002")
                .await;
        let movie_boxset =
            insert_smart_collection(db, "Movie BoxSet", db::CollectionMediaKind::Movie)
                .await;
        let series_boxset = insert_smart_collection(
            db,
            "Series BoxSet",
            db::CollectionMediaKind::Series,
        )
        .await;
        for (collection, member) in [(&movie_boxset, &movie), (&series_boxset, &series)]
        {
            db::MediaRelation::add_collection_items(db, &collection.id, &[member.id])
                .await
                .unwrap();
        }

        let query = |parent_id: Option<String>| {
            let mut request = server
                .get("/items")
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .add_query_param("Recursive", "true")
                .add_query_param("IncludeItemTypes", "BoxSet")
                .add_query_param("Fields", "ChildCount,RecursiveItemCount");
            if let Some(id) = parent_id {
                request = request.add_query_param("ParentId", id);
            }
            request
        };

        let unscoped: serde_json::Value = query(None)
            .await
            .json();
        let unscoped_names: Vec<&str> = unscoped["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["Name"].as_str())
            .collect();
        assert!(unscoped_names.contains(&"Movie BoxSet"));
        assert!(unscoped_names.contains(&"Series BoxSet"));

        for (library_id, expected_name) in [
            (
                movie_library
                    .id
                    .to_string(),
                "Movie BoxSet",
            ),
            (
                series_library
                    .id
                    .to_string(),
                "Series BoxSet",
            ),
        ] {
            let scoped: serde_json::Value = query(Some(library_id))
                .await
                .json();
            let scoped_names: Vec<&str> = scoped["Items"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|item| item["Name"].as_str())
                .collect();
            assert_eq!(scoped_names, vec![expected_name]);
        }

        let empty: serde_json::Value = query(Some(
            empty_library
                .id
                .to_string(),
        ))
        .await
        .json();
        assert_eq!(
            empty["Items"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        assert_eq!(empty["TotalRecordCount"], 0);
    }

    #[tokio::test]
    async fn items_boxsets_scoped_to_manual_library_do_not_panic() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let manual_library = insert_library(
            db,
            "Test Manual BoxSet Browse Movies",
            Some(db::CollectionMediaKind::Movie),
            db::CollectionKind::Manual,
        )
        .await;
        let movie = insert_media(
            db,
            "Movie in manual library BoxSet",
            db::MediaKind::Movie,
            "tt2000003",
        )
        .await;
        let movie_boxset = insert_smart_collection(
            db,
            "Manual Library Movie BoxSet",
            db::CollectionMediaKind::Movie,
        )
        .await;
        db::MediaRelation::add_collection_items(db, &movie_boxset.id, &[movie.id])
            .await
            .unwrap();

        let response: serde_json::Value = server
            .get("/items")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_param(
                "ParentId",
                manual_library
                    .id
                    .to_string(),
            )
            .add_query_param("Recursive", "true")
            .add_query_param("IncludeItemTypes", "BoxSet")
            .await
            .json();
        let names: Vec<&str> = response["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["Name"].as_str())
            .collect();

        assert_eq!(names, vec!["Manual Library Movie BoxSet"]);
    }

    // A request for other types next to BoxSet (`Movie,BoxSet`) is not the
    // Collections tab: it keeps the library's normal browse, so the library's
    // movies are still returned.
    #[tokio::test]
    async fn items_movie_and_boxset_request_keeps_the_library_members() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let library = insert_library(
            db,
            "Test Mixed Type Browse Movies",
            Some(db::CollectionMediaKind::Movie),
            db::CollectionKind::Smart,
        )
        .await;
        let mut movie = insert_media(
            db,
            "Movie in mixed type browse",
            db::MediaKind::Movie,
            "tt2000009",
        )
        .await;
        // Older than the "released within a year" cutoff for movies.
        movie.released_at = Some(Utc::now().naive_utc() - chrono::Duration::days(800));
        movie
            .save(db)
            .await
            .unwrap();

        let response: serde_json::Value = server
            .get("/items")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_param(
                "ParentId",
                library
                    .id
                    .to_string(),
            )
            .add_query_param("Recursive", "true")
            .add_query_param("IncludeItemTypes", "Movie,BoxSet")
            .await
            .json();
        let names: Vec<&str> = response["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["Name"].as_str())
            .collect();

        assert!(names.contains(&"Movie in mixed type browse"), "{response}");
    }

    // A promoted library whose declared kind can't hold BoxSets (music,
    // playlists, or no declared kind at all) has an empty Collections tab. It
    // must be answered by the BoxSet query matching nothing — falling through to
    // the collection-browse code answers with the library's own members instead,
    // and used to panic when the library was a manual collection.
    #[tokio::test]
    async fn items_boxsets_scoped_to_library_without_boxsets_is_empty() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let member_movie = insert_media(
            db,
            "Movie in a library member BoxSet",
            db::MediaKind::Movie,
            "tt2000005",
        )
        .await;
        // Non-empty on purpose: an empty BoxSet is dropped by
        // `exclude_childless`, which would hide the fall-through this test guards.
        let boxset = insert_smart_collection(
            db,
            "BoxSet member of a non-boxset library",
            db::CollectionMediaKind::Movie,
        )
        .await;
        db::MediaRelation::add_collection_items(db, &boxset.id, &[member_movie.id])
            .await
            .unwrap();

        for media_kind in [
            Some(db::CollectionMediaKind::Music),
            Some(db::CollectionMediaKind::Playlist),
            None,
        ] {
            for collection_kind in
                [db::CollectionKind::Smart, db::CollectionKind::Manual]
            {
                let library = insert_library(
                    db,
                    "Test BoxSet Browse Without BoxSets",
                    media_kind.clone(),
                    collection_kind.clone(),
                )
                .await;
                db::MediaRelation::add_collection_items(db, &library.id, &[boxset.id])
                    .await
                    .unwrap();

                let response: serde_json::Value = server
                    .get("/items")
                    .add_header(
                        http::header::AUTHORIZATION,
                        HeaderValue::from_str(&auth).unwrap(),
                    )
                    .add_query_param(
                        "ParentId",
                        library
                            .id
                            .to_string(),
                    )
                    .add_query_param("Recursive", "true")
                    .add_query_param("IncludeItemTypes", "BoxSet")
                    .await
                    .json();

                assert_eq!(
                    response["Items"]
                        .as_array()
                        .unwrap()
                        .len(),
                    0,
                    "{media_kind:?} {collection_kind:?} library must not expose BoxSets: {response}"
                );
                assert_eq!(response["TotalRecordCount"], 0);
            }
        }
    }

    // Requests movies from a series-only smart collection; must return nothing.
    #[tokio::test]
    async fn test_include_item_types_mismatched_returns_empty() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let collection =
            insert_smart_collection(db, "Shows", db::CollectionMediaKind::Series).await;
        insert_media(db, "Breaking Bad", db::MediaKind::Series, "tt0903747").await;
        insert_media(db, "Inception", db::MediaKind::Movie, "tt1375666").await;

        let user: serde_json::Value = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json();
        let user_id = user["Id"]
            .as_str()
            .unwrap();

        let resp = server
            .get(&format!("/users/{}/items", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[
                (
                    "parentId",
                    collection
                        .id
                        .to_string()
                        .as_str(),
                ),
                ("includeItemTypes", "Movie"),
            ])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["TotalRecordCount"], 0,
            "movie query on series collection must be empty"
        );
        assert_eq!(
            body["Items"]
                .as_array()
                .map(|a| a.len())
                .unwrap_or(0),
            0
        );
    }

    // Requests series from a series-only smart collection; must return the series.
    #[tokio::test]
    async fn test_include_item_types_matching_returns_items() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let collection =
            insert_smart_collection(db, "Shows", db::CollectionMediaKind::Series).await;
        insert_media(db, "Breaking Bad", db::MediaKind::Series, "tt0903747").await;

        let user: serde_json::Value = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json();
        let user_id = user["Id"]
            .as_str()
            .unwrap();

        let resp = server
            .get(&format!("/users/{}/items", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[
                (
                    "parentId",
                    collection
                        .id
                        .to_string()
                        .as_str(),
                ),
                ("includeItemTypes", "Series"),
            ])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(0)
                > 0,
            "series query on series collection must return items"
        );
    }

    // No includeItemTypes filter on a series collection should still return series.
    #[tokio::test]
    async fn test_no_include_item_types_returns_collection_default() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let collection =
            insert_smart_collection(db, "Shows", db::CollectionMediaKind::Series).await;
        insert_media(db, "The Wire", db::MediaKind::Series, "tt0306414").await;

        let user: serde_json::Value = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json();
        let user_id = user["Id"]
            .as_str()
            .unwrap();

        let resp = server
            .get(&format!("/users/{}/items", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[(
                "parentId",
                collection
                    .id
                    .to_string()
                    .as_str(),
            )])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(0)
                > 0,
            "unfiltered query on series collection must return series"
        );
    }

    async fn insert_episode(
        db: &sqlx::SqlitePool,
        title: &str,
        series: &db::Media,
    ) -> db::Media {
        use std::sync::atomic::{AtomicI64, Ordering};
        static EP_COUNTER: AtomicI64 = AtomicI64::new(1);
        let idx = EP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let now = chrono::Utc::now().naive_utc();
        let mut ep = db::Media {
            title: title.to_string(),
            kind: db::MediaKind::Episode,
            parent_id: Some(series.id),
            grandparent_id: Some(series.id),
            idx: Some(idx),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        ep.save(db)
            .await
            .expect("insert_episode failed");
        ep
    }

    async fn mark_played(db: &sqlx::SqlitePool, media: &db::Media) {
        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();
        let mut ms = db::UserMediaState::get_or_new(db, &user, media)
            .await
            .unwrap();
        ms.play_count = 1;
        ms.save(db)
            .await
            .unwrap();
    }

    /// Series and seasons report their episode progress like Jellyfin 12's
    /// folders: `UnplayedItemCount` and `PlayedPercentage` (0 included)
    /// always, the episode count with `Fields=RecursiveItemCount`, in lists as
    /// well as for a single item.
    #[tokio::test]
    async fn series_and_seasons_report_played_percentage() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth).await;

        let series =
            insert_media(db, "Succession", db::MediaKind::Series, "tt7660850").await;
        let now = Utc::now().naive_utc();
        let mut seasons = Vec::new();
        for n in 1..=2 {
            let mut season = db::Media {
                title: format!("Season {n}"),
                kind: db::MediaKind::Season,
                parent_id: Some(series.id),
                grandparent_id: Some(series.id),
                idx: Some(n),
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            season
                .save(db)
                .await
                .unwrap();
            seasons.push(season);
        }
        // Two episodes per season; one of season 1 is played.
        let mut episodes = Vec::new();
        for (n, season) in [&seasons[0], &seasons[0], &seasons[1], &seasons[1]]
            .into_iter()
            .enumerate()
        {
            let mut ep = db::Media {
                title: format!("Episode {n}"),
                kind: db::MediaKind::Episode,
                parent_id: Some(season.id),
                grandparent_id: Some(series.id),
                idx: Some(n as i64 + 1),
                // Unreleased episodes are left out of the counts.
                released_at: Some(now - chrono::Duration::days(30)),
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            ep.save(db)
                .await
                .unwrap();
            episodes.push(ep);
        }
        mark_played(db, &episodes[0]).await;

        let get = |path: String, query: Vec<(&'static str, String)>| {
            let server = &server;
            let auth = &auth;
            let uid = user_id.clone();
            async move {
                let mut req = server
                    .get(&path)
                    .add_header(
                        http::header::AUTHORIZATION,
                        HeaderValue::from_str(auth).unwrap(),
                    )
                    .add_query_param("userId", uid.as_str());
                for (k, v) in query {
                    req = req.add_query_param(k, v);
                }
                let resp = req.await;
                resp.assert_status_ok();
                resp.json::<serde_json::Value>()
            }
        };
        let find = |body: &serde_json::Value, name: &str| {
            body["Items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["Name"] == name)
                .unwrap_or_else(|| panic!("{name} missing: {body}"))
                .clone()
        };

        // Series list without the field: progress, but no episode count.
        let list = get(
            "/items".into(),
            vec![
                ("Recursive", "true".into()),
                ("IncludeItemTypes", "Series".into()),
            ],
        )
        .await;
        let item = find(&list, "Succession");
        assert_eq!(item["UserData"]["UnplayedItemCount"], 3);
        assert_eq!(item["UserData"]["PlayedPercentage"], 25.0);
        assert!(item["RecursiveItemCount"].is_null());

        // Series list with the field, as KefinTweaks asks for it.
        let list = get(
            "/items".into(),
            vec![
                ("Recursive", "true".into()),
                ("IncludeItemTypes", "Series".into()),
                ("Fields", "UserData,RecursiveItemCount".into()),
            ],
        )
        .await;
        let item = find(&list, "Succession");
        assert_eq!(item["RecursiveItemCount"], 4);
        assert_eq!(item["UserData"]["UnplayedItemCount"], 3);
        assert_eq!(item["UserData"]["PlayedPercentage"], 25.0);

        // Single item.
        let item = get(format!("/items/{}", series.id), vec![]).await;
        assert_eq!(item["UserData"]["PlayedPercentage"], 25.0);

        // Seasons count their own episodes (by parent, not grandparent).
        let list = get(
            "/items".into(),
            vec![
                (
                    "ParentId",
                    series
                        .id
                        .to_string(),
                ),
                ("Fields", "RecursiveItemCount".into()),
            ],
        )
        .await;
        let s1 = find(&list, "Season 1");
        assert_eq!(s1["RecursiveItemCount"], 2);
        assert_eq!(s1["UserData"]["UnplayedItemCount"], 1);
        assert_eq!(s1["UserData"]["PlayedPercentage"], 50.0);
        let s2 = find(&list, "Season 2");
        assert_eq!(s2["UserData"]["UnplayedItemCount"], 2);
        assert_eq!(s2["UserData"]["PlayedPercentage"], 0.0);
    }

    // Recursive=true + IncludeItemTypes=Episode + Filters=IsPlayed must return
    // only played episodes under a smart series collection, not zero.
    #[tokio::test]
    async fn test_recursive_episode_isplayed_under_smart_collection() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let collection =
            insert_smart_collection(db, "Shows", db::CollectionMediaKind::Series).await;
        let series =
            insert_media(db, "Breaking Bad", db::MediaKind::Series, "tt0903747").await;
        let ep_played = insert_episode(db, "Pilot", &series).await;
        let _ep_unplayed = insert_episode(db, "Cat's in the Bag", &series).await;
        mark_played(db, &ep_played).await;

        let user_id = get_user_id(&server, &auth).await;

        let resp = server
            .get(&format!("/users/{user_id}/items"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[
                (
                    "parentId",
                    collection
                        .id
                        .to_string()
                        .as_str(),
                ),
                ("recursive", "true"),
                ("includeItemTypes", "Episode"),
                ("filters", "IsPlayed"),
            ])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(0),
            1,
            "must return exactly the 1 played episode"
        );
        let name = body["Items"][0]["Name"]
            .as_str()
            .unwrap_or("");
        assert_eq!(name, "Pilot");
    }

    // Recursive=true + IncludeItemTypes=Episode with a tag-filtered collection
    // must only return episodes from series that satisfy the filter, not all episodes.
    #[tokio::test]
    async fn test_recursive_episode_respects_collection_filter() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        // Collection only allows series tagged "action".
        let collection = insert_smart_collection_with_filter(
            db,
            "Action Shows",
            db::CollectionMediaKind::Series,
            Some(tag_filter("action")),
        )
        .await;

        let series_a =
            insert_media(db, "Series A", db::MediaKind::Series, "tt9000001").await;
        let series_b =
            insert_media(db, "Series B", db::MediaKind::Series, "tt9000002").await;

        // Tag only series A with "action".
        sqlx::query("INSERT OR IGNORE INTO media_tags (media_id, tag) VALUES (?, ?)")
            .bind(series_a.id)
            .bind("action")
            .execute(db)
            .await
            .unwrap();

        let ep_a = insert_episode(db, "Episode A1", &series_a).await;
        let _ep_b = insert_episode(db, "Episode B1", &series_b).await;

        let user_id = get_user_id(&server, &auth).await;

        let resp = server
            .get(&format!("/users/{user_id}/items"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[
                (
                    "parentId",
                    collection
                        .id
                        .to_string()
                        .as_str(),
                ),
                ("recursive", "true"),
                ("includeItemTypes", "Episode"),
            ])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(0),
            1,
            "must only return episode from the tagged series"
        );
        let id = body["Items"][0]["Id"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase();
        assert_eq!(
            id,
            ep_a.id
                .to_string()
                .replace('-', "")
        );
    }

    // Mixed IncludeItemTypes=Movie,Episode under a series-only smart collection with
    // Filters=IsPlayed must return only played episodes — movies must be excluded.
    #[tokio::test]
    async fn test_recursive_mixed_types_movie_excluded_from_series_collection() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let collection =
            insert_smart_collection(db, "Shows", db::CollectionMediaKind::Series).await;
        let series =
            insert_media(db, "The Wire", db::MediaKind::Series, "tt0306414").await;
        let ep = insert_episode(db, "The Target", &series).await;
        let movie =
            insert_media(db, "Inception", db::MediaKind::Movie, "tt1375666").await;

        mark_played(db, &ep).await;
        mark_played(db, &movie).await;

        let user_id = get_user_id(&server, &auth).await;

        let resp = server
            .get(&format!("/users/{user_id}/items"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[
                (
                    "parentId",
                    collection
                        .id
                        .to_string()
                        .as_str(),
                ),
                ("recursive", "true"),
                ("includeItemTypes", "Movie,Episode"),
                ("filters", "IsPlayed"),
            ])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(0),
            1,
            "only the episode must be returned, not the movie"
        );
        assert_eq!(
            body["Items"][0]["Type"]
                .as_str()
                .unwrap_or(""),
            "Episode"
        );
    }

    // An upcoming library lists the next unaired episode of series the user
    // started, soonest first, named with a countdown, and shows up in
    // /UserViews although the server hides unreleased items elsewhere.
    #[tokio::test]
    async fn upcoming_episode_library_lists_next_unaired_episodes() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth).await;
        let now = Utc::now().naive_utc();

        let mut episodes = Vec::new();
        for (name, days_to_next) in [("Slow Show", 20_i64), ("Quick Show", 3)] {
            let mut series = db::Media {
                title: name.to_string(),
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: Some(
                        db::NonEmptyString::try_new(format!("tt99{}", days_to_next))
                            .unwrap(),
                    ),
                    ..Default::default()
                },
                ..Default::default()
            };
            series
                .save(db)
                .await
                .unwrap();
            for (n, offset) in
                [(1_i64, -14_i64), (2, days_to_next), (3, days_to_next + 7)]
            {
                let mut ep = db::Media {
                    title: format!("{name} E{n}"),
                    kind: db::MediaKind::Episode,
                    external_ids: db::ExternalIds {
                        imdb: Some(
                            db::NonEmptyString::try_new(format!(
                                "tt99{days_to_next}{n}"
                            ))
                            .unwrap(),
                        ),
                        ..Default::default()
                    },
                    grandparent_id: Some(series.id),
                    parent_idx: Some(1),
                    idx: Some(n),
                    released_at: Some(now + chrono::Duration::days(offset)),
                    ..Default::default()
                };
                ep.save(db)
                    .await
                    .unwrap();
                episodes.push((n, ep.id));
            }
        }
        // Watching the first episode of each series is what starts it.
        for (n, id) in &episodes {
            if *n == 1 {
                sqlx::query(
                    "INSERT INTO user_media_state \
                     (user_id, media_id, favorite, play_count, played_at, playback_position) \
                     VALUES (?1, ?2, 0, 1, ?3, 0)",
                )
                .bind(uuid::Uuid::parse_str(&user_id).unwrap())
                .bind(id)
                .bind(now)
                .execute(db)
                .await
                .unwrap();
            }
        }

        let mut c = db::Media {
            title: "Upcoming".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Smart),
            collection_media_kind: Some(db::CollectionMediaKind::Episode),
            collection_smart_filter: Some(remux_sdks::remux::CollectionFilter {
                match_mode: remux_sdks::remux::FilterMatchMode::All,
                groups: vec![remux_sdks::remux::FilterGroup {
                    match_mode: remux_sdks::remux::FilterMatchMode::All,
                    rules: vec![remux_sdks::remux::FilterRule::Upcoming {
                        value: true,
                    }],
                }],
            }),
            promoted: true,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        c.save(db)
            .await
            .unwrap();

        let body: serde_json::Value = server
            .get(&format!(
                "/items?parentId={}&userId={user_id}",
                c.id.simple()
            ))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json();
        let names: Vec<&str> = body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["Name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec!["Quick Show E2 · in 3 days", "Slow Show E2 · in 2 weeks"],
            "soonest first, one per series, with a countdown"
        );

        let views: serde_json::Value = server
            .get(&format!("/userviews?userId={user_id}"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json();
        let view_names: Vec<&str> = views["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["Name"].as_str())
            .collect();
        assert!(view_names.contains(&"Upcoming"), "{view_names:?}");
    }

    // /UserViews must not return a promoted smart collection with no matching content.
    #[tokio::test]
    async fn userviews_hides_empty_smart_collection() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth).await;

        let now = Utc::now().naive_utc();
        let mut c = db::Media {
            title: "Empty Provider Shows".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Smart),
            collection_media_kind: Some(db::CollectionMediaKind::Series),
            collection_smart_filter: Some(tag_filter("provider:NobodyHasThis")),
            promoted: true,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        c.save(db)
            .await
            .unwrap();

        let body: serde_json::Value = server
            .get(&format!("/userviews?userId={user_id}"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json();

        let empty = vec![];
        let names: Vec<&str> = body["Items"]
            .as_array()
            .unwrap_or(&empty)
            .iter()
            .filter_map(|i| i["Name"].as_str())
            .collect();

        assert!(
            !names.contains(&"Empty Provider Shows"),
            "empty smart collection must not appear in /UserViews; got: {names:?}"
        );
    }

    // Regression #425: a promoted collection-of-collections with no
    // sub-collections at all yet (just created) must still show — #414 only
    // meant to hide a group container whose *existing* children are all
    // empty, not one that hasn't been populated yet.
    #[tokio::test]
    async fn userviews_keeps_freshly_promoted_group_container_with_no_children_yet() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let mut group = db::Media {
            title: "Fresh group".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            collection_media_kind: Some(db::CollectionMediaKind::Collection),
            promoted: true,
            ..Default::default()
        };
        group
            .save(db)
            .await
            .unwrap();

        let body: serde_json::Value = server
            .get("/userviews")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json();
        let group_id = group
            .id
            .to_string()
            .replace('-', "");

        assert!(
            body["Items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["Id"].as_str() == Some(group_id.as_str())),
            "a group container with no sub-collections yet must still appear in /UserViews; got: {body}"
        );
    }

    /// A collection or folder promoted to a view takes its name from the
    /// reader's metadata language, in /UserViews and the bare /Items root,
    /// once an admin has saved a name for that language.
    #[tokio::test]
    async fn userviews_show_names_in_the_readers_language() {
        let (server, guard, token) = authenticated_server().await;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(
            &server,
            auth.to_str()
                .unwrap(),
        )
        .await;
        add_reader(db, "es").await;

        let mut ids = Vec::new();
        for (title, kind, media_kind) in [
            (
                "Group",
                db::MediaKind::Collection,
                db::CollectionMediaKind::Collection,
            ),
            (
                "Plain Folder",
                db::MediaKind::Folder,
                db::CollectionMediaKind::Collection,
            ),
        ] {
            let mut m = db::Media {
                title: title.to_string(),
                kind,
                collection_kind: Some(db::CollectionKind::Manual),
                collection_media_kind: Some(media_kind),
                promoted: true,
                ..Default::default()
            };
            m.save(db)
                .await
                .unwrap();
            server
                .post(&format!("/items/{}?RemuxMetadataLanguage=es", m.id))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .json(&serde_json::json!({ "Name": format!("{title} ES") }))
                .await
                .assert_status(http::StatusCode::NO_CONTENT);
            ids.push(
                m.id.to_string()
                    .replace('-', ""),
            );
        }

        let names = |body: &serde_json::Value| -> Vec<(String, String)> {
            body["Items"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|i| {
                    ids.contains(
                        &i["Id"]
                            .as_str()
                            .unwrap()
                            .to_string(),
                    )
                })
                .map(|i| {
                    (
                        i["Id"]
                            .as_str()
                            .unwrap()
                            .to_string(),
                        i["Name"]
                            .as_str()
                            .unwrap()
                            .to_string(),
                    )
                })
                .collect()
        };
        let get = |path: &'static str| {
            let server = &server;
            let auth = auth.clone();
            async move {
                server
                    .get(path)
                    .add_header(http::header::AUTHORIZATION, auth)
                    .await
                    .json::<serde_json::Value>()
            }
        };
        for path in ["/userviews", "/items"] {
            let shown = names(&get(path).await);
            assert_eq!(shown.len(), 2, "{path}: {shown:?}");
            assert!(
                shown
                    .iter()
                    .all(|(_, n)| !n.ends_with(" ES")),
                "{path} before choosing a language: {shown:?}"
            );
        }

        server
            .post(&format!("/users/{user_id}/configuration"))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&serde_json::json!({ "remux": { "metadata_language": "es" } }))
            .await;
        for path in ["/userviews", "/items"] {
            let mut shown: Vec<String> = names(&get(path).await)
                .into_iter()
                .map(|(_, n)| n)
                .collect();
            shown.sort();
            assert_eq!(shown, ["Group ES", "Plain Folder ES"], "{path}");
        }
    }

    // Like Jellyfin, a bare /Items lists the root (the user's views), not the library.
    #[tokio::test]
    async fn bare_items_lists_user_views_unless_recursive() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let mut group = db::Media {
            title: "Root view".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            collection_media_kind: Some(db::CollectionMediaKind::Collection),
            promoted: true,
            ..Default::default()
        };
        group
            .save(db)
            .await
            .unwrap();
        let (id, external_ids) =
            make_content_ids(db::MediaKind::Movie, "tt-bare-items");
        let mut movie = db::Media {
            id,
            title: "Some movie".to_string(),
            kind: db::MediaKind::Movie,
            external_ids,
            ..Default::default()
        };
        movie
            .save(db)
            .await
            .unwrap();

        let names = |body: &serde_json::Value| -> Vec<String> {
            body["Items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| {
                    i["Name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string()
                })
                .collect()
        };
        let get = |path: &'static str| {
            let req = server
                .get(path)
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                );
            async move {
                req.await
                    .json::<serde_json::Value>()
            }
        };

        let bare = names(&get("/items").await);
        assert!(bare.contains(&"Root view".to_string()), "got: {bare:?}");
        assert!(!bare.contains(&"Some movie".to_string()), "got: {bare:?}");

        let recursive = names(&get("/items?recursive=true").await);
        assert!(
            recursive.contains(&"Some movie".to_string()),
            "got: {recursive:?}"
        );
    }

    #[tokio::test]
    async fn item_lists_only_serialize_requested_extended_fields() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let (id, external_ids) =
            make_content_ids(db::MediaKind::Movie, "tt-fields-test");
        let mut movie = db::Media {
            id,
            title: "Fields test movie".to_string(),
            kind: db::MediaKind::Movie,
            description: db::NonEmptyString::try_new("A test overview").ok(),
            released_at: Some(Utc::now().naive_utc()),
            external_ids,
            ..Default::default()
        };
        movie
            .save(db)
            .await
            .unwrap();

        let mut person = db::Media {
            title: "Fields test person".to_string(),
            kind: db::MediaKind::Person,
            ..Default::default()
        };
        let mut studio = db::Media {
            title: "Fields test studio".to_string(),
            kind: db::MediaKind::Studio,
            ..Default::default()
        };
        let mut genre = db::Media {
            title: "Fields test genre".to_string(),
            kind: db::MediaKind::Genre,
            ..Default::default()
        };
        for related in [&mut person, &mut studio, &mut genre] {
            related
                .save(db)
                .await
                .unwrap();
        }
        let mut person_ids = vec![person.id];
        for n in 0..29 {
            let mut payload_person = db::Media {
                title: format!("Payload performer {n:02} with a longer fixture name"),
                kind: db::MediaKind::Person,
                ..Default::default()
            };
            payload_person
                .save(db)
                .await
                .unwrap();
            person_ids.push(payload_person.id);
        }
        let mut movie_relations = [
            (studio.id, Some(db::RelationRole::Catalog)),
            (genre.id, Some(db::RelationRole::Catalog)),
        ]
        .into_iter()
        .map(|(right_media_id, role)| db::MediaRelation {
            left_media_id: movie.id,
            right_media_id,
            role,
            ..Default::default()
        })
        .collect::<Vec<_>>();
        movie_relations.extend(
            person_ids
                .iter()
                .map(|right_media_id| db::MediaRelation {
                    left_media_id: movie.id,
                    right_media_id: *right_media_id,
                    role: Some(db::RelationRole::Actor),
                    ..Default::default()
                }),
        );
        db::MediaRelation::upsert(db, &movie_relations)
            .await
            .unwrap();

        let mut channel = db::Media {
            title: "Fields test channel".to_string(),
            kind: db::MediaKind::TvChannel,
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::http(
                    "https://example.com/live.m3u8",
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        channel
            .save(db)
            .await
            .unwrap();

        sqlx::query("INSERT INTO media_tags (media_id, tag) VALUES (?, ?)")
            .bind(movie.id)
            .bind("Fields test tag")
            .execute(db)
            .await
            .unwrap();

        let request = |path: &'static str| {
            server
                .get(path)
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
        };
        let bare_response: serde_json::Value = request("/items?recursive=true")
            .await
            .json();
        let bare_items = bare_response["Items"]
            .as_array()
            .unwrap();
        let bare = bare_items
            .iter()
            .find(|item| item["Name"] == "Fields test movie")
            .expect("movie should be present in recursive item list");
        for key in [
            "People",
            "MediaSources",
            "Studios",
            "GenreItems",
            "Tags",
            "ExternalUrls",
            "Path",
            "Overview",
            "ProviderIds",
        ] {
            assert!(
                bare.get(key)
                    .is_none(),
                "unexpected {key}: {bare}"
            );
        }
        assert!(
            bare.get("PremiereDate")
                .is_some(),
            "PremiereDate should be present in bare lists: {bare}"
        );

        let bare_channel = bare_items
            .iter()
            .find(|item| item["Name"] == "Fields test channel")
            .expect("channel should be present in recursive item list");
        assert_eq!(bare_channel["LocationType"], "Remote");
        assert_eq!(bare_channel["CanDelete"], false);
        assert_eq!(bare_channel["CanDownload"], false);
        assert_eq!(bare_channel["LockData"], false);
        assert_eq!(bare_channel["IsPlaceHolder"], false);
        assert!(
            bare_channel
                .get("MediaSources")
                .is_none()
        );

        let detailed_response: serde_json::Value = request(
            "/items?recursive=true&fields=People,MediaSources,Studios,Genres,Tags,ExternalUrls,Path,Overview,ProviderIds",
        )
        .await
        .json();
        let detailed = detailed_response["Items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["Name"] == "Fields test movie")
            .expect("movie should be present in recursive item list");
        for key in [
            "People",
            "MediaSources",
            "Studios",
            "GenreItems",
            "Tags",
            "ExternalUrls",
            "Path",
            "Overview",
            "ProviderIds",
        ] {
            assert!(
                detailed
                    .get(key)
                    .is_some(),
                "missing {key}: {detailed}"
            );
        }
        assert!(
            detailed["People"]
                .as_array()
                .unwrap()
                .iter()
                .any(|person| person["Name"] == "Fields test person")
        );
        assert_eq!(detailed["Studios"][0]["Name"], "Fields test studio");
        assert_eq!(detailed["GenreItems"][0]["Name"], "Fields test genre");
        assert_eq!(detailed["Tags"][0], "Fields test tag");
        assert_eq!(detailed["Overview"], "A test overview");

        let detailed_channel = detailed_response["Items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["Name"] == "Fields test channel")
            .expect("channel should be present in recursive item list");
        assert_eq!(
            detailed_channel["MediaSources"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );
        assert_eq!(detailed_channel["MediaSources"][0]["IsRemote"], true);

        for n in 0..44 {
            let (id, external_ids) = make_content_ids(
                db::MediaKind::Movie,
                &format!("tt-fields-payload-{n}"),
            );
            db::Media {
                id,
                title: format!("Payload movie {n}"),
                kind: db::MediaKind::Movie,
                external_ids,
                ..Default::default()
            }
            .save(db)
            .await
            .unwrap();
            db::MediaRelation::upsert(
                db,
                &person_ids
                    .iter()
                    .map(|right_media_id| db::MediaRelation {
                        left_media_id: id,
                        right_media_id: *right_media_id,
                        role: Some(db::RelationRole::Actor),
                        ..Default::default()
                    })
                    .collect::<Vec<_>>(),
            )
            .await
            .unwrap();
        }
        let measured: serde_json::Value =
            request("/items?recursive=true&limit=45&fields=ProviderIds,Genres")
                .await
                .json();
        assert_eq!(
            measured["Items"]
                .as_array()
                .map(Vec::len),
            Some(45)
        );
        let payload_bytes = serde_json::to_vec(&measured)
            .unwrap()
            .len();
        assert!(
            payload_bytes < 100_000,
            "45-item list payload exceeded 100 KB: {} bytes",
            payload_bytes
        );
        println!("45-item list payload: {payload_bytes} bytes");
    }

    // Regression #414: a promoted collection-of-collections must disappear
    // from /UserViews when every child collection is empty.
    #[tokio::test]
    async fn userviews_hides_group_container_with_only_empty_subcollections() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let mut group = db::Media {
            title: "Empty group".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            collection_media_kind: Some(db::CollectionMediaKind::Collection),
            promoted: true,
            ..Default::default()
        };
        group
            .save(db)
            .await
            .unwrap();

        let mut child = db::Media {
            title: "Empty child".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Smart),
            collection_media_kind: Some(db::CollectionMediaKind::Movie),
            collection_smart_filter: Some(tag_filter("provider:NobodyHasThis")),
            promoted: false,
            ..Default::default()
        };
        child
            .save(db)
            .await
            .unwrap();
        db::Media::set_parent_id(db, &[child.id], Some(group.id))
            .await
            .unwrap();

        let body: serde_json::Value = server
            .get("/userviews")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json();
        let group_id = group
            .id
            .to_string()
            .replace('-', "");

        assert!(
            !body["Items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["Id"].as_str() == Some(group_id.as_str())),
            "group container with only empty subcollections must not appear in /UserViews; got: {body}"
        );
    }

    #[tokio::test]
    async fn userviews_hides_nested_empty_group_containers() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let mut root = db::Media {
            title: "Empty root group".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            collection_media_kind: Some(db::CollectionMediaKind::Collection),
            promoted: true,
            ..Default::default()
        };
        root.save(db)
            .await
            .unwrap();

        let mut nested = db::Media {
            title: "Empty nested group".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            collection_media_kind: Some(db::CollectionMediaKind::Collection),
            parent_id: Some(root.id),
            ..Default::default()
        };
        nested
            .save(db)
            .await
            .unwrap();

        let mut leaf = db::Media {
            title: "Empty nested child".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Smart),
            collection_media_kind: Some(db::CollectionMediaKind::Movie),
            collection_smart_filter: Some(tag_filter("provider:NobodyHasThis")),
            parent_id: Some(nested.id),
            ..Default::default()
        };
        leaf.save(db)
            .await
            .unwrap();

        let body: serde_json::Value = server
            .get("/userviews")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json();
        let root_id = root
            .id
            .to_string()
            .replace('-', "");

        assert!(
            !body["Items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["Id"].as_str() == Some(root_id.as_str())),
            "nested empty group containers must not appear in /UserViews; got: {body}"
        );
    }

    #[tokio::test]
    async fn userviews_keeps_group_container_with_populated_subcollection() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let mut group = db::Media {
            title: "Populated group".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            collection_media_kind: Some(db::CollectionMediaKind::Collection),
            promoted: true,
            ..Default::default()
        };
        group
            .save(db)
            .await
            .unwrap();

        let mut child = db::Media {
            title: "Populated child".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            collection_media_kind: Some(db::CollectionMediaKind::Movie),
            parent_id: Some(group.id),
            ..Default::default()
        };
        child
            .save(db)
            .await
            .unwrap();

        let external_ids = ExternalIds {
            imdb: Some(NonEmptyString::try_new("tt_issue414".to_string()).unwrap()),
            ..Default::default()
        };
        let mut movie = db::Media {
            id: Uuid::from(&MediaIdRaw {
                kind: db::MediaKind::Movie,
                external_ids: external_ids.clone(),
                season: None,
                episode: None,
            }),
            title: "Collection member".to_string(),
            kind: db::MediaKind::Movie,
            external_ids,
            ..Default::default()
        };
        movie
            .save(db)
            .await
            .unwrap();
        db::MediaRelation::add_collection_items(db, &child.id, &[movie.id])
            .await
            .unwrap();

        let body: serde_json::Value = server
            .get("/userviews")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json();
        let group_id = group
            .id
            .to_string()
            .replace('-', "");

        assert!(
            body["Items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["Id"].as_str() == Some(group_id.as_str())),
            "group container with a populated subcollection must appear in /UserViews; got: {body}"
        );
    }

    // Regression: GET /Items?parentId=<alias-uuid> used db::Media::get_by_id for the parent
    // lookup, which does a straight WHERE id = $1 and cannot follow alias mappings in the
    // in-memory store. Stremio addons expose series under a virtual alias UUID; children are
    // stored under the canonical UUID, so browsing returned empty. This test would have
    // returned TotalRecordCount=0 before the fix.
    #[tokio::test]
    async fn parent_id_alias_resolves_children() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth).await;
        let now = Utc::now().naive_utc();

        let series =
            insert_media(db, "Alias Show", db::MediaKind::Series, "tt9000001").await;
        let season_id = crate::common::stable_media_uuid(
            &db::MediaKind::Season,
            &format!("{}:1", series.id),
        );
        let mut season = db::Media {
            id: season_id,
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            parent_id: Some(series.id),
            grandparent_id: Some(series.id),
            idx: Some(1),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        season
            .save(db)
            .await
            .unwrap();

        // Mimic a Stremio addon virtual alias: store alias_uuid -> canonical series.id.
        let alias_uuid = Uuid::new_v4();
        guard
            .0
            .store
            .save(
                alias_uuid.to_string(),
                series.id,
                std::time::Duration::from_secs(3600),
            );

        let resp = server
            .get(&format!("/users/{}/items", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[(
                "parentId",
                alias_uuid
                    .to_string()
                    .as_str(),
            )])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(0)
                > 0,
            "browsing a series via its alias UUID must return children; got TotalRecordCount={}",
            body["TotalRecordCount"]
        );
        assert!(
            body["Items"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .any(|i| i["Name"] == "Season 1")
                })
                .unwrap_or(false),
            "Season 1 must appear when browsing the series via its alias UUID"
        );
    }

    // Regression: GET /items/latest with no ParentId sorted every row by
    // DateCreated with no kind filter, so a person added last by a metadata
    // refresh came first and filled the home screen's rows where the movies and
    // shows belong (the Jellyfin Roku app showed only actors).
    #[tokio::test]
    async fn items_latest_without_parent_lists_no_people() {
        let (server, guard, token) = authenticated_server().await;
        let auth_hdr = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let mut movie =
            insert_media(db, "A Movie", db::MediaKind::Movie, "tt8100001").await;
        // A digital release a month ago: a movie with no digital date and a
        // release inside the past year is hidden from browse, as a
        // theatrical-only one.
        let now = Utc::now().naive_utc();
        movie.released_at = Some(now - chrono::Duration::days(365));
        movie.digital_released_at = Some(now - chrono::Duration::days(30));
        movie
            .save(db)
            .await
            .unwrap();
        // Sorts first unless people are excluded: `created_at` is now.
        let person =
            insert_media(db, "An Actor", db::MediaKind::Person, "tt8100002").await;
        // Live TV is created in bulk by EPG refreshes too, and Jellyfin's
        // latest never lists it.
        let others = [
            insert_media(db, "A Channel", db::MediaKind::TvChannel, "tt8100004").await,
            insert_media(db, "A Program", db::MediaKind::TvProgram, "tt8100005").await,
        ];
        // Jellyfin serialises ids as hex without the dashes.
        let movie_id = movie
            .id
            .simple()
            .to_string();
        let person_id = person
            .id
            .simple()
            .to_string();

        let resp = server
            .get("/items/latest")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_hdr).unwrap(),
            )
            .add_query_params(&[("limit", "20")])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        // Latest answers with a bare array, as Jellyfin does.
        let items = body
            .as_array()
            .or_else(|| body["Items"].as_array())
            .expect("items array")
            .clone();
        let ids: Vec<&str> = items
            .iter()
            .filter_map(|i| i["Id"].as_str())
            .collect();
        assert!(
            ids.contains(&movie_id.as_str()),
            "the movie must be listed as latest: {ids:?} movie={movie_id} person={person_id}"
        );
        assert!(
            !ids.contains(&person_id.as_str()),
            "a person must never be listed as latest: {ids:?}"
        );
        for other in &others {
            let id = other
                .id
                .simple()
                .to_string();
            assert!(
                !ids.contains(&id.as_str()),
                "{} must never be listed as latest: {ids:?}",
                other.kind
            );
        }
    }

    #[tokio::test]
    async fn items_latest_tv_orders_series_by_latest_episode_added() {
        let (server, guard, token) = authenticated_server().await;
        let auth_hdr = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let now = Utc::now().naive_utc();

        let mut tv_lib = db::Media {
            title: "TV Shows".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            collection_media_kind: Some(db::CollectionMediaKind::Series),
            created_at: now - chrono::Duration::days(30),
            updated_at: now - chrono::Duration::days(30),
            ..Default::default()
        };
        tv_lib
            .save(db)
            .await
            .unwrap();

        let mut series_old =
            insert_media(db, "Old Show", db::MediaKind::Series, "tt8100101").await;
        series_old.created_at = now - chrono::Duration::days(10);
        series_old.updated_at = now - chrono::Duration::days(10);
        series_old
            .save(db)
            .await
            .unwrap();

        let mut series_new =
            insert_media(db, "New Show", db::MediaKind::Series, "tt8100102").await;
        series_new.created_at = now - chrono::Duration::days(5);
        series_new.updated_at = now - chrono::Duration::days(5);
        series_new
            .save(db)
            .await
            .unwrap();

        let mut series_empty =
            insert_media(db, "Empty Show", db::MediaKind::Series, "tt8100103").await;
        series_empty.created_at = now - chrono::Duration::days(3);
        series_empty.updated_at = now - chrono::Duration::days(3);
        series_empty
            .save(db)
            .await
            .unwrap();

        db::MediaRelation::add_collection_items(
            db,
            &tv_lib.id,
            &[series_old.id, series_new.id, series_empty.id],
        )
        .await
        .unwrap();

        let mut season = db::Media {
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            parent_id: Some(series_old.id),
            grandparent_id: Some(series_old.id),
            idx: Some(1),
            created_at: now - chrono::Duration::days(10),
            updated_at: now - chrono::Duration::days(10),
            ..Default::default()
        };
        season
            .save(db)
            .await
            .unwrap();

        let mut episode = db::Media {
            title: "Episode 1".to_string(),
            kind: db::MediaKind::Episode,
            parent_id: Some(season.id),
            grandparent_id: Some(series_old.id),
            idx: Some(1),
            parent_idx: Some(1),
            released_at: Some(now - chrono::Duration::days(1)),
            created_at: now + chrono::Duration::hours(1),
            updated_at: now + chrono::Duration::hours(1),
            ..Default::default()
        };
        episode
            .save(db)
            .await
            .unwrap();

        let expected = vec![
            series_old
                .id
                .simple()
                .to_string(),
            series_empty
                .id
                .simple()
                .to_string(),
            series_new
                .id
                .simple()
                .to_string(),
        ];

        for query in [
            vec![
                (
                    "parentId",
                    tv_lib
                        .id
                        .simple()
                        .to_string(),
                ),
                ("limit", "20".to_string()),
            ],
            vec![
                ("includeItemTypes", "Series".to_string()),
                ("limit", "20".to_string()),
            ],
        ] {
            let resp = server
                .get("/items/latest")
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth_hdr).unwrap(),
                )
                .add_query_params(&query)
                .await;
            resp.assert_status_ok();
            let body: serde_json::Value = resp.json();
            let items = body
                .as_array()
                .or_else(|| body["Items"].as_array())
                .expect("items array");
            let ids: Vec<String> = items
                .iter()
                .filter_map(|i| {
                    i["Id"]
                        .as_str()
                        .map(ToString::to_string)
                })
                .collect();
            assert_eq!(ids, expected, "unexpected order for query {query:?}");
        }
    }

    // Regression: GET /items/latest?parentId=<alias-uuid> used db::Media::get_by_id for the
    // parent lookup, so collection-level filters (IsUnplayed, sort) were silently skipped when
    // the parent arrived via an alias UUID. This test would return all items (not just unplayed)
    // before the fix.
    #[tokio::test]
    async fn items_latest_alias_applies_collection_filters() {
        let (server, guard, token) = authenticated_server().await;
        let auth_hdr = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth_hdr).await;
        let now = Utc::now().naive_utc();

        // A manual collection with auto-unplayed filtering enabled.
        let mut collection = db::Media {
            title: "Alias Collection".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            collection_latest_auto_unplayed: Some(true),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        collection
            .save(db)
            .await
            .unwrap();

        // Two movies in the collection.
        let movie_a =
            insert_media(db, "Movie A", db::MediaKind::Movie, "tt8000001").await;
        let movie_b =
            insert_media(db, "Movie B", db::MediaKind::Movie, "tt8000002").await;
        db::MediaRelation::add_collection_items(
            db,
            &collection.id,
            &[movie_a.id, movie_b.id],
        )
        .await
        .unwrap();

        // Mark Movie A as played.
        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();
        let mut ms = db::UserMediaState::get_or_new(db, &user, &movie_a)
            .await
            .unwrap();
        ms.play_count = 1;
        ms.save(db)
            .await
            .unwrap();

        // Store alias_uuid -> canonical collection.id.
        let alias_uuid = Uuid::new_v4();
        guard
            .0
            .store
            .save(
                alias_uuid.to_string(),
                collection.id,
                std::time::Duration::from_secs(3600),
            );

        let resp = server
            .get("/items/latest")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_hdr).unwrap(),
            )
            .add_query_params(&[
                (
                    "parentId",
                    alias_uuid
                        .to_string()
                        .as_str(),
                ),
                ("userId", user_id.as_str()),
            ])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let items = body
            .as_array()
            .unwrap();
        assert_eq!(
            items.len(),
            1,
            "IsUnplayed filter must be applied via alias UUID; expected only Movie B, got: {:?}",
            items
                .iter()
                .map(|i| &i["Name"])
                .collect::<Vec<_>>()
        );
        assert_eq!(items[0]["Name"], "Movie B");
    }

    #[tokio::test]
    async fn items_latest_defaults_limit_to_20_and_honors_is_played() {
        let (server, guard, token) = authenticated_server().await;
        let auth_hdr = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        let released = Utc::now().naive_utc() - chrono::Duration::days(30);
        let mut movies = Vec::new();
        for idx in 0..25 {
            let imdb = format!("tt7700{idx:03}");
            let mut m = db::Media {
                title: format!("Latest Movie {idx}"),
                kind: db::MediaKind::Movie,
                digital_released_at: Some(released),
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new(imdb).ok(),
                    ..Default::default()
                },
                ..Default::default()
            };
            m.save(db)
                .await
                .unwrap();
            movies.push(m);
        }
        let mut ms = db::UserMediaState::get_or_new(db, &user, &movies[0])
            .await
            .unwrap();
        ms.play_count = 1;
        ms.save(db)
            .await
            .unwrap();

        let default_resp = server
            .get("/items/latest")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_hdr).unwrap(),
            )
            .await;
        default_resp.assert_status_ok();
        let default_items: Vec<serde_json::Value> = default_resp.json();
        assert_eq!(
            default_items.len(),
            20,
            "/items/latest must default Limit to 20 per Jellyfin spec"
        );

        let played_resp = server
            .get("/items/latest?isPlayed=true")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_hdr).unwrap(),
            )
            .await;
        played_resp.assert_status_ok();
        let played_items: Vec<serde_json::Value> = played_resp.json();
        assert_eq!(played_items.len(), 1);
        assert_eq!(
            played_items[0]["Id"],
            movies[0]
                .id
                .simple()
                .to_string()
        );
    }

    // Regression: resolve_item's fast path handles Uuid aliases (store has alias→canonical Uuid).
    // This test covers the persist_from_store path where the store holds a db::Media object
    // (not yet a Uuid alias) — i.e. the very first time a Stremio addon series is browsed
    // before any alias mapping has been established.
    #[tokio::test]
    async fn parent_id_resolves_via_persist_from_store() {
        let (server, guard, token) = authenticated_server().await;
        let auth_hdr = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth_hdr).await;
        let now = Utc::now().naive_utc();

        // Build the canonical series (IMDB-derived UUID) and insert it into DB.
        let (canonical_id, series_ext) =
            make_content_ids(db::MediaKind::Series, "tt9000002");
        let mut series = db::Media {
            id: canonical_id,
            title: "Store Persist Show".to_string(),
            kind: db::MediaKind::Series,
            external_ids: series_ext.clone(),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        // Season linked to the canonical series UUID.
        let season_id = crate::common::stable_media_uuid(
            &db::MediaKind::Season,
            &format!("{}:1", canonical_id),
        );
        let mut season = db::Media {
            id: season_id,
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            parent_id: Some(canonical_id),
            grandparent_id: Some(canonical_id),
            idx: Some(1),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        season
            .save(db)
            .await
            .unwrap();

        // Mimic a Stremio addon first encounter: store a db::Media under a synthetic UUID.
        // persist_from_store will recompute the canonical UUID from the IMDB ID, find it in DB,
        // and return it — without any Uuid alias pre-existing in the store.
        let alias_uuid = Uuid::new_v4();
        let stub = db::Media {
            id: alias_uuid,
            title: "Store Persist Show".to_string(),
            kind: db::MediaKind::Series,
            external_ids: series_ext,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        guard
            .0
            .store
            .save(
                alias_uuid.to_string(),
                stub,
                std::time::Duration::from_secs(3600),
            );

        let resp = server
            .get(&format!("/users/{}/items", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_hdr).unwrap(),
            )
            .add_query_params(&[(
                "parentId",
                alias_uuid
                    .to_string()
                    .as_str(),
            )])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(0)
                > 0,
            "browsing via a store-persisted db::Media alias must return children; got TotalRecordCount={}",
            body["TotalRecordCount"]
        );
        assert!(
            body["Items"]
                .as_array()
                .map(|a| a
                    .iter()
                    .any(|i| i["Name"] == "Season 1"))
                .unwrap_or(false),
            "Season 1 must appear when browsing via a db::Media alias in the store"
        );
    }

    /// Build a Movie row carrying probe data with French (index 2) and English
    /// (index 3) subtitle tracks. A fresh `streams_refreshed_at` makes
    /// `refresh_streams` short-circuit, so the detail page serves the probe data
    /// directly — mirroring `playback::tests::insert_subtitle_source`.
    async fn insert_subtitle_movie(ctx: &crate::AppContext) -> db::Media {
        let now = Utc::now().naive_utc();
        let probe = crate::api::MediaSourceInfo {
            container: Some(VideoContainer::Mp4),
            bitrate: Some(8_000_000),
            run_time_ticks: Some(100_000_000),
            media_streams: vec![
                crate::api::MediaStream {
                    codec: Some("h264".to_string()),
                    type_: crate::api::MediaStreamType::Video,
                    index: 0,
                    width: Some(1920),
                    height: Some(1080),
                    ..Default::default()
                },
                crate::api::MediaStream {
                    codec: Some("aac".to_string()),
                    type_: crate::api::MediaStreamType::Audio,
                    index: 1,
                    ..Default::default()
                },
                crate::api::MediaStream {
                    codec: Some("subrip".to_string()),
                    type_: crate::api::MediaStreamType::Subtitle,
                    index: 2,
                    language: Some("fra".to_string()),
                    is_text_subtitle_stream: true,
                    ..Default::default()
                },
                crate::api::MediaStream {
                    codec: Some("subrip".to_string()),
                    type_: crate::api::MediaStreamType::Subtitle,
                    index: 3,
                    language: Some("eng".to_string()),
                    is_text_subtitle_stream: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let (id, ext) =
            make_content_ids(db::MediaKind::Movie, "tt-sub-fallback-detail");
        let mut media = db::Media {
            id,
            title: "Subtitle Fallback Detail Test".to_string(),
            kind: db::MediaKind::Movie,
            external_ids: ext,
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(
                    "test-fixture-subs-detail.mkv".into(),
                ),
                ..Default::default()
            }),
            probe_data: Some(probe),
            streams_refreshed_at: Some(now),
            created_at: now,
            updated_at: now,
            released_at: Some(now - chrono::Duration::days(365)),
            ..Default::default()
        };
        media
            .save(&ctx.db)
            .await
            .expect("insert_subtitle_movie failed");
        media
    }

    /// Items detail deliberately never shows subtitle tracks — addon subtitle
    /// fetches are slow network round trips and most clients never surface
    /// subtitles on a details page anyway. Only PlaybackInfo (called when a
    /// client actually starts playback) advertises them. This must hold even
    /// when embedded subtitle streams are present in probe data and a server
    /// metadata-language fallback would otherwise pick one as default.
    #[tokio::test]
    async fn test_items_detail_never_shows_subtitle_tracks() {
        use crate::{api::ServerConfiguration, db::Settings};

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let ctx = &guard.0;
        let media = insert_subtitle_movie(ctx).await;

        Settings::set_config(
            &ctx.db,
            &ServerConfiguration {
                preferred_metadata_language: Some("fr".to_string()),
                ..ServerConfiguration::default()
            },
        )
        .await
        .expect("set server config");

        let resp = server
            .get(&format!("/items/{}", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[("Fields", "MediaSources")])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let streams = body["MediaSources"][0]["MediaStreams"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            streams
                .iter()
                .all(|s| s["Type"] != "Subtitle"),
            "Items detail must never include subtitle streams, even embedded ones from probe data"
        );
        assert_eq!(
            body["MediaSources"][0]["DefaultSubtitleStreamIndex"],
            serde_json::Value::Null,
            "Items detail must never set a default subtitle stream index"
        );
    }

    /// A subtitle file next to the video is listed on the item at the index
    /// PlaybackInfo gives it, and served at that index without a session:
    /// Android TV hands the item's subtitles to an external player, which
    /// fetches them with no credentials.
    #[tokio::test]
    async fn a_sidecar_subtitle_is_listed_on_the_item_like_in_playbackinfo() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let ctx = &guard.0;
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now().naive_utc();

        let addon = crate::addons::addon::Addon {
            id: Uuid::new_v4(),
            name: "local".to_string(),
            preset: remux_sdks::remux::AddonPresetRef {
                kind: "opendal-local".to_string(),
                config: serde_json::json!({
                    "media_kind": "movie",
                    "paths": [dir.path().to_str().unwrap()],
                })
                .into(),
            },
            resources: vec![
                remux_sdks::stremio::ResourceType::Stream,
                remux_sdks::stremio::ResourceType::Subtitles,
            ],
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
        ctx.addons
            .reload(&ctx.db, &ctx.config)
            .await
            .unwrap();
        let sub_name = "Sidecar.Movie.2020.hu.srt";
        let sub_path = dir
            .path()
            .join(sub_name);
        std::fs::write(&sub_path, "1\n00:00:01,000 --> 00:00:02,000\nSzia\n").unwrap();
        sqlx::query(
            "INSERT INTO opendal_files (id, addon_id, media_kind, path, name, imdb_id, scanned_at) \
             VALUES (?, ?, 'subtitle', ?, ?, 'tt7000001', ?)",
        )
        .bind(Uuid::new_v4())
        .bind(addon.id)
        .bind(sub_path.to_str().unwrap())
        .bind(sub_name)
        .bind(now)
        .execute(&ctx.db)
        .await
        .unwrap();

        let movie =
            insert_media(&ctx.db, "Sidecar Movie", db::MediaKind::Movie, "tt7000001")
                .await;
        let id = movie.id;
        sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
            .bind(now)
            .bind(id)
            .execute(&ctx.db)
            .await
            .unwrap();
        let mut stream = db::Media {
            title: "Sidecar.Movie.2020.mkv".to_string(),
            kind: db::MediaKind::Stream,
            parent_id: Some(id),
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(
                    "Sidecar.Movie.2020.mkv".into(),
                ),
                filename: Some("Sidecar.Movie.2020.mkv".to_string()),
                ..Default::default()
            }),
            probe_data: Some(crate::api::MediaSourceInfo {
                container: Some(VideoContainer::Mkv),
                bitrate: Some(8_000_000),
                run_time_ticks: Some(100_000_000),
                media_streams: vec![
                    crate::api::MediaStream {
                        codec: Some("h264".to_string()),
                        type_: crate::api::MediaStreamType::Video,
                        index: 0,
                        width: Some(1920),
                        height: Some(1080),
                        ..Default::default()
                    },
                    crate::api::MediaStream {
                        codec: Some("aac".to_string()),
                        type_: crate::api::MediaStreamType::Audio,
                        index: 1,
                        ..Default::default()
                    },
                ],
                remux: Some(remux_sdks::remux::MediaSourceRemuxInfo {
                    source: Some(crate::api::ProbeOrigin::Ffprobe),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        stream
            .save(&ctx.db)
            .await
            .unwrap();

        let sidecar = |body: &serde_json::Value| {
            body["MediaSources"][0]["MediaStreams"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["Type"] == "Subtitle" && s["Language"] == "hu")
                .map(|s| {
                    (
                        s["Index"]
                            .as_i64()
                            .unwrap(),
                        s["IsExternal"].clone(),
                        s["Path"].clone(),
                    )
                })
        };
        let item: serde_json::Value = server
            .get(&format!("/items/{id}"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[("Fields", "MediaSources")])
            .await
            .json();
        let on_item = sidecar(&item).expect("the item lists the sidecar");
        assert_eq!(
            on_item,
            (2, serde_json::json!(true), serde_json::json!(sub_name))
        );

        let playback: serde_json::Value = server
            .post(&format!("/items/{id}/playbackinfo"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&serde_json::json!({ "MaxStreamingBitrate": 100_000_000 }))
            .await
            .json();
        assert_eq!(sidecar(&playback).map(|(index, ..)| index), Some(on_item.0));

        let resp = server
            .get(&format!(
                "/videos/{id}/{}/subtitles/{}/stream.srt",
                item["MediaSources"][0]["Id"]
                    .as_str()
                    .unwrap(),
                on_item.0
            ))
            .await;
        resp.assert_status_ok();
        assert!(
            resp.text()
                .contains("Szia")
        );
    }

    async fn insert_group_container(
        db: &sqlx::SqlitePool,
        title: &str,
        promoted: bool,
    ) -> db::Media {
        let now = Utc::now().naive_utc();
        let mut c = db::Media {
            title: title.to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            collection_media_kind: Some(db::CollectionMediaKind::Collection),
            promoted,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        c.save(db)
            .await
            .expect("insert_group_container failed");
        c
    }

    #[tokio::test]
    async fn group_container_returns_only_explicit_children() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth).await;

        let group = insert_group_container(db, "TV Groups", false).await;
        let child_a =
            insert_smart_collection(db, "Netflix", db::CollectionMediaKind::Series)
                .await;
        let child_b =
            insert_smart_collection(db, "HBO", db::CollectionMediaKind::Series).await;
        let _unrelated =
            insert_smart_collection(db, "Disney", db::CollectionMediaKind::Movie).await;

        db::Media::set_parent_id(db, &[child_a.id, child_b.id], Some(group.id))
            .await
            .unwrap();

        let body: serde_json::Value = server
            .get(&format!("/users/{user_id}/items"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[(
                "parentId",
                group
                    .id
                    .to_string()
                    .as_str(),
            )])
            .await
            .json();

        let empty = vec![];
        let names: Vec<&str> = body["Items"]
            .as_array()
            .unwrap_or(&empty)
            .iter()
            .filter_map(|i| i["Name"].as_str())
            .collect();

        assert!(
            names.contains(&"Netflix"),
            "child Netflix must appear; got: {names:?}"
        );
        assert!(
            names.contains(&"HBO"),
            "child HBO must appear; got: {names:?}"
        );
        assert!(
            !names.contains(&"Disney"),
            "unrelated Disney must not appear; got: {names:?}"
        );
        assert_eq!(
            names.len(),
            2,
            "only explicit children should appear; got: {names:?}"
        );
    }

    // patch_item must reject collection_type=collections when collection_kind is absent or non-manual.
    #[tokio::test]
    async fn patch_item_rejects_group_container_without_valid_kind() {
        use serde_json::json;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let now = Utc::now().naive_utc();

        let mut col = db::Media {
            title: "Test Col".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Smart),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        col.save(db)
            .await
            .unwrap();

        // No collection_kind → must 400
        server
            .patch(&format!("/items/{}", col.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "CollectionType": "collections" }))
            .expect_failure()
            .await
            .assert_status(http::StatusCode::BAD_REQUEST);

        // collection_kind=smart → allowed
        server
            .patch(&format!("/items/{}", col.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(
                &json!({ "CollectionType": "collections", "CollectionKind": "smart" }),
            )
            .await
            .assert_status(http::StatusCode::NO_CONTENT);

        // collection_kind=manual → allowed
        server
            .patch(&format!("/items/{}", col.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(
                &json!({ "CollectionType": "collections", "CollectionKind": "manual" }),
            )
            .await
            .assert_status(http::StatusCode::NO_CONTENT);
    }

    /// Jellyfin always sends `LibraryOptions.PathInfos`, empty when a library
    /// has no folders, and clients such as Tunarr reject a library without it
    /// (#840).
    #[tokio::test]
    async fn virtual_folders_always_list_path_infos() {
        let (server, guard, token) = authenticated_server().await;
        let now = Utc::now().naive_utc();
        let mut library = db::Media {
            title: "Movies".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Smart),
            promoted: true,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        library
            .save(
                &guard
                    .0
                    .db,
            )
            .await
            .unwrap();

        let folders: serde_json::Value = server
            .get("/library/virtualfolders")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .await
            .json();
        let folders = folders
            .as_array()
            .unwrap();
        assert!(!folders.is_empty(), "{folders:?}");
        for folder in folders {
            assert_eq!(
                folder["LibraryOptions"]["PathInfos"],
                serde_json::json!([]),
                "{folder}"
            );
        }
    }

    // update_virtual_folder must reject collection_type=collections when collection_kind is absent.
    #[tokio::test]
    async fn update_virtual_folder_rejects_group_container_without_valid_kind() {
        use serde_json::json;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let now = Utc::now().naive_utc();

        let mut col = db::Media {
            title: "VF Test".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Smart),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        col.save(db)
            .await
            .unwrap();

        // No collection_kind → must 400 (was silently accepted before fix)
        server
            .post("/library/virtualfolders/LibraryOptions")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "Id": col.id, "Name": "VF Test", "CollectionType": "collections" }))
            .expect_failure()
            .await
            .assert_status(http::StatusCode::BAD_REQUEST);

        // collection_kind=manual → must succeed
        server
            .post("/library/virtualfolders/LibraryOptions")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "Id": col.id, "Name": "VF Test", "CollectionType": "collections", "CollectionKind": "manual" }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);
    }

    async fn insert_smart_group_container(
        db: &sqlx::SqlitePool,
        title: &str,
        filter: CollectionFilter,
    ) -> db::Media {
        let now = Utc::now().naive_utc();
        let mut c = db::Media {
            title: title.to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Smart),
            collection_media_kind: Some(db::CollectionMediaKind::Collection),
            collection_smart_filter: Some(filter),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        c.save(db)
            .await
            .expect("insert_smart_group_container failed");
        c
    }

    async fn tag_collection(db: &sqlx::SqlitePool, media_id: Uuid, tag: &str) {
        sqlx::query("INSERT OR IGNORE INTO media_tags (media_id, tag) VALUES (?, ?)")
            .bind(media_id)
            .bind(tag)
            .execute(db)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn smart_group_container_returns_tag_matched_children() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth).await;

        let group = insert_smart_group_container(
            db,
            "Sci-Fi Collections",
            tag_filter("genre:scifi"),
        )
        .await;

        let tagged_col = insert_smart_collection(
            db,
            "Sci-Fi Movies",
            db::CollectionMediaKind::Movie,
        )
        .await;
        let untagged_col = insert_smart_collection(
            db,
            "Comedy Movies",
            db::CollectionMediaKind::Movie,
        )
        .await;

        // Give each collection a child so they're not excluded by childless filter.
        let m1 = insert_media(db, "Alien", db::MediaKind::Movie, "tt0078748").await;
        let m2 =
            insert_media(db, "Dumb Movie", db::MediaKind::Movie, "tt0078749").await;
        db::MediaRelation::add_collection_items(db, &tagged_col.id, &[m1.id])
            .await
            .unwrap();
        db::MediaRelation::add_collection_items(db, &untagged_col.id, &[m2.id])
            .await
            .unwrap();

        tag_collection(db, tagged_col.id, "genre:scifi").await;

        let body: serde_json::Value = server
            .get(&format!("/users/{user_id}/items"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[(
                "parentId",
                group
                    .id
                    .to_string()
                    .as_str(),
            )])
            .await
            .json();

        let empty = vec![];
        let names: Vec<&str> = body["Items"]
            .as_array()
            .unwrap_or(&empty)
            .iter()
            .filter_map(|i| i["Name"].as_str())
            .collect();

        assert!(
            names.contains(&"Sci-Fi Movies"),
            "tagged collection must appear in smart group; got: {names:?}"
        );
        assert!(
            !names.contains(&"Comedy Movies"),
            "untagged collection must not appear in smart group; got: {names:?}"
        );
    }

    /// Android TV refetches the item by MediaSource Id when the user picks a
    /// version, then plays `mediaSources.get(0)` because no source Id equals the
    /// item Id. The requested group's source must therefore come first.
    /// Regression test for issue #220.
    #[tokio::test]
    async fn test_items_get_by_stream_group_id_puts_that_group_first() {
        use crate::api;
        use remux_sdks::remux::{
            StreamFilter, StreamQuality, StreamResolution, StreamRule,
        };

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let ctx = &guard.0;
        let now = Utc::now().naive_utc();

        let _web_group = db::StreamGroup::create(
            &ctx.db,
            "1080p · WEB",
            StreamFilter {
                match_mode: FilterMatchMode::All,
                rules: vec![
                    StreamRule::Resolution {
                        op: SetOp::In,
                        values: vec![StreamResolution::R1080p],
                    },
                    StreamRule::Quality {
                        op: SetOp::In,
                        values: vec![StreamQuality::WebDl, StreamQuality::WebRip],
                    },
                ],
            },
            0,
        )
        .await
        .unwrap();

        let bluray_group = db::StreamGroup::create(
            &ctx.db,
            "1080p · Blu-ray",
            StreamFilter {
                match_mode: FilterMatchMode::All,
                rules: vec![
                    StreamRule::Resolution {
                        op: SetOp::In,
                        values: vec![StreamResolution::R1080p],
                    },
                    StreamRule::Quality {
                        op: SetOp::In,
                        values: vec![StreamQuality::BluRay, StreamQuality::BluRayRemux],
                    },
                ],
            },
            1,
        )
        .await
        .unwrap();

        let make_probe = || api::MediaSourceInfo {
            container: Some(VideoContainer::Mkv),
            bitrate: Some(8_000_000),
            run_time_ticks: Some(100_000_000),
            media_streams: vec![
                api::MediaStream {
                    codec: Some("h264".to_string()),
                    type_: api::MediaStreamType::Video,
                    index: 0,
                    width: Some(1920),
                    height: Some(1080),
                    ..Default::default()
                },
                api::MediaStream {
                    codec: Some("aac".to_string()),
                    type_: api::MediaStreamType::Audio,
                    index: 1,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let movie =
            insert_media(&ctx.db, "Test Movie", db::MediaKind::Movie, "tt8888888")
                .await;
        sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
            .bind(now)
            .bind(movie.id)
            .execute(&ctx.db)
            .await
            .unwrap();

        for (idx, filename) in [
            (0, "TestMovie.2026.1080p.WEB-DL.H264.mkv"),
            (1, "TestMovie.2026.1080p.BluRay.x264.mkv"),
        ] {
            let mut stream = db::Media {
                title: filename.to_string(),
                kind: db::MediaKind::Stream,
                parent_id: Some(movie.id),
                idx: Some(idx),
                stream_info: Some(crate::stream::StreamInfo {
                    descriptor: crate::stream::StreamDescriptor::Local(filename.into()),
                    filename: Some(filename.to_string()),
                    ..Default::default()
                }),
                probe_data: Some(make_probe()),
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            stream
                .save(&ctx.db)
                .await
                .unwrap();
        }

        // Loading the item first writes the `gitem:{user}:{group}` mapping that
        // /items/{group} needs, exactly like the real client flow.
        let resp = server
            .get(&format!("/items/{}", movie.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let sources = body["MediaSources"]
            .as_array()
            .unwrap();
        assert_eq!(sources.len(), 2, "expected one source per group");
        assert_eq!(
            sources[0]["Name"]
                .as_str()
                .unwrap(),
            "1080p · WEB"
        );
        assert_eq!(
            sources[0]["Id"]
                .as_str()
                .unwrap(),
            movie
                .id
                .simple()
                .to_string(),
            "source[0] keeps the item id in the default listing"
        );
        assert_eq!(
            sources[1]["Id"]
                .as_str()
                .unwrap(),
            bluray_group
                .id
                .simple()
                .to_string(),
        );

        let resp2 = server
            .get(&format!("/items/{}", bluray_group.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp2.assert_status_ok();
        let body2: serde_json::Value = resp2.json();
        let sources2 = body2["MediaSources"]
            .as_array()
            .unwrap();

        assert_eq!(
            sources2.len(),
            2,
            "the full version list must stay available"
        );
        assert_eq!(
            sources2[0]["Name"]
                .as_str()
                .unwrap(),
            "1080p · Blu-ray",
            "the requested group must be MediaSources[0] — Android TV plays get(0)"
        );
        // A picked group comes back under its version id for this movie, not the
        // shared group id: the group is the same row for every title.
        let version = crate::services::VersionId::new(movie.id, bluray_group.id).id();
        let simple = |id: uuid::Uuid| {
            id.simple()
                .to_string()
        };
        assert_eq!(
            sources2[0]["Id"]
                .as_str()
                .unwrap(),
            simple(version),
            "the hoisted source carries the version id, so the client sends it back"
        );
        assert_eq!(
            body2["Id"]
                .as_str()
                .unwrap(),
            simple(version),
            "a picked version is an item of its own, as in Jellyfin"
        );

        // Opening another title with the same group repoints the shared group id.
        // The version id the client holds must still mean this movie.
        let other =
            insert_media(&ctx.db, "Other Movie", db::MediaKind::Movie, "tt7777779")
                .await;
        let user_id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM users LIMIT 1")
            .fetch_one(&ctx.db)
            .await
            .unwrap();
        crate::services::StreamService::save_group_item(
            &ctx.store,
            UserId(user_id),
            StreamGroupId(bluray_group.id),
            ItemId(other.id),
        );
        let request = |method: http::Method, path: String| {
            server
                .method(method, &path)
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
        };
        let again: serde_json::Value =
            request(http::Method::GET, format!("/items/{version}"))
                .await
                .json();
        assert_eq!(again["Name"], "Test Movie");
        assert_eq!(again["Id"], simple(version));

        let resp3 = request(
            http::Method::POST,
            format!(
                "/items/{version}/playbackinfo?mediaSourceId={}",
                simple(version)
            ),
        )
        .json(&serde_json::json!({}))
        .await;
        resp3.assert_status_ok();
        let info: serde_json::Value = resp3.json();
        assert_eq!(
            info["MediaSources"][0]["Name"]
                .as_str()
                .unwrap(),
            "1080p · Blu-ray",
            "PlaybackInfo for the picked version must offer that group"
        );

        request(http::Method::POST, "/sessions/playing".to_string())
            .json(&serde_json::json!({
                "ItemId": simple(version),
                "MediaSourceId": simple(version),
                "PlaySessionId": "picked-group-session",
                "PositionTicks": 0,
            }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);
        let live = ctx
            .sessions
            .get("picked-group-session")
            .unwrap();
        assert_eq!(
            live.item_id, movie.id,
            "playback is recorded against the movie"
        );
        assert_eq!(
            live.media_source_id
                .as_deref(),
            Some(simple(bluray_group.id).as_str()),
            "the session knows the plain group as its source"
        );

        // Android TV's external player only sends a stop, without a session.
        request(http::Method::POST, "/sessions/playing/stopped".to_string())
            .json(&serde_json::json!({
                "ItemId": simple(version),
                "MediaSourceId": simple(version),
                "PositionTicks": 600_000_000i64,
            }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);
        let position = |id: uuid::Uuid| {
            sqlx::query_scalar::<_, i64>(
                "SELECT COALESCE(MAX(playback_position), 0) FROM user_media_state WHERE media_id = ?",
            )
            .bind(id)
            .fetch_one(&ctx.db)
        };
        assert!(
            position(movie.id)
                .await
                .unwrap()
                > 0
        );
        assert_eq!(
            position(other.id)
                .await
                .unwrap(),
            0
        );

        // The version shows the movie's poster.
        let dir = tempfile::tempdir().unwrap();
        let poster = dir
            .path()
            .join("poster.png");
        image::RgbImage::new(1, 1)
            .save(&poster)
            .unwrap();
        db::MediaImage::save(
            &ctx.db,
            movie.id,
            db::ImageKind::Primary,
            poster
                .to_str()
                .unwrap(),
            None,
            None,
        )
        .await
        .unwrap();
        server
            .get(&format!("/items/{version}/images/primary"))
            .await
            .assert_status_ok();
    }

    /// As in Jellyfin, fetching a version by its id returns that version as the
    /// item, with its own source first. Android TV refetches it when a version
    /// is picked and only plays a source whose id equals the item id, otherwise
    /// it toasts "No playable items". Watch state still belongs to the movie.
    #[tokio::test]
    async fn a_picked_version_comes_back_as_an_item_of_its_own() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let ctx = &guard.0;
        let now = Utc::now().naive_utc();

        let movie =
            insert_media(&ctx.db, "Test Movie", db::MediaKind::Movie, "tt7777777")
                .await;
        sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
            .bind(now)
            .bind(movie.id)
            .execute(&ctx.db)
            .await
            .unwrap();
        let mut streams = vec![];
        for (idx, filename) in [
            (0, "TestMovie.2026.1080p.WEB-DL.H264.mkv"),
            (1, "TestMovie.2026.1080p.BluRay.x264.mkv"),
        ] {
            let mut stream = db::Media {
                title: filename.to_string(),
                kind: db::MediaKind::Stream,
                parent_id: Some(movie.id),
                idx: Some(idx),
                stream_info: Some(crate::stream::StreamInfo {
                    descriptor: crate::stream::StreamDescriptor::Local(filename.into()),
                    filename: Some(filename.to_string()),
                    ..Default::default()
                }),
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            stream
                .save(&ctx.db)
                .await
                .unwrap();
            streams.push(stream);
        }
        let item = |id: uuid::Uuid, auth: String| {
            let server = &server;
            async move {
                let resp = server
                    .get(&format!("/items/{id}"))
                    .add_header(
                        http::header::AUTHORIZATION,
                        HeaderValue::from_str(&auth).unwrap(),
                    )
                    .await;
                resp.assert_status_ok();
                resp.json::<serde_json::Value>()
            }
        };
        let simple = |id: uuid::Uuid| {
            id.simple()
                .to_string()
        };
        let sources_of = |body: &serde_json::Value| -> Vec<String> {
            body["MediaSources"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| {
                    s["Id"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect()
        };
        // Loading the item first, as the client does, is what lists the versions.
        item(movie.id, auth.clone()).await;
        let picked = streams[1].id;

        let body = item(picked, auth.clone()).await;
        assert_eq!(body["Id"], simple(picked));
        assert!(
            sources_of(&body).contains(&simple(picked)),
            "a source must carry the item id, or the external player bails"
        );
        assert_eq!(sources_of(&body)[0], simple(picked), "the pick plays first");

        // Marking the picked version watched marks the movie.
        server
            .post(&format!("/userplayeditems/{picked}"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .assert_status_ok();
        let played = |id: uuid::Uuid| {
            sqlx::query_scalar::<_, bool>(
                "SELECT COALESCE(MAX(play_count), 0) > 0 FROM user_media_state WHERE media_id = ?",
            )
            .bind(id)
            .fetch_one(&ctx.db)
        };
        assert!(
            played(movie.id)
                .await
                .unwrap()
        );
        assert!(
            !played(picked)
                .await
                .unwrap()
        );

        // The version carries the movie's image tags; its poster must load.
        let dir = tempfile::tempdir().unwrap();
        let poster = dir
            .path()
            .join("poster.png");
        image::RgbImage::new(1, 1)
            .save(&poster)
            .unwrap();
        db::MediaImage::save(
            &ctx.db,
            movie.id,
            db::ImageKind::Primary,
            poster
                .to_str()
                .unwrap(),
            None,
            None,
        )
        .await
        .unwrap();
        let tag = item(picked, auth.clone()).await["ImageTags"]["Primary"]
            .as_str()
            .expect("the version shows the movie's poster")
            .to_string();
        server
            .get(&format!("/items/{picked}/images/primary?tag={tag}"))
            .await
            .assert_status_ok();

        // Item routes act on the movie: its ancestors don't include itself, a
        // stream's do.
        let resp = server
            .get(&format!("/items/{picked}/ancestors"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let ancestors: Vec<String> = resp
            .json::<serde_json::Value>()
            .as_array()
            .unwrap()
            .iter()
            .map(|a| {
                a["Id"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert!(!ancestors.contains(&simple(movie.id)));

        // Android TV's external player only sends a stop, without a
        // PlaySessionId. A session of another title on the device must not
        // take the position.
        let other =
            insert_media(&ctx.db, "Other Movie", db::MediaKind::Movie, "tt7777778")
                .await;
        let report = |path: &'static str, body: serde_json::Value| {
            let server = &server;
            let auth = auth.clone();
            async move {
                server
                    .post(path)
                    .add_header(
                        http::header::AUTHORIZATION,
                        HeaderValue::from_str(&auth).unwrap(),
                    )
                    .json(&body)
                    .await
                    .assert_status(http::StatusCode::NO_CONTENT);
            }
        };
        report(
            "/sessions/playing",
            serde_json::json!({
                "ItemId": simple(other.id),
                "PlaySessionId": "other-title",
                "PositionTicks": 0,
            }),
        )
        .await;
        report(
            "/sessions/playing/stopped",
            serde_json::json!({
                "ItemId": simple(picked),
                "MediaSourceId": simple(picked),
                "PositionTicks": 600_000_000i64,
            }),
        )
        .await;
        let position = |id: uuid::Uuid| {
            sqlx::query_scalar::<_, i64>(
                "SELECT COALESCE(MAX(playback_position), 0) FROM user_media_state WHERE media_id = ?",
            )
            .bind(id)
            .fetch_one(&ctx.db)
        };
        assert_eq!(
            position(other.id)
                .await
                .unwrap(),
            0
        );
        assert!(
            position(movie.id)
                .await
                .unwrap()
                > 0
        );
    }

    /// Tracks are wrapped as HLS sources here rather than in the playback layer,
    /// so this URL is built in its own place and needs its own check: it carries
    /// the session token the client must play with.
    #[tokio::test]
    async fn track_media_source_url_carries_the_real_token() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_test_source_of_kind(&guard.0, db::MediaKind::Track).await;

        let resp = server
            .get(&format!("/items/{}", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        resp.assert_status_ok();
        assert_api_keys_are_real(&resp.json::<serde_json::Value>(), &token);
    }

    /// A trailer opened by id is playable: it lists itself as its source, so
    /// clients (Swiftfin) don't take it for a missing, virtual item.
    #[tokio::test]
    async fn a_trailer_opens_as_its_own_source() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let trailer =
            insert_test_source_of_kind(&guard.0, db::MediaKind::Trailer).await;

        let resp = server
            .get(&format!("/items/{}", trailer.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        resp.assert_status_ok();
        let body = resp.json::<serde_json::Value>();
        assert_eq!(body["Type"], "Trailer");
        assert_ne!(body["LocationType"], "Virtual");
        assert_eq!(
            body["MediaSources"][0]["Id"],
            trailer
                .id
                .simple()
                .to_string()
        );
    }

    /// Android TV calls `/items?parentId=<season>&startIndex=1` with no SortBy and
    /// no includeItemTypes. Episodes must come back in episode-number order regardless.
    #[tokio::test]
    async fn items_by_parent_season_sorted_by_episode_number() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        // Insert series → season → episodes in reverse order so insertion order
        // would give the wrong result without an explicit ORDER BY.
        let imdb = db::NonEmptyString::try_new("tt_ep_order_001".to_string()).unwrap();
        let series_id = uuid::Uuid::from(&db::MediaIdRaw {
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: Some(imdb.clone()),
                ..Default::default()
            },
            season: None,
            episode: None,
        });
        let mut series = db::Media {
            id: series_id,
            title: "EpOrderSeries".to_string(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: Some(imdb),
                ..Default::default()
            },
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        let season_id = crate::common::stable_media_uuid(
            &db::MediaKind::Season,
            &format!("{}:1", series_id),
        );
        let mut season = db::Media {
            id: season_id,
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series_id),
            parent_id: Some(series_id),
            idx: Some(1),
            ..Default::default()
        };
        season
            .save(db)
            .await
            .unwrap();

        // Titles deliberately don't sort alphabetically in episode-number order so
        // a title-based sort (the old buggy path) produces a wrong result.
        let ep_titles = ["Zombie Attack", "Apple Pie", "Mango Dreams"];
        for (ep_num, title) in [3i64, 2, 1]
            .iter()
            .zip(
                ep_titles
                    .iter()
                    .rev(),
            )
        {
            let ep_num = *ep_num;
            let mut ep = db::Media {
                id: crate::common::stable_media_uuid(
                    &db::MediaKind::Episode,
                    &format!("{}:{ep_num}", season_id),
                ),
                title: title.to_string(),
                kind: db::MediaKind::Episode,
                grandparent_id: Some(series_id),
                parent_id: Some(season_id),
                parent_idx: Some(1),
                idx: Some(ep_num),
                ..Default::default()
            };
            ep.save(db)
                .await
                .unwrap();
        }

        // Reproduce the exact Android TV request: parentId only, no SortBy, no includeItemTypes.
        // Without includeItemTypes, `kinds` is empty — previously this triggered is_channel_query
        // via vacuous `.all()` truth, causing episodes to sort by channel_number/title instead of idx.
        let resp = server
            .get(&format!(
                "/items?startIndex=0&limit=100&parentId={}",
                season_id.simple()
            ))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let items = body["Items"]
            .as_array()
            .unwrap();

        assert_eq!(items.len(), 3, "expected 3 episodes");
        let indices: Vec<i64> = items
            .iter()
            .map(|i| {
                i["IndexNumber"]
                    .as_i64()
                    .unwrap()
            })
            .collect();
        // Titles sort alphabetically as Apple(2), Mango(3), Zombie(1) — wrong.
        // Correct is episode-number order: 1, 2, 3.
        assert_eq!(
            indices,
            vec![1, 2, 3],
            "episodes must be in episode-number order, got {indices:?}"
        );
    }

    async fn set_max_parental_rating(db: &sqlx::SqlitePool, rating: i32) {
        let mut user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();
        let mut policy = user
            .policy
            .as_ref()
            .map(|p| {
                p.0.clone()
            })
            .unwrap_or_default();
        policy.max_parental_rating = Some(rating);
        user.policy = Some(sqlx::types::Json(policy));
        user.save(db)
            .await
            .unwrap();
    }

    fn parental_rating_filter(max_age: i64) -> CollectionFilter {
        CollectionFilter {
            match_mode: FilterMatchMode::All,
            groups: vec![FilterGroup {
                match_mode: FilterMatchMode::All,
                rules: vec![FilterRule::ParentalRating {
                    op: NumericOp::Lt,
                    value: max_age,
                }],
            }],
        }
    }

    // Episode with no certification_age; series has certification_age=13.
    // max_parental_rating=13 must pass the episode through via grandparent fallback.
    #[tokio::test]
    async fn test_max_parental_rating_episode_inherits_series_rating_pass() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth).await;

        let mut series =
            insert_media(db, "Teen Drama", db::MediaKind::Series, "tt8800001").await;
        series.certification_age = Some(13);
        series
            .save(db)
            .await
            .unwrap();
        let _ep = insert_episode(db, "Pilot", &series).await;

        set_max_parental_rating(db, 13).await;

        let resp = server
            .get(&format!("/users/{user_id}/items"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[("includeItemTypes", "Episode")])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(0),
            1,
            "episode whose series rating equals max must pass"
        );
    }

    // Episode with no certification_age; series has certification_age=16.
    // max_parental_rating=13 must block the episode via grandparent fallback.
    #[tokio::test]
    async fn test_max_parental_rating_episode_inherits_series_rating_block() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth).await;

        let mut series =
            insert_media(db, "Adult Drama", db::MediaKind::Series, "tt8800002").await;
        series.certification_age = Some(16);
        series
            .save(db)
            .await
            .unwrap();
        let _ep = insert_episode(db, "Pilot", &series).await;

        set_max_parental_rating(db, 13).await;

        let resp = server
            .get(&format!("/users/{user_id}/items"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[("includeItemTypes", "Episode")])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(0),
            0,
            "episode whose series rating exceeds max must be blocked"
        );
    }

    // Episode with no certification_age; series also has no certification_age.
    // max_parental_rating must block the episode (unrated is not treated as safe).
    #[tokio::test]
    async fn test_max_parental_rating_unrated_series_blocks_episode() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth).await;

        let series =
            insert_media(db, "Unrated Show", db::MediaKind::Series, "tt8800003").await;
        let _ep = insert_episode(db, "Pilot", &series).await;

        set_max_parental_rating(db, 13).await;

        let resp = server
            .get(&format!("/users/{user_id}/items"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[("includeItemTypes", "Episode")])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(0),
            0,
            "episode with no rating and no series rating must be blocked"
        );
    }

    // ParentalRating filter_rule with Lt=13: episode with unrated self but series=13 must pass.
    #[tokio::test]
    async fn test_filter_rule_parental_rating_episode_inherits_series_pass() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth).await;

        let mut series =
            insert_media(db, "Teen Show", db::MediaKind::Series, "tt8800004").await;
        series.certification_age = Some(13);
        series
            .save(db)
            .await
            .unwrap();
        let _ep = insert_episode(db, "Pilot", &series).await;

        let collection = insert_smart_collection_with_filter(
            db,
            "Kids Shows",
            db::CollectionMediaKind::Series,
            Some(parental_rating_filter(13)),
        )
        .await;

        let resp = server
            .get(&format!("/users/{user_id}/items"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[
                (
                    "parentId",
                    collection
                        .id
                        .to_string()
                        .as_str(),
                ),
                ("recursive", "true"),
                ("includeItemTypes", "Episode"),
            ])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(0),
            1,
            "episode under series with rating<=max must appear"
        );
    }

    // ParentalRating filter_rule with Lt=13: episode under series with rating=16 must be blocked.
    #[tokio::test]
    async fn test_filter_rule_parental_rating_episode_inherits_series_block() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth).await;

        let mut series =
            insert_media(db, "Adult Show", db::MediaKind::Series, "tt8800005").await;
        series.certification_age = Some(16);
        series
            .save(db)
            .await
            .unwrap();
        let _ep = insert_episode(db, "Pilot", &series).await;

        let collection = insert_smart_collection_with_filter(
            db,
            "Kids Shows 2",
            db::CollectionMediaKind::Series,
            Some(parental_rating_filter(13)),
        )
        .await;

        let resp = server
            .get(&format!("/users/{user_id}/items"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[
                (
                    "parentId",
                    collection
                        .id
                        .to_string()
                        .as_str(),
                ),
                ("recursive", "true"),
                ("includeItemTypes", "Episode"),
            ])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(0),
            0,
            "episode under series with rating>max must be blocked"
        );
    }

    // Season has no own certification_age; it inherits via grandparent_id → series.
    // max_parental_rating=13 must pass a season whose series is rated 13.
    #[tokio::test]
    async fn test_max_parental_rating_season_inherits_series_rating_pass() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth).await;

        let mut series =
            insert_media(db, "Teen Series", db::MediaKind::Series, "tt8900001").await;
        series.certification_age = Some(13);
        series
            .save(db)
            .await
            .unwrap();

        let now = chrono::Utc::now().naive_utc();
        let mut season = db::Media {
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            parent_id: Some(series.id),
            grandparent_id: Some(series.id),
            idx: Some(1),
            released_at: Some(now - chrono::Duration::days(365)),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        season
            .save(db)
            .await
            .unwrap();

        set_max_parental_rating(db, 13).await;

        let resp = server
            .get(&format!("/users/{user_id}/items"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[("includeItemTypes", "Season")])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(0),
            1,
            "season whose series rating equals max must pass"
        );
    }

    // max_parental_rating=13 must block a season whose series is rated 16.
    #[tokio::test]
    async fn test_max_parental_rating_season_inherits_series_rating_block() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth).await;

        let mut series =
            insert_media(db, "Adult Series", db::MediaKind::Series, "tt8900002").await;
        series.certification_age = Some(16);
        series
            .save(db)
            .await
            .unwrap();

        let now = chrono::Utc::now().naive_utc();
        let mut season = db::Media {
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            parent_id: Some(series.id),
            grandparent_id: Some(series.id),
            idx: Some(1),
            released_at: Some(now - chrono::Duration::days(365)),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        season
            .save(db)
            .await
            .unwrap();

        set_max_parental_rating(db, 13).await;

        let resp = server
            .get(&format!("/users/{user_id}/items"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[("includeItemTypes", "Season")])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(0),
            0,
            "season whose series rating exceeds max must be blocked"
        );
    }

    async fn insert_media_with_provider_ids(
        db: &sqlx::SqlitePool,
        title: &str,
        kind: db::MediaKind,
        imdb: &str,
        tmdb: Option<i64>,
        tvdb: Option<i64>,
    ) -> db::Media {
        let now = Utc::now().naive_utc();
        let ext = ExternalIds {
            imdb: Some(NonEmptyString::try_new(imdb.to_string()).unwrap()),
            tmdb,
            tvdb,
            ..Default::default()
        };
        let id = Uuid::from(&MediaIdRaw {
            kind: kind.clone(),
            external_ids: ext.clone(),
            season: None,
            episode: None,
        });
        let released = now - chrono::Duration::days(800);
        let mut m = db::Media {
            id,
            title: title.to_string(),
            kind,
            external_ids: ext,
            created_at: now,
            updated_at: now,
            released_at: Some(released),
            digital_released_at: Some(released),
            ..Default::default()
        };
        m.save(db)
            .await
            .expect("insert_media_with_provider_ids failed");
        m
    }

    fn item_ids(body: &serde_json::Value) -> Vec<String> {
        let Some(items) = body["Items"].as_array() else {
            return Vec::new();
        };
        items
            .iter()
            .filter_map(|item| {
                item["Id"]
                    .as_str()
                    .map(|id| id.to_ascii_lowercase())
            })
            .collect()
    }

    fn jellyfin_id(id: Uuid) -> String {
        id.to_string()
            .replace('-', "")
            .to_ascii_lowercase()
    }

    #[tokio::test]
    async fn any_provider_id_equals_finds_movie_by_tmdb() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let movie = insert_media_with_provider_ids(
            db,
            "Inception",
            db::MediaKind::Movie,
            "tt1375666",
            Some(27205),
            None,
        )
        .await;
        let stored = db::Media::get_by_id(db, &movie.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored
                .external_ids
                .tmdb,
            Some(27205)
        );
        let _other = insert_media_with_provider_ids(
            db,
            "The Matrix",
            db::MediaKind::Movie,
            "tt0133093",
            Some(603),
            None,
        )
        .await;

        let user_id = get_user_id(&server, &auth).await;
        let resp = server
            .get(&format!("/users/{user_id}/items"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[
                ("anyProviderIdEquals", "Tmdb.27205"),
                ("includeItemTypes", "Movie"),
                ("recursive", "true"),
                ("fields", "ProviderIds"),
            ])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(0),
            1,
            "http body: {body}"
        );
        assert_eq!(item_ids(&body), vec![jellyfin_id(movie.id)]);
        assert_eq!(
            body["Items"][0]["ProviderIds"]["Tmdb"].as_str(),
            Some("27205")
        );
    }

    #[tokio::test]
    async fn any_provider_id_equals_matches_any_listed_provider() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let movie = insert_media_with_provider_ids(
            db,
            "Inception",
            db::MediaKind::Movie,
            "tt1375666",
            Some(27205),
            None,
        )
        .await;
        let series = insert_media_with_provider_ids(
            db,
            "The Wire",
            db::MediaKind::Series,
            "tt0306414",
            Some(1438),
            Some(79126),
        )
        .await;

        let _user_id = get_user_id(&server, &auth).await;
        let resp = server
            .get("/items")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[
                ("AnyProviderIdEquals", "Tmdb.999,Imdb.tt1375666,Tvdb.79126"),
                ("Recursive", "true"),
            ])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let mut ids = item_ids(&body);
        ids.sort();
        let mut expected = vec![jellyfin_id(movie.id), jellyfin_id(series.id)];
        expected.sort();
        assert_eq!(ids, expected);
    }

    #[tokio::test]
    async fn any_provider_id_equals_unknown_id_returns_empty() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let _movie = insert_media_with_provider_ids(
            db,
            "Inception",
            db::MediaKind::Movie,
            "tt1375666",
            Some(27205),
            None,
        )
        .await;

        let user_id = get_user_id(&server, &auth).await;
        let resp = server
            .get(&format!("/users/{user_id}/items"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[
                ("AnyProviderIdEquals", "Tmdb.1"),
                ("IncludeItemTypes", "Movie"),
                ("Recursive", "true"),
            ])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["TotalRecordCount"]
                .as_i64()
                .unwrap_or(-1),
            0
        );
        assert!(
            body["Items"]
                .as_array()
                .map(|items| items.is_empty())
                .unwrap_or(false)
        );
    }

    /// A person page lists the person's other titles from TMDB, and only the
    /// ones on the returned page are held so they open: a page request no
    /// longer holds the whole filmography.
    #[tokio::test]
    async fn person_page_holds_only_the_remote_credits_it_lists() {
        let tmdb = httpmock::MockServer::start_async().await;
        tmdb.mock(|when, then| {
            when.path("/person/33/combined_credits");
            then.status(200)
                .json_body(serde_json::json!({
                    "cast": [
                        { "id": 13, "media_type": "movie", "title": "Forrest Gump", "release_date": "1994-06-23", "popularity": 50.0 },
                        { "id": 129, "media_type": "movie", "title": "Spirited Away", "release_date": "2001-07-20", "popularity": 40.0 }
                    ],
                    "crew": []
                }));
        });
        let (server, guard) =
            crate::integration_test::new_test_server_with_config(crate::Config {
                database_url: Some("sqlite::memory:".into()),
                torrent_http_port: None,
                torrent_peer_port: None,
                disable_dht: true,
                disable_startup_tasks: true,
                tmdb_base_url: tmdb.base_url(),
                ..Default::default()
            })
            .await
            .unwrap();
        let token = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(crate::integration_test::AUTH_HEADER),
            )
            .json(&serde_json::json!({ "Username": "test", "Pw": "test" }))
            .await
            .json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let ctx = &guard.0;
        let external_ids = db::ExternalIds {
            tmdb: Some(33),
            ..Default::default()
        };
        let mut person = db::Media {
            id: Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Person,
                external_ids: external_ids.clone(),
                season: None,
                episode: None,
            }),
            title: "Tom Hanks".into(),
            kind: db::MediaKind::Person,
            external_ids,
            ..Default::default()
        };
        person
            .save(&ctx.db)
            .await
            .unwrap();
        let held = |tmdb: &str| {
            ctx.store
                .get::<db::Media>(
                    crate::common::stable_media_uuid(&db::MediaKind::Movie, tmdb)
                        .to_string(),
                )
                .is_some()
        };
        let page = |start: u32| {
            server
                .get("/items")
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .add_query_param(
                    "PersonIds",
                    person
                        .id
                        .to_string(),
                )
                .add_query_param("Recursive", "true")
                .add_query_param("StartIndex", start.to_string())
                .add_query_param("Limit", "1")
        };

        let first: serde_json::Value = page(0)
            .await
            .json();
        assert_eq!(first["Items"][0]["Name"], "Spirited Away");
        assert_eq!(first["TotalRecordCount"], 2);
        assert!(held("tmdb:129"));
        assert!(!held("tmdb:13"), "not on this page");

        let second: serde_json::Value = page(1)
            .await
            .json();
        assert_eq!(second["Items"][0]["Name"], "Forrest Gump");
        assert_eq!(second["TotalRecordCount"], 2);
        assert!(held("tmdb:13"));
    }

    /// Without a total record count, a person page still pages through the
    /// remote credits: the library part used to be taken as filling every
    /// earlier page, so each page after the first listed the first stubs
    /// again.
    #[tokio::test]
    async fn person_page_pages_remote_credits_without_a_total() {
        let tmdb = httpmock::MockServer::start_async().await;
        tmdb.mock(|when, then| {
            when.path("/person/34/combined_credits");
            then.status(200)
                .json_body(serde_json::json!({
                    "cast": [
                        { "id": 13, "media_type": "movie", "title": "Forrest Gump", "release_date": "1994-06-23", "popularity": 50.0 },
                        { "id": 129, "media_type": "movie", "title": "Spirited Away", "release_date": "2001-07-20", "popularity": 40.0 },
                        { "id": 680, "media_type": "movie", "title": "Pulp Fiction", "release_date": "1994-09-10", "popularity": 30.0 }
                    ],
                    "crew": []
                }));
        });
        let (server, guard) =
            crate::integration_test::new_test_server_with_config(crate::Config {
                database_url: Some("sqlite::memory:".into()),
                torrent_http_port: None,
                torrent_peer_port: None,
                disable_dht: true,
                disable_startup_tasks: true,
                tmdb_base_url: tmdb.base_url(),
                ..Default::default()
            })
            .await
            .unwrap();
        let token = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(crate::integration_test::AUTH_HEADER),
            )
            .json(&serde_json::json!({ "Username": "test", "Pw": "test" }))
            .await
            .json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let ctx = &guard.0;
        let external_ids = db::ExternalIds {
            tmdb: Some(34),
            ..Default::default()
        };
        let mut person = db::Media {
            id: Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Person,
                external_ids: external_ids.clone(),
                season: None,
                episode: None,
            }),
            title: "Tom Hanks".into(),
            kind: db::MediaKind::Person,
            external_ids,
            ..Default::default()
        };
        person
            .save(&ctx.db)
            .await
            .unwrap();

        let mut names = Vec::new();
        for start in 0..4 {
            let page: serde_json::Value = server
                .get("/items")
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .add_query_param(
                    "PersonIds",
                    person
                        .id
                        .to_string(),
                )
                .add_query_param("Recursive", "true")
                .add_query_param("EnableTotalRecordCount", "false")
                .add_query_param("StartIndex", start.to_string())
                .add_query_param("Limit", "1")
                .await
                .json();
            names.extend(
                page["Items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|i| {
                        i["Name"]
                            .as_str()
                            .unwrap()
                            .to_string()
                    }),
            );
        }
        assert_eq!(names, ["Spirited Away", "Pulp Fiction", "Forrest Gump"]);
    }

    /// A genre goes on past the library's titles with TMDB's other titles in
    /// the genre, a page at a time, in Jellyfin web's genre page in a library
    /// and in remux-client's Discover narrowed to a genre: stored titles are
    /// left out of the remote part, the listed stubs are held so they open,
    /// an unplayed filter keeps the remote part, movies and shows take turns
    /// across the server, and an order the client chose answers from the
    /// library alone. TMDB is read once for all of it.
    #[tokio::test]
    async fn genre_listing_continues_with_tmdb_titles() {
        let tmdb = httpmock::MockServer::start_async().await;
        // The only test that reads the English movie genre list (the SDK's
        // HTTP cache is process-wide and keyed on the url).
        tmdb.mock(|when, then| {
            when.path("/genre/movie/list");
            then.status(200)
                .json_body(serde_json::json!({
                    "genres": [{ "id": 37, "name": "Western" }]
                }));
        });
        let discover = tmdb.mock(|when, then| {
            when.path("/discover/movie")
                .query_param("with_genres", "37")
                .query_param("sort_by", "popularity.desc")
                .query_param("page", "1");
            then.status(200)
                .json_body(serde_json::json!({
                    "page": 1,
                    "total_pages": 1,
                    "total_results": 3,
                    "results": [
                        { "id": 100, "title": "Stored Western", "release_date": "1990-01-01" },
                        { "id": 101, "title": "Unforgiven", "release_date": "1992-08-07" },
                        { "id": 102, "title": "Tombstone", "release_date": "1993-12-24" }
                    ]
                }));
        });
        // The same list as `genre_pages_list_released_titles_by_popularity`
        // reads (the SDK's HTTP cache is process-wide).
        tmdb.mock(|when, then| {
            when.path("/genre/tv/list");
            then.status(200)
                .json_body(serde_json::json!({
                    "genres": [
                        { "id": 37, "name": "Western" },
                        { "id": 10764, "name": "Reality" },
                        { "id": 10765, "name": "Sci-Fi & Fantasy" }
                    ]
                }));
        });
        let discover_tv = tmdb.mock(|when, then| {
            when.path("/discover/tv")
                .query_param("with_genres", "37")
                .query_param("page", "1");
            then.status(200)
                .json_body(serde_json::json!({
                    "page": 1,
                    "total_pages": 1,
                    "total_results": 1,
                    "results": [
                        { "id": 200, "name": "Deadwood", "first_air_date": "2004-03-21" }
                    ]
                }));
        });
        let (server, guard) =
            crate::integration_test::new_test_server_with_config(crate::Config {
                database_url: Some("sqlite::memory:".into()),
                torrent_http_port: None,
                torrent_peer_port: None,
                disable_dht: true,
                disable_startup_tasks: true,
                tmdb_base_url: tmdb.base_url(),
                ..Default::default()
            })
            .await
            .unwrap();
        let token = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(crate::integration_test::AUTH_HEADER),
            )
            .json(&serde_json::json!({ "Username": "test", "Pw": "test" }))
            .await
            .json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let ctx = &guard.0;
        let now = Utc::now().naive_utc();
        let mut stored = db::Media {
            id: crate::common::stable_media_uuid(&db::MediaKind::Movie, "tmdb:100"),
            title: "Stored Western".into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                tmdb: Some(100),
                ..Default::default()
            },
            created_at: now,
            updated_at: now,
            released_at: Some(now - chrono::Duration::days(365)),
            // Out at home, so the library lists it (`FilterByDigitalReleaseDate`).
            digital_released_at: Some(now - chrono::Duration::days(300)),
            ..Default::default()
        };
        stored
            .save(&ctx.db)
            .await
            .unwrap();
        add_genre(&ctx.db, stored.id, "Western").await;
        let genre_id = db::build_genre_relations_from_names(
            stored.id,
            &["Western".to_string()],
            db::MediaKind::Genre,
        )[0]
        .1
        .id;
        // The seeded Movies library.
        let movies = "a1b2c3d4-0000-4000-8000-000000000001";
        let held_as = |kind: db::MediaKind, tmdb: &str| {
            ctx.store
                .get::<db::Media>(
                    crate::common::stable_media_uuid(&kind, tmdb).to_string(),
                )
                .is_some()
        };
        let held = |tmdb: &str| held_as(db::MediaKind::Movie, tmdb);
        let user: serde_json::Value = server
            .get("/users/me")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .json();
        let user_id = user["Id"]
            .as_str()
            .unwrap()
            .to_string();
        // Jellyfin web's genre page in a library (Movies > Genres > a
        // genre's name), as it asks: by name, which leaves the order to the
        // library.
        let page = |start: u32| {
            server
                .get(&format!("/users/{user_id}/items"))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .add_query_param("StartIndex", start.to_string())
                .add_query_param("Limit", "2")
                .add_query_param(
                    "Fields",
                    "PrimaryImageAspectRatio,SortName,PrimaryImageAspectRatio",
                )
                .add_query_param("Recursive", "true")
                .add_query_param("parentId", movies)
                .add_query_param("SortBy", "IsFolder,SortName")
                .add_query_param("SortOrder", "Ascending")
                .add_query_param("GenreIds", genre_id.to_string())
                .add_query_param(
                    "IncludeItemTypes",
                    "Audiobook,Book,BoxSet,Movie,Series,Video",
                )
                .add_query_param("ImageTypeLimit", "1")
        };
        let names = |body: &serde_json::Value| -> Vec<String> {
            body["Items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| {
                    i["Name"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect()
        };

        let first: serde_json::Value = page(0)
            .await
            .json();
        assert_eq!(names(&first), vec!["Stored Western", "Unforgiven"]);
        assert_eq!(first["TotalRecordCount"], 3);
        assert!(held("tmdb:101"));
        assert!(!held("tmdb:102"), "not on this page");

        let second: serde_json::Value = page(2)
            .await
            .json();
        assert_eq!(names(&second), vec!["Tombstone"]);
        assert_eq!(second["TotalRecordCount"], 3);
        assert!(held("tmdb:102"));

        let unplayed: serde_json::Value = page(0)
            .add_query_param("Filters", "IsUnplayed")
            .await
            .json();
        assert_eq!(names(&unplayed), vec!["Stored Western", "Unforgiven"]);
        assert_eq!(unplayed["TotalRecordCount"], 3);

        let by_rating: serde_json::Value = server
            .get("/items")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .add_query_param("ParentId", movies)
            .add_query_param("Recursive", "true")
            .add_query_param("Limit", "2")
            .add_query_param("EnableTotalRecordCount", "true")
            .add_query_param("GenreIds", genre_id.to_string())
            .add_query_param("SortBy", "CommunityRating")
            .add_query_param("SortOrder", "Descending")
            .await
            .json();
        assert_eq!(names(&by_rating), vec!["Stored Western"]);
        assert_eq!(by_rating["TotalRecordCount"], 1);

        // remux-client's Discover narrowed to the genre: no library, the
        // genre by name, every kind it offers, the most popular first.
        let discover_page = |start: u32| {
            server
                .get("/items")
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .add_query_param("userId", &user_id)
                .add_query_param("Recursive", "true")
                .add_query_param("StartIndex", start.to_string())
                .add_query_param("Limit", "3")
                .add_query_param(
                    "Fields",
                    "ProviderIds,Genres,Overview,Studios,Taglines,PremiereDate,ProductionLocations",
                )
                .add_query_param(
                    "IncludeItemTypes",
                    "Movie,Series,Audio,MusicAlbum,MusicArtist,Person",
                )
                .add_query_param("Genres", "Western")
                .add_query_param("SortBy", "PopularityWeek")
                .add_query_param("SortOrder", "Descending")
        };
        let first: serde_json::Value = discover_page(0)
            .await
            .json();
        assert_eq!(
            names(&first),
            vec!["Stored Western", "Unforgiven", "Deadwood"]
        );
        assert_eq!(first["TotalRecordCount"], 4);
        assert!(held_as(db::MediaKind::Series, "tmdb:200"));
        let second: serde_json::Value = discover_page(3)
            .await
            .json();
        assert_eq!(names(&second), vec!["Tombstone"]);
        assert_eq!(second["TotalRecordCount"], 4);

        discover.assert_hits(1);
        discover_tv.assert_hits(1);
    }

    /// A client's decade grid (a run of years, no genre, newest added first)
    /// goes on after the library's titles from that decade with TMDB's.
    #[tokio::test]
    async fn decade_listing_continues_with_tmdb_titles() {
        let tmdb = httpmock::MockServer::start_async().await;
        let discover = tmdb.mock(|when, then| {
            when.path("/discover/movie")
                .query_param("primary_release_date.gte", "1920-01-01")
                .query_param("primary_release_date.lte", "1929-12-31")
                .query_param("sort_by", "popularity.desc")
                .query_param("page", "1");
            then.status(200)
                .json_body(serde_json::json!({
                    "page": 1,
                    "total_pages": 1,
                    "total_results": 3,
                    "results": [
                        { "id": 653, "title": "Nosferatu", "release_date": "1922-03-04" },
                        { "id": 19, "title": "Metropolis", "release_date": "1927-01-10" },
                        { "id": 631, "title": "Sunrise", "release_date": "1927-09-23" }
                    ]
                }));
        });
        let (server, guard) =
            crate::integration_test::new_test_server_with_config(crate::Config {
                database_url: Some("sqlite::memory:".into()),
                torrent_http_port: None,
                torrent_peer_port: None,
                disable_dht: true,
                disable_startup_tasks: true,
                tmdb_base_url: tmdb.base_url(),
                ..Default::default()
            })
            .await
            .unwrap();
        let token = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(crate::integration_test::AUTH_HEADER),
            )
            .json(&serde_json::json!({ "Username": "test", "Pw": "test" }))
            .await
            .json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let ctx = &guard.0;
        let now = Utc::now().naive_utc();
        let released = chrono::NaiveDate::from_ymd_opt(1922, 3, 4)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let mut stored = db::Media {
            id: crate::common::stable_media_uuid(&db::MediaKind::Movie, "tmdb:653"),
            title: "Nosferatu".into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                tmdb: Some(653),
                ..Default::default()
            },
            created_at: now,
            updated_at: now,
            released_at: Some(released),
            digital_released_at: Some(released),
            ..Default::default()
        };
        stored
            .save(&ctx.db)
            .await
            .unwrap();
        let movies = "a1b2c3d4-0000-4000-8000-000000000001";
        let user: serde_json::Value = server
            .get("/users/me")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .json();
        let user_id = user["Id"]
            .as_str()
            .unwrap()
            .to_string();
        let decade: String = (1920..=1929)
            .map(|y: i32| y.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let page = |sort: Option<(&'static str, &'static str)>| {
            let req = server
                .get(&format!("/users/{user_id}/items"))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .add_query_param("ParentId", movies)
                .add_query_param("Recursive", "true")
                .add_query_param("StartIndex", "0")
                .add_query_param("Limit", "42")
                .add_query_param("EnableTotalRecordCount", "true")
                .add_query_param("IncludeItemTypes", "Movie")
                .add_query_param("Years", decade.clone());
            match sort {
                Some((by, order)) => req
                    .add_query_param("SortBy", by)
                    .add_query_param("SortOrder", order),
                None => req,
            }
        };
        let names = |res: &serde_json::Value| -> Vec<String> {
            res["Items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| {
                    i["Name"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect()
        };
        let res: serde_json::Value = page(Some(("DateCreated", "Descending")))
            .await
            .json();
        assert_eq!(names(&res), ["Nosferatu", "Metropolis", "Sunrise"], "{res}");
        assert_eq!(res["TotalRecordCount"], 3);
        discover.assert_hits(1);
        // A client's "Default" order sends none, which leaves it to the library.
        let res: serde_json::Value = page(None)
            .await
            .json();
        assert_eq!(names(&res), ["Nosferatu", "Metropolis", "Sunrise"], "{res}");
        // A rating order stays the library's: remote titles would break it.
        let res: serde_json::Value = page(Some(("CommunityRating", "Descending")))
            .await
            .json();
        assert_eq!(res["TotalRecordCount"], 1, "{res}");
    }

    /// Dropping POST /items/{id} part-way (the client disconnects or times
    /// out, so the handler future is dropped) must leave the old People or
    /// the new ones, never none. The delete and the insert used to be
    /// separate writes with other awaits in between.
    #[tokio::test]
    async fn update_item_people_survive_a_dropped_request() {
        use std::future::IntoFuture;

        // A real file-backed DB (WAL, pooled), like production: sqlx discards
        // a connection whose query future was dropped, and an in-memory DB
        // would vanish with it.
        let dir = tempfile::tempdir().unwrap();
        let (server, guard) =
            crate::integration_test::new_test_server_with_config(crate::Config {
                database_url: Some(format!(
                    "sqlite://{}?mode=rwc",
                    dir.path()
                        .join("remux.db")
                        .display()
                )),
                torrent_http_port: None,
                torrent_peer_port: None,
                disable_dht: true,
                ..Default::default()
            })
            .await
            .unwrap();
        let token = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(crate::integration_test::AUTH_HEADER),
            )
            .json(&serde_json::json!({ "Username": "test", "Pw": "test" }))
            .await
            .json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let series = insert_media(
            db,
            "Dropped Update Series",
            db::MediaKind::Series,
            "tt1000901",
        )
        .await;

        let now = Utc::now().naive_utc();
        let mut people = Vec::new();
        for i in 0..4 {
            let mut p = db::Media {
                id: Uuid::new_v4(),
                title: format!("Person {i}"),
                kind: db::MediaKind::Person,
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            p.save(db)
                .await
                .unwrap();
            people.push(p);
        }

        async fn person_count(db: &sqlx::SqlitePool, id: Uuid) -> i64 {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM media_relations r JOIN media m ON m.id = r.right_media_id \
                 WHERE r.left_media_id = ? AND m.kind = 'person'",
            )
            .bind(id)
            .fetch_one(db)
            .await
            .unwrap()
        }

        // Old list: the first three people. New list: all four.
        let body = serde_json::json!({
            "People": people
                .iter()
                .map(|p| serde_json::json!({
                    "Id": p.id, "Name": p.title, "Type": "Actor", "Role": "Self"
                }))
                .collect::<Vec<_>>(),
        });

        for polls in 1..=400 {
            db::MediaRelation::delete_by_right_kinds(
                db,
                series.id,
                &[db::MediaKind::Person],
            )
            .await
            .unwrap();
            let old: Vec<db::MediaRelation> = people[..3]
                .iter()
                .enumerate()
                .map(|(i, p)| db::MediaRelation {
                    left_media_id: series.id,
                    right_media_id: p.id,
                    weight: Some(i as i64),
                    role: Some(db::RelationRole::Actor),
                    character: Some("Self".into()),
                    ..Default::default()
                })
                .collect();
            db::MediaRelation::upsert(db, &old)
                .await
                .unwrap();
            assert_eq!(person_count(db, series.id).await, 3);

            let req = server
                .post(&format!("/items/{}", series.id))
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .json(&body);
            let mut fut = Box::pin(req.into_future());
            let mut finished = false;
            for _ in 0..polls {
                if futures::poll!(fut.as_mut()).is_ready() {
                    finished = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
            drop(fut);
            // let anything the dropped request already handed to SQLite land
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;

            let n = person_count(db, series.id).await;
            assert!(
                n == 3 || n == 4,
                "dropping POST /items/{{id}} after {polls} polls left {n} People \
                 (expected the old 3 or the new 4)"
            );
            if finished {
                assert_eq!(n, 4);
                return;
            }
        }
        panic!("POST /items/{{id}} never completed within 400 polls");
    }

    /// A People list whose insert fails (here an `Id` with no media row, so the
    /// relation's foreign key rejects it) must not leave the item with no
    /// People while the request reports success.
    #[tokio::test]
    async fn update_item_people_insert_failure_keeps_old_people() {
        use futures::FutureExt;
        use std::future::IntoFuture;

        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = auth_header_with_token(&token);
        let series = insert_media(
            db,
            "Failed Update Series",
            db::MediaKind::Series,
            "tt1000902",
        )
        .await;
        let now = Utc::now().naive_utc();
        let mut person = db::Media {
            id: Uuid::new_v4(),
            title: "Old Person".to_string(),
            kind: db::MediaKind::Person,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        person
            .save(db)
            .await
            .unwrap();
        db::MediaRelation::upsert(
            db,
            &[db::MediaRelation {
                left_media_id: series.id,
                right_media_id: person.id,
                weight: Some(0),
                role: Some(db::RelationRole::Actor),
                ..Default::default()
            }],
        )
        .await
        .unwrap();

        // Checked after the People assertion, so both halves of the bug show.
        let resp = std::panic::AssertUnwindSafe(
            server
                .post(&format!("/items/{}", series.id))
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .json(&serde_json::json!({
                    "People": [{ "Id": Uuid::new_v4(), "Name": "Unknown", "Type": "Actor" }],
                }))
                .expect_failure()
                .into_future(),
        )
        .catch_unwind()
        .await;

        let people: Vec<Uuid> = sqlx::query_scalar(
            "SELECT right_media_id FROM media_relations WHERE left_media_id = ?",
        )
        .bind(series.id)
        .fetch_all(db)
        .await
        .unwrap();
        assert_eq!(people, vec![person.id], "the old People must survive");
        assert!(resp.is_ok(), "a failed People write must not return 2xx");
    }

    /// A People Id that belongs to a movie or a genre is not a person: the
    /// request must fail with 400 and keep the old People.
    #[tokio::test]
    async fn update_item_people_rejects_non_person_ids() {
        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = auth_header_with_token(&token);
        let series =
            insert_media(db, "Non Person Series", db::MediaKind::Series, "tt1000903")
                .await;
        let movie =
            insert_media(db, "Some Movie", db::MediaKind::Movie, "tt1000904").await;
        let genre = insert_media(db, "Drama", db::MediaKind::Genre, "tt1000905").await;
        let now = Utc::now().naive_utc();
        let mut person = db::Media {
            id: Uuid::new_v4(),
            title: "Old Person".to_string(),
            kind: db::MediaKind::Person,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        person
            .save(db)
            .await
            .unwrap();
        db::MediaRelation::upsert(
            db,
            &[db::MediaRelation {
                left_media_id: series.id,
                right_media_id: person.id,
                weight: Some(0),
                role: Some(db::RelationRole::Actor),
                ..Default::default()
            }],
        )
        .await
        .unwrap();

        for bad in [movie.id, genre.id] {
            let resp = server
                .post(&format!("/items/{}", series.id))
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .json(&serde_json::json!({
                    "People": [
                        { "Id": person.id, "Name": "Old Person", "Type": "Actor" },
                        { "Id": bad, "Name": "Not A Person", "Type": "Actor" },
                    ],
                }))
                .expect_failure()
                .await;
            assert_eq!(resp.status_code(), http::StatusCode::BAD_REQUEST);

            let people: Vec<Uuid> = sqlx::query_scalar(
                "SELECT right_media_id FROM media_relations WHERE left_media_id = ?",
            )
            .bind(series.id)
            .fetch_all(db)
            .await
            .unwrap();
            assert_eq!(people, vec![person.id], "the old People must survive");
        }
    }

    /// The editor clears an overview by sending it empty; leaving it out keeps it.
    #[tokio::test]
    async fn update_item_clears_an_overview_sent_empty() {
        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = auth_header_with_token(&token);
        let movie =
            insert_media(db, "Overview Movie", db::MediaKind::Movie, "tt1000906").await;
        let update = |body: serde_json::Value| {
            server
                .post(&format!("/items/{}", movie.id))
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .json(&body)
        };
        let description = || async {
            db::Media::get_by_id(db, &movie.id)
                .await
                .unwrap()
                .unwrap()
                .description
                .map(String::from)
        };

        update(serde_json::json!({ "Overview": "Plot." }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);
        assert_eq!(
            description()
                .await
                .as_deref(),
            Some("Plot.")
        );
        update(serde_json::json!({ "Name": "Overview Movie" }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);
        assert_eq!(
            description()
                .await
                .as_deref(),
            Some("Plot.")
        );
        update(serde_json::json!({ "Overview": "" }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);
        assert_eq!(description().await, None);
    }

    /// `?RemuxMetadataLanguage=` saves Name and Overview for that language's
    /// readers and leaves the server-language row alone.
    #[tokio::test]
    async fn update_item_saves_name_in_the_requested_language() {
        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = auth_header_with_token(&token);
        let movie =
            insert_media(db, "Server Title", db::MediaKind::Movie, "tt1000907").await;
        let update = |query: &str| {
            server
                .post(&format!("/items/{}{query}", movie.id))
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .json(&serde_json::json!({ "Name": "Titulo", "Overview": "Trama." }))
        };

        update("?RemuxMetadataLanguage=es")
            .await
            .assert_status(http::StatusCode::NO_CONTENT);
        let stored = db::Media::get_by_id(db, &movie.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.title, "Server Title");
        assert_eq!(stored.description, None);
        let es = db::MediaTranslation::get_for_media_ids(
            db,
            &[movie.id],
            &"es"
                .parse()
                .unwrap(),
        )
        .await
        .unwrap()
        .remove(&movie.id)
        .unwrap();
        assert_eq!(
            es.title
                .as_deref(),
            Some("Titulo")
        );
        assert_eq!(
            es.description
                .as_deref(),
            Some("Trama.")
        );
        assert_eq!(es.source, db::TranslationSource::Manual);

        update("?RemuxMetadataLanguage=english")
            .expect_failure()
            .await
            .assert_status(http::StatusCode::BAD_REQUEST);
    }

    /// Similar reads `Fields` as a comma-separated list, as Jellyfin does, so a
    /// client asking for its usual card fields gets each title's genres.
    #[tokio::test]
    async fn similar_reads_a_comma_separated_fields_list() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let seed =
            insert_media(db, "Seed Movie", db::MediaKind::Movie, "tt9000011").await;
        let other =
            insert_media(db, "Other Movie", db::MediaKind::Movie, "tt9000012").await;
        add_genre(db, seed.id, "Drama").await;
        add_genre(db, other.id, "Drama").await;
        for fields in [
            "Genres",
            "Genres,Overview",
            "PrimaryImageAspectRatio,Overview,Genres",
        ] {
            let body: serde_json::Value = server
                .get(&format!(
                    "/items/{}/similar?Fields={fields}&Limit=20",
                    seed.id
                ))
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .await
                .json();
            let items = body["Items"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let item = items
                .iter()
                .find(|i| i["Name"] == "Other Movie")
                .unwrap_or_else(|| {
                    panic!("Other Movie missing for Fields={fields}: {body}")
                });
            assert_eq!(
                item["Genres"],
                serde_json::json!(["Drama"]),
                "Fields={fields}"
            );
        }
    }

    async fn set_policy_filter(db: &sqlx::SqlitePool, filter: CollectionFilter) {
        let mut user = db::User::get_by_username(db, "test")
            .await
            .unwrap()
            .unwrap();
        let mut policy = user
            .policy
            .map(|p| p.0)
            .unwrap_or_default();
        policy.filter_rules = Some(filter);
        user.policy = Some(sqlx::types::Json(policy));
        user.save(db)
            .await
            .unwrap();
    }

    /// What the policy hides from listings must not open, play or show up as
    /// similar by id either (containers still open), and loosening the policy
    /// brings it back.
    #[tokio::test]
    async fn policy_hidden_item_cannot_be_opened_or_played() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user_id = get_user_id(&server, &auth).await;
        let mut movie =
            insert_media(db, "Restricted Movie", db::MediaKind::Movie, "tt9000001")
                .await;
        movie.certification_age = Some(16);
        movie
            .save(db)
            .await
            .unwrap();
        let mut allowed =
            insert_media(db, "Allowed Movie", db::MediaKind::Movie, "tt9000002").await;
        allowed.certification_age = Some(0);
        allowed
            .save(db)
            .await
            .unwrap();
        add_genre(db, movie.id, "Drama").await;
        add_genre(db, allowed.id, "Drama").await;
        let collection = insert_smart_collection_with_filter(
            db,
            "Movies",
            db::CollectionMediaKind::Movie,
            None,
        )
        .await;
        let get = |path: String| {
            server
                .get(&path)
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
        };
        let similar_ids = |body: serde_json::Value| -> Vec<String> {
            body["Items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|i| i["Id"].as_str())
                .map(str::to_string)
                .collect()
        };
        let movie_id = movie
            .id
            .simple()
            .to_string();

        set_policy_filter(db, parental_rating_filter(0)).await;
        let body = get(format!("/items/{}/similar", allowed.id))
            .await
            .json();
        assert!(!similar_ids(body).contains(&movie_id));
        for path in [
            format!("/items/{}", movie.id),
            format!("/users/{user_id}/items/{}", movie.id),
            format!("/items/{}/playbackinfo", movie.id),
        ] {
            get(path)
                .expect_failure()
                .await
                .assert_status(http::StatusCode::NOT_FOUND);
        }
        get(format!("/items/{}", collection.id))
            .await
            .assert_status_ok();

        set_policy_filter(db, parental_rating_filter(16)).await;
        get(format!("/items/{}", movie.id))
            .await
            .assert_status_ok();
        let body = get(format!("/items/{}/similar", allowed.id))
            .await
            .json();
        assert!(similar_ids(body).contains(&movie_id));

        // Jellyfin's own parental control setting is enforced the same way.
        set_max_parental_rating(db, 12).await;
        get(format!("/items/{}", movie.id))
            .expect_failure()
            .await
            .assert_status(http::StatusCode::NOT_FOUND);
    }

    /// Not just age: blocked tags, allowed tags and any other policy filter
    /// rule (here genre) hide an item by id exactly like they hide it from
    /// listings.
    #[tokio::test]
    async fn policy_tags_and_filter_rules_hide_items_by_id() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let tagged =
            insert_media(db, "Tagged Movie", db::MediaKind::Movie, "tt9000003").await;
        let drama =
            insert_media(db, "Drama Movie", db::MediaKind::Movie, "tt9000004").await;
        let other =
            insert_media(db, "Other Movie", db::MediaKind::Movie, "tt9000005").await;
        super::set_tags(db, tagged.id, &["blocked-tag".to_string()])
            .await
            .unwrap();
        super::set_tags(db, other.id, &["allowed-tag".to_string()])
            .await
            .unwrap();
        add_genre(db, drama.id, "Drama").await;

        let set_policy = |change: fn(&mut crate::api::UserPolicy)| async move {
            let mut user = db::User::get_by_username(db, "test")
                .await
                .unwrap()
                .unwrap();
            let mut policy = crate::api::UserPolicy::default();
            change(&mut policy);
            user.policy = Some(sqlx::types::Json(policy));
            user.save(db)
                .await
                .unwrap();
        };
        // Whether tagged / drama / other open by id.
        let (server, auth) = (&server, &auth);
        let assert_visible = |expected: [bool; 3]| async move {
            for (id, visible) in [tagged.id, drama.id, other.id]
                .into_iter()
                .zip(expected)
            {
                let request = server
                    .get(&format!("/items/{id}"))
                    .add_header(
                        http::header::AUTHORIZATION,
                        HeaderValue::from_str(auth).unwrap(),
                    );
                if visible {
                    request
                        .await
                        .assert_status_ok();
                } else {
                    request
                        .expect_failure()
                        .await
                        .assert_status(http::StatusCode::NOT_FOUND);
                }
            }
        };

        set_policy(|p| p.blocked_tags = vec!["blocked-tag".to_string()]).await;
        assert_visible([false, true, true]).await;

        set_policy(|p| p.allowed_tags = vec!["allowed-tag".to_string()]).await;
        assert_visible([false, false, true]).await;

        set_policy(|p| {
            p.filter_rules = Some(CollectionFilter {
                groups: vec![FilterGroup {
                    rules: vec![FilterRule::Genre {
                        op: SetOp::IsNot,
                        values: vec!["Drama".to_string()],
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            })
        })
        .await;
        assert_visible([true, false, true]).await;
    }

    /// GHSA-xxxr: another user's private playlist can't be listed through
    /// `/Items?ParentId=`, as `/Playlists/{id}/Items` already refuses.
    #[tokio::test]
    async fn a_private_playlist_is_not_listed_for_another_user() {
        let (server, _guard, token) = authenticated_server().await;
        let header = |token: &str| {
            HeaderValue::from_str(&auth_header_with_token(token)).unwrap()
        };
        let mut tokens = vec![];
        for name in ["alice", "bob"] {
            server
                .post("/users/new")
                .add_header(http::header::AUTHORIZATION, header(&token))
                .json(&serde_json::json!({ "Name": name, "Password": "pw" }))
                .await;
            let login = server
                .post("/users/authenticatebyname")
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_static(crate::integration_test::AUTH_HEADER),
                )
                .json(&serde_json::json!({ "Username": name, "Pw": "pw" }))
                .await;
            tokens.push(
                login.json::<serde_json::Value>()["AccessToken"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
        let (alice, bob) = (&tokens[0], &tokens[1]);
        let playlist = server
            .post("/playlists")
            .add_header(http::header::AUTHORIZATION, header(bob))
            .json(&serde_json::json!({ "Name": "Bob private", "IsPublic": false }))
            .await
            .json::<serde_json::Value>()["Id"]
            .as_str()
            .unwrap()
            .to_string();
        let list = |token: &str| {
            server
                .get(&format!("/items?ParentId={playlist}"))
                .add_header(http::header::AUTHORIZATION, header(token))
        };

        list(alice)
            .expect_failure()
            .await
            .assert_status(http::StatusCode::FORBIDDEN);
        list(bob)
            .await
            .assert_status_ok();
        list(&token)
            .await
            .assert_status_ok();
    }

    /// Like Jellyfin, a single item's response carries its real sources even
    /// when `Fields` leaves `MediaSources` out (JellyRock sends
    /// `Chapters,Trickplay,Genres,Studios,People`). Only Remux's own
    /// `RemuxSkipSources` returns the listing stubs.
    #[tokio::test]
    async fn single_item_ignores_fields_for_media_sources() {
        use crate::api;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let ctx = &guard.0;
        let now = Utc::now().naive_utc();

        let movie =
            insert_media(&ctx.db, "Test Movie", db::MediaKind::Movie, "tt7777777")
                .await;
        sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
            .bind(now)
            .bind(movie.id)
            .execute(&ctx.db)
            .await
            .unwrap();
        let mut stream = db::Media {
            title: "TestMovie.2026.1080p.WEB-DL.H264.mkv".to_string(),
            kind: db::MediaKind::Stream,
            parent_id: Some(movie.id),
            idx: Some(0),
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(
                    "TestMovie.2026.1080p.WEB-DL.H264.mkv".into(),
                ),
                filename: Some("TestMovie.2026.1080p.WEB-DL.H264.mkv".to_string()),
                ..Default::default()
            }),
            probe_data: Some(api::MediaSourceInfo {
                container: Some(VideoContainer::Mkv),
                bitrate: Some(8_000_000),
                run_time_ticks: Some(100_000_000),
                media_streams: vec![api::MediaStream {
                    codec: Some("h264".to_string()),
                    type_: api::MediaStreamType::Video,
                    index: 0,
                    width: Some(1920),
                    height: Some(1080),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        stream
            .save(&ctx.db)
            .await
            .unwrap();

        let has_real_source = |item: &serde_json::Value| {
            item["MediaSources"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| {
                    s["MediaStreams"]
                        .as_array()
                        .is_some_and(|streams| !streams.is_empty())
                })
        };
        for path in [
            format!("/items/{}", movie.id),
            format!("/users/{}/items/{}", Uuid::nil(), movie.id),
        ] {
            let get = |params: &[(&str, &str)]| {
                server
                    .get(&path)
                    .add_header(
                        http::header::AUTHORIZATION,
                        HeaderValue::from_str(&auth).unwrap(),
                    )
                    .add_query_params(params)
            };
            let detail: serde_json::Value =
                get(&[("Fields", "Chapters,Trickplay,Genres,Studios,People")])
                    .await
                    .json();
            assert!(has_real_source(&detail), "{path}: {detail}");

            let fast: serde_json::Value = get(&[("RemuxSkipSources", "true")])
                .await
                .json();
            assert!(!has_real_source(&fast), "{path}: {fast}");
        }
    }

    /// `DELETE /Items?ids=` removes every listed item and tells connected
    /// clients to refetch once, not once per item.
    #[tokio::test]
    async fn batch_delete_removes_items_and_sends_one_library_changed() {
        let (server, guard, token) = authenticated_server().await;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let db = &guard
            .0
            .db;
        let now = Utc::now().naive_utc();
        let mut ids = Vec::new();
        for (title, kind) in [
            ("Person A", db::MediaKind::Person),
            ("Person B", db::MediaKind::Person),
            ("Studio C", db::MediaKind::Studio),
        ] {
            let mut m = db::Media {
                id: Uuid::new_v4(),
                title: title.to_string(),
                kind,
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            m.save(db)
                .await
                .unwrap();
            ids.push(m.id);
        }
        let kept = insert_media(db, "Heat", db::MediaKind::Movie, "tt0113277").await;

        let mut clients = guard
            .0
            .ws_tx
            .subscribe();
        let list = ids
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        server
            .delete("/items")
            .add_query_param("ids", &list)
            .add_header(http::header::AUTHORIZATION, auth)
            .await
            .assert_status(http::StatusCode::NO_CONTENT);

        for id in &ids {
            assert!(
                db::Media::get_by_id(db, id)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        assert!(
            db::Media::get_by_id(db, &kept.id)
                .await
                .unwrap()
                .is_some()
        );

        // The websocket subscriber forwards events on a spawned task.
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_millis(500);
        let mut library_changed = 0;
        while let Ok(Ok(event)) =
            tokio::time::timeout_at(deadline, clients.recv()).await
        {
            if matches!(event, crate::ws::WsEvent::LibraryChanged) {
                library_changed += 1;
            }
        }
        assert_eq!(library_changed, 1);
    }

    #[tokio::test]
    async fn a_sort_jellyfin_web_users_pick_beats_the_collections_order() {
        let (server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let web = |token: &str| {
            let mut header = String::from(
                "MediaBrowser Client=\"Jellyfin Web\", Device=\"Firefox\", DeviceId=\"web-device\", Version=\"10.11.0\"",
            );
            if !token.is_empty() {
                header.push_str(&format!(", Token=\"{token}\""));
            }
            HeaderValue::from_str(&header).unwrap()
        };
        let body: serde_json::Value = server
            .post("/users/authenticatebyname")
            .add_header(http::header::AUTHORIZATION, web(""))
            .json(&serde_json::json!({ "Username": "test", "Pw": "test" }))
            .await
            .json();
        let token = body["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();

        // The collection lists the newest release first: Zulu, then Alpha.
        // By name, date added or release date ascending, Alpha comes first.
        let day = chrono::Duration::days(1);
        let now = Utc::now().naive_utc();
        let mut ids = Vec::new();
        for (title, imdb, added, released) in [
            ("Alpha", "tt9200001", now - day * 2, "2001-01-01"),
            ("Zulu", "tt9200002", now - day, "2010-01-01"),
        ] {
            let mut movie = insert_media(db, title, db::MediaKind::Movie, imdb).await;
            movie.created_at = added;
            movie.released_at = Some(
                chrono::NaiveDate::parse_from_str(released, "%Y-%m-%d")
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap(),
            );
            movie
                .save(db)
                .await
                .unwrap();
            ids.push(movie.id);
        }
        let mut collection = db::Media {
            title: "Sorted Set".to_string(),
            kind: db::MediaKind::Collection,
            collection_media_kind: Some(db::CollectionMediaKind::Movie),
            collection_default_sort: Some(vec![
                remux_sdks::remux::ItemSortBy::PremiereDate,
            ]),
            collection_default_sort_order: Some(vec![
                remux_sdks::remux::SortOrder::Descending,
            ]),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        collection
            .save(db)
            .await
            .unwrap();
        db::MediaRelation::add_collection_items(db, &collection.id, &ids)
            .await
            .unwrap();

        let names = |sort: &'static str| {
            let mut request = server
                .get("/items")
                .add_header(http::header::AUTHORIZATION, web(&token))
                .add_query_param(
                    "ParentId",
                    collection
                        .id
                        .to_string(),
                );
            if !sort.is_empty() {
                request = request
                    .add_query_param("SortBy", sort)
                    .add_query_param("SortOrder", "Ascending");
            }
            async move {
                let body: serde_json::Value = request
                    .await
                    .json();
                body["Items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| {
                        item["Name"]
                            .as_str()
                            .unwrap()
                            .to_string()
                    })
                    .collect::<Vec<_>>()
            }
        };

        // web's built-in sorts keep the collection's order.
        assert_eq!(names("").await, ["Zulu", "Alpha"]);
        assert_eq!(names("SortName").await, ["Zulu", "Alpha"]);
        assert_eq!(names("IsFolder,SortName").await, ["Zulu", "Alpha"]);
        // A sort the user picked wins.
        assert_eq!(names("DateCreated,SortName").await, ["Alpha", "Zulu"]);
        assert_eq!(names("PremiereDate,SortName").await, ["Alpha", "Zulu"]);
    }
}

#[cfg(test)]
mod remote_search_date_tests {
    use crate::{
        AppContext,
        addons::{AddonCapabilities, AddonPresetRef, AddonRuntime, SearchAddon},
        db,
        integration_test::{auth_header_with_token, authenticated_server, seed_movie},
    };
    use async_trait::async_trait;
    use http::HeaderValue;
    use std::sync::Arc;

    /// Answers every movie search with `hits`.
    struct FixedSearch {
        hits: Vec<db::Media>,
    }

    #[async_trait]
    impl SearchAddon for FixedSearch {
        async fn search_supports(&self, kind: &db::MediaKind) -> bool {
            *kind == db::MediaKind::Movie
        }
        async fn search(
            &self,
            _kind: &db::MediaKind,
            _query: &str,
            _limit: usize,
            _ctx: &AppContext,
        ) -> anyhow::Result<Option<Vec<db::Media>>> {
            Ok(Some(
                self.hits
                    .clone(),
            ))
        }
    }

    fn search_runtime(hits: Vec<db::Media>) -> AddonRuntime {
        let now = chrono::Utc::now().naive_utc();
        AddonRuntime {
            row: crate::addons::Addon {
                id: crate::common::get_uuid(),
                name: "search".into(),
                preset: AddonPresetRef {
                    kind: "scripted".into(),
                    config: serde_json::Value::Null.into(),
                },
                resources: vec![crate::sdks::stremio::ResourceType::Search],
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
                service_filter: vec![],
            },
            caps: AddonCapabilities {
                search: Some(Arc::new(FixedSearch { hits })),
                ..Default::default()
            },
        }
    }

    /// A remote result that isn't stored was never added, so it has no date
    /// added. It used to carry the time of the request, new on every search,
    /// which sorted it ahead of every stored title by date added. A stored
    /// result keeps its own date.
    #[tokio::test]
    async fn remote_search_stubs_have_no_date_added() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let stored = seed_movie(ctx).await;
        sqlx::query("UPDATE media SET created_at = '2020-01-02 03:04:05' WHERE id = ?")
            .bind(stored.id)
            .execute(&ctx.db)
            .await
            .unwrap();
        let remote_copy = db::Media {
            id: uuid::Uuid::new_v4(),
            title: stored
                .title
                .clone(),
            kind: db::MediaKind::Movie,
            external_ids: stored
                .external_ids
                .clone(),
            ..Default::default()
        };
        let stub = db::Media {
            id: uuid::Uuid::new_v4(),
            title: "Heat Wave".into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt0000002".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        ctx.addons
            .replace_runtimes_for_test(vec![search_runtime(vec![remote_copy, stub])]);

        let resp: serde_json::Value = server
            .get("/items")
            .add_header(http::header::AUTHORIZATION, auth)
            .add_query_param("searchTerm", "heat")
            .add_query_param("IncludeItemTypes", "Movie")
            .add_query_param("Recursive", "true")
            .add_query_param("Fields", "DateCreated")
            .await
            .json();
        let items = resp["Items"]
            .as_array()
            .unwrap();
        let date_of = |name: &str| {
            items
                .iter()
                .find(|i| i["Name"] == name)
                .unwrap_or_else(|| panic!("{name} not listed: {resp}"))["DateCreated"]
                .clone()
        };
        assert_eq!(date_of("Heat"), "2020-01-02T03:04:05.000Z");
        assert!(
            date_of("Heat Wave").is_null(),
            "a stub has no date added, got {}",
            date_of("Heat Wave")
        );
    }

    #[tokio::test]
    async fn refresh_item_replace_all_images_rotates_remote_image_tags() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let movie = seed_movie(ctx).await;
        db::MediaImage::sync_from_media(
            &ctx.db,
            movie.id,
            &db::MediaImages {
                primary: vec![db::MediaImage {
                    id: uuid::Uuid::new_v4(),
                    media_id: uuid::Uuid::nil(),
                    image_type: db::ImageKind::Primary.to_string(),
                    image_index: 0,
                    path: "https://tmdb.org/poster.jpg".into(),
                    width: None,
                    height: None,
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let id_before = db::MediaImage::get_for_media(&ctx.db, &movie.id)
            .await
            .unwrap()
            .get(db::ImageKind::Primary)
            .unwrap()
            .id;

        server
            .post(&format!("/items/{}/refresh", movie.id))
            .add_header(http::header::AUTHORIZATION, auth)
            .add_query_param("ReplaceAllImages", "true")
            .await
            .assert_status(http::StatusCode::NO_CONTENT);

        let after = db::MediaImage::get_for_media(&ctx.db, &movie.id)
            .await
            .unwrap();
        let img_after = after
            .get(db::ImageKind::Primary)
            .unwrap();
        assert_eq!(img_after.path, "https://tmdb.org/poster.jpg");
        assert_ne!(img_after.id, id_before);
    }
}
