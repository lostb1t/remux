//! Playback starts and stops in the activity log, like Jellyfin's
//! `PlaybackStartLogger` and `PlaybackStopLogger`: "alice is playing X on Y",
//! with the client, play method and source in the details.

use anyhow::Result;
use async_trait::async_trait;

use crate::{
    AppContext, db,
    services::media_tracker::series_of,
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
    let name = if stopped {
        format!(
            "{} has finished playing {item_name} on {}",
            user.username, p.device_name
        )
    } else {
        format!(
            "{} is playing {item_name} on {}",
            user.username, p.device_name
        )
    };

    let source = match p
        .media_source_id
        .as_deref()
        .and_then(|id| {
            id.parse()
                .ok()
        })
        .filter(|id| *id != item.id)
    {
        Some(id) => db::Media::get_by_id(&ctx.db, &id)
            .await?
            .map(|m| m.title)
            .filter(|t| !t.is_empty()),
        None => None,
    };
    let details = playback_details(p, source.as_deref(), stopped);

    db::ActivityLog::insert_playback(
        &ctx.db,
        &db::PlaybackActivity {
            user_id: &user.id,
            user_name: &user.username,
            action,
            name: &name,
            item_id: &item.id,
            device_id: &p.device_id,
            device_name: &p.device_name,
            details: Some(&details),
        },
    )
    .await
}

/// One line per known fact: client, play method, the source that played
/// and, for a stop, where it stopped.
fn playback_details(
    p: &PlaybackContext,
    source: Option<&str>,
    stopped: bool,
) -> String {
    let mut lines = vec![format!("Client: {}", p.client_name)];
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
    use crate::integration_test::{new_test_server, seed_episode, seed_movie};
    use remux_sdks::remux::PlayMethod;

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

        let (rows, total) = db::ActivityLog::list(&ctx.db, 0, 10, Some("Heat"))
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
                .name
                .as_deref(),
            Some("test is playing Heat on Living Room TV")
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
            Some("Client: Jellyfin Android TV\nPlay method: DirectPlay")
        );
        let stopped = entry("VideoPlaybackStopped");
        assert_eq!(
            stopped
                .name
                .as_deref(),
            Some("test has finished playing Heat on Living Room TV")
        );
        assert!(
            stopped
                .details
                .as_deref()
                .is_some_and(|d| d.ends_with("Position: 1:02:03")),
            "{stopped:?}"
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

        let (rows, _) = db::ActivityLog::list(&ctx.db, 0, 10, Some("The Target"))
            .await
            .unwrap();
        assert_eq!(
            rows.first()
                .and_then(|r| r
                    .name
                    .as_deref()),
            Some("test is playing The Wire - The Target on Living Room TV")
        );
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

        let (_, total) = db::ActivityLog::list(&ctx.db, 0, 10, Some("Playback"))
            .await
            .unwrap();
        assert_eq!(total, 0);
    }
}
