//! Playback starts and stops in the activity log, like Jellyfin's
//! `PlaybackStartLogger` and `PlaybackStopLogger`. The entry keeps the item it
//! is about; its label ("alice is playing X on Y") is built when it is read.
//! The client, IP, play method and source go in the details.

use anyhow::Result;
use async_trait::async_trait;

use crate::{
    AppContext, db,
    services::{media_tracker::series_of, stream_service::StreamService},
    signals::{Event, EventType, PlaybackContext, Subscriber},
};

pub struct PlaybackActivitySubscriber {
    pub ctx: AppContext,
}

#[async_trait]
impl Subscriber for PlaybackActivitySubscriber {
    fn key(&self) -> &'static str {
        "playback_activity"
    }

    fn events(&self) -> &[EventType] {
        &[EventType::PlaybackStarted, EventType::PlaybackStopped]
    }

    async fn handle(&self, event: Event) -> Result<()> {
        match event {
            Event::PlaybackStarted(p) => log_playback(&self.ctx, &p, false).await,
            Event::PlaybackStopped(p) => log_playback(&self.ctx, &p, true).await,
            _ => Ok(()),
        }
    }
}

async fn log_playback(
    ctx: &AppContext,
    p: &PlaybackContext,
    stopped: bool,
) -> Result<()> {
    let Some(item) = db::Media::get_by_id(&ctx.db, &p.media_id).await? else {
        return Ok(());
    };
    let Some(user) = db::User::get_by_id(&ctx.db, &p.user_id).await? else {
        return Ok(());
    };

    // Jellyfin names an episode "Series - Episode".
    let item_name = match series_of(ctx, &item).await? {
        Some(series) => format!("{} - {}", series.title, item.title),
        None => item
            .title
            .clone(),
    };
    let audio = item.kind == db::MediaKind::Track;
    let action = match (audio, stopped) {
        (false, false) => "VideoPlayback",
        (false, true) => "VideoPlaybackStopped",
        (true, false) => "AudioPlayback",
        (true, true) => "AudioPlaybackStopped",
    };
    // The release the PlaybackInfo answer selected, else the named source.
    // The reported `MediaSourceId` alone is not enough: auto-play answers
    // stamp the first source with the item id.
    let source = match StreamService::played_release(
        ctx,
        &p.session_id,
        p.media_id,
        p.media_source_id
            .as_deref(),
    )
    .filter(|id| *id != item.id)
    {
        Some(id) => db::Media::get_by_id(&ctx.db, &id)
            .await?
            .map(|m| m.title)
            .filter(|t| !t.is_empty()),
        None => None,
    };
    let details = playback_details(p, source.as_deref(), stopped);

    db::ActivityLog::insert(
        &ctx.db,
        &user.id,
        &user.username,
        action,
        None,
        None,
        Some(&p.device_id),
        Some(&p.device_name),
        Some(&details),
        Some(db::ActivityItem {
            id: &item.id,
            name: &item_name,
        }),
    )
    .await
}

/// One line per known fact: client, IP, play method, the source that played
/// and, for a stop, where it stopped.
fn playback_details(
    p: &PlaybackContext,
    source: Option<&str>,
    stopped: bool,
) -> String {
    let mut lines = vec![format!("Client: {}", p.client_name)];
    if let Some(ip) = &p.remote_endpoint {
        lines.push(format!("IP: {ip}"));
    }
    if let Some(method) = &p.play_method {
        lines.push(format!("Play method: {method}"));
    }
    if let Some(source) = source {
        lines.push(format!("Source: {source}"));
    }
    if stopped && p.position_ticks > 0 {
        let secs = p.position_ticks / 10_000_000;
        lines.push(format!(
            "Position: {}:{:02}:{:02}",
            secs / 3600,
            secs / 60 % 60,
            secs % 60
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integration_test::{
        auth_header_with_token, authenticated_server, new_test_server, seed_episode,
        seed_movie,
    };
    use remux_sdks::remux::PlayMethod;

    fn search(term: &str) -> db::ActivityLogFilter {
        db::ActivityLogFilter {
            search_term: Some(term.to_string()),
            ..Default::default()
        }
    }

    async fn playback(ctx: &AppContext, media_id: uuid::Uuid) -> PlaybackContext {
        PlaybackContext {
            user_id: db::User::get_by_username(&ctx.db, "test")
                .await
                .unwrap()
                .unwrap()
                .id,
            media_id,
            device_id: "dev-1".into(),
            device_name: "Living Room TV".into(),
            client_name: "Jellyfin Android TV".into(),
            remote_endpoint: Some("10.0.0.7".into()),
            play_method: Some(PlayMethod::DirectPlay),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn start_and_stop_are_logged_like_jellyfin() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let movie = seed_movie(ctx).await;
        let sub = PlaybackActivitySubscriber { ctx: ctx.clone() };

        let start = playback(ctx, movie.id).await;
        sub.handle(Event::PlaybackStarted(start.clone()))
            .await
            .unwrap();
        sub.handle(Event::PlaybackStopped(PlaybackContext {
            position_ticks: 3_723 * 10_000_000,
            ..start
        }))
        .await
        .unwrap();

        let (rows, total) = db::ActivityLog::list(&ctx.db, &search("Heat"), 0, 10)
            .await
            .unwrap();
        assert_eq!(total, 2);
        let entry = |action: &str| {
            rows.iter()
                .find(|r| r.action == action)
                .unwrap_or_else(|| panic!("no {action} entry in {rows:?}"))
        };
        let started = entry("VideoPlayback");
        assert_eq!(
            started
                .item_name
                .as_deref(),
            Some("Heat")
        );
        assert_eq!(
            started
                .device_name
                .as_deref(),
            Some("Living Room TV")
        );
        assert_eq!(
            started
                .item_id
                .as_deref(),
            Some(
                movie
                    .id
                    .simple()
                    .to_string()
                    .as_str()
            )
        );
        assert_eq!(
            started
                .details
                .as_deref(),
            Some("Client: Jellyfin Android TV\nIP: 10.0.0.7\nPlay method: DirectPlay")
        );
        let stopped = entry("VideoPlaybackStopped");
        assert_eq!(stopped.item_id, started.item_id);
        assert!(
            stopped
                .details
                .as_deref()
                .is_some_and(|d| d.ends_with("Position: 1:02:03")),
            "{stopped:?}"
        );
    }

    #[tokio::test]
    async fn the_first_version_keeps_its_source() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let movie = seed_movie(ctx).await;
        let release = seed_episode(ctx).await;
        // Auto-play: the answer selected `release` and stamped it with the
        // item id, so the client reports MediaSourceId == item id.
        ctx.store
            .save(
                crate::store_keys::session_selected_stream("play-1", movie.id),
                release.id,
                std::time::Duration::from_secs(60),
            );
        let sub = PlaybackActivitySubscriber { ctx: ctx.clone() };

        sub.handle(Event::PlaybackStarted(PlaybackContext {
            session_id: "play-1".into(),
            media_source_id: Some(
                movie
                    .id
                    .to_string(),
            ),
            ..playback(ctx, movie.id).await
        }))
        .await
        .unwrap();

        let (rows, _) = db::ActivityLog::list(&ctx.db, &search("Heat"), 0, 10)
            .await
            .unwrap();
        assert!(
            rows.first()
                .and_then(|r| r
                    .details
                    .as_deref())
                .is_some_and(|d| d.contains("Source: The Target")),
            "{rows:?}"
        );
    }

    #[tokio::test]
    async fn an_episode_is_named_with_its_series() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let episode = seed_episode(ctx).await;
        let sub = PlaybackActivitySubscriber { ctx: ctx.clone() };

        sub.handle(Event::PlaybackStarted(playback(ctx, episode.id).await))
            .await
            .unwrap();

        let (rows, _) = db::ActivityLog::list(&ctx.db, &search("The Target"), 0, 10)
            .await
            .unwrap();
        assert_eq!(
            rows.first()
                .and_then(|r| r
                    .item_name
                    .as_deref()),
            Some("The Wire - The Target")
        );
    }

    #[tokio::test]
    async fn the_log_endpoint_renders_jellyfin_labels() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let episode = seed_episode(ctx).await;
        let sub = PlaybackActivitySubscriber { ctx: ctx.clone() };

        let start = playback(ctx, episode.id).await;
        sub.handle(Event::PlaybackStarted(start.clone()))
            .await
            .unwrap();
        sub.handle(Event::PlaybackStopped(start))
            .await
            .unwrap();

        let resp = server
            .get("/system/activitylog/entries")
            .add_query_param("searchTerm", "The Target")
            .add_header(
                http::header::AUTHORIZATION,
                http::HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let name = |type_: &str| {
            body["Items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["Type"] == type_)
                .map(|e| e["Name"].clone())
        };
        assert_eq!(
            name("VideoPlayback"),
            Some("test is playing The Wire - The Target on Living Room TV".into())
        );
        assert_eq!(
            name("VideoPlaybackStopped"),
            Some(
                "test has finished playing The Wire - The Target on Living Room TV"
                    .into()
            )
        );
    }

    #[tokio::test]
    async fn the_log_endpoint_gives_user_ids_as_users_does() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let episode = seed_episode(ctx).await;
        let sub = PlaybackActivitySubscriber { ctx: ctx.clone() };

        let start = playback(ctx, episode.id).await;
        let user_id = start.user_id;
        sub.handle(Event::PlaybackStarted(start))
            .await
            .unwrap();

        let auth =
            http::HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let me: serde_json::Value = server
            .get("/users/me")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .json();
        let resp = server
            .get("/system/activitylog/entries")
            .add_query_param("searchTerm", "The Target")
            .add_header(http::header::AUTHORIZATION, auth)
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let entry = &body["Items"][0];
        assert_eq!(
            entry["UserId"],
            user_id
                .simple()
                .to_string()
        );
        assert_eq!(entry["UserId"], me["Id"]);
    }

    #[tokio::test]
    async fn an_unknown_item_is_not_logged() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let sub = PlaybackActivitySubscriber { ctx: ctx.clone() };

        sub.handle(Event::PlaybackStarted(
            playback(ctx, uuid::Uuid::new_v4()).await,
        ))
        .await
        .unwrap();

        let (_, total) = db::ActivityLog::list(&ctx.db, &search("Playback"), 0, 10)
            .await
            .unwrap();
        assert_eq!(total, 0);
    }
}
