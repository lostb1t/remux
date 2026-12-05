//! Incoming call that tells Remux an addon's file source changed, so new
//! files show up without waiting for the next scheduled `RefreshIndexes`.
//!
//! Off unless the addon has a rescan secret. Remote services that can call a
//! URL when a download finishes (a debrid service's `webhook_url` setting, for
//! example) point at `/remux/addons/{id}/rescan?secret=...`. Payloads differ
//! between services and are not documented as a stable format, so the body is
//! never read: any call that carries the right secret means "something
//! changed". Only that addon's index is rescanned, and calls for the same
//! addon that arrive close together run a single rescan.
//!
//! A provider that knows which folder changed can pass it as `path`
//! (`?path=/Some.Torrent.Name/`, relative to the share root, under one of
//! the addon's configured paths). Then only that folder is listed and only
//! rows below it can be pruned, which takes about a second instead of an
//! incremental scan of the whole share. Calls merged into one rescan merge
//! their paths; if any of them has no path, the whole addon is rescanned.
//!
//! `POST /ScheduledTasks/Running/RefreshIndexes` starts a similar task, but
//! needs an admin API key (full admin access if it leaks) and doesn't merge
//! bursts. The rescan secret can do nothing but trigger this addon's rescan.

use std::{sync::Mutex, time::Duration};

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
};
use remux_macros::post;
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    AppState,
    addons::Addon,
    tasks::{RescanScope, TaskService},
};
use axum_anyhow::ApiResult as Result;

/// Addon option holding the secret. An addon without one has no rescan call.
pub const RESCAN_SECRET_OPTION: &str = "rescan_secret";
/// Header alternative to the `secret` query parameter.
const RESCAN_SECRET_HEADER: &str = "x-rescan-secret";
/// How long to wait for more calls before rescanning. A finished download is
/// often followed by more within seconds (season packs, several files).
const QUIET_PERIOD: Duration = Duration::from_secs(30);
/// The quiet period of a call that names a path. Listing one folder costs a
/// single PROPFIND (about 0.3 s on a debrid WebDAV share), so a second scan
/// of it is cheap and there is little to save by waiting long. A few seconds
/// still merge the calls a provider sends for one finished download (one per
/// file of a pack), which arrive together, and keep the whole call well
/// under the 30 s an unscoped rescan waits.
const SCOPED_QUIET_PERIOD: Duration = Duration::from_secs(3);
/// How often to check whether an index scan that was already running when
/// the quiet period ended has finished.
const BUSY_POLL: Duration = Duration::from_secs(5);
/// Tasks that rescan file indexes. A change reported while one runs may have
/// been missed by it, so the rescan waits for it and runs after.
const INDEX_TASKS: [&str; 3] = ["refreshindexes", "refreshlibrary", "rescanaddons"];

#[derive(Debug, Deserialize)]
pub struct RescanQuery {
    secret: Option<String>,
    /// Folder or file to rescan, relative to the share root.
    path: Option<String>,
}

/// Coalesces rescan calls per addon: at most one rescan waits for each addon,
/// covering every call merged into it.
pub(crate) struct RescanDebounce {
    pending: Mutex<Vec<(Uuid, RescanScope)>>,
}

impl RescanDebounce {
    pub(crate) const fn new() -> Self {
        Self {
            pending: Mutex::new(Vec::new()),
        }
    }

    /// `true` when the caller should schedule a rescan of `addon`, `false`
    /// when one is already waiting; `scope` is merged into it either way.
    fn claim(&self, addon: Uuid, scope: RescanScope) -> bool {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((_, waiting)) = pending
            .iter_mut()
            .find(|(id, _)| *id == addon)
        {
            waiting.merge(scope);
            return false;
        }
        pending.push((addon, scope));
        true
    }

    /// Called right before the rescan starts, so a call that arrives while it
    /// runs schedules another one instead of being lost. Returns what the
    /// merged calls asked for.
    fn release(&self, addon: Uuid) -> RescanScope {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match pending
            .iter()
            .position(|(id, _)| *id == addon)
        {
            Some(i) => {
                pending
                    .swap_remove(i)
                    .1
            }
            None => RescanScope::Whole,
        }
    }
}

static DEBOUNCE: RescanDebounce = RescanDebounce::new();

/// Schedules one rescan of `addon` after `quiet`, unless one is already
/// scheduled for it (then `scope` joins that one). Returns whether this call
/// scheduled it.
pub(crate) fn schedule_rescan(
    debounce: &'static RescanDebounce,
    tasks: TaskService,
    addon: Uuid,
    scope: RescanScope,
    quiet: Duration,
    busy_poll: Duration,
) -> bool {
    if !debounce.claim(addon, scope) {
        return false;
    }
    tokio::spawn(async move {
        tokio::time::sleep(quiet).await;
        while index_scan_running(&tasks).await {
            tokio::time::sleep(busy_poll).await;
        }
        let scope = debounce.release(addon);
        crate::tasks::queue_rescan(addon, scope);
        if let Err(error) = tasks
            .run_task("RescanAddons")
            .await
        {
            tracing::warn!(%error, "addon rescan failed to start");
        }
    });
    true
}

async fn index_scan_running(tasks: &TaskService) -> bool {
    tasks
        .get_task_handlers()
        .await
        .iter()
        .any(|(key, view)| {
            INDEX_TASKS.contains(&key.as_str())
                && view.status == crate::tasks::TaskStatus::Running
        })
}

/// Compares without stopping at the first differing byte, so response timing
/// doesn't reveal how much of a guessed secret was right.
fn secret_matches(expected: &str, given: &str) -> bool {
    let (a, b) = (expected.as_bytes(), given.as_bytes());
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

fn configured_secret(addon: &Addon) -> Option<&str> {
    addon
        .preset
        .config
        .get_str(RESCAN_SECRET_OPTION)
}

/// Accepts a change notification for an indexed addon and schedules a
/// debounced rescan of that addon's index, or only of `path` when given.
/// 202 when accepted; 404 when the addon doesn't exist, is disabled, keeps no
/// file index or has no rescan secret; 401 when the secret is wrong; 400 when
/// `path` has a `..` segment or is not under the addon's configured paths.
#[post("/remux/addons/{id}/rescan")]
pub async fn addon_rescan(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Query(query): Query<RescanQuery>,
    headers: HeaderMap,
) -> Result<StatusCode> {
    // The running addon list, not the DB: no query per call, and only an
    // addon that is enabled and keeps a file index can be refreshed.
    let Some(runtime) = state
        .ctx
        .addons
        .get(id)
        .filter(|r| {
            r.row
                .enabled
                && r.index
                    .is_some()
        })
    else {
        return Ok(StatusCode::NOT_FOUND);
    };
    let Some(expected) = configured_secret(&runtime.row) else {
        return Ok(StatusCode::NOT_FOUND);
    };
    let given = query
        .secret
        .or_else(|| {
            headers
                .get(RESCAN_SECRET_HEADER)
                .and_then(|v| {
                    v.to_str()
                        .ok()
                })
                .map(str::to_owned)
        })
        .unwrap_or_default();
    if !secret_matches(expected, given.trim()) {
        return Ok(StatusCode::UNAUTHORIZED);
    }
    let (scope, quiet) = match query.path {
        None => (RescanScope::Whole, QUIET_PERIOD),
        Some(path) => {
            let Some(path) =
                crate::addons::opendal::webdav_scope_path(&runtime.row, &path)
            else {
                return Ok(StatusCode::BAD_REQUEST);
            };
            (RescanScope::Paths(vec![path]), SCOPED_QUIET_PERIOD)
        }
    };
    let scheduled = schedule_rescan(
        &DEBOUNCE,
        state
            .tasks
            .clone(),
        id,
        scope.clone(),
        quiet,
        BUSY_POLL,
    );
    tracing::info!(addon = %runtime.row.name, ?scope, scheduled, "addon rescan requested");
    Ok(StatusCode::ACCEPTED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_must_match_exactly() {
        assert!(secret_matches("s3cret", "s3cret"));
        assert!(!secret_matches("s3cret", "s3cre"));
        assert!(!secret_matches("s3cret", "s3creT"));
        assert!(!secret_matches("s3cret", ""));
    }

    #[test]
    fn debounce_lets_one_rescan_wait_per_addon() {
        let debounce = RescanDebounce::new();
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        assert!(debounce.claim(a, RescanScope::Whole));
        assert!(
            !debounce.claim(a, RescanScope::Whole),
            "a second call joins the waiting rescan"
        );
        assert!(
            debounce.claim(b, RescanScope::Whole),
            "another addon has its own rescan"
        );
        debounce.release(a);
        assert!(
            debounce.claim(a, RescanScope::Whole),
            "a call after the rescan started schedules another"
        );
    }

    fn paths(p: &[&str]) -> RescanScope {
        RescanScope::Paths(
            p.iter()
                .map(|s| s.to_string())
                .collect(),
        )
    }

    #[test]
    fn debounce_merges_the_paths_of_merged_calls() {
        let debounce = RescanDebounce::new();
        let a = Uuid::from_u128(1);
        assert!(debounce.claim(a, paths(&["/X/"])));
        assert!(!debounce.claim(a, paths(&["/Y/"])));
        assert!(!debounce.claim(a, paths(&["/X/"])));
        assert_eq!(debounce.release(a), paths(&["/X/", "/Y/"]));
    }

    #[test]
    fn debounce_rescans_whole_addon_when_any_call_has_no_path() {
        let debounce = RescanDebounce::new();
        let a = Uuid::from_u128(1);
        assert!(debounce.claim(a, paths(&["/X/"])));
        assert!(!debounce.claim(a, RescanScope::Whole));
        assert!(!debounce.claim(a, paths(&["/Y/"])));
        assert_eq!(debounce.release(a), RescanScope::Whole);
        assert!(debounce.claim(a, RescanScope::Whole));
        assert!(!debounce.claim(a, paths(&["/Y/"])));
        assert_eq!(debounce.release(a), RescanScope::Whole);
    }

    /// A WebDAV endpoint stand-in that counts connections and answers 500.
    async fn counting_endpoint()
    -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let url = format!(
            "http://{}",
            listener
                .local_addr()
                .unwrap()
        );
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener
                    .accept()
                    .await
                else {
                    break;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = socket
                    .read(&mut buf)
                    .await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        (url, hits)
    }

    #[tokio::test]
    async fn burst_of_calls_rescans_only_the_named_addon_once() {
        static TEST_DEBOUNCE: RescanDebounce = RescanDebounce::new();
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = guard
            .0
            .clone();
        let (named_url, named_hits) = counting_endpoint().await;
        let (other_url, other_hits) = counting_endpoint().await;
        let named =
            insert_addon(&ctx, serde_json::json!({"endpoint": named_url})).await;
        insert_addon(&ctx, serde_json::json!({"endpoint": other_url})).await;
        ctx.addons
            .reload(&ctx.db, &ctx.config)
            .await
            .unwrap();
        let tasks = TaskService::new(ctx.clone())
            .await
            .unwrap();
        let quiet = Duration::from_millis(50);
        let poll = Duration::from_millis(10);
        assert!(schedule_rescan(
            &TEST_DEBOUNCE,
            tasks.clone(),
            named.id,
            RescanScope::Whole,
            quiet,
            poll
        ));
        for _ in 0..5 {
            assert!(!schedule_rescan(
                &TEST_DEBOUNCE,
                tasks.clone(),
                named.id,
                RescanScope::Whole,
                quiet,
                poll
            ));
        }
        let mut ran = None;
        for _ in 0..200 {
            ran = crate::db::TaskResult::get_by_task_id(&ctx.db, "RescanAddons")
                .await
                .unwrap();
            if ran.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(ran.is_some(), "the coalesced rescan never ran");
        assert!(
            named_hits.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "the named addon's index was not scanned"
        );
        assert_eq!(
            other_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "an addon that was not named must not be scanned"
        );
        assert!(
            TEST_DEBOUNCE.claim(named.id, RescanScope::Whole),
            "the debounce is released once the rescan starts"
        );
    }

    async fn insert_addon(ctx: &crate::AppContext, config: serde_json::Value) -> Addon {
        let now = chrono::Utc::now().naive_utc();
        let row = Addon {
            id: crate::common::get_uuid(),
            name: "files".into(),
            preset: crate::addons::AddonPresetRef {
                kind: "opendal-webdav".into(),
                config: config.into(),
            },
            resources: vec![],
            types: None,
            enabled: true,
            priority: 0,
            created_at: now,
            updated_at: now,
            system: false,
            is_default: true,
            http_redirect_stream: false,
            subtitle_extraction: false,
            probe_on_scan: false,
            service_filter: vec![],
        };
        row.insert(&ctx.db)
            .await
            .unwrap();
        row
    }

    #[tokio::test]
    async fn rescan_requires_the_addon_secret() {
        let (server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let without =
            insert_addon(ctx, serde_json::json!({"endpoint": "http://x"})).await;
        let with = insert_addon(
            ctx,
            serde_json::json!({"endpoint": "http://x", "rescan_secret": "abc123"}),
        )
        .await;
        ctx.addons
            .reload(&ctx.db, &ctx.config)
            .await
            .unwrap();

        // No secret configured: the rescan call doesn't exist for this addon.
        server
            .post(&format!("/remux/addons/{}/rescan?secret=", without.id))
            .expect_failure()
            .await
            .assert_status(StatusCode::NOT_FOUND);
        // Unknown addon.
        server
            .post(&format!(
                "/remux/addons/{}/rescan?secret=abc123",
                Uuid::nil()
            ))
            .expect_failure()
            .await
            .assert_status(StatusCode::NOT_FOUND);
        // Wrong or missing secret.
        server
            .post(&format!("/remux/addons/{}/rescan?secret=nope", with.id))
            .expect_failure()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        server
            .post(&format!("/remux/addons/{}/rescan", with.id))
            .expect_failure()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        // Right secret, in the query or the header; the body is ignored.
        server
            .post(&format!("/remux/addons/{}/rescan?secret=abc123", with.id))
            .text("{\"anything\": [1, 2]}")
            .await
            .assert_status(StatusCode::ACCEPTED);
        server
            .post(&format!("/remux/addons/{}/rescan", with.id))
            .add_header("x-rescan-secret", "abc123")
            .await
            .assert_status(StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn rescan_path_must_be_under_the_configured_paths() {
        let (server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let addon = insert_addon(
            ctx,
            serde_json::json!({
                "endpoint": "http://x",
                "paths": ["/Movies/"],
                "rescan_secret": "abc123",
            }),
        )
        .await;
        ctx.addons
            .reload(&ctx.db, &ctx.config)
            .await
            .unwrap();
        let call = |path: &str| {
            format!(
                "/remux/addons/{}/rescan?secret=abc123&path={}",
                addon.id,
                urlencoding::encode(path)
            )
        };
        for bad in [
            "/Other/",
            "/Movies/../Other/",
            "/Movies/a/../../x",
            "/Movi",
            "",
        ] {
            server
                .post(&call(bad))
                .expect_failure()
                .await
                .assert_status(StatusCode::BAD_REQUEST);
        }
        // The secret is checked before the path.
        server
            .post(&format!("/remux/addons/{}/rescan?path=/Other/", addon.id))
            .expect_failure()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        for good in [
            "/Movies/",
            "/Movies/Some.Torrent.Name/",
            "Movies/A..B/x.mkv",
        ] {
            server
                .post(&call(good))
                .await
                .assert_status(StatusCode::ACCEPTED);
        }
    }
}
