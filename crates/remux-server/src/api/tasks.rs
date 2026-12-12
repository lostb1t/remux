use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use remux_macros::{delete, get, post};
use uuid::Uuid;

use crate::{
    AppState, api,
    db::auth,
    tasks::{TaskCategory, TaskStatus, TaskView},
};
use axum_anyhow::ApiResult as Result;
use remux_sdks::remux::TaskTriggerInfoType;

// 1 tick = 100 nanoseconds (Windows FILETIME / .NET TimeSpan)
const TICKS_PER_SECOND: i64 = 10_000_000;
const TICKS_PER_HOUR: i64 = 3600 * TICKS_PER_SECOND;
const TICKS_PER_MINUTE: i64 = 60 * TICKS_PER_SECOND;

fn db_trigger_to_jellyfin(trigger: &api::db::TaskTrigger) -> api::TaskTriggerInfo {
    let cron = trigger
        .cron
        .as_deref();
    let (time_of_day_ticks, interval_ticks, day_of_week) = match trigger.kind {
        TaskTriggerInfoType::StartupTrigger => (None, None, None),
        TaskTriggerInfoType::IntervalTrigger => {
            (None, cron.and_then(cron_to_interval_ticks), None)
        }
        TaskTriggerInfoType::WeeklyTrigger => {
            let ticks = cron.and_then(cron_to_time_of_day_ticks);
            let day = cron
                .and_then(cron_to_day_name)
                .map(str::to_string);
            (ticks, None, day)
        }
        TaskTriggerInfoType::DailyTrigger => {
            (cron.and_then(cron_to_time_of_day_ticks), None, None)
        }
    };

    api::TaskTriggerInfo {
        r#type: Some(
            trigger
                .kind
                .to_string(),
        ),
        time_of_day_ticks,
        interval_ticks,
        day_of_week,
        max_runtime_ticks: trigger
            .time_limit_hours
            .map(|h| h * TICKS_PER_HOUR),
    }
}

/// Parse `0 MIN HOUR * * [DAY]` cron into ticks-since-midnight.
/// Field order: SEC MIN HOUR DOM MON DOW
fn cron_to_time_of_day_ticks(cron: &str) -> Option<i64> {
    let mut parts = cron.split_whitespace();
    parts.next(); // sec
    let min: i64 = parts
        .next()?
        .parse()
        .ok()?;
    let hour: i64 = parts
        .next()?
        .parse()
        .ok()?;
    Some(hour * TICKS_PER_HOUR + min * TICKS_PER_MINUTE)
}

/// Parse `0 */MIN * * * *` or `0 0 */HOURS * * *` interval cron into ticks.
fn cron_to_interval_ticks(cron: &str) -> Option<i64> {
    let parts: Vec<&str> = cron
        .split_whitespace()
        .collect();
    if let Some(min) = parts
        .get(1)
        .and_then(|s| s.strip_prefix("*/"))
        .and_then(|s| {
            s.parse::<i64>()
                .ok()
        })
    {
        return Some(min * TICKS_PER_MINUTE);
    }
    if let Some(hours) = parts
        .get(2)
        .and_then(|s| s.strip_prefix("*/"))
        .and_then(|s| {
            s.parse::<i64>()
                .ok()
        })
    {
        return Some(hours * TICKS_PER_HOUR);
    }
    None
}

/// Parse `0 MIN HOUR * * DAY_NUM` cron into day name.
/// Croner uses POSIX weekdays: 1=Mon … 6=Sat, 7=Sun.
fn cron_to_day_name(cron: &str) -> Option<&'static str> {
    let day_num: u8 = cron
        .split_whitespace()
        .nth(5)?
        .parse()
        .ok()?;
    Some(match day_num {
        1 => "Monday",
        2 => "Tuesday",
        3 => "Wednesday",
        4 => "Thursday",
        5 => "Friday",
        6 => "Saturday",
        _ => "Sunday", // 7 or 0
    })
}

/// A stored (UTC) task time as an ISO 8601 / RFC 3339 timestamp, the way
/// Jellyfin serializes `StartTimeUtc` / `EndTimeUtc`
/// (`2026-12-01T12:10:47.418Z`). `NaiveDateTime`'s `Display` gives
/// `2026-12-01 12:10:47.418…` instead, which strict date parsers reject.
fn utc_timestamp(at: chrono::NaiveDateTime) -> String {
    at.and_utc()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn task_info(
    handler: &TaskView,
    triggers: Vec<api::db::TaskTrigger>,
    last_result: Option<api::db::TaskResult>,
) -> api::TaskInfo {
    let task = &handler.task;

    let state_str = match &handler.status {
        TaskStatus::Idle => "Idle",
        TaskStatus::Running => "Running",
        TaskStatus::Stopped => "Stopped",
        TaskStatus::Failed(_) => "Failed",
    };

    let (last_execution_result, last_execution_date) = match last_result {
        Some(r) => {
            let result = api::TaskResult {
                status: Some(
                    match r.status {
                        api::db::TaskResultStatus::Completed => "Completed",
                        api::db::TaskResultStatus::Failed => "Failed",
                        api::db::TaskResultStatus::Stopped => "Stopped",
                    }
                    .to_string(),
                ),
                name: Some(
                    task.name()
                        .to_string(),
                ),
                id: Some(
                    task.key()
                        .to_string(),
                ),
                key: Some(
                    task.key()
                        .to_string(),
                ),
                start_time_utc: Some(utc_timestamp(r.start_at)),
                end_time_utc: Some(utc_timestamp(r.end_at)),
                ..Default::default()
            };
            (Some(result), Some(utc_timestamp(r.end_at)))
        }
        None => (None, None),
    };

    api::TaskInfo {
        name: task
            .name()
            .to_string(),
        state: Some(state_str.to_string()),
        current_progress_percentage: Some(handler.progress),
        id: task
            .key()
            .to_string(),
        key: Some(
            task.key()
                .to_string(),
        ),
        last_execution_result,
        last_execution_date,
        triggers: Some(
            triggers
                .iter()
                .map(db_trigger_to_jellyfin)
                .collect(),
        ),
        description: Some(
            task.description()
                .to_string(),
        ),
        short_description: Some(
            task.short_description()
                .to_string(),
        ),
        category: Some(
            task.category()
                .to_string(),
        ),
        is_hidden: Some(false),
        is_enabled: Some(true),
        can_be_terminated: Some(true),
        can_be_deleted: Some(false),
        remux: Some(api::TaskRemuxExt {
            destructive: task.destructive(),
        }),
    }
}

/// Get scheduled tasks
#[get("/scheduledtasks")]
pub async fn scheduled_tasks(
    State(state): State<AppState>,
    _session: auth::AdminSession,
) -> Result<impl axum::response::IntoResponse> {
    let task_handlers = state
        .tasks
        .get_task_handlers()
        .await;

    // Fetch all triggers once and group by lowercase task_id to avoid N+1
    let all_triggers = api::db::TaskTrigger::get_all(
        &state
            .ctx
            .db,
    )
    .await?;
    let mut triggers_by_task: std::collections::HashMap<
        String,
        Vec<api::db::TaskTrigger>,
    > = std::collections::HashMap::new();
    for trigger in all_triggers {
        triggers_by_task
            .entry(
                trigger
                    .task_id
                    .to_lowercase(),
            )
            .or_default()
            .push(trigger);
    }

    let mut task_infos: Vec<api::TaskInfo> = Vec::new();

    for (key, handler) in task_handlers.iter() {
        let last_result = api::db::TaskResult::get_by_task_id(
            &state
                .ctx
                .db,
            key,
        )
        .await
        .ok()
        .flatten();
        let triggers = triggers_by_task
            .remove(key)
            .unwrap_or_default();
        task_infos.push(task_info(handler, triggers, last_result));
    }

    task_infos.sort_by(|a, b| {
        let rank = |cat: Option<&String>| {
            cat.and_then(|s| {
                s.parse::<TaskCategory>()
                    .ok()
            })
            .map(TaskCategory::rank)
            .unwrap_or(usize::MAX)
        };
        rank(
            a.category
                .as_ref(),
        )
        .cmp(&rank(
            b.category
                .as_ref(),
        ))
        .then_with(|| {
            a.name
                .cmp(&b.name)
        })
    });

    Ok(Json(task_infos))
}

/// Get task by ID
#[get("/scheduledtasks/{task_id}")]
pub async fn get_task_by_id(
    Path(task_id): Path<String>,
    State(state): State<AppState>,
    _session: auth::AdminSession,
) -> Result<impl axum::response::IntoResponse> {
    let task_handlers = state
        .tasks
        .get_task_handlers()
        .await;
    let handler = task_handlers
        .get(&task_id)
        .ok_or_else(|| anyhow::anyhow!("Task not found"))?;

    let last_result = api::db::TaskResult::get_by_task_id(
        &state
            .ctx
            .db,
        &task_id,
    )
    .await
    .ok()
    .flatten();
    let triggers = api::db::TaskTrigger::get_by_task_id(
        &state
            .ctx
            .db,
        &task_id,
    )
    .await?;

    Ok(Json(task_info(handler, triggers, last_result)))
}

#[post("/scheduledtasks/running/{task_id}")]
pub async fn start_task(
    Path(task_id): Path<String>,
    State(state): State<AppState>,
    _session: auth::AdminSession,
) -> Result<impl axum::response::IntoResponse> {
    state
        .tasks
        .run_task(&task_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[delete("/scheduledtasks/running/{task_id}")]
pub async fn stop_task(
    Path(task_id): Path<String>,
    State(state): State<AppState>,
    _session: auth::AdminSession,
) -> Result<impl axum::response::IntoResponse> {
    state
        .tasks
        .stop_task(&task_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn day_name_to_cron(day: &str) -> u8 {
    // Croner POSIX weekdays: 1=Mon … 6=Sat, 7=Sun
    match day {
        "Monday" => 1,
        "Tuesday" => 2,
        "Wednesday" => 3,
        "Thursday" => 4,
        "Friday" => 5,
        "Saturday" => 6,
        _ => 7, // Sunday
    }
}

fn trigger_to_cron(t: &api::TaskTriggerInfo) -> Option<String> {
    let kind = t
        .r#type
        .as_deref()
        .and_then(|s| {
            s.parse::<TaskTriggerInfoType>()
                .ok()
        })
        .unwrap_or(TaskTriggerInfoType::DailyTrigger);

    match kind {
        TaskTriggerInfoType::StartupTrigger => None,
        TaskTriggerInfoType::IntervalTrigger => {
            let ticks = t.interval_ticks?;
            if ticks % TICKS_PER_HOUR == 0 {
                let hours = ticks / TICKS_PER_HOUR;
                Some(format!("0 0 */{hours} * * *"))
            } else {
                let minutes = (ticks / TICKS_PER_MINUTE).max(1);
                Some(format!("0 */{minutes} * * * *"))
            }
        }
        TaskTriggerInfoType::DailyTrigger | TaskTriggerInfoType::WeeklyTrigger => {
            let ticks = t.time_of_day_ticks?;
            let total_secs = ticks / TICKS_PER_SECOND;
            let hour = total_secs / 3600;
            let min = (total_secs % 3600) / 60;
            if kind == TaskTriggerInfoType::WeeklyTrigger {
                let day = day_name_to_cron(
                    t.day_of_week
                        .as_deref()
                        .unwrap_or("Sunday"),
                );
                Some(format!("0 {min} {hour} * * {day}"))
            } else {
                Some(format!("0 {min} {hour} * * *"))
            }
        }
    }
}

#[post("/scheduledtasks/{task_id}/triggers")]
pub async fn update_task_triggers(
    Path(task_id): Path<String>,
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Json(trigger_infos): Json<Vec<api::TaskTriggerInfo>>,
) -> Result<impl axum::response::IntoResponse> {
    let triggers: Vec<api::db::TaskTrigger> = trigger_infos
        .into_iter()
        .map(|t| api::db::TaskTrigger {
            id: Uuid::new_v4().to_string(),
            task_id: task_id.clone(),
            kind: t
                .r#type
                .as_deref()
                .and_then(|s| {
                    s.parse::<TaskTriggerInfoType>()
                        .ok()
                })
                .unwrap_or(TaskTriggerInfoType::DailyTrigger),
            time_limit_hours: t
                .max_runtime_ticks
                .map(|ticks| ticks / TICKS_PER_HOUR),
            cron: trigger_to_cron(&t),
        })
        .collect();

    state
        .tasks
        .replace_triggers(&task_id, triggers)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn last_execution_times_are_rfc3339_utc() {
        let at = |s: &str| {
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f").unwrap()
        };
        let view = TaskView {
            task: Arc::new(crate::tasks::RefreshAllMetaTask),
            status: TaskStatus::Idle,
            progress: 0.0,
        };
        let last = api::db::TaskResult {
            task_id: "RefreshAllMeta".to_string(),
            start_at: at("2026-12-01 12:10:47.418123456"),
            end_at: at("2026-12-01 12:11:02"),
            status: api::db::TaskResultStatus::Completed,
        };

        let info = task_info(&view, Vec::new(), Some(last));

        let result = info
            .last_execution_result
            .expect("last execution result");
        assert_eq!(
            result
                .start_time_utc
                .as_deref(),
            Some("2026-12-01T12:10:47.418Z")
        );
        assert_eq!(
            result
                .end_time_utc
                .as_deref(),
            Some("2026-12-01T12:11:02.000Z")
        );
        assert_eq!(
            info.last_execution_date
                .as_deref(),
            Some("2026-12-01T12:11:02.000Z")
        );
    }

    #[tokio::test]
    async fn the_guide_refreshes_every_day_by_default() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let triggers = api::db::TaskTrigger::get_by_task_id(
            &guard
                .0
                .db,
            "RefreshIptv",
        )
        .await
        .unwrap();

        let infos: Vec<_> = triggers
            .iter()
            .map(db_trigger_to_jellyfin)
            .collect();
        assert_eq!(infos.len(), 1);
        assert_eq!(
            infos[0]
                .r#type
                .as_deref(),
            Some("IntervalTrigger")
        );
        assert_eq!(infos[0].interval_ticks, Some(24 * TICKS_PER_HOUR));
    }
}
