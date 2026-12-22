//! `/LiveTv/SeriesTimers`: programmes of which every showing is recorded.

use axum::{
    Json,
    extract::{Path, State},
    response::IntoResponse,
};
use axum_anyhow::ApiResult as Result;
use http::StatusCode;
use remux_macros::{delete, get, post};
use uuid::Uuid;

use super::live_tv_timers::{
    all_days, jellyfin_date, require_management, timer_for_program,
};
use crate::{
    AppState, OptionExt, ResultExt, api, common, db,
    db::{RecordingSeriesTimer, RecordingStatus, RecordingTimer, auth::AuthSession},
};

fn series_dto(series: RecordingSeriesTimer) -> api::SeriesTimerInfoDto {
    api::SeriesTimerInfoDto {
        id: Some(
            series
                .id
                .simple()
                .to_string(),
        ),
        server_id: Some(common::server_id()),
        channel_id: Some(series.channel_id),
        channel_name: Some(series.channel_name),
        name: Some(series.title),
        overview: series.description,
        start_date: Some(jellyfin_date(series.start_at)),
        end_date: Some(jellyfin_date(series.end_at)),
        pre_padding_seconds: series.pre_padding_secs,
        post_padding_seconds: series.post_padding_secs,
        record_any_time: series.record_any_time,
        record_any_channel: series.record_any_channel,
        record_new_only: series.record_new_only,
        skip_episodes_in_library: series.skip_episodes_in_library,
        keep_up_to: series.keep_up_to,
        days: all_days(),
        day_pattern: Some("Daily".into()),
        ..Default::default()
    }
}

/// Takes over what a client may choose.
fn apply(series: &mut RecordingSeriesTimer, dto: &api::SeriesTimerInfoDto) {
    series.record_any_time = dto.record_any_time;
    series.record_any_channel = dto.record_any_channel;
    series.record_new_only = dto.record_new_only;
    series.skip_episodes_in_library = dto.skip_episodes_in_library;
    series.keep_up_to = dto
        .keep_up_to
        .max(0);
    series.pre_padding_secs = dto
        .pre_padding_seconds
        .max(0);
    series.post_padding_secs = dto
        .post_padding_seconds
        .max(0);
}

/// Those of `series` on a channel `session`'s user may see.
async fn visible(
    state: &AppState,
    session: &AuthSession,
    series: Vec<RecordingSeriesTimer>,
) -> Result<Vec<RecordingSeriesTimer>> {
    let db = &state
        .ctx
        .db;
    let mut out = Vec::with_capacity(series.len());
    for timer in series {
        let own = timer.user_id
            == Some(
                session
                    .user
                    .id,
            )
            || session
                .user
                .is_admin;
        let shown = match db::Media::get_by_id(db, &timer.channel_id).await? {
            Some(channel) => {
                !channel
                    .is_hidden_by_policy(db, &session.user)
                    .await?
            }
            None => own,
        };
        if shown {
            out.push(timer);
        }
    }
    Ok(out)
}

#[get("/livetv/seriestimers", response = api::QueryResult<api::SeriesTimerInfoDto>)]
pub async fn livetv_series_timers(
    State(state): State<AppState>,
    session: AuthSession,
) -> Result<impl IntoResponse> {
    let series = RecordingSeriesTimer::all(
        &state
            .ctx
            .db,
    )
    .await?;
    let items: Vec<_> = visible(&state, &session, series)
        .await?
        .into_iter()
        .map(series_dto)
        .collect();
    Ok(Json(api::QueryResult {
        total_record_count: items.len() as i64,
        start_index: 0,
        items,
    }))
}

#[get("/livetv/seriestimers/{timer_id}", response = api::SeriesTimerInfoDto)]
pub async fn livetv_series_timer(
    State(state): State<AppState>,
    session: AuthSession,
    Path(timer_id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    let series = RecordingSeriesTimer::get_by_id(
        &state
            .ctx
            .db,
        timer_id,
    )
    .await?
    .context_not_found("series timer not found")?;
    let series = visible(&state, &session, vec![series])
        .await?
        .pop()
        .context_not_found("series timer not found")?;
    Ok(Json(series_dto(series)))
}

#[post("/livetv/seriestimers")]
pub async fn livetv_create_series_timer(
    State(state): State<AppState>,
    session: AuthSession,
    Json(body): Json<api::SeriesTimerInfoDto>,
) -> Result<impl IntoResponse> {
    require_management(&session)?;
    let program_id = body
        .program_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
        .context_bad_request("ProgramId is required")?;
    // Its channel, checked against what the user may see, and its title.
    let showing = timer_for_program(&state, &session, program_id).await?;
    let db = &state
        .ctx
        .db;
    // Pressing record twice is one series.
    let mut series = RecordingSeriesTimer::all(db)
        .await?
        .into_iter()
        .find(|s| s.title == showing.title && s.channel_id == showing.channel_id)
        .unwrap_or_else(|| RecordingSeriesTimer {
            user_id: showing.user_id,
            title: showing.title,
            description: showing.description,
            image_url: showing.image_url,
            channel_id: showing.channel_id,
            channel_name: showing.channel_name,
            iptv_source_id: showing.iptv_source_id,
            start_at: showing.start_at,
            end_at: showing.end_at,
            ..Default::default()
        });
    apply(&mut series, &body);
    save_and_plan(&state, &series).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[post("/livetv/seriestimers/{timer_id}")]
pub async fn livetv_update_series_timer(
    State(state): State<AppState>,
    session: AuthSession,
    Path(timer_id): Path<Uuid>,
    Json(body): Json<api::SeriesTimerInfoDto>,
) -> Result<impl IntoResponse> {
    require_management(&session)?;
    let mut series = RecordingSeriesTimer::get_by_id(
        &state
            .ctx
            .db,
        timer_id,
    )
    .await?
    .context_not_found("series timer not found")?;
    apply(&mut series, &body);
    save_and_plan(&state, &series).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn save_and_plan(state: &AppState, series: &RecordingSeriesTimer) -> Result<()> {
    let db = &state
        .ctx
        .db;
    series
        .save(db)
        .await?;
    series
        .plan(db)
        .await?;
    state
        .ctx
        .recordings
        .timers_changed();
    Ok(())
}

/// Cancels the series with everything it planned, and stops a recording of it
/// that runs. What was recorded stays.
#[delete("/livetv/seriestimers/{timer_id}")]
pub async fn livetv_cancel_series_timer(
    State(state): State<AppState>,
    session: AuthSession,
    Path(timer_id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    require_management(&session)?;
    let db = &state
        .ctx
        .db;
    if !RecordingSeriesTimer::delete(db, timer_id).await? {
        return Err(anyhow::anyhow!("no such series timer"))
            .context_not_found("series timer not found");
    }
    for timer in RecordingTimer::active_of_series(db, timer_id).await? {
        if timer.status == RecordingStatus::InProgress {
            state
                .ctx
                .recordings
                .stop(timer.id);
        } else {
            RecordingTimer::delete(db, timer.id).await?;
        }
    }
    // Showings cancelled one by one have nothing left to remember that for.
    sqlx::query(
        "DELETE FROM recording_timers WHERE series_timer_id = ? AND status = 'cancelled'",
    )
    .bind(timer_id)
    .execute(db)
    .await?;
    state
        .ctx
        .recordings
        .timers_changed();
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use crate::{
        db,
        integration_test::{auth_header_with_token, authenticated_server},
    };
    use chrono::{Duration, Utc};
    use http::HeaderValue;
    use serde_json::{Value, json};

    /// What clients do: ask for the defaults, send them back as a series, see
    /// it on the programmes, cancel one showing, change it and cancel it all.
    #[tokio::test]
    async fn a_programme_can_be_recorded_as_a_series() {
        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let mut channel = db::Media {
            title: "One".into(),
            kind: db::MediaKind::TvChannel,
            ..Default::default()
        };
        channel
            .save(db)
            .await
            .unwrap();
        let now = chrono::DateTime::from_timestamp(Utc::now().timestamp(), 0)
            .unwrap()
            .naive_utc();
        let mut first = None;
        for hours in [1, 25, 49] {
            let start = now + Duration::hours(hours);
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
            first.get_or_insert(program.id);
        }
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
        let delete = |url: String| {
            server
                .delete(&url)
                .add_header(http::header::AUTHORIZATION, auth.clone())
        };
        let count = async |url: &str| {
            let list: Value = get(url.into())
                .await
                .json();
            list["TotalRecordCount"]
                .as_i64()
                .unwrap()
        };

        let defaults: Value = get(format!(
            "/LiveTv/Timers/Defaults?programId={}",
            first.unwrap()
        ))
        .await
        .json();
        assert_eq!(defaults["Type"], "SeriesTimer");
        assert_eq!(defaults["RecordNewOnly"], true);
        assert_eq!(defaults["RecordAnyChannel"], false);
        assert_eq!(
            defaults["Days"]
                .as_array()
                .map(Vec::len),
            Some(7)
        );
        post("/LiveTv/SeriesTimers".into(), defaults.clone()).await;
        post("/LiveTv/SeriesTimers".into(), defaults).await;
        let list: Value = get("/LiveTv/SeriesTimers".into())
            .await
            .json();
        assert_eq!(list["TotalRecordCount"], 1);
        let series = list["Items"][0].clone();
        assert_eq!(series["Name"], "News");
        assert_eq!(series["ChannelName"], "One");
        let id = series["Id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            count(&format!("/LiveTv/Timers?seriesTimerId={id}")).await,
            3
        );
        let guide: Value = get("/LiveTv/Programs".into())
            .await
            .json();
        assert_eq!(guide["Items"][0]["SeriesTimerId"], id.as_str());

        // One showing less, and it stays away when the series changes.
        let one = guide["Items"][0]["TimerId"]
            .as_str()
            .unwrap()
            .to_string();
        delete(format!("/LiveTv/Timers/{one}")).await;
        assert_eq!(count("/LiveTv/Timers").await, 2);
        let mut changed = series;
        // As jellyfin-web sends it.
        changed["KeepUpTo"] = json!("5");
        changed["PostPaddingSeconds"] = json!(300);
        post(format!("/LiveTv/SeriesTimers/{id}"), changed).await;
        let series: Value = get(format!("/LiveTv/SeriesTimers/{id}"))
            .await
            .json();
        assert_eq!(series["KeepUpTo"], 5);
        let timers: Value = get("/LiveTv/Timers".into())
            .await
            .json();
        assert_eq!(timers["TotalRecordCount"], 2);
        assert_eq!(timers["Items"][0]["PostPaddingSeconds"], 300);

        // Recording that showing by hand after all.
        post(
            "/LiveTv/Timers".into(),
            json!({ "ProgramId": first.unwrap() }),
        )
        .await;
        assert_eq!(count("/LiveTv/Timers").await, 3);

        delete(format!("/LiveTv/SeriesTimers/{id}")).await;
        assert_eq!(count("/LiveTv/SeriesTimers").await, 0);
        // The one planned by hand is not the series'.
        assert_eq!(count("/LiveTv/Timers").await, 1);
    }
}
