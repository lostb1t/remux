use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use remux_sdks::remux::MetadataLanguage;
use sqlx::SqlitePool;
use uuid::Uuid;

use super::{ImageKind, Media, MediaImage, NonEmptyString};

/// Where a `media_translations` row came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "TEXT", rename_all = "snake_case")]
pub enum TranslationSource {
    Provider,
    Manual,
}

/// Title and description for one media item in one non-default language.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MediaTranslation {
    pub media_id: Uuid,
    pub language: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub source: TranslationSource,
}

/// Provider text and Primary image in one non-default language, carried on
/// a fetched `Media` until `Media::upsert` writes it for that row.
#[derive(Debug, Clone, PartialEq)]
pub struct TranslatedText {
    pub language: MetadataLanguage,
    pub title: Option<String>,
    pub description: Option<String>,
    pub primary_image: Option<String>,
}

/// Languages to fetch and keep translations for: every language a user has
/// chosen, and its other code, minus the server default (stored on the media
/// row itself).
pub async fn active_metadata_languages(
    db: &SqlitePool,
    server_default: Option<&str>,
) -> Result<BTreeSet<MetadataLanguage>, sqlx::Error> {
    let rows: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT DISTINCT json_extract(configuration, '$.remux.metadata_language') \
         FROM users WHERE configuration IS NOT NULL",
    )
    .fetch_all(db)
    .await?;
    let server_default: Option<MetadataLanguage> = server_default.and_then(|s| {
        s.parse()
            .ok()
    });
    Ok(rows
        .into_iter()
        .flatten()
        .filter_map(|l| {
            l.parse::<MetadataLanguage>()
                .ok()
        })
        .flat_map(|l| {
            let other = l
                .other_code()
                .and_then(|code| {
                    code.parse()
                        .ok()
                });
            std::iter::once(l).chain(other)
        })
        .filter(|l| {
            !server_default
                .as_ref()
                .is_some_and(|s| l.is_covered_by(s))
        })
        .collect())
}

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.map(str::trim)
        .filter(|s| !s.is_empty())
}

impl MediaTranslation {
    /// `media_id`'s titles in non-default languages that have no Primary
    /// image of their own, for drawing on a generated collection cover.
    pub async fn titles_without_primary(
        db: &SqlitePool,
        media_id: Uuid,
    ) -> Result<Vec<(MetadataLanguage, String)>, sqlx::Error> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT mt.language, mt.title FROM media_translations mt \
             WHERE mt.media_id = ? AND mt.title <> '' \
               AND NOT EXISTS (SELECT 1 FROM media_images mi \
                 WHERE mi.media_id = mt.media_id AND mi.image_type = 'primary' \
                   AND mi.language = mt.language) \
             ORDER BY mt.language",
        )
        .bind(media_id)
        .fetch_all(db)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(language, title)| {
                language
                    .parse()
                    .ok()
                    .map(|language| (language, title))
            })
            .collect())
    }

    /// Translation per media id for `language`, taking each field from the
    /// full tag's row before its primary subtag's (`pt-br`, then `pt`). The
    /// result carries the most specific row's language and source.
    pub async fn get_for_media_ids(
        db: &SqlitePool,
        media_ids: &[Uuid],
        language: &MetadataLanguage,
    ) -> Result<HashMap<Uuid, Self>, sqlx::Error> {
        Ok(Self::rows_for_media_ids(db, media_ids, language)
            .await?
            .into_iter()
            .map(|(id, rows)| (id, Self::merge_fallbacks(rows)))
            .collect())
    }

    /// Stored rows per media id in `language`'s fallback tags, most
    /// specific first.
    async fn rows_for_media_ids(
        db: &SqlitePool,
        media_ids: &[Uuid],
        language: &MetadataLanguage,
    ) -> Result<HashMap<Uuid, Vec<Self>>, sqlx::Error> {
        let mut out: HashMap<Uuid, Vec<Self>> = HashMap::new();
        if media_ids.is_empty() {
            return Ok(out);
        }
        let fallbacks = language.fallbacks();
        for chunk in media_ids.chunks(super::media::SQLITE_VAR_LIMIT - fallbacks.len())
        {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT media_id, language, title, description, source \
                 FROM media_translations WHERE language IN (",
            );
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
            let rows = qb
                .build_query_as::<Self>()
                .fetch_all(db)
                .await?;
            for row in rows {
                out.entry(row.media_id)
                    .or_default()
                    .push(row);
            }
        }
        let rank = |t: &Self| {
            fallbacks
                .iter()
                .position(|f| *f == t.language)
                .unwrap_or(usize::MAX)
        };
        for rows in out.values_mut() {
            rows.sort_by_key(|t| rank(t));
        }
        Ok(out)
    }

    /// Fill the first row's empty fields from the rows after it.
    fn merge_fallbacks(rows: Vec<Self>) -> Self {
        let mut rows = rows.into_iter();
        let mut merged = rows
            .next()
            .expect("rows_for_media_ids never yields an empty list");
        for row in rows {
            for (field, fallback) in [
                (&mut merged.title, row.title),
                (&mut merged.description, row.description),
            ] {
                if non_empty(field.as_deref()).is_none() {
                    *field = fallback;
                }
            }
        }
        merged
    }

    /// Upsert provider text, and Primary images through
    /// [`MediaImage::upsert_translated`]. Name and Overview locked on the
    /// media row lock them in every language, an admin's text in a manual
    /// row is kept, and item-locked or missing media are skipped. A missing
    /// title (`None`) leaves the stored one; an empty one says the provider
    /// has none, which removes one it gave before.
    pub async fn upsert_provider(
        db: &SqlitePool,
        rows: &[(Uuid, TranslatedText)],
    ) -> Result<(), sqlx::Error> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut tx = db
            .begin()
            .await?;
        for (media_id, row) in rows {
            let title = non_empty(
                row.title
                    .as_deref(),
            );
            let description = non_empty(
                row.description
                    .as_deref(),
            );
            if row
                .title
                .is_some()
                && title.is_none()
            {
                sqlx::query(
                    "UPDATE media_translations SET title = NULL, updated_at = CURRENT_TIMESTAMP \
                     WHERE media_id = ? AND language = ? AND source = 'provider' AND title IS NOT NULL \
                       AND EXISTS (SELECT 1 FROM media m WHERE m.id = media_translations.media_id AND NOT m.is_locked \
                         AND NOT EXISTS (SELECT 1 FROM json_each(COALESCE(m.locked_fields, '[]')) WHERE value = 'Name'))",
                )
                .bind(media_id)
                .bind(
                    row.language
                        .as_str(),
                )
                .execute(&mut *tx)
                .await?;
            }
            if title.is_none() && description.is_none() {
                continue;
            }
            sqlx::query(
                "INSERT INTO media_translations \
                   (media_id, language, kind, title, description, source, updated_at) \
                 SELECT id, ?2, kind, \
                   CASE WHEN EXISTS (SELECT 1 FROM json_each(COALESCE(locked_fields, '[]')) WHERE value = 'Name') \
                        THEN NULL ELSE ?3 END, \
                   CASE WHEN EXISTS (SELECT 1 FROM json_each(COALESCE(locked_fields, '[]')) WHERE value = 'Overview') \
                        THEN NULL ELSE ?4 END, \
                   'provider', CURRENT_TIMESTAMP \
                 FROM media WHERE id = ?1 AND NOT is_locked \
                 ON CONFLICT (media_id, language) DO UPDATE SET \
                   title = CASE WHEN excluded.title IS NULL \
                                OR (media_translations.source = 'manual' AND media_translations.title IS NOT NULL) \
                           THEN media_translations.title ELSE excluded.title END, \
                   description = CASE WHEN excluded.description IS NULL \
                                      OR (media_translations.source = 'manual' AND media_translations.description IS NOT NULL) \
                                 THEN media_translations.description ELSE excluded.description END, \
                   updated_at = excluded.updated_at \
                 WHERE (media_translations.title, media_translations.description) IS NOT ( \
                   CASE WHEN excluded.title IS NULL \
                             OR (media_translations.source = 'manual' AND media_translations.title IS NOT NULL) \
                        THEN media_translations.title ELSE excluded.title END, \
                   CASE WHEN excluded.description IS NULL \
                             OR (media_translations.source = 'manual' AND media_translations.description IS NOT NULL) \
                        THEN media_translations.description ELSE excluded.description END)",
            )
            .bind(media_id)
            .bind(
                row.language
                    .as_str(),
            )
            .bind(title)
            .bind(description)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit()
            .await?;
        let images: Vec<(Uuid, &str, ImageKind, &str)> = rows
            .iter()
            .filter_map(|(media_id, row)| {
                let url = non_empty(
                    row.primary_image
                        .as_deref(),
                )?;
                Some((
                    *media_id,
                    row.language
                        .as_str(),
                    ImageKind::Primary,
                    url,
                ))
            })
            .collect();
        MediaImage::upsert_translated(db, &images).await
    }

    /// Write an admin's text for one language. Provider refreshes keep it.
    pub async fn set_manual(
        db: &SqlitePool,
        media_id: Uuid,
        language: &MetadataLanguage,
        title: Option<&str>,
        description: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO media_translations \
               (media_id, language, kind, title, description, source, updated_at) \
             SELECT id, ?2, kind, ?3, ?4, 'manual', CURRENT_TIMESTAMP \
             FROM media WHERE id = ?1 \
             ON CONFLICT (media_id, language) DO UPDATE SET \
               title = excluded.title, \
               description = excluded.description, \
               source = 'manual', \
               updated_at = excluded.updated_at",
        )
        .bind(media_id)
        .bind(language.as_str())
        .bind(non_empty(title))
        .bind(non_empty(description))
        .execute(db)
        .await?;
        Ok(())
    }

    /// Apply an item edit by an admin who reads `language`. A posted value
    /// equal to what the admin was shown is not an edit. A row left with no
    /// text is deleted, so provider text returns on the next refresh.
    /// Returns whether the stored title changed.
    pub async fn save_edit(
        db: &SqlitePool,
        media: &Media,
        language: &MetadataLanguage,
        name: Option<&str>,
        overview: Option<&str>,
    ) -> Result<bool, sqlx::Error> {
        let rows = Self::rows_for_media_ids(db, &[media.id], language)
            .await?
            .remove(&media.id)
            .unwrap_or_default();
        let exact = rows
            .first()
            .filter(|t| t.language == language.as_str())
            .cloned();
        let exact = exact.as_ref();
        let shown = (!rows.is_empty()).then(|| Self::merge_fallbacks(rows));
        let shown_title = shown
            .as_ref()
            .and_then(|t| {
                non_empty(
                    t.title
                        .as_deref(),
                )
            })
            .or(non_empty(Some(
                media
                    .title
                    .as_str(),
            )));
        let shown_description = shown
            .as_ref()
            .and_then(|t| {
                non_empty(
                    t.description
                        .as_deref(),
                )
            })
            .or(non_empty(
                media
                    .description
                    .as_deref()
                    .map(String::as_str),
            ));
        let stored_title = exact.and_then(|t| {
            non_empty(
                t.title
                    .as_deref(),
            )
        });
        let stored_description = exact.and_then(|t| {
            non_empty(
                t.description
                    .as_deref(),
            )
        });

        let edited =
            |posted: Option<&str>, shown: Option<&str>, stored: Option<&str>| {
                match posted {
                    Some(p) if non_empty(Some(p)) != shown => non_empty(Some(p)),
                    _ => stored,
                }
                .map(str::to_string)
            };
        let title = edited(name, shown_title, stored_title);
        let description = edited(overview, shown_description, stored_description);
        let title_changed = title.as_deref() != stored_title;

        if !title_changed && description.as_deref() == stored_description {
            return Ok(false);
        }
        if title.is_none() && description.is_none() {
            sqlx::query(
                "DELETE FROM media_translations WHERE media_id = ? AND language = ?",
            )
            .bind(media.id)
            .bind(language.as_str())
            .execute(db)
            .await?;
            return Ok(title_changed);
        }
        Self::set_manual(
            db,
            media.id,
            language,
            title.as_deref(),
            description.as_deref(),
        )
        .await?;
        Ok(title_changed)
    }

    /// Server-language names for genre names shown to a reader of
    /// `language` editing `media_id`. A name matches the item's own genres
    /// first, then other genres' translations in the full tag before its
    /// primary subtag. Names that match neither come back unchanged.
    pub async fn server_genre_names(
        db: &SqlitePool,
        media_id: Uuid,
        names: &[String],
        language: &MetadataLanguage,
    ) -> Result<Vec<String>, sqlx::Error> {
        let mut qb = sqlx::QueryBuilder::new(format!(
            "SELECT shown, server FROM ( \
               SELECT {} AS shown, m.title AS server, 0 AS priority \
               FROM media_relations r JOIN media m ON m.id = r.right_media_id \
               WHERE m.kind = 'genre' AND r.left_media_id = ",
            display_title_sql("m", language)
        ));
        qb.push_bind(media_id);
        qb.push(
            " UNION ALL \
               SELECT mt.title, m.title, CASE WHEN mt.language = ",
        );
        qb.push_bind(language.as_str());
        qb.push(format!(
            " THEN 1 ELSE 2 END \
               FROM media_translations mt JOIN media m ON m.id = mt.media_id \
               WHERE m.kind = 'genre' AND mt.title <> '' AND mt.language IN ({}) \
             ) ORDER BY priority, server",
            language_list_sql(language)
        ));
        let rows: Vec<(String, String)> = qb
            .build_query_as()
            .fetch_all(db)
            .await?;
        let mut by_shown: HashMap<String, String> = HashMap::new();
        for (shown, server) in rows {
            by_shown
                .entry(shown.to_lowercase())
                .or_insert(server);
        }
        Ok(names
            .iter()
            .map(|n| {
                by_shown
                    .get(&n.to_lowercase())
                    .cloned()
                    .unwrap_or_else(|| n.clone())
            })
            .collect())
    }

    /// Delete provider text and images, and generated collection covers, for
    /// languages no user reads any more, keeping each kept language's
    /// fallback tags. The covers' files are removed too. Manual rows and
    /// uploaded images are kept.
    pub async fn prune_provider_rows(
        db: &SqlitePool,
        keep: &BTreeSet<MetadataLanguage>,
    ) -> Result<u64, sqlx::Error> {
        let tags: BTreeSet<&str> = keep
            .iter()
            .flat_map(MetadataLanguage::fallbacks)
            .collect();
        let query = |delete: &str| {
            let mut qb = sqlx::QueryBuilder::new(delete);
            if !tags.is_empty() {
                qb.push(" AND language NOT IN (");
                let mut sep = qb.separated(", ");
                for tag in &tags {
                    sep.push_bind(*tag);
                }
                qb.push(")");
            }
            qb
        };
        let mut deleted =
            query("DELETE FROM media_translations WHERE source = 'provider'")
                .build()
                .execute(db)
                .await?
                .rows_affected();
        let mut images = query(
            "DELETE FROM media_images WHERE language IS NOT NULL \
             AND (path LIKE 'http%' OR path LIKE '%.generated.%')",
        );
        images.push(" RETURNING path");
        let paths: Vec<String> = images
            .build_query_scalar()
            .fetch_all(db)
            .await?;
        deleted += paths.len() as u64;
        for path in paths
            .iter()
            .filter(|path| path.contains(".generated."))
        {
            let _ = tokio::fs::remove_file(path).await;
        }
        Ok(deleted)
    }
}

/// SQL expression for the title a reader of `language` sees for the media
/// row aliased `alias`: their translation when one exists, else
/// `{alias}.title`. `MetadataLanguage` only holds `[a-z0-9-]`, so inlining it
/// as a literal is safe; ORDER BY clauses are assembled as plain strings and
/// can't carry bind parameters.
pub fn display_title_sql(alias: &str, language: &MetadataLanguage) -> String {
    format!(
        "COALESCE((SELECT mt.title FROM media_translations mt \
          WHERE mt.media_id = {alias}.id AND mt.language IN ({}) AND mt.title <> '' \
          ORDER BY length(mt.language) DESC, mt.language <> '{}' LIMIT 1), {alias}.title)",
        language_list_sql(language),
        language.base()
    )
}

/// `'pt-br', 'pt'` — see [`display_title_sql`] for why this is inlined.
pub fn language_list_sql(language: &MetadataLanguage) -> String {
    language
        .fallbacks()
        .iter()
        .map(|tag| format!("'{tag}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What one reader sees instead of the server-language title, description
/// and Primary image of the items in a response. Applied only as each item
/// becomes a `BaseItemDto` (see `api::db_media_to_item`), so stored rows
/// always hold the server language.
#[derive(Debug, Default)]
pub struct Translations {
    text: HashMap<Uuid, MediaTranslation>,
    primary: HashMap<Uuid, MediaImage>,
    titles: HashMap<Uuid, String>,
}

impl Translations {
    /// Server-language text for everyone.
    pub fn none() -> Self {
        Self::default()
    }

    /// `language`'s text and Primary image for `media` and their loaded
    /// parent, grandparent and relation rows (genres, studios, …). Lookup
    /// failures leave the server language; they never fail the request.
    pub async fn load<'a>(
        db: &SqlitePool,
        language: Option<&MetadataLanguage>,
        media: impl IntoIterator<Item = &'a Media>,
    ) -> Self {
        let Some(language) = language else {
            return Self::none();
        };
        let mut ids: Vec<Uuid> = Vec::new();
        for m in media {
            collect_translatable_ids(m, &mut ids);
        }
        ids.sort_unstable();
        ids.dedup();
        let (text, primary) = futures::join!(
            MediaTranslation::get_for_media_ids(db, &ids, language),
            MediaImage::get_translated(db, &ids, language, ImageKind::Primary),
        );
        let text = text.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "loading media translations failed");
            HashMap::new()
        });
        let primary = primary.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "loading translated images failed");
            HashMap::new()
        });
        Self {
            text,
            primary,
            titles: HashMap::new(),
        }
    }

    /// Also show `titles`, e.g. remote search results' titles in the
    /// reader's language, where no stored translation has one.
    pub fn with_titles(mut self, titles: HashMap<Uuid, String>) -> Self {
        self.titles = titles;
        self
    }

    /// The title a reader of these translations sees for `id`, if it isn't
    /// the server-language one.
    pub fn title(&self, id: &Uuid) -> Option<&str> {
        self.text
            .get(id)
            .and_then(|t| {
                non_empty(
                    t.title
                        .as_deref(),
                )
            })
            .or_else(|| {
                self.titles
                    .get(id)
                    .map(String::as_str)
            })
    }

    /// Overlay the reader's text and Primary image on `media`, its parent,
    /// grandparent and relation rows. Only for a copy that is about to
    /// become a response.
    pub(crate) fn localize(&self, media: &mut Media) {
        self.localize_row(media);
        for slot in [&mut media.parent, &mut media.grandparent] {
            if let Some(arc) = slot
                && self.covers(&arc.id)
            {
                self.localize_row(Arc::make_mut(arc));
            }
        }
        if let Some(rels) = &mut media.relations {
            for (_, r) in rels.iter_mut() {
                self.localize_row(r);
            }
        }
    }

    fn covers(&self, id: &Uuid) -> bool {
        self.text
            .contains_key(id)
            || self
                .primary
                .contains_key(id)
            || self
                .titles
                .contains_key(id)
    }

    fn localize_row(&self, m: &mut Media) {
        if let Some(title) = self.title(&m.id) {
            m.title = title.to_string();
        }
        if let Some(description) = self
            .text
            .get(&m.id)
            .and_then(|t| {
                t.description
                    .clone()
            })
            .and_then(|d| NonEmptyString::try_new(d).ok())
        {
            m.description = Some(description);
        }
        if let Some(image) = self
            .primary
            .get(&m.id)
        {
            let primary = &mut m
                .images
                .primary;
            primary.retain(|i| i.image_index != 0);
            primary.insert(0, image.clone());
        }
    }
}

fn collect_translatable_ids(m: &Media, ids: &mut Vec<Uuid>) {
    ids.push(m.id);
    if let Some(p) = &m.parent {
        ids.push(p.id);
    }
    if let Some(gp) = &m.grandparent {
        ids.push(gp.id);
    }
    if let Some(rels) = &m.relations {
        ids.extend(
            rels.iter()
                .map(|(_, r)| r.id),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{MediaKind, MediaRelation};

    fn lang(s: &str) -> MetadataLanguage {
        s.parse()
            .unwrap()
    }

    fn translation(
        media_id: Uuid,
        title: Option<&str>,
        description: Option<&str>,
    ) -> MediaTranslation {
        MediaTranslation {
            media_id,
            language: "es".to_string(),
            title: title.map(str::to_string),
            description: description.map(str::to_string),
            source: TranslationSource::Provider,
        }
    }

    fn movie(title: &str) -> Media {
        Media {
            id: Uuid::new_v4(),
            title: title.to_string(),
            description: NonEmptyString::try_new(format!("{title} description")).ok(),
            kind: MediaKind::Movie,
            ..Default::default()
        }
    }

    fn texts(rows: impl IntoIterator<Item = MediaTranslation>) -> Translations {
        Translations {
            text: rows
                .into_iter()
                .map(|t| (t.media_id, t))
                .collect(),
            ..Translations::default()
        }
    }

    fn description(m: &Media) -> Option<&str> {
        m.description
            .as_deref()
            .map(String::as_str)
    }

    #[test]
    fn localize_overlays_title_and_description() {
        let mut m = movie("The Matrix");
        texts([translation(m.id, Some("Matrix"), Some("Descripción"))])
            .localize(&mut m);
        assert_eq!(m.title, "Matrix");
        assert_eq!(description(&m), Some("Descripción"));
    }

    #[test]
    fn localize_keeps_the_server_language_for_empty_fields() {
        let mut m = movie("The Matrix");
        texts([translation(m.id, Some("  "), None)]).localize(&mut m);
        assert_eq!(m.title, "The Matrix");
        assert_eq!(description(&m), Some("The Matrix description"));
    }

    #[test]
    fn localize_swaps_in_the_translated_primary_image_row() {
        let mut m = movie("The Matrix");
        m.set_image(ImageKind::Primary, "https://img/server.jpg".into());
        let translated = MediaImage {
            id: Uuid::new_v4(),
            media_id: m.id,
            image_type: ImageKind::Primary.to_string(),
            image_index: 0,
            path: "https://img/es.jpg".into(),
            width: None,
            height: None,
            ..Default::default()
        };
        Translations {
            primary: [(m.id, translated.clone())].into(),
            ..Translations::default()
        }
        .localize(&mut m);
        let primary = m
            .images
            .get(ImageKind::Primary)
            .unwrap();
        assert_eq!(primary.id, translated.id, "its own row id is the tag");
        assert_eq!(primary.path, "https://img/es.jpg");
        assert_eq!(
            m.images
                .primary
                .len(),
            1
        );
    }

    #[test]
    fn stored_titles_win_over_search_titles() {
        let m = movie("The Matrix");
        let other = movie("Other");
        let t = texts([translation(m.id, Some("Matrix (editado)"), None)]).with_titles(
            [(m.id, "Matrix".to_string()), (other.id, "Otra".to_string())].into(),
        );
        assert_eq!(t.title(&m.id), Some("Matrix (editado)"));
        assert_eq!(t.title(&other.id), Some("Otra"));
    }

    #[test]
    fn localize_translates_parents_and_relations() {
        let series = movie("Breaking Bad");
        let season = movie("Season 1");
        let genre = Media {
            id: Uuid::new_v4(),
            title: "Drama".to_string(),
            kind: MediaKind::Genre,
            ..Default::default()
        };
        let mut episode = movie("Pilot");
        episode.parent = Some(Arc::new(season.clone()));
        episode.grandparent = Some(Arc::new(series.clone()));
        episode.relations = Some(vec![(MediaRelation::default(), genre.clone())]);

        let mut ids = Vec::new();
        collect_translatable_ids(&episode, &mut ids);
        assert_eq!(ids, vec![episode.id, season.id, series.id, genre.id]);

        texts([
            translation(episode.id, Some("Piloto"), None),
            translation(season.id, Some("Temporada 1"), None),
            translation(series.id, Some("Breaking Bad ES"), None),
            translation(genre.id, Some("Drama ES"), None),
        ])
        .localize(&mut episode);
        assert_eq!(episode.title, "Piloto");
        assert_eq!(
            episode
                .parent
                .as_ref()
                .unwrap()
                .title,
            "Temporada 1"
        );
        assert_eq!(
            episode
                .grandparent
                .as_ref()
                .unwrap()
                .title,
            "Breaking Bad ES"
        );
        assert_eq!(
            episode
                .relations
                .as_ref()
                .unwrap()[0]
                .1
                .title,
            "Drama ES"
        );
        assert_eq!(
            season.title, "Season 1",
            "shared Arc parents are copied, not mutated"
        );
    }

    #[test]
    fn display_title_sql_inlines_fallback_tags() {
        let sql = display_title_sql("g", &lang("pt-BR"));
        assert!(sql.contains("IN ('pt-br', 'pt')"), "{sql}");
        assert!(sql.contains("mt.media_id = g.id"), "{sql}");
        assert!(sql.ends_with("g.title)"), "{sql}");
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

    async fn insert_movie(db: &SqlitePool, title: &str) -> Media {
        let m = movie(title);
        sqlx::query(
            "INSERT INTO media (id, title, kind, external_ids, locked_fields, created_at, updated_at) \
             VALUES (?, ?, 'movie', '{}', '[]', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        )
        .bind(m.id)
        .bind(&m.title)
        .execute(db)
        .await
        .unwrap();
        m
    }

    fn poster(language: &str, url: &str) -> TranslatedText {
        TranslatedText {
            language: lang(language),
            title: None,
            description: None,
            primary_image: Some(url.into()),
        }
    }

    async fn translated_primary(
        db: &SqlitePool,
        m: &Media,
        language: &str,
    ) -> Option<MediaImage> {
        MediaImage::get_translated(db, &[m.id], &lang(language), ImageKind::Primary)
            .await
            .unwrap()
            .remove(&m.id)
    }

    /// An admin's poster for one language survives provider refreshes, a new
    /// default upload and pruning, until it is deleted.
    #[tokio::test]
    async fn uploaded_poster_for_a_language_is_kept() {
        let db = test_db().await;
        let mut m = insert_movie(&db, "The Matrix").await;
        m.set_image(ImageKind::Primary, "https://img/server.jpg".into());
        MediaImage::sync_from_media(&db, m.id, &m.images)
            .await
            .unwrap();
        let provider = [(m.id, poster("es", "https://img/es.jpg"))];
        let refresh = || MediaTranslation::upsert_provider(&db, &provider);
        refresh()
            .await
            .unwrap();
        MediaImage::save_translated(
            &db,
            m.id,
            ImageKind::Primary,
            &lang("es"),
            "/data/primary.es.jpg",
            None,
            None,
        )
        .await
        .unwrap();
        let uploaded = translated_primary(&db, &m, "es")
            .await
            .unwrap();
        assert_eq!(uploaded.path, "/data/primary.es.jpg");

        refresh()
            .await
            .unwrap();
        MediaImage::save(
            &db,
            m.id,
            ImageKind::Primary,
            "/data/primary.jpg",
            None,
            None,
        )
        .await
        .unwrap();
        MediaTranslation::prune_provider_rows(&db, &BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(
            translated_primary(&db, &m, "es")
                .await
                .map(|i| i.id),
            Some(uploaded.id),
            "refresh, default upload and prune keep it"
        );

        let deleted =
            MediaImage::delete_for_language(&db, m.id, ImageKind::Primary, &lang("es"))
                .await
                .unwrap();
        assert_eq!(deleted.as_deref(), Some("/data/primary.es.jpg"));
        assert!(
            translated_primary(&db, &m, "es")
                .await
                .is_none()
        );
    }

    /// A default upload still replaces provider posters in other languages.
    #[tokio::test]
    async fn default_upload_drops_provider_posters_only() {
        let db = test_db().await;
        let m = insert_movie(&db, "The Matrix").await;
        MediaTranslation::upsert_provider(
            &db,
            &[
                (m.id, poster("es", "https://img/es.jpg")),
                (m.id, poster("de", "https://img/de.jpg")),
            ],
        )
        .await
        .unwrap();
        MediaImage::save_translated(
            &db,
            m.id,
            ImageKind::Primary,
            &lang("de"),
            "/data/primary.de.jpg",
            None,
            None,
        )
        .await
        .unwrap();
        MediaImage::save(
            &db,
            m.id,
            ImageKind::Primary,
            "/data/primary.jpg",
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            translated_primary(&db, &m, "es")
                .await
                .is_none()
        );
        assert_eq!(
            translated_primary(&db, &m, "de")
                .await
                .unwrap()
                .path,
            "/data/primary.de.jpg"
        );
    }

    #[tokio::test]
    async fn translated_posters_are_image_rows_in_their_language() {
        let db = test_db().await;
        let mut m = insert_movie(&db, "The Matrix").await;
        m.set_image(ImageKind::Primary, "https://img/server.jpg".into());
        MediaImage::sync_from_media(&db, m.id, &m.images)
            .await
            .unwrap();
        MediaTranslation::upsert_provider(
            &db,
            &[(m.id, poster("es", "https://img/es.jpg"))],
        )
        .await
        .unwrap();

        let es = translated_primary(&db, &m, "es")
            .await
            .unwrap();
        assert_eq!(es.path, "https://img/es.jpg");
        assert_eq!(
            MediaImage::get_by_tag(&db, es.id)
                .await
                .unwrap()
                .unwrap()
                .path,
            es.path,
            "the image endpoint finds it by its tag"
        );
        assert_eq!(
            translated_primary(&db, &m, "es-mx")
                .await
                .unwrap()
                .id,
            es.id,
            "a regional reader falls back to the bare language"
        );
        let stored = MediaImage::get_for_media(&db, &m.id)
            .await
            .unwrap();
        assert_eq!(
            stored
                .get(ImageKind::Primary)
                .unwrap()
                .path,
            "https://img/server.jpg",
            "other readers keep the stored poster"
        );

        MediaTranslation::upsert_provider(
            &db,
            &[(m.id, poster("es", "https://img/es2.jpg"))],
        )
        .await
        .unwrap();
        let es2 = translated_primary(&db, &m, "es")
            .await
            .unwrap();
        assert_eq!(es2.path, "https://img/es2.jpg");
        assert_ne!(es2.id, es.id, "a new poster gets a new tag");
    }

    #[tokio::test]
    async fn an_uploaded_poster_shows_in_every_language() {
        let db = test_db().await;
        let m = insert_movie(&db, "The Matrix").await;
        MediaTranslation::upsert_provider(
            &db,
            &[(m.id, poster("es", "https://img/es.jpg"))],
        )
        .await
        .unwrap();
        MediaImage::save(
            &db,
            m.id,
            ImageKind::Primary,
            "/data/upload.jpg",
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            translated_primary(&db, &m, "es")
                .await
                .is_none()
        );
        MediaTranslation::upsert_provider(
            &db,
            &[(m.id, poster("es", "https://img/es.jpg"))],
        )
        .await
        .unwrap();
        assert!(
            translated_primary(&db, &m, "es")
                .await
                .is_none(),
            "a refresh doesn't put a provider poster over the upload"
        );
    }

    #[tokio::test]
    async fn provider_upsert_and_fallback_lookup() {
        let db = test_db().await;
        let m = insert_movie(&db, "The Matrix").await;
        MediaTranslation::upsert_provider(
            &db,
            &[(
                m.id,
                TranslatedText {
                    language: lang("pt"),
                    title: Some("Matrix".into()),
                    description: Some("Um hacker…".into()),
                    primary_image: None,
                },
            )],
        )
        .await
        .unwrap();

        let found = MediaTranslation::get_for_media_ids(&db, &[m.id], &lang("pt-br"))
            .await
            .unwrap();
        assert_eq!(
            found[&m.id]
                .title
                .as_deref(),
            Some("Matrix")
        );

        MediaTranslation::upsert_provider(
            &db,
            &[(
                m.id,
                TranslatedText {
                    language: lang("pt-br"),
                    title: Some("Matrix BR".into()),
                    description: None,
                    primary_image: None,
                },
            )],
        )
        .await
        .unwrap();
        let found = MediaTranslation::get_for_media_ids(&db, &[m.id], &lang("pt-br"))
            .await
            .unwrap();
        assert_eq!(
            found[&m.id]
                .title
                .as_deref(),
            Some("Matrix BR"),
            "full tag wins over base"
        );
        assert_eq!(
            found[&m.id]
                .description
                .as_deref(),
            Some("Um hacker…"),
            "fields missing from the full tag come from the base"
        );
        assert_eq!(found[&m.id].language, "pt-br");
    }

    #[tokio::test]
    async fn provider_upsert_keeps_manual_text_and_respects_locks() {
        let db = test_db().await;
        let m = insert_movie(&db, "The Matrix").await;
        let es = lang("es");
        MediaTranslation::set_manual(&db, m.id, &es, Some("Matrix (editado)"), None)
            .await
            .unwrap();
        let refresh = |title: &str, description: &str| TranslatedText {
            language: es.clone(),
            title: Some(title.into()),
            description: Some(description.into()),
            primary_image: None,
        };
        MediaTranslation::upsert_provider(&db, &[(m.id, refresh("Matrix", "Neo…"))])
            .await
            .unwrap();
        let t = &MediaTranslation::get_for_media_ids(&db, &[m.id], &es)
            .await
            .unwrap()[&m.id];
        assert_eq!(
            t.title
                .as_deref(),
            Some("Matrix (editado)")
        );
        assert_eq!(
            t.description
                .as_deref(),
            Some("Neo…"),
            "a field the admin left empty still refreshes"
        );
        assert_eq!(t.source, TranslationSource::Manual);

        // Name/Overview locked on the item lock them in every language.
        let named = insert_movie(&db, "Named").await;
        sqlx::query("UPDATE media SET locked_fields = '[\"Overview\"]' WHERE id = ?")
            .bind(named.id)
            .execute(&db)
            .await
            .unwrap();
        MediaTranslation::upsert_provider(
            &db,
            &[(named.id, refresh("Nombrado", "Texto"))],
        )
        .await
        .unwrap();
        let t = &MediaTranslation::get_for_media_ids(&db, &[named.id], &es)
            .await
            .unwrap()[&named.id];
        assert_eq!(
            t.title
                .as_deref(),
            Some("Nombrado")
        );
        assert_eq!(t.description, None);

        let locked = insert_movie(&db, "Locked").await;
        sqlx::query("UPDATE media SET is_locked = 1 WHERE id = ?")
            .bind(locked.id)
            .execute(&db)
            .await
            .unwrap();
        MediaTranslation::upsert_provider(
            &db,
            &[(locked.id, refresh("Bloqueado", "Texto"))],
        )
        .await
        .unwrap();
        assert!(
            MediaTranslation::get_for_media_ids(&db, &[locked.id], &es)
                .await
                .unwrap()
                .is_empty()
        );
    }

    async fn stored(
        db: &SqlitePool,
        media_id: Uuid,
        tag: &str,
    ) -> Option<MediaTranslation> {
        sqlx::query_as(
            "SELECT media_id, language, title, description, source \
             FROM media_translations WHERE media_id = ? AND language = ?",
        )
        .bind(media_id)
        .bind(tag)
        .fetch_optional(db)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn save_edit_ignores_unchanged_fallback_text() {
        let db = test_db().await;
        let mut m = insert_movie(&db, "The Matrix").await;
        m.description = None;
        MediaTranslation::save_edit(&db, &m, &lang("es"), Some("The Matrix"), Some(""))
            .await
            .unwrap();
        assert!(
            stored(&db, m.id, "es")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn save_edit_stores_only_the_edited_field() {
        let db = test_db().await;
        let mut m = insert_movie(&db, "The Matrix").await;
        m.description = NonEmptyString::try_new("A hacker…".to_string()).ok();
        MediaTranslation::save_edit(
            &db,
            &m,
            &lang("es"),
            Some("Matrix (edición)"),
            Some("A hacker…"),
        )
        .await
        .unwrap();
        let t = stored(&db, m.id, "es")
            .await
            .unwrap();
        assert_eq!(
            t.title
                .as_deref(),
            Some("Matrix (edición)")
        );
        assert_eq!(t.description, None, "unchanged fallback text isn't copied");
        assert_eq!(t.source, TranslationSource::Manual);
    }

    /// An empty title from the provider removes the one it gave before, but
    /// not an admin's, nor one on an item whose name or whole row is locked.
    #[tokio::test]
    async fn an_empty_provider_title_drops_only_the_providers_own() {
        let db = test_db().await;
        let es = lang("es");
        let refresh = |title: Option<&str>| TranslatedText {
            language: es.clone(),
            title: title.map(str::to_string),
            description: Some("Texto".into()),
            primary_image: None,
        };
        let open = insert_movie(&db, "Open").await;
        let edited = insert_movie(&db, "Edited").await;
        let name_locked = insert_movie(&db, "Name locked").await;
        let locked = insert_movie(&db, "Locked").await;
        let all = [&open, &edited, &name_locked, &locked];
        let upsert = |title: Option<&str>| {
            let rows: Vec<_> = all
                .iter()
                .map(|m| (m.id, refresh(title)))
                .collect();
            let db = &db;
            async move {
                MediaTranslation::upsert_provider(db, &rows)
                    .await
                    .unwrap()
            }
        };
        upsert(Some("Episodio 1")).await;
        MediaTranslation::set_manual(&db, edited.id, &es, Some("Piloto"), None)
            .await
            .unwrap();
        for (set, id) in [
            ("locked_fields = '[\"Name\"]'", name_locked.id),
            ("is_locked = 1", locked.id),
        ] {
            sqlx::query(&format!("UPDATE media SET {set} WHERE id = ?"))
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
        }

        let stored_name = Some("Episodio 1");
        for (title, left) in [(None, stored_name), (Some(""), None)] {
            upsert(title).await;
            for (m, expected) in [
                (&open, left),
                (&edited, Some("Piloto")),
                (&name_locked, stored_name),
                (&locked, stored_name),
            ] {
                let t = stored(&db, m.id, "es")
                    .await
                    .unwrap();
                assert_eq!(
                    t.title
                        .as_deref(),
                    expected,
                    "{} after {title:?}",
                    m.title
                );
                assert_eq!(
                    t.description
                        .as_deref(),
                    Some("Texto")
                );
            }
        }
    }

    #[tokio::test]
    async fn save_edit_keeps_an_edit_through_refreshes() {
        let db = test_db().await;
        let m = insert_movie(&db, "The Matrix").await;
        let es = lang("es");
        let refresh = |title: &str| TranslatedText {
            language: es.clone(),
            title: Some(title.into()),
            description: Some("Neo…".into()),
            primary_image: None,
        };
        MediaTranslation::upsert_provider(&db, &[(m.id, refresh("Matrix"))])
            .await
            .unwrap();
        MediaTranslation::save_edit(
            &db,
            &m,
            &es,
            Some("Matrix (editado)"),
            Some("Neo…"),
        )
        .await
        .unwrap();
        MediaTranslation::upsert_provider(&db, &[(m.id, refresh("Matrix (nuevo)"))])
            .await
            .unwrap();
        let t = stored(&db, m.id, "es")
            .await
            .unwrap();
        assert_eq!(
            t.title
                .as_deref(),
            Some("Matrix (editado)")
        );
        assert_eq!(t.source, TranslationSource::Manual);
    }

    #[tokio::test]
    async fn save_edit_clearing_everything_deletes_the_row() {
        let db = test_db().await;
        let m = insert_movie(&db, "The Matrix").await;
        let es = lang("es");
        MediaTranslation::set_manual(&db, m.id, &es, Some("Matrix"), None)
            .await
            .unwrap();
        MediaTranslation::save_edit(&db, &m, &es, Some(""), None)
            .await
            .unwrap();
        assert!(
            stored(&db, m.id, "es")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn save_edit_writes_the_exact_tag_not_its_fallback() {
        let db = test_db().await;
        let m = insert_movie(&db, "The Matrix").await;
        MediaTranslation::upsert_provider(
            &db,
            &[(
                m.id,
                TranslatedText {
                    language: lang("pt"),
                    title: Some("Matrix PT".into()),
                    description: None,
                    primary_image: None,
                },
            )],
        )
        .await
        .unwrap();
        let pt_br = lang("pt-br");
        MediaTranslation::save_edit(&db, &m, &pt_br, Some("Matrix PT"), None)
            .await
            .unwrap();
        assert!(
            stored(&db, m.id, "pt-br")
                .await
                .is_none(),
            "the shown pt text is not an edit"
        );
        MediaTranslation::save_edit(&db, &m, &pt_br, Some("Matrix BR"), None)
            .await
            .unwrap();
        assert_eq!(
            stored(&db, m.id, "pt-br")
                .await
                .unwrap()
                .title
                .as_deref(),
            Some("Matrix BR")
        );
        assert_eq!(
            stored(&db, m.id, "pt")
                .await
                .unwrap()
                .title
                .as_deref(),
            Some("Matrix PT")
        );
    }

    #[tokio::test]
    async fn server_genre_names_maps_shown_translations_back() {
        let db = test_db().await;
        let genre_id = crate::common::stable_media_uuid(&MediaKind::Genre, "animation");
        sqlx::query(
            "INSERT INTO media (id, title, kind, external_ids, locked_fields, created_at, updated_at) \
             VALUES (?, 'Animation', 'genre', '{}', '[]', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        )
        .bind(genre_id)
        .execute(&db)
        .await
        .unwrap();
        MediaTranslation::upsert_provider(
            &db,
            &[(
                genre_id,
                TranslatedText {
                    language: lang("es"),
                    title: Some("Animación".into()),
                    description: None,
                    primary_image: None,
                },
            )],
        )
        .await
        .unwrap();
        let item = insert_movie(&db, "Spirited Away").await;
        let names = MediaTranslation::server_genre_names(
            &db,
            item.id,
            &["ANIMACIÓN".into(), "Cine negro".into()],
            &lang("es-mx"),
        )
        .await
        .unwrap();
        assert_eq!(names, vec!["Animation", "Cine negro"]);
    }

    #[tokio::test]
    async fn server_genre_names_prefers_the_items_own_genre() {
        let db = test_db().await;
        let item = insert_movie(&db, "Spirited Away").await;
        let mut genres = Vec::new();
        for title in ["Fantasy", "Kids"] {
            let id = crate::common::stable_media_uuid(&MediaKind::Genre, title);
            sqlx::query(
                "INSERT INTO media (id, title, kind, external_ids, locked_fields, created_at, updated_at) \
                 VALUES (?, ?, 'genre', '{}', '[]', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
            )
            .bind(id)
            .bind(title)
            .execute(&db)
            .await
            .unwrap();
            MediaTranslation::upsert_provider(
                &db,
                &[(
                    id,
                    TranslatedText {
                        language: lang("es"),
                        title: Some("Fantasía".into()),
                        description: None,
                        primary_image: None,
                    },
                )],
            )
            .await
            .unwrap();
            genres.push(id);
        }
        sqlx::query(
            "INSERT INTO media_relations (relation_id, left_media_id, right_media_id) VALUES (?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(item.id)
        .bind(genres[1])
        .execute(&db)
        .await
        .unwrap();
        let names = MediaTranslation::server_genre_names(
            &db,
            item.id,
            &["Fantasía".into()],
            &lang("es"),
        )
        .await
        .unwrap();
        assert_eq!(names, vec!["Kids"]);
    }

    #[tokio::test]
    async fn prune_keeps_active_languages_and_manual_rows() {
        let db = test_db().await;
        let m = insert_movie(&db, "The Matrix").await;
        for tag in ["es", "fr"] {
            MediaTranslation::upsert_provider(
                &db,
                &[(
                    m.id,
                    TranslatedText {
                        language: lang(tag),
                        title: Some(format!("Matrix {tag}")),
                        description: None,
                        primary_image: None,
                    },
                )],
            )
            .await
            .unwrap();
        }
        MediaTranslation::set_manual(&db, m.id, &lang("de"), Some("Matrix DE"), None)
            .await
            .unwrap();
        let removed = MediaTranslation::prune_provider_rows(
            &db,
            &[lang("es-mx")]
                .into_iter()
                .collect(),
        )
        .await
        .unwrap();
        assert_eq!(removed, 1, "es stays as the fallback for es-mx readers");
        for (tag, present) in [("es", true), ("fr", false), ("de", true)] {
            let found = MediaTranslation::get_for_media_ids(&db, &[m.id], &lang(tag))
                .await
                .unwrap();
            assert_eq!(found.contains_key(&m.id), present, "{tag}");
        }
    }

    /// Pruning a language drops its generated collection covers, rows and
    /// files, and keeps an admin's upload.
    #[tokio::test]
    async fn prune_removes_generated_covers_and_keeps_uploads() {
        let db = test_db().await;
        let m = insert_movie(&db, "Comedy").await;
        let dir = tempfile::tempdir().unwrap();
        let mut files = Vec::new();
        for (tag, name) in [
            ("fr", "primary.fr.generated.jpg"),
            ("de", "primary.de.jpg"),
            ("es", "primary.es.generated.jpg"),
        ] {
            let path = dir
                .path()
                .join(name);
            std::fs::write(&path, b"cover").unwrap();
            MediaImage::save_translated(
                &db,
                m.id,
                ImageKind::Primary,
                &lang(tag),
                path.to_str()
                    .unwrap(),
                None,
                None,
            )
            .await
            .unwrap();
            files.push(path);
        }
        let removed = MediaTranslation::prune_provider_rows(
            &db,
            &[lang("es")]
                .into_iter()
                .collect(),
        )
        .await
        .unwrap();
        assert_eq!(removed, 1, "only the French generated cover goes");
        for ((tag, present), file) in [("fr", false), ("de", true), ("es", true)]
            .into_iter()
            .zip(&files)
        {
            let found = MediaImage::get_translated(
                &db,
                &[m.id],
                &lang(tag),
                ImageKind::Primary,
            )
            .await
            .unwrap();
            assert_eq!(found.contains_key(&m.id), present, "{tag}");
            assert_eq!(file.exists(), present, "{tag}");
        }
    }

    async fn seed_translated_movies(db: &SqlitePool) -> Vec<Media> {
        // server-language title -> Spanish title
        let pairs = [
            ("The Matrix", "Matrix"),
            ("Spirited Away", "El viaje de Chihiro"),
            ("Up", "Up: Una aventura de altura"),
        ];
        let mut out = Vec::new();
        for (en, es) in pairs {
            let m = insert_movie(db, en).await;
            MediaTranslation::upsert_provider(
                db,
                &[(
                    m.id,
                    TranslatedText {
                        language: lang("es"),
                        title: Some(es.to_string()),
                        description: None,
                        primary_image: None,
                    },
                )],
            )
            .await
            .unwrap();
            out.push(m);
        }
        out
    }

    /// The titles a reader of the filter's language sees, in result order.
    async fn titles(db: &SqlitePool, filter: crate::db::MediaFilter) -> Vec<String> {
        let records = Media::get_by_filter(db, &filter)
            .await
            .unwrap()
            .records;
        let translations = Translations::load(
            db,
            filter
                .metadata_language
                .as_ref(),
            &records,
        )
        .await;
        records
            .into_iter()
            .map(|m| {
                translations
                    .title(&m.id)
                    .map_or(m.title, str::to_string)
            })
            .collect()
    }

    #[tokio::test]
    async fn filtered_rows_keep_the_server_language() {
        let db = test_db().await;
        seed_translated_movies(&db).await;
        let mut f = movie_filter(Some("es"));
        f.title_contains = Some("chihiro".into());
        let records = Media::get_by_filter(&db, &f)
            .await
            .unwrap()
            .records;
        assert_eq!(records[0].title, "Spirited Away");
    }

    fn movie_filter(language: Option<&str>) -> crate::db::MediaFilter {
        crate::db::MediaFilter {
            kind: Some(vec![MediaKind::Movie]),
            sort_by: vec![crate::api::ItemSortBy::SortName],
            sort_order: vec![crate::api::SortOrder::Ascending],
            metadata_language: language.map(lang),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn search_matches_translated_and_server_titles() {
        let db = test_db().await;
        seed_translated_movies(&db).await;

        let mut f = movie_filter(Some("es"));
        f.title_contains = Some("chihiro".into());
        assert_eq!(titles(&db, f).await, vec!["El viaje de Chihiro"]);

        let mut f = movie_filter(Some("es"));
        f.title_contains = Some("spirited".into());
        assert_eq!(
            titles(&db, f).await,
            vec!["El viaje de Chihiro"],
            "server-language title still matches, shown translated"
        );

        let mut f = movie_filter(None);
        f.title_contains = Some("chihiro".into());
        assert!(
            titles(&db, f)
                .await
                .is_empty(),
            "default-language readers are unaffected"
        );
    }

    #[tokio::test]
    async fn name_sort_and_jump_bar_use_translated_titles() {
        let db = test_db().await;
        seed_translated_movies(&db).await;

        assert_eq!(
            titles(&db, movie_filter(None)).await,
            vec!["Spirited Away", "The Matrix", "Up"]
        );
        assert_eq!(
            titles(&db, movie_filter(Some("es"))).await,
            vec![
                "El viaje de Chihiro",
                "Matrix",
                "Up: Una aventura de altura"
            ]
        );

        let mut f = movie_filter(Some("es"));
        f.sort_by = vec![crate::api::ItemSortBy::Default];
        assert_eq!(
            titles(&db, f).await,
            vec![
                "El viaje de Chihiro",
                "Matrix",
                "Up: Una aventura de altura"
            ]
        );

        let mut f = movie_filter(Some("es"));
        f.name_starts_with = Some("M".into());
        assert_eq!(titles(&db, f).await, vec!["Matrix"]);

        let mut f = movie_filter(Some("es"));
        f.name_less_than = Some("M".into());
        f.total_count = true;
        let res = Media::get_by_filter(&db, &f)
            .await
            .unwrap();
        assert_eq!(
            res.total_count, 1,
            "count query uses the same title expression"
        );
    }

    #[tokio::test]
    async fn regional_reader_sorts_by_base_title_when_regional_row_has_none() {
        let db = test_db().await;
        let movies = seed_translated_movies(&db).await;
        MediaTranslation::upsert_provider(
            &db,
            &[(
                movies[0].id,
                TranslatedText {
                    language: lang("es-mx"),
                    title: None,
                    description: Some("Un hacker…".into()),
                    primary_image: None,
                },
            )],
        )
        .await
        .unwrap();
        assert_eq!(
            titles(&db, movie_filter(Some("es-mx"))).await,
            vec![
                "El viaje de Chihiro",
                "Matrix",
                "Up: Una aventura de altura"
            ]
        );
        let mut f = movie_filter(Some("es-mx"));
        f.name_starts_with = Some("M".into());
        assert_eq!(titles(&db, f).await, vec!["Matrix"]);
    }

    #[tokio::test]
    async fn active_languages_are_users_choices_minus_server_default() {
        let db = test_db().await;
        for (name, config) in [
            ("a", Some(r#"{"remux":{"metadata_language":"es-ES"}}"#)),
            ("b", Some(r#"{"remux":{"metadata_language":"es"}}"#)),
            ("c", Some(r#"{"remux":{"metadata_language":"en"}}"#)),
            ("d", Some(r#"{"remux":{"metadata_language":""}}"#)),
            ("e", Some("{}")),
            ("f", None),
        ] {
            sqlx::query(
                "INSERT INTO users (id, username, password_hash, configuration) VALUES (?, ?, '', ?)",
            )
            .bind(Uuid::new_v4().to_string())
            .bind(name)
            .bind(config)
            .execute(&db)
            .await
            .unwrap();
        }
        let active: Vec<String> = active_metadata_languages(&db, Some("en-US"))
            .await
            .unwrap()
            .into_iter()
            .map(|l| l.to_string())
            .collect();
        assert_eq!(active, vec!["es", "es-es"]);
    }

    /// TMDB files most Norwegian text under `no`: a reader of `nb` gets each
    /// field from `nb` first, then from there.
    #[tokio::test]
    async fn a_language_with_two_codes_is_read_under_both() {
        let db = test_db().await;
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, configuration) \
             VALUES ('u', 'u', '', '{\"remux\":{\"metadata_language\":\"nb\"}}')",
        )
        .execute(&db)
        .await
        .unwrap();
        for (server_default, expected) in
            [(Some("en"), vec!["nb", "no"]), (Some("no"), vec!["nb"])]
        {
            let active: Vec<String> = active_metadata_languages(&db, server_default)
                .await
                .unwrap()
                .into_iter()
                .map(|l| l.to_string())
                .collect();
            assert_eq!(active, expected, "server default {server_default:?}");
        }

        let text = |tag: &str, title: &str, description: &str| TranslatedText {
            language: lang(tag),
            title: Some(title.into()),
            description: Some(description.into()),
            primary_image: None,
        };
        let both = insert_movie(&db, "Both").await;
        let one = insert_movie(&db, "One").await;
        MediaTranslation::upsert_provider(
            &db,
            &[
                (both.id, text("no", "no title", "no text")),
                (both.id, text("nb", "nb title", "")),
                (one.id, text("no", "no title", "no text")),
            ],
        )
        .await
        .unwrap();
        for tag in ["nb", "nb-no"] {
            let reader = lang(tag);
            let found =
                MediaTranslation::get_for_media_ids(&db, &[both.id, one.id], &reader)
                    .await
                    .unwrap();
            for (m, title) in [(&both, "nb title"), (&one, "no title")] {
                assert_eq!(
                    found[&m.id]
                        .title
                        .as_deref(),
                    Some(title)
                );
                assert_eq!(
                    found[&m.id]
                        .description
                        .as_deref(),
                    Some("no text")
                );
                // Lists sort and search by the same title.
                let shown: String = sqlx::query_scalar(&format!(
                    "SELECT {} FROM media m WHERE m.id = ?",
                    display_title_sql("m", &reader)
                ))
                .bind(m.id)
                .fetch_one(&db)
                .await
                .unwrap();
                assert_eq!(shown, title, "{tag}");
            }
        }
    }
}
