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

/// Shared by every guide download. Guides can be large, so like the
/// `Client::new()` this replaces it sets no overall request timeout.
static EPG_CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(reqwest::Client::new);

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
        let client = &*EPG_CLIENT;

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

            // An explicit guide URL wins; an Xtream add-on without one falls
            // back to the provider's own xmltv.php.
            let custom_epg_url = config["epg_url"]
                .as_str()
                .filter(|s| !s.is_empty());
            if custom_epg_url.is_none()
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
            let epg_url = if let Some(url) = custom_epg_url {
                url.to_string()
            } else if kind == "iptv-xtream" {
                let server_url = config["server_url"]
                    .as_str()
                    .unwrap_or("")
                    .trim_end_matches('/');
                let user = config["username"]
                    .as_str()
                    .unwrap_or("");
                let pass = config["password"]
                    .as_str()
                    .unwrap_or("");
                if server_url.is_empty() || user.is_empty() {
                    continue;
                }
                format!("{server_url}/xmltv.php?username={user}&password={pass}")
            } else {
                continue;
            };

            let source_id = addon_id
                .simple()
                .to_string();
            let channel_refs: Vec<(Uuid, Option<String>, String)> = sqlx::query_as(
                "SELECT id, COALESCE(guide_id, tvg_id), title FROM media \
                 WHERE kind = 'tv_channel' \
                   AND json_extract(external_ids, '$.iptv_source_id') = ? \
                   AND enabled = TRUE",
            )
            .bind(&source_id)
            .fetch_all(&ctx.db)
            .await
            .unwrap_or_default();

            if channel_refs.is_empty() {
                debug!(addon = %addon_id, "no channels found for EPG import, skipping");
                continue;
            }

            debug!(addon = %addon_id, channels = channel_refs.len(), url = %crate::playback::probe::redact_url(&epg_url), "fetching EPG");
            match crate::iptv::stream_import_epg(client, &epg_url, &channel_refs, &ctx)
                .await
            {
                Ok(count) => info!(addon = %addon_id, programs = count, "imported EPG"),
                Err(e) => warn!(addon = %addon_id, error = %e, "failed to fetch EPG"),
            }
        }

        progress.set(100.0);
        Ok(LibraryChange::Changed)
    }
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

    /// An Xtream add-on with an EPG URL takes its guide from that URL instead
    /// of the provider's xmltv.php.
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
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM iptv_vod")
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

    /// Refresh IPTV reads episodes only for provider series that match the
    /// library, and again only when `last_modified` changes; an episode
    /// lookup reads the table and never asks the provider.
    #[tokio::test]
    async fn refresh_stores_matching_series_episodes_and_lookups_stay_offline() {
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
        provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_series");
            then.status(200)
                .json_body(json!([
                    { "name": "The Office (US)", "series_id": 1, "tmdb": "2316", "last_modified": "100" },
                    { "name": "Dark (2017)", "series_id": 2, "tmdb": "", "last_modified": "200" },
                    { "name": "Not In The Library", "series_id": 3, "tmdb": 999, "last_modified": "300" },
                ]));
        });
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
        let other = info("3", json!({ "1": [{ "id": "31", "episode_num": 1 }] }));
        add_xtream(
            &server,
            &token,
            &provider,
            json!({ "vod_as_streams": true }),
        )
        .await;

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
        let the_office = series("The Office", 2316, 2005);
        let dark_series = series("Dark", 70523, 2017);
        db::Media::insert(&ctx.db, &[the_office.clone(), dark_series.clone()])
            .await
            .unwrap();

        refresh(&ctx).await;
        office.assert_hits(1);
        dark.assert_hits(1);
        other.assert_hits(0);

        let addon = xtream_streams(&ctx).await;
        let episode = |series: &db::Media, season: i64, number: i64| db::Media {
            kind: db::MediaKind::Episode,
            parent_idx: Some(season),
            idx: Some(number),
            grandparent_id: Some(series.id),
            ..Default::default()
        };
        assert!(addon.supports(&episode(&the_office, 1, 1)));
        let base = provider.base_url();
        assert_eq!(
            urls(
                addon
                    .get_streams(&episode(&the_office, 1, 1), &ctx, None)
                    .await
                    .unwrap()
            ),
            [(
                "Pilot".to_string(),
                format!("{base}/series/user/pass/11.mkv")
            )]
        );
        // The provider series has no TMDB id: title and year.
        assert_eq!(
            urls(
                addon
                    .get_streams(&episode(&dark_series, 1, 2), &ctx, None)
                    .await
                    .unwrap()
            ),
            [(
                "S01E02".to_string(),
                format!("{base}/series/user/pass/21.mp4")
            )]
        );
        assert_eq!(routed(&ctx, &episode(&the_office, 1, 1)).await, ["Pilot"]);
        assert!(
            addon
                .get_streams(&episode(&the_office, 2, 1), &ctx, None)
                .await
                .unwrap()
                .is_empty()
        );

        // Unchanged `last_modified`: the next refresh asks for no episodes,
        // and the lookups above made no provider call either.
        refresh(&ctx).await;
        office.assert_hits(1);
        dark.assert_hits(1);
    }

    /// A series the library gains after a refresh has its episodes read the
    /// first time one is asked for, once; a failed read is not retried on
    /// the next request, and a series the provider does not list costs no
    /// provider call.
    #[tokio::test]
    async fn a_series_added_after_the_refresh_reads_its_episodes_on_demand() {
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
        provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_series");
            then.status(200)
                .json_body(json!([
                    { "name": "The Office (US)", "series_id": 1, "tmdb": "2316", "last_modified": "100" },
                    { "name": "Dark (2017)", "series_id": 2, "tmdb": "", "last_modified": "200" },
                ]));
        });
        let office = provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_series_info")
                .query_param("series_id", "1");
            then.status(200)
                .json_body(json!({ "episodes": { "1": [
                    { "id": "11", "season": 1, "episode_num": 1, "title": "Pilot", "container_extension": "mkv" },
                ] } }));
        });
        let dark = provider.mock(|when, then| {
            when.path("/player_api.php")
                .query_param("action", "get_series_info")
                .query_param("series_id", "2");
            then.status(500);
        });
        add_xtream(
            &server,
            &token,
            &provider,
            json!({ "vod_as_streams": true }),
        )
        .await;

        // The library has no series yet: the refresh reads no episodes.
        refresh(&ctx).await;
        office.assert_hits(0);
        dark.assert_hits(0);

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
        let the_office = series("The Office", 2316, 2005);
        let dark_series = series("Dark", 70523, 2017);
        let unlisted = series("Severance", 95396, 2022);
        db::Media::insert(
            &ctx.db,
            &[the_office.clone(), dark_series.clone(), unlisted.clone()],
        )
        .await
        .unwrap();
        let addon = xtream_streams(&ctx).await;
        let episode = |series: &db::Media, season: i64, number: i64| db::Media {
            kind: db::MediaKind::Episode,
            parent_idx: Some(season),
            idx: Some(number),
            grandparent_id: Some(series.id),
            ..Default::default()
        };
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
        let pilot = [(
            "Pilot".to_string(),
            format!("{base}/series/user/pass/11.mkv"),
        )];
        assert_eq!(streams(episode(&the_office, 1, 1)).await, pilot);
        office.assert_hits(1);
        // Read once: later requests, for any episode, ask the provider nothing.
        assert_eq!(streams(episode(&the_office, 1, 1)).await, pilot);
        assert!(
            streams(episode(&the_office, 2, 1))
                .await
                .is_empty()
        );
        office.assert_hits(1);

        // A failed read answers nothing and is not repeated right away.
        assert!(
            streams(episode(&dark_series, 1, 1))
                .await
                .is_empty()
        );
        assert!(
            streams(episode(&dark_series, 1, 1))
                .await
                .is_empty()
        );
        dark.assert_hits(1);

        // Not on the provider's list: no provider call at all.
        assert!(
            streams(episode(&unlisted, 1, 1))
                .await
                .is_empty()
        );

        // The next refresh keeps what was read and lists the rest again.
        refresh(&ctx).await;
        assert_eq!(streams(episode(&the_office, 1, 1)).await, pilot);
    }
}
