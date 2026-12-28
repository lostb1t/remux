//! `/LiveTv/Recordings`: the finished live TV recordings.

use axum::{
    Json,
    extract::{Path, State},
    response::{IntoResponse, Response},
};
use axum_anyhow::ApiResult as Result;
use axum_extra::extract::Query;
use http::StatusCode;
use remux_macros::{delete, get, query};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use super::live_tv_timers::require_management;
use crate::{
    AppState, OptionExt, ResultExt, api, db,
    db::auth::{AuthSession, TargetUser},
    services::{recording, recording::delete_recording},
};

#[query]
pub struct RecordingsQuery {
    pub channel_id: Option<Uuid>,
    pub start_index: Option<u32>,
    pub limit: Option<u32>,
    pub series_timer_id: Option<Uuid>,
    pub is_in_progress: Option<bool>,
    pub is_movie: Option<bool>,
    pub is_series: Option<bool>,
    pub is_kids: Option<bool>,
    pub is_sports: Option<bool>,
    pub is_news: Option<bool>,
}

impl RecordingsQuery {
    fn matches(&self, recording: &db::Media, channel_id: Option<Uuid>) -> bool {
        let kind = |wanted: Option<bool>, kind: db::ProgramKind| {
            wanted.is_none_or(|wanted| wanted == (recording.program_kind == Some(kind)))
        };
        self.channel_id
            .is_none_or(|id| channel_id == Some(id))
            && kind(self.is_movie, db::ProgramKind::Movie)
            && kind(self.is_kids, db::ProgramKind::Kids)
            && kind(self.is_sports, db::ProgramKind::Sports)
            && kind(self.is_news, db::ProgramKind::News)
            && self
                .is_series
                .is_none_or(|wanted| {
                    wanted
                        == (recording
                            .idx
                            .is_some()
                            || recording.program_kind == Some(db::ProgramKind::Series))
                })
    }
}

#[get("/livetv/recordings", response = api::BaseItemDtoQueryResult)]
pub async fn livetv_recordings(
    State(state): State<AppState>,
    _session: AuthSession,
    TargetUser(user): TargetUser,
    Query(q): Query<RecordingsQuery>,
) -> Result<impl IntoResponse> {
    let db = &state
        .ctx
        .db;
    let recordings = db::RecordingTimer::visible_recordings(db, &user).await?;
    let ids: Vec<Uuid> = recordings
        .iter()
        .map(|r| r.id)
        .collect();
    let channels = db::RecordingTimer::channels(db, &ids).await?;
    let of_series: Option<HashSet<Uuid>> = match q.series_timer_id {
        Some(id) => Some(
            sqlx::query_scalar(
                "SELECT id FROM recording_timers WHERE series_timer_id = ?",
            )
            .bind(id)
            .fetch_all(db)
            .await?
            .into_iter()
            .collect(),
        ),
        None => None,
    };
    let running: HashSet<Uuid> = db::RecordingTimer::active(db)
        .await?
        .into_iter()
        .map(|t| t.id)
        .collect();
    let mut recordings: Vec<_> = recordings
        .into_iter()
        .filter(|r| {
            of_series
                .as_ref()
                .is_none_or(|ids| ids.contains(&r.id))
                && q.is_in_progress
                    .is_none_or(|wanted| wanted == running.contains(&r.id))
                && q.matches(
                    r,
                    channels
                        .get(&r.id)
                        .map(|(id, _)| *id),
                )
        })
        .collect();
    // Newest first, as in Jellyfin.
    recordings.sort_by_key(|r| std::cmp::Reverse(r.live_start));
    let total = recordings.len() as i64;
    let start = q
        .start_index
        .unwrap_or(0) as usize;
    let items = recordings
        .into_iter()
        .skip(start)
        .take(
            q.limit
                .map_or(usize::MAX, |l| l as usize),
        )
        .map(|r| {
            let is_running = running.contains(&r.id);
            recording_dto(r, &channels, is_running, &user)
        })
        .collect();
    Ok(Json(api::BaseItemDtoQueryResult {
        items,
        total_record_count: total,
        start_index: start as _,
        ..Default::default()
    }))
}

fn recording_dto(
    mut recording: db::Media,
    channels: &HashMap<Uuid, (Uuid, String)>,
    is_running: bool,
    user: &db::User,
) -> api::BaseItemDto {
    let id = recording.id;
    recording.sources = Some(vec![recording.clone()]);
    let mut item = api::db_media_to_item(recording, false, &db::Translations::none());
    if let Some((channel_id, name)) = channels.get(&id) {
        item.channel_id = Some(*channel_id);
        item.channel_name = Some(name.clone());
    }
    if is_running {
        // Lets a client offer to stop it.
        item.timer_id = Some(
            id.simple()
                .to_string(),
        );
    }
    super::items::apply_permissions(&mut item, user);
    item.can_delete = Some(user.can_manage_live_tv());
    item
}

#[get("/livetv/recordings/{recording_id}", response = api::BaseItemDto)]
pub async fn livetv_recording(
    State(state): State<AppState>,
    _session: AuthSession,
    TargetUser(user): TargetUser,
    Path(recording_id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    let db = &state
        .ctx
        .db;
    let recording = db::Media::get_by_id(db, &recording_id)
        .await?
        .filter(|m| m.kind == db::MediaKind::Recording)
        .context_not_found("recording not found")?;
    if recording
        .is_hidden_by_policy(db, &user)
        .await?
    {
        return Err(anyhow::anyhow!("hidden recording"))
            .context_not_found("recording not found");
    }
    let channels = db::RecordingTimer::channels(db, &[recording_id]).await?;
    let is_running = db::RecordingTimer::get_by_id(db, recording_id)
        .await?
        .is_some_and(|t| t.is_active());
    Ok(Json(recording_dto(recording, &channels, is_running, &user)))
}

#[query]
pub struct PlaybackTokenQuery {
    pub token: Option<String>,
}

/// The playlist or a segment of a recording that is still running, for a player
/// PlaybackInfo sent here and for our own ffmpeg. The token in the link is the
/// access check: neither sends credentials for the segments.
#[get("/videos/{id}/recording/{file}")]
pub async fn running_recording(
    State(state): State<AppState>,
    Path((id, file)): Path<(Uuid, String)>,
    Query(q): Query<PlaybackTokenQuery>,
    headers: http::HeaderMap,
) -> Result<Response> {
    if !q
        .token
        .as_deref()
        .is_some_and(|token| recording::is_playback_token(id, token))
    {
        return Err(anyhow::anyhow!("missing or invalid token"))
            .context_not_found("not found");
    }
    if file == "playlist.m3u8" {
        let playlist = recording::playlist_for_player(&state.ctx, id)
            .await?
            .context_not_found("the recording is not running")?;
        return Ok((
            [
                (http::header::CONTENT_TYPE, "application/vnd.apple.mpegurl"),
                (http::header::CACHE_CONTROL, "no-cache, no-store"),
            ],
            playlist,
        )
            .into_response());
    }
    let index = file
        .strip_suffix(".ts")
        .and_then(|n| {
            n.parse()
                .ok()
        })
        .context_not_found("not found")?;
    let path = recording::segment_for_player(&state.ctx, id, index)
        .await?
        .context_not_found("not recorded yet")?;
    crate::stream::StreamDescriptor::Local(path)
        .into_source()
        .serve(&state, &headers)
        .await
}

#[delete("/livetv/recordings/{recording_id}")]
pub async fn livetv_delete_recording(
    State(state): State<AppState>,
    session: AuthSession,
    Path(recording_id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    require_management(&session)?;
    if delete_recording(&state.ctx, recording_id)
        .await
        .context_internal("failed to delete the recording")?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(anyhow::anyhow!("no such recording"))
            .context_not_found("recording not found")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::RecordingTimer,
        integration_test::{
            auth_header_with_token, authenticated_server, insert_test_source_of_kind,
        },
        stream::StreamDescriptor,
    };
    use http::HeaderValue;
    use serde_json::{Value, json};

    /// A finished recording with a file of ten bytes, on a channel in IPTV
    /// group `group`.
    async fn recorded(
        ctx: &crate::AppContext,
        dir: &std::path::Path,
        title: &str,
        group: &str,
    ) -> (db::Media, std::path::PathBuf) {
        let mut channel = db::Media {
            title: format!("{group} channel"),
            kind: db::MediaKind::TvChannel,
            external_ids: db::ExternalIds {
                iptv_group: Some(group.into()),
                ..Default::default()
            },
            ..Default::default()
        };
        channel
            .save(&ctx.db)
            .await
            .unwrap();
        let path = dir.join(format!("{title}.mkv"));
        std::fs::write(&path, b"0123456789").unwrap();
        let mut recording =
            insert_test_source_of_kind(ctx, db::MediaKind::Recording).await;
        recording.title = title.into();
        recording
            .stream_info
            .as_mut()
            .unwrap()
            .descriptor = StreamDescriptor::Local(path.clone());
        recording
            .save(&ctx.db)
            .await
            .unwrap();
        RecordingTimer {
            id: recording.id,
            channel_id: channel.id,
            channel_name: channel.title,
            title: title.into(),
            status: db::RecordingStatus::Completed,
            ..Default::default()
        }
        .insert(&ctx.db)
        .await
        .unwrap();
        (recording, path)
    }

    #[tokio::test]
    async fn a_recording_is_listed_played_and_deleted_with_its_file() {
        let (server, guard, token) = authenticated_server().await;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (recording, path) = recorded(&guard.0, dir.path(), "News", "NL").await;
        let get = |url: String| {
            server
                .get(&url)
                .add_header(http::header::AUTHORIZATION, auth.clone())
        };

        let list: Value = get("/LiveTv/Recordings".into())
            .await
            .json();
        assert_eq!(list["TotalRecordCount"], 1);
        let item = &list["Items"][0];
        assert_eq!(item["Name"], "News");
        assert_eq!(item["Type"], "Video");
        assert_eq!(item["MediaType"], "Video");
        assert_eq!(item["ChannelName"], "NL channel");
        assert_eq!(item["CanDelete"], true);
        for none in ["isInProgress=true", "isMovie=true", "isSeries=true"] {
            let list: Value = get(format!("/LiveTv/Recordings?{none}"))
                .await
                .json();
            assert_eq!(list["TotalRecordCount"], 0, "{none}");
        }

        let detail: Value = get(format!("/Items/{}", recording.id))
            .await
            .json();
        assert_eq!(detail["ChannelName"], "NL channel");
        assert_eq!(
            detail["MediaSources"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );
        // Also when the client doesn't ask for its versions.
        let bare: Value = get(format!("/Items/{}?fields=Overview", recording.id))
            .await
            .json();
        assert!(
            bare["MediaSources"]
                .as_array()
                .is_none_or(|s| s.len() == 1),
            "{bare}"
        );
        assert_eq!(
            api::db_media_to_item(recording.clone(), false, &db::Translations::none())
                .media_sources
                .map(|s| s.len()),
            Some(1)
        );
        // Not a title of the library.
        let all: Value = get("/Items?Recursive=true".into())
            .await
            .json();
        assert!(
            !all["Items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["Name"] == "News")
        );

        let playback: Value = server
            .post(&format!("/Items/{}/PlaybackInfo", recording.id))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&json!({}))
            .await
            .json();
        assert_eq!(playback["MediaSources"][0]["SupportsDirectPlay"], true);
        let bytes = get(format!(
            "/Videos/{}/stream?static=true&mediaSourceId={}",
            recording.id, recording.id
        ))
        .add_header(http::header::RANGE, HeaderValue::from_static("bytes=2-4"))
        .await;
        bytes.assert_status(StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            bytes
                .as_bytes()
                .as_ref(),
            b"234"
        );

        server
            .delete(&format!("/Items/{}", recording.id))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await;
        assert!(!path.exists());
        let list: Value = get("/LiveTv/Recordings".into())
            .await
            .json();
        assert_eq!(list["TotalRecordCount"], 0);
    }

    /// Two of ten segments are there and the rest is still to come.
    #[tokio::test]
    async fn a_running_recording_plays_from_the_start_as_an_ordinary_video() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let folder = tempfile::tempdir().unwrap();
        db::Settings::set_live_tv_config(
            &ctx.db,
            &api::LiveTvOptions {
                recording_path: Some(
                    folder
                        .path()
                        .to_string_lossy()
                        .into_owned(),
                ),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // PlaybackInfo checks that the stream answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        tokio::spawn(async move {
            let app = axum::Router::new()
                .route("/x.m3u8", axum::routing::get(|| async { "#EXTM3U" }));
            axum::serve(listener, app).await
        });
        let now = chrono::Utc::now().naive_utc();
        let mut row = insert_test_source_of_kind(ctx, db::MediaKind::Recording).await;
        row.stream_info
            .as_mut()
            .unwrap()
            .descriptor = StreamDescriptor::http(format!("http://{addr}/x.m3u8"));
        row.save(&ctx.db)
            .await
            .unwrap();
        RecordingTimer {
            id: row.id,
            title: "Match".into(),
            start_at: now - chrono::Duration::seconds(12),
            end_at: now + chrono::Duration::seconds(48),
            status: db::RecordingStatus::InProgress,
            ..Default::default()
        }
        .insert(&ctx.db)
        .await
        .unwrap();
        let dir = recording::segments_dir(folder.path(), row.id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("index.m3u8"),
            "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:6.0,\nsegment_000000.ts\n\
             #EXTINF:6.0,\nsegment_000001.ts\n",
        )
        .unwrap();
        std::fs::write(dir.join("segment_000001.ts"), "second").unwrap();

        let playback: Value = server
            .post(&format!("/Items/{}/PlaybackInfo", row.id))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&json!({}))
            .await
            .json();
        let source = &playback["MediaSources"][0];
        assert_eq!(source["SupportsDirectPlay"], false, "{source}");
        let url = source["TranscodingUrl"]
            .as_str()
            .unwrap()
            .to_string();

        // The player sends no credentials, only the link.
        let playlist = server
            .get(&url)
            .await
            .text();
        assert_eq!(
            playlist
                .matches("#EXTINF")
                .count(),
            10,
            "{playlist}"
        );
        assert!(playlist.ends_with("#EXT-X-ENDLIST\n"));
        let link = playlist
            .lines()
            .find(|l| l.starts_with("1.ts"))
            .unwrap();
        let base = url
            .split("playlist.m3u8")
            .next()
            .unwrap();
        assert_eq!(
            server
                .get(&format!("{base}{link}"))
                .await
                .text(),
            "second"
        );
        // Far past what is recorded there is nothing to wait for.
        server
            .get(&format!("{base}{}", link.replace("1.ts", "9.ts")))
            .expect_failure()
            .await
            .assert_status_not_found();
        server
            .get(&format!("{base}1.ts"))
            .expect_failure()
            .await
            .assert_status_not_found();

        for (query, count) in [
            ("", 1),
            ("?isInProgress=true", 1),
            ("?isInProgress=false", 0),
        ] {
            let list: Value = server
                .get(&format!("/LiveTv/Recordings{query}"))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .await
                .json();
            assert_eq!(list["TotalRecordCount"], count, "{query}");
        }
    }

    /// Its segments could not be joined, and the recordings folder was changed
    /// since: it still plays through the playlist route.
    #[tokio::test]
    async fn a_recording_left_in_segments_plays_from_the_folder_it_is_in() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let folder = tempfile::tempdir().unwrap();
        let mut row = insert_test_source_of_kind(ctx, db::MediaKind::Recording).await;
        let dir = recording::segments_dir(folder.path(), row.id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("index.m3u8"),
            "#EXTM3U\n#EXTINF:6.0,\nsegment_000000.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        std::fs::write(dir.join("segment_000000.ts"), "first").unwrap();
        row.stream_info
            .as_mut()
            .unwrap()
            .descriptor = StreamDescriptor::Local(dir.join("index.m3u8"));
        row.save(&ctx.db)
            .await
            .unwrap();
        RecordingTimer {
            id: row.id,
            folder: Some(
                folder
                    .path()
                    .to_string_lossy()
                    .into_owned(),
            ),
            status: db::RecordingStatus::Completed,
            ..Default::default()
        }
        .insert(&ctx.db)
        .await
        .unwrap();

        let playback: Value = server
            .post(&format!("/Items/{}/PlaybackInfo", row.id))
            .add_header(http::header::AUTHORIZATION, auth)
            .json(&json!({}))
            .await
            .json();
        let source = &playback["MediaSources"][0];
        assert_eq!(source["SupportsDirectPlay"], false, "{source}");
        let url = source["TranscodingUrl"]
            .as_str()
            .unwrap();
        assert!(url.contains("/recording/playlist.m3u8"), "{url}");
        let playlist = server
            .get(url)
            .await
            .text();
        let link = playlist
            .lines()
            .find(|l| l.starts_with("0.ts"))
            .unwrap();
        let base = url
            .split("playlist.m3u8")
            .next()
            .unwrap();
        assert_eq!(
            server
                .get(&format!("{base}{link}"))
                .await
                .text(),
            "first"
        );
    }

    /// Hiding a channel from a user hides what was recorded from it.
    #[tokio::test]
    async fn a_recording_is_as_visible_as_its_channel() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let dir = tempfile::tempdir().unwrap();
        let (seen, _) = recorded(ctx, dir.path(), "News", "NL").await;
        let (hidden, _) = recorded(ctx, dir.path(), "Late", "Adult").await;
        let user = db::User {
            policy: Some(sqlx::types::Json(api::UserPolicy {
                blocked_tags: vec!["adult".into()],
                ..Default::default()
            })),
            ..Default::default()
        };
        let ids = db::Media::hidden_by_policy(
            &ctx.db,
            &user,
            &[seen.clone(), hidden.clone()],
        )
        .await
        .unwrap();
        assert!(!ids.contains(&seen.id));
        assert!(ids.contains(&hidden.id));
    }

    #[tokio::test]
    async fn deleting_keeps_working_when_the_file_is_already_gone() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let dir = tempfile::tempdir().unwrap();
        let (recording, path) = recorded(ctx, dir.path(), "News", "NL").await;
        std::fs::remove_file(path).unwrap();
        assert!(
            delete_recording(ctx, recording.id)
                .await
                .unwrap()
        );
        assert!(
            !delete_recording(ctx, recording.id)
                .await
                .unwrap()
        );
        // Never a film or series that happens to have that id.
        let movie = crate::integration_test::seed_movie(ctx).await;
        assert!(
            !delete_recording(ctx, movie.id)
                .await
                .unwrap()
        );
    }

    /// The built-in library: there once there is a recording, with what the
    /// user may see of it, and nowhere else.
    #[tokio::test]
    async fn the_recordings_library_lists_what_a_user_may_see() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let get = async |url: String| -> Value {
            server
                .get(&url)
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .await
                .json()
        };
        let names = |list: &Value| -> Vec<String> {
            let mut names: Vec<String> = list["Items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| {
                    i["Name"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect();
            // Made in the same moment, so newest first has no fixed order.
            names.sort();
            names
        };
        let library = recording::LIBRARY_ID;
        assert!(!names(&get("/UserViews".into()).await).contains(&"Recordings".into()));

        let dir = tempfile::tempdir().unwrap();
        recorded(ctx, dir.path(), "News", "NL").await;
        let (mut film, _) = recorded(ctx, dir.path(), "Film", "NL").await;
        film.program_kind = Some(db::ProgramKind::Movie);
        film.save(&ctx.db)
            .await
            .unwrap();
        recorded(ctx, dir.path(), "Late", "Adult").await;

        assert!(names(&get("/UserViews".into()).await).contains(&"Recordings".into()));
        let folders = get("/LiveTv/Recordings/Folders".into()).await;
        assert_eq!(names(&folders), ["Recordings"]);
        for (query, expected) in [
            ("", vec!["Film", "Late", "News"]),
            (
                "&includeItemTypes=Folder,Video",
                vec!["Film", "Late", "News"],
            ),
            (
                "&recursive=true&includeItemTypes=Movie,Video",
                vec!["Film", "Late", "News"],
            ),
            ("&includeItemTypes=Movie", vec!["Film"]),
            ("&includeItemTypes=Series", vec![]),
            ("&mediaTypes=Audio", vec![]),
            ("&searchTerm=new", vec!["News"]),
        ] {
            let list = get(format!("/Items?parentId={library}{query}")).await;
            assert_eq!(names(&list), expected, "{query}");
        }
        let paged = get(format!(
            "/Items?parentId={library}&mediaTypes=Video&limit=2&startIndex=2"
        ))
        .await;
        assert_eq!(paged["TotalRecordCount"], 3);
        assert_eq!(names(&paged).len(), 1);
        let latest = get(format!("/Items/Latest?parentId={library}")).await;
        assert_eq!(
            latest
                .as_array()
                .map(Vec::len),
            Some(3)
        );
        // Not among the films, nor anywhere else.
        for other in ["includeItemTypes=Movie", "searchTerm=local:film"] {
            let list = get(format!("/Items?recursive=true&{other}")).await;
            assert_eq!(names(&list), Vec::<String>::new(), "{other}");
        }

        // It stays what it is, whatever is saved or deleted.
        server
            .post("/Library/VirtualFolders/LibraryOptions")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&json!({
                "Id": library,
                "Name": "Opnames",
                "CollectionType": "movies",
                "CollectionKind": "manual",
                "Promoted": true,
            }))
            .await;
        // The dashboard's way to save it.
        server
            .patch(&format!("/Items/{library}"))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&json!({
                "Name": "Opnames",
                "CollectionType": "recordings",
                "CollectionKind": "manual",
            }))
            .await;
        let kept = db::Media::get_by_id(&ctx.db, &library)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.title, "Opnames");
        assert_eq!(
            kept.collection_media_kind,
            Some(db::CollectionMediaKind::Recording)
        );
        assert_eq!(kept.collection_kind, Some(db::CollectionKind::Smart));
        let item = get(format!("/Items/{library}")).await;
        assert_eq!(item["CanDelete"], false);
        server
            .delete(&format!("/Items/{library}"))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .expect_failure()
            .await
            .assert_status_forbidden();

        // Someone the adult channel is hidden from, then all channels.
        let mut user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(&ctx.db)
            .await
            .unwrap();
        user.is_admin = false;
        for (blocked, expected) in [
            (vec!["adult"], vec!["Film", "News"]),
            (vec!["adult", "nl"], vec![]),
        ] {
            user.policy = Some(sqlx::types::Json(api::UserPolicy {
                blocked_tags: blocked
                    .into_iter()
                    .map(String::from)
                    .collect(),
                enable_live_tv_management: true,
                ..Default::default()
            }));
            user.save(&ctx.db)
                .await
                .unwrap();
            let list = get(format!("/Items?parentId={library}")).await;
            assert_eq!(names(&list), expected);
            // Not an admin: deleting takes the live TV permission.
            for item in list["Items"]
                .as_array()
                .unwrap()
            {
                assert_eq!(item["CanDelete"], true);
            }
            let boxsets = get(
                "/Items?recursive=true&includeItemTypes=BoxSet&fields=ChildCount"
                    .into(),
            )
            .await;
            let counted = boxsets["Items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["Name"] == "Opnames")
                .map(|i| i["ChildCount"].clone());
            assert_eq!(
                counted,
                (!expected.is_empty()).then(|| json!(expected.len()))
            );
            assert_eq!(
                names(&get("/UserViews".into()).await).contains(&"Opnames".into()),
                !expected.is_empty()
            );
        }
    }
}
