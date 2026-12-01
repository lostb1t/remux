use anyhow::Result;
use async_trait::async_trait;
use std::{collections::HashSet, sync::Arc};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::{
    LibraryChange, ProgressReporter, Task, TaskCategory, TaskService,
    catalog_import_shared::{
        CatalogImport, import_catalog_items, prune_orphaned_playlists,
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
/// imported, for the caller to use as the base offset of the next phase, and
/// whether anything in the library changed.
async fn import_catalogs(
    ctx: &AppContext,
    plan: &CatalogPlan,
    item_progress: &ItemProgress,
    catalog_base: usize,
) -> Result<(usize, LibraryChange)> {
    let mut valid_collection_ids: HashSet<Uuid> = HashSet::new();
    let mut change = LibraryChange::Unchanged;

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

        let CatalogImport {
            counts,
            new_counts,
            change: catalog_change,
        } = import_catalog_items(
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
        change |= catalog_change;

        info!(catalog = %full_id, total = ?counts, new = ?new_counts, "catalog import complete");
    }

    // Must run before remove_stale_catalog_memberships below.
    change |= prune_orphaned_playlists(
        &ctx.db,
        &valid_collection_ids,
        &plan.domain_collection_ids,
    )
    .await;
    change |= remove_stale_catalog_memberships(
        &ctx.db,
        &valid_collection_ids,
        &plan.domain_collection_ids,
    )
    .await;

    Ok((cumulative, change))
}

/// Runs the metadata refresh pass over `db::Media::get_refreshable`.
/// `refreshable_estimate` is the count taken before the earlier phases ran; it
/// is corrected against the real count here. Any refreshed item counts as a
/// library change.
async fn refresh_metadata(
    ctx: &AppContext,
    item_progress: &ItemProgress,
    meta_base: usize,
    refreshable_estimate: usize,
) -> Result<LibraryChange> {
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
        let (batch, count) =
            db::Media::get_refreshable(&ctx.db, CHUNK_SIZE, last_id, total.is_none())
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
        ctx.addons
            .process_meta_batch(batch, ctx, false, None)
            .await?;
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
    Ok((processed > 0).into())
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
    ) -> Result<LibraryChange> {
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
        let (_, refreshable_count) =
            db::Media::get_refreshable(&ctx.db, 0, None, true).await?;
        let refreshable_estimate = refreshable_count.unwrap_or(0) as usize;
        let grand_total =
            (index_estimate + plan.total_items + refreshable_estimate).max(1);
        let item_progress = ItemProgress::new(progress, grand_total);

        let (index_actual, index_change) = ctx
            .addons
            .refresh_indexes(&ctx, &item_progress, 0)
            .await?;
        let (imported, catalog_change) =
            import_catalogs(&ctx, &plan, &item_progress, index_actual).await?;

        // `imported`, not `plan.total_items`, holds the real post-correction
        // count now that each catalog's estimate has been reconciled.
        let meta_change = refresh_metadata(
            &ctx,
            &item_progress,
            index_actual + imported,
            refreshable_estimate,
        )
        .await?;

        // Bust the generated poster cache for all collections so the grid
        // reflects any newly imported items on the next request.
        invalidate_collection_images(&ctx).await;

        Ok(index_change | catalog_change | meta_change)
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
    ) -> Result<LibraryChange> {
        reload_addon_manifests(&ctx).await?;
        let plan = plan_catalogs(&ctx, CatalogScope::All).await;
        let item_progress = ItemProgress::new(
            progress,
            plan.total_items
                .max(1),
        );
        let (_, change) = import_catalogs(&ctx, &plan, &item_progress, 0).await?;
        invalidate_collection_images(&ctx).await;
        Ok(change)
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
    ) -> Result<LibraryChange> {
        let plan = plan_catalogs(&ctx, CatalogScope::IndexedAddons).await;
        let index_estimate = ctx
            .addons
            .estimate_index_items(&ctx)
            .await;
        let item_progress =
            ItemProgress::new(progress, (index_estimate + plan.total_items).max(1));
        let (index_actual, index_change) = ctx
            .addons
            .refresh_indexes(&ctx, &item_progress, 0)
            .await?;
        let (_, catalog_change) =
            import_catalogs(&ctx, &plan, &item_progress, index_actual).await?;
        invalidate_collection_images(&ctx).await;
        Ok(index_change | catalog_change)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
