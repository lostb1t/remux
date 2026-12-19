use crate::ids::UserId;
use std::collections::HashMap;

use axum::{Json, extract::State, response::IntoResponse};
use axum_extra::extract::Query;
use remux_macros::{get, query};
use uuid::Uuid;

use crate::{
    AppState, api, db,
    db::{auth, media::push_release_date_filter},
    services::resolve::ResolvedItem,
};
use axum_anyhow::ApiResult as Result;

use super::items::get_items;

pub fn livetv_view_id() -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, b"remux-livetv-view")
}

pub fn livetv_view_item() -> api::BaseItemDto {
    api::BaseItemDto {
        id: livetv_view_id(),
        name: Some("Live TV".to_string()),
        server_id: crate::common::server_id(),
        type_: api::MediaType::UserView,
        collection_type: Some(api::CollectionType::Livetv),
        is_folder: true,
        ..Default::default()
    }
}

#[get("/shows/{id}/seasons")]
pub async fn shows_seasons(
    State(state): State<AppState>,
    session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    ResolvedItem(item): ResolvedItem,
    Query(sq): Query<api::SeasonsQuery>,
) -> Result<impl IntoResponse> {
    let mut q = api::GetItemsQuery::from(sq);
    q.parent_id = Some(item.id);
    q.include_item_types = Some(vec![api::MediaType::Season]);
    q.sort_by
        .get_or_insert_with(|| vec![api::ItemSortBy::IndexNumber]);
    q.sort_order
        .get_or_insert_with(|| vec![api::SortOrder::Ascending]);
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

const EPISODES_MAX_STREAM_ENRICH: usize = 50;
const EPISODES_STREAM_FETCH_CONCURRENCY: usize = 4;
const EPISODES_STREAM_FETCH_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(5);
const EPISODES_STREAM_FETCH_TOTAL_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(10);

#[derive(Clone, Copy)]
struct EpisodeStreamEnrichOptions {
    max_enrich: usize,
    per_episode_timeout: std::time::Duration,
    total_deadline: std::time::Duration,
}

impl Default for EpisodeStreamEnrichOptions {
    fn default() -> Self {
        Self {
            max_enrich: EPISODES_MAX_STREAM_ENRICH,
            per_episode_timeout: EPISODES_STREAM_FETCH_TIMEOUT,
            total_deadline: EPISODES_STREAM_FETCH_TOTAL_DEADLINE,
        }
    }
}

async fn enrich_episodes_with_streams(
    state: AppState,
    user: &db::User,
    device: &auth::Device,
    mut episodes: Vec<api::BaseItemDto>,
    fields: Option<&[api::ItemFields]>,
    options: EpisodeStreamEnrichOptions,
) -> Vec<api::BaseItemDto> {
    use futures::stream::{self, StreamExt};

    let tail = if episodes.len() > options.max_enrich {
        episodes.split_off(options.max_enrich)
    } else {
        Vec::new()
    };
    let deadline = tokio::time::Instant::now() + options.total_deadline;

    let mut enriched: Vec<api::BaseItemDto> = stream::iter(episodes)
        .map(|fallback| {
            let state = state.clone();
            async move {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return fallback;
                }
                match tokio::time::timeout(
                    options
                        .per_episode_timeout
                        .min(remaining),
                    super::items::item_for_user(
                        state,
                        user,
                        device,
                        fallback.id,
                        fields,
                        true,
                    ),
                )
                .await
                {
                    Ok(Ok(Some(enriched))) => enriched,
                    Ok(Ok(None)) => {
                        tracing::debug!(
                            episode_id = %fallback.id,
                            "episode stream enrichment returned None; falling back to DB item"
                        );
                        fallback
                    }
                    Ok(Err(err)) => {
                        tracing::debug!(
                            episode_id = %fallback.id,
                            error = ?err,
                            "episode stream enrichment failed; falling back to DB item"
                        );
                        fallback
                    }
                    Err(_) => {
                        tracing::debug!(
                            episode_id = %fallback.id,
                            "episode stream enrichment timed out; falling back to DB item"
                        );
                        fallback
                    }
                }
            }
        })
        .buffered(EPISODES_STREAM_FETCH_CONCURRENCY)
        .collect()
        .await;
    enriched.extend(tail);
    enriched
}

#[get("/shows/{id}/episodes")]
pub async fn shows_episodes(
    State(state): State<AppState>,
    session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    ResolvedItem(item): ResolvedItem,
    Query(eq): Query<api::EpisodesQuery>,
) -> Result<impl IntoResponse> {
    let mut q = api::GetItemsQuery::from(eq);
    // Filter episodes directly so seasons without release dates (notably specials)
    // do not disappear during a season-item lookup.
    if q.season_id
        .is_none()
    {
        q.parent_index_number = q
            .parent_index_number
            .or(q.season);
        // Some Jellyfin clients accidentally pass the season ID as the show ID in the path.
        // If season_id is given, it's sufficient on its own (maps to parent_id in get_items),
        // so skip setting series_id to avoid filtering by the wrong ID.
        q.series_id = Some(item.id);
    }
    q.include_item_types = Some(vec![api::MediaType::Episode]);
    q.sort_by
        .get_or_insert_with(|| {
            vec![
                api::ItemSortBy::ParentIndexNumber,
                api::ItemSortBy::IndexNumber,
            ]
        });
    q.sort_order
        .get_or_insert_with(|| vec![api::SortOrder::Ascending]);
    if let Some(start_id) = q
        .start_item_id
        .take()
    {
        // Android TV queues the episodes from the one it holds, which is the
        // picked version's id after a version pick: start at its episode.
        let start_id = crate::services::MediaResolveService::playable_item_id(
            &state.ctx,
            UserId(user.id),
            start_id,
        )
        .await;
        if q.start_index
            .is_none()
        {
            let mut all_q = q.clone();
            all_q.limit = None;
            all_q.start_index = None;
            let all = get_items(state.clone(), &user, &session.device, all_q, false)
                .await?
                .with_client_patches()
                .build(
                    &state
                        .ctx
                        .db,
                )
                .await;
            if let Some(pos) = all
                .items
                .iter()
                .position(|i| i.id == start_id)
            {
                q.start_index = Some(pos as u32);
            }
        }
    }
    let want_episode_streams = q
        .fields
        .as_deref()
        .is_some_and(|fields| fields.contains(&api::ItemFields::MediaSources))
        && !session
            .device
            .jellyfin_client()
            .hide_sources();
    let items = if want_episode_streams {
        let base = get_items(state.clone(), &user, &session.device, q.clone(), true)
            .await?
            .build(
                &state
                    .ctx
                    .db,
            )
            .await;
        let enriched = enrich_episodes_with_streams(
            state.clone(),
            &user,
            &session.device,
            base.items,
            q.fields
                .as_deref(),
            EpisodeStreamEnrichOptions::default(),
        )
        .await;
        super::items::ItemsQueryResultBuilder::with_dtos(
            &user,
            &session.device,
            enriched,
            base.total_count,
        )
        .with_fields(
            q.fields
                .clone(),
        )
        .with_permissions()
        .with_client_patches()
        .build(
            &state
                .ctx
                .db,
        )
        .await
    } else {
        get_items(state.clone(), &user, &session.device, q.clone(), true)
            .await?
            .with_permissions()
            .with_client_patches()
            .build(
                &state
                    .ctx
                    .db,
            )
            .await
    };

    Ok(Json(serde_json::json!({
        "Items": items.serialized_items(),
        "TotalRecordCount": items.total_count,
        "StartIndex": q.start_index.unwrap_or_default(),
    })))
}

#[get("/shows/nextup")]
pub async fn shows_nextup(
    State(state): State<AppState>,
    session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Query(nq): Query<api::NextUpQuery>,
) -> Result<impl IntoResponse> {
    let q = api::GetItemsQuery::from(nq);
    // Home-screen call: no seriesId — return one next-up episode per in-progress series.
    // When the unified setting is on, this feed is folded into Continue
    // Watching instead — but only for this seriesId-less aggregate call; a
    // per-series lookup (e.g. a client's "Next Episode" button) must still
    // resolve normally regardless of the setting.
    if q.series_id
        .is_none()
    {
        if db::Settings::get_config_or_default(
            &state
                .ctx
                .db,
        )
        .await
        .enable_next_up_in_continue_watching
        .unwrap_or(false)
        {
            return Ok(Json(api::BaseItemDtoQueryResult {
                start_index: q
                    .start_index
                    .unwrap_or(0),
                ..Default::default()
            })
            .into_response());
        }
        return shows_nextup_all(state, &user, &session.device, q)
            .await
            .map(IntoResponse::into_response);
    }
    let grandparent_id = q
        .series_id
        .unwrap();

    let disable_first = q
        .disable_first_episode
        .unwrap_or(false);
    let enable_resumable = q
        .enable_resumable
        .unwrap_or(true);
    let user_id = user.id;

    let server_config = db::Settings::get_config_or_default(
        &state
            .ctx
            .db,
    )
    .await;
    let release_threshold = server_config.release_date_threshold();

    // All released episodes for the series in watch order (season asc, episode asc)
    let mut ep_qb =
        sqlx::QueryBuilder::new("SELECT * FROM media WHERE grandparent_id = ");
    ep_qb
        .push_bind(grandparent_id)
        .push(" AND kind = 'episode'");
    if let Some(t) = release_threshold {
        push_release_date_filter(&mut ep_qb, "media", t, true);
    }
    ep_qb.push(" ORDER BY COALESCE(parent_idx, 9999) ASC, COALESCE(idx, 9999) ASC");
    let episodes: Vec<db::Media> = ep_qb
        .build_query_as()
        .fetch_all(
            &state
                .ctx
                .db,
        )
        .await?;

    if episodes.is_empty() {
        return Ok(Json(api::BaseItemDtoQueryResult::default()).into_response());
    }

    let media_ids: Vec<Uuid> = episodes
        .iter()
        .map(|e| e.id)
        .collect();

    let states: HashMap<Uuid, db::UserMediaState> = if media_ids.is_empty() {
        HashMap::new()
    } else {
        db::UserMediaState::get_by_filter(
            &state
                .ctx
                .db,
            &db::UserMediaStateFilter {
                user_id: Some(user_id),
                media_id: Some(media_ids),
                ..Default::default()
            },
        )
        .await?
        .records
        .into_iter()
        .map(|s| (s.media_id, s))
        .collect()
    };

    let state_for =
        |e: &db::Media| -> Option<&db::UserMediaState> { states.get(&e.id) };

    // Never resurrect an old unfinished episode after the user has watched a
    // later one. Stale partials from previous sessions must not roll Next Up
    // backwards (for example, Friends S4E1 when S4E18 was already watched).
    let last_played_pos = episodes
        .iter()
        .rposition(|e| state_for(e).is_some_and(|s| s.play_count > 0));
    let first_after_played = last_played_pos.map_or(0, |pos| pos + 1);
    let mut next_ep = if enable_resumable {
        episodes
            .iter()
            .skip(first_after_played)
            .find(|e| {
                state_for(e)
                    .is_some_and(|s| s.play_count == 0 && s.playback_position > 0)
            })
    } else {
        None
    };

    if next_ep.is_none() {
        next_ep = if let Some(pos) = last_played_pos {
            episodes
                .get(pos + 1..)
                .and_then(|rest| {
                    rest.iter()
                        .find(|e| {
                            e.parent_idx
                                .is_none_or(|s| s > 0)
                        })
                })
        } else if !disable_first {
            episodes
                .iter()
                .find(|e| {
                    e.parent_idx
                        .is_none_or(|s| s > 0)
                })
        } else {
            None
        };
    }

    let Some(ep) = next_ep else {
        return Ok(Json(api::BaseItemDtoQueryResult::default()).into_response());
    };

    let mut enriched = vec![ep.clone()];
    db::Media::preload_parents(
        &state
            .ctx
            .db,
        &mut enriched,
    )
    .await;
    let mut ep = enriched.remove(0);
    ep.images = db::MediaImage::get_for_media(
        &state
            .ctx
            .db,
        &ep.id,
    )
    .await
    .unwrap_or_default();

    let translations = user
        .translations(
            &state
                .ctx
                .db,
            [&ep],
        )
        .await;
    let mut item = api::db_media_to_item(ep.clone(), false, &translations);
    if let Some(s) = state_for(&ep) {
        item.user_data = Some(api::db_state_to_dto(s.clone(), &ep));
    }

    Ok(Json(api::BaseItemDtoQueryResult {
        items: vec![item],
        total_record_count: 1,
        start_index: 0,
        ..Default::default()
    })
    .into_response())
}

/// Select the next episode per started series, with its release-aware sort key.
pub(crate) async fn next_up_candidates(
    state: &AppState,
    user_id: Uuid,
    q: &api::GetItemsQuery,
) -> Result<Vec<(db::Media, chrono::DateTime<chrono::Utc>)>> {
    let enable_resumable = q
        .enable_resumable
        .unwrap_or(true);
    let date_cutoff = q
        .next_up_date_cutoff
        .as_deref()
        .unwrap_or("1970-01-01 00:00:00");
    let server_config = db::Settings::get_config_or_default(
        &state
            .ctx
            .db,
    )
    .await;
    let release_threshold = server_config.release_date_threshold();

    // Inner UNION selects last_played_at/played_at directly from idx_ums_user_play_state
    // (covering) so no second join to user_media_state is needed. UNION ALL is safe
    // because the two legs are mutually exclusive (play_count > 0 vs play_count = 0).
    // CROSS JOIN pins SQLite to start from the small active set and then PK-lookup
    // media rows, avoiding a slow scan over the full episode index.
    // No series-count LIMIT here — we apply the page limit to the final episode list
    // (matching Jellyfin's approach: consider all active series, paginate results).
    let active_series: Vec<(Uuid, Option<chrono::NaiveDateTime>)> = sqlx::query_as(
        "SELECT m.grandparent_id, \
                MAX(COALESCE(active.last_played_at, active.played_at, '1970-01-01 00:00:00')) AS last_activity \
         FROM ( \
           SELECT media_id, last_played_at, played_at \
           FROM user_media_state WHERE user_id = ? AND play_count > 0 \
           UNION ALL \
           SELECT media_id, last_played_at, played_at \
           FROM user_media_state WHERE user_id = ? AND play_count = 0 AND playback_position > 0 \
         ) AS active \
         CROSS JOIN media m ON m.id = active.media_id \
         WHERE m.kind = 'episode' \
         AND m.grandparent_id IS NOT NULL \
         GROUP BY m.grandparent_id \
         HAVING last_activity >= ? \
         ORDER BY last_activity DESC",
    )
    .bind(user_id)
    .bind(user_id)
    .bind(&date_cutoff)
    .fetch_all(&state.ctx.db)
    .await?;

    if active_series.is_empty() {
        return Ok(Vec::new());
    }

    let mut series_ids: Vec<Uuid> = Vec::with_capacity(active_series.len());
    let mut series_last_activity: HashMap<Uuid, chrono::NaiveDateTime> =
        HashMap::with_capacity(active_series.len());
    for (id, last_activity) in active_series {
        series_ids.push(id);
        if let Some(ts) = last_activity {
            series_last_activity.insert(id, ts);
        }
    }

    let mut ep_qb =
        sqlx::QueryBuilder::new("SELECT * FROM media WHERE grandparent_id IN (");
    {
        let mut sep = ep_qb.separated(", ");
        for id in &series_ids {
            sep.push_bind(id);
        }
    }
    ep_qb.push(") AND kind = 'episode'");
    if let Some(t) = release_threshold {
        push_release_date_filter(&mut ep_qb, "media", t, true);
    }
    ep_qb.push(
        " ORDER BY grandparent_id, COALESCE(parent_idx, 9999) ASC, COALESCE(idx, 9999) ASC",
    );
    let all_episodes: Vec<db::Media> = ep_qb
        .build_query_as()
        .fetch_all(
            &state
                .ctx
                .db,
        )
        .await?;

    let all_ep_ids: Vec<Uuid> = all_episodes
        .iter()
        .map(|e| e.id)
        .collect();
    let mut states_map: HashMap<Uuid, db::UserMediaState> = HashMap::new();
    for chunk in all_ep_ids.chunks(900) {
        let mut s_qb =
            sqlx::QueryBuilder::new("SELECT * FROM user_media_state WHERE user_id = ");
        s_qb.push_bind(user_id);
        s_qb.push(" AND media_id IN (");
        let mut sep = s_qb.separated(", ");
        for id in chunk {
            sep.push_bind(id);
        }
        s_qb.push(")");
        let chunk_states: Vec<db::UserMediaState> = s_qb
            .build_query_as()
            .fetch_all(
                &state
                    .ctx
                    .db,
            )
            .await?;
        states_map.extend(
            chunk_states
                .into_iter()
                .map(|s| (s.media_id, s)),
        );
    }

    // Group episodes by grandparent_id (order within each group preserved from query).
    let mut episodes_by_series: HashMap<Uuid, Vec<db::Media>> = HashMap::new();
    for ep in all_episodes {
        if let Some(gid) = ep.grandparent_id {
            episodes_by_series
                .entry(gid)
                .or_default()
                .push(ep);
        }
    }

    // Find the next episode per series in memory — same logic as the single-series path.
    let mut next_eps: Vec<db::Media> = Vec::new();
    for series_id in &series_ids {
        let Some(episodes) = episodes_by_series.get(series_id) else {
            continue;
        };

        let state_for = |e: &db::Media| states_map.get(&e.id);

        // Start searching for resumable episodes after the furthest *watched*
        // episode. A stale older partial must not win just because it occurs
        // first in season order.
        let last_played_pos = episodes
            .iter()
            .rposition(|e| state_for(e).is_some_and(|s| s.play_count > 0));
        let first_after_played = last_played_pos.map_or(0, |pos| pos + 1);
        let mut next_ep = if enable_resumable {
            episodes
                .iter()
                .skip(first_after_played)
                .find(|e| {
                    state_for(e)
                        .is_some_and(|s| s.play_count == 0 && s.playback_position > 0)
                })
        } else {
            None
        };
        if next_ep.is_none() {
            if let Some(pos) = last_played_pos {
                let candidate = episodes
                    .get(pos + 1..)
                    .and_then(|rest| {
                        rest.iter()
                            .find(|e| {
                                e.parent_idx
                                    .is_none_or(|s| s > 0)
                            })
                    });
                next_ep = if !enable_resumable {
                    candidate.filter(|e| {
                        !state_for(e).is_some_and(|s| s.playback_position > 0)
                    })
                } else {
                    candidate
                };
            }
        }

        if let Some(ep) = next_ep {
            next_eps.push(ep.clone());
        }
    }

    if next_eps.is_empty() {
        return Ok(Vec::new());
    }

    // Compute the effective activity once per episode (if next ep released
    // more recently than the user's last watch, the release date becomes the
    // effective key so fresh episodes surface first), then sort and build
    // candidates from that same precomputed value instead of recomputing it
    // per comparison and again afterward.
    let epoch = chrono::NaiveDateTime::parse_from_str(
        "1970-01-01 00:00:00",
        "%Y-%m-%d %H:%M:%S",
    )
    .unwrap();
    let mut next_eps: Vec<(db::Media, chrono::NaiveDateTime)> = next_eps
        .into_iter()
        .map(|ep| {
            let release = ep
                .digital_released_at
                .or(ep.released_at)
                .unwrap_or(epoch);
            let activity = ep
                .grandparent_id
                .and_then(|gid| {
                    series_last_activity
                        .get(&gid)
                        .copied()
                })
                .unwrap_or(epoch);
            let effective = release.max(activity);
            (ep, effective)
        })
        .collect();
    next_eps.sort_by(|(_, a), (_, b)| b.cmp(a));

    Ok(next_eps
        .into_iter()
        .map(|(media, activity)| (media, activity.and_utc()))
        .collect())
}

async fn shows_nextup_all(
    state: AppState,
    user: &db::User,
    device: &auth::Device,
    q: api::GetItemsQuery,
) -> Result<Json<serde_json::Value>> {
    let candidates = next_up_candidates(&state, user.id, &q).await?;
    if candidates.is_empty() {
        return Ok(Json(serde_json::json!({
            "Items": [],
            "TotalRecordCount": 0,
            "StartIndex": q.start_index.unwrap_or_default(),
        })));
    }
    let order: HashMap<Uuid, usize> = candidates
        .iter()
        .enumerate()
        .map(|(index, (media, _))| (media.id, index))
        .collect();
    let mut query = q.clone();
    query.ids = Some(
        candidates
            .into_iter()
            .map(|(media, _)| media.id)
            .collect(),
    );
    query.include_item_types = Some(vec![api::MediaType::Episode]);
    query.strict_item_filters = true;
    query.start_index = None;
    query.limit = Some(order.len() as u32);
    let mut items = get_items(state.clone(), user, device, query, false)
        .await?
        .with_permissions()
        .with_client_patches()
        .build(
            &state
                .ctx
                .db,
        )
        .await
        .items;
    items.sort_by_key(|item| order[&item.id]);
    let total = items.len() as i64;
    let items: Vec<_> = items
        .into_iter()
        .skip(
            q.start_index
                .unwrap_or(0) as usize,
        )
        .take(
            q.limit
                .unwrap_or(u32::MAX) as usize,
        )
        .collect();
    Ok(Json(serde_json::json!({
        "Items": super::items::serialize_item_list(&items, q.fields.as_deref()),
        "TotalRecordCount": total,
        "StartIndex": q.start_index.unwrap_or_default(),
    })))
}

/// Upcoming episodes sorted by premiere date, soonest first.
/// The digital_released_before filter is intentionally skipped so episodes
/// that have aired but are not yet digitally available are included.
#[get("/shows/upcoming")]
pub async fn shows_upcoming(
    State(state): State<AppState>,
    auth::TargetUser(user): auth::TargetUser,
    Query(q): Query<api::GetItemsQuery>,
) -> Result<impl IntoResponse> {
    let user_id = user.id;

    // Use the current instant so episodes stored at midnight UTC cannot fill the
    // page after they have already aired. Jellyfin's date-only grace period is
    // useful for a normal-sized library, but this server can contain thousands
    // of same-day entries whose timestamps are all midnight.
    let now = chrono::Utc::now().naive_utc();

    // Resolve the ParentId if provided. Clients often send the TV library view UUID
    // (a Collection/Folder). We map it to the right filter field:
    //   Manual collection → fetch series via media_relations (role='collection') → grandparent_ids
    //   Series            → grandparent_id
    //   Season            → parent_id
    //   not in DB (virtual view UUID) → no filter
    let mut episode_parent_id: Option<uuid::Uuid> = None;
    let mut episode_grandparent_id: Option<uuid::Uuid> = None;
    let mut episode_grandparent_ids: Option<Vec<uuid::Uuid>> = None;
    if let Some(pid) = q.parent_id {
        use crate::services::resolve::MediaResolveService;
        if let Some(parent) = MediaResolveService::resolve_item(pid, &state.ctx).await?
        {
            match parent.kind {
                db::MediaKind::Series => episode_grandparent_id = Some(parent.id),
                db::MediaKind::Season => episode_parent_id = Some(parent.id),
                _ => {
                    // Collection/Folder: get the series it contains and scope episodes to those.
                    let series = db::MediaRelation::get_collection_items(
                        &state
                            .ctx
                            .db,
                        &parent.id,
                    )
                    .await?;
                    let ids: Vec<uuid::Uuid> = series
                        .into_iter()
                        .map(|s| s.right_media_id)
                        .collect();
                    if !ids.is_empty() {
                        episode_grandparent_ids = Some(ids);
                    }
                }
            }
        }
    }

    let policy = user
        .policy
        .as_ref();
    let result = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &db::MediaFilter {
            kind: Some(vec![db::MediaKind::Episode]),
            parent_id: episode_parent_id,
            grandparent_id: episode_grandparent_id,
            grandparent_ids: episode_grandparent_ids,
            released_after: Some(now),
            digital_released_before: None,
            limit: q.limit,
            offset: q.start_index,
            include_user_state: true,
            user_id: Some(user_id),
            sort_by: vec![api::ItemSortBy::PremiereDate],
            sort_order: vec![api::SortOrder::Ascending],
            total_count: q
                .enable_total_record_count
                .unwrap_or(true),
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
            max_parental_rating: policy.and_then(|p| p.max_parental_rating),
            blocked_tags: policy
                .map(|p| {
                    p.blocked_tags
                        .clone()
                })
                .filter(|v| !v.is_empty()),
            allowed_tags: policy
                .map(|p| {
                    p.allowed_tags
                        .clone()
                })
                .filter(|v| !v.is_empty()),
            policy_filter: policy
                .and_then(|p| {
                    p.filter_rules
                        .as_ref()
                })
                .cloned(),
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
        "Items": super::items::serialize_item_list(&items, q.fields.as_deref()),
        "TotalRecordCount": result.total_count,
        "StartIndex": q.start_index.unwrap_or_default(),
    })))
}

// --------------------------------------------------------------------------
// GET /shows/recommendations
// --------------------------------------------------------------------------

#[query]
#[derive(Debug, Default)]
pub struct GetShowRecommendationsQuery {
    pub parent_id: Option<Uuid>,
    pub category_limit: Option<u32>,
    pub item_limit: Option<u32>,
}

#[get("/shows/recommendations")]
pub async fn shows_recommendations(
    State(state): State<AppState>,
    auth::TargetUser(user): auth::TargetUser,
    Query(q): Query<GetShowRecommendationsQuery>,
) -> Result<impl IntoResponse> {
    let categories = super::movies::build_recommendations(
        &state
            .ctx
            .db,
        user.id,
        q.parent_id,
        db::MediaKind::Series,
        q.category_limit
            .unwrap_or(5) as usize,
        q.item_limit
            .unwrap_or(8),
        user.metadata_language(
            &state
                .ctx
                .db,
        )
        .await
        .as_ref(),
    )
    .await?;
    Ok(Json(categories))
}

#[cfg(test)]
pub(crate) mod test {
    use super::*;
    use chrono::{NaiveDate, NaiveDateTime};
    use sqlx::SqlitePool;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn spawn_stub_stream_addon(
        delay: std::time::Duration,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        use axum::{Json, Router, extract::Path, routing::get};

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_state = calls.clone();

        let app = Router::new()
            .route(
                "/manifest.json",
                get(|| async {
                    Json(serde_json::json!({
                        "id": "test.stub.episodes",
                        "version": "1.0.0",
                        "name": "Stub Episode Addon",
                        "description": "Stub",
                        "resources": ["stream"],
                        "types": ["series"],
                        "idPrefixes": ["tt"],
                        "catalogs": []
                    }))
                }),
            )
            .route(
                "/stream/series/{id}",
                get(move |Path(id): Path<String>| {
                    let calls = calls_state.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        let ep_tag = id.trim_end_matches(".json");
                        Json(serde_json::json!({
                            "streams": [{
                                "name": "Stub",
                                "title": format!("1080p {ep_tag}"),
                                "url": format!("http://127.0.0.1:9/video/{ep_tag}.mkv")
                            }]
                        }))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .unwrap();
        });
        (format!("http://{addr}/manifest.json"), calls, handle)
    }

    async fn register_stub_addon(ctx: &crate::AppContext, manifest_url: &str) {
        let now = chrono::Utc::now().naive_utc();
        crate::addons::Addon {
            id: uuid::Uuid::new_v4(),
            name: "Stub Episode Addon".to_string(),
            preset: crate::addons::AddonPresetRef {
                kind: "stremio".to_string(),
                config: serde_json::json!({ "manifest_url": manifest_url }).into(),
            },
            resources: vec![remux_sdks::stremio::ResourceType::Stream],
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
        }
        .insert(&ctx.db)
        .await
        .unwrap();
        ctx.addons
            .reload(&ctx.db, &ctx.config)
            .await
            .unwrap();
    }

    async fn seed_series_with_episodes(
        db: &SqlitePool,
        episode_count: i64,
    ) -> (db::Media, Vec<db::Media>) {
        let now = chrono::Utc::now().naive_utc();
        let past = now - chrono::Duration::days(30);
        let mut series = db::Media {
            title: "Episode Streams Show".to_string(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: Some(
                    db::NonEmptyString::try_new("tt4920001".to_string()).unwrap(),
                ),
                tmdb: Some(4920001),
                ..Default::default()
            },
            created_at: past,
            updated_at: past,
            released_at: Some(past),
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        let mut season = db::Media {
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            parent_id: Some(series.id),
            grandparent_id: Some(series.id),
            idx: Some(1),
            created_at: past,
            updated_at: past,
            ..Default::default()
        };
        season
            .save(db)
            .await
            .unwrap();

        let mut episodes = Vec::with_capacity(episode_count as usize);
        for idx in 1..=episode_count {
            let mut ep = db::Media {
                title: format!("Episode {idx}"),
                kind: db::MediaKind::Episode,
                parent_id: Some(season.id),
                grandparent_id: Some(series.id),
                idx: Some(idx),
                parent_idx: Some(1),
                created_at: past,
                updated_at: past,
                released_at: Some(past),
                ..Default::default()
            };
            ep.save(db)
                .await
                .unwrap();
            episodes.push(ep);
        }
        (series, episodes)
    }

    #[tokio::test]
    async fn shows_episodes_loads_streams_only_when_media_sources_requested() {
        let (server, ctx, token) =
            crate::integration_test::authenticated_server().await;
        let auth = crate::integration_test::auth_header_with_token(&token);
        let (manifest_url, calls, _handle) =
            spawn_stub_stream_addon(std::time::Duration::ZERO).await;
        register_stub_addon(&ctx.0, &manifest_url).await;
        let (series, episodes) = seed_series_with_episodes(
            &ctx.0
                .db,
            2,
        )
        .await;

        // Without Fields=MediaSources: 0 addon calls.
        let resp_no_sources = server
            .get(&format!(
                "/shows/{}/episodes",
                series
                    .id
                    .simple()
            ))
            .add_header(
                http::header::AUTHORIZATION,
                http::HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp_no_sources.assert_status_ok();
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // With Fields=MediaSources: 1 fetch per episode, order preserved, MediaSources populated.
        let resp_with_sources = server
            .get(&format!(
                "/shows/{}/episodes?Fields=MediaSources",
                series
                    .id
                    .simple()
            ))
            .add_header(
                http::header::AUTHORIZATION,
                http::HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp_with_sources.assert_status_ok();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let body: serde_json::Value = resp_with_sources.json();
        let items = body["Items"]
            .as_array()
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0]["Id"],
            episodes[0]
                .id
                .simple()
                .to_string()
        );
        assert_eq!(
            items[1]["Id"],
            episodes[1]
                .id
                .simple()
                .to_string()
        );
        assert!(
            !items[0]["MediaSources"]
                .as_array()
                .unwrap()
                .is_empty(),
            "first episode must have MediaSources"
        );
        assert!(
            !items[1]["MediaSources"]
                .as_array()
                .unwrap()
                .is_empty(),
            "second episode must have MediaSources"
        );
    }

    #[tokio::test]
    async fn shows_episodes_media_sources_keeps_all_episodes_and_caps_enrichment() {
        let (server, ctx, token) =
            crate::integration_test::authenticated_server().await;
        let auth = crate::integration_test::auth_header_with_token(&token);
        let (manifest_url, calls, _handle) =
            spawn_stub_stream_addon(std::time::Duration::ZERO).await;
        register_stub_addon(&ctx.0, &manifest_url).await;
        let (series, _episodes) = seed_series_with_episodes(
            &ctx.0
                .db,
            55,
        )
        .await;

        let resp = server
            .get(&format!(
                "/shows/{}/episodes?Fields=MediaSources",
                series
                    .id
                    .simple()
            ))
            .add_header(
                http::header::AUTHORIZATION,
                http::HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(body["TotalRecordCount"], 55);
        assert_eq!(
            body["Items"]
                .as_array()
                .unwrap()
                .len(),
            55
        );
        let fetched = calls.load(Ordering::SeqCst);
        assert!(
            fetched > 0 && fetched <= 50,
            "expected 1..=50 addon calls, got {fetched}"
        );
    }

    #[tokio::test]
    async fn shows_episodes_stream_timeout_falls_back_to_db_item() {
        let (_server, ctx, _token) =
            crate::integration_test::authenticated_server().await;
        let (manifest_url, calls, _handle) =
            spawn_stub_stream_addon(std::time::Duration::from_secs(2)).await;
        register_stub_addon(&ctx.0, &manifest_url).await;
        let (_series, episodes) = seed_series_with_episodes(
            &ctx.0
                .db,
            1,
        )
        .await;

        let user = db::User::get_by_username(
            &ctx.0
                .db,
            "test",
        )
        .await
        .unwrap()
        .unwrap();
        let device = auth::Device::default();
        let tasks = crate::tasks::TaskService::new(
            ctx.0
                .clone(),
        )
        .await
        .unwrap();
        let state = AppState {
            ctx: ctx
                .0
                .clone(),
            tasks,
        };
        let dto =
            api::db_media_to_item(episodes[0].clone(), false, &Default::default());
        let fallback_id = dto.id;

        let start = std::time::Instant::now();
        let result = enrich_episodes_with_streams(
            state,
            &user,
            &device,
            vec![dto],
            Some(&[api::ItemFields::MediaSources]),
            EpisodeStreamEnrichOptions {
                max_enrich: 50,
                per_episode_timeout: std::time::Duration::from_millis(150),
                total_deadline: std::time::Duration::from_millis(300),
            },
        )
        .await;
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, fallback_id);
    }

    async fn test_db() -> SqlitePool {
        let db = db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        db::migrate(&db)
            .await
            .unwrap();
        db
    }

    pub(crate) async fn insert_series_with_episodes(
        db: &SqlitePool,
        series_title: &str,
        episode_titles: &[&str],
    ) -> (db::Media, Vec<db::Media>) {
        let imdb = db::NonEmptyString::try_new(format!(
            "tt{}",
            series_title
                .bytes()
                .fold(0_u32, |acc, byte| acc
                    .wrapping_mul(31)
                    .wrapping_add(byte as u32))
        ))
        .unwrap();
        let mut series = db::Media {
            id: Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: Some(imdb.clone()),
                    ..Default::default()
                },
                season: None,
                episode: None,
            }),
            title: series_title.to_string(),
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
            &format!("{}:1", series.id),
        );
        let mut season = db::Media {
            id: season_id,
            title: format!("{series_title} Season 1"),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(1),
            ..Default::default()
        };
        season
            .save(db)
            .await
            .unwrap();

        let mut episodes = Vec::with_capacity(episode_titles.len());
        for (idx, title) in episode_titles
            .iter()
            .enumerate()
        {
            let ep_num = idx as i64 + 1;
            let mut episode = db::Media {
                id: crate::common::stable_media_uuid(
                    &db::MediaKind::Episode,
                    &format!("{}:{ep_num}", season_id),
                ),
                title: (*title).to_string(),
                kind: db::MediaKind::Episode,
                grandparent_id: Some(series.id),
                parent_id: Some(season.id),
                parent_idx: Some(1),
                idx: Some(ep_num),
                digital_released_at: Some(
                    NaiveDate::from_ymd_opt(2020, 1, 1)
                        .unwrap()
                        .and_hms_opt(0, 0, 0)
                        .unwrap(),
                ),
                ..Default::default()
            };
            episode
                .save(db)
                .await
                .unwrap();
            episodes.push(episode);
        }

        (series, episodes)
    }

    async fn insert_user(db: &SqlitePool, username: &str) -> db::User {
        let mut user = db::User {
            username: username.to_string(),
            password_hash: "test"
                .to_string()
                .into(),
            ..Default::default()
        };
        user.save(db)
            .await
            .unwrap();
        user
    }

    pub(crate) async fn insert_state(
        db: &SqlitePool,
        user_id: Uuid,
        media_id: Uuid,
        play_count: i64,
        playback_position: i64,
        played_at: Option<NaiveDateTime>,
        last_played_at: Option<NaiveDateTime>,
    ) {
        sqlx::query(
            r#"
            INSERT INTO user_media_state (
                user_id,
                media_id,
                media_raw,
                stream_id,
                favorite,
                play_count,
                played_at,
                playback_position,
                last_played_at,
                subtitle_idx,
                audio_idx
            )
            VALUES (?1, ?2, NULL, NULL, 0, ?3, ?4, ?5, ?6, NULL, NULL)
            ON CONFLICT(user_id, media_id)
            DO UPDATE SET
                play_count = excluded.play_count,
                played_at = excluded.played_at,
                playback_position = excluded.playback_position,
                last_played_at = excluded.last_played_at
            "#,
        )
        .bind(user_id)
        .bind(media_id)
        .bind(play_count)
        .bind(played_at)
        .bind(playback_position)
        .bind(last_played_at)
        .execute(db)
        .await
        .unwrap();
    }

    async fn active_series_ids(
        db: &SqlitePool,
        user_id: Uuid,
        cutoff: Option<&str>,
    ) -> Vec<Uuid> {
        let date_cutoff = cutoff
            .map(api::normalize_next_up_date_cutoff)
            .transpose()
            .unwrap()
            .unwrap_or_else(|| "1970-01-01 00:00:00".to_string());
        let active_series: Vec<(Uuid,)> = sqlx::query_as(
            "SELECT m.grandparent_id \
             FROM ( \
               SELECT media_id, last_played_at, played_at \
               FROM user_media_state WHERE user_id = ? AND play_count > 0 \
               UNION ALL \
               SELECT media_id, last_played_at, played_at \
               FROM user_media_state WHERE user_id = ? AND play_count = 0 AND playback_position > 0 \
             ) AS active \
             JOIN media m ON m.id = active.media_id \
             WHERE m.kind = 'episode' \
             AND m.grandparent_id IS NOT NULL \
             GROUP BY m.grandparent_id \
             HAVING MAX(COALESCE(active.last_played_at, active.played_at)) >= ? \
             ORDER BY MAX(COALESCE(active.last_played_at, active.played_at)) DESC \
             LIMIT ?",
        )
        .bind(user_id)
        .bind(user_id)
        .bind(&date_cutoff)
        .bind(50_i64)
        .fetch_all(db)
        .await
        .unwrap();

        active_series
            .into_iter()
            .map(|(id,)| id)
            .collect()
    }

    #[tokio::test]
    async fn shows_nextup_orders_by_last_played_desc() {
        let db = test_db().await;
        let user = insert_user(&db, "test").await;

        let (series_a, episodes_a) = insert_series_with_episodes(
            &db,
            "Series A",
            &["A Episode 1", "A Episode 2"],
        )
        .await;
        let (series_b, episodes_b) = insert_series_with_episodes(
            &db,
            "Series B",
            &["B Episode 1", "B Episode 2"],
        )
        .await;

        insert_state(
            &db,
            user.id,
            episodes_a[0].id,
            1,
            0,
            Some(
                NaiveDate::from_ymd_opt(2026, 6, 16)
                    .unwrap()
                    .and_hms_opt(8, 0, 0)
                    .unwrap(),
            ),
            Some(
                NaiveDate::from_ymd_opt(2026, 6, 16)
                    .unwrap()
                    .and_hms_opt(8, 0, 0)
                    .unwrap(),
            ),
        )
        .await;
        insert_state(
            &db,
            user.id,
            episodes_b[0].id,
            1,
            0,
            Some(
                NaiveDate::from_ymd_opt(2026, 6, 17)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            ),
            Some(
                NaiveDate::from_ymd_opt(2026, 6, 17)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            ),
        )
        .await;

        assert_eq!(
            active_series_ids(&db, user.id, None).await,
            vec![series_b.id, series_a.id],
        );
    }

    #[tokio::test]
    async fn shows_nextup_accepts_rfc3339_cutoff() {
        let db = test_db().await;
        let user = insert_user(&db, "test").await;

        let (_series_old, old_episodes) = insert_series_with_episodes(
            &db,
            "Old Series",
            &["Old Episode 1", "Old Episode 2"],
        )
        .await;
        let (new_series, new_episodes) = insert_series_with_episodes(
            &db,
            "New Series",
            &["New Episode 1", "New Episode 2"],
        )
        .await;

        insert_state(
            &db,
            user.id,
            old_episodes[0].id,
            1,
            0,
            Some(
                NaiveDate::from_ymd_opt(2026, 6, 17)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            ),
            Some(
                NaiveDate::from_ymd_opt(2026, 6, 17)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            ),
        )
        .await;
        insert_state(
            &db,
            user.id,
            new_episodes[0].id,
            1,
            0,
            Some(
                NaiveDate::from_ymd_opt(2026, 6, 18)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            ),
            Some(
                NaiveDate::from_ymd_opt(2026, 6, 18)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            ),
        )
        .await;

        assert_eq!(
            active_series_ids(&db, user.id, Some("2026-06-17T23:00:00Z")).await,
            vec![new_series.id],
        );
    }

    #[tokio::test]
    async fn shows_nextup_falls_back_to_played_at_when_last_played_at_is_null() {
        let db = test_db().await;
        let user = insert_user(&db, "test").await;

        let (legacy_series, legacy_episodes) = insert_series_with_episodes(
            &db,
            "Legacy Series",
            &["Legacy Episode 1", "Legacy Episode 2"],
        )
        .await;
        let (_newer_series, newer_episodes) = insert_series_with_episodes(
            &db,
            "Newer Series",
            &["Newer Episode 1", "Newer Episode 2"],
        )
        .await;

        insert_state(
            &db,
            user.id,
            legacy_episodes[0].id,
            1,
            0,
            Some(
                NaiveDate::from_ymd_opt(2026, 6, 18)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            ),
            None,
        )
        .await;
        insert_state(
            &db,
            user.id,
            newer_episodes[0].id,
            1,
            0,
            Some(
                NaiveDate::from_ymd_opt(2026, 6, 17)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            ),
            Some(
                NaiveDate::from_ymd_opt(2026, 6, 17)
                    .unwrap()
                    .and_hms_opt(12, 0, 0)
                    .unwrap(),
            ),
        )
        .await;

        assert_eq!(
            active_series_ids(&db, user.id, Some("2026-06-18")).await,
            vec![legacy_series.id],
        );
    }

    /// Android TV queues episodes with `startItemId` set to the item it holds,
    /// which is the picked version's id after a version pick. The queue must
    /// start at that version's episode, not at the first episode.
    #[tokio::test]
    async fn episodes_start_at_the_episode_of_a_picked_version() {
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let (series, eps) = insert_series_with_episodes(
            db,
            "Series Version Queue",
            &["Ep 1", "Ep 2", "Ep 3"],
        )
        .await;
        let mut version = db::Media {
            title: "Ep2.1080p.mkv".to_string(),
            kind: db::MediaKind::Stream,
            parent_id: Some(eps[1].id),
            ..Default::default()
        };
        version
            .save(db)
            .await
            .unwrap();

        let resp = server
            .get(&format!(
                "/shows/{}/episodes?startItemId={}",
                series.id, version.id
            ))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let ids: Vec<&str> = body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                i["Id"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        let simple = |m: &db::Media| {
            m.id.simple()
                .to_string()
        };
        assert_eq!(ids, vec![simple(&eps[1]), simple(&eps[2])]);
    }

    #[tokio::test]
    async fn shows_nextup_new_episode_bubbles_to_top() {
        // Series A: user watched finale 3 months ago; next ep released yesterday → should surface first.
        // Series B: user watched last week; next ep has no release date → stays in normal position.
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use chrono::{Duration, Utc};
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let now = Utc::now().naive_utc();

        // Series A — finished 3 months ago, new ep released yesterday
        let (series_a, mut eps_a) =
            insert_series_with_episodes(db, "Series A Bubble", &["A Ep 1", "A Ep 2"])
                .await;

        // Series B — watched last week, no release date on next ep
        let (series_b, eps_b) =
            insert_series_with_episodes(db, "Series B Bubble", &["B Ep 1", "B Ep 2"])
                .await;

        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        // Mark A E1 played 3 months ago
        insert_state(
            db,
            user.id,
            eps_a[0].id,
            1,
            0,
            Some(now - Duration::days(90)),
            Some(now - Duration::days(90)),
        )
        .await;
        // Set A E2 (next ep) digital_released_at to yesterday
        eps_a[1].digital_released_at = Some(now - Duration::days(1));
        eps_a[1]
            .save(db)
            .await
            .unwrap();

        // Mark B E1 played last week
        insert_state(
            db,
            user.id,
            eps_b[0].id,
            1,
            0,
            Some(now - Duration::days(7)),
            Some(now - Duration::days(7)),
        )
        .await;
        // Clear release date on B E2 so effective key falls back to last_activity
        let mut ep_b2 = eps_b[1].clone();
        ep_b2.digital_released_at = None;
        ep_b2.released_at = None;
        ep_b2
            .save(db)
            .await
            .unwrap();

        let resp = server
            .get("/shows/nextup")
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

        let id_strs: Vec<&str> = items
            .iter()
            .map(|i| {
                i["Id"]
                    .as_str()
                    .unwrap()
            })
            .collect();

        let ep_a2_str = eps_a[1]
            .id
            .simple()
            .to_string();
        let ep_b2_str = ep_b2
            .id
            .simple()
            .to_string();

        let pos_a = id_strs
            .iter()
            .position(|&s| s == ep_a2_str);
        let pos_b = id_strs
            .iter()
            .position(|&s| s == ep_b2_str);

        assert!(pos_a.is_some(), "Series A next ep missing from NextUp");
        assert!(pos_b.is_some(), "Series B next ep missing from NextUp");
        assert!(
            pos_a < pos_b,
            "Series A (new ep released yesterday) should appear before Series B (watched last week), \
             got pos_a={pos_a:?} pos_b={pos_b:?}. series_a={}, series_b={}",
            series_a.id,
            series_b.id,
        );
    }

    // -----------------------------------------------------------------------
    // Integration tests: full HTTP handler (requires test server + real auth)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn nextup_returns_episode_after_last_played_default_enable_resumable() {
        // Reproduces the "NextUp returns no results but should" bug.
        // A user has fully watched episode 1 of a series. NextUp (with the
        // default EnableResumable=true) must return episode 2.
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use chrono::Utc;
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let now = Utc::now().naive_utc();

        let (series, episodes) =
            insert_series_with_episodes(db, "TestSeries", &["Ep1", "Ep2", "Ep3"]).await;

        // Identify the authed user so we can insert state for them.
        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        // Episode 1 was fully watched.
        insert_state(
            db,
            user.id,
            episodes[0].id,
            1, // play_count = 1
            0, // position = 0 (reset after completion)
            Some(now),
            Some(now),
        )
        .await;

        // Default path: no EnableResumable param → defaults to true.
        let resp = server
            .get("/shows/nextup")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        let body: serde_json::Value = resp.json();
        let items = body["Items"]
            .as_array()
            .unwrap();

        // Must return exactly one item: episode 2 of this series.
        assert_eq!(items.len(), 1, "NextUp should return episode 2");
        assert_eq!(
            items[0]["Id"]
                .as_str()
                .unwrap(),
            episodes[1]
                .id
                .simple()
                .to_string(),
            "NextUp should return episode 2, not {:?}",
            items[0]["Name"]
        );

        // Sanity-check: the series UUID should be reachable via the result.
        let _ = series.id;
    }

    #[tokio::test]
    async fn nextup_enable_resumable_false_returns_episode_after_last_played() {
        // Companion to the above: explicit EnableResumable=false must also find
        // episode 2 after episode 1 is played.
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use chrono::Utc;
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let now = Utc::now().naive_utc();

        let (_series, episodes) =
            insert_series_with_episodes(db, "TestSeries2", &["Ep1", "Ep2", "Ep3"])
                .await;

        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        insert_state(db, user.id, episodes[0].id, 1, 0, Some(now), Some(now)).await;

        let resp = server
            .get("/shows/nextup?EnableResumable=false")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        let body: serde_json::Value = resp.json();
        let items = body["Items"]
            .as_array()
            .unwrap();

        assert_eq!(
            items.len(),
            1,
            "NextUp (EnableResumable=false) should return episode 2"
        );
        assert_eq!(
            items[0]["Id"]
                .as_str()
                .unwrap(),
            episodes[1]
                .id
                .simple()
                .to_string(),
        );
    }

    #[tokio::test]
    async fn nextup_skips_stale_partials_before_furthest_watched_episode() {
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use chrono::{Duration, Utc};
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();
        let (series, episodes) = insert_series_with_episodes(
            db,
            "FriendsContinueWatchingRegression",
            &["S4E1", "S4E9", "S4E14", "S4E16", "S4E18", "S4E19"],
        )
        .await;
        let old = Utc::now().naive_utc() - Duration::days(11);
        let recent = Utc::now().naive_utc();
        insert_state(db, user.id, episodes[0].id, 0, 201, None, Some(old)).await;
        insert_state(db, user.id, episodes[1].id, 0, 800, None, Some(old)).await;
        insert_state(
            db,
            user.id,
            episodes[3].id,
            1,
            0,
            Some(recent),
            Some(recent),
        )
        .await;
        insert_state(
            db,
            user.id,
            episodes[4].id,
            1,
            0,
            Some(recent),
            Some(recent),
        )
        .await;

        for path in [
            "/shows/nextup".to_string(),
            "/shows/nextup?EnableResumable=false".to_string(),
            format!("/shows/nextup?SeriesId={}", series.id),
            format!("/shows/nextup?SeriesId={}&EnableResumable=false", series.id),
        ] {
            let resp = server
                .get(&path)
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .await;
            let body: serde_json::Value = resp.json();
            let items = body["Items"]
                .as_array()
                .unwrap();
            assert_eq!(items.len(), 1, "{path}: expected one Next Up episode");
            assert_eq!(
                items[0]["Id"]
                    .as_str()
                    .unwrap(),
                episodes[5]
                    .id
                    .simple()
                    .to_string(),
                "{path}: stale S4E1/S4E9 must not beat S4E19"
            );
        }
    }

    #[tokio::test]
    async fn nextup_in_progress_episode_returned_when_enable_resumable_true() {
        // When the user has only started (not completed) episode 1 and
        // EnableResumable=true (default), NextUp should return episode 1.
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use chrono::Utc;
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let now = Utc::now().naive_utc();

        let (_series, episodes) =
            insert_series_with_episodes(db, "TestSeries3", &["Ep1", "Ep2"]).await;

        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        // Episode 1 is in-progress (started but not completed).
        insert_state(
            db,
            user.id,
            episodes[0].id,
            0,    // play_count = 0 (not finished)
            1800, // position = 30 min in
            None,
            Some(now),
        )
        .await;

        let resp = server
            .get("/shows/nextup")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        let body: serde_json::Value = resp.json();
        let items = body["Items"]
            .as_array()
            .unwrap();

        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0]["Id"]
                .as_str()
                .unwrap(),
            episodes[0]
                .id
                .simple()
                .to_string(),
            "In-progress episode 1 should be returned as NextUp when EnableResumable=true"
        );
    }

    #[tokio::test]
    async fn nextup_with_null_play_dates_still_returns_results() {
        // Reproduces the core bug: play state imported from Jellyfin may have
        // play_count=1 but both played_at and last_played_at as NULL (Jellyfin
        // doesn't always export LastPlayedDate). The active_series SQL query uses
        // HAVING MAX(COALESCE(last_played_at, played_at)) >= ?, and NULL >= ?
        // is always false in SQLite, so those series are silently dropped.
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let (_series, episodes) =
            insert_series_with_episodes(db, "NullDateSeries", &["Ep1", "Ep2", "Ep3"])
                .await;

        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        // Episode 1 played but with NULL dates (e.g. imported from Jellyfin without LastPlayedDate).
        insert_state(
            db,
            user.id,
            episodes[0].id,
            1,    // play_count = 1
            0,    // position = 0
            None, // played_at = NULL
            None, // last_played_at = NULL
        )
        .await;

        let resp = server
            .get("/shows/nextup")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        let body: serde_json::Value = resp.json();
        let items = body["Items"]
            .as_array()
            .unwrap();

        // Should return episode 2 — the null dates must not silently drop the series.
        assert_eq!(
            items.len(),
            1,
            "NextUp must return results even when play dates are NULL (Jellyfin import case)"
        );
        assert_eq!(
            items[0]["Id"]
                .as_str()
                .unwrap(),
            episodes[1]
                .id
                .simple()
                .to_string()
        );
    }

    #[tokio::test]
    async fn nextup_skips_unreleased_episodes_when_release_date_filter_enabled() {
        // Regression for #35: episodes with a future digital_released_at must not
        // appear in Next Up even when the user has finished everything released so far.
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use chrono::Utc;
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        // Enable the release-date filter with a 0-day buffer (strict: only past/today).
        let cfg = api::ServerConfiguration {
            filter_by_digital_release_date: true,
            digital_release_buffer_days: 0,
            ..Default::default()
        };
        db::Settings::set_config(db, &cfg)
            .await
            .unwrap();

        let now = Utc::now().naive_utc();
        let future = now + chrono::Duration::days(30);

        let mut series = db::Media {
            id: uuid::Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new("tt9999991".to_string()).ok(),
                    ..Default::default()
                },
                season: None,
                episode: None,
            }),
            title: "FutureSeries".to_string(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt9999991".to_string()).ok(),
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
            &format!("{}:1", series.id),
        );
        let mut season = db::Media {
            id: season_id,
            title: "FutureSeries Season 1".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(1),
            ..Default::default()
        };
        season
            .save(db)
            .await
            .unwrap();

        // Ep1: already released and played.
        let mut ep1 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Episode,
                &format!("{}:1", season_id),
            ),
            title: "Ep1".to_string(),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(season.id),
            parent_idx: Some(1),
            idx: Some(1),
            digital_released_at: Some(now - chrono::Duration::days(7)),
            ..Default::default()
        };
        ep1.save(db)
            .await
            .unwrap();

        // Ep2: not yet released — must be hidden from Next Up.
        let mut ep2 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Episode,
                &format!("{}:2", season_id),
            ),
            title: "Ep2 (unreleased)".to_string(),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(season.id),
            parent_idx: Some(1),
            idx: Some(2),
            digital_released_at: Some(future),
            ..Default::default()
        };
        ep2.save(db)
            .await
            .unwrap();

        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        insert_state(db, user.id, ep1.id, 1, 0, Some(now), Some(now)).await;

        let resp = server
            .get("/shows/nextup")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        let body: serde_json::Value = resp.json();
        let items = body["Items"]
            .as_array()
            .unwrap();

        assert_eq!(
            items.len(),
            0,
            "NextUp must not return unreleased episode Ep2; got: {:?}",
            items
        );
    }

    /// An episode with no air date (`digital_released_at = NULL`, `released_at = NULL`)
    /// must not appear in Next Up for its series. Anime series on TVDB often have upcoming
    /// seasons with no scheduled air date. Currently fails because `push_episode_date_filter`
    /// falls back to `'1900-01-01'` for NULL dates, treating them as already released.
    #[tokio::test]
    async fn nextup_excludes_null_air_date_episode() {
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use chrono::Utc;
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let now = Utc::now().naive_utc();

        let mut series = db::Media {
            id: uuid::Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new("tt_null_nup_001".to_string())
                        .ok(),
                    ..Default::default()
                },
                season: None,
                episode: None,
            }),
            title: "NullDateNextUpSeries".to_string(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt_null_nup_001".to_string()).ok(),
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
            &format!("{}:1", series.id),
        );
        let mut season = db::Media {
            id: season_id,
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(1),
            ..Default::default()
        };
        season
            .save(db)
            .await
            .unwrap();

        // ep1: released and played
        let mut ep1 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Episode,
                &format!("{}:1", season_id),
            ),
            title: "Ep1".to_string(),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(season.id),
            parent_idx: Some(1),
            idx: Some(1),
            digital_released_at: Some(now - chrono::Duration::days(7)),
            ..Default::default()
        };
        ep1.save(db)
            .await
            .unwrap();

        // ep2: no air date — upcoming anime episode with no scheduled release
        let mut ep2 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Episode,
                &format!("{}:2", season_id),
            ),
            title: "Ep2 (no air date)".to_string(),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(season.id),
            parent_idx: Some(1),
            idx: Some(2),
            digital_released_at: None,
            released_at: None,
            ..Default::default()
        };
        ep2.save(db)
            .await
            .unwrap();

        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        // Mark ep1 as fully watched.
        insert_state(db, user.id, ep1.id, 1, 0, Some(now), Some(now)).await;

        // Query series-scoped Next Up — ep2 must not appear (NULL date = unreleased).
        let resp = server
            .get(&format!("/shows/nextup?SeriesId={}", series.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        let body: serde_json::Value = resp.json();
        let items = body["Items"]
            .as_array()
            .unwrap();

        assert_eq!(
            items.len(),
            0,
            "null-date episode must not appear in Next Up; got: {:?}",
            items
        );
    }

    // -----------------------------------------------------------------------
    // Integration tests: /shows/upcoming
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn upcoming_returns_episodes_with_released_at_today_or_future() {
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use chrono::Utc;
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let now = Utc::now().naive_utc();
        let upcoming_today = now + chrono::Duration::minutes(1);
        let future = now + chrono::Duration::days(7);
        let past = now - chrono::Duration::days(7);

        let (_, episodes_today) =
            insert_series_with_episodes(db, "Upcoming Today Series", &["Ep Today"])
                .await;
        let (_, episodes_future) =
            insert_series_with_episodes(db, "Upcoming Future Series", &["Ep Future"])
                .await;
        let (_, episodes_past) =
            insert_series_with_episodes(db, "Past Series", &["Ep Past"]).await;

        // Set released_at directly (insert_series_with_episodes sets digital_released_at to 2020-01-01).
        // Override released_at for our test episodes.
        sqlx::query("UPDATE media SET released_at = ? WHERE id = ?")
            .bind(upcoming_today)
            .bind(episodes_today[0].id)
            .execute(db)
            .await
            .unwrap();
        sqlx::query("UPDATE media SET released_at = ? WHERE id = ?")
            .bind(future)
            .bind(episodes_future[0].id)
            .execute(db)
            .await
            .unwrap();
        sqlx::query("UPDATE media SET released_at = ? WHERE id = ?")
            .bind(past)
            .bind(episodes_past[0].id)
            .execute(db)
            .await
            .unwrap();

        let resp = server
            .get("/shows/upcoming")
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
        let ids: Vec<&str> = items
            .iter()
            .map(|i| {
                i["Id"]
                    .as_str()
                    .unwrap()
            })
            .collect();

        let today_id = episodes_today[0]
            .id
            .simple()
            .to_string();
        let future_id = episodes_future[0]
            .id
            .simple()
            .to_string();
        let past_id = episodes_past[0]
            .id
            .simple()
            .to_string();

        assert!(
            ids.contains(&today_id.as_str()),
            "today's episode must appear in /shows/upcoming; got: {:?}",
            ids
        );
        assert!(
            ids.contains(&future_id.as_str()),
            "future episode must appear in /shows/upcoming; got: {:?}",
            ids
        );
        assert!(
            !ids.contains(&past_id.as_str()),
            "past episode must NOT appear in /shows/upcoming; got: {:?}",
            ids
        );
    }

    #[tokio::test]
    async fn upcoming_virtual_parent_id_returns_all_not_empty() {
        // Clients send ParentId = TV library view UUID (not in DB). Must return episodes,
        // not empty — the virtual UUID must not be used as a filter.
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use chrono::Utc;
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let now = Utc::now().naive_utc();
        // /shows/upcoming filters by the current instant, not the start of
        // today (see eb1790a4) — midnight-today would already be in the past.
        let upcoming_today = now + chrono::Duration::minutes(1);

        let (_, episodes) =
            insert_series_with_episodes(db, "Upcoming Virtual Parent Test", &["Ep1"])
                .await;
        sqlx::query("UPDATE media SET released_at = ? WHERE id = ?")
            .bind(upcoming_today)
            .bind(episodes[0].id)
            .execute(db)
            .await
            .unwrap();

        // This UUID does not exist in the DB — it's the virtual TV library view.
        let virtual_uuid =
            uuid::Uuid::parse_str("a1b2c3d4-0000-4000-8000-000000000002").unwrap();

        let resp = server
            .get(&format!("/shows/upcoming?ParentId={virtual_uuid}"))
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
        let ids: Vec<&str> = items
            .iter()
            .map(|i| {
                i["Id"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        let ep_id = episodes[0]
            .id
            .simple()
            .to_string();

        assert!(
            ids.contains(&ep_id.as_str()),
            "/shows/upcoming with virtual ParentId must not return empty; got: {:?}",
            ids
        );
    }

    #[tokio::test]
    async fn upcoming_collection_parent_id_scopes_to_collection_series() {
        // When ParentId is a real collection, only return episodes from series in that collection.
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use chrono::Utc;
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let now = Utc::now().naive_utc();
        // /shows/upcoming filters by the current instant, not the start of
        // today (see eb1790a4) — midnight-today would already be in the past.
        let upcoming_today = now + chrono::Duration::minutes(1);

        let (series_in, eps_in) =
            insert_series_with_episodes(db, "In Collection Series", &["In Ep"]).await;
        let (_, eps_out) =
            insert_series_with_episodes(db, "Not In Collection Series", &["Out Ep"])
                .await;

        // Set both episodes to today.
        for ep in [&eps_in[0], &eps_out[0]] {
            sqlx::query("UPDATE media SET released_at = ? WHERE id = ?")
                .bind(upcoming_today)
                .bind(ep.id)
                .execute(db)
                .await
                .unwrap();
        }

        // Create a collection and add only series_in to it.
        let collection_id = uuid::Uuid::new_v4();
        let mut collection = db::Media {
            id: collection_id,
            title: "Test Collection".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            ..Default::default()
        };
        collection
            .save(db)
            .await
            .unwrap();
        db::MediaRelation::add_collection_items(db, &collection_id, &[series_in.id])
            .await
            .unwrap();

        let resp = server
            .get(&format!("/shows/upcoming?ParentId={collection_id}"))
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
        let ids: Vec<&str> = items
            .iter()
            .map(|i| {
                i["Id"]
                    .as_str()
                    .unwrap()
            })
            .collect();

        let ep_in_id = eps_in[0]
            .id
            .simple()
            .to_string();
        let ep_out_id = eps_out[0]
            .id
            .simple()
            .to_string();

        assert!(
            ids.contains(&ep_in_id.as_str()),
            "episode from collection series must appear; got: {:?}",
            ids
        );
        assert!(
            !ids.contains(&ep_out_id.as_str()),
            "episode NOT in collection must not appear; got: {:?}",
            ids
        );
    }

    #[tokio::test]
    async fn upcoming_skips_digital_released_before_filter() {
        // Even when the release-date gate is on, /shows/upcoming must not hide
        // episodes that have aired but aren't yet digitally available.
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use chrono::Utc;
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        // Enable the release-date filter.
        let cfg = api::ServerConfiguration {
            filter_by_digital_release_date: true,
            digital_release_buffer_days: 0,
            ..Default::default()
        };
        db::Settings::set_config(db, &cfg)
            .await
            .unwrap();

        let now = Utc::now().naive_utc();
        // /shows/upcoming filters by the current instant, not the start of
        // today (see eb1790a4) — midnight-today would already be in the past.
        let upcoming_today = now + chrono::Duration::minutes(1);
        let future_digital = upcoming_today + chrono::Duration::days(14); // digital release in 2 weeks

        let (_, episodes) =
            insert_series_with_episodes(db, "Aired Not Digital Series", &["Ep Aired"])
                .await;

        // released_at = today (aired), but digital_released_at = 2 weeks away.
        sqlx::query(
            "UPDATE media SET released_at = ?, digital_released_at = ? WHERE id = ?",
        )
        .bind(upcoming_today)
        .bind(future_digital)
        .bind(episodes[0].id)
        .execute(db)
        .await
        .unwrap();

        let resp = server
            .get("/shows/upcoming")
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
        let ids: Vec<&str> = items
            .iter()
            .map(|i| {
                i["Id"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        let ep_id = episodes[0]
            .id
            .simple()
            .to_string();

        assert!(
            ids.contains(&ep_id.as_str()),
            "/shows/upcoming must include aired episode even when digital_released_at is in the future; got: {:?}",
            ids
        );
    }

    /// Season with a future `digital_released_at` set directly on the season row.
    #[tokio::test]
    async fn seasons_hides_unreleased_season() {
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use chrono::Utc;
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let cfg = api::ServerConfiguration {
            filter_by_digital_release_date: true,
            digital_release_buffer_days: 0,
            ..Default::default()
        };
        db::Settings::set_config(db, &cfg)
            .await
            .unwrap();
        let now = Utc::now().naive_utc();
        let past = now - chrono::Duration::days(30);
        let future = now + chrono::Duration::days(30);

        let mut series = db::Media {
            id: uuid::Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new(
                        "tt_seasons_unreleased_001".to_string(),
                    )
                    .ok(),
                    ..Default::default()
                },
                season: None,
                episode: None,
            }),
            title: "TestSeries".to_string(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new(
                    "tt_seasons_unreleased_001".to_string(),
                )
                .ok(),
                ..Default::default()
            },
            digital_released_at: Some(past),
            released_at: Some(past),
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        // Season 1: already released.
        let mut season1 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Season,
                &format!("{}:1", series.id),
            ),
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(1),
            digital_released_at: Some(past),
            released_at: Some(past),
            ..Default::default()
        };
        season1
            .save(db)
            .await
            .unwrap();

        // Season 2: premiere in the future — must be hidden.
        let mut season2 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Season,
                &format!("{}:2", series.id),
            ),
            title: "Season 2".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(2),
            digital_released_at: Some(future),
            released_at: Some(future),
            ..Default::default()
        };
        season2
            .save(db)
            .await
            .unwrap();

        let resp = server
            .get(&format!("/shows/{}/seasons", series.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        let body: serde_json::Value = resp.json();
        let items = body["Items"]
            .as_array()
            .unwrap();

        assert_eq!(
            items.len(),
            1,
            "only the released Season 1 should appear; got: {:?}",
            items
        );
        assert_eq!(
            items[0]["IndexNumber"]
                .as_i64()
                .unwrap(),
            1,
            "the returned season must be Season 1"
        );
    }

    /// Season with NULL dates and no released episodes must be hidden (upcoming
    /// TVDB season with no scheduled date should not inherit the series premiere).
    #[tokio::test]
    async fn seasons_hides_null_date_season_with_no_released_episodes() {
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use chrono::Utc;
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let cfg = api::ServerConfiguration {
            filter_by_digital_release_date: true,
            digital_release_buffer_days: 0,
            ..Default::default()
        };
        db::Settings::set_config(db, &cfg)
            .await
            .unwrap();

        let now = Utc::now().naive_utc();
        let past = now - chrono::Duration::days(365);

        let mut series = db::Media {
            id: uuid::Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new(
                        "tt_seasons_null_tvdb_001".to_string(),
                    )
                    .ok(),
                    ..Default::default()
                },
                season: None,
                episode: None,
            }),
            title: "NullTvdbSeries".to_string(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new(
                    "tt_seasons_null_tvdb_001".to_string(),
                )
                .ok(),
                ..Default::default()
            },
            digital_released_at: Some(past),
            released_at: Some(past),
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        let mut season1 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Season,
                &format!("{}:1", series.id),
            ),
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(1),
            digital_released_at: Some(past),
            released_at: Some(past),
            ..Default::default()
        };
        season1
            .save(db)
            .await
            .unwrap();

        // Season 2: TVDB knows it exists but has no air date yet.
        let mut season2 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Season,
                &format!("{}:2", series.id),
            ),
            title: "Season 2".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(2),
            digital_released_at: None,
            released_at: None,
            ..Default::default()
        };
        season2
            .save(db)
            .await
            .unwrap();

        let resp = server
            .get(&format!("/shows/{}/seasons", series.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        let body: serde_json::Value = resp.json();
        let items = body["Items"]
            .as_array()
            .unwrap();

        assert_eq!(
            items.len(),
            1,
            "Season 2 has no dates — must not appear; got: {:?}",
            items
        );
        assert_eq!(
            items[0]["IndexNumber"]
                .as_i64()
                .unwrap(),
            1
        );
    }

    /// A season without dates of its own is shown once it has a released
    /// episode (TMDB's season list often carries no date, e.g. most of One
    /// Piece's seasons).
    #[tokio::test]
    async fn seasons_shows_null_date_season_with_a_released_episode() {
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use chrono::Utc;
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let cfg = api::ServerConfiguration {
            filter_by_digital_release_date: true,
            digital_release_buffer_days: 0,
            ..Default::default()
        };
        db::Settings::set_config(db, &cfg)
            .await
            .unwrap();

        let now = Utc::now().naive_utc();
        let past = now - chrono::Duration::days(365);

        let mut series = db::Media {
            id: uuid::Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new(
                        "tt_seasons_null_aired_001".to_string(),
                    )
                    .ok(),
                    ..Default::default()
                },
                season: None,
                episode: None,
            }),
            title: "NullAiredSeries".to_string(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new(
                    "tt_seasons_null_aired_001".to_string(),
                )
                .ok(),
                ..Default::default()
            },
            digital_released_at: Some(past),
            released_at: Some(past),
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        let mut season1 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Season,
                &format!("{}:1", series.id),
            ),
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(1),
            digital_released_at: Some(past),
            released_at: Some(past),
            ..Default::default()
        };
        season1
            .save(db)
            .await
            .unwrap();

        // Season 2: TVDB knows it exists but has no air date yet.
        let mut season2 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Season,
                &format!("{}:2", series.id),
            ),
            title: "Season 2".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(2),
            digital_released_at: None,
            released_at: None,
            ..Default::default()
        };
        season2
            .save(db)
            .await
            .unwrap();
        let mut episode = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Episode,
                &format!("{}:2:1", series.id),
            ),
            title: "Aired".to_string(),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(season2.id),
            parent_idx: Some(2),
            idx: Some(1),
            released_at: Some(past),
            ..Default::default()
        };
        episode
            .save(db)
            .await
            .unwrap();

        let resp = server
            .get(&format!("/shows/{}/seasons", series.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        let body: serde_json::Value = resp.json();
        let items = body["Items"]
            .as_array()
            .unwrap();

        let numbers: Vec<i64> = items
            .iter()
            .map(|i| {
                i["IndexNumber"]
                    .as_i64()
                    .unwrap()
            })
            .collect();
        assert_eq!(
            numbers,
            vec![1, 2],
            "Season 2 has an aired episode; got: {items:?}"
        );
    }

    #[tokio::test]
    async fn episodes_filters_by_season_number_including_specials() {
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let (series, _) =
            insert_series_with_episodes(db, "SeasonFilterSeries", &[]).await;

        let mut expected_by_season = HashMap::new();
        for season_number in [0_i64, 1, 2] {
            let season_id = crate::common::stable_media_uuid(
                &db::MediaKind::Season,
                &format!("{}:{season_number}", series.id),
            );
            let mut season = db::Media {
                id: season_id,
                title: format!("Season {season_number}"),
                kind: db::MediaKind::Season,
                grandparent_id: Some(series.id),
                parent_id: Some(series.id),
                idx: Some(season_number),
                digital_released_at: (season_number != 2).then(|| {
                    NaiveDate::from_ymd_opt(2020, 1, 1)
                        .unwrap()
                        .and_hms_opt(0, 0, 0)
                        .unwrap()
                }),
                ..Default::default()
            };
            season
                .save(db)
                .await
                .unwrap();

            let mut expected = Vec::new();
            for episode_number in [1_i64, 2] {
                let episode_id = crate::common::stable_media_uuid(
                    &db::MediaKind::Episode,
                    &format!("{}:{episode_number}", season_id),
                );
                let mut episode = db::Media {
                    id: episode_id,
                    title: format!("S{season_number}E{episode_number}"),
                    kind: db::MediaKind::Episode,
                    grandparent_id: Some(series.id),
                    parent_id: Some(season_id),
                    parent_idx: Some(season_number),
                    idx: Some(episode_number),
                    digital_released_at: Some(
                        NaiveDate::from_ymd_opt(2020, 1, 1)
                            .unwrap()
                            .and_hms_opt(0, 0, 0)
                            .unwrap(),
                    ),
                    ..Default::default()
                };
                episode
                    .save(db)
                    .await
                    .unwrap();
                expected.push(
                    episode
                        .id
                        .simple()
                        .to_string(),
                );
            }
            expected_by_season.insert(season_number, expected);
        }

        for (query, expected) in [
            ("?Season=2", expected_by_season[&2].clone()),
            ("?Season=0", expected_by_season[&0].clone()),
            (
                &format!(
                    "?Season=2&SeasonId={}",
                    crate::common::stable_media_uuid(
                        &db::MediaKind::Season,
                        &format!("{}:0", series.id),
                    )
                ),
                expected_by_season[&0].clone(),
            ),
            ("?Season=99", Vec::new()),
            // An explicit ParentIndexNumber is kept when Season is absent.
            ("?ParentIndexNumber=1", expected_by_season[&1].clone()),
            (
                "",
                [
                    expected_by_season[&0].clone(),
                    expected_by_season[&1].clone(),
                    expected_by_season[&2].clone(),
                ]
                .concat(),
            ),
        ] {
            let response = server
                .get(&format!("/shows/{}/episodes{query}", series.id))
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .await;
            let body: serde_json::Value = response.json();
            let items = body["Items"]
                .as_array()
                .unwrap();
            let ids: Vec<_> = items
                .iter()
                .map(|item| {
                    item["Id"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect();
            assert_eq!(ids, expected, "query {query}");
            assert_eq!(
                body["TotalRecordCount"].as_i64(),
                Some(expected.len() as i64)
            );
        }
    }

    #[tokio::test]
    async fn shows_episodes_preserves_explicit_limit_250() {
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        let mut series = db::Media {
            title: "Long Show".into(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt7900001".to_string()).ok(),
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
            &format!("{}:1", series.id),
        );
        let mut season = db::Media {
            id: season_id,
            title: "Season 1".into(),
            kind: db::MediaKind::Season,
            parent_id: Some(series.id),
            grandparent_id: Some(series.id),
            idx: Some(1),
            ..Default::default()
        };
        season
            .save(db)
            .await
            .unwrap();
        let aired = NaiveDate::from_ymd_opt(2020, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0);
        for idx in 1..=260i64 {
            let mut ep = db::Media {
                title: format!("Ep {idx}"),
                kind: db::MediaKind::Episode,
                parent_id: Some(season_id),
                grandparent_id: Some(series.id),
                parent_idx: Some(1),
                idx: Some(idx),
                released_at: aired,
                ..Default::default()
            };
            ep.save(db)
                .await
                .unwrap();
        }

        let resp = server
            .get(&format!("/shows/{}/episodes?limit=250", series.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["Items"]
                .as_array()
                .unwrap()
                .len(),
            250,
            "explicit limit=250 must not be cleared"
        );
        assert_eq!(body["TotalRecordCount"], 260);
    }

    #[tokio::test]
    async fn next_up_skips_s00_specials_when_special_is_played() {
        use chrono::NaiveDate;
        use http::header::HeaderValue;

        let (server, guard, token) =
            crate::integration_test::authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = crate::integration_test::auth_header_with_token(&token);
        let user_id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        let mut series = db::Media {
            title: "Specials NextUp Show".into(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt8888001".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        let mut s0 = db::Media {
            title: "Specials".into(),
            kind: db::MediaKind::Season,
            parent_id: Some(series.id),
            grandparent_id: Some(series.id),
            idx: Some(0),
            ..Default::default()
        };
        s0.save(db)
            .await
            .unwrap();

        let mut s1 = db::Media {
            title: "Season 1".into(),
            kind: db::MediaKind::Season,
            parent_id: Some(series.id),
            grandparent_id: Some(series.id),
            idx: Some(1),
            ..Default::default()
        };
        s1.save(db)
            .await
            .unwrap();

        let aired = NaiveDate::from_ymd_opt(2020, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();

        let mut s0e1 = db::Media {
            title: "S00E01".into(),
            kind: db::MediaKind::Episode,
            parent_id: Some(s0.id),
            grandparent_id: Some(series.id),
            parent_idx: Some(0),
            idx: Some(1),
            released_at: Some(aired),
            digital_released_at: Some(aired),
            ..Default::default()
        };
        s0e1.save(db)
            .await
            .unwrap();

        let mut s0e2 = db::Media {
            title: "S00E02".into(),
            kind: db::MediaKind::Episode,
            parent_id: Some(s0.id),
            grandparent_id: Some(series.id),
            parent_idx: Some(0),
            idx: Some(2),
            released_at: Some(aired),
            digital_released_at: Some(aired),
            ..Default::default()
        };
        s0e2.save(db)
            .await
            .unwrap();

        let mut s1e1 = db::Media {
            title: "S01E01".into(),
            kind: db::MediaKind::Episode,
            parent_id: Some(s1.id),
            grandparent_id: Some(series.id),
            parent_idx: Some(1),
            idx: Some(1),
            released_at: Some(aired),
            digital_released_at: Some(aired),
            ..Default::default()
        };
        s1e1.save(db)
            .await
            .unwrap();

        let state = db::UserMediaState {
            user_id,
            media_id: s0e1.id,
            play_count: 1,
            played_at: Some(aired),
            last_played_at: Some(aired),
            ..Default::default()
        };
        state
            .save(db)
            .await
            .unwrap();

        let resp: serde_json::Value = server
            .get(&format!("/shows/nextup?SeriesId={}", series.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json();
        let items = resp["Items"]
            .as_array()
            .unwrap();
        assert_eq!(items.len(), 1, "expected 1 next-up episode: {resp}");
        assert_eq!(
            items[0]["Name"].as_str(),
            Some("S01E01"),
            "NextUp should skip S00E02 special and recommend S01E01"
        );
    }
}
