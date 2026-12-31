use std::{collections::HashMap, str::FromStr};

use chrono::{NaiveDateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use uuid::Uuid;

/// The four image types stored in `media_images`.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case", ascii_case_insensitive)]
pub enum ImageKind {
    Primary,
    Backdrop,
    Logo,
    Thumb,
}

/// Name of the folder (under `{data_dir}/meta`) holding addon copies of local
/// sidecar artwork. Unlike user uploads, images stored there are replaced by
/// `MediaImage::sync_from_media`.
pub const LOCAL_ART_DIR: &str = "local-art";

/// A picture is checked this much before its time is over: runs of the task are
/// a day apart, and one that is due a minute after a run would wait for another.
const CHECK_EARLY: TimeDelta = TimeDelta::hours(4);
/// Nor more often than this.
const CHECK_AGAIN_AFTER: TimeDelta = TimeDelta::hours(20);
/// Nor later than this, whatever its provider says.
const CHECK_AGAIN_WITHIN: TimeDelta = TimeDelta::days(365);

/// What a provider answered about one of its pictures.
#[derive(Debug, Clone, Default)]
pub struct SeenImage {
    /// Fingerprint of the picture, or `None` when it has not changed.
    pub content: Option<String>,
    pub etag: Option<String>,
    /// How long the provider says it stays the same.
    pub fresh_for: TimeDelta,
}

/// A web picture to ask its provider about.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DueImage {
    pub id: Uuid,
    pub path: String,
    pub etag: Option<String>,
}

/// A single image row from `media_images`.
#[derive(Debug, Clone, sqlx::FromRow, Serialize, Deserialize)]
pub struct MediaImage {
    pub id: Uuid,
    pub media_id: Uuid,
    pub image_type: String,
    pub image_index: i64,
    pub path: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

impl MediaImage {
    /// Get images for a single media item.
    pub async fn get_for_media(
        db: &SqlitePool,
        media_id: &Uuid,
    ) -> Result<MediaImages, sqlx::Error> {
        let rows = sqlx::query_as::<_, Self>(
            "SELECT id, media_id, image_type, image_index, path, width, height \
             FROM media_images WHERE media_id = ? AND language IS NULL \
             ORDER BY image_type, image_index",
        )
        .bind(media_id)
        .fetch_all(db)
        .await?;
        Ok(MediaImages::from(rows))
    }

    /// The image with this id, which is also its tag in item responses, in
    /// whichever language it is for.
    pub async fn get_by_id(
        db: &SqlitePool,
        id: &Uuid,
    ) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as::<_, Self>(
            "SELECT id, media_id, image_type, image_index, path, width, height \
             FROM media_images WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(db)
        .await
    }

    /// Batch-load images for a set of media IDs.
    pub async fn get_for_media_ids(
        db: &SqlitePool,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, MediaImages>, sqlx::Error> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut rows = Vec::new();
        for chunk in ids.chunks(super::media::SQLITE_VAR_LIMIT) {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT id, media_id, image_type, image_index, path, width, height \
                 FROM media_images WHERE language IS NULL AND media_id IN (",
            );
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id);
            }
            qb.push(") ORDER BY media_id, image_type, image_index");
            rows.extend(
                qb.build_query_as::<Self>()
                    .fetch_all(db)
                    .await?,
            );
        }
        let mut flat: HashMap<Uuid, Vec<Self>> = HashMap::new();
        for row in rows {
            flat.entry(row.media_id)
                .or_default()
                .push(row);
        }
        Ok(flat
            .into_iter()
            .map(|(k, v)| (k, MediaImages::from(v)))
            .collect())
    }

    /// Persist addon-sourced images. Replaces an existing row only when the
    /// stored path is a provider URL (starts with "http") or a copy of local
    /// sidecar artwork (in `meta/local-art`), and the new path differs — so a
    /// higher-priority addon's artwork wins on every refresh while user uploads
    /// and generated placeholders (other local paths) are never touched. The
    /// `id` is regenerated on replace so clients that cache by id pick up the
    /// new artwork.
    pub async fn sync_from_media(
        db: &SqlitePool,
        media_id: Uuid,
        images: &MediaImages,
    ) -> Result<(), sqlx::Error> {
        for image in images.iter() {
            sqlx::query(
                "INSERT INTO media_images \
                 (id, media_id, image_type, image_index, path, width, height) \
                 VALUES (?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT (media_id, image_type, image_index) WHERE language IS NULL \
                 DO UPDATE SET \
                   id = excluded.id, \
                   path = excluded.path, \
                   width = excluded.width, \
                   height = excluded.height, \
                   content = NULL, etag = NULL, check_after = NULL \
                 WHERE (media_images.path LIKE 'http%' \
                        OR media_images.path LIKE ? OR media_images.path LIKE ?) \
                   AND media_images.path <> excluded.path",
            )
            .bind(Uuid::new_v4())
            .bind(media_id)
            .bind(&image.image_type)
            .bind(image.image_index)
            .bind(&image.path)
            .bind(image.width)
            .bind(image.height)
            .bind(format!("%/meta/{LOCAL_ART_DIR}/%"))
            .bind(format!("%\\meta\\{LOCAL_ART_DIR}\\%"))
            .execute(db)
            .await?;
        }
        Ok(())
    }

    /// Rotate the UUID `id` on all remote (`http...`) image rows for the
    /// given `media_ids` so explicit image/full refreshes bust client and
    /// server caches even when an addon returns the exact same remote URL.
    /// Local uploads (`path NOT LIKE 'http%'`) are never touched.
    pub async fn rotate_remote_ids(
        db: &SqlitePool,
        media_ids: &[Uuid],
    ) -> Result<u64, sqlx::Error> {
        if media_ids.is_empty() {
            return Ok(0);
        }
        let mut rotated = 0u64;
        let mut tx = db
            .begin()
            .await?;
        for chunk in media_ids.chunks(500) {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT id FROM media_images WHERE path LIKE 'http%' AND media_id IN (",
            );
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id);
            }
            qb.push(")");
            let row_ids: Vec<Uuid> = qb
                .build_query_scalar()
                .fetch_all(&mut *tx)
                .await?;
            for row_id in row_ids {
                let res = sqlx::query("UPDATE media_images SET id = ? WHERE id = ?")
                    .bind(Uuid::new_v4())
                    .bind(row_id)
                    .execute(&mut *tx)
                    .await?;
                rotated += res.rows_affected();
            }
        }
        tx.commit()
            .await?;
        Ok(rotated)
    }

    /// Remembers what the provider of web picture `id` has now, and gives the
    /// row a new id when that is another picture than before: clients keep one
    /// for as long as its id stays the same. Returns whether it did.
    ///
    /// Does nothing before the picture is due, so a provider that never sends
    /// the same bytes twice does not make clients load it again every time.
    pub async fn seen(
        db: &SqlitePool,
        id: Uuid,
        seen: &SeenImage,
    ) -> Result<bool, sqlx::Error> {
        let now = Utc::now().naive_utc();
        let row: Option<(Option<String>, Option<NaiveDateTime>)> = sqlx::query_as(
            "SELECT content, check_after FROM media_images \
             WHERE id = ? AND path LIKE 'http%'",
        )
        .bind(id)
        .fetch_optional(db)
        .await?;
        let Some((before, check_after)) = row else {
            return Ok(false);
        };
        if check_after.is_some_and(|due| due > now) {
            return Ok(false);
        }
        let changed = before.is_some()
            && seen
                .content
                .is_some()
            && before != seen.content;
        let done = sqlx::query(
            "UPDATE media_images SET id = ?1, content = COALESCE(?2, content), \
               etag = CASE WHEN ?2 IS NULL THEN COALESCE(?3, etag) ELSE ?3 END, \
               check_after = ?4 \
             WHERE id = ?5 AND content IS ?6",
        )
        .bind(if changed { Uuid::new_v4() } else { id })
        .bind(&seen.content)
        .bind(&seen.etag)
        .bind(
            now + (seen.fresh_for - CHECK_EARLY)
                .clamp(CHECK_AGAIN_AFTER, CHECK_AGAIN_WITHIN),
        )
        .bind(id)
        .bind(&before)
        .execute(db)
        .await?;
        Ok(changed && done.rows_affected() > 0)
    }

    /// Leaves web picture `id` for the next day, as its provider has none now.
    pub async fn check_later(db: &SqlitePool, id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE media_images SET check_after = ? WHERE id = ?")
            .bind(Utc::now().naive_utc() + CHECK_AGAIN_AFTER)
            .bind(id)
            .execute(db)
            .await?;
        Ok(())
    }

    /// The web pictures clients have loaded whose provider may have another now.
    pub async fn due_for_check(db: &SqlitePool) -> Result<Vec<DueImage>, sqlx::Error> {
        sqlx::query_as(
            "SELECT id, path, etag FROM media_images \
             WHERE check_after <= ? AND path LIKE 'http%'",
        )
        .bind(Utc::now().naive_utc())
        .fetch_all(db)
        .await
    }

    /// When the default `kind` image (index 0) was stored, if there is one.
    pub async fn created_at(
        db: &SqlitePool,
        media_id: Uuid,
        kind: ImageKind,
    ) -> Result<Option<chrono::NaiveDateTime>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT created_at FROM media_images \
             WHERE media_id = ? AND image_type = ? AND image_index = 0 \
               AND language IS NULL",
        )
        .bind(media_id)
        .bind(kind.to_string())
        .fetch_optional(db)
        .await
    }

    /// User-upload save: INSERT OR REPLACE with a fresh UUID (busts image cache).
    /// Provider images of `kind` in other languages are dropped so the upload
    /// shows for every reader without an upload of their own.
    pub async fn save(
        db: &SqlitePool,
        media_id: Uuid,
        kind: ImageKind,
        path: &str,
        width: Option<i64>,
        height: Option<i64>,
    ) -> Result<(), sqlx::Error> {
        Self::delete_translated(db, media_id, kind).await?;
        sqlx::query(
            "INSERT OR REPLACE INTO media_images \
             (id, media_id, image_type, image_index, path, width, height) \
             VALUES (?, ?, ?, 0, ?, ?, ?)",
        )
        .bind(Uuid::new_v4())
        .bind(media_id)
        .bind(kind.to_string())
        .bind(path)
        .bind(width)
        .bind(height)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Delete a single image type for a media item (index 0), keeping an
    /// admin's upload for a language.
    pub async fn delete_for_type(
        db: &SqlitePool,
        media_id: Uuid,
        kind: ImageKind,
    ) -> Result<(), sqlx::Error> {
        Self::delete_translated(db, media_id, kind).await?;
        sqlx::query(
            "DELETE FROM media_images \
             WHERE media_id = ? AND image_type = ? AND image_index = 0 \
               AND language IS NULL",
        )
        .bind(media_id)
        .bind(kind.to_string())
        .execute(db)
        .await?;
        Ok(())
    }

    /// Delete `kind`'s provider images and generated collection covers in
    /// every non-default language, so an admin's upload or removal applies to
    /// every reader. Images an admin uploaded for one language are kept.
    async fn delete_translated(
        db: &SqlitePool,
        media_id: Uuid,
        kind: ImageKind,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "DELETE FROM media_images \
             WHERE media_id = ? AND image_type = ? AND language IS NOT NULL \
               AND (path LIKE 'http%' OR path LIKE '%.generated.%')",
        )
        .bind(media_id)
        .bind(kind.to_string())
        .execute(db)
        .await?;
        Ok(())
    }

    /// Store provider images in non-default languages, as `(media id,
    /// language, kind, url)`. One for a kind whose default image is a local
    /// file (an upload) is skipped, so the upload shows in every language,
    /// and an admin's upload for that language is never replaced. As in
    /// [`Self::sync_from_media`], a changed URL gets a new id.
    pub async fn upsert_translated(
        db: &SqlitePool,
        rows: &[(Uuid, &str, ImageKind, &str)],
    ) -> Result<(), sqlx::Error> {
        for (media_id, language, kind, url) in rows {
            sqlx::query(
                "INSERT INTO media_images \
                 (id, media_id, image_type, image_index, path, language) \
                 SELECT ?1, ?2, ?3, 0, ?4, ?5 \
                 WHERE NOT EXISTS (SELECT 1 FROM media_images \
                   WHERE media_id = ?2 AND image_type = ?3 AND image_index = 0 \
                     AND language IS NULL AND path NOT LIKE 'http%') \
                 ON CONFLICT (media_id, image_type, image_index, language) \
                   WHERE language IS NOT NULL \
                 DO UPDATE SET id = excluded.id, path = excluded.path, \
                   content = NULL, etag = NULL, check_after = NULL \
                 WHERE media_images.path LIKE 'http%' \
                   AND media_images.path <> excluded.path",
            )
            .bind(Uuid::new_v4())
            .bind(media_id)
            .bind(kind.to_string())
            .bind(url)
            .bind(language)
            .execute(db)
            .await?;
        }
        Ok(())
    }

    /// Save an admin's upload of `kind` for readers of `language`, with a
    /// fresh id so clients drop the cached image. Provider refreshes keep it.
    pub async fn save_translated(
        db: &SqlitePool,
        media_id: Uuid,
        kind: ImageKind,
        language: &remux_sdks::remux::MetadataLanguage,
        path: &str,
        width: Option<i64>,
        height: Option<i64>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO media_images \
             (id, media_id, image_type, image_index, path, width, height, language) \
             VALUES (?, ?, ?, 0, ?, ?, ?, ?) \
             ON CONFLICT (media_id, image_type, image_index, language) \
               WHERE language IS NOT NULL \
             DO UPDATE SET id = excluded.id, path = excluded.path, \
               width = excluded.width, height = excluded.height, \
               content = NULL, etag = NULL, check_after = NULL",
        )
        .bind(Uuid::new_v4())
        .bind(media_id)
        .bind(kind.to_string())
        .bind(path)
        .bind(width)
        .bind(height)
        .bind(language.as_str())
        .execute(db)
        .await?;
        Ok(())
    }

    /// Delete `kind`'s image for readers of exactly `language`, returning
    /// its path. They see the default image until a refresh stores a
    /// provider one again.
    pub async fn delete_for_language(
        db: &SqlitePool,
        media_id: Uuid,
        kind: ImageKind,
        language: &remux_sdks::remux::MetadataLanguage,
    ) -> Result<Option<String>, sqlx::Error> {
        sqlx::query_scalar(
            "DELETE FROM media_images \
             WHERE media_id = ? AND image_type = ? AND image_index = 0 AND language = ? \
             RETURNING path",
        )
        .bind(media_id)
        .bind(kind.to_string())
        .bind(language.as_str())
        .fetch_optional(db)
        .await
    }

    /// Delete `kind`'s generated collection cover for readers of exactly
    /// `language`, returning its path. An admin's upload is kept.
    pub async fn delete_generated_for_language(
        db: &SqlitePool,
        media_id: Uuid,
        kind: ImageKind,
        language: &remux_sdks::remux::MetadataLanguage,
    ) -> Result<Option<String>, sqlx::Error> {
        sqlx::query_scalar(
            "DELETE FROM media_images \
             WHERE media_id = ? AND image_type = ? AND image_index = 0 AND language = ? \
               AND path LIKE '%.generated.%' \
             RETURNING path",
        )
        .bind(media_id)
        .bind(kind.to_string())
        .bind(language.as_str())
        .fetch_optional(db)
        .await
    }

    /// `kind` images in `language`'s fallback tags (`pt-br`, then `pt`) for
    /// each of `ids`, most specific first.
    pub async fn get_translated(
        db: &SqlitePool,
        ids: &[Uuid],
        language: &remux_sdks::remux::MetadataLanguage,
        kind: ImageKind,
    ) -> Result<HashMap<Uuid, Self>, sqlx::Error> {
        let mut out: HashMap<Uuid, (usize, Self)> = HashMap::new();
        let fallbacks = language.fallbacks();
        for chunk in ids.chunks(super::media::SQLITE_VAR_LIMIT - fallbacks.len() - 1) {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT id, media_id, image_type, image_index, path, width, height, language \
                 FROM media_images WHERE image_index = 0 AND image_type = ",
            );
            qb.push_bind(kind.to_string());
            qb.push(" AND language IN (");
            let mut sep = qb.separated(", ");
            for tag in &fallbacks {
                sep.push_bind(*tag);
            }
            qb.push(") AND media_id IN (");
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id);
            }
            qb.push(")");
            let rows: Vec<(
                Uuid,
                Uuid,
                String,
                i64,
                String,
                Option<i64>,
                Option<i64>,
                String,
            )> = qb
                .build_query_as()
                .fetch_all(db)
                .await?;
            for (id, media_id, image_type, image_index, path, width, height, tag) in
                rows
            {
                let rank = fallbacks
                    .iter()
                    .position(|f| *f == tag)
                    .unwrap_or(usize::MAX);
                let image = Self {
                    id,
                    media_id,
                    image_type,
                    image_index,
                    path,
                    width,
                    height,
                };
                match out.get(&media_id) {
                    Some((best, _)) if *best <= rank => {}
                    _ => {
                        out.insert(media_id, (rank, image));
                    }
                }
            }
        }
        Ok(out
            .into_iter()
            .map(|(id, (_, image))| (id, image))
            .collect())
    }
}

/// Typed image collection for a media item.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaImages {
    pub primary: Vec<MediaImage>,
    pub backdrop: Vec<MediaImage>,
    pub logo: Vec<MediaImage>,
    pub thumb: Vec<MediaImage>,
}

impl MediaImages {
    /// Return the first image of the given kind at index 0, if any.
    pub fn get(&self, kind: ImageKind) -> Option<&MediaImage> {
        let vec = match kind {
            ImageKind::Primary => &self.primary,
            ImageKind::Backdrop => &self.backdrop,
            ImageKind::Logo => &self.logo,
            ImageKind::Thumb => &self.thumb,
        };
        vec.iter()
            .find(|i| i.image_index == 0)
    }

    /// Return the path for the first image of the given kind at index 0.
    pub fn get_path(&self, kind: ImageKind) -> Option<&str> {
        self.get(kind)
            .map(|i| {
                i.path
                    .as_str()
            })
    }

    pub fn is_empty(&self) -> bool {
        self.primary
            .is_empty()
            && self
                .backdrop
                .is_empty()
            && self
                .logo
                .is_empty()
            && self
                .thumb
                .is_empty()
    }

    /// Iterate over all images across all types.
    pub fn iter(&self) -> impl Iterator<Item = &MediaImage> {
        self.primary
            .iter()
            .chain(
                self.backdrop
                    .iter(),
            )
            .chain(
                self.logo
                    .iter(),
            )
            .chain(
                self.thumb
                    .iter(),
            )
    }
}

impl IntoIterator for MediaImages {
    type Item = MediaImage;
    type IntoIter = std::vec::IntoIter<MediaImage>;

    fn into_iter(self) -> Self::IntoIter {
        let mut all = self.primary;
        all.extend(self.backdrop);
        all.extend(self.logo);
        all.extend(self.thumb);
        all.into_iter()
    }
}

impl From<Vec<MediaImage>> for MediaImages {
    fn from(images: Vec<MediaImage>) -> Self {
        let mut result = MediaImages::default();
        for img in images {
            match ImageKind::from_str(&img.image_type) {
                Ok(ImageKind::Primary) => result
                    .primary
                    .push(img),
                Ok(ImageKind::Backdrop) => result
                    .backdrop
                    .push(img),
                Ok(ImageKind::Logo) => result
                    .logo
                    .push(img),
                Ok(ImageKind::Thumb) => result
                    .thumb
                    .push(img),
                Err(_) => {}
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_db() -> SqlitePool {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        db
    }

    async fn insert_stub_media(db: &SqlitePool) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO media (id, title, kind, created_at, updated_at) \
             VALUES (?, 'stub', 'movie', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        )
        .bind(id)
        .execute(db)
        .await
        .unwrap();
        id
    }

    fn primary(path: &str) -> MediaImages {
        MediaImages {
            primary: vec![MediaImage {
                id: Uuid::new_v4(),
                media_id: Uuid::nil(),
                image_type: ImageKind::Primary.to_string(),
                image_index: 0,
                path: path.into(),
                width: None,
                height: None,
            }],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn provider_url_replaced_by_higher_priority_provider() {
        let db = test_db().await;
        let media_id = insert_stub_media(&db).await;

        // Insert initial provider image
        MediaImage::sync_from_media(&db, media_id, &primary("https://tmdb.org/a.jpg"))
            .await
            .unwrap();
        let before = MediaImage::get_for_media(&db, &media_id)
            .await
            .unwrap();
        let id_before = before
            .get(ImageKind::Primary)
            .unwrap()
            .id;

        // Higher-priority addon provides a different URL → must replace
        MediaImage::sync_from_media(
            &db,
            media_id,
            &primary("https://aio.example/a.jpg"),
        )
        .await
        .unwrap();
        let after = MediaImage::get_for_media(&db, &media_id)
            .await
            .unwrap();
        let img = after
            .get(ImageKind::Primary)
            .unwrap();
        assert_eq!(img.path, "https://aio.example/a.jpg");
        // id must change so clients bust their image cache
        assert_ne!(img.id, id_before);
    }

    #[tokio::test]
    async fn same_provider_url_not_updated() {
        let db = test_db().await;
        let media_id = insert_stub_media(&db).await;

        MediaImage::sync_from_media(&db, media_id, &primary("https://tmdb.org/a.jpg"))
            .await
            .unwrap();
        let id_first = MediaImage::get_for_media(&db, &media_id)
            .await
            .unwrap()
            .get(ImageKind::Primary)
            .unwrap()
            .id;

        // Same URL again → no update, id stays the same
        MediaImage::sync_from_media(&db, media_id, &primary("https://tmdb.org/a.jpg"))
            .await
            .unwrap();
        let id_second = MediaImage::get_for_media(&db, &media_id)
            .await
            .unwrap()
            .get(ImageKind::Primary)
            .unwrap()
            .id;

        assert_eq!(id_first, id_second);
    }

    #[tokio::test]
    async fn local_art_copy_is_replaced_but_an_upload_is_not() {
        let db = test_db().await;
        let media_id = insert_stub_media(&db).await;
        let art = |hash: &str| format!("/data/meta/{LOCAL_ART_DIR}/{hash}.jpg");

        MediaImage::sync_from_media(&db, media_id, &primary(&art("aa")))
            .await
            .unwrap();
        MediaImage::sync_from_media(&db, media_id, &primary(&art("bb")))
            .await
            .unwrap();
        let path = |db: SqlitePool| async move {
            MediaImage::get_for_media(&db, &media_id)
                .await
                .unwrap()
                .get(ImageKind::Primary)
                .unwrap()
                .path
                .clone()
        };
        assert_eq!(path(db.clone()).await, art("bb"));

        MediaImage::save(
            &db,
            media_id,
            ImageKind::Primary,
            "/data/meta/library/x/primary.jpg",
            None,
            None,
        )
        .await
        .unwrap();
        MediaImage::sync_from_media(&db, media_id, &primary(&art("cc")))
            .await
            .unwrap();
        assert_eq!(path(db).await, "/data/meta/library/x/primary.jpg");
    }

    #[tokio::test]
    async fn local_upload_not_overwritten_by_provider() {
        let db = test_db().await;
        let media_id = insert_stub_media(&db).await;

        // User uploads a local image
        MediaImage::save(
            &db,
            media_id,
            ImageKind::Primary,
            "/data/img/user.jpg",
            None,
            None,
        )
        .await
        .unwrap();

        // Provider sync must not overwrite it
        MediaImage::sync_from_media(
            &db,
            media_id,
            &primary("https://aio.example/a.jpg"),
        )
        .await
        .unwrap();

        let path = MediaImage::get_for_media(&db, &media_id)
            .await
            .unwrap()
            .get(ImageKind::Primary)
            .unwrap()
            .path
            .clone();
        assert_eq!(path, "/data/img/user.jpg");
    }

    #[tokio::test]
    async fn delete_for_type_keeps_language_upload() {
        let db = test_db().await;
        let media_id = insert_stub_media(&db).await;
        let pt: remux_sdks::remux::MetadataLanguage = "pt-br"
            .parse()
            .unwrap();
        let fr: remux_sdks::remux::MetadataLanguage = "fr"
            .parse()
            .unwrap();

        MediaImage::save(
            &db,
            media_id,
            ImageKind::Primary,
            "/data/img/user.jpg",
            None,
            None,
        )
        .await
        .unwrap();
        MediaImage::save_translated(
            &db,
            media_id,
            ImageKind::Primary,
            &pt,
            "/data/img/pt.jpg",
            None,
            None,
        )
        .await
        .unwrap();
        MediaImage::upsert_translated(
            &db,
            &[(
                media_id,
                "fr",
                ImageKind::Primary,
                "https://tmdb.org/fr.jpg",
            )],
        )
        .await
        .unwrap();

        MediaImage::delete_for_type(&db, media_id, ImageKind::Primary)
            .await
            .unwrap();

        assert!(
            MediaImage::get_for_media(&db, &media_id)
                .await
                .unwrap()
                .get(ImageKind::Primary)
                .is_none()
        );
        let kept =
            MediaImage::get_translated(&db, &[media_id], &pt, ImageKind::Primary)
                .await
                .unwrap();
        assert_eq!(kept[&media_id].path, "/data/img/pt.jpg");
        let dropped =
            MediaImage::get_translated(&db, &[media_id], &fr, ImageKind::Primary)
                .await
                .unwrap();
        assert!(dropped.is_empty());
    }

    #[tokio::test]
    async fn rotate_remote_ids_changes_remote_ids_only_and_keeps_local() {
        let db = test_db().await;
        let media_id = insert_stub_media(&db).await;

        MediaImage::sync_from_media(
            &db,
            media_id,
            &MediaImages {
                primary: vec![MediaImage {
                    id: Uuid::new_v4(),
                    media_id: Uuid::nil(),
                    image_type: ImageKind::Primary.to_string(),
                    image_index: 0,
                    path: "https://tmdb.org/poster.jpg".into(),
                    width: None,
                    height: None,
                }],
                backdrop: vec![MediaImage {
                    id: Uuid::new_v4(),
                    media_id: Uuid::nil(),
                    image_type: ImageKind::Backdrop.to_string(),
                    image_index: 0,
                    path: "/data/img/local-backdrop.jpg".into(),
                    width: None,
                    height: None,
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let before = MediaImage::get_for_media(&db, &media_id)
            .await
            .unwrap();
        let remote_id_before = before
            .get(ImageKind::Primary)
            .unwrap()
            .id;
        let local_id_before = before
            .get(ImageKind::Backdrop)
            .unwrap()
            .id;

        let rotated = MediaImage::rotate_remote_ids(&db, &[media_id])
            .await
            .unwrap();
        assert_eq!(rotated, 1);

        let after = MediaImage::get_for_media(&db, &media_id)
            .await
            .unwrap();
        let remote_after = after
            .get(ImageKind::Primary)
            .unwrap();
        let local_after = after
            .get(ImageKind::Backdrop)
            .unwrap();
        assert_eq!(remote_after.path, "https://tmdb.org/poster.jpg");
        assert_ne!(remote_after.id, remote_id_before);
        assert_eq!(local_after.id, local_id_before);
        assert_eq!(local_after.path, "/data/img/local-backdrop.jpg");
    }
}
