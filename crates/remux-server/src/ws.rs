use async_trait::async_trait;
use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::time::Instant;
use tracing::{debug, info};
use uuid::Uuid;

use crate::{
    AppState, api,
    api::session::build_session_list,
    common::get_uuid,
    db,
    db::auth::AuthSession,
    signals::{Event, EventType, Subscriber},
};

/// Seconds a client may go without a `KeepAlive`, sent in `ForceKeepAlive`
/// when a socket opens, as Jellyfin does. Clients start their keep-alive
/// pings from that message.
const KEEP_ALIVE_TIMEOUT_SECS: u32 = 60;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub enum SessionMessageType {
    ForceKeepAlive,
    GeneralCommand,
    Sessions,
    Play,
    Playstate,
    LibraryChanged,
    UserDeleted,
    UserUpdated,
    UserDataChanged,
    SessionsStart,
    SessionsStop,
    KeepAlive,
    #[serde(other)]
    Other,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct OutboundMessage<T: Serialize> {
    message_type: SessionMessageType,
    message_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<T>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
struct LibraryUpdateInfo {
    folders_added_to: Vec<String>,
    folders_removed_from: Vec<String>,
    items_added: Vec<String>,
    items_removed: Vec<String>,
    items_updated: Vec<String>,
    collection_folders: Vec<String>,
    is_empty: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct UserDataChangeInfo {
    /// Jellyfin's dash-less form: jellyfin-web compares it to its current user
    /// id as a string and ignores the message otherwise.
    #[serde(with = "remux_utils::uuid_serde")]
    user_id: Uuid,
    user_data_list: Vec<api::UserItemDataDto>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InboundMessage {
    message_type: SessionMessageType,
    data: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub enum WsEvent {
    UserUpdated(Uuid),
    UserDeleted(Uuid),
    UserDataChanged {
        user_id: Uuid,
        item_id: Uuid,
    },
    LibraryChanged,
    SessionsChanged,
    RemotePlay {
        device_id: String,
        data: serde_json::Value,
    },
    RemotePlaystate {
        device_id: String,
        data: serde_json::Value,
    },
    RemoteCommand {
        device_id: String,
        data: serde_json::Value,
    },
}

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    session: AuthSession,
) -> impl IntoResponse {
    ws.on_upgrade(|socket| handle_socket(socket, state, session))
}

/// A user's updated account (policy, configuration, last login) goes to that
/// user's own sockets and to admins, never to every connected client.
fn receives_user_update(viewer: &db::User, user_id: Uuid) -> bool {
    viewer.id == user_id || viewer.is_admin
}

async fn handle_socket(mut socket: WebSocket, state: AppState, session: AuthSession) {
    let my_device_id = session
        .device
        .id
        .clone();
    info!(device_id = %my_device_id, "WS connection opened");
    let mut event_rx = state
        .ctx
        .ws_tx
        .subscribe();
    let mut sessions_deadline: Option<Instant> = None;
    let mut sessions_interval_ms: u64 = 10_000;

    if !send_msg(
        &mut socket,
        SessionMessageType::ForceKeepAlive,
        Some(KEEP_ALIVE_TIMEOUT_SECS),
    )
    .await
    {
        return;
    }

    loop {
        // Copy so the async block can capture without holding a borrow.
        let tick_at = sessions_deadline;

        tokio::select! {
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(inbound) = serde_json::from_str::<InboundMessage>(&text) {
                            match inbound.message_type {
                                SessionMessageType::KeepAlive => {
                                    let _ = session.device.touch(&state.ctx.db, None).await;
                                    if !send_msg::<()>(&mut socket, SessionMessageType::KeepAlive, None).await {
                                        return;
                                    }
                                }
                                SessionMessageType::SessionsStart => {
                                    let (initial_ms, interval_ms) = parse_sessions_data(inbound.data.as_ref());
                                    sessions_interval_ms = interval_ms;
                                    sessions_deadline = Some(Instant::now() + Duration::from_millis(initial_ms));
                                }
                                SessionMessageType::SessionsStop => {
                                    sessions_deadline = None;
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        debug!(device_id = %my_device_id, "WS connection closed");
                        return;
                    }
                    _ => {}
                }
            }

            _ = async {
                match tick_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let sessions = build_sessions(&state).await;
                if !send_msg(&mut socket, SessionMessageType::Sessions, Some(sessions)).await {
                    return;
                }
                sessions_deadline = Some(Instant::now() + Duration::from_millis(sessions_interval_ms));
            }

            result = event_rx.recv() => {
                match result {
                    Ok(WsEvent::UserUpdated(user_id)) if receives_user_update(&session.user, user_id) => {
                        if let Ok(Some(user)) = db::User::get_by_id(&state.ctx.db, &user_id).await {
                            let Ok(dto) = crate::api::users::user_dto(&state.ctx.db, &state.ctx.config.data_dir, user).await else {
                                continue;
                            };
                            if !send_msg(&mut socket, SessionMessageType::UserUpdated, Some(dto)).await {
                                return;
                            }
                        }
                    }
                    Ok(WsEvent::UserUpdated(_)) => {}
                    Ok(WsEvent::UserDeleted(user_id)) => {
                        if !send_msg(&mut socket, SessionMessageType::UserDeleted, Some(user_id.simple().to_string())).await {
                            return;
                        }
                    }
                    Ok(WsEvent::UserDataChanged { user_id, item_id }) if user_id == session.user.id => {
                        let user_data_list = user_data_change_list(&state.ctx.db, &session.user, item_id).await;
                        if !user_data_list.is_empty()
                            && !send_msg(
                                &mut socket,
                                SessionMessageType::UserDataChanged,
                                Some(UserDataChangeInfo { user_id, user_data_list }),
                            )
                            .await
                        {
                            return;
                        }
                    }
                    Ok(WsEvent::UserDataChanged { .. }) => {}
                    Ok(WsEvent::LibraryChanged) => {
                        if !send_msg(
                            &mut socket,
                            SessionMessageType::LibraryChanged,
                            Some(LibraryUpdateInfo {
                                is_empty: true,
                                ..Default::default()
                            }),
                        ).await {
                            return;
                        }
                    }
                    Ok(WsEvent::SessionsChanged) => {
                        let sessions = build_sessions(&state).await;
                        if !send_msg(&mut socket, SessionMessageType::Sessions, Some(sessions)).await {
                            return;
                        }
                    }
                    Ok(WsEvent::RemotePlay { device_id, data }) if device_id == my_device_id => {
                        info!(device_id = %device_id, "delivering Play to WS client");
                        if !send_msg(&mut socket, SessionMessageType::Play, Some(data)).await {
                            return;
                        }
                    }
                    Ok(WsEvent::RemotePlaystate { device_id, data }) if device_id == my_device_id => {
                        info!(device_id = %device_id, "delivering Playstate to WS client");
                        if !send_msg(&mut socket, SessionMessageType::Playstate, Some(data)).await {
                            return;
                        }
                    }
                    Ok(WsEvent::RemoteCommand { device_id, data }) if device_id == my_device_id => {
                        info!(device_id = %device_id, "delivering GeneralCommand to WS client");
                        if !send_msg(&mut socket, SessionMessageType::GeneralCommand, Some(data)).await {
                            return;
                        }
                    }
                    Ok(WsEvent::RemotePlay { device_id, .. }) => {
                        info!(target = %device_id, me = %my_device_id, "RemotePlay not for this connection");
                    }
                    Ok(WsEvent::RemotePlaystate { .. } | WsEvent::RemoteCommand { .. }) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        }
    }
}

/// The user data a `UserDataChanged` message carries for a change to
/// `item_id`: the item's, then its parent's, as Jellyfin's
/// `UserDataChangeNotifier` goes "up one level for indicators", so a season's
/// unplayed count follows its episodes. Read through `get_by_filter`, as item
/// responses are, so folders carry their counts under the release threshold.
/// That threshold also leaves out rows themselves (an item with no date, a
/// recent theatrical movie), and those still get their own user data.
async fn user_data_change_list(
    db: &sqlx::SqlitePool,
    user: &db::User,
    item_id: Uuid,
) -> Vec<api::UserItemDataDto> {
    let Ok(Some(media)) = db::Media::get_by_id(db, &item_id).await else {
        return vec![];
    };
    let ids: Vec<Uuid> = std::iter::once(media.id)
        .chain(media.parent_id)
        .collect();
    let release_threshold = db::Settings::get_config_or_default(db)
        .await
        .release_date_threshold();
    let filtered = db::Media::get_by_filter(
        db,
        &db::MediaFilter {
            id: Some(ids.clone()),
            include_user_state: true,
            user_id: Some(user.id),
            digital_released_before: release_threshold,
            ..Default::default()
        },
    )
    .await
    .map(|result| result.records)
    .unwrap_or_default();
    let mut list = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(row) = filtered
            .iter()
            .find(|m| m.id == id)
        {
            list.push(api::user_data_dto(row));
            continue;
        }
        let row = if id == media.id {
            Some(media.clone())
        } else {
            db::Media::get_by_id(db, &id)
                .await
                .ok()
                .flatten()
        };
        let Some(mut row) = row else {
            continue;
        };
        row.user_state = db::UserMediaState::get_by_user_and_media(db, user, &row)
            .await
            .ok()
            .flatten();
        list.push(api::user_data_dto(&row));
    }
    list
}

async fn send_msg<T: Serialize>(
    socket: &mut WebSocket,
    message_type: SessionMessageType,
    data: Option<T>,
) -> bool {
    let msg = OutboundMessage {
        message_type,
        message_id: get_uuid(),
        data,
    };
    match serde_json::to_string(&msg) {
        Ok(json) => socket
            .send(Message::Text(json.into()))
            .await
            .is_ok(),
        Err(_) => false,
    }
}

/// Parse "initialMs,intervalMs" from SessionsStart data.
/// Falls back to (0, 10_000) if parsing fails.
fn parse_sessions_data(data: Option<&serde_json::Value>) -> (u64, u64) {
    let s = data
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let mut parts = s.splitn(2, ',');
    let initial = parts
        .next()
        .and_then(|v| {
            v.trim()
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(0);
    let interval = parts
        .next()
        .and_then(|v| {
            v.trim()
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(10_000);
    (initial, interval)
}

async fn build_sessions(state: &AppState) -> Vec<api::SessionInfoDto> {
    build_session_list(state, Some(Duration::from_secs(120)), None, false)
        .await
        .unwrap_or_default()
}

pub struct WebSocketSubscriber {
    pub ws_tx: tokio::sync::broadcast::Sender<WsEvent>,
}

#[async_trait]
impl Subscriber for WebSocketSubscriber {
    fn key(&self) -> &'static str {
        "websocket"
    }

    fn events(&self) -> &[EventType] {
        &[
            EventType::UserUpdated,
            EventType::UserDeleted,
            EventType::MarkPlayed,
            EventType::MarkUnplayed,
            EventType::MarkFavorite,
            EventType::UnmarkFavorite,
            EventType::UserFlagChanged,
            EventType::UserDataSaved,
            EventType::Rating,
            EventType::PlaybackStopped,
            EventType::LibraryChanged,
            EventType::SessionsChanged,
            EventType::RemotePlay,
            EventType::RemotePlaystate,
            EventType::RemoteCommand,
        ]
    }

    async fn handle(&self, event: Event) -> anyhow::Result<()> {
        let ws_event = match event {
            Event::UserUpdated(i) => WsEvent::UserUpdated(i.user_id),
            Event::UserDeleted(i) => WsEvent::UserDeleted(i.user_id),
            Event::MarkPlayed(i) => WsEvent::UserDataChanged {
                user_id: i.user_id,
                item_id: i.media_id,
            },
            Event::MarkUnplayed(i) => WsEvent::UserDataChanged {
                user_id: i.user_id,
                item_id: i.media_id,
            },
            Event::MarkFavorite(i) => WsEvent::UserDataChanged {
                user_id: i.user_id,
                item_id: i.media_id,
            },
            Event::UnmarkFavorite(i) => WsEvent::UserDataChanged {
                user_id: i.user_id,
                item_id: i.media_id,
            },
            Event::UserFlagChanged(i) => WsEvent::UserDataChanged {
                user_id: i.user_id,
                item_id: i.media_id,
            },
            Event::UserDataSaved(i) => WsEvent::UserDataChanged {
                user_id: i.user_id,
                item_id: i.media_id,
            },
            Event::Rating(i) => WsEvent::UserDataChanged {
                user_id: i.user_id,
                item_id: i.media_id,
            },
            Event::PlaybackStopped(i) => WsEvent::UserDataChanged {
                user_id: i.user_id,
                item_id: i.media_id,
            },
            Event::LibraryChanged => WsEvent::LibraryChanged,
            Event::SessionsChanged => WsEvent::SessionsChanged,
            Event::RemotePlay(i) => WsEvent::RemotePlay {
                device_id: i.device_id,
                data: i.data,
            },
            Event::RemotePlaystate(i) => WsEvent::RemotePlaystate {
                device_id: i.device_id,
                data: i.data,
            },
            Event::RemoteCommand(i) => WsEvent::RemoteCommand {
                device_id: i.device_id,
                data: i.data,
            },
            _ => return Ok(()),
        };
        let _ = self
            .ws_tx
            .send(ws_event);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GHSA-xxxr: another user's account update is not sent to a non-admin.
    #[test]
    fn only_the_user_and_admins_receive_a_user_update() {
        let user = |is_admin| db::User {
            id: Uuid::new_v4(),
            is_admin,
            ..Default::default()
        };
        let (alice, admin, bob) = (user(false), user(true), Uuid::new_v4());
        assert!(super::receives_user_update(&alice, alice.id));
        assert!(!super::receives_user_update(&alice, bob));
        assert!(super::receives_user_update(&admin, bob));
    }

    #[test]
    fn library_update_info_uses_jellyfin_message_shape() {
        let value = serde_json::to_value(LibraryUpdateInfo {
            is_empty: true,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(value["ItemsAdded"], serde_json::json!([]));
        assert_eq!(value["ItemsRemoved"], serde_json::json!([]));
        assert_eq!(value["ItemsUpdated"], serde_json::json!([]));
        assert_eq!(value["FoldersAddedTo"], serde_json::json!([]));
        assert_eq!(value["FoldersRemovedFrom"], serde_json::json!([]));
        assert_eq!(value["CollectionFolders"], serde_json::json!([]));
        assert_eq!(value["IsEmpty"], true);
    }

    #[test]
    fn force_keep_alive_carries_the_timeout_in_seconds() {
        let value = serde_json::to_value(OutboundMessage {
            message_type: SessionMessageType::ForceKeepAlive,
            message_id: Uuid::new_v4(),
            data: Some(KEEP_ALIVE_TIMEOUT_SECS),
        })
        .unwrap();

        assert_eq!(value["MessageType"], "ForceKeepAlive");
        assert_eq!(value["Data"], 60);
    }

    async fn test_user(ctx: &crate::AppContext) -> db::User {
        sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(&ctx.db)
            .await
            .unwrap()
    }

    /// An episode's change lists the episode, then its season with the
    /// season's unplayed count, as Jellyfin goes up one level.
    #[tokio::test]
    async fn a_change_lists_the_item_then_its_parent_with_its_count() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = test_user(ctx).await;
        let mut episode = crate::integration_test::seed_episode(ctx).await;
        // Released, so the season counts it as unplayed.
        episode.released_at =
            Some(chrono::Utc::now().naive_utc() - chrono::Duration::days(30));
        episode
            .save(&ctx.db)
            .await
            .unwrap();
        let season = episode
            .parent_id
            .unwrap();

        let list = user_data_change_list(&ctx.db, &user, episode.id).await;

        let ids: Vec<Uuid> = list
            .iter()
            .map(|d| d.item_id)
            .collect();
        assert_eq!(ids, vec![episode.id, season]);
        assert_eq!(list[1].unplayed_item_count, Some(1));
    }

    /// The release threshold leaves out an item with no date, and a theatrical
    /// movie under a year old with no digital date: their change still goes
    /// out with their own user data.
    #[tokio::test]
    async fn a_change_to_an_item_the_threshold_leaves_out_still_lists_it() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = test_user(ctx).await;
        let episode = crate::integration_test::seed_episode(ctx).await;
        let mut movie = crate::integration_test::seed_movie(ctx).await;
        movie.released_at =
            Some(chrono::Utc::now().naive_utc() - chrono::Duration::days(30));
        movie.digital_released_at = None;
        movie
            .save(&ctx.db)
            .await
            .unwrap();

        for media in [&episode, &movie] {
            media
                .mark_favorite(&ctx.db, &user)
                .await
                .unwrap();
            let list = user_data_change_list(&ctx.db, &user, media.id).await;

            let item = list
                .first()
                .unwrap_or_else(|| panic!("{} not listed", media.title));
            assert_eq!(item.item_id, media.id);
            assert!(item.is_favorite, "{}", media.title);
        }
    }

    #[test]
    fn user_data_change_info_uses_jellyfin_message_shape() {
        let user_id = Uuid::new_v4();
        let item_id = Uuid::new_v4();
        let value = serde_json::to_value(UserDataChangeInfo {
            user_id,
            user_data_list: vec![api::UserItemDataDto {
                item_id,
                ..Default::default()
            }],
        })
        .unwrap();

        assert_eq!(
            value["UserId"],
            user_id
                .simple()
                .to_string()
        );
        assert_eq!(
            value["UserDataList"][0]["ItemId"],
            item_id
                .simple()
                .to_string()
        );
    }
}
