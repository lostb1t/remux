//! `/LiveTv/Timers`: the live TV recordings that are planned or running.

use axum::{
    Json,
    extract::{Path, State},
    response::IntoResponse,
};
use axum_anyhow::ApiResult as Result;
use axum_extra::extract::Query;
use chrono::{NaiveDateTime, SecondsFormat, Utc};
use http::StatusCode;
use remux_macros::{delete, get, post, query};
use std::collections::HashMap;
use uuid::Uuid;

use crate::{
    AppState, OptionExt, ResultExt, api, common, db,
    db::{RecordingStatus, RecordingTimer, auth::AuthSession},
};

pub(super) fn jellyfin_date(at: NaiveDateTime) -> String {
    at.and_utc()
        .to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn parse_date(at: &str) -> Option<NaiveDateTime> {
    chrono::DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|d| d.naive_utc())
}

/// Recording is a permission of its own in Jellyfin (`LiveTvManagement`).
pub(super) fn require_management(session: &AuthSession) -> Result<()> {
    if session
        .user
        .can_manage_live_tv()
    {
        Ok(())
    } else {
        Err(anyhow::anyhow!("forbidden"))
            .context_forbidden("this user may not manage live TV")
    }
}

fn timer_dto(
    timer: RecordingTimer,
    program: Option<api::BaseItemDto>,
) -> api::TimerInfoDto {
    let run_time = (timer.end_at - timer.start_at).num_seconds() * 10_000_000;
    api::TimerInfoDto {
        id: Some(
            timer
                .id
                .simple()
                .to_string(),
        ),
        type_: "Timer".into(),
        series_timer_id: timer
            .series_timer_id
            .map(|id| {
                id.simple()
                    .to_string()
            }),
        server_id: Some(common::server_id()),
        channel_id: Some(timer.channel_id),
        channel_name: Some(timer.channel_name),
        program_id: timer
            .program_id
            .map(|id| {
                id.simple()
                    .to_string()
            }),
        name: Some(timer.title),
        overview: timer.description,
        start_date: Some(jellyfin_date(timer.start_at)),
        end_date: Some(jellyfin_date(timer.end_at)),
        pre_padding_seconds: timer.pre_padding_secs,
        post_padding_seconds: timer.post_padding_secs,
        status: Some(match timer.status {
            RecordingStatus::New => api::RecordingStatus::New,
            RecordingStatus::InProgress => api::RecordingStatus::InProgress,
            RecordingStatus::Completed => api::RecordingStatus::Completed,
            RecordingStatus::Cancelled => api::RecordingStatus::Cancelled,
            RecordingStatus::Error => api::RecordingStatus::Error,
        }),
        run_time_ticks: Some(run_time),
        program_info: program.map(Box::new),
        ..Default::default()
    }
}

/// `timers` as the API sends them, each with its programme while the guide
/// still has it, without those on a channel `session`'s user may not see.
async fn timer_dtos(
    state: &AppState,
    session: &AuthSession,
    timers: Vec<RecordingTimer>,
) -> Result<Vec<api::TimerInfoDto>> {
    let db = &state
        .ctx
        .db;
    let mut hidden: HashMap<Uuid, bool> = HashMap::new();
    let mut out = Vec::with_capacity(timers.len());
    for timer in timers {
        let hidden = match hidden.get(&timer.channel_id) {
            Some(hidden) => *hidden,
            None => {
                let is_hidden = match timer
                    .channel(db)
                    .await?
                {
                    Some(channel) => {
                        channel
                            .is_hidden_by_policy(db, &session.user)
                            .await?
                    }
                    // Its channel is gone, so nothing says who may see it.
                    None => {
                        !session
                            .user
                            .is_admin
                            && timer.user_id
                                != Some(
                                    session
                                        .user
                                        .id,
                                )
                    }
                };
                hidden.insert(timer.channel_id, is_hidden);
                is_hidden
            }
        };
        if hidden {
            continue;
        }
        let program = match timer.program_id {
            Some(id) => db::Media::get_by_id(db, &id).await?,
            None => None,
        };
        let program = match program {
            Some(program) => {
                let mut records = vec![program];
                db::Media::preload_parents(db, &mut records).await;
                let mut items = vec![api::db_media_to_item(
                    records.remove(0),
                    false,
                    &db::Translations::none(),
                )];
                add_timers(db, &mut items).await?;
                items.pop()
            }
            None => None,
        };
        out.push(timer_dto(timer, program));
    }
    Ok(out)
}

/// Puts the id of its timer on every programme in `items` that has one, which
/// is how clients show it is being recorded.
pub async fn add_timers(
    db: &sqlx::SqlitePool,
    items: &mut [api::BaseItemDto],
) -> anyhow::Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let timers: HashMap<Uuid, (Uuid, Option<Uuid>)> = RecordingTimer::active(db)
        .await?
        .into_iter()
        .filter_map(|t| Some((t.program_id?, (t.id, t.series_timer_id))))
        .collect();
    if timers.is_empty() {
        return Ok(());
    }
    for item in items {
        if let Some((id, series_id)) = timers.get(&item.id) {
            item.timer_id = Some(
                id.simple()
                    .to_string(),
            );
            item.series_timer_id = series_id.map(|id| {
                id.simple()
                    .to_string()
            });
        }
    }
    Ok(())
}

#[query]
pub struct TimersQuery {
    pub channel_id: Option<Uuid>,
    pub series_timer_id: Option<Uuid>,
    /// Only the recordings that are running.
    pub is_active: Option<bool>,
    /// Only the recordings still to come.
    pub is_scheduled: Option<bool>,
}

#[get("/livetv/timers", response = api::QueryResult<api::TimerInfoDto>)]
pub async fn livetv_timers(
    State(state): State<AppState>,
    session: AuthSession,
    Query(q): Query<TimersQuery>,
) -> Result<impl IntoResponse> {
    let mut timers = RecordingTimer::active(
        &state
            .ctx
            .db,
    )
    .await?;
    timers.retain(|t| {
        let running = t.status == RecordingStatus::InProgress;
        q.channel_id
            .is_none_or(|id| t.channel_id == id)
            && q.series_timer_id
                .is_none_or(|id| t.series_timer_id == Some(id))
            && q.is_active
                .is_none_or(|active| active == running)
            && q.is_scheduled
                .is_none_or(|scheduled| scheduled != running)
    });
    let items = timer_dtos(&state, &session, timers).await?;
    Ok(Json(api::QueryResult {
        total_record_count: items.len() as i64,
        start_index: 0,
        items,
    }))
}

#[query]
pub struct TimerDefaultsQuery {
    pub program_id: Option<Uuid>,
}

/// What a client sends back to record the programme or its series, as is or
/// edited. The same answer serves both, as in Jellyfin.
#[get("/livetv/timers/defaults", response = api::SeriesTimerInfoDto)]
pub async fn livetv_timer_defaults(
    State(state): State<AppState>,
    session: AuthSession,
    Query(q): Query<TimerDefaultsQuery>,
) -> Result<impl IntoResponse> {
    let db = &state
        .ctx
        .db;
    let options = db::Settings::get_live_tv_config(db).await?;
    let mut dto = match q.program_id {
        Some(program_id) => {
            let timer = timer_for_program(&state, &session, program_id).await?;
            let is_repeat: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM media_tags \
                 WHERE media_id = ? AND tag = 'Repeat')",
            )
            .bind(program_id)
            .fetch_one(db)
            .await?;
            let dto = timer_dto(timer, None);
            api::SeriesTimerInfoDto {
                server_id: dto.server_id,
                channel_id: dto.channel_id,
                channel_name: dto.channel_name,
                program_id: dto.program_id,
                name: dto.name,
                overview: dto.overview,
                start_date: dto.start_date,
                end_date: dto.end_date,
                // Someone who asks for a repeat wants those.
                record_new_only: !is_repeat,
                skip_episodes_in_library: !is_repeat,
                ..Default::default()
            }
        }
        None => api::SeriesTimerInfoDto::default(),
    };
    dto.pre_padding_seconds = options.pre_padding_seconds;
    dto.post_padding_seconds = options.post_padding_seconds;
    dto.days = all_days();
    dto.day_pattern = Some("Daily".into());
    Ok(Json(dto))
}

/// Jellyfin's clients show these but its recorder does not look at them.
pub(super) fn all_days() -> Vec<String> {
    [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ]
    .map(String::from)
    .into()
}

/// A new timer for a programme `session`'s user can see.
pub(super) async fn timer_for_program(
    state: &AppState,
    session: &AuthSession,
    program_id: Uuid,
) -> Result<RecordingTimer> {
    let program = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &program_id,
    )
    .await?
    .filter(|p| p.kind == db::MediaKind::TvProgram)
    .context_not_found("program not found")?;
    let channel_id = program
        .parent_id
        .context_not_found("program has no channel")?;
    let mut timer = timer_for_channel(state, session, channel_id).await?;
    timer.copy_program(&program);
    Ok(timer)
}

async fn timer_for_channel(
    state: &AppState,
    session: &AuthSession,
    channel_id: Uuid,
) -> Result<RecordingTimer> {
    let db = &state
        .ctx
        .db;
    let channel = db::Media::get_by_id(db, &channel_id)
        .await?
        .filter(|c| c.kind == db::MediaKind::TvChannel)
        .context_not_found("channel not found")?;
    if channel
        .is_hidden_by_policy(db, &session.user)
        .await?
    {
        return Err(anyhow::anyhow!("hidden channel"))
            .context_not_found("channel not found");
    }
    Ok(RecordingTimer {
        user_id: Some(
            session
                .user
                .id,
        ),
        channel_id: channel.id,
        channel_name: channel.title,
        iptv_source_id: channel
            .external_ids
            .iptv_source_id,
        ..Default::default()
    })
}

#[post("/livetv/timers")]
pub async fn livetv_create_timer(
    State(state): State<AppState>,
    session: AuthSession,
    Json(body): Json<api::TimerInfoDto>,
) -> Result<impl IntoResponse> {
    require_management(&session)?;
    let program_id = body
        .program_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok());
    let mut timer = match program_id {
        Some(program_id) => timer_for_program(&state, &session, program_id).await?,
        // A channel and two times, without a programme.
        None => {
            let channel_id = body
                .channel_id
                .context_bad_request("ProgramId or ChannelId is required")?;
            let mut timer = timer_for_channel(&state, &session, channel_id).await?;
            let date = |date: &Option<String>| {
                date.as_deref()
                    .and_then(parse_date)
            };
            timer.start_at =
                date(&body.start_date).context_bad_request("StartDate is required")?;
            timer.end_at =
                date(&body.end_date).context_bad_request("EndDate is required")?;
            timer.title = body
                .name
                .clone()
                .filter(|n| {
                    !n.trim()
                        .is_empty()
                })
                .unwrap_or_else(|| {
                    timer
                        .channel_name
                        .clone()
                });
            timer.description = body
                .overview
                .clone();
            timer
        }
    };
    timer.pre_padding_secs = body
        .pre_padding_seconds
        .max(0);
    timer.post_padding_secs = body
        .post_padding_seconds
        .max(0);
    if timer.end_at <= timer.start_at || timer.window_end() <= Utc::now().naive_utc() {
        return Err(anyhow::anyhow!("nothing left to record"))
            .context_bad_request("the program is already over");
    }
    let db = &state
        .ctx
        .db;
    // A showing of a series cancelled before is wanted after all.
    sqlx::query(
        "DELETE FROM recording_timers WHERE program_id = ? AND status = 'cancelled'",
    )
    .bind(timer.program_id)
    .execute(db)
    .await?;
    // Pressing record twice is one recording.
    if timer
        .insert(db)
        .await?
    {
        state
            .ctx
            .recordings
            .timers_changed();
    }
    Ok(StatusCode::NO_CONTENT)
}

#[get("/livetv/timers/{timer_id}", response = api::TimerInfoDto)]
pub async fn livetv_timer(
    State(state): State<AppState>,
    session: AuthSession,
    Path(timer_id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    let timer = RecordingTimer::get_by_id(
        &state
            .ctx
            .db,
        timer_id,
    )
    .await?
    .context_not_found("timer not found")?;
    let timer = timer_dtos(&state, &session, vec![timer])
        .await?
        .pop()
        .context_not_found("timer not found")?;
    Ok(Json(timer))
}

/// Changes the padding, the only thing Jellyfin lets a client change. Unlike
/// Jellyfin also while it records: a match that runs late needs more time.
#[post("/livetv/timers/{timer_id}")]
pub async fn livetv_update_timer(
    State(state): State<AppState>,
    session: AuthSession,
    Path(timer_id): Path<Uuid>,
    Json(body): Json<api::TimerInfoDto>,
) -> Result<impl IntoResponse> {
    require_management(&session)?;
    let result = sqlx::query(
        "UPDATE recording_timers SET pre_padding_secs = ?, post_padding_secs = ? \
         WHERE id = ? AND status IN ('new', 'in_progress')",
    )
    .bind(
        body.pre_padding_seconds
            .max(0),
    )
    .bind(
        body.post_padding_seconds
            .max(0),
    )
    .bind(timer_id)
    .execute(
        &state
            .ctx
            .db,
    )
    .await?;
    if result.rows_affected() == 0 {
        return Err(anyhow::anyhow!("no such timer"))
            .context_not_found("timer not found");
    }
    state
        .ctx
        .recordings
        .timers_changed();
    Ok(StatusCode::NO_CONTENT)
}

/// Cancels a planned recording, or stops a running one and keeps what it has.
#[delete("/livetv/timers/{timer_id}")]
pub async fn livetv_cancel_timer(
    State(state): State<AppState>,
    session: AuthSession,
    Path(timer_id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    require_management(&session)?;
    let db = &state
        .ctx
        .db;
    let timer = RecordingTimer::get_by_id(db, timer_id)
        .await?
        .context_not_found("timer not found")?;
    match timer.status {
        // The recorder finishes the file and completes the timer.
        RecordingStatus::InProgress => state
            .ctx
            .recordings
            .stop(timer_id),
        RecordingStatus::New | RecordingStatus::Error => {
            // It can have started just now.
            if !timer
                .cancel(db)
                .await?
            {
                state
                    .ctx
                    .recordings
                    .stop(timer_id);
            }
        }
        // Nothing to cancel. A finished recording still needs its timer, and a
        // cancelled showing of a series must stay known as that.
        RecordingStatus::Completed | RecordingStatus::Cancelled => {}
    }
    state
        .ctx
        .recordings
        .timers_changed();
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integration_test::{auth_header_with_token, authenticated_server};
    use chrono::Duration;
    use http::HeaderValue;
    use serde_json::{Value, json};

    async fn program(db: &sqlx::SqlitePool, start: NaiveDateTime) -> db::Media {
        let mut channel = db::Media {
            title: "One".into(),
            kind: db::MediaKind::TvChannel,
            ..Default::default()
        };
        channel
            .save(db)
            .await
            .unwrap();
        let mut program = db::Media {
            title: "News".into(),
            kind: db::MediaKind::TvProgram,
            parent_id: Some(channel.id),
            live_start: Some(start),
            live_end: Some(start + Duration::minutes(30)),
            ..Default::default()
        };
        program
            .save(db)
            .await
            .unwrap();
        program
    }

    fn in_an_hour() -> NaiveDateTime {
        chrono::DateTime::from_timestamp(Utc::now().timestamp() + 3600, 0)
            .unwrap()
            .naive_utc()
    }

    /// What clients do: ask for the defaults of a programme, send them back,
    /// list the timers, change one and cancel it.
    #[tokio::test]
    async fn a_programme_can_be_scheduled_changed_and_cancelled() {
        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let program = program(db, in_an_hour()).await;
        let get = |url: String| {
            server
                .get(&url)
                .add_header(http::header::AUTHORIZATION, auth.clone())
        };
        let post = |url: String, body: Value| {
            server
                .post(&url)
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .json(&body)
        };

        post(
            "/System/Configuration/livetv".into(),
            json!({ "PrePaddingSeconds": 60, "PostPaddingSeconds": 120 }),
        )
        .await;
        let defaults: Value =
            get(format!("/LiveTv/Timers/Defaults?programId={}", program.id))
                .await
                .json();
        assert_eq!(defaults["Name"], "News");
        assert_eq!(defaults["PrePaddingSeconds"], 60);
        assert_eq!(defaults["PostPaddingSeconds"], 120);

        post("/LiveTv/Timers".into(), defaults.clone()).await;
        // A second press on record.
        post("/LiveTv/Timers".into(), defaults).await;
        let timers: Value = get("/LiveTv/Timers".into())
            .await
            .json();
        assert_eq!(timers["TotalRecordCount"], 1);
        let timer = &timers["Items"][0];
        assert_eq!(timer["Status"], "New");
        assert_eq!(timer["Type"], "Timer");
        assert_eq!(timer["ChannelName"], "One");
        assert_eq!(timer["ProgramInfo"]["Name"], "News");
        let id = timer["Id"]
            .as_str()
            .unwrap()
            .to_string();

        let guide: Value = get("/LiveTv/Programs".into())
            .await
            .json();
        assert_eq!(guide["Items"][0]["TimerId"], id.as_str());
        let running: Value = get("/LiveTv/Timers?isActive=true".into())
            .await
            .json();
        assert_eq!(running["TotalRecordCount"], 0);

        post(
            format!("/LiveTv/Timers/{id}"),
            json!({ "PrePaddingSeconds": 0, "PostPaddingSeconds": 900 }),
        )
        .await;
        let changed: Value = get(format!("/LiveTv/Timers/{id}"))
            .await
            .json();
        assert_eq!(changed["PostPaddingSeconds"], 900);
        assert_eq!(changed["Name"], "News");

        server
            .delete(&format!("/LiveTv/Timers/{id}"))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await;
        let timers: Value = get("/LiveTv/Timers".into())
            .await
            .json();
        assert_eq!(timers["TotalRecordCount"], 0);
    }

    #[tokio::test]
    async fn a_programme_that_is_over_cannot_be_recorded() {
        let (server, guard, token) = authenticated_server().await;
        let program = program(
            &guard
                .0
                .db,
            in_an_hour() - Duration::hours(3),
        )
        .await;
        server
            .post("/LiveTv/Timers")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .json(&json!({ "ProgramId": program.id }))
            .expect_failure()
            .await
            .assert_status_bad_request();
    }

    /// A client that sends its cancel twice, or just after the end.
    #[tokio::test]
    async fn cancelling_what_is_over_changes_nothing() {
        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        for status in [RecordingStatus::Cancelled, RecordingStatus::Completed] {
            let timer = RecordingTimer {
                series_timer_id: Some(Uuid::new_v4()),
                status,
                ..Default::default()
            };
            timer
                .insert(db)
                .await
                .unwrap();
            server
                .delete(&format!("/LiveTv/Timers/{}", timer.id))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .await;
            let kept = RecordingTimer::get_by_id(db, timer.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(kept.status, status);
        }
    }

    #[test]
    fn only_admins_and_users_an_admin_allowed_can_record() {
        let mut user = db::User::default();
        assert!(!user.can_manage_live_tv());
        user.policy = Some(sqlx::types::Json(api::UserPolicy::default()));
        assert!(!user.can_manage_live_tv());
        user.policy = Some(sqlx::types::Json(api::UserPolicy {
            enable_live_tv_management: true,
            ..Default::default()
        }));
        assert!(user.can_manage_live_tv());
        let admin = db::User {
            is_admin: true,
            ..Default::default()
        };
        assert!(admin.can_manage_live_tv());
    }
}
