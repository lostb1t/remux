//! The videos a scan left out of the index, kept with the reason so the
//! dashboard can list them.

use std::collections::HashSet;

use anyhow::Result;
use remux_sdks::remux::SkippedFile;
use uuid::Uuid;

use crate::{AppContext, common};

/// Stores what a scan left out. A scan that did not read every folder says
/// nothing about the files in the others, so it only adds to the list.
pub(super) async fn store(
    ctx: &AppContext,
    addon_id: Uuid,
    skipped: &[SkippedFile],
    read_everything: bool,
) -> Result<()> {
    let mut tx = ctx
        .db
        .begin()
        .await?;
    if read_everything {
        sqlx::query("DELETE FROM opendal_skipped WHERE addon_id = ?")
            .bind(addon_id)
            .execute(&mut *tx)
            .await?;
    }
    for file in skipped {
        sqlx::query(
            "INSERT OR REPLACE INTO opendal_skipped (addon_id, path, reason) \
             VALUES (?, ?, ?)",
        )
        .bind(addon_id)
        .bind(&file.path)
        .bind(
            file.reason
                .as_ref(),
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit()
        .await?;
    Ok(())
}

/// The files `addon_id` left out and no file addon has: a movie and a series
/// addon can share a folder, and each leaves the other's files out.
pub(super) async fn list(ctx: &AppContext, addon_id: Uuid) -> Result<Vec<SkippedFile>> {
    let skipped: Vec<(String, String)> = sqlx::query_as(
        "SELECT path, reason FROM opendal_skipped WHERE addon_id = ? ORDER BY path",
    )
    .bind(addon_id)
    .fetch_all(&ctx.db)
    .await?;
    // By id, not by path: the row of a `.strm` file has its URL as the path.
    let indexed: HashSet<Uuid> = sqlx::query_scalar("SELECT id FROM opendal_files")
        .fetch_all(&ctx.db)
        .await?
        .into_iter()
        .collect();
    let addons: Vec<Uuid> =
        sqlx::query_scalar("SELECT DISTINCT addon_id FROM opendal_files")
            .fetch_all(&ctx.db)
            .await?;
    Ok(skipped
        .into_iter()
        .filter(|(path, _)| {
            !addons
                .iter()
                .any(|id| {
                    indexed.contains(&common::get_stable_uuid(format!("{id}:{path}")))
                })
        })
        .filter_map(|(path, reason)| {
            let reason = reason
                .parse()
                .ok()?;
            Some(SkippedFile { path, reason })
        })
        .collect())
}
