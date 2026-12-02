use crate::ids::ItemId;
use axum::{
    extract::{FromRequestParts, Path},
    http::request::Parts,
};
use axum_anyhow::ApiError;
use http::StatusCode;
use remux_sdks::{BearerAuth, RestClient, deezer as dz};
use std::time::Duration;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::{
    AppContext, AppState, db,
    ids::{StreamGroupId, UserId},
    keyed_lock::KeyedLock,
    sdks,
    sdks::CachedEndpoint,
};

/// A mapping that exists never changes, unlike the metadata the addon caches.
const ID_CACHE_TTL: Duration = Duration::from_secs(86400);

/// Not indexed yet is only true until TMDB indexes it, so a new release must
/// not inherit `ID_CACHE_TTL`. Still long enough that one scan asks once.
const ID_MISS_CACHE_TTL: Duration = Duration::from_secs(360);

/// Both arms: a tvdb id TMDB holds as a movie is a real answer even though the
/// series caller gets `None` from it. Only an empty response is a miss.
fn find_matched_nothing(found: &sdks::tmdb::FindByIdResponse) -> bool {
    found
        .movie_results
        .is_empty()
        && found
            .tv_results
            .is_empty()
        && found
            .tv_episode_results
            .is_empty()
}

/// The ids the call was for are not there: no such episode, or one TMDB knows
/// by neither. Both are "not indexed yet", so neither may inherit
/// [`ID_CACHE_TTL`]. Either answer is still used; only how long it is held
/// changes.
fn episode_ids_missing(found: &Option<sdks::tmdb::Episode>) -> bool {
    found
        .as_ref()
        .is_none_or(|ep| {
            ep.external_ids
                .as_ref()
                .is_none_or(|e| {
                    e.imdb_id
                        .as_deref()
                        .is_none_or(str::is_empty)
                        && e.tvdb_id
                            .is_none()
                })
        })
}

/// The detail calls an id lookup makes, asking for `external_ids` alone.
///
/// The addon fetches the same two paths for metadata on a six minute TTL. The
/// response cache is keyed on the url, so asking for the addon's wider default
/// would land on its entry and stamp `ID_CACHE_TTL` over it, leaving metadata
/// stale for a day.
fn series_ids_endpoint(tmdb_id: i64) -> sdks::tmdb::SeriesEndpoint {
    sdks::tmdb::SeriesEndpoint {
        id: tmdb_id,
        language: None,
        include_image_language: None,
        include_video_language: None,
        append_to_response: vec!["external_ids".to_string()],
    }
}

fn movie_ids_endpoint(tmdb_id: i64) -> sdks::tmdb::MovieEndpoint {
    sdks::tmdb::MovieEndpoint {
        id: tmdb_id,
        language: None,
        include_image_language: None,
        include_video_language: None,
        append_to_response: vec!["external_ids".to_string()],
    }
}

pub struct MediaResolveService;

impl MediaResolveService {
    /// `None` only when `tmdb_base_url` will not parse; a missing key falls back
    /// to the bundled one. Reads the settings row, so callers pass it down.
    async fn tmdb(ctx: &AppContext) -> Option<RestClient<BearerAuth>> {
        crate::common::tmdb_client(
            &ctx.db,
            &ctx.config
                .tmdb_base_url,
        )
        .await
    }

    async fn resolve_media_imdb(media: &mut db::Media, ctx: &AppContext) -> bool {
        if media
            .external_ids
            .imdb
            .is_some()
        {
            return true;
        }
        let is_tv = matches!(media.kind, db::MediaKind::Series);
        let Some(client) = Self::tmdb(ctx).await else {
            return false;
        };
        let Some(imdb) =
            Self::resolve_imdb_from_ids(&media.external_ids, is_tv, &client).await
        else {
            return false;
        };
        media
            .external_ids
            .imdb = db::NonEmptyString::try_new(imdb).ok();
        true
    }

    /// From ids alone, never a title search: imdb, then tmdb, then `/find`.
    pub(crate) async fn resolve_imdb_from_ids<A: sdks::Auth + Clone>(
        ids: &db::ExternalIds,
        is_tv: bool,
        client: &RestClient<A>,
    ) -> Option<db::NonEmptyString> {
        if let Some(ref imdb) = ids.imdb {
            return Some(imdb.clone());
        }

        if let Some(tmdb_id) = ids.tmdb {
            if is_tv {
                match client
                    .execute(series_ids_endpoint(tmdb_id).with_cache(ID_CACHE_TTL))
                    .await
                {
                    Ok(series) => {
                        if let Some(imdb) = series
                            .external_ids
                            .and_then(|e| e.imdb_id)
                            .and_then(|s| db::NonEmptyString::try_new(s).ok())
                        {
                            return Some(imdb);
                        }
                        debug!(tmdb_id, "TMDB series has no imdb_id in external_ids");
                    }
                    Err(e) => warn!(tmdb_id, error = %e, "TMDB series lookup failed"),
                }
            } else {
                match client
                    .execute(movie_ids_endpoint(tmdb_id).with_cache(ID_CACHE_TTL))
                    .await
                {
                    Ok(movie) => {
                        if let Some(imdb) = movie
                            .imdb_id
                            .and_then(|s| db::NonEmptyString::try_new(s).ok())
                        {
                            return Some(imdb);
                        }
                        debug!(tmdb_id, "TMDB movie has no imdb_id");
                    }
                    Err(e) => warn!(tmdb_id, error = %e, "TMDB movie lookup failed"),
                }
            }
        }

        // imdb returned above, so this only ever resolves a tvdb id.
        let (external_id, external_source) =
            Self::tmdb_search_key(ids, Some(&sdks::kitsu::client())).await?;
        let tmdb_id =
            Self::find_tmdb_id_by(external_id, external_source, is_tv, client)
                .await
                .ok()
                .flatten()?;

        // FindById returns a partial object without external_ids; use the TMDB id
        // to fetch the full record which includes external_ids (via append_to_response).
        Self::imdb_from_tmdb_id(tmdb_id, is_tv, client).await
    }

    /// Title+year search fallback, used only when nothing else identifies the
    /// item at all — e.g. a filename with no embedded provider id, matched by
    /// title against TMDB directly. Never a substitute for id-based
    /// resolution; see [`Self::resolve_imdb_from_ids`] for that.
    pub(crate) async fn resolve_imdb_from_search(
        client: &RestClient<BearerAuth>,
        title: &str,
        year: Option<i64>,
        is_tv: bool,
    ) -> Option<db::NonEmptyString> {
        if title.is_empty() {
            return None;
        }
        let tmdb_id = if is_tv {
            client
                .execute(
                    sdks::tmdb::SearchTvEndpoint {
                        query: title.to_string(),
                        language: None,
                    }
                    .with_cache(ID_CACHE_TTL),
                )
                .await
                .ok()?
                .results
                .into_iter()
                .next()?
                .id
        } else {
            client
                .execute(
                    sdks::tmdb::SearchMovieEndpoint {
                        query: title.to_string(),
                        year,
                        language: None,
                    }
                    .with_cache(ID_CACHE_TTL),
                )
                .await
                .ok()?
                .results
                .into_iter()
                .next()?
                .id
        };
        Self::imdb_from_tmdb_id(tmdb_id, is_tv, client).await
    }

    /// The minimal external-ids-only fetch for a TMDB id already in hand.
    async fn imdb_from_tmdb_id<A: sdks::Auth + Clone>(
        tmdb_id: i64,
        is_tv: bool,
        client: &RestClient<A>,
    ) -> Option<db::NonEmptyString> {
        if is_tv {
            let series = client
                .execute(series_ids_endpoint(tmdb_id).with_cache(ID_CACHE_TTL))
                .await
                .ok()?;
            series
                .external_ids
                .and_then(|e| e.imdb_id)
                .and_then(|s| db::NonEmptyString::try_new(s).ok())
        } else {
            let movie = client
                .execute(movie_ids_endpoint(tmdb_id).with_cache(ID_CACHE_TTL))
                .await
                .ok()?;
            movie
                .imdb_id
                .and_then(|s| db::NonEmptyString::try_new(s).ok())
        }
    }

    /// The series' TMDB id as already stored, for an episode or a season:
    /// checks the preloaded `grandparent` (episodes) or `parent` (seasons)
    /// first, then falls back to a DB lookup via `grandparent_id` (episodes)
    /// or `parent_id` (seasons).
    ///
    /// The kind filter guards against a corrupt ancestor id pointing at a
    /// non-series row (e.g. a season's own id in `grandparent_id`).
    ///
    /// Reads only; [`Self::fill_series_tmdb`] is what resolves and stores.
    pub(crate) async fn stored_series_tmdb_id(
        media: &db::Media,
        ctx: &AppContext,
    ) -> anyhow::Result<Option<i64>> {
        if let Some(tmdb) = media
            .grandparent
            .as_deref()
            .or_else(|| {
                media
                    .parent
                    .as_deref()
            })
            .filter(|g| g.kind == db::MediaKind::Series)
            .and_then(|g| {
                g.external_ids
                    .tmdb
            })
        {
            return Ok(Some(tmdb));
        }
        let Some(series_id) = media
            .grandparent_id
            .or(media.parent_id)
        else {
            return Ok(None);
        };
        Ok(db::Media::get_by_id(&ctx.db, &series_id)
            .await?
            .filter(|m| m.kind == db::MediaKind::Series)
            .and_then(|m| {
                m.external_ids
                    .tmdb
            }))
    }

    /// Cached on the same rule as the TMDB lookups. Uncached, a series this
    /// cannot place asks kitsu again on every delivery.
    async fn kitsu_tvdb_id(kitsu_id: i64, client: &RestClient) -> Option<i64> {
        match client
            .execute(
                sdks::kitsu::MappingsEndpoint { kitsu_id }
                    .with_cache(ID_CACHE_TTL)
                    .should_cache(|m| {
                        Some(
                            if m.tvdb_id()
                                .is_none()
                            {
                                ID_MISS_CACHE_TTL
                            } else {
                                ID_CACHE_TTL
                            },
                        )
                    }),
            )
            .await
        {
            Ok(m) => {
                let tvdb_id = m.tvdb_id();
                debug!(kitsu_id, tvdb_id, "kitsu → tvdb");
                tvdb_id
            }
            Err(e) => {
                warn!(kitsu_id, error = %e, "kitsu mappings lookup failed");
                None
            }
        }
    }

    /// Resolves external IDs on `media`.
    ///
    /// With `force_refresh` disabled, makes only the calls needed to fill a
    /// missing ID. With it enabled, re-fetches IDs that TMDB can authoritatively
    /// provide. Movies only ever get tmdb/imdb (TVDB doesn't track movies);
    /// TVDB is Series- and Episode-only.
    ///
    /// Deliberately does not attempt to backfill a missing kitsu id: kitsu
    /// only matters for anime, which we can't tell from ids alone at this
    /// point (genre/original_language aren't known until an addon's own
    /// `meta_fetch` runs, later in `refresh_meta`) — trying it unconditionally
    /// for every Series added a mandatory third-party round trip that misses
    /// for the vast majority of shows. Kitsu stays exactly what it was
    /// before this method existed: a fallback *key source* in
    /// `tmdb_search_key` (used only when neither imdb nor tvdb is known) and
    /// the anime-tracker completion flow's own on-demand resolution — never
    /// something resolved speculatively on every refresh.
    ///
    /// Called once at the top of `refresh_meta`, before any addon's own
    /// `meta_fetch` runs, so every addon sees the fuller id set. This is
    /// intentionally sequential, not parallelized: TMDB's series
    /// `external_ids` sub-resource returns imdb *and* tvdb together in one
    /// call — there's no pair
    /// of independent lookups left to run concurrently once that's used.
    pub async fn resolve_external_ids(
        media: &mut db::Media,
        ctx: &AppContext,
        force_refresh: bool,
    ) {
        if media.kind == db::MediaKind::Episode {
            let needs_ids = force_refresh
                || media
                    .external_ids
                    .tmdb
                    .is_none()
                || media
                    .external_ids
                    .imdb
                    .is_none()
                || media
                    .external_ids
                    .tvdb
                    .is_none();
            if !needs_ids {
                return;
            }
            let Some(client) = Self::tmdb(ctx).await else {
                return;
            };
            let series_tmdb = if let Some(series_tmdb) =
                Self::stored_series_tmdb_id(media, ctx)
                    .await
                    .ok()
                    .flatten()
            {
                series_tmdb
            } else {
                let Some((episode_tmdb, series_tmdb)) =
                    Self::find_episode_tmdb_ids(&media.external_ids, &client).await
                else {
                    return;
                };
                media
                    .external_ids
                    .tmdb = Some(episode_tmdb);
                series_tmdb
            };
            let (Some(season), Some(episode)) = (media.parent_idx, media.idx) else {
                return;
            };
            let Ok(Some(ids)) =
                Self::episode_external_ids(series_tmdb, season, episode, &client).await
            else {
                return;
            };
            media
                .external_ids
                .merge(&ids, force_refresh);
            return;
        }

        if !matches!(media.kind, db::MediaKind::Movie | db::MediaKind::Series) {
            return;
        }
        let is_tv = media.kind == db::MediaKind::Series;
        let needs_tmdb = media
            .external_ids
            .tmdb
            .is_none();
        let needs_imdb = media
            .external_ids
            .imdb
            .is_none();
        let needs_tvdb = is_tv
            && media
                .external_ids
                .tvdb
                .is_none();
        if !force_refresh && !needs_tmdb && !needs_imdb && !needs_tvdb {
            return;
        }
        let Some(client) = Self::tmdb(ctx).await else {
            return;
        };

        let tmdb_id = if let Some(id) = media
            .external_ids
            .tmdb
        {
            Some(id)
        } else {
            match Self::tmdb_search_key(
                &media.external_ids,
                Some(&sdks::kitsu::client()),
            )
            .await
            {
                Some((external_id, external_source)) => {
                    Self::find_tmdb_id_by(external_id, external_source, is_tv, &client)
                        .await
                        .ok()
                        .flatten()
                }
                None => None,
            }
        };
        let Some(tmdb_id) = tmdb_id else {
            return;
        };
        media
            .external_ids
            .tmdb = Some(tmdb_id);

        if force_refresh || needs_imdb || needs_tvdb {
            if is_tv {
                if let Ok(series) = client
                    .execute(series_ids_endpoint(tmdb_id).with_cache(ID_CACHE_TTL))
                    .await
                    && let Some(e) = series.external_ids
                {
                    if force_refresh
                        || media
                            .external_ids
                            .imdb
                            .is_none()
                    {
                        media
                            .external_ids
                            .imdb = e
                            .imdb_id
                            .and_then(|s| db::NonEmptyString::try_new(s).ok());
                    }
                    if force_refresh
                        || media
                            .external_ids
                            .tvdb
                            .is_none()
                    {
                        media
                            .external_ids
                            .tvdb = e.tvdb_id;
                    }
                }
            } else if (force_refresh || needs_imdb)
                && let Ok(movie) = client
                    .execute(movie_ids_endpoint(tmdb_id).with_cache(ID_CACHE_TTL))
                    .await
            {
                media
                    .external_ids
                    .imdb = movie
                    .imdb_id
                    .and_then(|s| db::NonEmptyString::try_new(s).ok());
            }
        }
    }

    /// The likeliest id to hit on `/find`: imdb, then tvdb, then tvdb via kitsu.
    /// Not tmdb, which a caller holding one would have skipped this for.
    pub(crate) async fn tmdb_search_key(
        ids: &db::ExternalIds,
        kitsu: Option<&RestClient>,
    ) -> Option<(String, &'static str)> {
        if let Some(ref imdb) = ids.imdb {
            return Some((
                imdb.clone()
                    .into(),
                "imdb_id",
            ));
        }
        if let Some(tvdb) = ids.tvdb {
            return Some((tvdb.to_string(), "tvdb_id"));
        }
        if let (Some(kitsu_id), Some(kitsu_client)) = (ids.kitsu, kitsu) {
            if let Some(tvdb) = Self::kitsu_tvdb_id(kitsu_id, kitsu_client).await {
                return Some((tvdb.to_string(), "tvdb_id"));
            }
        }
        None
    }

    /// Takes the first `/find` result of the right kind.
    pub(crate) async fn find_tmdb_id_by<A: sdks::Auth + Clone>(
        external_id: String,
        external_source: &str,
        is_tv: bool,
        client: &RestClient<A>,
    ) -> anyhow::Result<Option<i64>> {
        let found = client
            .execute(
                sdks::tmdb::FindByIdEndpoint {
                    external_id,
                    external_source: external_source.to_string(),
                }
                .with_cache(ID_CACHE_TTL)
                .should_cache(|r| {
                    Some(if find_matched_nothing(r) {
                        ID_MISS_CACHE_TTL
                    } else {
                        ID_CACHE_TTL
                    })
                }),
            )
            .await?;
        Ok(if is_tv {
            found
                .tv_results
                .into_iter()
                .next()
                .map(|s| s.id)
        } else {
            found
                .movie_results
                .into_iter()
                .next()
                .map(|m| m.id)
        })
    }

    /// Finds an episode's TMDB id and its parent series id from the episode's
    /// own IMDb or TVDB id. `/find` accepts either ID without requiring a
    /// resolved parent series first.
    async fn find_episode_tmdb_ids<A: sdks::Auth + Clone>(
        ids: &db::ExternalIds,
        client: &RestClient<A>,
    ) -> Option<(i64, i64)> {
        let (external_id, external_source) =
            Self::tmdb_search_key(ids, Some(&sdks::kitsu::client())).await?;
        let found = client
            .execute(
                sdks::tmdb::FindByIdEndpoint {
                    external_id,
                    external_source: external_source.to_string(),
                }
                .with_cache(ID_CACHE_TTL)
                .should_cache(|r| {
                    Some(if find_matched_nothing(r) {
                        ID_MISS_CACHE_TTL
                    } else {
                        ID_CACHE_TTL
                    })
                }),
            )
            .await
            .ok()?;
        found
            .tv_episode_results
            .into_iter()
            .find_map(|episode| {
                episode
                    .show_id
                    .map(|series_id| (episode.id, series_id))
            })
    }

    /// The series' TMDB id, from whatever else it carries. Kitsu comes last:
    /// a series with an imdb id would pay for a mapping call it then discards.
    async fn series_tmdb_id(
        ids: &db::ExternalIds,
        client: &RestClient<BearerAuth>,
        kitsu: &RestClient,
    ) -> anyhow::Result<Option<i64>> {
        if let Some(tmdb) = ids.tmdb {
            return Ok(Some(tmdb));
        }
        let Some((external_id, external_source)) =
            Self::tmdb_search_key(ids, Some(kitsu)).await
        else {
            return Ok(None);
        };
        Self::find_tmdb_id_by(external_id, external_source, true, client).await
    }

    /// The episode's own external ids, `Ok(None)` when TMDB has no such episode
    /// or knows it by none. A 404 is cached like any other answer, so a series
    /// TMDB does not carry is not re-asked for on every delivery. See
    /// [`episode_ids_missing`] for what does not earn the full day.
    ///
    /// Appends `external_ids` alone, not the addon's default list: the cache is
    /// keyed on the url, so a wider request would inherit the addon's TTL.
    async fn episode_external_ids(
        series_tmdb: i64,
        season: i64,
        episode: i64,
        client: &RestClient<BearerAuth>,
    ) -> anyhow::Result<Option<db::ExternalIds>> {
        let Some(ep) = client
            .execute(
                sdks::tmdb::EpisodeEndpoint {
                    series_id: series_tmdb,
                    season_number: season,
                    episode_number: episode,
                    language: None,
                    include_image_language: None,
                    append_to_response: Some(vec!["external_ids".to_string()]),
                }
                .with_cache(
                    sdks::CacheOptions::new(ID_CACHE_TTL).on_statuses(&[200, 404]),
                )
                .should_cache(|ep| {
                    Some(if episode_ids_missing(ep) {
                        ID_MISS_CACHE_TTL
                    } else {
                        ID_CACHE_TTL
                    })
                }),
            )
            .await?
        else {
            return Ok(None);
        };

        let Some(external) = ep.external_ids else {
            return Ok(None);
        };
        Ok(Some(db::ExternalIds {
            imdb: external
                .imdb_id
                .and_then(|s| db::NonEmptyString::try_new(s).ok()),
            tvdb: external.tvdb_id,
            tmdb: Some(ep.id),
            ..Default::default()
        }))
    }

    /// Fill in the ids a tracker needs to name `episode`, on it and on `series`.
    ///
    /// Providers disagree on what identifies an episode: the show's tmdb id plus
    /// season and episode, or the episode's own imdb or tvdb id. Both are closed
    /// rather than either rule encoded here.
    ///
    /// `Ok(false)` is nothing left to add; an error is worth retrying.
    pub async fn complete_episode_ids(
        episode: &mut db::Media,
        series: &mut db::Media,
        ctx: &AppContext,
    ) -> anyhow::Result<bool> {
        let series_needs_tmdb = series
            .external_ids
            .tmdb
            .is_none();
        // One response carries both of the episode's ids, so it is worth
        // asking for while either is missing.
        let episode_needs_ids = episode.kind == db::MediaKind::Episode
            && (episode
                .external_ids
                .imdb
                .is_none()
                || episode
                    .external_ids
                    .tvdb
                    .is_none());
        if !series_needs_tmdb && !episode_needs_ids {
            return Ok(false);
        }

        let Some(client) = Self::tmdb(ctx).await else {
            return Ok(false);
        };
        let mut changed =
            series_needs_tmdb && Self::fill_series_tmdb(series, ctx, &client).await?;
        if !episode_needs_ids {
            return Ok(changed);
        }

        let (Some(season), Some(number), Some(series_tmdb)) = (
            episode.parent_idx,
            episode.idx,
            series
                .external_ids
                .tmdb,
        ) else {
            return Ok(changed);
        };
        let Some(patch) =
            Self::episode_external_ids(series_tmdb, season, number, &client).await?
        else {
            return Ok(changed);
        };

        let before = episode
            .external_ids
            .clone();
        episode
            .external_ids
            .merge(&patch, false);
        if episode.external_ids != before {
            // Adopt the stored merge: it can only be wider than the local one.
            if let Some(stored) =
                db::Media::widen_external_ids(&ctx.db, &episode.id, &patch).await?
            {
                episode.external_ids = stored;
            }
            changed = true;
        }
        Ok(changed)
    }

    async fn fill_series_tmdb(
        series: &mut db::Media,
        ctx: &AppContext,
        client: &RestClient<BearerAuth>,
    ) -> anyhow::Result<bool> {
        let Some(tmdb) =
            Self::series_tmdb_id(&series.external_ids, client, &sdks::kitsu::client())
                .await?
        else {
            return Ok(false);
        };

        series
            .external_ids
            .tmdb = Some(tmdb);
        // Widen the stored IDs without changing the persisted UUID or child
        // links, even when TMDB becomes the preferred canonical external ID.
        // Later ingests find this row through its external IDs.
        if let Some(stored) = db::Media::widen_external_ids(
            &ctx.db,
            &series.id,
            &db::ExternalIds {
                tmdb: Some(tmdb),
                ..Default::default()
            },
        )
        .await?
        {
            series.external_ids = stored;
        }
        Ok(true)
    }

    async fn resolve_music_deezer(media: &mut db::Media) -> bool {
        match media.kind {
            db::MediaKind::Track => {
                if media
                    .external_ids
                    .deezer_track
                    .is_some()
                {
                    return true;
                }
                let Ok(client) = RestClient::new("https://api.deezer.com/") else {
                    return false;
                };
                let q = media.deezer_search_query("track");
                let hit = match client
                    .execute(dz::SearchTracksEndpoint { q, limit: 1 })
                    .await
                {
                    Ok(dz::DeezerResult::Ok(list)) => list
                        .data
                        .into_iter()
                        .next(),
                    Ok(dz::DeezerResult::Err { error }) => {
                        warn!(title = %media.title, %error, "Deezer track search returned error");
                        return false;
                    }
                    Err(e) => {
                        warn!(title = %media.title, error = %e, "Deezer track search HTTP error");
                        return false;
                    }
                };
                let Some(track) = hit else { return false };
                media
                    .external_ids
                    .deezer_track = Some(track.id as i64);
                media
                    .external_ids
                    .deezer_album = Some(
                    track
                        .album
                        .id as i64,
                );
                media
                    .external_ids
                    .deezer_artist = Some(
                    track
                        .artist
                        .id as i64,
                );
                true
            }
            db::MediaKind::Album => {
                if media
                    .external_ids
                    .deezer_album
                    .is_some()
                {
                    return true;
                }
                let Ok(client) = RestClient::new("https://api.deezer.com/") else {
                    return false;
                };
                let q = media.deezer_search_query("album");
                let hit = match client
                    .execute(dz::SearchAlbumsEndpoint { q, limit: 1 })
                    .await
                {
                    Ok(dz::DeezerResult::Ok(list)) => list
                        .data
                        .into_iter()
                        .next(),
                    Ok(dz::DeezerResult::Err { error }) => {
                        warn!(title = %media.title, %error, "Deezer album search returned error");
                        return false;
                    }
                    Err(e) => {
                        warn!(title = %media.title, error = %e, "Deezer album search HTTP error");
                        return false;
                    }
                };
                let Some(album) = hit else { return false };
                media
                    .external_ids
                    .deezer_album = Some(album.id as i64);
                media
                    .external_ids
                    .deezer_artist = Some(
                    album
                        .artist
                        .id as i64,
                );
                true
            }
            _ => false,
        }
    }

    /// Resolves a cached search result from the store into a persisted `db::Media`.
    ///
    /// - Movie/Series: resolves IMDB ID first (via TMDB), then saves.
    /// - Track/Album: [`Self::persist_music`] — returns the clicked item itself.
    /// - Artist/Person: passed directly to `process_meta_item`.
    async fn persist_from_store(
        id: Uuid,
        ctx: &AppContext,
    ) -> anyhow::Result<Option<db::Media>> {
        // Mutated below (IMDB/Deezer resolution rewrites ids), so this one needs its
        // own copy rather than the shared handle.
        let Some(mut media) = ctx
            .store
            .get::<db::Media>(id.to_string())
            .map(|m| (*m).clone())
        else {
            return Ok(None);
        };
        ctx.store
            .delete(id.to_string());

        if matches!(media.kind, db::MediaKind::Movie | db::MediaKind::Series) {
            if !Self::resolve_media_imdb(&mut media, ctx).await {
                debug!(%id, kind = ?media.kind, title = %media.title,
                    "persist_from_store: no IMDb ID resolved, retaining existing external IDs");
            }
            // External IDs resolved above may match a row already in the DB —
            // adopt its id rather than persisting a duplicate.
            if let Some(existing_id) =
                db::Media::find_existing_id_by_ext(&ctx.db, &media).await
            {
                media.id = existing_id;
            }
        }

        if matches!(media.kind, db::MediaKind::Track | db::MediaKind::Album) {
            return Self::persist_music(media, id, ctx).await;
        }

        let resolved_id = media.id;

        // If the caller's fake UUID differs from the resolved real UUID, keep an alias so
        // future lookups for the fake ID still resolve to the persisted row.
        Self::save_alias(ctx, id, resolved_id).await;

        // Already in DB — alias is saved above, skip the full tree sync.
        if let Some(existing) = db::Media::get_by_id(&ctx.db, &resolved_id).await? {
            return Ok(Some(existing));
        }

        let config = std::sync::Arc::new(
            crate::db::Settings::get_config_or_default(&ctx.db).await,
        );
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(
            (config
                .meta_concurrency
                .max(1)) as usize,
        ));
        // process_meta_item now owns all upserts internally and returns the actual UUID
        // (which may differ from resolved_id if an existing DB row was adopted).
        // force_refresh=true: this is a brand-new item; the stub is a placeholder,
        // so meta addons should fully replace any pre-populated fields.
        let actual_id = ctx
            .addons
            .process_meta_item(media, ctx.clone(), true, config, semaphore)
            .await;
        Ok(db::Media::get_by_id(&ctx.db, &actual_id).await?)
    }

    /// Persists a Track/Album clicked in search results and returns the
    /// clicked item itself — the client navigated to this item, not to its
    /// artist.
    async fn persist_music(
        mut media: db::Media,
        id: Uuid,
        ctx: &AppContext,
    ) -> anyhow::Result<Option<db::Media>> {
        if !Self::resolve_music_deezer(&mut media).await {
            warn!(%id, kind = ?media.kind, title = %media.title,
                "persist_music: Deezer ID resolution failed");
        }
        let Some(deezer_artist) = media
            .external_ids
            .deezer_artist
        else {
            debug!(%id, kind = ?media.kind, "persist_music: no deezer_artist id on music child");
            return Ok(None);
        };

        let artist_id = crate::common::stable_media_uuid(
            &db::MediaKind::Artist,
            &deezer_artist.to_string(),
        );

        // Map the transient store key to the item's stable UUID (no-op for
        // deezer-keyed search results).
        Self::save_alias(ctx, id, media.id).await;

        // A full discography sync is dozens of Deezer calls — keep it off the
        // click's critical path. Concurrent first clicks on the same new
        // artist may both spawn it; the sync is idempotent (stable UUIDs).
        if db::Media::get_by_id(&ctx.db, &artist_id)
            .await?
            .is_none()
        {
            let root = db::Media {
                id: artist_id,
                title: media
                    .artist_name()
                    .map(str::to_string)
                    .unwrap_or_default(),
                kind: db::MediaKind::Artist,
                external_ids: db::ExternalIds {
                    deezer_artist: Some(deezer_artist),
                    ..Default::default()
                },
                ..Default::default()
            };
            match db::Media::upsert(&ctx.db, &[root.clone()]).await {
                Ok(()) => {
                    let bg_ctx = ctx.clone();
                    tokio::spawn(async move {
                        let config = std::sync::Arc::new(
                            crate::db::Settings::get_config_or_default(&bg_ctx.db)
                                .await,
                        );
                        let semaphore =
                            std::sync::Arc::new(tokio::sync::Semaphore::new(
                                (config
                                    .meta_concurrency
                                    .max(1)) as usize,
                            ));
                        bg_ctx
                            .addons
                            .process_meta_item(
                                root,
                                bg_ctx.clone(),
                                false,
                                config,
                                semaphore,
                            )
                            .await;
                    });
                }
                Err(e) => {
                    warn!(%id, error = %e, "persist_music: failed to upsert artist stub");
                }
            }
        }

        // The background sync may have already persisted this item.
        if let Some(item) = db::Media::get_by_id(&ctx.db, &media.id).await? {
            return Ok(Some(item));
        }

        // Compilation releases never appear in the artist's own discography —
        // sync the item's album; this also persists its tracks.
        let album_root = match media.kind {
            db::MediaKind::Album => Some(media.clone()),
            _ => Self::album_root_for_track(&media, artist_id),
        };
        if let Some(mut album_root) = album_root {
            if album_root
                .grandparent_id
                .is_none()
            {
                album_root.grandparent_id = Some(artist_id);
            }
            if album_root
                .grandparent
                .is_none()
            {
                album_root.grandparent = Some(db::Media::stub(
                    artist_id,
                    media
                        .artist_name()
                        .map(str::to_string)
                        .unwrap_or_default(),
                ));
            }
            let config = std::sync::Arc::new(
                crate::db::Settings::get_config_or_default(&ctx.db).await,
            );
            let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(
                (config
                    .meta_concurrency
                    .max(1)) as usize,
            ));
            ctx.addons
                .process_meta_item(album_root, ctx.clone(), false, config, semaphore)
                .await;
        }

        if let Some(item) = db::Media::get_by_id(&ctx.db, &media.id).await? {
            return Ok(Some(item));
        }
        // process_meta_item may have adopted an existing row for the same
        // external ID under a different UUID.
        if let Some(existing_id) =
            db::Media::find_existing_id_by_ext(&ctx.db, &media).await
        {
            Self::save_alias(ctx, id, existing_id).await;
            if let Some(item) = db::Media::get_by_id(&ctx.db, &existing_id).await? {
                return Ok(Some(item));
            }
        }

        // Fallback for when the album sync failed — the click must still
        // resolve to itself.
        let mut clicked = media;
        if clicked.kind == db::MediaKind::Track
            && clicked
                .parent_id
                .is_none()
        {
            if let Some(dz_album) = clicked
                .external_ids
                .deezer_album
            {
                clicked.parent_id = Some(crate::common::stable_media_uuid(
                    &db::MediaKind::Album,
                    &dz_album.to_string(),
                ));
            }
        }
        if clicked
            .grandparent_id
            .is_none()
        {
            clicked.grandparent_id = Some(artist_id);
        }
        let clicked_id = clicked.id;
        if let Err(e) = db::Media::upsert(&ctx.db, &[clicked]).await {
            warn!(%id, error = %e, "persist_music: failed to upsert clicked item");
            return Ok(None);
        }
        Ok(db::Media::get_by_id(&ctx.db, &clicked_id).await?)
    }

    /// Album root stable-keyed by the Deezer album ID, for tracks whose
    /// release is not yet in the DB.
    fn album_root_for_track(track: &db::Media, artist_id: Uuid) -> Option<db::Media> {
        let deezer_album = track
            .external_ids
            .deezer_album?;
        let mut album = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Album,
                &deezer_album.to_string(),
            ),
            title: track
                .parent
                .as_ref()
                .map(|p| {
                    p.title
                        .clone()
                })
                .or_else(|| {
                    track
                        .external_ids
                        .album_title
                        .clone()
                })
                .unwrap_or_default(),
            kind: db::MediaKind::Album,
            grandparent_id: Some(artist_id),
            external_ids: db::ExternalIds {
                deezer_album: Some(deezer_album),
                deezer_artist: track
                    .external_ids
                    .deezer_artist,
                artist_name: track
                    .external_ids
                    .artist_name
                    .clone(),
                album_title: track
                    .external_ids
                    .album_title
                    .clone(),
                ..Default::default()
            },
            ..Default::default()
        };
        album.grandparent = Some(db::Media::stub(
            artist_id,
            track
                .artist_name()
                .map(str::to_string)
                .unwrap_or_default(),
        ));
        Some(album)
    }

    async fn save_alias(ctx: &AppContext, from: Uuid, to: Uuid) {
        if from != to {
            ctx.store
                .save(
                    from.to_string(),
                    to,
                    std::time::Duration::from_secs(7 * 24 * 3600),
                );
        }
    }

    /// For each candidate ID: if not in DB, acquire its persist lock and persist if still missing;
    /// if in DB but lock is held, wait for it. Returns true if a query retry is warranted.
    pub(crate) async fn wait_for_persist(
        ids: &[Uuid],
        ctx: &AppContext,
    ) -> anyhow::Result<bool> {
        for &id in ids {
            let in_db = db::Media::get_by_id(&ctx.db, &id)
                .await?
                .is_some();
            if !in_db {
                let _guard = PERSIST_LOCKS
                    .lock(id)
                    .await;
                if db::Media::get_by_id(&ctx.db, &id)
                    .await?
                    .is_none()
                {
                    Self::persist_from_store(id, ctx)
                        .await
                        .ok();
                }
                return Ok(true);
            } else if let Some(_guard) = PERSIST_LOCKS
                .lock_if_exists(&id)
                .await
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Resolves a synthetic item ID to a real `db::Media` row, persisting it via addons if needed.
    ///
    /// Uses a per-ID mutex to prevent duplicate persists from concurrent requests.
    pub(crate) async fn resolve_item(
        id: Uuid,
        ctx: &AppContext,
    ) -> anyhow::Result<Option<db::Media>> {
        // Fast path: already in DB or aliased to a stable UUID in the store.
        if let Some(media) = db::Media::get_by_id(&ctx.db, &id).await? {
            return Ok(Some(media));
        }
        if let Some(real_id) = ctx
            .store
            .get::<Uuid>(id.to_string())
        {
            if let Some(media) = db::Media::get_by_id(&ctx.db, &real_id).await? {
                return Ok(Some(media));
            }
        }

        // Slow path: acquire per-ID lock so only one concurrent request persists.
        let _guard = PERSIST_LOCKS
            .lock(id)
            .await;
        // Re-check after acquiring lock — another request may have persisted it.
        if let Some(media) = db::Media::get_by_id(&ctx.db, &id).await? {
            return Ok(Some(media));
        }
        if let Some(real_id) = ctx
            .store
            .get::<Uuid>(id.to_string())
        {
            if let Some(media) = db::Media::get_by_id(&ctx.db, &real_id).await? {
                return Ok(Some(media));
            }
        }
        // Boxed: `persist_from_store` is a large, rarely-taken chain (addon
        // fetch, metadata merge, child sync) only reached for a not-yet-
        // persisted item (e.g. a search result). Every fast-path return
        // above skips it, but an unboxed call still bakes its locals into
        // this function's state machine — and `resolve_item` is itself
        // called from deep within the playback request handler, not a
        // near-root background task, so the extra size was enough to
        // overflow the stack specifically for search-result playback.
        // Boxing moves that whole subtree onto the heap, same fix pattern
        // as `drop_empty_group_containers` for the `get_by_filter_inner`
        // overflow.
        Box::pin(Self::persist_from_store(id, ctx)).await
    }

    /// Adds a person's titles that aren't stored yet (`credits`, most popular
    /// first) to the library in the background, each persisted the same way as
    /// opening it from their page: up to `import.limit` of them (all when
    /// `None`), released movies, and released series too when `import.series`
    /// (a series brings its seasons and episodes). An unreleased title has
    /// nothing to play yet and stays a stub. At most once a day per person,
    /// and one title at a time across the server, so several person pages
    /// opened together, or one long filmography, queue up instead of fanning
    /// out. Returns the task, which yields how many titles it added, when
    /// there is anything to add.
    pub(crate) fn import_person_credits(
        ctx: &AppContext,
        person_id: Uuid,
        credits: &[db::Media],
        import: remux_sdks::remux::PersonCreditsImport,
    ) -> Option<tokio::task::JoinHandle<usize>> {
        static IMPORTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        if Self::person_credits_imported(ctx, person_id) {
            return None;
        }
        let key = format!("person-credits-imported:{person_id}");
        ctx.store
            .save(key, (), Duration::from_secs(24 * 3600));
        let now = chrono::Utc::now().naive_utc();
        let picked: Vec<db::Media> = credits
            .iter()
            .filter(|m| {
                (m.kind == db::MediaKind::Movie
                    || (import.series && m.kind == db::MediaKind::Series))
                    && m.released_at
                        .is_some_and(|r| r <= now)
            })
            .take(
                import
                    .limit
                    .unwrap_or(usize::MAX),
            )
            .cloned()
            .collect();
        if picked.is_empty() {
            return None;
        }
        let ctx = ctx.clone();
        Some(tokio::spawn(async move {
            let mut added = 0;
            for stub in picked {
                let _one = IMPORTING
                    .lock()
                    .await;
                // Stashed just before, as a long queue can outlast a stash.
                crate::addons::stash_remote_stubs(&ctx, std::slice::from_ref(&stub));
                match Self::resolve_item(stub.id, &ctx).await {
                    Ok(Some(title)) => {
                        added += 1;
                        // Opening it must not fan out again, see `import_title_cast_credits`.
                        for id in [stub.id, title.id] {
                            ctx.store
                                .save(
                                    format!("person-credits-added:{id}"),
                                    (),
                                    Duration::from_secs(24 * 3600),
                                );
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        warn!(title = %stub.title, %error, "importing a person's title failed")
                    }
                }
            }
            debug!(%person_id, added, "person's titles imported");
            added
        }))
    }

    /// Whether `person_id`'s titles were added in the last day, see
    /// [`Self::import_person_credits`].
    fn person_credits_imported(ctx: &AppContext, person_id: Uuid) -> bool {
        ctx.store
            .get::<()>(format!("person-credits-imported:{person_id}"))
            .is_some()
    }

    /// A user opened `title_id` on their device `device_id`: when
    /// `import.title_cast` or `import.title_directors` asks for it, adds the
    /// titles of its top-billed cast (and directors) the same way as opening
    /// each of their pages, so those pages are ready by the time one is tapped.
    ///
    /// Only an open that stands alone counts: when the device opens another
    /// title within [`TITLE_OPEN_WINDOW`] before or after it (scrolling
    /// through details, a client prefetching them), none of them does.
    /// Movies and series only, and never a title a person import just
    /// added, so imported titles can't fan out in turn. People are taken in
    /// billing order and one at a time, each skipped before any request when
    /// done in the last day, and at most [`MAX_TITLE_OPENS`] opens wait at
    /// once: further ones are dropped, so the queue stays bounded.
    /// Returns the task, which yields how many people it imported.
    pub(crate) fn import_title_cast_credits(
        ctx: &AppContext,
        device_id: &str,
        user_id: Uuid,
        title_id: Uuid,
        import: remux_sdks::remux::PersonCreditsImport,
    ) -> Option<tokio::task::JoinHandle<usize>> {
        #[derive(Clone, Copy)]
        struct LastOpen {
            title: Uuid,
            at: std::time::Instant,
            seq: u64,
            alone: bool,
        }
        struct Waiting;
        impl Drop for Waiting {
            fn drop(&mut self) {
                TITLE_OPENS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        static TITLE_OPENS: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        if import.title_cast == 0 && !import.title_directors {
            return None;
        }
        let key = format!("title-open:{device_id}");
        let last = ctx
            .store
            .get::<LastOpen>(key.clone())
            .map(|l| *l);
        let alone = match last {
            // The same title fetched again (a client's second request for
            // the full item) keeps what its first fetch was.
            Some(l) if l.title == title_id => l.alone,
            Some(l) => {
                l.at.elapsed() >= TITLE_OPEN_WINDOW
            }
            None => true,
        };
        let seq = last.map_or(0, |l| l.seq + 1);
        ctx.store
            .save(
                key.clone(),
                LastOpen {
                    title: title_id,
                    at: std::time::Instant::now(),
                    seq,
                    alone,
                },
                TITLE_OPEN_WINDOW * 2,
            );
        if !alone
            || ctx
                .store
                .get::<()>(format!("person-credits-added:{title_id}"))
                .is_some()
        {
            return None;
        }
        if TITLE_OPENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            >= MAX_TITLE_OPENS
        {
            TITLE_OPENS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            debug!(%title_id, "title-open import queue full, skipped");
            return None;
        }
        let waiting = Waiting;
        let ctx = ctx.clone();
        Some(tokio::spawn(async move {
            let _waiting = waiting;
            tokio::time::sleep(TITLE_OPEN_WINDOW).await;
            // Another title, or this one again (whose own task goes on), since.
            if ctx
                .store
                .get::<LastOpen>(key)
                .is_none_or(|l| l.seq != seq)
            {
                return 0;
            }
            let people = match title_cast(&ctx.db, title_id, import).await {
                Ok(people) => people,
                Err(error) => {
                    warn!(%title_id, %error, "reading a title's cast failed");
                    return 0;
                }
            };
            let mut imported = 0;
            for person_id in people {
                if Self::person_credits_imported(&ctx, person_id) {
                    continue;
                }
                let Ok(Some(person)) = db::Media::get_by_id(&ctx.db, &person_id).await
                else {
                    continue;
                };
                let (credits, _) = ctx
                    .addons
                    .person_credits(&person, &ctx, Some(user_id), None)
                    .await;
                // One person at a time: their titles queue up before the next
                // person's, so the top-billed are ready first.
                if let Some(task) =
                    Self::import_person_credits(&ctx, person_id, &credits, import)
                {
                    let _ = task.await;
                    imported += 1;
                }
            }
            debug!(%title_id, imported, "title's cast imported");
            imported
        }))
    }

    /// The item a version belongs to. A client that picked a version (Android TV
    /// refetches the item by its source id and plays that) holds the version's
    /// id (a stream id, or a group's `VersionId`) as the item id, but watch state, favorites and ratings belong to the
    /// episode or movie it plays. Any other id is returned as is.
    pub(crate) async fn playable_item_id(
        ctx: &AppContext,
        user_id: UserId,
        id: Uuid,
    ) -> Uuid {
        match db::Media::get_by_id(&ctx.db, &id).await {
            Ok(Some(media)) => Self::version_owner(ctx, user_id, &media)
                .await
                .map_or(id, |owner| owner.id),
            Ok(None) => crate::services::VersionId::decode(&ctx.db, id)
                .await
                .map_or(id, |v| v.owner),
            Err(_) => id,
        }
    }

    /// [`Self::resolve_item`], but a version resolves to the item it plays (see
    /// [`Self::playable_item_id`]).
    pub(crate) async fn resolve_playable_item(
        id: Uuid,
        user_id: UserId,
        ctx: &AppContext,
    ) -> anyhow::Result<Option<db::Media>> {
        if db::Media::get_by_id(&ctx.db, &id)
            .await?
            .is_none()
        {
            if let Some(version) = crate::services::VersionId::decode(&ctx.db, id).await
            {
                return Ok(db::Media::get_by_id(&ctx.db, &version.owner).await?);
            }
        }
        let Some(media) = Self::resolve_item(id, ctx).await? else {
            return Ok(None);
        };
        Ok(Some(
            Self::version_owner(ctx, user_id, &media)
                .await
                .unwrap_or(media),
        ))
    }

    /// The item a stream, or a stream group, is a version of.
    async fn version_owner(
        ctx: &AppContext,
        user_id: UserId,
        media: &db::Media,
    ) -> Option<db::Media> {
        let owner_id = match media.kind {
            db::MediaKind::Stream => media.parent_id,
            db::MediaKind::StreamGroup => {
                crate::services::StreamService::get_group_item(
                    &ctx.store,
                    user_id,
                    StreamGroupId(media.id),
                )
                .map(ItemId::uuid)
            }
            _ => None,
        }?;
        db::Media::get_by_id(&ctx.db, &owner_id)
            .await
            .ok()
            .flatten()
    }

    /// Resolves a batch of possibly-transient UUIDs to their stable persisted IDs.
    /// Uses `media.id` from the resolved item (not the input ID) since `persist_from_store`
    /// may recompute a stable UUID from external IDs. Unresolvable IDs are skipped.
    pub(crate) async fn resolve_ids(ids: &[Uuid], ctx: &AppContext) -> Vec<Uuid> {
        let mut resolved = Vec::with_capacity(ids.len());
        for &id in ids {
            match Self::resolve_item(id, ctx).await {
                Ok(Some(media)) => resolved.push(media.id),
                Ok(None) => {
                    warn!(%id, "resolve_ids: could not resolve item, skipping")
                }
                Err(e) => {
                    warn!(%id, err = %e, "resolve_ids: error resolving item, skipping")
                }
            }
        }
        resolved
    }
}

static PERSIST_LOCKS: KeyedLock<Uuid> = KeyedLock::new();

/// Axum extractor for the `{id}` of a route that acts on an item: its id with a
/// picked version mapped back to the item that version belongs to.
///
/// `GET /items/{version}` answers with the version as an item of its own (see
/// `item_for_user`), so clients send that id back to every item route they
/// call afterwards. Taking a plain `Path<Uuid>` there acts on the stream or
/// stream group row instead of the movie or episode: no similar items, no
/// media segments, metadata edits written to the stream. Use this instead of
/// `Path<Uuid>` for any such route. Playback routes keep the version as the
/// requested source instead, via `StreamService::version_target`.
pub struct PlayableItemId {
    /// The item to act on.
    pub id: Uuid,
    /// The id the client sent, for echoing back in the response.
    pub requested: Uuid,
}

impl FromRequestParts<AppState> for PlayableItemId {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Self::Rejection> {
        let Path(requested) = Path::<Uuid>::from_request_parts(parts, state)
            .await
            .map_err(|_| {
                ApiError::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .title("Bad Request")
                    .detail("invalid item id")
                    .build()
            })?;
        let session =
            crate::db::auth::AuthSession::from_request_parts(parts, state).await?;
        let id = MediaResolveService::playable_item_id(
            &state.ctx,
            UserId(
                session
                    .user
                    .id,
            ),
            requested,
        )
        .await;
        Ok(PlayableItemId { id, requested })
    }
}

/// Axum extractor that resolves the `{id}` path parameter to a persisted `db::Media` row.
///
/// Returns 404 if the ID cannot be resolved even after attempting addon persistence.
pub struct ResolvedItem(pub db::Media);

impl FromRequestParts<AppState> for ResolvedItem {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Self::Rejection> {
        let Path(id) = Path::<Uuid>::from_request_parts(parts, state)
            .await
            .map_err(|_| {
                ApiError::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .title("Bad Request")
                    .detail("invalid item id")
                    .build()
            })?;

        let media = MediaResolveService::resolve_item(id, &state.ctx)
            .await
            .map_err(|e| {
                ApiError::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .title("Internal Error")
                    .detail("failed to resolve item")
                    .error(e)
                    .build()
            })?
            .ok_or_else(|| {
                ApiError::builder()
                    .status(StatusCode::NOT_FOUND)
                    .title("Not Found")
                    .detail("item not found")
                    .build()
            })?;

        Ok(ResolvedItem(media))
    }
}

/// See [`MediaResolveService::import_title_cast_credits`].
#[cfg(not(test))]
const TITLE_OPEN_WINDOW: Duration = Duration::from_secs(5);
#[cfg(test)]
pub(crate) const TITLE_OPEN_WINDOW: Duration = Duration::from_millis(200);

/// Title opens whose cast import may wait at once, see
/// [`MediaResolveService::import_title_cast_credits`].
const MAX_TITLE_OPENS: usize = 4;

/// The people whose titles opening `title_id` imports: its top
/// `import.title_cast` billed actors, then its directors when
/// `import.title_directors`. Movies and series only.
async fn title_cast(
    db: &sqlx::SqlitePool,
    title_id: Uuid,
    import: remux_sdks::remux::PersonCreditsImport,
) -> anyhow::Result<Vec<Uuid>> {
    let mut people: Vec<Uuid> = sqlx::query_scalar(
        "SELECT mr.right_media_id FROM media_relations mr \
         JOIN media t ON t.id = mr.left_media_id AND t.kind IN ('movie', 'series') \
         WHERE mr.left_media_id = ? AND mr.role = 'actor' \
         ORDER BY mr.weight IS NULL, mr.weight LIMIT ?",
    )
    .bind(title_id)
    .bind(import.title_cast as i64)
    .fetch_all(db)
    .await?;
    if import.title_directors {
        let directors: Vec<Uuid> = sqlx::query_scalar(
            "SELECT mr.right_media_id FROM media_relations mr \
             JOIN media t ON t.id = mr.left_media_id AND t.kind IN ('movie', 'series') \
             WHERE mr.left_media_id = ? AND mr.role = 'director' ORDER BY mr.weight",
        )
        .bind(title_id)
        .fetch_all(db)
        .await?;
        for d in directors {
            if !people.contains(&d) {
                people.push(d);
            }
        }
    }
    Ok(people)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use uuid::Uuid;

    fn tmdb_client(base_url: &str) -> remux_sdks::RestClient<remux_sdks::BearerAuth> {
        remux_sdks::RestClient::new(base_url)
            .unwrap()
            .with_auth(remux_sdks::BearerAuth {
                token: String::new(),
            })
    }

    fn kitsu_client(base_url: &str) -> remux_sdks::RestClient {
        remux_sdks::RestClient::new(base_url).unwrap()
    }

    async fn series_tmdb_id(
        server: &httpmock::MockServer,
        ids: db::ExternalIds,
    ) -> anyhow::Result<Option<i64>> {
        MediaResolveService::series_tmdb_id(
            &ids,
            &tmdb_client(&server.base_url()),
            &kitsu_client(&server.base_url()),
        )
        .await
    }

    fn imdb_ids(imdb: &str) -> db::ExternalIds {
        db::ExternalIds {
            imdb: db::NonEmptyString::try_new(imdb.to_string()).ok(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_series_known_only_by_imdb_still_finds_its_tmdb_id() {
        let server = httpmock::MockServer::start();
        let find = server.mock(|when, then| {
            when.path("/find/tt0306414")
                .query_param("external_source", "imdb_id");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [{"id": 1438, "name": "The Wire"}],
                    "movie_results": []
                }));
        });

        assert_eq!(
            series_tmdb_id(&server, imdb_ids("tt0306414"))
                .await
                .unwrap(),
            Some(1438)
        );
        find.assert();
    }

    #[tokio::test]
    async fn a_series_that_already_knows_its_tmdb_id_asks_nobody() {
        let server = httpmock::MockServer::start();
        let find = server.mock(|when, then| {
            when.path_contains("/find/");
            then.status(200)
                .json_body(serde_json::json!({"tv_results": [], "movie_results": []}));
        });

        let ids = db::ExternalIds {
            tmdb: Some(1438),
            ..imdb_ids("tt0306414")
        };
        assert_eq!(
            series_tmdb_id(&server, ids)
                .await
                .unwrap(),
            Some(1438)
        );
        assert_eq!(find.hits(), 0);
    }

    #[tokio::test]
    async fn a_series_with_no_id_tmdb_reads_resolves_to_nothing() {
        let server = httpmock::MockServer::start();
        let ids = db::ExternalIds {
            deezer_artist: Some(7),
            ..Default::default()
        };
        assert!(
            series_tmdb_id(&server, ids)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// Anime is often on kitsu and nowhere else.
    #[tokio::test]
    async fn an_anime_series_is_found_through_kitsu() {
        let server = httpmock::MockServer::start();
        let mappings = server.mock(|when, then| {
            when.path("/anime/42/mappings");
            then.status(200)
                .json_body(serde_json::json!({
                    "data": [{
                        "attributes": {
                            "externalSite": "thetvdb",
                            "externalId": "4165880"
                        }
                    }]
                }));
        });
        let find = server.mock(|when, then| {
            when.path("/find/4165880")
                .query_param("external_source", "tvdb_id");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [{"id": 157842, "name": "Black Summoner"}],
                    "movie_results": []
                }));
        });

        let ids = db::ExternalIds {
            kitsu: Some(42),
            ..Default::default()
        };
        assert_eq!(
            series_tmdb_id(&server, ids)
                .await
                .unwrap(),
            Some(157842)
        );
        mappings.assert();
        find.assert();
    }

    /// `None` would spend the delivery on an outage.
    #[tokio::test]
    async fn tmdb_being_unreachable_is_an_error_rather_than_no_such_series() {
        // Ids of its own throughout these tests: the response cache is keyed
        // on the url and httpmock reuses servers.
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.path("/find/tt0000503");
            then.status(503);
        });

        assert!(
            series_tmdb_id(&server, imdb_ids("tt0000503"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn an_episode_carries_ids_the_season_response_does_not() {
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.path("/tv/1438/season/1/episode/1");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 972467,
                    "name": "The Target",
                    "episode_number": 1,
                    "season_number": 1,
                    "external_ids": {
                        "imdb_id": "tt0749419",
                        "tvdb_id": 303821,
                    },
                }));
        });

        let ids = MediaResolveService::episode_external_ids(
            1438,
            1,
            1,
            &tmdb_client(&server.base_url()),
        )
        .await
        .unwrap()
        .expect("the episode exists");

        assert_eq!(
            ids.imdb
                .as_deref()
                .map(|s| s.as_str()),
            Some("tt0749419"),
            "Yamtrack matches an episode on this"
        );
        assert_eq!(ids.tvdb, Some(303821));
        assert_eq!(ids.tmdb, Some(972467));
    }

    #[tokio::test]
    async fn an_episode_tmdb_does_not_know_is_not_an_error() {
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.path("/tv/1438/season/9/episode/9");
            then.status(404)
                .json_body(serde_json::json!({ "status_code": 34 }));
        });

        assert!(
            MediaResolveService::episode_external_ids(
                1438,
                9,
                9,
                &tmdb_client(&server.base_url()),
            )
            .await
            .unwrap()
            .is_none()
        );
    }

    /// Every delivery for the same episode would otherwise re-ask, since the
    /// client caches nothing it did not get a 2xx for.
    #[tokio::test]
    async fn an_episode_tmdb_does_not_know_is_asked_for_once() {
        let server = httpmock::MockServer::start();
        let missing = server.mock(|when, then| {
            when.path("/tv/5150/season/7/episode/7");
            then.status(404)
                .json_body(serde_json::json!({ "status_code": 34 }));
        });
        let client = tmdb_client(&server.base_url());

        for _ in 0..2 {
            assert!(
                MediaResolveService::episode_external_ids(5150, 7, 7, &client)
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        assert_eq!(
            missing.hits(),
            1,
            "the 404 should be cached and not re-fetched"
        );
    }

    /// The UUID this row would be derived as, were it ingested again.
    fn derived_id(media: &db::Media) -> Uuid {
        Uuid::from(&db::MediaIdRaw {
            kind: media
                .kind
                .clone(),
            external_ids: media
                .external_ids
                .clone(),
            season: None,
            episode: None,
        })
    }

    /// A series carrying nothing but `ids`, saved and handed back.
    async fn series(ctx: &crate::AppContext, ids: db::ExternalIds) -> db::Media {
        let mut media = db::Media {
            id: Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Series,
                external_ids: ids.clone(),
                season: None,
                episode: None,
            }),
            title: "The Wire".into(),
            kind: db::MediaKind::Series,
            external_ids: ids,
            ..Default::default()
        };
        media
            .save(&ctx.db)
            .await
            .unwrap();
        media
    }

    /// The id the row is keyed on outranks tmdb in `candidate_ids`, so storing
    /// one leaves the UUID a later ingest derives untouched.
    #[tokio::test]
    async fn storing_a_series_tmdb_id_does_not_re_key_the_row() {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/find/tt7770001");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [{ "id": 7777, "name": "Show" }],
                    "movie_results": []
                }));
        });
        let (_s, guard) =
            crate::integration_test::new_test_server_with_config(crate::Config {
                database_url: Some("sqlite::memory:".into()),
                torrent_http_port: None,
                disable_dht: true,
                tmdb_base_url: tmdb.base_url(),
                ..Default::default()
            })
            .await
            .unwrap();
        let ctx = &guard.0;
        let mut media = series(
            ctx,
            db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt7770001".to_string()).ok(),
                ..Default::default()
            },
        )
        .await;
        let keyed_on = derived_id(&media);

        let client = MediaResolveService::tmdb(ctx)
            .await
            .unwrap();
        assert!(
            MediaResolveService::fill_series_tmdb(&mut media, ctx, &client)
                .await
                .unwrap()
        );

        assert_eq!(
            db::Media::get_by_id(&ctx.db, &media.id)
                .await
                .unwrap()
                .expect("still there")
                .external_ids
                .tmdb,
            Some(7777)
        );
        assert_eq!(derived_id(&media), keyed_on);
    }

    /// A server whose TMDB calls go to `mock`.
    async fn ctx_with_tmdb(
        mock: &httpmock::MockServer,
    ) -> crate::integration_test::TestGuard {
        crate::integration_test::new_test_server_with_config(crate::Config {
            database_url: Some("sqlite::memory:".into()),
            torrent_http_port: None,
            disable_dht: true,
            tmdb_base_url: mock.base_url(),
            ..Default::default()
        })
        .await
        .unwrap()
        .1
    }

    #[tokio::test]
    async fn tvdb_series_keeps_stored_identity_when_tmdb_is_added() {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/find/7770002");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [{ "id": 7778, "name": "Show" }],
                    "movie_results": []
                }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let mut media = series(
            ctx,
            db::ExternalIds {
                tvdb: Some(7770002),
                ..Default::default()
            },
        )
        .await;
        let original_id = media.id;
        let client = MediaResolveService::tmdb(ctx)
            .await
            .unwrap();
        assert!(
            MediaResolveService::fill_series_tmdb(&mut media, ctx, &client)
                .await
                .unwrap()
        );
        assert_eq!(media.id, original_id);
        let stored = db::Media::get_by_id(&ctx.db, &original_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored
                .external_ids
                .tmdb,
            Some(7778)
        );
        assert_eq!(
            stored
                .external_ids
                .tvdb,
            Some(7770002)
        );
        assert_eq!(
            db::Media::find_existing_id_by_ext(&ctx.db, &media).await,
            Some(original_id)
        );
    }

    #[tokio::test]
    async fn persist_tmdb_search_result_without_imdb_mapping() {
        let tmdb = httpmock::MockServer::start();
        let lookup = tmdb.mock(|when, then| {
            when.path("/tv/446001");
            then.status(200).json_body(serde_json::json!({
                "id": 446001, "name": "No IMDb mapping", "external_ids": {"imdb_id": null}
            }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let id =
            crate::common::stable_media_uuid(&db::MediaKind::Series, "tmdb:446001");
        ctx.store
            .save(
                id.to_string(),
                db::Media {
                    id,
                    title: "No IMDb mapping".into(),
                    kind: db::MediaKind::Series,
                    external_ids: db::ExternalIds {
                        tmdb: Some(446001),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                std::time::Duration::from_secs(60),
            );
        let media = MediaResolveService::resolve_item(id, ctx)
            .await
            .unwrap()
            .expect("TMDB-only series must persist");
        assert_eq!(media.id, id);
        assert_eq!(
            media
                .external_ids
                .tmdb,
            Some(446001)
        );
        assert!(
            media
                .external_ids
                .imdb
                .is_none()
        );
        assert!(
            db::Media::get_by_id(&ctx.db, &id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            MediaResolveService::resolve_item(id, ctx)
                .await
                .unwrap()
                .is_some()
        );
        assert!(lookup.hits() >= 1);
    }

    /// One provider needs only the episode's own ids, another the show's tmdb
    /// id, so completion runs for the series half regardless.
    #[tokio::test]
    async fn a_series_gets_its_tmdb_id_even_when_the_episode_needs_nothing() {
        let tmdb = httpmock::MockServer::start();
        let find = tmdb.mock(|when, then| {
            when.path("/find/tt7770003");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [{ "id": 7779, "name": "Show" }],
                    "movie_results": []
                }));
        });
        let episode_lookup = tmdb.mock(|when, then| {
            when.path_contains("/season/");
            then.status(200)
                .json_body(serde_json::json!({ "id": 1, "external_ids": {} }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let mut show = series(
            ctx,
            db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt7770003".to_string()).ok(),
                ..Default::default()
            },
        )
        .await;
        let mut episode = db::Media {
            id: Uuid::new_v4(),
            title: "Ep".into(),
            kind: db::MediaKind::Episode,
            parent_idx: Some(1),
            idx: Some(1),
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt7770013".to_string()).ok(),
                tvdb: Some(7770023),
                ..Default::default()
            },
            ..Default::default()
        };

        MediaResolveService::complete_episode_ids(&mut episode, &mut show, ctx)
            .await
            .unwrap();

        assert_eq!(
            show.external_ids
                .tmdb,
            Some(7779)
        );
        find.assert();
        assert_eq!(
            episode_lookup.hits(),
            0,
            "the episode already carries both ids that call would return"
        );
    }

    fn track(
        grandparent_title: Option<&str>,
        artist_name: Option<&str>,
        description: Option<&str>,
        title: &str,
    ) -> db::Media {
        db::Media {
            title: title.to_string(),
            description: description.and_then(|d| db::NonEmptyString::try_new(d).ok()),
            grandparent: grandparent_title.map(|t| db::Media::stub(Uuid::new_v4(), t)),
            external_ids: db::ExternalIds {
                artist_name: artist_name.map(String::from),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn artist_from_grandparent_stub_wins() {
        let media = track(Some("Adele"), Some("Wrong"), None, "Hello");
        assert_eq!(media.artist_name(), Some("Adele"));
    }

    #[test]
    fn artist_from_flat_name_for_playlist_imports() {
        // Playlist import: no grandparent stub, flat artist_name is the source.
        let media = track(None, Some("Adele"), None, "Hello");
        assert_eq!(media.artist_name(), Some("Adele"));
    }

    #[test]
    fn artist_from_description_prefix() {
        let media = track(None, None, Some("by Adele"), "Hello");
        assert_eq!(media.artist_name(), Some("Adele"));
    }

    #[test]
    fn empty_names_are_ignored() {
        let media = track(None, Some(""), Some("by "), "Hello");
        assert_eq!(media.artist_name(), None);
    }

    #[test]
    fn deezer_query_pins_artist_when_known() {
        let media = track(None, Some("Adele"), None, "Hello");
        assert_eq!(
            media.deezer_search_query("track"),
            "artist:\"Adele\" track:\"Hello\""
        );
    }

    #[test]
    fn deezer_query_strips_quotes_from_values() {
        let media = db::Media {
            title: "So \"Special\"".to_string(),
            external_ids: db::ExternalIds {
                artist_name: Some("A\"B".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            media.deezer_search_query("album"),
            "artist:\"AB\" album:\"So Special\""
        );
    }

    #[test]
    fn deezer_query_title_only_without_artist() {
        let media = track(None, None, None, "Hello");
        assert_eq!(media.deezer_search_query("track"), "Hello");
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

    /// Not via `resolve_imdb_from_ids`, which reaches for the real kitsu client.
    #[tokio::test]
    async fn an_anime_series_is_searched_for_by_its_kitsu_mapping() {
        let server = httpmock::MockServer::start();
        let mappings = server.mock(|when, then| {
            when.path("/anime/442/mappings");
            then.status(200)
                .json_body(serde_json::json!({
                    "data": [{
                        "attributes": {
                            "externalSite": "thetvdb",
                            "externalId": "4165880"
                        }
                    }]
                }));
        });

        assert_eq!(
            MediaResolveService::tmdb_search_key(
                &db::ExternalIds {
                    kitsu: Some(442),
                    ..Default::default()
                },
                Some(&kitsu_client(&server.base_url())),
            )
            .await,
            Some(("4165880".to_string(), "tvdb_id"))
        );
        mappings.assert();
    }

    #[tokio::test]
    async fn a_direct_imdb_id_is_searched_for_without_asking_kitsu() {
        let server = httpmock::MockServer::start();
        let mappings = server.mock(|when, then| {
            when.path("/anime/43/mappings");
            then.status(200)
                .json_body(serde_json::json!({ "data": [] }));
        });

        assert_eq!(
            MediaResolveService::tmdb_search_key(
                &db::ExternalIds {
                    imdb: db::NonEmptyString::try_new("tt0306414".to_string()).ok(),
                    kitsu: Some(43),
                    ..Default::default()
                },
                Some(&kitsu_client(&server.base_url())),
            )
            .await,
            Some(("tt0306414".to_string(), "imdb_id"))
        );
        assert_eq!(mappings.hits(), 0, "kitsu was never needed");
    }

    #[test]
    fn a_find_that_matched_nothing_is_a_miss() {
        assert!(find_matched_nothing(
            &sdks::tmdb::FindByIdResponse::default()
        ));
    }

    #[test]
    fn a_find_that_matched_the_other_kind_is_not_a_miss() {
        assert!(!find_matched_nothing(&sdks::tmdb::FindByIdResponse {
            movie_results: vec![sdks::tmdb::Movie::default()],
            tv_results: vec![],
            ..Default::default()
        }));
    }

    fn episode_known_by(
        external_ids: Option<sdks::tmdb::ExternalIds>,
    ) -> Option<sdks::tmdb::Episode> {
        Some(sdks::tmdb::Episode {
            id: 972467,
            external_ids,
            ..Default::default()
        })
    }

    /// The 404 is not the only shape of "not indexed yet": TMDB answers for a
    /// new episode long before it carries the ids a tracker matches on.
    #[test]
    fn an_episode_answered_for_but_not_identified_is_a_miss() {
        assert!(episode_ids_missing(&None));
        assert!(episode_ids_missing(&episode_known_by(None)));
        assert!(episode_ids_missing(&episode_known_by(Some(
            sdks::tmdb::ExternalIds::default()
        ))));
        assert!(
            episode_ids_missing(&episode_known_by(Some(sdks::tmdb::ExternalIds {
                imdb_id: Some(String::new()),
                tvdb_id: None,
            }))),
            "TMDB writes an unknown imdb id as an empty string"
        );
    }

    #[test]
    fn an_episode_with_either_id_earns_the_full_day() {
        assert!(!episode_ids_missing(&episode_known_by(Some(
            sdks::tmdb::ExternalIds {
                imdb_id: Some("tt0749419".to_string()),
                tvdb_id: None,
            }
        ))));
        assert!(!episode_ids_missing(&episode_known_by(Some(
            sdks::tmdb::ExternalIds {
                imdb_id: None,
                tvdb_id: Some(303821),
            }
        ))));
    }

    /// Three call sites used to walk to the series themselves and disagreed
    /// on how. These pin what the one they share now does.
    mod stored_series_tmdb_id {
        use super::*;
        use crate::integration_test::new_test_server;

        /// A series' id has to be the one its external ids hash to, which
        /// `Media::save` enforces.
        async fn seed(
            ctx: &AppContext,
            series_tmdb: Option<i64>,
            season_tmdb: Option<i64>,
        ) -> (db::Media, db::Media) {
            let external_ids = db::ExternalIds {
                tmdb: series_tmdb,
                imdb: db::NonEmptyString::try_new("tt0306414".to_string()).ok(),
                ..Default::default()
            };
            let mut series = db::Media {
                id: uuid::Uuid::from(&db::MediaIdRaw {
                    kind: db::MediaKind::Series,
                    external_ids: external_ids.clone(),
                    season: None,
                    episode: None,
                }),
                title: "The Wire".into(),
                kind: db::MediaKind::Series,
                external_ids,
                ..Default::default()
            };
            series
                .save(&ctx.db)
                .await
                .unwrap();

            let mut season = db::Media {
                title: "Season 1".into(),
                kind: db::MediaKind::Season,
                parent_id: Some(series.id),
                grandparent_id: Some(series.id),
                idx: Some(1),
                external_ids: db::ExternalIds {
                    tmdb: season_tmdb,
                    ..Default::default()
                },
                ..Default::default()
            };
            season
                .save(&ctx.db)
                .await
                .unwrap();
            (series, season)
        }

        #[tokio::test]
        async fn an_episode_walks_up_its_grandparent_id() {
            let (_s, guard) = new_test_server()
                .await
                .unwrap();
            let ctx = &guard.0;
            let (series, season) = seed(ctx, Some(1438), None).await;
            let episode = db::Media {
                kind: db::MediaKind::Episode,
                parent_id: Some(season.id),
                grandparent_id: Some(series.id),
                ..Default::default()
            };

            assert_eq!(
                MediaResolveService::stored_series_tmdb_id(&episode, ctx)
                    .await
                    .unwrap(),
                Some(1438)
            );
        }

        /// The filter is all that stands between a corrupt `grandparent_id`
        /// and a season's own tmdb id being spent as the series'.
        #[tokio::test]
        async fn a_grandparent_that_is_not_a_series_is_ignored() {
            let (_s, guard) = new_test_server()
                .await
                .unwrap();
            let ctx = &guard.0;
            let (_series, season) = seed(ctx, Some(1438), Some(9999)).await;
            let episode = db::Media {
                kind: db::MediaKind::Episode,
                grandparent_id: Some(season.id),
                ..Default::default()
            };

            assert_eq!(
                MediaResolveService::stored_series_tmdb_id(&episode, ctx)
                    .await
                    .unwrap(),
                None
            );
        }

        /// Seasons link to the series via `parent_id`, not `grandparent_id`.
        #[tokio::test]
        async fn a_season_reaches_its_series_via_parent_id() {
            let (_s, guard) = new_test_server()
                .await
                .unwrap();
            let ctx = &guard.0;
            let (series, _season) = seed(ctx, Some(1438), None).await;
            let season = db::Media {
                kind: db::MediaKind::Season,
                parent_id: Some(series.id),
                grandparent_id: None,
                ..Default::default()
            };

            assert_eq!(
                MediaResolveService::stored_series_tmdb_id(&season, ctx)
                    .await
                    .unwrap(),
                Some(1438)
            );
        }

        /// A caller that ran `preload_parents` pays for no query here.
        #[tokio::test]
        async fn a_preloaded_grandparent_wins() {
            let (_s, guard) = new_test_server()
                .await
                .unwrap();
            let ctx = &guard.0;
            let (series, season) = seed(ctx, Some(1438), None).await;
            let episode = db::Media {
                kind: db::MediaKind::Episode,
                parent_id: Some(season.id),
                grandparent_id: Some(series.id),
                grandparent: Some(std::sync::Arc::new(db::Media {
                    kind: db::MediaKind::Series,
                    external_ids: db::ExternalIds {
                        tmdb: Some(4242),
                        ..Default::default()
                    },
                    ..Default::default()
                })),
                ..Default::default()
            };

            assert_eq!(
                MediaResolveService::stored_series_tmdb_id(&episode, ctx)
                    .await
                    .unwrap(),
                Some(4242)
            );
        }

        /// A corrupt `grandparent_id` reaches the preloaded branch too.
        #[tokio::test]
        async fn a_preloaded_grandparent_that_is_not_a_series_is_ignored() {
            let (_s, guard) = new_test_server()
                .await
                .unwrap();
            let ctx = &guard.0;
            let (_series, season) = seed(ctx, Some(1438), Some(9999)).await;
            let episode = db::Media {
                kind: db::MediaKind::Episode,
                grandparent_id: Some(season.id),
                grandparent: Some(std::sync::Arc::new(db::Media {
                    kind: db::MediaKind::Season,
                    external_ids: db::ExternalIds {
                        tmdb: Some(4242),
                        ..Default::default()
                    },
                    ..Default::default()
                })),
                ..Default::default()
            };

            assert_eq!(
                MediaResolveService::stored_series_tmdb_id(&episode, ctx)
                    .await
                    .unwrap(),
                None
            );
        }
    }

    /// The addon caches the same two paths for six minutes, and the response
    /// cache is keyed on the url, so an id lookup must not ask for its url.
    #[test]
    fn id_lookups_do_not_share_the_addon_s_metadata_url() {
        use remux_sdks::Endpoint;

        for (ids, meta) in [
            (
                series_ids_endpoint(1438).query(),
                sdks::tmdb::SeriesEndpoint::new(1438, None).query(),
            ),
            (
                movie_ids_endpoint(949).query(),
                sdks::tmdb::MovieEndpoint::new(949, None).query(),
            ),
        ] {
            assert_ne!(ids, meta);
            assert!(
                ids.contains(&("append_to_response".into(), "external_ids".into()))
            );
        }
    }

    /// `deezer_artist` is one such id.
    #[tokio::test]
    async fn ids_tmdb_cannot_search_on_produce_no_key() {
        assert!(
            MediaResolveService::tmdb_search_key(
                &db::ExternalIds {
                    deezer_artist: Some(7),
                    ..Default::default()
                },
                None,
            )
            .await
            .is_none()
        );
    }

    #[tokio::test]
    async fn resolve_imdb_from_ids_tvdb_black_summoner() {
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.path("/find/416588")
                .query_param("external_source", "tvdb_id");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [{"id": 157842, "name": "Black Summoner"}],
                    "movie_results": []
                }));
        });
        mock_tv_series(&server, 157842, "tt21249100");

        let ids = db::ExternalIds {
            tvdb: Some(416588),
            ..Default::default()
        };
        let result = MediaResolveService::resolve_imdb_from_ids(
            &ids,
            true,
            &tmdb_client(&server.base_url()),
        )
        .await;
        assert_eq!(
            result
                .as_deref()
                .map(|s| s.as_str()),
            Some("tt21249100"),
            "Black Summoner tvdbid-416588"
        );
    }

    #[tokio::test]
    async fn resolve_imdb_from_ids_tvdb_bleach() {
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.path("/find/74796")
                .query_param("external_source", "tvdb_id");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [{"id": 30984, "name": "Bleach"}],
                    "movie_results": []
                }));
        });
        mock_tv_series(&server, 30984, "tt0434665");

        let ids = db::ExternalIds {
            tvdb: Some(74796),
            ..Default::default()
        };
        let result = MediaResolveService::resolve_imdb_from_ids(
            &ids,
            true,
            &tmdb_client(&server.base_url()),
        )
        .await;
        assert_eq!(
            result
                .as_deref()
                .map(|s| s.as_str()),
            Some("tt0434665"),
            "Bleach tvdbid-74796"
        );
    }

    #[tokio::test]
    async fn resolve_imdb_from_ids_tvdb_blood_c() {
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.path("/find/249864")
                .query_param("external_source", "tvdb_id");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [{"id": 43270, "name": "Blood-C"}],
                    "movie_results": []
                }));
        });
        mock_tv_series(&server, 43270, "tt1890725");

        let ids = db::ExternalIds {
            tvdb: Some(249864),
            ..Default::default()
        };
        let result = MediaResolveService::resolve_imdb_from_ids(
            &ids,
            true,
            &tmdb_client(&server.base_url()),
        )
        .await;
        assert_eq!(
            result
                .as_deref()
                .map(|s| s.as_str()),
            Some("tt1890725"),
            "Blood-C tvdbid-249864"
        );
    }

    fn stable_id(kind: &db::MediaKind, id: &str) -> Uuid {
        crate::common::stable_media_uuid(kind, id)
    }

    /// Search-result shape from `track_to_result`: stable Track UUID with
    /// parent album / grandparent artist links, not yet persisted.
    fn search_track(
        deezer_track: i64,
        deezer_album: i64,
        deezer_artist: i64,
    ) -> db::Media {
        let track_id = stable_id(&db::MediaKind::Track, &deezer_track.to_string());
        let album_id = stable_id(&db::MediaKind::Album, &deezer_album.to_string());
        let artist_id = stable_id(&db::MediaKind::Artist, &deezer_artist.to_string());
        let mut media = db::Media {
            id: track_id,
            title: "What's Up Danger".to_string(),
            kind: db::MediaKind::Track,
            parent_id: Some(album_id),
            grandparent_id: Some(artist_id),
            external_ids: db::ExternalIds {
                deezer_track: Some(deezer_track),
                deezer_album: Some(deezer_album),
                deezer_artist: Some(deezer_artist),
                ..Default::default()
            },
            ..Default::default()
        };
        media.parent = Some(db::Media::stub(
            album_id,
            "Spider-Man: Into the Spider-Verse",
        ));
        media.grandparent = Some(db::Media::stub(artist_id, "Blackway"));
        media
    }

    #[test]
    fn album_root_for_track_builds_stable_album_stub() {
        let artist_id = stable_id(&db::MediaKind::Artist, "7741572");
        let media = search_track(602456542, 81457652, 7741572);
        let album = MediaResolveService::album_root_for_track(&media, artist_id)
            .expect("album root built for track with deezer_album");
        assert_eq!(album.id, stable_id(&db::MediaKind::Album, "81457652"));
        assert_eq!(album.kind, db::MediaKind::Album);
        assert_eq!(album.grandparent_id, Some(artist_id));
        assert_eq!(
            album
                .external_ids
                .deezer_album,
            Some(81457652)
        );
        assert_eq!(
            album
                .external_ids
                .deezer_artist,
            Some(7741572)
        );
        assert_eq!(album.title, "Spider-Man: Into the Spider-Verse");
    }

    #[test]
    fn album_root_for_track_falls_back_to_album_title_ext_id() {
        let artist_id = stable_id(&db::MediaKind::Artist, "7741572");
        let mut media = search_track(10, 100, 7741572);
        media.parent = None;
        media
            .external_ids
            .album_title = Some("Album A".to_string());
        let album =
            MediaResolveService::album_root_for_track(&media, artist_id).unwrap();
        assert_eq!(album.title, "Album A");
    }

    #[test]
    fn album_root_for_track_requires_deezer_album() {
        let artist_id = stable_id(&db::MediaKind::Artist, "7741572");
        let mut media = search_track(10, 100, 7741572);
        media
            .external_ids
            .deezer_album = None;
        assert!(MediaResolveService::album_root_for_track(&media, artist_id).is_none());
    }

    #[tokio::test]
    async fn track_click_resolves_to_track_not_artist() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        // VA-soundtrack track: absent from the artist's own discography.
        let media = search_track(602456542, 81457652, 7741572);
        let track_id = media.id;
        let album_id = stable_id(&db::MediaKind::Album, "81457652");
        let artist_id = stable_id(&db::MediaKind::Artist, "7741572");
        ctx.store
            .save(
                track_id.to_string(),
                media,
                std::time::Duration::from_secs(60),
            );

        let resolved = MediaResolveService::resolve_item(track_id, ctx)
            .await
            .unwrap()
            .expect("clicked track resolves");
        assert_eq!(resolved.id, track_id);
        assert_eq!(resolved.kind, db::MediaKind::Track);

        // Artist and album rows exist so navigation works.
        assert!(
            db::Media::get_by_id(&ctx.db, &artist_id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            db::Media::get_by_id(&ctx.db, &album_id)
                .await
                .unwrap()
                .is_some()
        );

        // Retry stays on the track (DB fast path, no artist alias).
        let again = MediaResolveService::resolve_item(track_id, ctx)
            .await
            .unwrap()
            .expect("track resolves on retry");
        assert_eq!(again.id, track_id);
        assert_eq!(again.kind, db::MediaKind::Track);
    }

    #[tokio::test]
    async fn track_click_with_synced_artist_still_resolves_to_track() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        // Artist already in the DB, but this track was never persisted.
        let artist_id = stable_id(&db::MediaKind::Artist, "7741572");
        let artist = db::Media {
            id: artist_id,
            title: "Blackway".to_string(),
            kind: db::MediaKind::Artist,
            external_ids: db::ExternalIds {
                deezer_artist: Some(7741572),
                ..Default::default()
            },
            ..Default::default()
        };
        db::Media::upsert(&ctx.db, &[artist])
            .await
            .unwrap();

        let media = search_track(623716672, 85606892, 7741572);
        let track_id = media.id;
        ctx.store
            .save(
                track_id.to_string(),
                media,
                std::time::Duration::from_secs(60),
            );

        let resolved = MediaResolveService::resolve_item(track_id, ctx)
            .await
            .unwrap()
            .expect("clicked track resolves");
        assert_eq!(resolved.id, track_id);
        assert_eq!(resolved.kind, db::MediaKind::Track);
    }

    #[tokio::test]
    async fn album_click_resolves_to_album_not_artist() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let artist_id = stable_id(&db::MediaKind::Artist, "7741572");
        let album_id = stable_id(&db::MediaKind::Album, "81457652");
        let mut album = db::Media {
            id: album_id,
            title: "Spider-Man: Into the Spider-Verse".to_string(),
            kind: db::MediaKind::Album,
            grandparent_id: Some(artist_id),
            external_ids: db::ExternalIds {
                deezer_album: Some(81457652),
                deezer_artist: Some(7741572),
                ..Default::default()
            },
            ..Default::default()
        };
        album.grandparent = Some(db::Media::stub(artist_id, "Blackway"));
        ctx.store
            .save(
                album_id.to_string(),
                album,
                std::time::Duration::from_secs(60),
            );

        let resolved = MediaResolveService::resolve_item(album_id, ctx)
            .await
            .unwrap()
            .expect("clicked album resolves");
        assert_eq!(resolved.id, album_id);
        assert_eq!(resolved.kind, db::MediaKind::Album);
        // The artist row exists so the album has a browsable parent.
        assert!(
            db::Media::get_by_id(&ctx.db, &artist_id)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn resolve_external_ids_fills_tmdb_and_tvdb_from_imdb_alone() {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/find/tt0306414")
                .query_param("external_source", "imdb_id");
            then.status(200)
                .json_body(serde_json::json!({
                    "tv_results": [{ "id": 1438, "name": "The Wire" }],
                    "movie_results": []
                }));
        });
        tmdb.mock(|when, then| {
            when.path("/tv/1438");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 1438,
                    "name": "The Wire",
                    "external_ids": { "imdb_id": "tt0306414", "tvdb_id": 79126 }
                }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let mut media = series(
            ctx,
            db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt0306414").ok(),
                ..Default::default()
            },
        )
        .await;

        MediaResolveService::resolve_external_ids(&mut media, ctx, false).await;

        assert_eq!(
            media
                .external_ids
                .tmdb,
            Some(1438)
        );
        assert_eq!(
            media
                .external_ids
                .tvdb,
            Some(79126)
        );
        assert_eq!(
            media
                .external_ids
                .imdb
                .map(|s| s.to_string()),
            Some("tt0306414".to_string())
        );
    }

    #[tokio::test]
    async fn resolve_external_ids_is_a_noop_when_nothing_is_missing() {
        // No mocks registered at all — any request would fail the test by
        // connection refused, proving no network call is made when every id
        // this kind cares about is already present.
        let tmdb = httpmock::MockServer::start();
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let mut media = series(
            ctx,
            db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt0306414").ok(),
                tmdb: Some(1438),
                tvdb: Some(79126),
                kitsu: Some(1),
                ..Default::default()
            },
        )
        .await;
        let before = media
            .external_ids
            .clone();

        MediaResolveService::resolve_external_ids(&mut media, ctx, false).await;

        assert_eq!(media.external_ids, before);
    }

    #[tokio::test]
    async fn resolve_external_ids_fills_missing_episode_ids() {
        let tmdb = httpmock::MockServer::start();
        let request = tmdb.mock(|when, then| {
            when.path("/tv/1438/season/1/episode/1");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 972467,
                    "name": "The Target",
                    "episode_number": 1,
                    "season_number": 1,
                    "external_ids": {
                        "imdb_id": "tt0749419",
                        "tvdb_id": 303821,
                    },
                }));
        });
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let mut episode = db::Media {
            title: "The Target".into(),
            kind: db::MediaKind::Episode,
            parent_idx: Some(1),
            idx: Some(1),
            grandparent: Some(std::sync::Arc::new(db::Media {
                title: "The Wire".into(),
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    tmdb: Some(1438),
                    ..Default::default()
                },
                ..Default::default()
            })),
            ..Default::default()
        };

        MediaResolveService::resolve_external_ids(&mut episode, ctx, false).await;

        assert_eq!(request.hits(), 1);
        assert_eq!(
            episode
                .external_ids
                .tmdb,
            Some(972467)
        );
        assert_eq!(
            episode
                .external_ids
                .imdb
                .as_deref()
                .map(String::as_str),
            Some("tt0749419")
        );
        assert_eq!(
            episode
                .external_ids
                .tvdb,
            Some(303821)
        );
    }
}
