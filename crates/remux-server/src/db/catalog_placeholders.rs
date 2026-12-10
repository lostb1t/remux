//! The titles of a catalog that are not stored as media rows, kept when the
//! `catalog_placeholders` option is on. A row lists them next to the stored
//! members, and opening one imports it.

use std::str::FromStr;

use anyhow::Result;
use chrono::NaiveDateTime;
use sqlx::SqlitePool;
use uuid::Uuid;

use super::{ExternalIds, ImageKind, Media, MediaKind};

type Row = (
    i64,
    Uuid,
    String,
    String,
    Option<NaiveDateTime>,
    String,
    Option<String>,
);

const COLUMNS: &str =
    "position, media_id, kind, title, released_at, external_ids, poster";

/// A title of a catalog that is not stored, as it is listed: the stable id and
/// the same fields a remote search result carries.
fn placeholder(row: Row) -> Option<(i64, Media)> {
    let (position, id, kind, title, released_at, external_ids, poster) = row;
    let mut media = Media {
        id,
        kind: MediaKind::from_str(&kind).ok()?,
        title,
        released_at,
        external_ids: serde_json::from_str::<ExternalIds>(&external_ids).ok()?,
        ..Default::default()
    };
    if let Some(url) = poster {
        media.set_image(ImageKind::Primary, url);
    }
    Some((position, media))
}

/// Replaces the placeholders of `catalog_id`, whose manual collection is
/// `mirror_id`, with `items` and their positions in the catalog. Returns
/// whether that changed the list.
pub async fn replace(
    db: &SqlitePool,
    catalog_id: Uuid,
    mirror_id: Uuid,
    items: &[(i64, Media)],
) -> Result<bool> {
    let current: Vec<(i64, Uuid)> = sqlx::query_as(
        "SELECT position, media_id FROM catalog_placeholders \
         WHERE catalog_id = ? ORDER BY position",
    )
    .bind(catalog_id)
    .fetch_all(db)
    .await?;
    let wanted: Vec<(i64, Uuid)> = items
        .iter()
        .map(|(position, m)| (*position, m.id))
        .collect();
    if current == wanted {
        return Ok(false);
    }
    let mut tx = db
        .begin()
        .await?;
    sqlx::query("DELETE FROM catalog_placeholders WHERE catalog_id = ?")
        .bind(catalog_id)
        .execute(&mut *tx)
        .await?;
    for (position, m) in items {
        sqlx::query(
            "INSERT OR REPLACE INTO catalog_placeholders \
             (catalog_id, position, mirror_id, media_id, kind, title, released_at, external_ids, poster) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(catalog_id)
        .bind(position)
        .bind(mirror_id)
        .bind(m.id)
        .bind(
            m.kind
                .to_string(),
        )
        .bind(&m.title)
        .bind(m.released_at)
        .bind(serde_json::to_string(&m.external_ids)?)
        .bind(
            m.images
                .primary
                .first()
                .map(|i| i.path.clone()),
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit()
        .await?;
    Ok(true)
}

/// The placeholders of a catalog, by the catalog's id or its manual
/// collection's, in catalog order.
pub async fn list(db: &SqlitePool, list_id: Uuid) -> Result<Vec<(i64, Media)>> {
    let rows: Vec<Row> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM catalog_placeholders \
         WHERE catalog_id = ?1 OR mirror_id = ?1 ORDER BY position"
    ))
    .bind(list_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(placeholder)
        .collect())
}

/// A placeholder by its id, from any catalog, for opening one the memory
/// no longer holds.
pub async fn find(db: &SqlitePool, id: Uuid) -> Result<Option<Media>> {
    let row: Option<Row> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM catalog_placeholders WHERE media_id = ? LIMIT 1"
    ))
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row
        .and_then(placeholder)
        .map(|(_, m)| m))
}
