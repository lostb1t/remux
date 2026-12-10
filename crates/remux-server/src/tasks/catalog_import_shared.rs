use anyhow::Result;
use chrono::NaiveDateTime;
use futures::stream::StreamExt;
use std::collections::{HashMap, HashSet};
use tracing::{Instrument, debug, debug_span, error, info, warn};
use uuid::Uuid;

use super::{LibraryChange, ProgressReporter};
use crate::{AppContext, addons::ResolvedCatalog, db};

/// What `import_catalog_items` did with one catalog.
pub struct CatalogImport {
    /// `kind -> count` of the top-level items the catalog returned.
    pub counts: HashMap<String, usize>,
    /// `kind -> count` of those that were new to the library.
    pub new_counts: HashMap<String, usize>,
    /// Whether the import changed any item, membership or tag.
    pub change: LibraryChange,
}

/// Consume `stream`, fetching metadata + full tree for new items and upserting everything.
///
/// Timing: this span plus its `stream_pull`/`id_resolve`/`write_relations`
/// child spans below (and `process_meta_batch`'s own span, for whatever
/// portion of this catalog's items are new) cover the whole pipeline from
/// pulling items out of the addon's stream to the final DB writes — enable
/// `RUST_LOG=remux_server::metadata_refresh=debug` (span-close events log
/// automatically for this target, see `setup_logging`) to see per-catalog
/// timing broken down by phase.
#[tracing::instrument(level = "debug", target = "remux_server::metadata_refresh", skip_all, fields(catalog = media_id))]
pub async fn import_catalog_items(
    ctx: &AppContext,
    catalog: &ResolvedCatalog,
    media_id: &str,
    max: usize,
    stream: crate::addons::CatalogStream,
    progress: &ProgressReporter,
) -> Result<CatalogImport> {
    let completeness = stream.completeness();
    // Stop pulling from the underlying paginated stream once we have enough items.
    // Without this, the stream fetches ALL pages until empty even when max=50.
    //
    // Chunk size is also the unit for `process_meta_batch` and the WAL
    // checkpoint below — shrinking it to improve progress-reporting
    // granularity was tried and reverted: it made large catalogs run ~10x as
    // many metadata-batch/checkpoint cycles for a purely cosmetic benefit.
    // Progress granularity within a single catalog is a lesser problem than
    // that overhead; `RefreshLibraryTask::run`'s item-weighted total is what
    // actually fixed the visible "stuck at 0%" issue this was chasing.
    let mut chunks = stream
        .take(max)
        .chunks(250);
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut new_counts: HashMap<String, usize> = HashMap::new();
    // New items are counted in `new_counts`; this covers the other writes.
    let mut change = LibraryChange::Unchanged;
    let mut total = 0usize;
    let mut catalog_position = 0i64;
    let mut imported_ids: HashSet<Uuid> = HashSet::new();
    let membership = catalog_membership(media_id);
    // With `catalog_placeholders`, a movie or series the library doesn't hold
    // is kept in the catalog's placeholder list instead of being stored.
    let use_placeholders = catalog_membership(media_id).is_some()
        && db::Settings::get_config_or_default(&ctx.db)
            .await
            .catalog_placeholders;
    let mut placeholders: Vec<(i64, db::Media)> = Vec::new();

    let collection_id: Uuid = match membership {
        Some((addon_str, local_id)) => Uuid::parse_str(addon_str)
            .map(|addon_uuid| Uuid::new_v5(&addon_uuid, local_id.as_bytes()))
            .unwrap_or(Uuid::nil()),
        None => Uuid::nil(),
    };

    loop {
        let next = chunks
            .next()
            .instrument(
                debug_span!(target: "remux_server::metadata_refresh", "stream_pull"),
            )
            .await;
        let Some(items) = next else {
            break;
        };

        progress.report(total, max.max(1));

        let remaining = max.saturating_sub(total);
        if remaining == 0 {
            break;
        }

        let mut items: Vec<db::Media> = items
            .into_iter()
            .take(remaining)
            .collect();
        if items.is_empty() {
            break;
        }

        // Only process top-level content kinds.
        items.retain(|m| {
            matches!(
                m.kind,
                db::MediaKind::Movie
                    | db::MediaKind::Series
                    | db::MediaKind::Artist
                    | db::MediaKind::TvChannel
                    | db::MediaKind::TvProgram
                    | db::MediaKind::Album
                    | db::MediaKind::Track
                    | db::MediaKind::Playlist
            )
        });

        // A playlist carries its tracks in `relations`, which take(max) above
        // can't reach — truncate to honor max_items.
        for item in items.iter_mut() {
            if item.kind == db::MediaKind::Playlist {
                if let Some(rels) = item
                    .relations
                    .as_mut()
                {
                    if rels.len() > max {
                        rels.truncate(max);
                    }
                }
            }
        }

        // Adopt stored identities before recording positions or partitioning.
        // A provider's stub UUID can differ from a row discovered through another
        // provider, even though their external IDs identify the same content.
        //
        // Fast path first: a single batched id lookup covers the common case
        // (re-scanning the same addon's own catalog, where ids already match
        // exactly) without a query per item. Only items whose own id isn't
        // already a row fall through to the slower per-item external-ID
        // match — that's the only path that can find a row saved under a
        // different provider's id for the same content.
        let existing_ids: HashSet<Uuid> = async {
            let candidate_ids: Vec<Uuid> = items
                .iter()
                .map(|i| i.id)
                .collect();
            let existing_by_id: HashMap<Uuid, String> = if candidate_ids.is_empty() {
                HashMap::new()
            } else {
                let mut qb = sqlx::QueryBuilder::new(
                    "SELECT id, CAST(kind AS TEXT) FROM media WHERE id IN (",
                );
                let mut sep = qb.separated(", ");
                for id in &candidate_ids {
                    sep.push_bind(id);
                }
                qb.push(")");
                qb.build_query_as::<(Uuid, String)>()
                    .fetch_all(&ctx.db)
                    .await?
                    .into_iter()
                    .collect()
            };

            let mut existing_ids = HashSet::new();
            for item in &mut items {
                let existing_id = match item.kind {
                    // Channels and playlists have provider-defined UUID identities;
                    // the external-ID resolver does not support these kinds, so
                    // only an exact (id, kind) match — never an external-ID
                    // match — counts as "already exists" for them.
                    db::MediaKind::TvChannel | db::MediaKind::Playlist => {
                        existing_by_id
                            .get(&item.id)
                            .filter(|k| {
                                **k == item
                                    .kind
                                    .to_string()
                            })
                            .map(|_| item.id)
                    }
                    _ if existing_by_id.contains_key(&item.id) => Some(item.id),
                    _ => db::Media::find_existing_id_by_ext(&ctx.db, item).await,
                };
                if let Some(existing_id) = existing_id {
                    item.id = existing_id;
                    existing_ids.insert(existing_id);
                }
            }
            Ok::<_, anyhow::Error>(existing_ids)
        }
        .instrument(debug_span!(target: "remux_server::metadata_refresh", "id_resolve"))
        .await?;
        // Snapshot stream-order weights before partitioning — partition() does not
        // preserve the original order across the two vecs, so new items would
        // otherwise always get the lowest weights within a chunk regardless of where
        // they actually appeared in the catalog.
        let mut item_weights: Vec<(Uuid, i64)> = items
            .iter()
            .filter(|item| item.kind != db::MediaKind::TvProgram)
            .map(|item| {
                let w = catalog_position;
                catalog_position += 1;
                imported_ids.insert(item.id);
                (item.id, w)
            })
            .collect();

        let (new_items, existing_items): (Vec<db::Media>, Vec<db::Media>) = items
            .into_iter()
            .partition(|m| !existing_ids.contains(&m.id));
        let (new_items, held_back): (Vec<db::Media>, Vec<db::Media>) =
            if use_placeholders {
                new_items
                    .into_iter()
                    .partition(|m| {
                        !matches!(m.kind, db::MediaKind::Movie | db::MediaKind::Series)
                    })
            } else {
                (new_items, Vec::new())
            };
        let held_back_kinds: Vec<db::MediaKind> = held_back
            .iter()
            .map(|item| {
                item.kind
                    .clone()
            })
            .collect();
        placeholders.extend(
            held_back
                .into_iter()
                .filter_map(|item| {
                    let position = item_weights
                        .iter()
                        .find(|(id, _)| *id == item.id)
                        .map(|(_, w)| *w)?;
                    Some((position, item))
                }),
        );
        let new_item_kinds: Vec<db::MediaKind> = new_items
            .iter()
            .map(|item| {
                item.kind
                    .clone()
            })
            .collect();

        debug!(
            catalog = media_id,
            new = new_items.len(),
            existing = existing_items.len(),
            "processing chunk"
        );

        let new_series_ids: Vec<Uuid> = new_items
            .iter()
            .filter(|m| m.kind == db::MediaKind::Series)
            .map(|m| m.id)
            .collect();

        // process_meta_batch can adopt an existing row's UUID for any of these
        // items (dedup by external ID) instead of writing under the id we
        // computed above — the row lands in `media` under the *adopted* id.
        // `item_weights`/`imported_ids` were snapshotted from the pre-call id,
        // so anything keyed on them (catalog membership rows below, the
        // stale-member diff, series reconciliation) must be remapped through
        // this or it silently targets a row that was never written.
        // Rows that point at a parent in the same chunk (a scheduled Stremio
        // listing's program under its channel, local music's albums under their
        // artist and tracks under their album) are persisted after it, so the
        // parent foreign key is valid; `process_meta_batch` otherwise runs items
        // concurrently. Each stage remaps its parent ids, since a parent can
        // adopt an existing row's id.
        let is_child = |item: &db::Media| {
            item.parent_id
                .is_some()
                && matches!(
                    item.kind,
                    db::MediaKind::TvProgram
                        | db::MediaKind::Album
                        | db::MediaKind::Track
                )
        };
        let (children, new_roots): (Vec<db::Media>, Vec<db::Media>) = new_items
            .into_iter()
            .partition(is_child);
        let (tracks, albums_and_programs): (Vec<db::Media>, Vec<db::Media>) = children
            .into_iter()
            .partition(|item| item.kind == db::MediaKind::Track);
        let mut id_remap = match ctx
            .addons
            .process_new_catalog_batch(new_roots, ctx)
            .await
        {
            Ok(map) => map,
            Err(e) => {
                error!(catalog = media_id, error = %e, "failed to process new catalog roots chunk");
                continue;
            }
        };
        let mut failed = false;
        for (stage, label) in [
            (albums_and_programs, "albums and programs"),
            (tracks, "tracks"),
        ] {
            let mut stage = stage;
            for item in &mut stage {
                for parent in [&mut item.parent_id, &mut item.grandparent_id] {
                    if let Some(id) = *parent {
                        *parent = Some(
                            *id_remap
                                .get(&id)
                                .unwrap_or(&id),
                        );
                    }
                }
            }
            match ctx
                .addons
                .process_meta_batch(stage, ctx, true, None)
                .await
            {
                Ok(stage_remap) => id_remap.extend(stage_remap),
                Err(e) => {
                    error!(catalog = media_id, error = %e, "failed to process new catalog {label} chunk");
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            continue;
        }
        let remap = |id: Uuid| {
            id_remap
                .get(&id)
                .copied()
                .unwrap_or(id)
        };
        for (item_id, _) in item_weights.iter_mut() {
            *item_id = remap(*item_id);
        }
        imported_ids = imported_ids
            .into_iter()
            .map(remap)
            .collect();

        for id in new_series_ids {
            db::reconcile_series_played_state(&ctx.db, remap(id)).await;
        }

        // Re-upsert already-known live-TV rows too (skipping the metadata-fetch step
        // `process_meta_batch` does for new items — a no-op for this kind anyway).
        // Without this, a channel's `updated_at` is frozen from its first import, so
        // the stale-channel prune in `prune_stale_iptv_channels` would treat every
        // still-present channel or program as stale and delete it. Other kinds (movie/series/
        // etc.) deliberately skip this to avoid re-running their (real) metadata fetch.
        let existing_live_tv: Vec<db::Media> = existing_items
            .iter()
            .filter(|m| {
                m.kind
                    .is_live_tv()
            })
            .cloned()
            .collect();
        if !existing_live_tv.is_empty() {
            change = LibraryChange::Changed;
            if let Err(e) = db::Media::upsert(&ctx.db, &existing_live_tv).await {
                warn!(catalog = media_id, error = %e, "failed to refresh existing live TV rows");
            }
        }

        // Rebuild existing playlist track memberships each refresh.
        let existing_playlists: Vec<db::Media> = existing_items
            .iter()
            .filter(|m| m.kind == db::MediaKind::Playlist)
            .cloned()
            .collect();
        if !existing_playlists.is_empty() {
            change = LibraryChange::Changed;
            if let Err(e) = ctx
                .addons
                .process_meta_batch(existing_playlists, ctx, false, None)
                .await
            {
                warn!(
                    catalog = media_id,
                    error = %e,
                    "failed to refresh existing playlists"
                );
            }
        }

        // Checkpoint the WAL after each chunk so it doesn't balloon to hundreds of MB
        // during large imports, which would make concurrent reads increasingly slow.
        sqlx::query("PRAGMA wal_checkpoint(PASSIVE)")
            .execute(&ctx.db)
            .await
            .ok();

        // Record catalog membership and apply catalog tags for all top-level IDs.
        // Upsert for both new and existing items to keep positions accurate on re-import.
        //
        // Batched (rather than one INSERT per item/tag): on large catalogs (tens of
        // thousands of items) a per-row loop fires that many individual autocommit
        // writes back-to-back, which starves other connections of SQLite's
        // single-writer lock — a busy connection that immediately re-requests the
        // lock after releasing it tends to keep winning the race over a connection
        // that just started waiting, so unrelated writes (e.g. login) can time out
        // even though no single statement holds the lock for long.
        async {
        if collection_id != Uuid::nil() {
            let catalog_tags: Vec<String> =
                if let Some((addon_uuid, local_cat_id)) = membership {
                    ctx.addons
                        .catalog_tags(addon_uuid, local_cat_id)
                } else {
                    vec![]
                };

            let relation_rows: Vec<(Uuid, Uuid, i64, Uuid)> = item_weights
                .iter()
                .map(|(item_id, weight)| {
                    let relation_id = Uuid::new_v5(&collection_id, item_id.as_bytes());
                    (relation_id, collection_id, *weight, *item_id)
                })
                .collect();

            // 4 bind params/row; chunk well under SQLite's ~999 bound-parameter limit.
            const RELATION_CHUNK: usize = 200;
            for rows in relation_rows.chunks(RELATION_CHUNK) {
                debug!(catalog_id = %collection_id, count = rows.len(), "batch-inserting catalog relations");
                // SQLite doesn't support naming columns of a VALUES table-value
                // constructor (`AS v(a, b)`); its anonymous columns are referenced
                // as column1, column2, ... in binding order.
                let mut qb = sqlx::QueryBuilder::new(
                    "INSERT INTO media_relations (relation_id, left_media_id, right_media_id, role, weight) \
                     SELECT v.column1, v.column2, media.id, 'catalog', v.column3 FROM (",
                );
                qb.push_values(
                    rows.iter(),
                    |mut b, (relation_id, collection_id, weight, item_id)| {
                        b.push_bind(relation_id)
                            .push_bind(collection_id)
                            .push_bind(weight)
                            .push_bind(item_id);
                    },
                );
                qb.push(
                    ") AS v \
                     JOIN media ON media.id = v.column4 \
                     ON CONFLICT (left_media_id, right_media_id, COALESCE(role, '')) DO UPDATE SET weight = excluded.weight \
                     WHERE media_relations.weight IS NOT excluded.weight",
                );
                // Counts only new members and moved positions, not rows
                // that already held this weight.
                match qb
                    .build()
                    .execute(&ctx.db)
                    .await
                {
                    Ok(done) => change |= (done.rows_affected() > 0).into(),
                    Err(e) => {
                        change = LibraryChange::Changed;
                        error!(catalog = media_id, error = %e, "failed to record catalog membership batch");
                    }
                }
            }

            if !catalog_tags.is_empty() {
                let tag_rows: Vec<(Uuid, &String)> = item_weights
                    .iter()
                    .map(|(item_id, _)| item_id)
                    .chain(
                        existing_items
                            .iter()
                            .filter(|item| item.kind != db::MediaKind::TvProgram)
                            .map(|item| &item.id),
                    )
                    .flat_map(|item_id| {
                        catalog_tags
                            .iter()
                            .map(move |tag| (*item_id, tag))
                    })
                    .collect();

                // 2 bind params/row; chunk well under SQLite's ~999 bound-parameter limit.
                const TAG_CHUNK: usize = 400;
                for rows in tag_rows.chunks(TAG_CHUNK) {
                    let mut qb = sqlx::QueryBuilder::new(
                        "INSERT OR IGNORE INTO media_tags (media_id, tag) ",
                    );
                    qb.push_values(rows.iter(), |mut b, (item_id, tag)| {
                        b.push_bind(item_id)
                            .push_bind(*tag);
                    });
                    match qb
                        .build()
                        .execute(&ctx.db)
                        .await
                    {
                        Ok(done) => change |= (done.rows_affected() > 0).into(),
                        Err(e) => {
                            change = LibraryChange::Changed;
                            warn!(catalog = media_id, error = %e, "failed to apply catalog tags batch");
                        }
                    }
                }
            }
        }
        }
        .instrument(debug_span!(target: "remux_server::metadata_refresh", "write_relations"))
        .await;

        for kind in &new_item_kinds {
            *new_counts
                .entry(kind.to_string())
                .or_insert(0) += 1;
        }
        for kind in new_item_kinds
            .iter()
            .chain(held_back_kinds.iter())
            .chain(
                existing_items
                    .iter()
                    .map(|item| &item.kind),
            )
        {
            *counts
                .entry(kind.to_string())
                .or_insert(0) += 1;
        }
        total = counts
            .values()
            .sum();
        if total >= max {
            break;
        }
    }

    // Remove items that were in this catalog before but weren't returned this run.
    //
    // Skipped when the source stopped on an unexpected failure: what was
    // imported is then only part of the catalog, and removing everything not
    // in it would drop members that merely sat on the pages that failed.
    if !completeness.is_complete() {
        warn!(
            catalog = media_id,
            imported = imported_ids.len(),
            "catalog import was incomplete, keeping existing catalog members"
        );
    } else if collection_id != Uuid::nil() && !imported_ids.is_empty() {
        let existing_members: Vec<Uuid> = sqlx::query_scalar(
            "SELECT right_media_id FROM media_relations WHERE left_media_id = ? AND role = 'catalog'",
        )
        .bind(collection_id)
        .fetch_all(&ctx.db)
        .await
        .unwrap_or_default();

        let stale: Vec<Uuid> = existing_members
            .into_iter()
            .filter(|id| !imported_ids.contains(id))
            .collect();

        if !stale.is_empty() {
            info!(
                catalog = media_id,
                count = stale.len(),
                "removing stale catalog members"
            );
            const STALE_CHUNK: usize = 900;
            for chunk in stale.chunks(STALE_CHUNK) {
                let mut qb = sqlx::QueryBuilder::new(
                    "DELETE FROM media_relations WHERE left_media_id = ",
                );
                qb.push_bind(collection_id);
                qb.push(" AND role = 'catalog' AND right_media_id IN (");
                let mut sep = qb.separated(", ");
                for id in chunk {
                    sep.push_bind(id);
                }
                qb.push(")");
                change = LibraryChange::Changed;
                if let Err(e) = qb
                    .build()
                    .execute(&ctx.db)
                    .await
                {
                    warn!(catalog = media_id, error = %e, "failed to remove stale catalog members");
                }
            }
        }
    }

    // The placeholder list follows the catalog like its members do: replaced by
    // a complete import, left alone by a partial one.
    if use_placeholders && completeness.is_complete() {
        match db::catalog_placeholders::replace(
            &ctx.db,
            collection_id,
            catalog_collection_id(&catalog.collection_id),
            &placeholders,
        )
        .await
        {
            Ok(changed) => change |= changed.into(),
            Err(e) => {
                change = LibraryChange::Changed;
                warn!(catalog = media_id, error = %e, "failed to record catalog placeholders");
            }
        }
    }

    if catalog.collection {
        match sync_catalog_collection(&ctx.db, catalog).await {
            Ok(synced) => change |= synced,
            Err(e) => {
                change = LibraryChange::Changed;
                warn!(catalog = media_id, error = %e, "failed to sync catalog collection");
            }
        }
    }

    if !new_counts.is_empty() {
        change = LibraryChange::Changed;
    }
    Ok(CatalogImport {
        counts,
        new_counts,
        change,
    })
}

/// Id of the manual collection that mirrors a catalog, derived from the
/// catalog's own membership id so it stays the same across refreshes.
pub fn catalog_collection_id(catalog_collection_id: &Uuid) -> Uuid {
    Uuid::new_v5(catalog_collection_id, b"manual-collection")
}

/// Keep the manual collection for `catalog` in sync with its catalog
/// membership: create it on first run (named after the catalog), then make its
/// items match the catalog's members in catalog order. An admin's own title,
/// image and settings are left alone. A collection the admin turned into a
/// smart collection is no longer touched.
pub async fn sync_catalog_collection(
    db: &sqlx::SqlitePool,
    catalog: &ResolvedCatalog,
) -> Result<LibraryChange> {
    let id = catalog_collection_id(&catalog.collection_id);
    let mut change = LibraryChange::Unchanged;
    match db::Media::get_by_id(db, &id).await? {
        Some(existing) => {
            if existing.kind != db::MediaKind::Collection
                || existing.collection_kind != Some(db::CollectionKind::Manual)
            {
                debug!(collection = %id, "catalog collection is no longer manual, not syncing");
                return Ok(LibraryChange::Unchanged);
            }
        }
        None => {
            let now = chrono::Utc::now().naive_utc();
            let mut collection = db::Media {
                id,
                kind: db::MediaKind::Collection,
                title: catalog
                    .name
                    .clone(),
                collection_kind: Some(db::CollectionKind::Manual),
                collection_media_kind: catalog
                    .collection_media_kind
                    .clone(),
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            collection
                .save(db)
                .await?;
            info!(collection = %id, catalog = %catalog.catalog_id, "created catalog collection");
            change = LibraryChange::Changed;
        }
    }

    let wanted: Vec<Uuid> = sqlx::query_scalar(
        "SELECT right_media_id FROM media_relations \
         WHERE left_media_id = ? AND role = 'catalog' ORDER BY weight ASC",
    )
    .bind(catalog.collection_id)
    .fetch_all(db)
    .await?;
    let current: Vec<Uuid> = db::MediaRelation::get_collection_items(db, &id)
        .await?
        .into_iter()
        .map(|r| r.right_media_id)
        .collect();
    if wanted != current {
        debug!(collection = %id, count = wanted.len(), "syncing catalog collection items");
        db::MediaRelation::replace_collection_items(db, &id, &wanted).await?;
        change = LibraryChange::Changed;
    }
    Ok(change)
}

/// Empty the manual collection kept in sync with an out-of-season catalog,
/// once its members are gone. Unlike `sync_catalog_collection` this never
/// creates the collection: a catalog that has not been in season yet has
/// nothing to hide.
pub async fn empty_catalog_collection(
    db: &sqlx::SqlitePool,
    catalog: &ResolvedCatalog,
) -> Result<LibraryChange> {
    let id = catalog_collection_id(&catalog.collection_id);
    if db::Media::get_by_id(db, &id)
        .await?
        .is_none()
    {
        return Ok(LibraryChange::Unchanged);
    }
    sync_catalog_collection(db, catalog).await
}

/// Every collection that has catalog members. Served by the partial index
/// `idx_media_relations_catalog`, so it reads the catalog rows only.
const CATALOG_COLLECTIONS_SQL: &str =
    "SELECT DISTINCT left_media_id FROM media_relations WHERE role = 'catalog'";

/// Delete rows from `media_relations` (role='catalog') whose left_media_id is in
/// `domain_collection_ids` (every catalog — enabled or disabled — belonging to the
/// addons this caller is responsible for) but not in `valid_collection_ids` (the
/// catalogs actually imported this run).
///
/// Scoping by `domain_collection_ids` is required because callers (e.g.
/// `RefreshLibraryTask` and `RefreshIptvTask`) each only import a subset of catalog
/// addons; without scoping, one task's cleanup pass would delete the other's
/// still-valid catalog memberships simply because they're absent from its own
/// partial `valid_collection_ids` set. There's no FK/column linking a collection's
/// synthetic id (`Uuid::new_v5(addon_id, local_catalog_id)`) back to its owning addon
/// in the DB, so the scope has to be computed by the caller and passed in.
pub async fn remove_stale_catalog_memberships(
    db: &sqlx::SqlitePool,
    valid_collection_ids: &HashSet<Uuid>,
    domain_collection_ids: &HashSet<Uuid>,
) -> LibraryChange {
    let existing: Vec<Uuid> = match sqlx::query_scalar(CATALOG_COLLECTIONS_SQL)
        .fetch_all(db)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            warn!(error = %e, "failed to fetch catalog memberships for cleanup");
            return LibraryChange::Unchanged;
        }
    };

    let stale: Vec<&Uuid> = existing
        .iter()
        .filter(|id| {
            domain_collection_ids.contains(*id) && !valid_collection_ids.contains(*id)
        })
        .collect();

    if stale.is_empty() {
        return LibraryChange::Unchanged;
    }

    info!(count = stale.len(), "removing stale catalog memberships");
    for collection_id in stale {
        if let Err(e) = sqlx::query(
            "DELETE FROM media_relations WHERE left_media_id = ? AND role = 'catalog'",
        )
        .bind(collection_id)
        .execute(db)
        .await
        {
            warn!(collection = %collection_id, error = %e, "failed to remove stale catalog membership");
        }
    }
    LibraryChange::Changed
}

/// Delete `Playlist` media whose addon catalog left `valid_collection_ids`.
/// Run BEFORE `remove_stale_catalog_memberships` — it needs the catalog
/// membership row to locate the orphans.
pub async fn prune_orphaned_playlists(
    db: &sqlx::SqlitePool,
    valid_collection_ids: &HashSet<Uuid>,
    domain_collection_ids: &HashSet<Uuid>,
) -> LibraryChange {
    let stale: Vec<Uuid> = domain_collection_ids
        .iter()
        .filter(|id| !valid_collection_ids.contains(*id))
        .copied()
        .collect();
    if stale.is_empty() {
        return LibraryChange::Unchanged;
    }

    const STALE_CHUNK: usize = 500;
    let mut orphan_ids: Vec<Uuid> = Vec::new();
    for chunk in stale.chunks(STALE_CHUNK) {
        let mut qb = sqlx::QueryBuilder::new(
            "SELECT DISTINCT m.id FROM media m \
             JOIN media_relations r ON r.right_media_id = m.id \
             WHERE r.role = 'catalog' AND m.kind = 'playlist' AND r.left_media_id IN (",
        );
        let mut sep = qb.separated(", ");
        for id in chunk {
            sep.push_bind(id);
        }
        qb.push(")");
        match qb
            .build_query_scalar::<Uuid>()
            .fetch_all(db)
            .await
        {
            Ok(v) => orphan_ids.extend(v),
            Err(e) => {
                warn!(error = %e, "failed to find orphaned playlists for cleanup");
                return LibraryChange::Unchanged;
            }
        }
    }
    if orphan_ids.is_empty() {
        return LibraryChange::Unchanged;
    }

    info!(count = orphan_ids.len(), "pruning orphaned addon playlists");
    for id in &orphan_ids {
        // Track memberships hang off `left_media_id` (no FK), so drop them
        // explicitly; the catalog membership (left = collection_id) is cleared
        // by remove_stale_catalog_memberships below.
        if let Err(e) = db::MediaRelation::delete_by_left_id(db, id).await {
            warn!(playlist = %id, error = %e, "failed to delete playlist relations");
        }
        if let Err(e) = db::Media::delete(db, id).await {
            warn!(playlist = %id, error = %e, "failed to delete playlist media");
        }
    }
    LibraryChange::Changed
}

pub async fn prune_stale_iptv_channels(db: &sqlx::SqlitePool, cutoff: NaiveDateTime) {
    let mut qb = sqlx::QueryBuilder::new(
        "DELETE FROM media WHERE kind = 'tv_channel' AND updated_at < ",
    );
    qb.push_bind(cutoff);

    match qb
        .build()
        .execute(db)
        .await
    {
        Ok(res) if res.rows_affected() > 0 => {
            info!(count = res.rows_affected(), "pruned stale IPTV channels");
        }
        Ok(_) => {}
        Err(e) => warn!(error = %e, "failed to prune stale IPTV channels"),
    }
}

/// Extract `(addon_uuid_str, local_catalog_id)` from an addon-sourced `media_id`.
/// Returns `None` for legacy catalog IDs that don't start with `addon:`.
pub fn catalog_membership(media_id: &str) -> Option<(&str, &str)> {
    let rest = media_id.strip_prefix("addon:")?;
    rest.split_once(':')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn catalog_matches_external_ids_before_partitioning_and_membership() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let addon_id = Uuid::new_v4();
        let collection_id = Uuid::new_v5(&addon_id, b"test");
        let catalog = ResolvedCatalog {
            provider_catalog_id: "test".into(),
            catalog_id: format!("addon:{addon_id}:test"),
            collection_id,
            name: "Test".into(),
            media_kind: Some(db::MediaKind::Series),
            collection_media_kind: None,
            enabled: true,
            max_items: None,
            tags: vec![],
            collection: false,
            window: None,
        };
        let mut collection = db::Media {
            id: collection_id,
            kind: db::MediaKind::Collection,
            title: "Test".into(),
            ..Default::default()
        };
        collection
            .save(&ctx.db)
            .await
            .unwrap();
        let imdb = db::NonEmptyString::try_new("tt446201".to_string()).unwrap();
        let stored_id =
            crate::common::stable_media_uuid(&db::MediaKind::Series, imdb.as_str());
        let mut stored = db::Media {
            id: stored_id,
            kind: db::MediaKind::Series,
            title: "Stored metadata".into(),
            external_ids: db::ExternalIds {
                imdb: Some(imdb.clone()),
                tmdb: Some(446201),
                tvdb: Some(446202),
                kitsu: Some(446203),
                custom_stremio_id: Some("custom:446201".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        stored
            .save(&ctx.db)
            .await
            .unwrap();
        let progress = ProgressReporter::new(Default::default());
        for external_ids in [
            db::ExternalIds {
                imdb: Some(imdb),
                ..Default::default()
            },
            db::ExternalIds {
                tmdb: Some(446201),
                ..Default::default()
            },
            db::ExternalIds {
                tvdb: Some(446202),
                ..Default::default()
            },
            db::ExternalIds {
                kitsu: Some(446203),
                ..Default::default()
            },
            db::ExternalIds {
                custom_stremio_id: Some("custom:446201".into()),
                ..Default::default()
            },
        ] {
            let stub_id = Uuid::new_v4();
            let stub = db::Media {
                id: stub_id,
                kind: db::MediaKind::Series,
                title: "Catalog stub".into(),
                external_ids,
                ..Default::default()
            };
            let CatalogImport {
                counts, new_counts, ..
            } = import_catalog_items(
                ctx,
                &catalog,
                &catalog.catalog_id,
                10,
                crate::addons::CatalogStream::complete(futures::stream::iter([stub])),
                &progress,
            )
            .await
            .unwrap();
            assert_eq!(counts.get(&db::MediaKind::Series.to_string()), Some(&1));
            assert!(
                new_counts.is_empty(),
                "existing content must skip metadata processing"
            );
            let members: Vec<(Uuid, i64)> = sqlx::query_as("SELECT right_media_id, weight FROM media_relations WHERE left_media_id = ? AND role = 'catalog'")
                .bind(collection_id).fetch_all(&ctx.db).await.unwrap();
            assert_eq!(members, vec![(stored_id, 0)]);
            assert!(
                db::Media::get_by_id(&ctx.db, &stub_id)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                db::Media::get_by_id(&ctx.db, &stored_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .title,
                "Stored metadata"
            );
        }
        let fresh_id = Uuid::new_v4();
        let fresh = db::Media {
            id: fresh_id,
            kind: db::MediaKind::Series,
            title: "New series".into(),
            external_ids: db::ExternalIds {
                tmdb: Some(446204),
                ..Default::default()
            },
            ..Default::default()
        };
        let CatalogImport { new_counts, .. } = import_catalog_items(
            ctx,
            &catalog,
            &catalog.catalog_id,
            10,
            crate::addons::CatalogStream::complete(futures::stream::iter([fresh])),
            &progress,
        )
        .await
        .unwrap();
        assert_eq!(new_counts.get(&db::MediaKind::Series.to_string()), Some(&1));
        let members: Vec<Uuid> = sqlx::query_scalar("SELECT right_media_id FROM media_relations WHERE left_media_id = ? AND role = 'catalog'").bind(collection_id).fetch_all(&ctx.db).await.unwrap();
        assert_eq!(members, vec![fresh_id]);
    }

    /// Re-importing a catalog that returns the same items in the same order
    /// changes nothing; a new item, a dropped item or a new member does.
    #[tokio::test]
    async fn catalog_import_reports_whether_the_library_changed() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let addon_id = Uuid::new_v4();
        let collection_id = Uuid::new_v5(&addon_id, b"test");
        let catalog = ResolvedCatalog {
            provider_catalog_id: "test".into(),
            catalog_id: format!("addon:{addon_id}:test"),
            collection_id,
            name: "Test".into(),
            media_kind: Some(db::MediaKind::Series),
            collection_media_kind: None,
            enabled: true,
            max_items: None,
            tags: vec![],
            collection: false,
            window: None,
        };
        let imdb = db::NonEmptyString::try_new("tt446301".to_string()).unwrap();
        let mut stored = db::Media {
            id: crate::common::stable_media_uuid(&db::MediaKind::Series, imdb.as_str()),
            kind: db::MediaKind::Series,
            title: "Stored".into(),
            external_ids: db::ExternalIds {
                imdb: Some(imdb.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        stored
            .save(&ctx.db)
            .await
            .unwrap();
        let known = || db::Media {
            id: Uuid::new_v4(),
            kind: db::MediaKind::Series,
            title: "Catalog stub".into(),
            external_ids: db::ExternalIds {
                imdb: Some(imdb.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        let fresh = db::Media {
            id: Uuid::new_v4(),
            kind: db::MediaKind::Series,
            title: "New series".into(),
            external_ids: db::ExternalIds {
                tmdb: Some(446302),
                ..Default::default()
            },
            ..Default::default()
        };
        let progress = ProgressReporter::new(Default::default());
        let import = |items: Vec<db::Media>| {
            import_catalog_items(
                ctx,
                &catalog,
                &catalog.catalog_id,
                10,
                crate::addons::CatalogStream::complete(futures::stream::iter(items)),
                &progress,
            )
        };

        let first = import(vec![known()])
            .await
            .unwrap();
        assert_eq!(first.change, LibraryChange::Changed, "new member");
        let again = import(vec![known()])
            .await
            .unwrap();
        assert_eq!(again.change, LibraryChange::Unchanged, "same catalog");
        let added = import(vec![known(), fresh])
            .await
            .unwrap();
        assert!(
            !added
                .new_counts
                .is_empty()
        );
        assert_eq!(added.change, LibraryChange::Changed, "new item");
        let dropped = import(vec![known()])
            .await
            .unwrap();
        assert_eq!(dropped.change, LibraryChange::Changed, "dropped member");
    }

    /// A catalog stream that stopped on an unexpected failure only holds part of
    /// the catalog, so the members it didn't return must be kept. A complete
    /// stream that legitimately shrank still removes them.
    #[tokio::test]
    async fn incomplete_catalog_import_keeps_unseen_members() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let addon_id = Uuid::new_v4();
        let collection_id = Uuid::new_v5(&addon_id, b"test");
        let catalog = ResolvedCatalog {
            provider_catalog_id: "test".into(),
            catalog_id: format!("addon:{addon_id}:test"),
            collection_id,
            name: "Test".into(),
            media_kind: Some(db::MediaKind::Series),
            collection_media_kind: None,
            enabled: true,
            max_items: None,
            tags: vec![],
            collection: false,
            window: None,
        };
        db::Media {
            id: collection_id,
            kind: db::MediaKind::Collection,
            title: "Test".into(),
            ..Default::default()
        }
        .save(&ctx.db)
        .await
        .unwrap();
        let series = |n: i64| db::Media {
            id: Uuid::new_v4(),
            kind: db::MediaKind::Series,
            title: format!("Series {n}"),
            external_ids: db::ExternalIds {
                tmdb: Some(n),
                ..Default::default()
            },
            ..Default::default()
        };
        let progress = ProgressReporter::new(Default::default());
        let members = || async {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT right_media_id FROM media_relations WHERE left_media_id = ? AND role = 'catalog'",
            )
            .bind(collection_id)
            .fetch_all(&ctx.db)
            .await
            .unwrap()
            .len()
        };
        let import = |items: Vec<db::Media>, incomplete: bool| {
            let completeness = crate::addons::CatalogCompleteness::default();
            if incomplete {
                completeness.mark_incomplete();
            }
            let stream = crate::addons::CatalogStream::new(
                Box::pin(futures::stream::iter(items)),
                completeness,
            );
            let (catalog, progress) = (&catalog, &progress);
            async move {
                import_catalog_items(
                    ctx,
                    catalog,
                    &catalog.catalog_id,
                    100,
                    stream,
                    progress,
                )
                .await
                .unwrap();
            }
        };

        import(
            (1..=4)
                .map(series)
                .collect(),
            false,
        )
        .await;
        assert_eq!(members().await, 4);

        // Only the first page came back before a failure.
        import(
            (1..=2)
                .map(series)
                .collect(),
            true,
        )
        .await;
        assert_eq!(
            members().await,
            4,
            "an incomplete run must not remove members"
        );

        // A later complete run that really is smaller does remove them.
        import(
            (1..=2)
                .map(series)
                .collect(),
            false,
        )
        .await;
        assert_eq!(members().await, 2);
    }

    /// Local music emits an artist, its albums and their tracks in one chunk.
    /// `process_meta_batch` runs items concurrently, so children must be saved
    /// after their parents or the parent foreign key rejects them.
    #[tokio::test]
    async fn catalog_import_saves_music_parents_before_children() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let addon_id = Uuid::new_v4();
        let collection_id = Uuid::new_v5(&addon_id, b"music");
        let catalog = ResolvedCatalog {
            provider_catalog_id: "music".into(),
            catalog_id: format!("addon:{addon_id}:music"),
            collection_id,
            name: "Music".into(),
            media_kind: Some(db::MediaKind::Track),
            collection_media_kind: None,
            enabled: true,
            max_items: None,
            tags: vec![],
            collection: false,
            window: None,
        };
        let mut collection = db::Media {
            id: collection_id,
            kind: db::MediaKind::Collection,
            title: "Music".into(),
            ..Default::default()
        };
        collection
            .save(&ctx.db)
            .await
            .unwrap();

        let custom = |key: &str| db::ExternalIds {
            custom_stremio_id: Some(key.to_string()),
            ..Default::default()
        };
        let artist = db::Media {
            id: Uuid::new_v4(),
            kind: db::MediaKind::Artist,
            title: "Artist".into(),
            external_ids: custom("test:artist"),
            ..Default::default()
        };
        let albums: Vec<db::Media> = (0..3)
            .map(|i| db::Media {
                id: Uuid::new_v4(),
                kind: db::MediaKind::Album,
                title: format!("Album {i}"),
                parent_id: Some(artist.id),
                grandparent_id: Some(artist.id),
                external_ids: custom(&format!("test:album:{i}")),
                ..Default::default()
            })
            .collect();
        let tracks: Vec<db::Media> = albums
            .iter()
            .flat_map(|album| {
                (0..3).map(move |i| db::Media {
                    id: Uuid::new_v4(),
                    kind: db::MediaKind::Track,
                    title: format!("{} Track {i}", album.title),
                    parent_id: Some(album.id),
                    grandparent_id: album.parent_id,
                    external_ids: custom(&format!("test:track:{}:{i}", album.title)),
                    ..Default::default()
                })
            })
            .collect();
        // Children first on purpose: the import must not depend on stream order.
        let items: Vec<db::Media> = tracks
            .iter()
            .chain(albums.iter())
            .chain(std::iter::once(&artist))
            .cloned()
            .collect();

        let progress = ProgressReporter::new(Default::default());
        import_catalog_items(
            ctx,
            &catalog,
            &catalog.catalog_id,
            100,
            crate::addons::CatalogStream::complete(futures::stream::iter(items)),
            &progress,
        )
        .await
        .unwrap();

        let count = |kind: &'static str| {
            let db = ctx
                .db
                .clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM media WHERE CAST(kind AS TEXT) = ?",
                )
                .bind(kind)
                .fetch_one(&db)
                .await
                .unwrap()
            }
        };
        assert_eq!(count("artist").await, 1);
        assert_eq!(count("album").await, 3);
        assert_eq!(count("track").await, 9);
        let orphans: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media t WHERE CAST(t.kind AS TEXT) = 'track' \
             AND (t.parent_id IS NULL OR NOT EXISTS (SELECT 1 FROM media a WHERE a.id = t.parent_id))",
        )
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert_eq!(orphans, 0, "every track must link to a saved album");
    }

    /// Listing the collections that have catalog members runs on every catalog
    /// import. Without an index on the role it walked all of uniq_media_relation:
    /// 11-24 s on a 3.5M-row media_relations to return 56 collection ids.
    #[tokio::test]
    async fn catalog_collections_lookup_reads_only_catalog_rows() {
        use sqlx::Row;

        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        // Check the plan both without statistics and with statistics shaped
        // like a large library, where catalog rows are a tiny share.
        for stats in [false, true] {
            if stats {
                sqlx::query("ANALYZE")
                    .execute(&db)
                    .await
                    .unwrap();
                sqlx::query("DELETE FROM sqlite_stat1 WHERE tbl = 'media_relations'")
                    .execute(&db)
                    .await
                    .unwrap();
                for (idx, stat) in [
                    ("idx_media_relations_catalog", "23000 411 1"),
                    ("idx_media_relations_right_left", "3493000 1 1"),
                    ("uniq_media_relation", "3493000 61281 1 1"),
                    ("sqlite_autoindex_media_relations_1", "3493000 1"),
                ] {
                    sqlx::query(
                        "INSERT INTO sqlite_stat1 (tbl, idx, stat) VALUES ('media_relations', ?, ?)",
                    )
                    .bind(idx)
                    .bind(stat)
                    .execute(&db)
                    .await
                    .unwrap();
                }
                sqlx::query("ANALYZE sqlite_schema")
                    .execute(&db)
                    .await
                    .unwrap();
            }
            let plan =
                sqlx::query(&format!("EXPLAIN QUERY PLAN {CATALOG_COLLECTIONS_SQL}"))
                    .fetch_all(&db)
                    .await
                    .unwrap()
                    .iter()
                    .map(|r| r.get::<String, _>(3))
                    .collect::<Vec<_>>()
                    .join(" | ");
            assert!(
                plan.contains("USING COVERING INDEX idx_media_relations_catalog"),
                "catalog lookup must read the catalog index (stats: {stats}); plan: {plan}"
            );
            assert!(
                !plan.contains("uniq_media_relation"),
                "catalog lookup must not walk every relation (stats: {stats}); plan: {plan}"
            );
        }
    }

    async fn set_catalog_members(
        db: &sqlx::SqlitePool,
        catalog_id: Uuid,
        members: &[Uuid],
    ) {
        sqlx::query(
            "DELETE FROM media_relations WHERE left_media_id = ? AND role = 'catalog'",
        )
        .bind(catalog_id)
        .execute(db)
        .await
        .unwrap();
        for (weight, member) in members
            .iter()
            .enumerate()
        {
            sqlx::query(
                "INSERT INTO media_relations (relation_id, left_media_id, right_media_id, role, weight) \
                 VALUES (?, ?, ?, 'catalog', ?)",
            )
            .bind(Uuid::new_v5(&catalog_id, member.as_bytes()))
            .bind(catalog_id)
            .bind(member)
            .bind(weight as i64)
            .execute(db)
            .await
            .unwrap();
        }
    }

    async fn collection_members(db: &sqlx::SqlitePool, id: &Uuid) -> Vec<Uuid> {
        db::MediaRelation::get_collection_items(db, id)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.right_media_id)
            .collect()
    }

    /// A catalog marked as a collection gets a manual collection with the
    /// catalog's items in catalog order, and later refreshes follow the
    /// catalog's new order and members without touching the admin's title.
    #[tokio::test]
    async fn catalog_collection_follows_catalog_items_and_order() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let addon_id = Uuid::new_v4();
        let catalog = ResolvedCatalog {
            provider_catalog_id: "top".into(),
            catalog_id: format!("addon:{addon_id}:top"),
            collection_id: Uuid::new_v5(&addon_id, b"top"),
            name: "Top 500".into(),
            media_kind: Some(db::MediaKind::Movie),
            collection_media_kind: Some(db::CollectionMediaKind::Movie),
            enabled: true,
            max_items: None,
            tags: vec![],
            collection: true,
            window: None,
        };
        let mut movies = Vec::new();
        for (n, title) in ["First", "Second", "Third", "Fourth"]
            .into_iter()
            .enumerate()
        {
            let mut movie = db::Media {
                kind: db::MediaKind::Movie,
                title: title.into(),
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new(format!("tt925000{n}")).ok(),
                    ..Default::default()
                },
                ..Default::default()
            };
            movie
                .save(&db)
                .await
                .unwrap();
            movies.push(movie.id);
        }
        let [a, b, c, d] = movies[..] else {
            unreachable!()
        };

        set_catalog_members(&db, catalog.collection_id, &[c, a, b]).await;
        sync_catalog_collection(&db, &catalog)
            .await
            .unwrap();
        let id = catalog_collection_id(&catalog.collection_id);
        let mut collection = db::Media::get_by_id(&db, &id)
            .await
            .unwrap()
            .expect("catalog collection is created");
        assert_eq!(collection.title, "Top 500");
        assert_eq!(collection.kind, db::MediaKind::Collection);
        assert_eq!(collection.collection_kind, Some(db::CollectionKind::Manual));
        assert_eq!(collection_members(&db, &id).await, vec![c, a, b]);

        collection.title = "Renamed by admin".into();
        collection
            .save(&db)
            .await
            .unwrap();
        set_catalog_members(&db, catalog.collection_id, &[a, d, c]).await;
        sync_catalog_collection(&db, &catalog)
            .await
            .unwrap();
        assert_eq!(collection_members(&db, &id).await, vec![a, d, c]);
        let collection = db::Media::get_by_id(&db, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(collection.title, "Renamed by admin");
    }

    /// A catalog collection the admin turned into a smart collection is left alone.
    #[tokio::test]
    async fn catalog_collection_leaves_a_smart_collection_alone() {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        let addon_id = Uuid::new_v4();
        let catalog = ResolvedCatalog {
            provider_catalog_id: "top".into(),
            catalog_id: format!("addon:{addon_id}:top"),
            collection_id: Uuid::new_v5(&addon_id, b"top"),
            name: "Top".into(),
            media_kind: Some(db::MediaKind::Movie),
            collection_media_kind: Some(db::CollectionMediaKind::Movie),
            enabled: true,
            max_items: None,
            tags: vec![],
            collection: true,
            window: None,
        };
        let mut movie = db::Media {
            kind: db::MediaKind::Movie,
            title: "Movie".into(),
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt9250100".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        movie
            .save(&db)
            .await
            .unwrap();
        let id = catalog_collection_id(&catalog.collection_id);
        let mut smart = db::Media {
            id,
            kind: db::MediaKind::Collection,
            title: "Top".into(),
            collection_kind: Some(db::CollectionKind::Smart),
            ..Default::default()
        };
        smart
            .save(&db)
            .await
            .unwrap();
        set_catalog_members(&db, catalog.collection_id, &[movie.id]).await;
        sync_catalog_collection(&db, &catalog)
            .await
            .unwrap();
        assert!(
            collection_members(&db, &id)
                .await
                .is_empty()
        );
    }

    /// Every catalog import syncs its collection, not only the library
    /// refresh: an IPTV catalog goes through the same shared import.
    #[tokio::test]
    async fn catalog_import_syncs_the_catalog_collection() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let addon_id = Uuid::new_v4();
        let collection_id = Uuid::new_v5(&addon_id, b"live");
        let catalog = ResolvedCatalog {
            provider_catalog_id: "live".into(),
            catalog_id: format!("addon:{addon_id}:live"),
            collection_id,
            name: "Live".into(),
            media_kind: Some(db::MediaKind::TvChannel),
            collection_media_kind: None,
            enabled: true,
            max_items: None,
            tags: vec![],
            collection: true,
            window: None,
        };
        db::Media {
            id: collection_id,
            kind: db::MediaKind::Collection,
            title: "Live".into(),
            ..Default::default()
        }
        .save(&ctx.db)
        .await
        .unwrap();
        let channels: Vec<db::Media> = (0..3)
            .map(|n| db::Media {
                id: Uuid::new_v5(&addon_id, format!("http://stream/{n}").as_bytes()),
                kind: db::MediaKind::TvChannel,
                title: format!("Channel {n}"),
                external_ids: db::ExternalIds {
                    iptv_source_id: Some("source".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .collect();
        let ids: Vec<Uuid> = channels
            .iter()
            .map(|c| c.id)
            .collect();

        let progress = ProgressReporter::new(Default::default());
        import_catalog_items(
            ctx,
            &catalog,
            &catalog.catalog_id,
            100,
            crate::addons::CatalogStream::complete(futures::stream::iter(channels)),
            &progress,
        )
        .await
        .unwrap();

        let id = catalog_collection_id(&collection_id);
        let collection = db::Media::get_by_id(&ctx.db, &id)
            .await
            .unwrap()
            .expect("the import creates the catalog collection");
        assert_eq!(collection.collection_kind, Some(db::CollectionKind::Manual));
        assert_eq!(collection_members(&ctx.db, &id).await, ids);
    }

    /// With `catalog_placeholders` on, a catalog import stores no media row for
    /// a movie or series the library doesn't hold: it keeps their place in the
    /// catalog instead, replaced by the next complete import and kept by a
    /// partial one. Held titles stay members.
    #[tokio::test]
    async fn catalog_import_keeps_placeholders_instead_of_new_titles() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let mut config = db::Settings::get_config_or_default(&ctx.db).await;
        config.catalog_placeholders = true;
        db::Settings::set_config(&ctx.db, &config)
            .await
            .unwrap();
        let addon_id = Uuid::new_v4();
        let collection_id = Uuid::new_v5(&addon_id, b"top");
        let catalog = ResolvedCatalog {
            provider_catalog_id: "top".into(),
            catalog_id: format!("addon:{addon_id}:top"),
            collection_id,
            name: "Top".into(),
            media_kind: Some(db::MediaKind::Movie),
            collection_media_kind: Some(db::CollectionMediaKind::Movie),
            enabled: true,
            max_items: None,
            tags: vec![],
            collection: false,
            window: None,
        };
        let movie = |n: i64| db::Media {
            id: Uuid::new_v4(),
            kind: db::MediaKind::Movie,
            title: format!("Movie {n}"),
            external_ids: db::ExternalIds {
                tmdb: Some(9_400_000 + n),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut held = movie(1);
        held.save(&ctx.db)
            .await
            .unwrap();
        let progress = ProgressReporter::new(Default::default());
        let import = |items: Vec<db::Media>, complete: bool| {
            let progress = &progress;
            let catalog = &catalog;
            async move {
                let completeness = crate::addons::CatalogCompleteness::default();
                if !complete {
                    completeness.mark_incomplete();
                }
                import_catalog_items(
                    ctx,
                    catalog,
                    &catalog.catalog_id,
                    100,
                    crate::addons::CatalogStream::new(
                        Box::pin(futures::stream::iter(items)),
                        completeness,
                    ),
                    progress,
                )
                .await
                .unwrap()
            }
        };
        let placeholders = || async {
            db::catalog_placeholders::list(&ctx.db, collection_id)
                .await
                .unwrap()
                .into_iter()
                .map(|(position, m)| (position, m.title))
                .collect::<Vec<_>>()
        };
        let rows = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM media WHERE kind = 'movie'",
            )
            .fetch_one(&ctx.db)
            .await
            .unwrap()
        };

        let items = vec![movie(0), movie(1), movie(2)];
        let first = import(items.clone(), true).await;
        assert_eq!(
            first
                .counts
                .get("movie"),
            Some(&3)
        );
        assert_eq!(rows().await, 1, "no row for the new titles");
        assert_eq!(
            placeholders().await,
            vec![(0, "Movie 0".to_string()), (2, "Movie 2".to_string())]
        );
        let members: Vec<Uuid> = sqlx::query_scalar(
            "SELECT right_media_id FROM media_relations WHERE left_media_id = ? AND role = 'catalog'",
        )
        .bind(collection_id)
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        assert_eq!(members, vec![held.id]);

        // The same catalog again changes nothing.
        let again = import(items, true).await;
        assert!(
            !again
                .change
                .is_changed()
        );

        // A partial import leaves the list; a complete one replaces it.
        import(vec![movie(1), movie(3)], false).await;
        assert_eq!(
            placeholders()
                .await
                .len(),
            2
        );
        import(vec![movie(3), movie(1)], true).await;
        assert_eq!(placeholders().await, vec![(0, "Movie 3".to_string())]);
        assert_eq!(rows().await, 1);
    }

    #[test]
    fn catalog_state_without_collection_flag_defaults_to_off() {
        let state: crate::addons::CatalogState =
            serde_json::from_str(r#"{"enabled":true,"max_items":null}"#).unwrap();
        assert!(!state.collection);
    }
}
