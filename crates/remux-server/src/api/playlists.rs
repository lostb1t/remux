use axum::{
    Json,
    extract::{Path, State},
    response::IntoResponse,
};
use axum_extra::extract::Query;
use http::StatusCode;
use remux_macros::{delete, get, post, query};
use remux_sdks::{CommaSeparatedList, remux::deserialize_separated_str};
use uuid::Uuid;

use crate::{
    AppState, IntoApiError, OptionExt, ResultExt, api, common::get_uuid, db, db::auth,
};
use axum_anyhow::ApiResult as Result;
use tracing::warn;

/// A private playlist is readable only by its owner and admins.
pub(crate) fn require_playlist_read(media: &db::Media, user: &db::User) -> Result<()> {
    if !media.public && media.user_id != Some(user.id) && !user.is_admin {
        return Err(anyhow::anyhow!("Access denied").context_forbidden("Access denied"));
    }
    Ok(())
}

/// Changing a playlist's name, sharing, entries or order: its owner and admins.
/// The watchlist playlist's entries go through [`WatchlistPlaylist`] instead,
/// and nothing else of it can be changed.
fn require_playlist_write(
    media: &db::Media,
    session: &auth::AuthSession,
) -> Result<()> {
    if WatchlistPlaylist::of(media).is_some() {
        return Err(WatchlistPlaylist::fixed());
    }
    if media.user_id
        != Some(
            session
                .user
                .id,
        )
        && !session
            .user
            .is_admin
    {
        return Err(anyhow::anyhow!("Access denied").context_forbidden("Access denied"));
    }
    Ok(())
}

/// Whether the session user may add and remove entries: a playlist's owner and
/// admins, and everyone on the watchlist playlist (each edits their own).
fn edits_entries(media: &db::Media, session: &auth::AuthSession) -> bool {
    WatchlistPlaylist::of(media).is_some()
        || media.user_id
            == Some(
                session
                    .user
                    .id,
            )
        || session
            .user
            .is_admin
}

/// Restrict playlist membership to directly-playable leaf items: tracks,
/// movies, episodes and TV channels. Containers (albums, artists, series,
/// seasons, collections, ...) have no playable content of their own and would
/// otherwise be stored as empty playlist items.
async fn retain_playlist_items(
    db: &sqlx::SqlitePool,
    resolved: Vec<Uuid>,
) -> Result<Vec<Uuid>> {
    if resolved.is_empty() {
        return Ok(resolved);
    }
    let by_kind: std::collections::HashMap<Uuid, db::MediaKind> =
        db::Media::get_by_ids(db, &resolved)
            .await?
            .into_iter()
            .map(|m| (m.id, m.kind))
            .collect();
    Ok(resolved
        .into_iter()
        .filter(|id| match by_kind.get(id) {
            Some(kind) if kind.is_playable_leaf() => true,
            Some(kind) => {
                warn!(?id, ?kind, "rejecting non-playable media in playlist");
                false
            }
            None => {
                warn!(?id, "playlist add: media not found, dropping");
                false
            }
        })
        .collect())
}

/// The seeded Watchlist playlist (`db::WATCHLIST_PLAYLIST_ID`). It stores no
/// entries: they are the requesting user's watchlist mark, listed like the
/// Watchlist collection (newest first), so every user lists and edits their
/// own. Its name, sharing and order are fixed. This is the one place that tells
/// it apart from a stored playlist; the handlers only ask [`Self::of`].
pub(crate) struct WatchlistPlaylist<'a>(&'a db::Media);

impl<'a> WatchlistPlaylist<'a> {
    pub(crate) fn is(id: &Uuid) -> bool {
        *id == db::WATCHLIST_PLAYLIST_ID
    }

    pub(crate) fn of(media: &'a db::Media) -> Option<Self> {
        (media.kind == db::MediaKind::Playlist && Self::is(&media.id))
            .then_some(Self(media))
    }

    fn fixed() -> axum_anyhow::ApiError {
        anyhow::anyhow!("The watchlist playlist can't be changed")
            .context_forbidden("The watchlist playlist can't be changed")
    }

    /// The session user's entries. `q` keeps the client's paging and item
    /// types; a client that sends no order of its own gets the playlist's.
    /// Each item is on the list once, so its id is also its `PlaylistItemId`.
    /// Returns the page and the total.
    pub(crate) async fn items(
        &self,
        state: &AppState,
        user: &db::User,
        device: &auth::Device,
        mut q: api::GetItemsQuery,
        hide_sources: bool,
    ) -> Result<(Vec<api::BaseItemDto>, i64)> {
        let kinds: Vec<api::MediaType> = self
            .0
            .collection_media_kind
            .as_ref()
            .map(db::CollectionMediaKind::media_kinds)
            .unwrap_or_default()
            .into_iter()
            .map(Into::into)
            .collect();
        let kinds: Vec<api::MediaType> = match q
            .include_item_types
            .take()
        {
            Some(requested) => kinds
                .into_iter()
                .filter(|k| requested.contains(k))
                .collect(),
            None => kinds,
        };
        if kinds.is_empty() {
            return Ok((vec![], 0));
        }
        q.include_item_types = Some(kinds);
        q.parent_id = None;
        q.recursive = true;
        q.user_id = Some(user.id);
        if device
            .jellyfin_client()
            .is_default_sort(&q)
        {
            q.sort_by = self
                .0
                .collection_default_sort
                .clone();
            q.sort_order = self
                .0
                .collection_default_sort_order
                .clone();
        }
        let server_config = db::Settings::get_config_or_default(
            &state
                .ctx
                .db,
        )
        .await;
        let result = db::Media::get_by_jellyfin_filter(
            &state
                .ctx
                .db,
            &q,
            q.enable_total_record_count
                .unwrap_or(true),
            Some(user),
            Some(&server_config),
            self.0
                .parse_smart_filter(),
            None,
            None,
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
            .map(|media| {
                let entry_id = media.id;
                let mut dto = api::db_media_to_item(media, hide_sources, &translations);
                dto.playlist_item_id = Some(entry_id.to_string());
                dto
            })
            .collect();
        Ok((items, result.total_count as i64))
    }

    /// Puts `ids` on (`on`) or takes them off the session user's watchlist,
    /// the way the watchlist routes do. Adding keeps to the kinds it lists.
    async fn set(
        &self,
        state: &AppState,
        session: &auth::AuthSession,
        ids: &[Uuid],
        on: bool,
    ) -> Result<()> {
        let ids =
            crate::services::MediaResolveService::resolve_ids(ids, &state.ctx).await;
        let kinds = self
            .0
            .collection_media_kind
            .as_ref()
            .map(db::CollectionMediaKind::media_kinds)
            .unwrap_or_default();
        for media in db::Media::get_by_ids(
            &state
                .ctx
                .db,
            &ids,
        )
        .await?
        {
            if on && !kinds.contains(&media.kind) {
                warn!(id = ?media.id, kind = ?media.kind, "not adding to the watchlist playlist");
                continue;
            }
            api::users::set_user_flag(
                state.clone(),
                session
                    .user
                    .clone(),
                media.id,
                db::UserFlag::Watchlist,
                on,
            )
            .await?;
        }
        Ok(())
    }
}

#[query]
pub struct CreatePlaylistQuery {
    pub name: Option<String>,
    #[serde(default)]
    pub ids: CommaSeparatedList<Uuid>,
    pub user_id: Option<Uuid>,
}

#[post("/playlists")]
pub async fn create_playlist(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Query(q): Query<CreatePlaylistQuery>,
    body: Option<Json<api::CreatePlaylistDto>>,
) -> Result<impl IntoResponse> {
    let body = body
        .map(|b| b.0)
        .unwrap_or_default();
    let name = q
        .name
        .or(body.name)
        .unwrap_or_else(|| "New Playlist".into());
    let ids: Vec<Uuid> = if !q
        .ids
        .is_empty()
    {
        q.ids
            .to_vec()
    } else {
        body.ids
    };

    let mut media = db::Media {
        id: get_uuid(),
        title: name,
        kind: db::MediaKind::Playlist,
        user_id: Some(
            session
                .user
                .id,
        ),
        public: body
            .is_public
            .unwrap_or(false),
        ..Default::default()
    };
    media
        .save(
            &state
                .ctx
                .db,
        )
        .await
        .context_bad_request("Failed to create playlist")?;

    if !ids.is_empty() {
        let resolved =
            crate::services::MediaResolveService::resolve_ids(&ids, &state.ctx).await;
        let resolved = retain_playlist_items(
            &state
                .ctx
                .db,
            resolved,
        )
        .await?;
        if !resolved.is_empty() {
            db::MediaRelation::add_playlist_items(
                &state
                    .ctx
                    .db,
                &media.id,
                &resolved,
            )
            .await
            .ok();
        }
    }

    Ok(Json(api::PlaylistCreationResult {
        id: media
            .id
            .to_string(),
    }))
}

#[get("/playlists/{id}")]
pub async fn get_playlist(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    let media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await
    .context_bad_request("DB error")?
    .filter(|m| m.kind == db::MediaKind::Playlist)
    .context_not_found("Playlist not found")?;

    if !media.public
        && media.user_id
            != Some(
                session
                    .user
                    .id,
            )
        && !session
            .user
            .is_admin
    {
        return Err(anyhow::anyhow!("Access denied").context_forbidden("Access denied"));
    }

    if let Some(watchlist) = WatchlistPlaylist::of(&media) {
        let (items, _) = watchlist
            .items(
                &state,
                &session.user,
                &session.device,
                Default::default(),
                false,
            )
            .await?;
        return Ok(Json(serde_json::json!({
            "OpenAccess": media.public,
            "Shares": [],
            "ItemIds": items.into_iter().map(|i| i.id).collect::<Vec<_>>(),
        })));
    }

    let rels = db::MediaRelation::get_playlist_items(
        &state
            .ctx
            .db,
        &media.id,
    )
    .await?;
    let item_ids: Vec<Uuid> = rels
        .iter()
        .map(|r| r.right_media_id)
        .collect();

    Ok(Json(serde_json::json!({
        "OpenAccess": media.public,
        "Shares": [],
        "ItemIds": item_ids,
    })))
}

#[post("/playlists/{id}")]
pub async fn update_playlist(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(id): Path<Uuid>,
    Json(body): Json<api::UpdatePlaylistDto>,
) -> Result<impl IntoResponse> {
    let mut media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await
    .context_bad_request("DB error")?
    .filter(|m| m.kind == db::MediaKind::Playlist)
    .context_not_found("Playlist not found")?;
    require_playlist_write(&media, &session)?;

    if let Some(name) = body.name {
        media.title = name;
    }
    if let Some(is_public) = body.is_public {
        media.public = is_public;
    }
    media
        .save(
            &state
                .ctx
                .db,
        )
        .await?;

    if let Some(ids) = body.ids {
        sqlx::query(
            "DELETE FROM media_relations WHERE left_media_id = ? AND role = 'playlist'",
        )
        .bind(media.id)
        .execute(
            &state
                .ctx
                .db,
        )
        .await?;
        db::MediaRelation::add_playlist_items(
            &state
                .ctx
                .db,
            &media.id,
            &ids,
        )
        .await?;
    }

    Ok(StatusCode::NO_CONTENT)
}

#[query]
#[derive(Default)]
pub struct PlaylistItemsQuery {
    pub start_index: Option<u32>,
    pub limit: Option<u32>,
    /// Jellyfin `IncludeItemTypes` filter, applied before pagination.
    #[serde(default, deserialize_with = "deserialize_separated_str")]
    pub include_item_types: Option<Vec<api::MediaType>>,
    #[serde(default, deserialize_with = "deserialize_separated_str")]
    pub fields: Option<Vec<api::ItemFields>>,
    pub enable_user_data: Option<bool>,
    pub enable_images: Option<bool>,
    pub image_type_limit: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_separated_str")]
    pub enable_image_types: Option<Vec<String>>,
}

impl From<PlaylistItemsQuery> for api::GetItemsQuery {
    fn from(q: PlaylistItemsQuery) -> Self {
        Self {
            start_index: q.start_index,
            limit: q.limit,
            include_item_types: q.include_item_types,
            fields: q.fields,
            enable_user_data: q.enable_user_data,
            enable_images: q.enable_images,
            image_type_limit: q.image_type_limit,
            enable_image_types: q.enable_image_types,
            ..Default::default()
        }
    }
}

/// A page of a playlist's entries as `user` sees them, each with its
/// `PlaylistItemId`, and how many there are in all. What the user's policy
/// hides is left out of both, as in Jellyfin.
pub(crate) async fn playlist_page(
    db: &sqlx::SqlitePool,
    playlist_id: &Uuid,
    user: &db::User,
    kinds: Option<&[db::MediaKind]>,
    start: Option<u32>,
    limit: Option<u32>,
) -> Result<(Vec<(Uuid, db::Media)>, i64)> {
    let mut relations = db::MediaRelation::get_playlist_items(db, playlist_id).await?;
    let start = start.unwrap_or(0) as usize;
    let limit = limit.map_or(usize::MAX, |limit| limit as usize);
    // Which entries count is only known once they are loaded; when all of them
    // do, load no more than the page.
    let all_count = kinds.is_none() && db::user_policy_filter(user).is_none();
    let stored = relations.len() as i64;
    if all_count {
        relations = relations
            .into_iter()
            .skip(start)
            .take(limit)
            .collect();
    }
    let ids: Vec<Uuid> = relations
        .iter()
        .map(|r| r.right_media_id)
        .collect();
    let mut by_id: std::collections::HashMap<Uuid, db::Media> =
        db::Media::get_by_ids_for(db, &ids, user)
            .await?
            .into_iter()
            .map(|m| (m.id, m))
            .collect();
    let mut entries: Vec<(Uuid, db::Media)> = relations
        .into_iter()
        .filter_map(|rel| {
            by_id
                .remove(&rel.right_media_id)
                .map(|m| (rel.relation_id, m))
        })
        .collect();
    if all_count {
        return Ok((entries, stored));
    }
    if let Some(kinds) = kinds {
        entries.retain(|(_, m)| kinds.contains(&m.kind));
    }
    let total = entries.len() as i64;
    let page = entries
        .into_iter()
        .skip(start)
        .take(limit)
        .collect();
    Ok((page, total))
}

#[get("/playlists/{id}/items")]
pub async fn get_playlist_items(
    State(state): State<AppState>,
    session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path(id): Path<Uuid>,
    Query(q): Query<PlaylistItemsQuery>,
) -> Result<impl IntoResponse> {
    let media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await
    .context_bad_request("DB error")?
    .filter(|m| m.kind == db::MediaKind::Playlist)
    .context_not_found("Playlist not found")?;
    require_playlist_read(&media, &user)?;

    if let Some(watchlist) = WatchlistPlaylist::of(&media) {
        let fields = q
            .fields
            .clone();
        let start_index = q
            .start_index
            .unwrap_or(0);
        let (mut items, total) = watchlist
            .items(&state, &user, &session.device, q.into(), false)
            .await?;
        crate::services::seek_previews::announce(
            &state
                .ctx
                .db,
            &mut items,
            fields.as_deref(),
        )
        .await;
        return Ok(Json(serde_json::json!({
            "Items": super::items::serialize_item_list(&items, fields.as_deref()),
            "TotalRecordCount": total,
            "StartIndex": start_index,
        })));
    }

    let kinds: Option<Vec<db::MediaKind>> = q
        .include_item_types
        .as_ref()
        .map(|types| {
            types
                .iter()
                .filter_map(|t| db::MediaKind::try_from(t.clone()).ok())
                .collect()
        });
    let (entries, total) = playlist_page(
        &state
            .ctx
            .db,
        &id,
        &user,
        kinds.as_deref(),
        q.start_index,
        q.limit,
    )
    .await?;

    let translations = user
        .translations(
            &state
                .ctx
                .db,
            entries
                .iter()
                .map(|(_, media)| media),
        )
        .await;
    let mut items: Vec<api::BaseItemDto> = entries
        .into_iter()
        .map(|(relation_id, media)| {
            let mut dto = api::db_media_to_item_for_list(
                media,
                false,
                q.fields
                    .as_deref(),
                &translations,
            );
            dto.playlist_item_id = Some(relation_id.to_string());
            dto
        })
        .collect();
    crate::services::seek_previews::announce(
        &state
            .ctx
            .db,
        &mut items,
        q.fields
            .as_deref(),
    )
    .await;

    Ok(Json(serde_json::json!({
        "Items": super::items::serialize_item_list(&items, q.fields.as_deref()),
        "TotalRecordCount": total,
        "StartIndex": q.start_index.unwrap_or(0),
    })))
}

#[query]
pub struct AddItemsQuery {
    #[serde(default)]
    pub ids: CommaSeparatedList<Uuid>,
}

#[post("/playlists/{id}/items")]
pub async fn add_playlist_items(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(id): Path<Uuid>,
    Query(q): Query<AddItemsQuery>,
) -> Result<impl IntoResponse> {
    let media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await
    .context_bad_request("DB error")?
    .filter(|m| m.kind == db::MediaKind::Playlist)
    .context_not_found("Playlist not found")?;
    if let Some(watchlist) = WatchlistPlaylist::of(&media) {
        watchlist
            .set(&state, &session, &q.ids, true)
            .await?;
        return Ok(StatusCode::NO_CONTENT);
    }
    require_playlist_write(&media, &session)?;

    let resolved =
        crate::services::MediaResolveService::resolve_ids(&q.ids, &state.ctx).await;
    let resolved = retain_playlist_items(
        &state
            .ctx
            .db,
        resolved,
    )
    .await?;
    db::MediaRelation::add_playlist_items(
        &state
            .ctx
            .db,
        &id,
        &resolved,
    )
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

#[query]
pub struct RemoveItemsQuery {
    #[serde(default)]
    pub entry_ids: CommaSeparatedList<Uuid>,
}

/// GET /Playlists/{id}/Users
/// Returns the share list — always empty since we don't support per-user shares.
/// Owner-only.
#[get("/playlists/{id}/users")]
pub async fn get_playlist_users(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    let media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await?
    .filter(|m| m.kind == db::MediaKind::Playlist)
    .context_not_found("Playlist not found")?;

    if !edits_entries(&media, &session) {
        return Err(anyhow::anyhow!("Access denied").context_forbidden("Access denied"));
    }

    Ok(Json(serde_json::json!([])))
}

/// GET /Playlists/{id}/Users/{userId}
#[get("/playlists/{id}/users/{user_id}")]
pub async fn get_playlist_user(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path((id, user_id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    let media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await?
    .filter(|m| m.kind == db::MediaKind::Playlist)
    .context_not_found("Playlist not found")?;

    let can_edit = edits_entries(&media, &session)
        && user_id
            == session
                .user
                .id;

    Ok(Json(serde_json::json!({
        "UserId": user_id,
        "CanEdit": can_edit
    })))
}

/// POST /Playlists/{id}/Users/{userId} — stub; we don't implement per-user shares.
#[post("/playlists/{id}/users/{user_id}")]
pub async fn update_playlist_user(
    _state: State<AppState>,
    _session: auth::AuthSession,
    Path((_id, _user_id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    Ok(StatusCode::NO_CONTENT)
}

/// DELETE /Playlists/{id}/Users/{userId} — stub; we don't implement per-user shares.
#[delete("/playlists/{id}/users/{user_id}")]
pub async fn remove_playlist_user(
    _state: State<AppState>,
    _session: auth::AuthSession,
    Path((_id, _user_id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    Ok(StatusCode::NO_CONTENT)
}

#[delete("/playlists/{id}/items")]
pub async fn remove_playlist_items(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(id): Path<Uuid>,
    Query(q): Query<RemoveItemsQuery>,
) -> Result<impl IntoResponse> {
    let media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await
    .context_bad_request("DB error")?
    .filter(|m| m.kind == db::MediaKind::Playlist)
    .context_not_found("Playlist not found")?;
    if let Some(watchlist) = WatchlistPlaylist::of(&media) {
        // An entry id is the item's id (see `WatchlistPlaylist::items`).
        watchlist
            .set(&state, &session, &q.entry_ids, false)
            .await?;
        return Ok(StatusCode::NO_CONTENT);
    }
    require_playlist_write(&media, &session)?;

    db::MediaRelation::delete_by_relation_ids(
        &state
            .ctx
            .db,
        &id,
        db::RelationRole::Playlist,
        &q.entry_ids,
    )
    .await?;
    db::sync_playlist_media_kind(
        &state
            .ctx
            .db,
        &id,
    )
    .await;

    Ok(StatusCode::NO_CONTENT)
}

#[post("/playlists/{id}/items/{item_id}/move/{new_index}")]
pub async fn move_playlist_item(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path((id, item_id, new_index)): Path<(Uuid, Uuid, usize)>,
) -> Result<impl IntoResponse> {
    let media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await
    .context_bad_request("DB error")?
    .filter(|m| m.kind == db::MediaKind::Playlist)
    .context_not_found("Playlist not found")?;
    require_playlist_write(&media, &session)?;

    db::MediaRelation::move_playlist_item(
        &state
            .ctx
            .db,
        &id,
        &item_id,
        new_index,
    )
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::SqlitePool;

    async fn test_db() -> SqlitePool {
        let db = db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        db::migrate(&db)
            .await
            .unwrap();
        db
    }

    async fn insert_user(db: &SqlitePool) -> db::User {
        let mut user = db::User {
            id: uuid::Uuid::new_v4(),
            username: format!("user_{}", uuid::Uuid::new_v4()),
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

    async fn insert_playlist(
        db: &SqlitePool,
        owner: &db::User,
        public: bool,
    ) -> db::Media {
        let mut pl = db::Media {
            id: uuid::Uuid::new_v4(),
            title: "Test Playlist".to_string(),
            kind: db::MediaKind::Playlist,
            user_id: Some(owner.id),
            public,
            ..Default::default()
        };
        pl.save(db)
            .await
            .unwrap();
        pl
    }

    async fn visible_playlist_ids(
        db: &SqlitePool,
        user_id: uuid::Uuid,
    ) -> Vec<uuid::Uuid> {
        db::Media::get_by_filter(
            db,
            &db::MediaFilter {
                kind: Some(vec![db::MediaKind::Playlist]),
                user_id: Some(user_id),
                total_count: false,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records
        .into_iter()
        .map(|m| m.id)
        .collect()
    }

    #[tokio::test]
    async fn owner_sees_their_private_playlist() {
        let db = test_db().await;
        let owner = insert_user(&db).await;
        let pl = insert_playlist(&db, &owner, false).await;

        assert!(
            visible_playlist_ids(&db, owner.id)
                .await
                .contains(&pl.id),
            "owner should see their own private playlist"
        );
    }

    #[tokio::test]
    async fn other_user_cannot_see_private_playlist() {
        let db = test_db().await;
        let owner = insert_user(&db).await;
        let other = insert_user(&db).await;
        let pl = insert_playlist(&db, &owner, false).await;

        assert!(
            !visible_playlist_ids(&db, other.id)
                .await
                .contains(&pl.id),
            "other user must not see private playlist"
        );
    }

    #[tokio::test]
    async fn public_playlist_visible_to_all_users() {
        let db = test_db().await;
        let owner = insert_user(&db).await;
        let other = insert_user(&db).await;
        let pl = insert_playlist(&db, &owner, true).await;

        assert!(
            visible_playlist_ids(&db, owner.id)
                .await
                .contains(&pl.id),
            "owner should see public playlist"
        );
        assert!(
            visible_playlist_ids(&db, other.id)
                .await
                .contains(&pl.id),
            "other user should see public playlist"
        );
    }

    #[tokio::test]
    async fn stored_playlist_has_owner_and_privacy() {
        let db = test_db().await;
        let owner = insert_user(&db).await;
        let pl = insert_playlist(&db, &owner, false).await;

        let stored = db::Media::get_by_id(&db, &pl.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.user_id, Some(owner.id));
        assert!(!stored.public);
    }

    #[tokio::test]
    async fn making_playlist_public_exposes_it_to_others() {
        let db = test_db().await;
        let owner = insert_user(&db).await;
        let other = insert_user(&db).await;
        let mut pl = insert_playlist(&db, &owner, false).await;

        assert!(
            !visible_playlist_ids(&db, other.id)
                .await
                .contains(&pl.id)
        );

        pl.public = true;
        pl.save(&db)
            .await
            .unwrap();

        assert!(
            visible_playlist_ids(&db, other.id)
                .await
                .contains(&pl.id)
        );
    }

    /// GHSA-hr7w: removing entries through one playlist never removes
    /// another playlist's entries, even when their ids are sent.
    #[tokio::test]
    async fn removing_entries_stays_within_the_playlist() {
        let db = test_db().await;
        let alice = insert_user(&db).await;
        let bob = insert_user(&db).await;
        let mine = insert_playlist(&db, &alice, false).await;
        let theirs = insert_playlist(&db, &bob, true).await;
        let mut track = db::Media {
            title: "Track".to_string(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                tmdb: Some(9_000_901),
                ..Default::default()
            },
            ..Default::default()
        };
        track
            .save(&db)
            .await
            .unwrap();
        for playlist in [&mine, &theirs] {
            db::MediaRelation::add_playlist_items(&db, &playlist.id, &[track.id])
                .await
                .unwrap();
        }
        let entries = async |playlist: &db::Media| {
            db::MediaRelation::get_playlist_items(&db, &playlist.id)
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.relation_id)
                .collect::<Vec<_>>()
        };
        let bobs = entries(&theirs).await;

        db::MediaRelation::delete_by_relation_ids(
            &db,
            &mine.id,
            db::RelationRole::Playlist,
            &bobs,
        )
        .await
        .unwrap();
        assert_eq!(entries(&theirs).await, bobs, "bob's entry is untouched");

        let alices = entries(&mine).await;
        db::MediaRelation::delete_by_relation_ids(
            &db,
            &mine.id,
            db::RelationRole::Playlist,
            &alices,
        )
        .await
        .unwrap();
        assert!(
            entries(&mine)
                .await
                .is_empty(),
            "her own entry is removed"
        );
    }

    /// The seeded watchlist playlist lists, adds to and removes from each
    /// user's own watchlist mark, keeps series whole and stores no entries.
    #[tokio::test]
    async fn watchlist_playlist_edits_each_users_watchlist() {
        use crate::integration_test::{
            AUTH_HEADER, auth_header_with_token, authenticated_server, seed_episode,
            seed_movie,
        };
        use http::header::HeaderValue;
        use serde_json::{Value, json};

        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let wl = db::WATCHLIST_PLAYLIST_ID;
        let past =
            Some(chrono::Utc::now().naive_utc() - chrono::Duration::days(2 * 365));
        let movie = seed_movie(&guard.0).await;
        let episode = seed_episode(&guard.0).await;
        let series_id = episode
            .grandparent_id
            .unwrap();
        sqlx::query("UPDATE media SET released_at = ? WHERE id IN (?, ?, ?)")
            .bind(past)
            .bind(movie.id)
            .bind(series_id)
            .bind(episode.id)
            .execute(db)
            .await
            .unwrap();

        let alice = auth_header_with_token(&token);
        server
            .post("/users/new")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&alice).unwrap(),
            )
            .json(&json!({ "Name": "bob", "Password": "pass1234" }))
            .await
            .assert_status_ok();
        let bob_token = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": "bob", "Pw": "pass1234" }))
            .await
            .json::<Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        let bob = auth_header_with_token(&bob_token);
        let hdr = |auth: &str| HeaderValue::from_str(auth).unwrap();
        let get = async |auth: &str, path: &str| {
            server
                .get(path)
                .add_header(http::header::AUTHORIZATION, hdr(auth))
                .await
                .json::<Value>()
        };
        let entries = async |auth: &str, path: &str| {
            get(auth, path).await["Items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| {
                    let id = |k: &str| {
                        Uuid::parse_str(
                            i[k].as_str()
                                .unwrap(),
                        )
                        .unwrap()
                    };
                    assert_eq!(id("PlaylistItemId"), id("Id"));
                    i["Name"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect::<Vec<_>>()
        };
        let user_id = |auth: &str| {
            let auth = auth.to_string();
            async move {
                get(&auth, "/users/me").await["Id"]
                    .as_str()
                    .unwrap()
                    .to_string()
            }
        };
        let (alice_id, bob_id) = (user_id(&alice).await, user_id(&bob).await);

        // Everyone lists it and may edit it, though nobody owns it.
        for (auth, uid) in [(&alice, &alice_id), (&bob, &bob_id)] {
            let lists = get(
                auth,
                "/items?IncludeItemTypes=Playlist&Recursive=true&Fields=ChildCount",
            )
            .await;
            let listed = lists["Items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| {
                    i["Id"]
                        == wl
                            .simple()
                            .to_string()
                })
                .expect("the watchlist playlist is listed while empty")
                .clone();
            assert_eq!(listed["ChildCount"], 0);
            assert_eq!(listed["MediaType"], "Video");
            assert_eq!(listed["CanDelete"], false);
            let user = get(auth, &format!("/playlists/{wl}/users/{uid}")).await;
            assert_eq!(user["CanEdit"], true);
        }

        // Alice adds a movie, then a series and an episode (not a kind it lists).
        for id in [movie.id, series_id, episode.id] {
            server
                .post(&format!("/playlists/{wl}/items?Ids={id}"))
                .add_header(http::header::AUTHORIZATION, hdr(&alice))
                .await
                .assert_status(StatusCode::NO_CONTENT);
        }
        // The movie was added a day earlier.
        sqlx::query(
            "UPDATE user_media_state SET watchlisted_at = ? WHERE media_id = ?",
        )
        .bind(chrono::Utc::now().naive_utc() - chrono::Duration::days(1))
        .bind(movie.id)
        .execute(db)
        .await
        .unwrap();
        let newest_first = ["The Wire", "Heat"];
        assert_eq!(
            entries(&alice, &format!("/playlists/{wl}/items")).await,
            newest_first
        );
        assert_eq!(
            entries(&alice, &format!("/items?ParentId={wl}")).await,
            newest_first
        );
        assert_eq!(
            get(&alice, "/items?IsWatchlist=true&Recursive=true").await["TotalRecordCount"],
            2,
            "the playlist is the watchlist mark"
        );
        assert!(
            entries(&bob, &format!("/playlists/{wl}/items"))
                .await
                .is_empty(),
            "bob sees only his own watchlist"
        );
        let counted = get(&alice, &format!("/items?Ids={wl}&Fields=ChildCount")).await;
        assert_eq!(counted["Items"][0]["ChildCount"], 2);
        let stored: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_relations WHERE left_media_id = ?",
        )
        .bind(wl)
        .fetch_one(db)
        .await
        .unwrap();
        assert_eq!(stored, 0, "no entries are stored");

        // Removing by entry id clears the mark.
        server
            .delete(&format!("/playlists/{wl}/items?EntryIds={}", movie.id))
            .add_header(http::header::AUTHORIZATION, hdr(&alice))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        assert_eq!(
            entries(&alice, &format!("/playlists/{wl}/items")).await,
            ["The Wire"]
        );

        // Name, sharing, order and the row itself stay as they are.
        server
            .post(&format!("/playlists/{wl}"))
            .add_header(http::header::AUTHORIZATION, hdr(&alice))
            .json(&json!({ "Name": "Mine" }))
            .expect_failure()
            .await
            .assert_status(StatusCode::FORBIDDEN);
        server
            .post(&format!("/playlists/{wl}/items/{series_id}/move/0"))
            .add_header(http::header::AUTHORIZATION, hdr(&alice))
            .expect_failure()
            .await
            .assert_status(StatusCode::FORBIDDEN);
        server
            .delete(&format!("/items/{wl}"))
            .add_header(http::header::AUTHORIZATION, hdr(&alice))
            .expect_failure()
            .await
            .assert_status(StatusCode::FORBIDDEN);
        assert_eq!(
            get(&alice, &format!("/playlists/{wl}/items")).await["TotalRecordCount"],
            1
        );
    }

    #[tokio::test]
    async fn playlist_items_honors_fields_query() {
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let db = &guard
            .0
            .db;
        let me: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();
        let mut pl = insert_playlist(db, &me, false).await;
        pl.user_id = Some(me.id);
        pl.save(db)
            .await
            .unwrap();

        let mut movie = db::Media {
            title: "Playlist Film".into(),
            kind: db::MediaKind::Movie,
            description: db::NonEmptyString::try_new("Secret synopsis".to_string())
                .ok(),
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt7950001".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        movie
            .save(db)
            .await
            .unwrap();
        db::MediaRelation::add_playlist_items(db, &pl.id, &[movie.id])
            .await
            .unwrap();

        let without_overview: serde_json::Value = server
            .get(&format!("/playlists/{}/items?fields=Genres", pl.id))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .json();
        assert!(without_overview["Items"][0]["Overview"].is_null());

        let with_overview: serde_json::Value = server
            .get(&format!("/playlists/{}/items?fields=Overview", pl.id))
            .add_header(http::header::AUTHORIZATION, auth)
            .await
            .json();
        assert_eq!(with_overview["Items"][0]["Overview"], "Secret synopsis");
    }

    /// Both routes that list a playlist show the reader's own watched state,
    /// and leave out what their policy hides, also from the total.
    #[tokio::test]
    async fn playlist_items_are_listed_as_the_reader_sees_them() {
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use http::header::HeaderValue;

        let (server, guard, token) = authenticated_server().await;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let db = &guard
            .0
            .db;
        let mut me: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();
        let mut pl = insert_playlist(db, &me, false).await;
        pl.user_id = Some(me.id);
        pl.save(db)
            .await
            .unwrap();
        let mut ids = vec![];
        for (n, age) in [18, 6, 6]
            .into_iter()
            .enumerate()
        {
            let mut movie = db::Media {
                title: format!("Film {n}"),
                kind: db::MediaKind::Movie,
                certification_age: Some(age),
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new(format!("tt795100{n}")).ok(),
                    ..Default::default()
                },
                ..Default::default()
            };
            movie
                .save(db)
                .await
                .unwrap();
            ids.push(movie.id);
        }
        db::MediaRelation::add_playlist_items(db, &pl.id, &ids)
            .await
            .unwrap();
        server
            .post(&format!("/userplayeditems/{}", ids[1]))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .assert_status_ok();
        server
            .post(&format!("/userfavoriteitems/{}", ids[2]))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .assert_status_ok();

        // (name, played, favourite) of each entry, and the total.
        let listed = async |page: &str| {
            let mut answers = vec![];
            for url in [
                format!("/playlists/{}/items?{page}", pl.id),
                format!("/items?parentId={}&{page}", pl.id),
            ] {
                let body: serde_json::Value = server
                    .get(&url)
                    .add_header(http::header::AUTHORIZATION, auth.clone())
                    .await
                    .json();
                let items: Vec<(String, bool, bool)> = body["Items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|i| {
                        assert!(i["PlaylistItemId"].is_string());
                        (
                            i["Name"]
                                .as_str()
                                .unwrap()
                                .to_string(),
                            i["UserData"]["Played"] == true,
                            i["UserData"]["IsFavorite"] == true,
                        )
                    })
                    .collect();
                answers.push((
                    items,
                    body["TotalRecordCount"]
                        .as_i64()
                        .unwrap(),
                ));
            }
            assert_eq!(answers[0], answers[1], "both routes agree");
            answers.remove(0)
        };
        let film = |n: usize| (format!("Film {n}"), n == 1, n == 2);
        assert_eq!(listed("").await, (vec![film(0), film(1), film(2)], 3));
        assert_eq!(listed("startIndex=1&limit=1").await, (vec![film(1)], 3));

        let mut policy = me
            .policy
            .as_ref()
            .map(|p| {
                p.0.clone()
            })
            .unwrap_or_default();
        policy.max_parental_rating = Some(12);
        me.policy = Some(sqlx::types::Json(policy));
        me.save(db)
            .await
            .unwrap();
        assert_eq!(listed("").await, (vec![film(1), film(2)], 2));
        assert_eq!(listed("startIndex=1&limit=1").await, (vec![film(2)], 2));
    }
}
