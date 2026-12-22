//! `/LiveTv/Recordings`: the finished live TV recordings.

use axum::{
    Json,
    extract::{Path, State},
    response::IntoResponse,
};
use axum_anyhow::ApiResult as Result;
use axum_extra::extract::Query;
use http::StatusCode;
use remux_macros::{delete, get, query};
use std::collections::HashMap;
use uuid::Uuid;

use super::live_tv_timers::require_management;
use crate::{
    AppState, OptionExt, ResultExt, api, db,
    db::auth::{AuthSession, TargetUser},
    services::recording::delete_recording,
};

#[query]
pub struct RecordingsQuery {
    pub channel_id: Option<Uuid>,
    pub start_index: Option<u32>,
    pub limit: Option<u32>,
    pub series_timer_id: Option<String>,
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
    // Every recording listed here is finished, and none is of a series timer.
    if q.is_in_progress == Some(true)
        || q.series_timer_id
            .is_some()
    {
        return Ok(Json(api::BaseItemDtoQueryResult::default()));
    }
    let recordings = db::Media::get_by_filter(
        db,
        &db::MediaFilter {
            kind: Some(vec![db::MediaKind::Recording]),
            user_id: Some(user.id),
            ..Default::default()
        },
    )
    .await?
    .records;
    let hidden = db::Media::hidden_by_policy(db, &user, &recordings).await?;
    let ids: Vec<Uuid> = recordings
        .iter()
        .map(|r| r.id)
        .collect();
    let channels = db::RecordingTimer::channels(db, &ids).await?;
    let mut recordings: Vec<_> = recordings
        .into_iter()
        .filter(|r| {
            !hidden.contains(&r.id)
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
        .map(|r| recording_dto(r, &channels, &user))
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
    user: &db::User,
) -> api::BaseItemDto {
    let id = recording.id;
    recording.sources = Some(vec![recording.clone()]);
    let mut item = api::db_media_to_item(recording, false, &db::Translations::none());
    if let Some((channel_id, name)) = channels.get(&id) {
        item.channel_id = Some(*channel_id);
        item.channel_name = Some(name.clone());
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
    Ok(Json(recording_dto(recording, &channels, &user)))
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
        .save(&ctx.db)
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
}
