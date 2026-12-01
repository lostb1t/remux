use anyhow::Result;
use async_trait::async_trait;
use std::{collections::HashSet, sync::Arc};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::{
    ProgressReporter, Task, TaskCategory, TaskService,
    catalog_import_shared::{
        import_catalog_items, prune_orphaned_playlists,
        remove_stale_catalog_memberships,
    },
};
use crate::{AppContext, common::ItemProgress, db, services::image::ImageService};
use remux_sdks::stremio::ResourceType;

// Keep in sync with the top-level kinds import_catalog_items() actually
// persists (catalog_import_shared.rs's retain filter), minus TvChannel
// (owned by RefreshIptv).
const LIBRARY_KINDS: &[db::MediaKind] = &[
    db::MediaKind::Movie,
    db::MediaKind::Series,
    db::MediaKind::Artist,
    db::MediaKind::Album,
    db::MediaKind::Track,
    db::MediaKind::Playlist,
];

/// Which addons' catalogs a catalog-import pass covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatalogScope {
    /// Every catalog addon (`RefreshLibrary`, `RefreshCatalogs`).
    All,
    /// Only addons that also keep a file index (`RefreshIndexes`). Indexing
    /// only fills `opendal_files`; the items themselves reach the library
    /// through that addon's catalog import.
    IndexedAddons,
}

impl CatalogScope {
    fn includes(self, has_index: bool) -> bool {
        match self {
            Self::All => true,
            Self::IndexedAddons => has_index,
        }
    }
}

/// The catalogs a pass will import, resolved up front so the progress total
/// can be sized before any work starts.
struct CatalogPlan {
    /// (catalog, expected item count)
    work: Vec<(crate::addons::ResolvedCatalog, usize)>,
    /// Every catalog collection the in-scope addons own, enabled or not. Stale
    /// cleanup only touches collections inside this set.
    domain_collection_ids: HashSet<Uuid>,
    total_items: usize,
}

async fn plan_catalogs(ctx: &AppContext, scope: CatalogScope) -> CatalogPlan {
    let global_max = db::Settings::get_config_or_default(&ctx.db)
        .await
        .catalog_max_items
        .unwrap_or(250) as usize;

    let addons = ctx
        .addons
        .catalogs_for_kinds(ctx, LIBRARY_KINDS)
        .await;
    let mut domain_collection_ids: HashSet<Uuid> = HashSet::new();

    // Flatten to (catalog, expected item count) up front so each catalog's
    // share of the progress range is weighted by how much work it's actually
    // expected to do, rather than split evenly per addon/catalog. An equal
    // split let a catalog that skips or fails instantly (disabled addon,
    // broken stream) consume just as much of the bar as one that imports
    // thousands of items — several of those landing back to back could jump
    // the bar forward well before any real work happened.
    let mut work: Vec<(crate::addons::ResolvedCatalog, usize)> = Vec::new();
    for (runtime, available) in &addons {
        if !scope.includes(
            runtime
                .index
                .is_some(),
        ) {
            continue;
        }
        let addon_id = runtime
            .row
            .id;
        for cat_info in available {
            domain_collection_ids.insert(cat_info.collection_id);
        }
        // Catalogs are only offered for global addons (the dashboard hides
        // the switches on user addons). An addon moved to the user tab
        // keeps its catalog settings, so check here too; it stays in the
        // domain set above, so its old catalog collections get cleaned up.
        if !runtime
            .row
            .is_default
            || !runtime
                .row
                .resources
                .contains(&ResourceType::Catalog)
        {
            continue;
        }
        let enabled: Vec<_> = available
            .iter()
            .filter(|cat_info| cat_info.enabled)
            .collect();
        debug!(
            addon = %addon_id,
            total = available.len(),
            enabled = enabled.len(),
            "importing enabled catalogs"
        );
        for cat_info in enabled {
            let max = cat_info
                .max_items
                .map(|n| n as usize)
                .unwrap_or(global_max);
            work.push((cat_info.clone(), max));
        }
    }
    let total_items = work
        .iter()
        .map(|(_, max)| *max)
        .sum();
    CatalogPlan {
        work,
        domain_collection_ids,
        total_items,
    }
}

/// Imports every catalog in `plan`, then removes orphaned playlists and stale
/// memberships within the plan's domain. Returns the real number of items
/// imported, for the caller to use as the base offset of the next phase.
async fn import_catalogs(
    ctx: &AppContext,
    plan: &CatalogPlan,
    item_progress: &ItemProgress,
    catalog_base: usize,
) -> Result<usize> {
    let mut valid_collection_ids: HashSet<Uuid> = HashSet::new();

    // `max` is each catalog's configured cap, not its real size — a
    // catalog that returns far fewer items (or nothing, on a skip/error)
    // would otherwise consume its whole estimated slice regardless of
    // actual work done. `item_progress.adjust_total` corrects that once
    // the real count is known, same as the index-refresh phase;
    // `cumulative` advances by the real count too, so later catalogs'
    // base offsets aren't thrown off by earlier ones' estimates.
    let mut cumulative: usize = 0;
    for (cat_info, max) in &plan.work {
        let catalog_item_progress =
            item_progress.child(catalog_base + cumulative, *max);

        let full_id = &cat_info.catalog_id;
        valid_collection_ids.insert(cat_info.collection_id);

        let source = match ctx
            .addons
            .make_catalog_stream(full_id)
        {
            Some(s) => s,
            None => {
                warn!(catalog = %full_id, "no addon found for catalog, skipping");
                catalog_item_progress.set(100.0);
                item_progress.adjust_total(-(*max as i64));
                continue;
            }
        };

        debug!(catalog = %full_id, max, "importing catalog items");

        let stream = match source
            .stream(ctx)
            .await
        {
            Ok(s) => s,
            Err(e) => {
                error!(catalog = %full_id, error = %e, "failed to open catalog stream");
                catalog_item_progress.set(100.0);
                item_progress.adjust_total(-(*max as i64));
                continue;
            }
        };

        let (counts, new_counts) = import_catalog_items(
            ctx,
            cat_info,
            full_id,
            *max,
            stream,
            &catalog_item_progress,
        )
        .await?;

        catalog_item_progress.set(100.0);

        let real: usize = counts
            .values()
            .sum();
        item_progress.adjust_total(real as i64 - *max as i64);
        cumulative += real;

        info!(catalog = %full_id, total = ?counts, new = ?new_counts, "catalog import complete");
    }

    // Must run before remove_stale_catalog_memberships below.
    prune_orphaned_playlists(
        &ctx.db,
        &valid_collection_ids,
        &plan.domain_collection_ids,
    )
    .await;
    remove_stale_catalog_memberships(
        &ctx.db,
        &valid_collection_ids,
        &plan.domain_collection_ids,
    )
    .await;

    Ok(cumulative)
}

/// Settings key holding when the last completed metadata pass started
/// (RFC 3339). The next run asks TMDB what changed since then.
const TMDB_CHANGES_SINCE_KEY: &str = "tmdb_changes_since";

/// TMDB serves at most this many pages of any list.
const TMDB_MAX_PAGES: u32 = 500;

/// What TMDB reports as changed between `since` and `now`, or `None` when
/// the guess-based pass should run instead: the range is longer than TMDB's
/// changes window, there is no TMDB client, or reading the lists would take
/// more than `budget` requests (the number of titles that pass would
/// refresh, so the lists never cost more than they save).
async fn fetch_tmdb_changes(
    ctx: &AppContext,
    since: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
    budget: usize,
) -> Result<Option<db::TmdbChanges>> {
    use remux_sdks::tmdb::{CHANGES_MAX_DAYS, ChangesEndpoint, ChangesKind};

    let start = since
        .date_naive()
        .min(now.date_naive());
    let end = now.date_naive();
    if (end - start).num_days() >= CHANGES_MAX_DAYS {
        info!(%start, "last refresh is outside TMDB's changes window, refreshing by age");
        return Ok(None);
    }
    let Some(client) = crate::common::tmdb_client(
        &ctx.db,
        &ctx.config
            .tmdb_base_url,
    )
    .await
    else {
        return Ok(None);
    };
    let budget = budget.min(TMDB_MAX_PAGES as usize);
    if budget == 0 {
        return Ok(None);
    }
    let mut changes = db::TmdbChanges::default();
    let mut requests = 0usize;
    for kind in [ChangesKind::Movie, ChangesKind::Tv] {
        let mut page = 1u32;
        loop {
            let resp = client
                .execute(ChangesEndpoint {
                    kind,
                    start_date: Some(start),
                    end_date: Some(end),
                    page: Some(page),
                })
                .await?;
            requests += 1;
            if page == 1 && requests - 1 + resp.total_pages as usize > budget {
                info!(
                    pages = resp.total_pages,
                    budget,
                    "TMDB change list is longer than the refresh it would save, refreshing by age"
                );
                return Ok(None);
            }
            let ids = match kind {
                ChangesKind::Movie => &mut changes.movies,
                ChangesKind::Tv => &mut changes.series,
            };
            ids.extend(
                resp.results
                    .iter()
                    .map(|c| c.id),
            );
            if page >= resp.total_pages {
                break;
            }
            page += 1;
        }
    }
    info!(
        %start,
        %end,
        movies = changes.movies.len(),
        series = changes.series.len(),
        requests,
        "read TMDB changes"
    );
    Ok(Some(changes))
}

/// The TMDB changes since the last completed metadata pass, or `None` to
/// fall back to refreshing by age (see `fetch_tmdb_changes`).
async fn load_tmdb_changes(
    ctx: &AppContext,
    now: chrono::DateTime<chrono::Utc>,
    budget: usize,
) -> Option<db::TmdbChanges> {
    let since = db::Settings::get(&ctx.db, TMDB_CHANGES_SINCE_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|v| chrono::DateTime::parse_from_rfc3339(&v).ok())?
        .with_timezone(&chrono::Utc);
    match fetch_tmdb_changes(ctx, since, now, budget).await {
        Ok(changes) => changes,
        Err(e) => {
            warn!(error = %e, "could not read TMDB changes, refreshing by age");
            None
        }
    }
}

/// Records `started` as the point the next run reads TMDB changes from,
/// unless a title TMDB reported as changed failed to refresh: keeping the
/// old point retries it next time.
async fn save_tmdb_changes_since(
    ctx: &AppContext,
    started: chrono::DateTime<chrono::Utc>,
    changed: Option<&db::TmdbChanges>,
) -> Result<()> {
    if let Some(changed) = changed {
        let failed = db::Media::count_changed_not_refreshed_since(
            &ctx.db,
            changed,
            started.naive_utc(),
        )
        .await?;
        if failed > 0 {
            warn!(
                failed,
                "some changed titles failed to refresh, will retry them next run"
            );
            return Ok(());
        }
    }
    db::Settings::set(&ctx.db, TMDB_CHANGES_SINCE_KEY, &started.to_rfc3339()).await
}

/// Runs the metadata refresh pass over `db::Media::get_refreshable`.
/// `refreshable_estimate` is the count taken before the earlier phases ran; it
/// is corrected against the real count here. Titles in `changed` are
/// refreshed in full, since TMDB says their data is different now.
async fn refresh_metadata(
    ctx: &AppContext,
    item_progress: &ItemProgress,
    meta_base: usize,
    refreshable_estimate: usize,
    changed: Option<&db::TmdbChanges>,
) -> Result<()> {
    const CHUNK_SIZE: u32 = 100;
    let mut total: Option<u32> = None;
    let mut processed = 0u32;
    let mut last_id: Option<Uuid> = None;
    // Created once the real refreshable count is known (see below) —
    // replaces the upfront `refreshable_estimate` guess so this phase's
    // slice of `item_progress` reflects reality instead of a stale count
    // taken before catalog import may have added new items to refresh.
    let mut meta_progress: Option<crate::common::ProgressReporter> = None;
    info!("starting metadata refresh pass");
    let meta_start = std::time::Instant::now();
    loop {
        let (batch, count) = db::Media::get_refreshable(
            &ctx.db,
            CHUNK_SIZE,
            last_id,
            total.is_none(),
            changed,
        )
        .await?;

        if let Some(c) = count {
            total = Some(c.max(1));
            info!(total = c, "refreshable items found");
            item_progress.adjust_total(c as i64 - refreshable_estimate as i64);
            meta_progress = Some(item_progress.child(meta_base, c.max(1) as usize));
        }
        if batch.is_empty() {
            break;
        }
        let fetched = batch.len() as u32;
        last_id = batch
            .last()
            .map(|m| m.id);
        let batch_start = std::time::Instant::now();
        let (forced, rest): (Vec<_>, Vec<_>) = batch
            .into_iter()
            .partition(|m| changed.is_some_and(|c| c.contains(m)));
        for (items, force) in [(forced, true), (rest, false)] {
            if !items.is_empty() {
                ctx.addons
                    .process_meta_batch(items, ctx, force, None)
                    .await?;
            }
        }
        processed += fetched;
        debug!(
            target: "remux_server::metadata_refresh",
            fetched,
            processed,
            total = ?total,
            elapsed = ?batch_start.elapsed(),
            "metadata batch processed"
        );
        if let (Some(t), Some(mp)) = (total, &meta_progress) {
            mp.report(processed as usize, t as usize);
        }
        if fetched < CHUNK_SIZE {
            break;
        }
    }
    // Guarantees this phase's slice always reaches its end, even when
    // there was nothing to refresh at all (the loop then never runs a
    // batch, so `meta_progress` would otherwise sit at 0% of its slice).
    if let Some(mp) = &meta_progress {
        mp.set(100.0);
    }
    info!(elapsed = ?meta_start.elapsed(), processed, "metadata refresh pass complete");
    Ok(())
}

pub struct RefreshLibraryTask;

/// Reloads the addons so their manifests are fetched again. An addon's
/// resources, types and id prefixes are read from its manifest only when the
/// addons load (startup or an addon edit), so without this a manifest the
/// addon later changes goes unseen until a restart.
async fn reload_addon_manifests(ctx: &AppContext) -> Result<()> {
    ctx.addons
        .reload(&ctx.db, &ctx.config)
        .await
}

#[async_trait]
impl Task for RefreshLibraryTask {
    fn key(&self) -> &str {
        "RefreshLibrary"
    }
    fn name(&self) -> &str {
        "Refresh Library"
    }
    fn description(&self) -> &str {
        "Imports catalogs, scans addon sources, and updates the media library index."
    }
    fn short_description(&self) -> &str {
        "Full update: file indexes, catalogs and outdated metadata"
    }
    fn category(&self) -> TaskCategory {
        TaskCategory::Library
    }

    async fn run(
        &self,
        ctx: AppContext,
        _tasks: Arc<TaskService>,
        progress: ProgressReporter,
    ) -> Result<()> {
        reload_addon_manifests(&ctx).await?;
        let plan = plan_catalogs(&ctx, CatalogScope::All).await;

        // Size the overall progress total from all three phases' best-available
        // estimates up front, as a single running item count instead of the
        // old fixed 0-20/20-70/70-100 percentage split — a phase that's fast
        // or has nothing to do (an addon with no new files, a catalog with no
        // new items) no longer eats a disproportionate, structurally-fixed
        // share of the bar regardless of its actual size. The index and
        // metadata-refresh estimates get corrected against their real counts
        // as soon as each phase learns them (see `refresh_indexes` and
        // `refresh_metadata`); the catalog estimate is each catalog's own
        // configured max_items, already a real number rather than a guess.
        let index_estimate = ctx
            .addons
            .estimate_index_items(&ctx)
            .await;
        let started = chrono::Utc::now();
        let (_, by_age) =
            db::Media::get_refreshable(&ctx.db, 0, None, true, None).await?;
        let changed =
            load_tmdb_changes(&ctx, started, by_age.unwrap_or(0) as usize).await;
        let refreshable_count = if changed.is_some() {
            db::Media::get_refreshable(&ctx.db, 0, None, true, changed.as_ref())
                .await?
                .1
        } else {
            by_age
        };
        let refreshable_estimate = refreshable_count.unwrap_or(0) as usize;
        let grand_total =
            (index_estimate + plan.total_items + refreshable_estimate).max(1);
        let item_progress = ItemProgress::new(progress, grand_total);

        let index_actual = ctx
            .addons
            .refresh_indexes(&ctx, &item_progress, 0)
            .await?;
        let imported =
            import_catalogs(&ctx, &plan, &item_progress, index_actual).await?;

        // `imported`, not `plan.total_items`, holds the real post-correction
        // count now that each catalog's estimate has been reconciled.
        refresh_metadata(
            &ctx,
            &item_progress,
            index_actual + imported,
            refreshable_estimate,
            changed.as_ref(),
        )
        .await?;
        save_tmdb_changes_since(&ctx, started, changed.as_ref()).await?;

        // Bust the generated poster cache for all collections so the grid
        // reflects any newly imported items on the next request.
        invalidate_collection_images(&ctx).await;

        Ok(())
    }
}

/// Phase 2 of `RefreshLibrary` on its own: imports every enabled catalog and
/// does the same collection bookkeeping and cleanup.
///
/// No metadata pass is needed afterwards: `import_catalog_items` runs
/// `process_meta_batch(.., force_refresh = true)` on new items itself
/// (catalog_import_shared.rs), so they arrive with metadata and a
/// `refreshed_at`. The general pass in `RefreshLibrary` only retries
/// refreshable leftovers, which this task deliberately leaves alone.
pub struct RefreshCatalogsTask;

#[async_trait]
impl Task for RefreshCatalogsTask {
    fn key(&self) -> &str {
        "RefreshCatalogs"
    }
    fn name(&self) -> &str {
        "Refresh Catalogs"
    }
    fn description(&self) -> &str {
        "Imports all enabled addon catalogs without scanning file indexes or running the general metadata refresh."
    }
    fn short_description(&self) -> &str {
        "Imports new titles from addon catalogs"
    }
    fn category(&self) -> TaskCategory {
        TaskCategory::Library
    }

    async fn run(
        &self,
        ctx: AppContext,
        _tasks: Arc<TaskService>,
        progress: ProgressReporter,
    ) -> Result<()> {
        reload_addon_manifests(&ctx).await?;
        let plan = plan_catalogs(&ctx, CatalogScope::All).await;
        let item_progress = ItemProgress::new(
            progress,
            plan.total_items
                .max(1),
        );
        import_catalogs(&ctx, &plan, &item_progress, 0).await?;
        invalidate_collection_images(&ctx).await;
        Ok(())
    }
}

/// Phase 1 of `RefreshLibrary` on its own: rescans file indexes, then imports
/// the catalogs of those same addons so new files become library items.
///
/// An index scan only writes `opendal_files`; the movies/series/tracks come
/// from that addon's catalog stream, and `import_catalog_items` fetches their
/// metadata inline, so no separate metadata pass is needed.
pub struct RefreshIndexesTask;

#[async_trait]
impl Task for RefreshIndexesTask {
    fn key(&self) -> &str {
        "RefreshIndexes"
    }
    fn name(&self) -> &str {
        "Refresh File Indexes"
    }
    fn description(&self) -> &str {
        "Rescans the file indexes of WebDAV and local folder addons: imports new files and removes entries of files that are gone, without touching other catalogs or running the general metadata refresh."
    }
    fn short_description(&self) -> &str {
        "Updates the file index of WebDAV and local folder addons"
    }
    fn category(&self) -> TaskCategory {
        TaskCategory::Library
    }

    async fn run(
        &self,
        ctx: AppContext,
        _tasks: Arc<TaskService>,
        progress: ProgressReporter,
    ) -> Result<()> {
        let plan = plan_catalogs(&ctx, CatalogScope::IndexedAddons).await;
        let index_estimate = ctx
            .addons
            .estimate_index_items(&ctx)
            .await;
        let item_progress =
            ItemProgress::new(progress, (index_estimate + plan.total_items).max(1));
        let index_actual = ctx
            .addons
            .refresh_indexes(&ctx, &item_progress, 0)
            .await?;
        import_catalogs(&ctx, &plan, &item_progress, index_actual).await?;
        invalidate_collection_images(&ctx).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server whose TMDB calls go to `mock`.
    async fn ctx_with_tmdb(
        mock: &httpmock::MockServer,
    ) -> crate::integration_test::TestGuard {
        crate::integration_test::new_test_server_with_config(crate::Config {
            database_url: Some("sqlite::memory:".into()),
            torrent_http_port: None,
            disable_dht: true,
            tmdb_base_url: mock.base_url(),
            ..Default::default()
        })
        .await
        .unwrap()
        .1
    }

    fn changes_page<'a>(
        mock: &'a httpmock::MockServer,
        path: &str,
        page: u32,
        total_pages: u32,
        ids: &[i64],
    ) -> httpmock::Mock<'a> {
        let results: Vec<_> = ids
            .iter()
            .map(|id| serde_json::json!({"id": id, "adult": false}))
            .collect();
        let path = path.to_string();
        let total_results = ids.len();
        mock.mock(move |when, then| {
            when.path(path)
                .query_param("page", page.to_string());
            then.status(200)
                .json_body(serde_json::json!({
                    "results": results,
                    "page": page,
                    "total_pages": total_pages,
                    "total_results": total_results,
                }));
        })
    }

    #[tokio::test]
    async fn tmdb_changes_read_every_page_of_both_lists() {
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let movies_1 = changes_page(&tmdb, "/movie/changes", 1, 2, &[1, 2]);
        let movies_2 = changes_page(&tmdb, "/movie/changes", 2, 2, &[3]);
        let tv = changes_page(&tmdb, "/tv/changes", 1, 1, &[10]);
        let now = chrono::Utc::now();

        let changes =
            fetch_tmdb_changes(ctx, now - chrono::Duration::days(1), now, 100)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(changes.movies, [1, 2, 3].into());
        assert_eq!(changes.series, [10].into());
        movies_1.assert();
        movies_2.assert();
        tv.assert();
    }

    #[tokio::test]
    async fn tmdb_changes_fall_back_when_reading_them_costs_more() {
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let movies = changes_page(&tmdb, "/movie/changes", 1, 5, &[1]);
        let tv = changes_page(&tmdb, "/tv/changes", 1, 1, &[10]);
        let now = chrono::Utc::now();

        // Five pages of movie changes cost more than refreshing three titles.
        let changes = fetch_tmdb_changes(ctx, now - chrono::Duration::days(1), now, 3)
            .await
            .unwrap();
        assert_eq!(changes, None);
        assert_eq!(movies.hits(), 1);
        assert_eq!(tv.hits(), 0);
    }

    #[tokio::test]
    async fn tmdb_changes_fall_back_outside_the_changes_window() {
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let movies = changes_page(&tmdb, "/movie/changes", 1, 1, &[1]);
        let now = chrono::Utc::now();

        let changes =
            fetch_tmdb_changes(ctx, now - chrono::Duration::days(14), now, 100)
                .await
                .unwrap();
        assert_eq!(changes, None);
        assert_eq!(movies.hits(), 0);
    }

    #[tokio::test]
    async fn tmdb_changes_marker_waits_for_failed_refreshes() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let now = chrono::Utc::now();
        assert!(
            load_tmdb_changes(ctx, now, 100)
                .await
                .is_none()
        );

        let ext = db::ExternalIds {
            imdb: Some(db::NonEmptyString::try_new("tt9994001".to_string()).unwrap()),
            tmdb: Some(42),
            ..Default::default()
        };
        db::Media {
            id: Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Movie,
                external_ids: ext.clone(),
                season: None,
                episode: None,
            }),
            title: "changed".into(),
            kind: db::MediaKind::Movie,
            external_ids: ext,
            refreshed_at: Some((now - chrono::Duration::days(1)).naive_utc()),
            ..Default::default()
        }
        .save(&ctx.db)
        .await
        .unwrap();
        let changed = db::TmdbChanges {
            movies: [42].into(),
            series: Default::default(),
        };
        let marker = || async {
            db::Settings::get(&ctx.db, TMDB_CHANGES_SINCE_KEY)
                .await
                .unwrap()
        };

        // The changed movie was not refreshed on this run: keep no marker.
        save_tmdb_changes_since(ctx, now, Some(&changed))
            .await
            .unwrap();
        assert_eq!(marker().await, None);

        // Refreshing by age, or with every changed title refreshed, saves it.
        save_tmdb_changes_since(ctx, now, None)
            .await
            .unwrap();
        assert_eq!(marker().await, Some(now.to_rfc3339()));
    }

    #[test]
    fn scope_all_includes_every_addon() {
        assert!(CatalogScope::All.includes(true));
        assert!(CatalogScope::All.includes(false));
    }

    #[test]
    fn scope_indexed_only_includes_addons_with_an_index() {
        assert!(CatalogScope::IndexedAddons.includes(true));
        assert!(!CatalogScope::IndexedAddons.includes(false));
    }

    fn stremio_manifest(id_prefixes: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "id": "manifest-refresh-test",
            "name": "Manifest Refresh",
            "version": "1.0.0",
            "resources": [
                {"name": "meta", "types": ["movie"], "idPrefixes": id_prefixes}
            ],
            "types": ["movie"],
            "catalogs": []
        })
    }

    /// A Stremio addon that changes its manifest is seen with the new one
    /// after Refresh Catalogs, not only after a restart or an addon edit.
    #[tokio::test]
    async fn refresh_catalogs_picks_up_a_changed_addon_manifest() {
        use crate::addons::addon::Addon;
        use remux_sdks::remux::AddonPresetRef;

        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = guard
            .0
            .clone();
        // Only the stub addon runs, so the task makes no other network calls.
        sqlx::query("UPDATE addons SET enabled = 0")
            .execute(&ctx.db)
            .await
            .unwrap();
        let stub = httpmock::MockServer::start();
        let mut old = stub.mock(|when, then| {
            when.path("/manifest-refresh/manifest.json");
            then.status(200)
                .json_body(stremio_manifest(&["old"]));
        });
        let now = chrono::Utc::now().naive_utc();
        let addon_id = Uuid::new_v4();
        Addon {
            id: addon_id,
            name: "manifest-refresh-addon".to_string(),
            preset: AddonPresetRef {
                kind: "stremio".to_string(),
                config:
                    serde_json::json!({ "manifest_url": stub.url("/manifest-refresh/manifest.json") })
                        .into(),
            },
            resources: vec![ResourceType::Meta],
            types: None,
            enabled: true,
            priority: 0,
            system: false,
            is_default: false,
            http_redirect_stream: false,
            subtitle_extraction: false,
            probe_on_scan: false,
            service_filter: vec![],
            created_at: now,
            updated_at: now,
        }
        .insert(&ctx.db)
        .await
        .unwrap();
        ctx.addons
            .reload(&ctx.db, &ctx.config)
            .await
            .unwrap();

        let meta_prefixes = || {
            ctx.addons
                .get(addon_id)
                .unwrap()
                .caps
                .metadata
                .supported_resources
                .into_iter()
                .find(|r| r.name == ResourceType::Meta)
                .and_then(|r| r.id_prefixes)
        };
        assert_eq!(meta_prefixes(), Some(vec!["old".to_string()]));

        old.delete();
        // Stands in for the hour the manifest response stays in the HTTP cache.
        crate::sdks::clear_http_cache();
        stub.mock(|when, then| {
            when.path("/manifest-refresh/manifest.json");
            then.status(200)
                .json_body(stremio_manifest(&["new"]));
        });
        let tasks = Arc::new(
            TaskService::new(ctx.clone())
                .await
                .unwrap(),
        );
        RefreshCatalogsTask
            .run(
                ctx.clone(),
                tasks,
                ProgressReporter::new(Default::default()),
            )
            .await
            .unwrap();
        assert_eq!(meta_prefixes(), Some(vec!["new".to_string()]));
    }
}

/// Page size for `invalidate_collection_images`'s scan. Without an explicit
/// `limit`, `get_by_filter` appends no LIMIT clause at all — every page (this
/// one included) would return the entire collections table in one query.
const INVALIDATE_PAGE_SIZE: u32 = 500;

async fn invalidate_collection_images(ctx: &AppContext) {
    let filter = db::MediaFilter {
        kind: Some(vec![db::MediaKind::Collection]),
        limit: Some(INVALIDATE_PAGE_SIZE),
        total_count: true,
        ..Default::default()
    };
    let Ok(result) = db::Media::get_by_filter(&ctx.db, &filter).await else {
        return;
    };
    for col in &result.records {
        // Only invalidate generated images for collections that use the image
        // configurator. Collections with no image_config may have a manually
        // uploaded image that must not be deleted.
        if col
            .collection_image_config
            .is_none()
        {
            continue;
        }
        let _ = ImageService::invalidate_collection_image(
            &ctx.config
                .data_dir,
            col.id,
            &ctx.db,
        )
        .await;
    }
    if result.total_count
        > result
            .records
            .len()
    {
        // There are more collections; page through them.
        let mut offset = result
            .records
            .len() as u32;
        loop {
            let filter = db::MediaFilter {
                kind: Some(vec![db::MediaKind::Collection]),
                limit: Some(INVALIDATE_PAGE_SIZE),
                offset: Some(offset),
                ..Default::default()
            };
            let Ok(page) = db::Media::get_by_filter(&ctx.db, &filter).await else {
                break;
            };
            for col in &page.records {
                if col
                    .collection_image_config
                    .is_none()
                {
                    continue;
                }
                let _ = ImageService::invalidate_collection_image(
                    &ctx.config
                        .data_dir,
                    col.id,
                    &ctx.db,
                )
                .await;
            }
            offset += page
                .records
                .len() as u32;
            if page
                .records
                .is_empty()
                || offset as usize >= result.total_count
            {
                break;
            }
        }
    }
}
