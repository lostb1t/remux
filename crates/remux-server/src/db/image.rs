use std::{collections::HashMap, str::FromStr};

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

/// A single image row from `media_images`.
#[derive(Debug, Clone, Default, sqlx::FromRow, Serialize, Deserialize)]
pub struct MediaImage {
    pub id: Uuid,
    pub media_id: Uuid,
    pub image_type: String,
    pub image_index: i64,
    pub path: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    /// See [`Self::valid_days_of`].
    #[serde(default)]
    pub valid_days: Option<i64>,
}

const DAY_SECS: u64 = 24 * 60 * 60;

impl MediaImage {
    /// The tag clients get for this image, and cache it under: its id, with for
    /// a web image the number of the period it is in as the last 4 bytes. Some
    /// clients (Infuse) keep an image for as long as its tag stays the same,
    /// while a provider can redraw it behind the same address. The period's
    /// number goes up by itself when the time the provider gave is over, so
    /// nothing has to be stored or checked for that. It is 0 for an image that
    /// doesn't change. Always a valid UUID: many clients accept nothing else.
    pub fn tag(&self) -> Uuid {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.tag_at(now)
    }

    fn tag_at(&self, now_secs: u64) -> Uuid {
        if !self
            .path
            .starts_with("http")
        {
            return self.id;
        }
        let period = match self.valid_days {
            Some(days) => {
                let length = days.max(1) as u64 * DAY_SECS;
                // Each image at its own time of day, so that clients don't load
                // them all again at once.
                let offset = self
                    .id
                    .as_u128()
                    % u128::from(length);
                (now_secs + offset as u64) / length
            }
            None => 0,
        };
        Self::with_ending(self.id, period as u32)
    }

    /// `id` with `ending` as its last 4 bytes.
    fn with_ending(id: Uuid, ending: u32) -> Uuid {
        Uuid::from_u128(id.as_u128() & !u128::from(u32::MAX) | u128::from(ending))
    }

    /// Whether `tag` is this image's [`Self::tag`], in any period.
    pub fn has_tag(&self, tag: Uuid) -> bool {
        Self::with_ending(self.id, 0) == Self::with_ending(tag, 0)
    }

    /// What to remember of a provider's `Cache-Control`: in how many days the
    /// image can be another one, or `None` when it says a month or more, or
    /// nothing. Rounded up to whole days, so a provider that counts down to
    /// midnight gives the same answer all day.
    pub fn valid_days_of(cache_control: Option<&str>) -> Option<i64> {
        let max_age: u64 = cache_control?
            .split(',')
            .find_map(|part| {
                let (name, value) = part.split_once('=')?;
                name.trim()
                    .eq_ignore_ascii_case("max-age")
                    .then_some(value)
            })?
            .trim()
            .trim_matches('"')
            .parse()
            .ok()?;
        let days = max_age
            .div_ceil(DAY_SECS)
            .max(1);
        (days < 30).then_some(days as i64)
    }

    /// Stores [`Self::valid_days_of`] for image `id`.
    pub async fn set_valid_days(
        db: &SqlitePool,
        id: Uuid,
        valid_days: Option<i64>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE media_images SET valid_days = ? WHERE id = ?")
            .bind(valid_days)
            .bind(id)
            .execute(db)
            .await?;
        Ok(())
    }

    /// Get images for a single media item.
    pub async fn get_for_media(
        db: &SqlitePool,
        media_id: &Uuid,
    ) -> Result<MediaImages, sqlx::Error> {
        let rows = sqlx::query_as::<_, Self>(
            "SELECT id, media_id, image_type, image_index, path, width, height, valid_days \
             FROM media_images WHERE media_id = ? AND language IS NULL \
             ORDER BY image_type, image_index",
        )
        .bind(media_id)
        .fetch_all(db)
        .await?;
        Ok(MediaImages::from(rows))
    }

    /// The image with this [`Self::tag`], from any period and in whichever
    /// language it is for.
    pub async fn get_by_tag(
        db: &SqlitePool,
        tag: Uuid,
    ) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as::<_, Self>(
            "SELECT id, media_id, image_type, image_index, path, width, height, valid_days \
             FROM media_images WHERE id BETWEEN ? AND ?",
        )
        .bind(Self::with_ending(tag, 0))
        .bind(Self::with_ending(tag, u32::MAX))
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
                "SELECT id, media_id, image_type, image_index, path, width, height, valid_days \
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
                   valid_days = NULL \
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
                 DO UPDATE SET id = excluded.id, path = excluded.path, valid_days = NULL \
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
               width = excluded.width, height = excluded.height, valid_days = NULL",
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
                "SELECT id, media_id, image_type, image_index, path, width, height, valid_days, language \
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
                Option<i64>,
                String,
            )> = qb
                .build_query_as()
                .fetch_all(db)
                .await?;
            for (
                id,
                media_id,
                image_type,
                image_index,
                path,
                width,
                height,
                valid_days,
                tag,
            ) in rows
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
                    valid_days,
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

    #[test]
    fn a_tag_changes_when_the_time_of_its_image_is_over() {
        const DAY: u64 = 24 * 60 * 60;
        let image = |path: &str, valid_days| MediaImage {
            id: Uuid::new_v4(),
            path: path.into(),
            valid_days,
            ..Default::default()
        };
        let start = 1_800_000_000;
        for days in [1, 3] {
            let image = image("https://example.com/a.jpg", Some(days));
            let tags: Vec<Uuid> = (0..=days as u64 * 24 * 5)
                .map(|hour| image.tag_at(start + hour * 3600))
                .collect();
            let changes = tags
                .windows(2)
                .filter(|pair| pair[0] != pair[1])
                .count();
            assert_eq!(changes, 5, "every {days} days");
            assert!(
                tags.iter()
                    .all(|t| image.has_tag(*t) && t.get_version_num() == 4)
            );
        }
        for (path, valid_days) in [
            ("https://example.com/a.jpg", None),
            ("/data/meta/upload.jpg", None),
            ("/data/meta/upload.jpg", Some(1)),
        ] {
            let image = image(path, valid_days);
            let tag = image.tag_at(start);
            assert_eq!(tag, image.tag_at(start + 400 * DAY));
            assert!(image.has_tag(tag));
            assert!(!image.has_tag(Uuid::new_v4()));
        }
    }

    /// How long a picture is valid belongs to its address: a new one starts
    /// without, whichever way it is stored.
    #[tokio::test]
    async fn another_address_is_valid_for_as_long_as_its_own_provider_says() {
        let db = test_db().await;
        let mut movie = crate::db::Media {
            title: "Heat".into(),
            kind: crate::db::MediaKind::Movie,
            external_ids: crate::db::ExternalIds {
                tmdb: Some(949),
                ..Default::default()
            },
            ..Default::default()
        };
        movie.set_image(ImageKind::Primary, "https://a.example/1.jpg".into());
        movie
            .save(&db)
            .await
            .unwrap();
        let stored = async || {
            MediaImage::get_for_media(&db, &movie.id)
                .await
                .unwrap()
                .get(ImageKind::Primary)
                .cloned()
                .unwrap()
        };
        let learn = async || {
            let id = stored()
                .await
                .id;
            MediaImage::set_valid_days(&db, id, Some(1))
                .await
                .unwrap();
            assert_eq!(
                stored()
                    .await
                    .valid_days,
                Some(1)
            );
        };

        learn().await;
        let mut refreshed = movie.clone();
        refreshed.set_image(ImageKind::Primary, "https://b.example/2.jpg".into());
        crate::db::Media::upsert(&db, &[refreshed.clone()])
            .await
            .unwrap();
        assert_eq!(
            stored()
                .await
                .path,
            "https://b.example/2.jpg"
        );
        assert_eq!(
            stored()
                .await
                .valid_days,
            None
        );

        learn().await;
        refreshed.set_image(ImageKind::Primary, "https://c.example/3.jpg".into());
        MediaImage::sync_from_media(&db, movie.id, &refreshed.images)
            .await
            .unwrap();
        assert_eq!(
            stored()
                .await
                .path,
            "https://c.example/3.jpg"
        );
        assert_eq!(
            stored()
                .await
                .valid_days,
            None
        );
    }

    #[test]
    fn only_an_image_that_changes_within_a_month_gets_an_end() {
        for (cache_control, days) in [
            (Some("public, max-age=21600, stale-if-error=14400"), Some(1)),
            (Some("Max-Age=86400"), Some(1)),
            (Some("max-age=0"), Some(1)),
            (Some("s-maxage=60, max-age=90000"), Some(2)),
            (Some("public, max-age=31919000"), None),
            (Some("no-cache"), None),
            (Some("max-age=soon"), None),
            (None, None),
        ] {
            assert_eq!(
                MediaImage::valid_days_of(cache_control),
                days,
                "{cache_control:?}"
            );
        }
    }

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
                ..Default::default()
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
                    ..Default::default()
                }],
                backdrop: vec![MediaImage {
                    id: Uuid::new_v4(),
                    media_id: Uuid::nil(),
                    image_type: ImageKind::Backdrop.to_string(),
                    image_index: 0,
                    path: "/data/img/local-backdrop.jpg".into(),
                    width: None,
                    height: None,
                    ..Default::default()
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
