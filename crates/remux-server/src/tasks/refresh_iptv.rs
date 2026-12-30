use anyhow::Result;
use async_trait::async_trait;
use chrono::Utc;
use std::{collections::HashSet, sync::Arc};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::{
    LibraryChange, ProgressReporter, Task, TaskCategory, TaskService,
    catalog_import_shared::{
        CatalogImport, import_catalog_items, prune_stale_iptv_channels,
        remove_stale_catalog_memberships,
    },
};
use crate::{AppContext, db};

pub struct RefreshIptvTask;

#[async_trait]
impl Task for RefreshIptvTask {
    fn key(&self) -> &str {
        "RefreshIptv"
    }
    fn name(&self) -> &str {
        "Refresh IPTV"
    }
    fn description(&self) -> &str {
        "Imports channel catalogs and fetches programme guide data for all configured IPTV sources."
    }
    fn short_description(&self) -> &str {
        "Syncs channels and EPG data from all IPTV sources"
    }
    fn category(&self) -> TaskCategory {
        TaskCategory::LiveTv
    }

    async fn run(
        &self,
        ctx: AppContext,
        _tasks: Arc<TaskService>,
        progress: ProgressReporter,
    ) -> Result<LibraryChange> {
        let iptv_runtimes = ctx
            .addons
            .catalogs_for_kinds(&ctx, &[db::MediaKind::TvChannel])
            .await;

        // A server without IPTV has nothing to refresh, so it reports no
        // change and clients don't reload. Channels left by a source that is
        // gone still go through the prune below once.
        if iptv_runtimes.is_empty() && !has_channels(&ctx.db).await {
            progress.set(100.0);
            return Ok(LibraryChange::Unchanged);
        }

        let global_max = db::Settings::get_config_or_default(&ctx.db)
            .await
            .catalog_max_items
            .unwrap_or(250) as usize;

        let total_work = iptv_runtimes
            .len()
            .max(1);
        let mut valid_collection_ids: HashSet<Uuid> = HashSet::new();
        let mut domain_collection_ids: HashSet<Uuid> = HashSet::new();
        let import_start = Utc::now().naive_utc();

        // Channels are pruned by `updated_at`, so a catalog whose import
        // stopped early would lose the channels on the pages it never reached.
        let mut all_catalogs_complete = true;
        let catalog_progress = progress.scaled(0.0, 50.0);
        for (addon_idx, (runtime, available)) in iptv_runtimes
            .iter()
            .enumerate()
        {
            let addon_progress = catalog_progress.step(addon_idx, total_work);
            let addon_id = runtime
                .row
                .id;

            for cat_info in available {
                domain_collection_ids.insert(cat_info.collection_id);
            }

            let enabled: Vec<_> = available
                .iter()
                .filter(|cat_info| cat_info.enabled)
                .collect();

            debug!(
                addon = %addon_id,
                total = available.len(),
                enabled = enabled.len(),
                "importing enabled IPTV catalogs"
            );

            for (cat_idx, cat_info) in enabled
                .iter()
                .enumerate()
            {
                addon_progress.report(
                    cat_idx,
                    enabled
                        .len()
                        .max(1),
                );

                let full_id = &cat_info.catalog_id;
                let max = cat_info
                    .max_items
                    .map(|n| n as usize)
                    .unwrap_or(global_max);

                valid_collection_ids.insert(cat_info.collection_id);

                let source = match ctx
                    .addons
                    .make_catalog_stream(full_id)
                {
                    Some(s) => s,
                    None => {
                        warn!(catalog = %full_id, "no addon found for catalog, skipping");
                        continue;
                    }
                };

                debug!(catalog = %full_id, max, "importing IPTV catalog items");

                let stream = match source
                    .stream(&ctx)
                    .await
                {
                    Ok(s) => s,
                    Err(e) => {
                        error!(catalog = %full_id, error = %e, "failed to open catalog stream");
                        all_catalogs_complete = false;
                        continue;
                    }
                };

                let completeness = stream.completeness();
                let CatalogImport {
                    counts, new_counts, ..
                } = import_catalog_items(
                    &ctx,
                    cat_info,
                    full_id,
                    max,
                    stream,
                    &addon_progress,
                )
                .await?;
                all_catalogs_complete &= completeness.is_complete();

                info!(catalog = %full_id, total = ?counts, new = ?new_counts, "IPTV catalog import complete");
            }
        }

        remove_stale_catalog_memberships(
            &ctx.db,
            &valid_collection_ids,
            &domain_collection_ids,
        )
        .await;
        if all_catalogs_complete {
            prune_stale_iptv_channels(&ctx.db, import_start).await;
        } else {
            warn!(
                "an IPTV catalog import was incomplete, keeping channels that were not refreshed"
            );
        }

        // Provider lists the stream lookups read (e.g. VOD offered as movie
        // versions), built here so no lookup downloads them.
        for (runtime, _) in &iptv_runtimes {
            let Some(source) = &runtime.catalog else {
                continue;
            };
            let addon_id = runtime
                .row
                .id;
            match source
                .refresh_stream_index(&ctx)
                .await
            {
                Ok(0) => (),
                Ok(count) => {
                    info!(addon = %addon_id, entries = count, "refreshed IPTV stream index")
                }
                Err(e) => {
                    let error = crate::playback::probe::redact_urls_in(&e.to_string());
                    warn!(addon = %addon_id, error = %error, "failed to refresh IPTV stream index");
                }
            }
        }

        if let Err(e) = db::IptvVod::prune_hashes(&ctx.db).await {
            warn!(error = %e, "failed to prune IPTV VOD list hashes");
        }

        let epg_progress = progress.scaled(50.0, 100.0);
        // The provider client: some Xtream panels refuse a guide request
        // without its User-Agent (`xmltv.php` answers 454).
        let client = &*crate::addons::iptv::IPTV_CLIENT;

        for (idx, (runtime, catalogs)) in iptv_runtimes
            .iter()
            .enumerate()
        {
            epg_progress.report(idx, iptv_runtimes.len());

            let addon_id = runtime
                .row
                .id;
            let kind = &runtime
                .row
                .preset
                .kind;
            let config = runtime
                .row
                .preset
                .config
                .expose();

            let guides = crate::addons::iptv::guide_urls(kind, config);
            if guides.is_empty()
                && let Some(source) = &runtime.catalog
            {
                match source
                    .refresh_catalog_guides(&ctx, catalogs)
                    .await
                {
                    Ok(0) => (),
                    Ok(count) => {
                        info!(addon = %addon_id, programs = count, "imported catalog EPG")
                    }
                    Err(e) => {
                        let error =
                            crate::playback::probe::redact_urls_in(&e.to_string());
                        warn!(addon = %addon_id, error = %error, "failed to import catalog EPG");
                    }
                }
            }
            import_guides(&ctx, client, addon_id, &guides).await;
        }

        // Planned recordings follow programmes the new guide moved.
        // Then the new showings of what is recorded as a series are added.
        let planned = async {
            let moved = db::RecordingTimer::follow_guide(&ctx.db).await?;
            let added = db::RecordingSeriesTimer::plan_all(&ctx.db).await?;
            anyhow::Ok(moved || added)
        };
        match planned.await {
            Ok(true) => ctx
                .recordings
                .timers_changed(),
            Ok(false) => {}
            Err(e) => {
                warn!(error = %e, "failed to match planned recordings to the guide")
            }
        }

        progress.set(100.0);
        Ok(LibraryChange::Changed)
    }
}

/// Read an add-on's guides in turn, each for its channels that got no
/// programmes from the ones before it.
async fn import_guides(
    ctx: &AppContext,
    client: &reqwest::Client,
    addon_id: Uuid,
    guides: &[String],
) {
    let started = Utc::now().naive_utc();
    let several = guides.len() > 1;
    for url in guides {
        let shown = crate::playback::probe::redact_url(url);
        // With several guides, a pinned guide id is not matched by name when it
        // is missing from one: it may belong to another.
        let channels: Vec<(Uuid, Option<String>, String)> = match sqlx::query_as(
            "SELECT c.id, COALESCE(c.guide_id, c.tvg_id), \
               CASE WHEN c.guide_id IS NULL OR NOT ? THEN c.title ELSE '' END \
             FROM media c \
             WHERE c.kind = 'tv_channel' AND c.enabled = TRUE \
               AND json_extract(c.external_ids, '$.iptv_source_id') = ? \
               AND NOT EXISTS (SELECT 1 FROM media p \
                 WHERE p.parent_id = c.id AND p.kind = 'tv_program' \
                   AND p.updated_at >= ?)",
        )
        .bind(several)
        .bind(
            addon_id
                .simple()
                .to_string(),
        )
        .bind(started)
        .fetch_all(&ctx.db)
        .await
        {
            Ok(channels) => channels,
            Err(e) => {
                warn!(addon = %addon_id, error = %e, "failed to list channels without a guide");
                return;
            }
        };
        if channels.is_empty() {
            debug!(addon = %addon_id, "no channels left without a guide");
            return;
        }

        debug!(addon = %addon_id, channels = channels.len(), url = %shown, "fetching EPG");
        let imported = if several {
            crate::iptv::stream_import_one_epg_of_several(client, url, &channels, ctx)
                .await
        } else {
            crate::iptv::stream_import_epg(client, url, &channels, ctx).await
        };
        match imported {
            Ok(count) => {
                info!(addon = %addon_id, url = %shown, programs = count, "imported EPG")
            }
            Err(e) => {
                let error = crate::playback::probe::redact_urls_in(&e.to_string());
                warn!(addon = %addon_id, url = %shown, error = %error, "failed to fetch EPG");
            }
        }
    }
}

/// Whether any IPTV channel is stored. On error it answers yes, so the task
/// runs as before.
async fn has_channels(db: &sqlx::SqlitePool) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM media WHERE kind = 'tv_channel')",
    )
    .fetch_one(db)
    .await
    .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integration_test::{auth_header_with_token, authenticated_server};
    use http::header::{AUTHORIZATION, HeaderValue};
    use serde_json::json;

    fn guide(title: &str) -> String {
        format!(
            r#"<?xml version="1.0"?><tv><programme start="20990101120000 +0000" stop="20990101130000 +0000" channel="ch1"><title>{title}</title></programme></tv>"#
        )
    }

    /// A server without IPTV reports no library change, so clients don't
    /// reload after each scheduled run.
    #[tokio::test]
    async fn a_server_without_iptv_reports_no_change() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = guard
            .0
            .clone();
        let tasks = Arc::new(
            TaskService::new(ctx.clone())
                .await
                .unwrap(),
        );
        let change = RefreshIptvTask
            .run(
                ctx.clone(),
                tasks,
                ProgressReporter::new(Default::default()),
            )
            .await
            .unwrap();
        assert_eq!(change, LibraryChange::Unchanged);
    }

    /// An Xtream add-on with an EPG URL, saved as a single address, takes its
    /// guide from there; the provider's xmltv.php isn't needed.
    #[tokio::test]
    async fn xtream_addon_uses_its_epg_url() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = guard
            .0
            .clone();
        let provider = httpmock::MockServer::start();
        provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_live_categories");
            then.status(200)
                .json_body(json!([]));
        });
        provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_live_streams");
            then.status(200)
                .json_body(json!([
                    { "name": "Channel 1", "stream_id": 1, "epg_channel_id": "ch1" }
                ]));
        });
        let provider_guide = provider.mock(|when, then| {
            when.path("/xmltv.php");
            then.status(200)
                .body(guide("Provider guide"));
        });
        let custom_guide = provider.mock(|when, then| {
            when.path("/guide.xml");
            then.status(200)
                .body(guide("Custom guide"));
        });

        server
            .post("/addons")
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .json(&json!({
                "preset": {
                    "kind": "iptv-xtream",
                    "config": {
                        "server_url": provider.base_url(),
                        "username": "user",
                        "password": "pass",
                        "epg_url": provider.url("/guide.xml"),
                        "enable_new_channels": true,
                    }
                },
                "name": "Xtream",
                "resources": ["catalog", "stream"],
            }))
            .await
            .assert_status(http::StatusCode::CREATED);

        let tasks = Arc::new(
            TaskService::new(ctx.clone())
                .await
                .unwrap(),
        );
        RefreshIptvTask
            .run(
                ctx.clone(),
                tasks,
                ProgressReporter::new(Default::default()),
            )
            .await
            .unwrap();

        let titles: Vec<String> =
            sqlx::query_scalar("SELECT title FROM media WHERE kind = 'tv_program'")
                .fetch_all(&ctx.db)
                .await
                .unwrap();
        assert_eq!(titles, vec!["Custom guide".to_string()]);
        custom_guide.assert_hits(1);
        provider_guide.assert_hits(0);
    }

    /// A guide id pinned on a channel survives the channel import and is used
    /// instead of the provider's `tvg_id`.
    #[tokio::test]
    async fn a_pinned_guide_id_is_kept_and_used() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = guard
            .0
            .clone();
        let provider = httpmock::MockServer::start();
        provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_live_categories");
            then.status(200)
                .json_body(json!([]));
        });
        provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_live_streams");
            then.status(200)
                .json_body(json!([
                    { "name": "Channel 1", "stream_id": 1, "epg_channel_id": "wrong.id" }
                ]));
        });
        provider.mock(|when, then| {
            when.path("/xmltv.php");
            then.status(200)
                .body(guide("Pinned guide"));
        });

        server
            .post("/addons")
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .json(&json!({
                "preset": {
                    "kind": "iptv-xtream",
                    "config": {
                        "server_url": provider.base_url(),
                        "username": "user",
                        "password": "pass",
                        "enable_new_channels": true,
                    }
                },
                "name": "Xtream",
                "resources": ["catalog", "stream"],
            }))
            .await
            .assert_status(http::StatusCode::CREATED);

        let tasks = Arc::new(
            TaskService::new(ctx.clone())
                .await
                .unwrap(),
        );
        let refresh = || {
            RefreshIptvTask.run(
                ctx.clone(),
                tasks.clone(),
                ProgressReporter::new(Default::default()),
            )
        };
        let programmes = || async {
            sqlx::query_scalar::<_, String>(
                "SELECT title FROM media WHERE kind = 'tv_program'",
            )
            .fetch_all(&ctx.db)
            .await
            .unwrap()
        };

        refresh()
            .await
            .unwrap();
        assert!(
            programmes()
                .await
                .is_empty()
        );

        sqlx::query("UPDATE media SET guide_id = 'ch1' WHERE kind = 'tv_channel'")
            .execute(&ctx.db)
            .await
            .unwrap();
        refresh()
            .await
            .unwrap();

        assert_eq!(programmes().await, vec!["Pinned guide".to_string()]);
        let (tvg_id, guide_id): (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT tvg_id, guide_id FROM media WHERE kind = 'tv_channel'",
        )
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert_eq!(tvg_id.as_deref(), Some("wrong.id"));
        assert_eq!(guide_id.as_deref(), Some("ch1"));
    }

    /// An add-on's guides fill its channels in order, by guide id or name. A
    /// pinned channel only takes the guide it is pinned to, a channel keeps its
    /// programmes while its guide is down, and other add-ons' channels are left
    /// alone.
    #[tokio::test]
    async fn guides_fill_the_channels_still_without_one() {
        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let web = httpmock::MockServer::start();
        let guide = |ids: &[&str], title: &str| {
            let channels: String = ids
                .iter()
                .map(|id| format!(r#"<channel id="{id}"><display-name>Name {id}</display-name></channel>"#))
                .collect();
            let programmes: String = ids
                .iter()
                .map(|id| format!(r#"<programme start="20990101120000 +0000" stop="20990101130000 +0000" channel="{id}"><title>{title}</title></programme>"#))
                .collect();
            format!("<tv>{channels}{programmes}</tv>")
        };
        let mut mocks = Vec::new();
        // The last guide has both channels, so it shows which one won.
        for (path, body) in [
            ("/a.xml", guide(&["a"], "first")),
            ("/last.xml", guide(&["a", "b"], "last")),
        ] {
            mocks.push(web.mock(|when, then| {
                when.path(path);
                then.status(200)
                    .body(body);
            }));
        }
        let guides = ["/a.xml", "/last.xml"].map(|path| web.url(path));
        let addon = Uuid::new_v4();
        for (title, tvg_id, pin, owner) in [
            ("One", None, Some("a"), addon),
            ("Two", Some("b"), None, addon),
            ("Name b", None, None, addon),
            ("Name a", Some("a"), Some("gone"), addon),
            ("Other", Some("a"), None, Uuid::new_v4()),
        ] {
            let mut channel = db::Media {
                title: title.to_string(),
                kind: db::MediaKind::TvChannel,
                enabled: true,
                ..Default::default()
            };
            channel
                .save(&ctx.db)
                .await
                .unwrap();
            sqlx::query(
                "UPDATE media SET guide_id = ?, tvg_id = ?, enabled = TRUE, \
                 external_ids = json_object('iptv_source_id', ?) WHERE id = ?",
            )
            .bind(pin)
            .bind(tvg_id)
            .bind(
                owner
                    .simple()
                    .to_string(),
            )
            .bind(channel.id)
            .execute(&ctx.db)
            .await
            .unwrap();
        }

        // The last time, the last guide is down.
        for run in 0..3 {
            if run == 2 {
                mocks
                    .remove(1)
                    .delete();
            }
            import_guides(ctx, &reqwest::Client::new(), addon, &guides).await;
            let got: Vec<(String, String)> = sqlx::query_as(
                "SELECT c.title, p.title FROM media p JOIN media c ON c.id = p.parent_id \
                 WHERE p.kind = 'tv_program' ORDER BY c.title",
            )
            .fetch_all(&ctx.db)
            .await
            .unwrap();
            assert_eq!(
                got,
                [("Name b", "last"), ("One", "first"), ("Two", "last")]
                    .map(|(c, p)| (c.to_string(), p.to_string())),
                "run {run}"
            );
        }
    }

    /// Titles of the channels in the default channel list order.
    async fn channel_titles(ctx: &AppContext) -> Vec<String> {
        db::Media::get_by_filter(
            &ctx.db,
            &db::MediaFilter {
                kind: Some(vec![db::MediaKind::TvChannel]),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .records
        .into_iter()
        .map(|m| m.title)
        .collect()
    }

    /// A provider whose category order and channel numbers disagree.
    fn mock_categorised_live(provider: &httpmock::MockServer) {
        provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_live_categories");
            then.status(200)
                .json_body(json!([
                    { "category_id": "2", "category_name": "News" },
                    { "category_id": "1", "category_name": "Sports" }
                ]));
        });
        provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_live_streams");
            then.status(200)
                .json_body(json!([
                    { "name": "Unlisted", "stream_id": 1, "num": 1 },
                    { "name": "Sports 1", "stream_id": 2, "num": 2, "category_id": "1" },
                    { "name": "News 4", "stream_id": 3, "num": 4, "category_id": "2" },
                    { "name": "News 3", "stream_id": 4, "num": 3, "category_id": "2" }
                ]));
        });
    }

    /// By default channels are listed by channel number, as before.
    #[tokio::test]
    async fn channels_are_listed_by_number_by_default() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = guard
            .0
            .clone();
        let provider = httpmock::MockServer::start();
        mock_categorised_live(&provider);
        add_xtream(
            &server,
            &token,
            &provider,
            json!({ "enable_new_channels": true }),
        )
        .await;
        refresh(&ctx).await;
        assert_eq!(
            channel_titles(&ctx).await,
            ["Unlisted", "Sports 1", "News 3", "News 4"]
        );
    }

    /// With Channel order Provider, an Xtream add-on lists channels by
    /// category order, then channel number. An admin `sort_order` still wins.
    #[tokio::test]
    async fn xtream_provider_order_follows_categories_then_number() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = guard
            .0
            .clone();
        let provider = httpmock::MockServer::start();
        mock_categorised_live(&provider);
        add_xtream(
            &server,
            &token,
            &provider,
            json!({ "enable_new_channels": true, "channel_order": "provider" }),
        )
        .await;
        refresh(&ctx).await;
        assert_eq!(
            channel_titles(&ctx).await,
            ["News 3", "News 4", "Sports 1", "Unlisted"]
        );

        sqlx::query("UPDATE media SET sort_order = 1 WHERE title = 'Unlisted'")
            .execute(&ctx.db)
            .await
            .unwrap();
        refresh(&ctx).await;
        assert_eq!(
            channel_titles(&ctx).await,
            ["Unlisted", "News 3", "News 4", "Sports 1"]
        );
    }

    /// With Channel order Provider, an M3U add-on keeps the playlist's own
    /// order, even where it interleaves groups.
    #[tokio::test]
    async fn m3u_provider_order_is_the_playlist_order() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = guard
            .0
            .clone();
        let provider = httpmock::MockServer::start();
        provider.mock(|when, then| {
            when.path("/list.m3u");
            then.status(200)
                .body(
                    "#EXTM3U\n\
                     #EXTINF:-1 tvg-chno=\"9\" group-title=\"News\",News 9\nhttp://s/1\n\
                     #EXTINF:-1 tvg-chno=\"2\" group-title=\"Sports\",Sports 2\nhttp://s/2\n\
                     #EXTINF:-1 tvg-chno=\"5\" group-title=\"News\",News 5\nhttp://s/3\n",
                );
        });
        server
            .post("/addons")
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .json(&json!({
                "preset": { "kind": "iptv-m3u", "config": {
                    "url": provider.url("/list.m3u"),
                    "enable_new_channels": true,
                    "channel_order": "provider",
                } },
                "name": "M3U",
                "resources": ["catalog", "stream"],
            }))
            .await
            .assert_status(http::StatusCode::CREATED);
        refresh(&ctx).await;
        assert_eq!(channel_titles(&ctx).await, ["News 9", "Sports 2", "News 5"]);
    }

    async fn add_xtream(
        server: &axum_test::TestServer,
        token: &str,
        provider: &httpmock::MockServer,
        extra: serde_json::Value,
    ) {
        let mut config = json!({
            "server_url": provider.base_url(),
            "username": "user",
            "password": "pass",
        });
        config
            .as_object_mut()
            .unwrap()
            .extend(
                extra
                    .as_object()
                    .unwrap()
                    .clone(),
            );
        server
            .post("/addons")
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(token)).unwrap(),
            )
            .json(&json!({
                "preset": { "kind": "iptv-xtream", "config": config },
                "name": "Xtream",
                "resources": ["catalog", "stream"],
            }))
            .await
            .assert_status(http::StatusCode::CREATED);
    }

    fn mock_live(provider: &httpmock::MockServer) {
        for action in ["get_live_categories", "get_live_streams"] {
            provider.mock(|when, then| {
                when.path("/player_api.php")
                    .query_param("action", action);
                then.status(200)
                    .json_body(json!([]));
            });
        }
    }

    async fn refresh(ctx: &AppContext) {
        let tasks = Arc::new(
            TaskService::new(ctx.clone())
                .await
                .unwrap(),
        );
        RefreshIptvTask
            .run(
                ctx.clone(),
                tasks,
                ProgressReporter::new(Default::default()),
            )
            .await
            .unwrap();
    }

    async fn xtream_streams(ctx: &AppContext) -> Arc<dyn crate::addons::StreamAddon> {
        ctx.addons
            .catalogs_for_kinds(ctx, &[db::MediaKind::TvChannel])
            .await
            .into_iter()
            .find_map(|(runtime, _)| {
                runtime
                    .stream
                    .clone()
            })
            .unwrap()
    }

    fn movie(title: &str, tmdb: Option<i64>, year: i32) -> db::Media {
        db::Media {
            kind: db::MediaKind::Movie,
            title: title.into(),
            released_at: chrono::NaiveDate::from_ymd_opt(year, 6, 1)
                .and_then(|d| d.and_hms_opt(0, 0, 0)),
            external_ids: db::ExternalIds {
                tmdb,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn urls(streams: Vec<crate::stream::StreamInfo>) -> Vec<(String, String)> {
        streams
            .into_iter()
            .map(|s| match s.descriptor {
                crate::stream::StreamDescriptor::Http { url, .. } => (
                    s.name
                        .unwrap_or_default(),
                    url,
                ),
                other => panic!("not an HTTP stream: {other:?}"),
            })
            .collect()
    }

    /// Titles of the streams the server routes to `media` from every add-on,
    /// the path a movie or episode page takes.
    async fn routed(ctx: &AppContext, media: &db::Media) -> Vec<String> {
        ctx.addons
            .get_streams(media, ctx, None)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.title)
            .collect()
    }

    /// Refresh IPTV stores the VOD list; a movie lookup reads the table and
    /// never asks the provider.
    #[tokio::test]
    async fn refresh_stores_the_vod_list_and_lookups_stay_offline() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = guard
            .0
            .clone();
        let provider = httpmock::MockServer::start();
        mock_live(&provider);
        let vod_list = provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_vod_streams");
            then.status(200)
                .json_body(json!([
                    { "name": "Heat (1995)", "stream_id": 7, "tmdb": "949", "container_extension": "mkv" },
                    { "name": "Dune", "stream_id": 8, "tmdb": "", "releasedate": "2021-09-15" },
                    { "name": "Other", "stream_id": 9, "tmdb": 1 },
                ]));
        });
        add_xtream(
            &server,
            &token,
            &provider,
            json!({ "vod_as_streams": true }),
        )
        .await;

        refresh(&ctx).await;
        vod_list.assert_hits(1);
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM iptv_items WHERE kind = 'movie'")
                .fetch_one(&ctx.db)
                .await
                .unwrap();
        assert_eq!(rows, 3);

        let addon = xtream_streams(&ctx).await;
        let heat = movie("Heat", Some(949), 1995);
        assert!(addon.supports(&heat));
        let base = provider.base_url();
        assert_eq!(
            urls(
                addon
                    .get_streams(&heat, &ctx, None)
                    .await
                    .unwrap()
            ),
            [(
                "Heat (1995)".to_string(),
                format!("{base}/movie/user/pass/7.mkv")
            )]
        );
        // No TMDB id on the VOD side: exact title and year.
        assert_eq!(
            urls(
                addon
                    .get_streams(&movie("Dune", Some(438631), 2021), &ctx, None)
                    .await
                    .unwrap()
            ),
            [("Dune".to_string(), format!("{base}/movie/user/pass/8.mp4"))]
        );
        // The server asks the add-on for the movie, and the live TV catalog
        // stays out of the library catalog import.
        assert_eq!(routed(&ctx, &heat).await, ["Heat (1995)"]);
        assert!(
            ctx.addons
                .catalogs_for_kinds(
                    &ctx,
                    &[db::MediaKind::Movie, db::MediaKind::Series]
                )
                .await
                .iter()
                .all(|(runtime, _)| runtime
                    .row
                    .preset
                    .kind
                    != "iptv-xtream")
        );
        // The lookups made no provider call.
        vod_list.assert_hits(1);
    }

    /// Off (the default): movies are not asked about and nothing is stored.
    #[tokio::test]
    async fn vod_as_streams_is_off_by_default() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = guard
            .0
            .clone();
        let provider = httpmock::MockServer::start();
        mock_live(&provider);
        let vod_list = provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_vod_streams");
            then.status(200)
                .json_body(json!([{ "name": "Heat", "stream_id": 7, "tmdb": 949 }]));
        });
        add_xtream(&server, &token, &provider, json!({})).await;

        refresh(&ctx).await;
        vod_list.assert_hits(0);
        let heat = movie("Heat", Some(949), 1995);
        assert!(
            !xtream_streams(&ctx)
                .await
                .supports(&heat)
        );
        assert!(
            routed(&ctx, &heat)
                .await
                .is_empty()
        );
    }

    /// Refresh IPTV stores the provider's series list in the add-on's own
    /// index without looking at the library, and reads no episodes. The
    /// first request for an episode reads its series' episodes once; later
    /// requests stay offline. A refresh reads again only series that were
    /// read before and that the provider changed since. A failing read is not
    /// repeated on the next request, and a series the provider doesn't list
    /// costs no provider call.
    #[tokio::test]
    async fn series_episodes_are_read_on_request_and_kept_current() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = guard
            .0
            .clone();
        let provider = httpmock::MockServer::start();
        mock_live(&provider);
        provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_vod_streams");
            then.status(200)
                .json_body(json!([]));
        });
        let list = |office_modified: &str| {
            let office_modified = office_modified.to_string();
            provider.mock(move |when, then| {
                when.path("/player_api.php")
                    .query_param("action", "get_series");
                then.status(200)
                    .json_body(json!([
                        { "name": "The Office (US)", "series_id": 1, "tmdb": "2316", "last_modified": office_modified },
                        { "name": "Dark (2017)", "series_id": 2, "tmdb": "", "last_modified": "200" },
                        { "name": "Broken (2020)", "series_id": 3, "tmdb": 4242, "last_modified": "300" },
                    ]));
            })
        };
        let info = |id: &str, eps: serde_json::Value| {
            provider.mock(|when, then| {
                when.path("/player_api.php")
                    .query_param("action", "get_series_info")
                    .query_param("series_id", id);
                then.status(200)
                    .json_body(json!({ "episodes": eps }));
            })
        };
        let office = info(
            "1",
            json!({ "1": [{ "id": "11", "season": 1, "episode_num": 1, "title": "Pilot", "container_extension": "mkv" }] }),
        );
        let dark = info("2", json!({ "1": [{ "id": "21", "episode_num": 2 }] }));
        let broken = provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_series_info")
                .query_param("series_id", "3");
            then.status(500);
        });
        let mut listing = list("100");
        add_xtream(
            &server,
            &token,
            &provider,
            json!({ "vod_as_streams": true }),
        )
        .await;

        // The library is empty and the refresh never looks at it: the whole
        // list is stored, and no episodes are read.
        refresh(&ctx).await;
        office.assert_hits(0);
        dark.assert_hits(0);
        broken.assert_hits(0);
        let listed: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM iptv_items WHERE kind = 'series'")
                .fetch_one(&ctx.db)
                .await
                .unwrap();
        assert_eq!(listed, 3);

        let series = |title: &str, tmdb: i64, year: i32| db::Media {
            id: Uuid::new_v4(),
            kind: db::MediaKind::Series,
            title: title.into(),
            released_at: chrono::NaiveDate::from_ymd_opt(year, 3, 24)
                .and_then(|d| d.and_hms_opt(0, 0, 0)),
            external_ids: db::ExternalIds {
                tmdb: Some(tmdb),
                ..Default::default()
            },
            ..Default::default()
        };
        // The stream path hands the add-on the episode with its series loaded.
        let episode = |series: &db::Media, season: i64, number: i64| db::Media {
            kind: db::MediaKind::Episode,
            parent_idx: Some(season),
            idx: Some(number),
            grandparent_id: Some(series.id),
            grandparent: Some(Arc::new(series.clone())),
            ..Default::default()
        };
        let the_office = series("The Office", 2316, 2005);
        let dark_series = series("Dark", 70523, 2017);
        let broken_series = series("Broken", 4242, 2020);
        let unlisted = series("Severance", 95396, 2022);

        let addon = xtream_streams(&ctx).await;
        let streams = |media: db::Media| {
            let (addon, ctx) = (addon.clone(), ctx.clone());
            async move {
                urls(
                    addon
                        .get_streams(&media, &ctx, None)
                        .await
                        .unwrap(),
                )
            }
        };
        assert!(addon.supports(&episode(&the_office, 1, 1)));
        let base = provider.base_url();

        // First request: the series' episodes are read once.
        let pilot = [(
            "Pilot".to_string(),
            format!("{base}/series/user/pass/11.mkv"),
        )];
        assert_eq!(streams(episode(&the_office, 1, 1)).await, pilot);
        office.assert_hits(1);
        assert_eq!(streams(episode(&the_office, 1, 1)).await, pilot);
        assert_eq!(routed(&ctx, &episode(&the_office, 1, 1)).await, ["Pilot"]);
        // An episode the provider doesn't have: no new read either.
        assert!(
            streams(episode(&the_office, 2, 1))
                .await
                .is_empty()
        );
        office.assert_hits(1);

        // The provider series has no TMDB id: title and year.
        assert_eq!(
            streams(episode(&dark_series, 1, 2)).await,
            [(
                "S01E02".to_string(),
                format!("{base}/series/user/pass/21.mp4")
            )]
        );
        dark.assert_hits(1);

        // A failing read isn't repeated on the next request.
        assert!(
            streams(episode(&broken_series, 1, 1))
                .await
                .is_empty()
        );
        assert!(
            streams(episode(&broken_series, 1, 1))
                .await
                .is_empty()
        );
        broken.assert_hits(1);

        // A series the provider doesn't list costs no provider call, and
        // neither does an episode without its series loaded.
        assert!(
            streams(episode(&unlisted, 1, 1))
                .await
                .is_empty()
        );
        let mut orphan = episode(&the_office, 1, 1);
        orphan.grandparent = None;
        assert!(
            streams(orphan)
                .await
                .is_empty()
        );

        // Unchanged list: the refresh reads nothing.
        refresh(&ctx).await;
        office.assert_hits(1);
        dark.assert_hits(1);

        // The provider changed The Office: the refresh reads it again, and
        // only it. Dark is unchanged, Broken was never read.
        listing.delete();
        listing = list("101");
        refresh(&ctx).await;
        office.assert_hits(2);
        dark.assert_hits(1);
        broken.assert_hits(1);
        assert_eq!(streams(episode(&the_office, 1, 1)).await, pilot);
        office.assert_hits(2);
        listing.delete();
    }

    /// A movie lookup that finds copies matching only by title and year, the
    /// list giving no TMDB id, reads their details (`get_vod_info`) once:
    /// a copy with the movie's id stays, one with another id is dropped, and
    /// one whose details have no id either still matches by title and year.
    /// The answers are kept on the rows across list refreshes; a failing read
    /// is not repeated on the next request; a copy the list gives an id, or a
    /// library movie without one, costs no read.
    #[tokio::test]
    async fn vod_details_confirm_a_title_and_year_match_on_request() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = guard
            .0
            .clone();
        let provider = httpmock::MockServer::start();
        mock_live(&provider);
        provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_series");
            then.status(200)
                .json_body(json!([]));
        });
        let list = |heat: &str| {
            let heat = heat.to_string();
            provider.mock(move |when, then| {
                when.path("/player_api.php")
                    .query_param("action", "get_vod_streams");
                then.status(200)
                    .json_body(json!([
                        { "name": "Halloween (2018)", "stream_id": 1, "tmdb": "" },
                        { "name": "Halloween (2018)", "stream_id": 2 },
                        { "name": "Nosferatu (1922)", "stream_id": 3, "tmdb": "" },
                        { "name": "Halloween (2018)", "stream_id": 4 },
                        { "name": heat, "stream_id": 5, "tmdb": 949, "year": "1995" },
                    ]));
            })
        };
        let info = |id: &str, body: serde_json::Value| {
            provider.mock(|when, then| {
                when.path("/player_api.php")
                    .query_param("action", "get_vod_info")
                    .query_param("vod_id", id);
                then.status(200)
                    .json_body(body);
            })
        };
        let right = info("1", json!({ "info": { "tmdb_id": "424139" } }));
        let other = info("2", json!({ "info": { "tmdb_id": 1015 } }));
        let no_id = info("3", json!({ "info": [] }));
        let heat_info = info("5", json!({ "info": { "tmdb_id": "949" } }));
        let failing = provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_vod_info")
                .query_param("vod_id", "4");
            then.status(500);
        });
        let mut listing = list("Heat");
        add_xtream(
            &server,
            &token,
            &provider,
            json!({ "vod_as_streams": true }),
        )
        .await;
        refresh(&ctx).await;
        let reads = || [&right, &other, &no_id, &failing, &heat_info].map(|m| m.hits());
        // The refresh reads no details.
        assert_eq!(reads(), [0; 5]);

        let addon = xtream_streams(&ctx).await;
        let streams = |media: db::Media| {
            let (addon, ctx) = (addon.clone(), ctx.clone());
            async move {
                urls(
                    addon
                        .get_streams(&media, &ctx, None)
                        .await
                        .unwrap(),
                )
            }
        };
        let base = provider.base_url();
        let halloween = movie("Halloween", Some(424139), 2018);
        let first = [(
            "Halloween (2018)".to_string(),
            format!("{base}/movie/user/pass/1.mp4"),
        )];
        // Only the copy whose details carry the movie's id is its version.
        assert_eq!(streams(halloween.clone()).await, first);
        assert_eq!(reads(), [1, 1, 0, 1, 0]);
        // Asked once: the answers are stored, the failed read waits.
        assert_eq!(streams(halloween.clone()).await, first);
        assert_eq!(reads(), [1, 1, 0, 1, 0]);

        // Details without an id: title and year still match.
        let nosferatu = [(
            "Nosferatu (1922)".to_string(),
            format!("{base}/movie/user/pass/3.mp4"),
        )];
        assert_eq!(
            streams(movie("Nosferatu", Some(653), 1922)).await,
            nosferatu
        );
        assert_eq!(reads(), [1, 1, 1, 1, 0]);

        // A copy the list gives the id, or a movie without one (title and
        // year then, as before): no read.
        assert_eq!(
            streams(movie("Heat", Some(949), 1995))
                .await
                .len(),
            1
        );
        assert_eq!(
            streams(movie("Halloween", None, 2018))
                .await
                .len(),
            3
        );
        assert_eq!(reads(), [1, 1, 1, 1, 0]);

        // A changed list keeps the answers on the rows.
        listing.delete();
        listing = list("Heat (1995)");
        refresh(&ctx).await;
        assert_eq!(streams(halloween).await, first);
        assert_eq!(
            streams(movie("Nosferatu", Some(653), 1922)).await,
            nosferatu
        );
        assert_eq!(reads(), [1, 1, 1, 1, 0]);
        listing.delete();
    }
}
