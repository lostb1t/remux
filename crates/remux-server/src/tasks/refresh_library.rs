use anyhow::Result;
use async_trait::async_trait;
use std::{collections::HashSet, sync::Arc};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::{
    LibraryChange, ProgressReporter, Task, TaskCategory, TaskService,
    catalog_import_shared::{
        CatalogImport, empty_catalog_collection, import_catalog_items,
        prune_orphaned_playlists, remove_stale_catalog_memberships,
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
    /// Enabled catalogs outside their yearly window. They are not imported
    /// (no provider calls); their members are dropped like a disabled
    /// catalog's, and a collection kept in sync with one is emptied, so the
    /// views built on them are empty and hidden until the window opens.
    out_of_season: Vec<crate::addons::ResolvedCatalog>,
    total_items: usize,
}

async fn plan_catalogs(ctx: &AppContext, scope: CatalogScope) -> CatalogPlan {
    let today = chrono::Local::now().date_naive();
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
    let mut out_of_season = Vec::new();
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
        let (enabled, dormant): (Vec<_>, Vec<_>) = available
            .iter()
            .filter(|cat_info| cat_info.enabled)
            .partition(|cat_info| cat_info.in_season(today));
        out_of_season.extend(
            dormant
                .into_iter()
                .cloned(),
        );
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
        out_of_season,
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
    for catalog in &plan.out_of_season {
        debug!(catalog = %catalog.catalog_id, "catalog is out of season, not importing");
        if catalog.collection {
            match empty_catalog_collection(&ctx.db, catalog).await {
                Ok(emptied) => change |= emptied,
                Err(e) => {
                    change = LibraryChange::Changed;
                    warn!(catalog = %catalog.catalog_id, error = %e, "failed to empty out-of-season catalog collection");
                }
            }
        }
    }

    Ok((cumulative, change))
}

/// Settings key holding the last UTC day whose TMDB changes were processed
/// (`YYYY-MM-DD`). The next run reads the complete days after it.
const TMDB_CHANGES_THROUGH_KEY: &str = "tmdb_changes_through";

/// Settings key holding the changed titles whose refresh failed (JSON
/// `TmdbRetry`), retried on the next runs.
const TMDB_CHANGES_RETRY_KEY: &str = "tmdb_changes_retry";

/// Runs a changed title is tried before it is dropped from the retry list,
/// so one that always fails (say, a TMDB id that now returns 404) stops
/// costing a refresh.
const TMDB_CHANGES_MAX_ATTEMPTS: u32 = 3;

/// TMDB serves at most this many pages of any list.
const TMDB_MAX_PAGES: u32 = 500;

/// TMDB change-list pages read at once.
const TMDB_CHANGES_CONCURRENCY: usize = 4;

/// Changed titles whose refresh failed, by TMDB id, with how many runs
/// tried them.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize,
)]
struct TmdbRetry {
    #[serde(default)]
    movies: std::collections::BTreeMap<i64, u32>,
    #[serde(default)]
    series: std::collections::BTreeMap<i64, u32>,
}

/// The TMDB titles this run refreshes on top of the ones the age rules pick.
#[derive(Debug)]
struct TmdbChangesPlan {
    /// The changed titles, or `None` when there are none to add (no TMDB
    /// client, or the first run).
    changes: Option<db::TmdbChanges>,
    /// The day saved as processed once the pass completes, or `None` to keep
    /// the saved one (the lists could not be read, so the days are read
    /// again next run).
    through: Option<chrono::NaiveDate>,
    /// The retry list this run started from.
    retry: TmdbRetry,
}

/// The listed titles a capped pass left for a later run, by TMDB id. They
/// stay on the retry list without counting as a failed try.
#[derive(Debug, Default)]
struct Deferred {
    movies: std::collections::BTreeSet<i64>,
    series: std::collections::BTreeSet<i64>,
}

/// The ids TMDB lists as changed on the days `start..=end`. Empty when the
/// range is longer than TMDB's changes window or there is no TMDB client;
/// the age rules still cover those days.
async fn fetch_tmdb_changes(
    ctx: &AppContext,
    start: chrono::NaiveDate,
    end: chrono::NaiveDate,
) -> Result<(
    std::collections::BTreeSet<i64>,
    std::collections::BTreeSet<i64>,
)> {
    use futures::{StreamExt, TryStreamExt};
    use remux_sdks::tmdb::{CHANGES_MAX_DAYS, ChangesEndpoint, ChangesKind};

    let (mut movies, mut series) = (Default::default(), Default::default());
    if (end - start).num_days() >= CHANGES_MAX_DAYS {
        info!(%start, "last processed day is outside TMDB's changes window, skipping it");
        return Ok((movies, series));
    }
    let Some(client) = crate::common::tmdb_client(
        &ctx.db,
        &ctx.config
            .tmdb_base_url,
    )
    .await
    else {
        return Ok((movies, series));
    };
    let mut requests = 0usize;
    let fetch = |kind, page| {
        client.execute(ChangesEndpoint {
            kind,
            start_date: Some(start),
            end_date: Some(end),
            page: Some(page),
        })
    };
    for kind in [ChangesKind::Movie, ChangesKind::Tv] {
        let first = fetch(kind, 1).await?;
        requests += 1;
        // The page count is known now, so the other pages are read a few
        // at a time instead of one after another.
        let rest: Vec<_> = futures::stream::iter(
            2..=first
                .total_pages
                .min(TMDB_MAX_PAGES),
        )
        .map(|page| fetch(kind, page))
        .buffer_unordered(TMDB_CHANGES_CONCURRENCY)
        .try_collect()
        .await?;
        requests += rest.len();
        let ids: &mut std::collections::BTreeSet<i64> = match kind {
            ChangesKind::Movie => &mut movies,
            ChangesKind::Tv => &mut series,
        };
        for resp in std::iter::once(&first).chain(&rest) {
            ids.extend(
                resp.results
                    .iter()
                    .map(|c| c.id),
            );
        }
    }
    info!(
        %start,
        %end,
        movies = movies.len(),
        series = series.len(),
        requests,
        "read TMDB changes"
    );
    Ok((movies, series))
}

/// Picks the TMDB titles this run refreshes on top of the age rules. Only
/// complete UTC days are read, each once: the days after the saved one up
/// to yesterday. When that range is empty (a second run on the same day, a
/// restart) no list is read and only the retry list is added. Without a
/// saved day (first run) nothing is added and the next run starts from
/// today.
async fn plan_tmdb_changes(
    ctx: &AppContext,
    now: chrono::DateTime<chrono::Utc>,
) -> TmdbChangesPlan {
    let today = now.date_naive();
    let yesterday = today - chrono::Duration::days(1);
    let saved = |key: &'static str| async move {
        db::Settings::get(&ctx.db, key)
            .await
            .ok()
            .flatten()
    };
    let through = saved(TMDB_CHANGES_THROUGH_KEY)
        .await
        .and_then(|v| chrono::NaiveDate::parse_from_str(&v, "%Y-%m-%d").ok());
    let retry: TmdbRetry = saved(TMDB_CHANGES_RETRY_KEY)
        .await
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let has_tmdb = crate::common::tmdb_client(
        &ctx.db,
        &ctx.config
            .tmdb_base_url,
    )
    .await
    .is_some();
    let Some(saved_through) = through.filter(|_| has_tmdb) else {
        return TmdbChangesPlan {
            changes: None,
            through: Some(yesterday),
            retry: TmdbRetry::default(),
        };
    };
    let start = saved_through + chrono::Duration::days(1);
    let mut through = Some(yesterday.max(saved_through));
    let (mut movies, mut series) = if start > yesterday {
        Default::default()
    } else {
        match fetch_tmdb_changes(ctx, start, yesterday).await {
            Ok(listed) => listed,
            Err(e) => {
                warn!(error = %e, "could not read TMDB changes, reading them again next run");
                through = None;
                Default::default()
            }
        }
    };
    movies.extend(
        retry
            .movies
            .keys(),
    );
    series.extend(
        retry
            .series
            .keys(),
    );
    let mut changes = db::TmdbChanges {
        movies,
        series,
        // Everything refreshed since yesterday ended already has
        // yesterday's changes.
        refreshed_before: today
            .and_hms_opt(0, 0, 0)
            .unwrap_or_default(),
    };
    // The lists cover all of TMDB; keep only the titles in the library, so
    // the refresh queries don't carry thousands of ids they never match.
    match changes
        .retain_in_library(&ctx.db)
        .await
    {
        Ok(()) => info!(
            movies = changes
                .movies
                .len(),
            series = changes
                .series
                .len(),
            "changed titles in the library"
        ),
        Err(e) => warn!(error = %e, "could not match TMDB changes to the library"),
    }
    TmdbChangesPlan {
        changes: Some(changes),
        through,
        retry,
    }
}

/// After the pass: saves the processed day, and keeps the changed titles
/// whose refresh failed for the next runs, up to
/// `TMDB_CHANGES_MAX_ATTEMPTS` runs each.
async fn finish_tmdb_changes(
    ctx: &AppContext,
    plan: &TmdbChangesPlan,
    deferred: &Deferred,
) -> Result<()> {
    let mut next = TmdbRetry::default();
    if let Some(changes) = &plan.changes {
        let (movies, series) =
            db::Media::changed_not_refreshed(&ctx.db, changes).await?;
        for (failed, tried, left, out) in [
            (
                movies,
                &plan
                    .retry
                    .movies,
                &deferred.movies,
                &mut next.movies,
            ),
            (
                series,
                &plan
                    .retry
                    .series,
                &deferred.series,
                &mut next.series,
            ),
        ] {
            for id in failed {
                // A title the pass did not reach was not tried.
                let attempts = tried
                    .get(&id)
                    .copied()
                    .unwrap_or(0)
                    + u32::from(!left.contains(&id));
                if attempts < TMDB_CHANGES_MAX_ATTEMPTS {
                    out.insert(id, attempts);
                } else {
                    warn!(
                        tmdb_id = id,
                        attempts, "changed title keeps failing to refresh, giving up"
                    );
                }
            }
        }
        let retrying = next
            .movies
            .len()
            + next
                .series
                .len();
        if retrying > 0 {
            warn!(
                retrying,
                "some changed titles failed to refresh, will retry them next run"
            );
        }
    }
    db::Settings::set(
        &ctx.db,
        TMDB_CHANGES_RETRY_KEY,
        &serde_json::to_string(&next)?,
    )
    .await?;
    if let Some(through) = plan.through {
        db::Settings::set(&ctx.db, TMDB_CHANGES_THROUGH_KEY, &through.to_string())
            .await?;
    }
    Ok(())
}

/// Splits a refresh batch into the titles TMDB listed, refreshed in full
/// (`true`), and the ones the age rules picked (`false`).
fn split_changed(
    batch: Vec<db::Media>,
    changed: Option<&db::TmdbChanges>,
) -> [(Vec<db::Media>, bool); 2] {
    let (forced, rest) = batch
        .into_iter()
        .partition(|m| changed.is_some_and(|c| c.contains(m)));
    [(forced, true), (rest, false)]
}

/// Runs the metadata refresh pass over `db::Media::get_refreshable`.
/// `refreshable_estimate` is the count taken before the earlier phases ran; it
/// is corrected against the real count here. Titles in `changed` are
/// refreshed in full, since TMDB says their data is different now; the rest
/// leave out closed seasons (see `AddonService::process_scheduled_batch`).
/// Any refreshed item counts as a library change.
async fn refresh_metadata(
    ctx: &AppContext,
    item_progress: &ItemProgress,
    meta_base: usize,
    refreshable_estimate: usize,
    changed: Option<&db::TmdbChanges>,
) -> Result<(LibraryChange, Deferred)> {
    let max_items = db::Settings::get_config_or_default(&ctx.db)
        .await
        .metadata_refresh_max_items
        .unwrap_or(0);
    if max_items > 0 {
        return refresh_metadata_capped(
            ctx,
            item_progress,
            meta_base,
            refreshable_estimate,
            changed,
            u32::try_from(max_items).unwrap_or(u32::MAX),
        )
        .await;
    }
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
        for (items, force) in split_changed(batch, changed) {
            if items.is_empty() {
                continue;
            }
            if force {
                ctx.addons
                    .process_meta_batch(items, ctx, true, None)
                    .await?;
            } else {
                ctx.addons
                    .process_scheduled_batch(items, ctx)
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
    Ok(((processed > 0).into(), Deferred::default()))
}

/// The metadata pass with `metadata_refresh_max_items` set: refreshes at
/// most `max_items` of the titles `refresh_metadata` would, the ones TMDB
/// listed first, then the longest unrefreshed. The rest stay refreshable
/// and come first on a later run, so a daily run refreshes a bounded share
/// instead of every title that fell due on the same day.
async fn refresh_metadata_capped(
    ctx: &AppContext,
    item_progress: &ItemProgress,
    meta_base: usize,
    refreshable_estimate: usize,
    changed: Option<&db::TmdbChanges>,
    max_items: u32,
) -> Result<(LibraryChange, Deferred)> {
    const CHUNK_SIZE: usize = 100;
    info!(max_items, "starting metadata refresh pass, stalest first");
    let meta_start = std::time::Instant::now();
    let ids =
        db::Media::refreshable_ids_stalest_first(&ctx.db, changed, max_items).await?;
    let total = ids.len();
    info!(total, "refreshable items picked");
    item_progress.adjust_total(total as i64 - refreshable_estimate as i64);
    let meta_progress = item_progress.child(meta_base, total.max(1));
    let mut reached = Deferred::default();
    for (n, chunk) in ids
        .chunks(CHUNK_SIZE)
        .enumerate()
    {
        let batch = db::Media::get_refreshable_rows(&ctx.db, chunk).await?;
        if let Some(c) = changed {
            for m in batch
                .iter()
                .filter(|m| c.contains(m))
            {
                if let Some(id) = m
                    .external_ids
                    .tmdb
                {
                    match m.kind {
                        db::MediaKind::Movie => reached
                            .movies
                            .insert(id),
                        _ => reached
                            .series
                            .insert(id),
                    };
                }
            }
        }
        for (items, force) in split_changed(batch, changed) {
            if !items.is_empty() {
                ctx.addons
                    .process_meta_batch(items, ctx, force, None)
                    .await?;
            }
        }
        meta_progress.report((n * CHUNK_SIZE + chunk.len()).min(total), total);
    }
    meta_progress.set(100.0);
    let deferred = changed
        .map(|c| Deferred {
            movies: c
                .movies
                .difference(&reached.movies)
                .copied()
                .collect(),
            series: c
                .series
                .difference(&reached.series)
                .copied()
                .collect(),
        })
        .unwrap_or_default();
    info!(
        elapsed = ?meta_start.elapsed(),
        processed = total,
        changed_left = deferred.movies.len() + deferred.series.len(),
        "metadata refresh pass complete"
    );
    Ok(((total > 0).into(), deferred))
}

/// Held from planning a metadata pass to saving its TMDB changes marker, so
/// `RefreshLibrary` and `RefreshMetadata` never read the same day's change
/// lists twice by running at once.
static METADATA_PASS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
        let _pass = METADATA_PASS
            .lock()
            .await;
        let tmdb_plan = plan_tmdb_changes(&ctx, chrono::Utc::now()).await;
        let changed = tmdb_plan
            .changes
            .as_ref();
        let (_, refreshable_count) =
            db::Media::get_refreshable(&ctx.db, 0, None, true, changed).await?;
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
        let (meta_change, deferred) = refresh_metadata(
            &ctx,
            &item_progress,
            index_actual + imported,
            refreshable_estimate,
            changed,
        )
        .await?;
        finish_tmdb_changes(&ctx, &tmdb_plan, &deferred).await?;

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

/// Phase 3 of `RefreshLibrary` on its own: the metadata pass (the titles
/// the age rules pick plus the ones TMDB lists as changed), without scanning
/// file indexes or importing catalogs. It shares the TMDB changes marker
/// with `RefreshLibrary`, so each day's change lists are read once by
/// whichever of the two runs first.
pub struct RefreshMetadataTask;

#[async_trait]
impl Task for RefreshMetadataTask {
    fn key(&self) -> &str {
        "RefreshMetadata"
    }
    fn name(&self) -> &str {
        "Refresh Metadata"
    }
    fn description(&self) -> &str {
        "Refreshes the metadata of outdated titles and of titles TMDB lists as changed, without scanning file indexes or importing catalogs."
    }
    fn short_description(&self) -> &str {
        "Updates outdated and changed titles' metadata"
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
        let _pass = METADATA_PASS
            .lock()
            .await;
        let tmdb_plan = plan_tmdb_changes(&ctx, chrono::Utc::now()).await;
        let changed = tmdb_plan
            .changes
            .as_ref();
        let (_, count) =
            db::Media::get_refreshable(&ctx.db, 0, None, true, changed).await?;
        let estimate = count.unwrap_or(0) as usize;
        let item_progress = ItemProgress::new(progress, estimate.max(1));
        let (change, deferred) =
            refresh_metadata(&ctx, &item_progress, 0, estimate, changed).await?;
        finish_tmdb_changes(&ctx, &tmdb_plan, &deferred).await?;
        if change.is_changed() {
            invalidate_collection_images(&ctx).await;
        }
        Ok(change)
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
            // The default peer port range is shared by every test process
            // and server, so parallel tests clash on it.
            torrent_peer_port: None,
            disable_dht: true,
            tmdb_base_url: mock.base_url(),
            // The startup library refresh would run its own TMDB changes pass
            // next to the test and use up the retries it checks.
            disable_startup_tasks: true,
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
        let now = chrono::Utc::now();
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let movies_1 = changes_page(&tmdb, "/movie/changes", 1, 2, &[1, 2]);
        let movies_2 = changes_page(&tmdb, "/movie/changes", 2, 2, &[3]);
        let tv = changes_page(&tmdb, "/tv/changes", 1, 1, &[10]);
        let day = yesterday(now);

        let (movies, series) = fetch_tmdb_changes(ctx, day, day)
            .await
            .unwrap();
        assert_eq!(movies, [1, 2, 3].into());
        assert_eq!(series, [10].into());
        movies_1.assert();
        movies_2.assert();
        tv.assert();
    }

    #[tokio::test]
    async fn tmdb_changes_skip_days_outside_the_changes_window() {
        let now = chrono::Utc::now();
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let movies = changes_page(&tmdb, "/movie/changes", 1, 1, &[1]);
        let day = yesterday(now);

        let changes = fetch_tmdb_changes(ctx, day - chrono::Duration::days(14), day)
            .await
            .unwrap();
        assert_eq!(changes, Default::default());
        assert_eq!(movies.hits(), 0);
    }

    fn yesterday(now: chrono::DateTime<chrono::Utc>) -> chrono::NaiveDate {
        now.date_naive() - chrono::Duration::days(1)
    }

    /// Saves a movie with TMDB id `tmdb`, last refreshed `refreshed_days_ago`.
    async fn save_movie(ctx: &AppContext, tmdb: i64, refreshed_days_ago: i64) -> Uuid {
        let ext = db::ExternalIds {
            imdb: Some(db::NonEmptyString::try_new(format!("tt999{tmdb:04}")).unwrap()),
            tmdb: Some(tmdb),
            ..Default::default()
        };
        let id = Uuid::from(&db::MediaIdRaw {
            kind: db::MediaKind::Movie,
            external_ids: ext.clone(),
            season: None,
            episode: None,
        });
        db::Media {
            id,
            title: format!("movie {tmdb}"),
            kind: db::MediaKind::Movie,
            external_ids: ext,
            refreshed_at: Some(
                (chrono::Utc::now() - chrono::Duration::days(refreshed_days_ago))
                    .naive_utc(),
            ),
            ..Default::default()
        }
        .save(&ctx.db)
        .await
        .unwrap();
        id
    }

    /// Saves a movie the age rules pick: released 10 days ago, refreshed
    /// yesterday.
    async fn save_recent_movie(ctx: &AppContext, tmdb: i64) -> Uuid {
        let id = save_movie(ctx, tmdb, 1).await;
        let now = chrono::Utc::now().naive_utc();
        sqlx::query("UPDATE media SET released_at = ?, created_at = ? WHERE id = ?")
            .bind(now - chrono::Duration::days(10))
            .bind(now - chrono::Duration::days(300))
            .bind(id)
            .execute(&ctx.db)
            .await
            .unwrap();
        id
    }

    /// Plans a run where TMDB lists movies 42 (old) and 44 (recent), next to
    /// the recent movie 43 it did not list, and splits the refresh batch.
    /// Returns the forced and the other ids, and how many rows the batch had.
    async fn split_listed_and_aged(
        ctx: &AppContext,
        tmdb: &httpmock::MockServer,
    ) -> (HashSet<i64>, HashSet<i64>, usize) {
        let now = chrono::Utc::now();
        changes_page(tmdb, "/movie/changes", 1, 1, &[42, 44]);
        changes_page(tmdb, "/tv/changes", 1, 1, &[]);
        save_movie(ctx, 42, 3).await;
        save_recent_movie(ctx, 43).await;
        save_recent_movie(ctx, 44).await;
        set_through(ctx, yesterday(now) - chrono::Duration::days(1)).await;

        let plan = plan_tmdb_changes(ctx, now).await;
        let (batch, _) = db::Media::get_refreshable(
            &ctx.db,
            100,
            None,
            false,
            plan.changes
                .as_ref(),
        )
        .await
        .unwrap();
        let rows = batch.len();
        let [(forced, true), (rest, false)] = split_changed(
            batch,
            plan.changes
                .as_ref(),
        ) else {
            unreachable!()
        };
        let tmdb_ids = |items: Vec<db::Media>| {
            items
                .into_iter()
                .filter_map(|m| {
                    m.external_ids
                        .tmdb
                })
                .collect()
        };
        (tmdb_ids(forced), tmdb_ids(rest), rows)
    }

    #[tokio::test]
    async fn tmdb_changes_still_refresh_titles_the_age_rules_pick() {
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let (_, rest, _) = split_listed_and_aged(&guard.0, &tmdb).await;
        assert_eq!(rest, [43].into());
    }

    #[tokio::test]
    async fn tmdb_changes_force_refresh_listed_titles() {
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let (forced, _, _) = split_listed_and_aged(&guard.0, &tmdb).await;
        assert_eq!(forced, [42, 44].into());
    }

    #[tokio::test]
    async fn tmdb_changes_refresh_a_title_both_rules_pick_once() {
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let (forced, rest, rows) = split_listed_and_aged(&guard.0, &tmdb).await;
        assert_eq!(rows, 3);
        assert!(forced.contains(&44) && !rest.contains(&44));
    }

    /// What a successful refresh of `id` leaves behind.
    async fn mark_refreshed(ctx: &AppContext, id: Uuid) {
        sqlx::query("UPDATE media SET refreshed_at = ? WHERE id = ?")
            .bind(chrono::Utc::now().naive_utc())
            .bind(id)
            .execute(&ctx.db)
            .await
            .unwrap();
    }

    async fn set_through(ctx: &AppContext, day: chrono::NaiveDate) {
        db::Settings::set(&ctx.db, TMDB_CHANGES_THROUGH_KEY, &day.to_string())
            .await
            .unwrap();
    }

    async fn through(ctx: &AppContext) -> Option<String> {
        db::Settings::get(&ctx.db, TMDB_CHANGES_THROUGH_KEY)
            .await
            .unwrap()
    }

    /// The ids `RefreshLibrary` would refresh with `plan`.
    async fn picked(ctx: &AppContext, plan: &TmdbChangesPlan) -> HashSet<Uuid> {
        db::Media::get_refreshable(
            &ctx.db,
            100,
            None,
            false,
            plan.changes
                .as_ref(),
        )
        .await
        .unwrap()
        .0
        .iter()
        .map(|m| m.id)
        .collect()
    }

    #[tokio::test]
    async fn tmdb_changes_two_runs_on_the_same_day_read_each_day_once() {
        let now = chrono::Utc::now();
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let movies = changes_page(&tmdb, "/movie/changes", 1, 1, &[42]);
        let tv = changes_page(&tmdb, "/tv/changes", 1, 1, &[]);
        let changed = save_movie(ctx, 42, 3).await;
        set_through(ctx, yesterday(now) - chrono::Duration::days(1)).await;

        let plan = plan_tmdb_changes(ctx, now).await;
        assert_eq!(picked(ctx, &plan).await, [changed].into());
        mark_refreshed(ctx, changed).await;
        finish_tmdb_changes(ctx, &plan, &Deferred::default())
            .await
            .unwrap();
        assert_eq!(through(ctx).await, Some(yesterday(now).to_string()));

        // Later the same day: yesterday is done and today is not complete,
        // so no list is read and nothing TMDB listed is refreshed again.
        let plan = plan_tmdb_changes(ctx, now).await;
        assert!(
            picked(ctx, &plan)
                .await
                .is_empty()
        );
        finish_tmdb_changes(ctx, &plan, &Deferred::default())
            .await
            .unwrap();
        assert_eq!(movies.hits(), 1);
        assert_eq!(tv.hits(), 1);
        assert_eq!(through(ctx).await, Some(yesterday(now).to_string()));
    }

    #[tokio::test]
    async fn tmdb_changes_keep_only_titles_in_the_library() {
        let now = chrono::Utc::now();
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        changes_page(&tmdb, "/movie/changes", 1, 2, &[42, 7001]);
        changes_page(&tmdb, "/movie/changes", 2, 2, &[7002]);
        changes_page(&tmdb, "/tv/changes", 1, 1, &[42, 7003]);
        let changed = save_movie(ctx, 42, 3).await;
        set_through(ctx, yesterday(now) - chrono::Duration::days(1)).await;

        let plan = plan_tmdb_changes(ctx, now).await;
        let changes = plan
            .changes
            .as_ref()
            .unwrap();
        // Only the movie the library has is kept; 42 is no series here.
        assert_eq!(changes.movies, [42].into());
        assert!(
            changes
                .series
                .is_empty()
        );
        assert_eq!(picked(ctx, &plan).await, [changed].into());
    }

    #[tokio::test]
    async fn tmdb_changes_restart_skips_titles_already_refreshed() {
        let now = chrono::Utc::now();
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        changes_page(&tmdb, "/movie/changes", 1, 1, &[42, 43]);
        changes_page(&tmdb, "/tv/changes", 1, 1, &[]);
        let done = save_movie(ctx, 42, 3).await;
        let pending = save_movie(ctx, 43, 3).await;
        set_through(ctx, yesterday(now) - chrono::Duration::days(1)).await;

        // The pass refreshes one title, then the server restarts before the
        // day is saved.
        let plan = plan_tmdb_changes(ctx, now).await;
        assert_eq!(picked(ctx, &plan).await, [done, pending].into());
        mark_refreshed(ctx, done).await;

        // The rerun reads the same day but only refreshes the other title.
        let plan = plan_tmdb_changes(ctx, now).await;
        assert_eq!(picked(ctx, &plan).await, [pending].into());
    }

    #[tokio::test]
    async fn tmdb_changes_failing_title_is_retried_then_dropped() {
        let now = chrono::Utc::now();
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let movies = changes_page(&tmdb, "/movie/changes", 1, 1, &[42]);
        changes_page(&tmdb, "/tv/changes", 1, 1, &[]);
        // Its refresh never lands, as with a TMDB id that now returns 404.
        let failing = save_movie(ctx, 42, 3).await;
        set_through(ctx, yesterday(now) - chrono::Duration::days(1)).await;

        for attempt in 1..=TMDB_CHANGES_MAX_ATTEMPTS {
            let plan = plan_tmdb_changes(ctx, now).await;
            assert_eq!(
                picked(ctx, &plan).await,
                [failing].into(),
                "attempt {attempt}"
            );
            finish_tmdb_changes(ctx, &plan, &Deferred::default())
                .await
                .unwrap();
            // The day is saved even though the title failed.
            assert_eq!(through(ctx).await, Some(yesterday(now).to_string()));
        }
        let plan = plan_tmdb_changes(ctx, now).await;
        assert!(
            picked(ctx, &plan)
                .await
                .is_empty()
        );
        // Only the first run read the list; the retries came from settings.
        assert_eq!(movies.hits(), 1);
    }

    /// A listed title a capped pass did not reach stays on the retry list
    /// for as long as it takes, since it was never tried.
    #[tokio::test]
    async fn tmdb_changes_title_a_capped_pass_left_is_kept_without_a_try() {
        let now = chrono::Utc::now();
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        changes_page(&tmdb, "/movie/changes", 1, 1, &[42]);
        changes_page(&tmdb, "/tv/changes", 1, 1, &[]);
        let left = save_movie(ctx, 42, 3).await;
        set_through(ctx, yesterday(now) - chrono::Duration::days(1)).await;
        let deferred = Deferred {
            movies: [42].into(),
            ..Default::default()
        };

        for run in 1..=TMDB_CHANGES_MAX_ATTEMPTS + 2 {
            let plan = plan_tmdb_changes(ctx, now).await;
            assert_eq!(picked(ctx, &plan).await, [left].into(), "run {run}");
            finish_tmdb_changes(ctx, &plan, &deferred)
                .await
                .unwrap();
        }
    }

    /// Runs the metadata pass alone, as `RefreshLibrary` does after its
    /// other phases.
    async fn run_metadata_pass(ctx: &AppContext, plan: &TmdbChangesPlan) -> Deferred {
        let progress = ItemProgress::new(
            ProgressReporter::new(Arc::new(std::sync::atomic::AtomicU64::new(0))),
            1,
        );
        let (_, deferred) = refresh_metadata(
            ctx,
            &progress,
            0,
            1,
            plan.changes
                .as_ref(),
        )
        .await
        .unwrap();
        finish_tmdb_changes(ctx, plan, &deferred)
            .await
            .unwrap();
        deferred
    }

    fn mock_movie<'a>(tmdb: &'a httpmock::MockServer, id: i64) -> httpmock::Mock<'a> {
        tmdb.mock(move |when, then| {
            when.path(format!("/movie/{id}"));
            then.status(200)
                .json_body(serde_json::json!({
                    "id": id,
                    "title": format!("movie {id}"),
                    "adult": false,
                    "original_language": "en",
                }));
        })
    }

    #[tokio::test]
    async fn metadata_refresh_limit_caps_a_pass_and_carries_the_rest() {
        let now = chrono::Utc::now();
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        changes_page(&tmdb, "/movie/changes", 1, 1, &[41, 42, 43]);
        changes_page(&tmdb, "/tv/changes", 1, 1, &[]);
        let fetches = [41, 42, 43].map(|id| mock_movie(&tmdb, id));
        // Refreshed 5, 4 and 3 days ago: the stalest goes first.
        for (id, days) in [(41, 5), (42, 4), (43, 3)] {
            save_movie(ctx, id, days).await;
        }
        set_through(ctx, yesterday(now) - chrono::Duration::days(1)).await;
        let mut cfg = db::Settings::get_config_or_default(&ctx.db).await;
        cfg.metadata_refresh_max_items = Some(2);
        db::Settings::set_config(&ctx.db, &cfg)
            .await
            .unwrap();

        let plan = plan_tmdb_changes(ctx, now).await;
        let deferred = run_metadata_pass(ctx, &plan).await;
        assert_eq!(
            fetches
                .each_ref()
                .map(|m| m.hits()),
            [1, 1, 0]
        );
        assert_eq!(deferred.movies, [43].into());

        // The next run takes the title the first one left, without reading
        // the lists again.
        let plan = plan_tmdb_changes(ctx, now).await;
        run_metadata_pass(ctx, &plan).await;
        assert_eq!(
            fetches
                .each_ref()
                .map(|m| m.hits()),
            [1, 1, 1]
        );
        let plan = plan_tmdb_changes(ctx, now).await;
        assert!(
            picked(ctx, &plan)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn tmdb_changes_catch_up_after_downtime_reads_missed_days_once() {
        let now = chrono::Utc::now();
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let start = yesterday(now) - chrono::Duration::days(4);
        let window = |path: &'static str, ids: Vec<i64>| {
            tmdb.mock(move |when, then| {
                when.path(path)
                    .query_param("start_date", start.to_string())
                    .query_param("end_date", yesterday(now).to_string());
                then.status(200)
                    .json_body(serde_json::json!({
                        "results": ids.iter().map(|id| serde_json::json!({"id": id})).collect::<Vec<_>>(),
                        "page": 1,
                        "total_pages": 1,
                        "total_results": ids.len(),
                    }));
            })
        };
        let movies = window("/movie/changes", vec![42]);
        let tv = window("/tv/changes", vec![]);
        let changed = save_movie(ctx, 42, 10).await;

        // First run ever: nothing is added to the age rules and the next run
        // starts from today.
        let plan = plan_tmdb_changes(ctx, now).await;
        assert!(
            plan.changes
                .is_none()
        );
        finish_tmdb_changes(ctx, &plan, &Deferred::default())
            .await
            .unwrap();
        assert_eq!(through(ctx).await, Some(yesterday(now).to_string()));

        // Down for five days: the missed days are read in one range.
        set_through(ctx, start - chrono::Duration::days(1)).await;
        let plan = plan_tmdb_changes(ctx, now).await;
        assert_eq!(picked(ctx, &plan).await, [changed].into());
        mark_refreshed(ctx, changed).await;
        finish_tmdb_changes(ctx, &plan, &Deferred::default())
            .await
            .unwrap();
        assert_eq!(through(ctx).await, Some(yesterday(now).to_string()));
        assert_eq!(movies.hits(), 1);
        assert_eq!(tv.hits(), 1);

        // Down for longer than TMDB keeps changes: no list is read and the
        // age rules cover those days.
        set_through(ctx, yesterday(now) - chrono::Duration::days(20)).await;
        let plan = plan_tmdb_changes(ctx, now).await;
        assert!(
            picked(ctx, &plan)
                .await
                .is_empty()
        );
        assert_eq!(plan.through, Some(yesterday(now)));
        assert_eq!(movies.hits(), 1);
    }

    /// Runs `RefreshMetadata` to completion.
    async fn run_refresh_metadata(ctx: &AppContext) -> LibraryChange {
        let tasks = Arc::new(
            TaskService::new(ctx.clone())
                .await
                .unwrap(),
        );
        let progress =
            ProgressReporter::new(Arc::new(std::sync::atomic::AtomicU64::new(0)));
        RefreshMetadataTask
            .run(ctx.clone(), tasks, progress)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn refresh_metadata_task_runs_the_tmdb_changes_pass() {
        let now = chrono::Utc::now();
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let movies = changes_page(&tmdb, "/movie/changes", 1, 1, &[42]);
        let tv = changes_page(&tmdb, "/tv/changes", 1, 1, &[]);
        tmdb.mock(|when, then| {
            when.path("/movie/42");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 42,
                    "title": "movie 42, retitled",
                    "adult": false,
                    "original_language": "en",
                }));
        });
        let id = save_movie(ctx, 42, 3).await;
        set_through(ctx, yesterday(now) - chrono::Duration::days(1)).await;

        run_refresh_metadata(ctx).await;

        assert_eq!(movies.hits(), 1);
        assert_eq!(tv.hits(), 1);
        assert_eq!(through(ctx).await, Some(yesterday(now).to_string()));
        let movie = db::Media::get_by_ids(&ctx.db, &[id])
            .await
            .unwrap()
            .remove(0);
        assert_eq!(movie.title, "movie 42, retitled");
    }

    /// A title imported before TMDB had art for it gets the poster and
    /// backdrop once TMDB lists it as changed.
    #[tokio::test]
    async fn refresh_metadata_task_stores_art_tmdb_added_later() {
        let now = chrono::Utc::now();
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        changes_page(&tmdb, "/movie/changes", 1, 1, &[42]);
        changes_page(&tmdb, "/tv/changes", 1, 1, &[]);
        tmdb.mock(|when, then| {
            when.path("/movie/42");
            then.status(200)
                .json_body(serde_json::json!({
                    "id": 42,
                    "title": "movie 42",
                    "adult": false,
                    "original_language": "en",
                    "poster_path": "/poster42.jpg",
                    "backdrop_path": "/backdrop42.jpg",
                }));
        });
        let id = save_movie(ctx, 42, 3).await;
        set_through(ctx, yesterday(now) - chrono::Duration::days(1)).await;
        let before = db::MediaImage::get_for_media(&ctx.db, &id)
            .await
            .unwrap();
        assert!(
            before
                .primary
                .is_empty()
                && before
                    .backdrop
                    .is_empty()
        );

        run_refresh_metadata(ctx).await;

        let images = db::MediaImage::get_for_media(&ctx.db, &id)
            .await
            .unwrap();
        let paths = |images: &[db::MediaImage]| -> Vec<String> {
            images
                .iter()
                .map(|i| {
                    i.path
                        .clone()
                })
                .collect()
        };
        assert!(
            paths(&images.primary)
                .iter()
                .any(|p| p.ends_with("/poster42.jpg")),
            "{:?}",
            paths(&images.primary)
        );
        assert!(
            paths(&images.backdrop)
                .iter()
                .any(|p| p.ends_with("/backdrop42.jpg")),
            "{:?}",
            paths(&images.backdrop)
        );
    }

    #[tokio::test]
    async fn refresh_metadata_task_reads_each_day_once() {
        let now = chrono::Utc::now();
        let tmdb = httpmock::MockServer::start_async().await;
        let guard = ctx_with_tmdb(&tmdb).await;
        let ctx = &guard.0;
        let movies = changes_page(&tmdb, "/movie/changes", 1, 1, &[]);
        changes_page(&tmdb, "/tv/changes", 1, 1, &[]);
        set_through(ctx, yesterday(now) - chrono::Duration::days(1)).await;

        run_refresh_metadata(ctx).await;
        run_refresh_metadata(ctx).await;

        assert_eq!(movies.hits(), 1);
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

    /// An enabled catalog outside its yearly window is not imported, so it
    /// makes no TMDB call, and loses its members; one in season imports.
    #[tokio::test]
    async fn out_of_season_catalog_makes_no_calls_and_is_emptied() {
        use crate::addons::addon::Addon;
        use remux_sdks::remux::AddonPresetRef;

        let tmdb = httpmock::MockServer::start();
        let (_server, guard) =
            crate::integration_test::new_test_server_with_config(crate::Config {
                database_url: Some("sqlite::memory:".into()),
                torrent_http_port: None,
                disable_dht: true,
                tmdb_base_url: tmdb.base_url(),
                ..Default::default()
            })
            .await
            .unwrap();
        let ctx = guard
            .0
            .clone();
        sqlx::query("UPDATE addons SET enabled = 0")
            .execute(&ctx.db)
            .await
            .unwrap();
        let in_season = tmdb.mock(|when, then| {
            when.path("/discover/movie")
                .query_param("with_keywords", "1");
            then.status(200)
                .json_body(
                    serde_json::json!({"page": 1, "total_pages": 1, "total_results": 1,
                    "results": [{"id": 9001, "title": "In season"}]}),
                );
        });
        let out_of_season = tmdb.mock(|when, then| {
            when.path("/discover/movie")
                .query_param("with_keywords", "2");
            then.status(200)
                .json_body(
                    serde_json::json!({"page": 1, "total_pages": 1, "total_results": 0,
                    "results": []}),
                );
        });

        let today = chrono::Local::now().date_naive();
        let md = |d: chrono::NaiveDate| {
            d.format("%m-%d")
                .to_string()
        };
        // Always around today, and always away from it (a window may wrap
        // the year end).
        let around = serde_json::json!({
            "from": md(today - chrono::Days::new(1)),
            "to": md(today + chrono::Days::new(1)),
        });
        let away = serde_json::json!({
            "from": md(today + chrono::Days::new(10)),
            "to": md(today + chrono::Days::new(20)),
        });
        let now = chrono::Utc::now().naive_utc();
        let addon_id = Uuid::new_v4();
        Addon {
            id: addon_id,
            name: "tmdb-discover".to_string(),
            preset: AddonPresetRef {
                kind: "tmdb".to_string(),
                // The window is a catalog setting, like the cap.
                config: serde_json::json!({
                    "discover_catalogs": [
                        {"id": "now", "name": "Now", "kind": "movie", "with_keywords": "1"},
                        {"id": "later", "name": "Later", "kind": "movie", "with_keywords": "2"},
                    ],
                    "catalogs": {
                        "discover:now": {"enabled": true, "max_items": null, "window": around},
                        "discover:later": {"enabled": true, "max_items": null, "window": away},
                    },
                })
                .into(),
            },
            resources: vec![ResourceType::Catalog],
            types: None,
            enabled: true,
            priority: 0,
            system: false,
            is_default: true,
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

        // Members left from last season.
        let later_collection = Uuid::new_v5(&addon_id, b"discover:later");
        let mut left_over = db::Media {
            id: Uuid::new_v4(),
            kind: db::MediaKind::Movie,
            title: "Last season".into(),
            external_ids: db::ExternalIds {
                tmdb: Some(9100),
                ..Default::default()
            },
            ..Default::default()
        };
        left_over
            .save(&ctx.db)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO media_relations (relation_id, left_media_id, right_media_id, role, weight) \
             VALUES (?, ?, ?, 'catalog', 0)",
        )
        .bind(Uuid::new_v4())
        .bind(later_collection)
        .bind(left_over.id)
        .execute(&ctx.db)
        .await
        .unwrap();

        let plan = plan_catalogs(&ctx, CatalogScope::All).await;
        let planned: Vec<&str> = plan
            .work
            .iter()
            .map(|(c, _)| {
                c.provider_catalog_id
                    .as_str()
            })
            .collect();
        assert_eq!(planned, ["discover:now"]);
        assert_eq!(
            plan.out_of_season
                .len(),
            1
        );

        let (_, change) = import_catalogs(
            &ctx,
            &plan,
            &ItemProgress::new(ProgressReporter::new(Default::default()), 1),
            0,
        )
        .await
        .unwrap();
        assert!(
            change.is_changed(),
            "dropping the members changes the library"
        );
        in_season.assert_hits(1);
        out_of_season.assert_hits(0);
        let members: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_relations WHERE left_media_id = ? AND role = 'catalog'",
        )
        .bind(later_collection)
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert_eq!(members, 0, "an out-of-season catalog keeps no members");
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
