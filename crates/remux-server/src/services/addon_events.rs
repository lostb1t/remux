//! Tells addons what users watch, through Stremio's `player` and `library`
//! resources. Those look like the other resources, but the addon is told
//! something instead of asked for something, and its answer isn't used.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use async_trait::async_trait;
use remux_sdks::stremio::{MediaType, ResourceRef, ResourceType};
use tracing::warn;
use uuid::Uuid;

use crate::{
    AppContext,
    addons::AddonEvent,
    db,
    services::media_tracker::series_of,
    signals::{Event, EventType, PlaybackContext, Subscriber},
};

/// How long an addon gets to take one event.
const EVENT_TIMEOUT: Duration = Duration::from_secs(10);

/// The most episodes one `library` event names, as in Stremio.
const MAX_VIDEO_IDS: usize = 100;

/// What a user did, before it is put in an addon's ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Activity {
    Player {
        action: PlayerAction,
        position_ms: i64,
        /// Remux counts this stop as having watched the item.
        finished: bool,
    },
    Library(LibraryAction),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum_macros::Display)]
#[strum(serialize_all = "camelCase")]
enum PlayerAction {
    Start,
    Pause,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum_macros::Display)]
#[strum(serialize_all = "camelCase")]
enum LibraryAction {
    LibraryAdd,
    LibraryRemove,
    Watched,
    Unwatched,
}

impl Activity {
    fn player(action: PlayerAction, p: &PlaybackContext) -> Self {
        Self::Player {
            action,
            position_ms: p
                .position_ticks
                .max(0)
                / 10_000,
            finished: p.played,
        }
    }

    fn resource(self) -> ResourceType {
        match self {
            Self::Player { .. } => ResourceType::Player,
            Self::Library(_) => ResourceType::Library,
        }
    }
}

/// Who did what to which item, or `None` for an event addons aren't told about.
fn activity(event: &Event) -> Option<(Uuid, Uuid, Activity)> {
    Some(match event {
        Event::PlaybackStarted(p) => (
            p.user_id,
            p.media_id,
            Activity::player(PlayerAction::Start, p),
        ),
        Event::PlaybackProgress(p) => {
            let action = if p.is_paused {
                PlayerAction::Pause
            } else {
                PlayerAction::Start
            };
            (p.user_id, p.media_id, Activity::player(action, p))
        }
        Event::PlaybackStopped(p) => (
            p.user_id,
            p.media_id,
            Activity::player(PlayerAction::Stop, p),
        ),
        Event::MarkPlayed(i) => (
            i.user_id,
            i.media_id,
            Activity::Library(LibraryAction::Watched),
        ),
        Event::MarkUnplayed(i) => (
            i.user_id,
            i.media_id,
            Activity::Library(LibraryAction::Unwatched),
        ),
        Event::UserFlagChanged(i) if i.flag == db::UserFlag::Watchlist => {
            let action = if i.on {
                LibraryAction::LibraryAdd
            } else {
                LibraryAction::LibraryRemove
            };
            (i.user_id, i.media_id, Activity::Library(action))
        }
        _ => return None,
    })
}

pub struct AddonEventSubscriber {
    ctx: AppContext,
    /// One per addon: an addon hears of things in the order they happened, and
    /// a slow one doesn't hold up the others.
    queues: Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
}

impl AddonEventSubscriber {
    pub fn new(ctx: AppContext) -> Self {
        Self {
            ctx,
            queues: Default::default(),
        }
    }

    fn queue(&self, addon_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        self.queues
            .lock()
            .unwrap()
            .entry(addon_id)
            .or_default()
            .clone()
    }
}

#[async_trait]
impl Subscriber for AddonEventSubscriber {
    fn key(&self) -> &'static str {
        "addon_events"
    }

    fn events(&self) -> &[EventType] {
        &[
            EventType::PlaybackStarted,
            EventType::PlaybackProgress,
            EventType::PlaybackStopped,
            EventType::MarkPlayed,
            EventType::MarkUnplayed,
            EventType::UserFlagChanged,
        ]
    }

    async fn handle(&self, event: Event) -> Result<()> {
        let Some((user_id, media_id, activity)) = activity(&event) else {
            return Ok(());
        };
        let addons = self
            .ctx
            .addons
            .event_addons(
                &self
                    .ctx
                    .db,
                user_id,
                &activity.resource(),
            )
            .await;
        if addons.is_empty() {
            return Ok(());
        }
        let Some(item) = Item::load(&self.ctx, media_id, activity).await? else {
            return Ok(());
        };

        futures::future::join_all(
            addons
                .iter()
                .filter(|(runtime, _)| {
                    runtime.supports_type(
                        &item
                            .media
                            .kind,
                    )
                })
                .map(async |(runtime, resource)| {
                    let Some(addon) = &runtime
                        .caps
                        .event
                    else {
                        return;
                    };
                    let events = item.events(activity, resource);
                    if events.is_empty() {
                        return;
                    }
                    let queue = self.queue(
                        runtime
                            .row
                            .id,
                    );
                    let _turn = queue
                        .lock()
                        .await;
                    for event in &events {
                        // Sent once: a late or repeated event would show
                        // something playing that has stopped.
                        let sent = tokio::time::timeout(
                            EVENT_TIMEOUT,
                            addon.send_event(event),
                        )
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out")));
                        if let Err(e) = sent {
                            warn!(
                                addon = %runtime.row.name,
                                resource = %event.resource,
                                error = %e,
                                "addon event failed"
                            );
                        }
                    }
                }),
        )
        .await;
        Ok(())
    }
}

/// The item an event is about, with what is needed to name it to an addon.
struct Item {
    media: db::Media,
    /// The series of an episode or season.
    series: Option<db::Media>,
    /// The episodes that were marked with a season.
    episodes: Vec<db::Media>,
}

impl Item {
    async fn load(
        ctx: &AppContext,
        media_id: Uuid,
        activity: Activity,
    ) -> Result<Option<Self>> {
        let Some(media) = db::Media::get_by_id(&ctx.db, &media_id).await? else {
            return Ok(None);
        };
        let series = series_of(ctx, &media).await?;
        let episodes = match activity {
            Activity::Library(action) if media.kind == db::MediaKind::Season => {
                // Marking a season watched marks only what is out.
                let threshold = match action {
                    LibraryAction::Watched => {
                        db::Settings::get_config_or_default(&ctx.db)
                            .await
                            .release_date_threshold()
                    }
                    _ => None,
                };
                media
                    .season_episodes(&ctx.db, threshold)
                    .await?
            }
            _ => Vec::new(),
        };
        Ok(Some(Self {
            media,
            series,
            episodes,
        }))
    }

    /// The requests that tell an addon about `activity`, or none when it can't
    /// know the item: `resource` limits the types and ids it takes.
    fn events(&self, activity: Activity, resource: &ResourceRef) -> Vec<AddonEvent> {
        let prefixes = resource
            .id_prefixes
            .as_deref();
        let series_ids = self
            .series
            .as_ref()
            .map(|s| &s.external_ids);
        let event =
            |media: &db::Media, id: String, extra: Vec<(&'static str, String)>| {
                let type_ = media_type(media, &id);
                (resource
                    .types
                    .is_empty()
                    || resource
                        .types
                        .contains(&type_.to_string()))
                .then(|| AddonEvent {
                    resource: activity.resource(),
                    type_,
                    id,
                    extra,
                })
            };

        match activity {
            Activity::Player {
                action,
                position_ms,
                finished,
            } => {
                let Some(id) = pick_id(
                    self.media
                        .candidate_ids(series_ids),
                    prefixes,
                ) else {
                    return Vec::new();
                };
                let duration_ms = self
                    .media
                    .runtime
                    .unwrap_or(0)
                    .max(0)
                    * 1000;
                // Some clients report a finished video at 0.
                let position_ms = if finished && position_ms == 0 {
                    duration_ms
                } else {
                    position_ms
                };
                event(
                    self.series
                        .as_ref()
                        .unwrap_or(&self.media),
                    id,
                    vec![
                        ("action", action.to_string()),
                        ("currentTime", position_ms.to_string()),
                        ("duration", duration_ms.to_string()),
                    ],
                )
                .into_iter()
                .collect()
            }
            Activity::Library(action) => {
                let marks =
                    matches!(action, LibraryAction::Watched | LibraryAction::Unwatched);
                // A library entry is a movie or a whole series. Marking an
                // episode or season names the series and which episodes.
                let (entry, episodes) = match (
                    &self
                        .media
                        .kind,
                    &self.series,
                ) {
                    (db::MediaKind::Movie | db::MediaKind::Series, _) => {
                        (&self.media, None)
                    }
                    (db::MediaKind::Episode, Some(series)) if marks => {
                        (series, Some(std::slice::from_ref(&self.media)))
                    }
                    (db::MediaKind::Season, Some(series)) if marks => (
                        series,
                        Some(
                            self.episodes
                                .as_slice(),
                        ),
                    ),
                    _ => return Vec::new(),
                };
                let Some(id) = pick_id(entry.candidate_ids(None), prefixes) else {
                    return Vec::new();
                };
                let action = ("action", action.to_string());
                let Some(episodes) = episodes else {
                    return event(entry, id, vec![action])
                        .into_iter()
                        .collect();
                };
                let video_ids: Vec<String> = episodes
                    .iter()
                    .filter_map(|episode| {
                        let ids = episode.candidate_ids(Some(&entry.external_ids));
                        // In the same numbering as the series, when it has one.
                        ids.iter()
                            .find(|video| {
                                video
                                    .strip_prefix(&id)
                                    .is_some_and(|rest| rest.starts_with(':'))
                            })
                            .cloned()
                            .or_else(|| pick_id(ids, prefixes))
                    })
                    .collect();
                video_ids
                    .chunks(MAX_VIDEO_IDS)
                    .filter_map(|ids| {
                        event(
                            entry,
                            id.clone(),
                            vec![action.clone(), ("videoId", ids.join(","))],
                        )
                    })
                    .collect()
            }
        }
    }
}

/// The id to name an item by: one the addon takes, and of those the IMDb one,
/// which every addon can look up.
fn pick_id(ids: Vec<String>, prefixes: Option<&[String]>) -> Option<String> {
    let ids: Vec<String> = ids
        .into_iter()
        .filter(|id| {
            prefixes.is_none_or(|prefixes| {
                prefixes
                    .iter()
                    .any(|p| id.starts_with(p.as_str()))
            })
        })
        .collect();
    ids.iter()
        .find(|id| id.starts_with("tt"))
        .or(ids.first())
        .cloned()
}

/// The Stremio type that goes with `id`. An addon's own type, like "anime",
/// only goes with that addon's own id.
fn media_type(media: &db::Media, id: &str) -> MediaType {
    let own_id = media
        .external_ids
        .custom_stremio_id
        .as_deref()
        .is_some_and(|own| id.starts_with(own));
    if own_id {
        media
            .external_ids
            .stremio_media_type(&media.kind)
    } else {
        MediaType::from(&media.kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        addons::{Addon, AddonPresetRef},
        integration_test::{new_test_server, seed_episode, seed_movie},
        signals::{MarkPlayedInfo, MarkUnplayedInfo, UserFlagChangedInfo},
    };
    use httpmock::{Method::GET, MockServer};
    use serde_json::json;

    const BOTH: [ResourceType; 2] = [ResourceType::Player, ResourceType::Library];

    /// An addon at `server` that is told about activity when `resources` says
    /// so, whatever its manifest lists.
    async fn install(
        ctx: &AppContext,
        server: &MockServer,
        token: &str,
        resources: &[ResourceType],
        is_default: bool,
    ) -> Uuid {
        server.mock(|when, then| {
            when.method(GET)
                .path(format!("/{token}/manifest.json"));
            then.status(200)
                .json_body(json!({
                    "id": "org.test", "name": "Test", "version": "1.0.0",
                    "resources": ["player", "library"],
                    "types": ["movie", "series"], "idPrefixes": ["tt"],
                    "catalogs": [],
                }));
        });
        let now = chrono::Utc::now().naive_utc();
        let addon = Addon {
            id: crate::common::get_uuid(),
            name: token.into(),
            preset: AddonPresetRef {
                kind: "stremio".into(),
                config: json!({
                    "manifest_url": server.url(format!("/{token}/manifest.json?lang=nl"))
                })
                .into(),
            },
            resources: resources.to_vec(),
            types: None,
            enabled: true,
            priority: 0,
            created_at: now,
            updated_at: now,
            system: false,
            is_default,
            http_redirect_stream: false,
            subtitle_extraction: false,
            probe_on_scan: false,
            seek_previews: false,
            service_filter: vec![],
        };
        addon
            .insert(&ctx.db)
            .await
            .unwrap();
        ctx.addons
            .reload(&ctx.db, &ctx.config)
            .await
            .unwrap();
        addon.id
    }

    async fn user_id(ctx: &AppContext) -> Uuid {
        db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap()
            .id
    }

    async fn send(ctx: &AppContext, event: Event) {
        AddonEventSubscriber::new(ctx.clone())
            .handle(event)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn playback_is_sent_as_stremio_does() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let server = MockServer::start();
        install(ctx, &server, "a", &BOTH, true).await;
        let movie = seed_movie(ctx).await;
        let duration = movie
            .runtime
            .unwrap()
            * 1000;
        let event = |action: &str, ms: i64| {
            server.mock(|when, then| {
                when.method(GET)
                    .path(format!(
                        "/a/player/movie/tt0113277/action={action}&currentTime={ms}&duration={duration}.json"
                    ))
                    .query_param("lang", "nl");
                then.status(200)
                    .json_body(json!({ "success": true }));
            })
        };
        let started = event("start", 0);
        let paused = event("pause", 60_000);
        let resumed = event("start", 60_000);
        let stopped = event("stop", 90_500);
        let finished = event("stop", duration);

        let at = |ms: i64| PlaybackContext {
            media_id: movie.id,
            position_ticks: ms * 10_000,
            ..Default::default()
        };
        let user_id = user_id(ctx).await;
        for event in [
            Event::PlaybackStarted(PlaybackContext { user_id, ..at(0) }),
            Event::PlaybackProgress(PlaybackContext {
                user_id,
                is_paused: true,
                ..at(60_000)
            }),
            Event::PlaybackProgress(PlaybackContext {
                user_id,
                ..at(60_000)
            }),
            Event::PlaybackStopped(PlaybackContext {
                user_id,
                ..at(90_500)
            }),
            // Finished, reported at 0.
            Event::PlaybackStopped(PlaybackContext {
                user_id,
                played: true,
                ..at(0)
            }),
        ] {
            send(ctx, event).await;
        }
        for mock in [started, paused, resumed, stopped, finished] {
            mock.assert_hits(1);
        }
    }

    #[tokio::test]
    async fn marks_name_the_series_and_its_episodes() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let server = MockServer::start();
        install(ctx, &server, "a", &BOTH, true).await;
        let episode = seed_episode(ctx).await;
        let user_id = user_id(ctx).await;
        let event = |path: &str| {
            server.mock(|when, then| {
                when.method(GET)
                    .path(format!("/a/library/series/tt0306414/{path}.json"));
                then.status(200)
                    .json_body(json!({}));
            })
        };
        let one = event("action=watched&videoId=tt0306414:1:1");
        let season = event("action=unwatched&videoId=tt0306414:1:1");
        let series = event("action=watched");
        let added = event("action=libraryAdd");
        let removed = event("action=libraryRemove");

        let watched =
            |media_id| Event::MarkPlayed(MarkPlayedInfo { user_id, media_id });
        let series_id = episode
            .grandparent_id
            .unwrap();
        let flag = |flag, on| {
            Event::UserFlagChanged(UserFlagChangedInfo {
                user_id,
                media_id: series_id,
                flag,
                on,
            })
        };
        for event in [
            watched(episode.id),
            Event::MarkUnplayed(MarkUnplayedInfo {
                user_id,
                media_id: episode
                    .parent_id
                    .unwrap(),
            }),
            watched(series_id),
            flag(db::UserFlag::Watchlist, true),
            flag(db::UserFlag::Watchlist, false),
            // Not something Stremio has.
            flag(db::UserFlag::Ignored, true),
        ] {
            send(ctx, event).await;
        }
        for mock in [one, season, series, added, removed] {
            mock.assert_hits(1);
        }
    }

    #[tokio::test]
    async fn only_addons_switched_on_for_the_user_hear_of_it() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let server = MockServer::start();
        // In its manifest, but not switched on.
        install(ctx, &server, "off", &[ResourceType::Stream], true).await;
        // Only one of the two.
        install(ctx, &server, "player", &[ResourceType::Player], true).await;
        // Someone else's own addon.
        install(ctx, &server, "other", &BOTH, false).await;
        install(ctx, &server, "on", &BOTH, true).await;
        let events = |token: &str| {
            server.mock(|when, then| {
                when.method(GET)
                    .path_contains(format!("/{token}/library/"));
                then.status(200)
                    .json_body(json!({}));
            })
        };
        let silent = [events("off"), events("player"), events("other")];
        let on = events("on");

        let movie = seed_movie(ctx).await;
        send(
            ctx,
            Event::MarkPlayed(MarkPlayedInfo {
                user_id: user_id(ctx).await,
                media_id: movie.id,
            }),
        )
        .await;
        for mock in silent {
            mock.assert_hits(0);
        }
        on.assert_hits(1);
    }

    #[tokio::test]
    async fn a_failing_addon_is_asked_once_and_others_still_hear_of_it() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let server = MockServer::start();
        install(ctx, &server, "broken", &BOTH, true).await;
        install(ctx, &server, "fine", &BOTH, true).await;
        let events = |token: &str, status: u16| {
            server.mock(|when, then| {
                when.method(GET)
                    .path_contains(format!("/{token}/library/"));
                then.status(status)
                    .body("not json");
            })
        };
        let broken = events("broken", 500);
        let fine = events("fine", 200);
        let movie = seed_movie(ctx).await;
        send(
            ctx,
            Event::MarkPlayed(MarkPlayedInfo {
                user_id: user_id(ctx).await,
                media_id: movie.id,
            }),
        )
        .await;
        broken.assert_hits(1);
        fine.assert_hits(1);
    }

    fn resource(types: &[&str], prefixes: Option<&[&str]>) -> ResourceRef {
        let strings = |v: &[&str]| {
            v.iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        };
        ResourceRef {
            name: ResourceType::Library,
            types: strings(types),
            id_prefixes: prefixes.map(strings),
        }
    }

    #[test]
    fn items_the_addon_does_not_take_are_left_out() {
        let item = Item {
            media: db::Media {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new("tt1".to_string()).ok(),
                    custom_stremio_id: Some("fk:27".into()),
                    custom_stremio_type: Some("anime".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            series: None,
            episodes: vec![],
        };
        let sent = |types: &[&str], prefixes: Option<&[&str]>| {
            item.events(
                Activity::Library(LibraryAction::Watched),
                &resource(types, prefixes),
            )
            .into_iter()
            .map(|e| format!("{}/{}", e.type_, e.id))
            .collect::<Vec<_>>()
        };
        assert_eq!(sent(&[], None), ["series/tt1"]);
        assert_eq!(sent(&["series"], Some(&["tt"])), ["series/tt1"]);
        // An addon's own ids come with its own type.
        assert_eq!(sent(&["anime"], Some(&["fk:"])), ["anime/fk:27"]);
        assert!(sent(&["movie"], None).is_empty());
        assert!(sent(&["series"], Some(&["yt_id:"])).is_empty());
    }

    #[test]
    fn a_long_season_is_split_up() {
        let series = db::Media {
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt1".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        let item = Item {
            media: db::Media {
                kind: db::MediaKind::Season,
                idx: Some(1),
                ..Default::default()
            },
            series: Some(series),
            episodes: (1..=250)
                .map(|n| db::Media {
                    kind: db::MediaKind::Episode,
                    parent_idx: Some(1),
                    idx: Some(n),
                    ..Default::default()
                })
                .collect(),
        };
        let events = item.events(
            Activity::Library(LibraryAction::Watched),
            &resource(&["series"], None),
        );
        let counts: Vec<_> = events
            .iter()
            .map(|e| {
                e.extra[1]
                    .1
                    .split(',')
                    .count()
            })
            .collect();
        assert_eq!(counts, [100, 100, 50]);
        assert!(
            events
                .iter()
                .all(|e| e.id == "tt1")
        );
        // A season isn't a library entry of its own.
        assert!(
            item.events(
                Activity::Library(LibraryAction::LibraryAdd),
                &resource(&["series"], None),
            )
            .is_empty()
        );
    }
}
