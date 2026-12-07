use anyhow::Result;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::common::get_uuid;

#[derive(
    Default,
    Debug,
    Clone,
    PartialEq,
    Serialize,
    Deserialize,
    sqlx::Type,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[sqlx(type_name = "TEXT", rename_all = "lowercase")]
pub enum IptvSourceType {
    #[default]
    M3u,
    Xtream,
}

#[derive(Debug, Clone, default2::Default, Serialize, Deserialize, sqlx::FromRow)]
pub struct IptvSource {
    #[default(get_uuid())]
    pub id: Uuid,
    pub name: String,
    /// For M3U sources: the playlist URL.
    /// For Xtream sources: the server base URL (e.g. `http://host:port`).
    pub m3u_url: String,
    /// Deprecated — kept for schema compatibility; ignored in favour of EpgSource.
    pub epg_url: Option<String>,
    pub refresh_interval: String,
    pub source_type: IptvSourceType,
    pub xtream_username: Option<String>,
    pub xtream_password: Option<String>,
}

impl IptvSource {
    /// Return the XMLTV EPG URL for Xtream sources (auto-derived from credentials).
    /// Returns `None` for M3U sources (EPG is managed via separate `EpgSource` entries).
    pub fn xtream_epg_url(&self) -> Option<String> {
        if self.source_type != IptvSourceType::Xtream {
            return None;
        }
        let base = self
            .m3u_url
            .trim_end_matches('/');
        let user = self
            .xtream_username
            .as_deref()
            .unwrap_or("");
        let pass = self
            .xtream_password
            .as_deref()
            .unwrap_or("");
        Some(format!(
            "{}/xmltv.php?username={}&password={}",
            base, user, pass
        ))
    }

    /// For M3U sources, returns the playlist URL. For Xtream sources, returns the server base URL
    /// (channels are fetched via the native player API, not via this URL).
    pub fn m3u_playlist_url(&self) -> Option<String> {
        if self.source_type == IptvSourceType::M3u {
            Some(
                self.m3u_url
                    .clone(),
            )
        } else {
            None
        }
    }

    pub async fn get_all(db: &SqlitePool) -> Result<Vec<Self>> {
        Ok(
            sqlx::query_as::<_, Self>("SELECT * FROM iptv_sources ORDER BY name")
                .fetch_all(db)
                .await?,
        )
    }

    pub async fn get_by_id(db: &SqlitePool, id: &Uuid) -> Result<Option<Self>> {
        Ok(
            sqlx::query_as::<_, Self>("SELECT * FROM iptv_sources WHERE id = $1")
                .bind(id)
                .fetch_optional(db)
                .await?,
        )
    }

    pub async fn save(&self, db: &SqlitePool) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO iptv_sources (id, name, m3u_url, refresh_interval, source_type, xtream_username, xtream_password)
            VALUES ($1, $2, $3, $4, $5, $6, $7)
            ON CONFLICT (id) DO UPDATE SET
                name               = excluded.name,
                m3u_url            = excluded.m3u_url,
                refresh_interval   = excluded.refresh_interval,
                source_type        = excluded.source_type,
                xtream_username    = excluded.xtream_username,
                xtream_password    = excluded.xtream_password
            "#,
        )
        .bind(self.id)
        .bind(&self.name)
        .bind(&self.m3u_url)
        .bind(&self.refresh_interval)
        .bind(&self.source_type)
        .bind(&self.xtream_username)
        .bind(&self.xtream_password)
        .execute(db)
        .await?;
        Ok(())
    }

    pub async fn delete(db: &SqlitePool, id: &Uuid) -> Result<bool> {
        let result = sqlx::query("DELETE FROM iptv_sources WHERE id = $1")
            .bind(id)
            .execute(db)
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

#[derive(Debug, Clone, default2::Default, Serialize, Deserialize, sqlx::FromRow)]
pub struct EpgSource {
    #[default(get_uuid())]
    pub id: Uuid,
    pub name: String,
    pub url: String,
    pub refresh_interval: String,
}

impl EpgSource {
    pub async fn get_all(db: &SqlitePool) -> Result<Vec<Self>> {
        Ok(
            sqlx::query_as::<_, Self>("SELECT * FROM epg_sources ORDER BY name")
                .fetch_all(db)
                .await?,
        )
    }

    pub async fn get_by_id(db: &SqlitePool, id: &Uuid) -> Result<Option<Self>> {
        Ok(
            sqlx::query_as::<_, Self>("SELECT * FROM epg_sources WHERE id = $1")
                .bind(id)
                .fetch_optional(db)
                .await?,
        )
    }

    pub async fn save(&self, db: &SqlitePool) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO epg_sources (id, name, url, refresh_interval)
            VALUES ($1, $2, $3, $4)
            ON CONFLICT (id) DO UPDATE SET
                name             = excluded.name,
                url              = excluded.url,
                refresh_interval = excluded.refresh_interval
            "#,
        )
        .bind(self.id)
        .bind(&self.name)
        .bind(&self.url)
        .bind(&self.refresh_interval)
        .execute(db)
        .await?;
        Ok(())
    }

    pub async fn delete(db: &SqlitePool, id: &Uuid) -> Result<bool> {
        let result = sqlx::query("DELETE FROM epg_sources WHERE id = $1")
            .bind(id)
            .execute(db)
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

/// What a provider entry is matched to a library item by, besides the title.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct MatchKeys {
    #[sqlx(rename = "tmdb_id")]
    tmdb: Option<i64>,
    year: Option<i64>,
}

/// One version of a library item offered from an add-on's provider list.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct IptvVersion {
    /// The provider's name for it, shown as the version's name.
    pub name: String,
    pub url: String,
    /// Unix time the panel added it.
    pub added: Option<i64>,
    /// Frame width from the panel's media info (episodes only).
    pub width: Option<i64>,
    /// The provider's name for the series, whose tags (e.g. an audio
    /// language) apply to each episode (episodes only).
    pub series_name: Option<String>,
    #[sqlx(flatten)]
    keys: MatchKeys,
}

#[cfg(test)]
impl IptvVersion {
    pub(crate) fn for_test(
        name: &str,
        url: &str,
        added: Option<i64>,
        width: Option<i64>,
        series_name: Option<&str>,
    ) -> Self {
        Self {
            name: name.to_string(),
            url: url.to_string(),
            added,
            width,
            series_name: series_name.map(str::to_string),
            keys: MatchKeys {
                tmdb: None,
                year: None,
            },
        }
    }
}

impl AsRef<MatchKeys> for IptvVersion {
    fn as_ref(&self) -> &MatchKeys {
        &self.keys
    }
}

/// Keep the rows a library item matches: those carrying its TMDB id if any
/// do, otherwise those with its year (the query already matched the title)
/// unless both sides have a TMDB id and they differ.
fn matching<T: AsRef<MatchKeys>>(
    rows: Vec<T>,
    tmdb: Option<i64>,
    year: Option<i32>,
) -> Vec<T> {
    if tmdb.is_some()
        && rows
            .iter()
            .any(|r| {
                r.as_ref()
                    .tmdb
                    == tmdb
            })
    {
        return rows
            .into_iter()
            .filter(|r| {
                r.as_ref()
                    .tmdb
                    == tmdb
            })
            .collect();
    }
    rows.into_iter()
        .filter(|r| {
            let keys = r.as_ref();
            year.is_some()
                && keys.year == year.map(i64::from)
                && (tmdb.is_none()
                    || keys
                        .tmdb
                        .is_none())
        })
        .collect()
}

/// A VOD movie row matched to a library movie.
#[derive(sqlx::FromRow)]
struct VodRow {
    vod_id: Option<String>,
    details_read: bool,
    name: String,
    url: String,
    added: Option<i64>,
    #[sqlx(flatten)]
    keys: MatchKeys,
}

impl AsRef<MatchKeys> for VodRow {
    fn as_ref(&self) -> &MatchKeys {
        &self.keys
    }
}

/// What the add-on has for a library movie.
#[derive(Debug, Default)]
pub struct VodLookup {
    pub versions: Vec<IptvVersion>,
    /// Stream ids of the copies that match a library movie with a TMDB id by
    /// title and year only, the list giving none and their details
    /// (`get_vod_info`) not read yet: they may be another film of that name.
    pub unconfirmed: Vec<String>,
}

/// An Xtream add-on's VOD movies, filled by Refresh IPTV. Stored in
/// `iptv_items`, the add-on's own index, as `kind = 'movie'`, one row per
/// provider stream id.
pub struct IptvVod;

impl IptvVod {
    /// Two index searches, one per rule; the second skips rows the first
    /// already returned.
    const FIND_SQL: &str = "SELECT vod_id, details_read, name, url, added, \
         tmdb_id, year FROM iptv_items \
         WHERE addon_id = ?1 AND kind = 'movie' AND tmdb_id = ?2 \
         UNION ALL \
         SELECT vod_id, details_read, name, url, added, \
         tmdb_id, year FROM iptv_items \
         WHERE addon_id = ?1 AND kind = 'movie' AND title_key = ?3 AND year = ?4 \
         AND (?2 IS NULL OR tmdb_id IS NOT ?2)";

    /// `settings` key prefix of the hash of each add-on's stored list.
    const HASH_KEY_PREFIX: &str = "iptv_vod_hash:";

    fn hash_key(addon_id: Uuid) -> String {
        format!("{}{}", Self::HASH_KEY_PREFIX, addon_id.simple())
    }

    /// A hash of what `replace` stores from `entries`, in order.
    fn list_hash(entries: &[crate::iptv::VodEntry]) -> String {
        use sha2::Digest;
        let mut hasher = sha2::Sha256::new();
        for e in entries {
            hasher.update(
                e.tmdb
                    .unwrap_or(0)
                    .to_le_bytes(),
            );
            hasher.update(
                e.year
                    .map_or(i64::MIN, i64::from)
                    .to_le_bytes(),
            );
            hasher.update(
                e.added
                    .unwrap_or(i64::MIN)
                    .to_le_bytes(),
            );
            for field in [&e.name, &e.url, &e.vod_id] {
                hasher.update((field.len() as u64).to_le_bytes());
                hasher.update(field.as_bytes());
            }
        }
        format!("{:x}", hasher.finalize())
    }

    /// Store the provider's VOD list: each movie updated in place by its
    /// stream id, keeping the TMDB id read from its details when the list
    /// still has none, and movies no longer listed dropped. Unchanged rows
    /// are not rewritten. Writes nothing and returns `false` when the list
    /// is the one already stored.
    pub async fn replace(
        db: &SqlitePool,
        addon_id: Uuid,
        entries: &[crate::iptv::VodEntry],
    ) -> Result<bool> {
        let key = Self::hash_key(addon_id);
        let hash = Self::list_hash(entries);
        if crate::db::Settings::get(db, &key)
            .await?
            .is_some_and(|stored| stored == hash)
        {
            return Ok(false);
        }
        let mut tx = db
            .begin()
            .await?;
        for chunk in entries.chunks(500) {
            let mut query = sqlx::QueryBuilder::new(
                "INSERT INTO iptv_items \
                 (addon_id, kind, vod_id, tmdb_id, title_key, year, name, url, added) ",
            );
            query.push_values(chunk, |mut b, e| {
                let (title, _) = crate::iptv::xtream::split_title_year(&e.name);
                b.push_bind(addon_id)
                    .push_bind("movie")
                    .push_bind(&e.vod_id)
                    .push_bind(e.tmdb)
                    .push_bind(crate::iptv::xtream::title_key(title))
                    .push_bind(e.year)
                    .push_bind(&e.name)
                    .push_bind(&e.url)
                    .push_bind(e.added);
            });
            // The list's TMDB id wins; without one, the id read from the
            // details (if any) stays.
            query.push(
                " ON CONFLICT (addon_id, vod_id) WHERE kind = 'movie' DO UPDATE SET \
                 tmdb_id = CASE WHEN excluded.tmdb_id IS NOT NULL THEN excluded.tmdb_id \
                 WHEN details_read = 1 THEN tmdb_id END, \
                 title_key = excluded.title_key, year = excluded.year, \
                 name = excluded.name, url = excluded.url, added = excluded.added \
                 WHERE (excluded.tmdb_id IS NOT NULL AND tmdb_id IS NOT excluded.tmdb_id) \
                 OR (excluded.tmdb_id IS NULL AND details_read = 0 AND tmdb_id IS NOT NULL) \
                 OR title_key IS NOT excluded.title_key OR year IS NOT excluded.year \
                 OR name IS NOT excluded.name OR url IS NOT excluded.url \
                 OR added IS NOT excluded.added",
            );
            query
                .build()
                .execute(&mut *tx)
                .await?;
        }
        let listed: std::collections::HashSet<&str> = entries
            .iter()
            .map(|e| {
                e.vod_id
                    .as_str()
            })
            .collect();
        let stored: Vec<String> = sqlx::query_scalar(
            "SELECT vod_id FROM iptv_items WHERE addon_id = ?1 AND kind = 'movie'",
        )
        .bind(addon_id)
        .fetch_all(&mut *tx)
        .await?;
        let gone: Vec<&String> = stored
            .iter()
            .filter(|id| !listed.contains(id.as_str()))
            .collect();
        for chunk in gone.chunks(500) {
            let mut query =
                sqlx::QueryBuilder::new("DELETE FROM iptv_items WHERE addon_id = ");
            query
                .push_bind(addon_id)
                .push(" AND kind = 'movie' AND vod_id IN (");
            let mut ids = query.separated(", ");
            for id in chunk {
                ids.push_bind(*id);
            }
            query.push(")");
            query
                .build()
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) \
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        )
        .bind(&key)
        .bind(&hash)
        .execute(&mut *tx)
        .await?;
        tx.commit()
            .await?;
        Ok(true)
    }

    /// Record what a movie's details (`get_vod_info`) say its TMDB id is
    /// (`None`: they have none either), so they are not read again. Returns
    /// `false`, writing nothing, when the movie is no longer listed.
    pub async fn save_details_tmdb(
        db: &SqlitePool,
        addon_id: Uuid,
        vod_id: &str,
        tmdb: Option<i64>,
    ) -> Result<bool> {
        let stored = sqlx::query(
            "UPDATE iptv_items SET tmdb_id = COALESCE(tmdb_id, ?3), details_read = 1 \
             WHERE addon_id = ?1 AND kind = 'movie' AND vod_id = ?2",
        )
        .bind(addon_id)
        .bind(vod_id)
        .bind(tmdb)
        .execute(db)
        .await?;
        Ok(stored.rows_affected() > 0)
    }

    /// Drop everything the add-on's index holds: movies, series and
    /// episodes, and the VOD list hash.
    pub async fn clear(db: &SqlitePool, addon_id: Uuid) -> Result<()> {
        let mut tx = db
            .begin()
            .await?;
        sqlx::query("DELETE FROM iptv_items WHERE addon_id = ?1")
            .bind(addon_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM settings WHERE key = ?1")
            .bind(Self::hash_key(addon_id))
            .execute(&mut *tx)
            .await?;
        tx.commit()
            .await?;
        Ok(())
    }

    /// Drop the list hashes of add-ons that no longer exist (their rows went
    /// with them).
    pub async fn prune_hashes(db: &SqlitePool) -> Result<u64> {
        let removed = sqlx::query(
            "DELETE FROM settings WHERE key LIKE 'iptv_vod_hash:%' \
             AND substr(key, 15) NOT IN (SELECT lower(hex(id)) FROM addons)",
        )
        .execute(db)
        .await?;
        Ok(removed.rows_affected())
    }

    /// The add-on's VOD copies of a library movie: matched by TMDB id, else
    /// by normalized title and year. One indexed query. `unconfirmed` names
    /// the title-and-year matches whose details could still rule them out.
    pub async fn find(
        db: &SqlitePool,
        addon_id: Uuid,
        tmdb: Option<i64>,
        title: &str,
        year: Option<i32>,
    ) -> Result<VodLookup> {
        let key = year.and(crate::iptv::xtream::title_key(title));
        if tmdb.is_none() && key.is_none() {
            return Ok(VodLookup::default());
        }
        let rows = sqlx::query_as::<_, VodRow>(Self::FIND_SQL)
            .bind(addon_id)
            .bind(tmdb)
            .bind(key)
            .bind(year)
            .fetch_all(db)
            .await?;
        let mut lookup = VodLookup::default();
        for row in matching(rows, tmdb, year) {
            if tmdb.is_some()
                && row
                    .keys
                    .tmdb
                    .is_none()
                && !row.details_read
                && let Some(vod_id) = row.vod_id
            {
                lookup
                    .unconfirmed
                    .push(vod_id);
            }
            lookup
                .versions
                .push(IptvVersion {
                    name: row.name,
                    url: row.url,
                    added: row.added,
                    width: None,
                    series_name: None,
                    keys: row.keys,
                });
        }
        Ok(lookup)
    }
}

/// A provider series matched to a library series, with the episode asked
/// for when the add-on has it.
#[derive(sqlx::FromRow)]
struct EpisodeRow {
    series_id: String,
    episodes_read: bool,
    last_modified: Option<String>,
    read_modified: Option<String>,
    name: Option<String>,
    url: Option<String>,
    added: Option<i64>,
    width: Option<i64>,
    series_name: Option<String>,
    #[sqlx(flatten)]
    keys: MatchKeys,
}

impl AsRef<MatchKeys> for EpisodeRow {
    fn as_ref(&self) -> &MatchKeys {
        &self.keys
    }
}

impl EpisodeRow {
    /// Its episodes were never read, or the provider changed the series
    /// since. A list without `last_modified` counts as unchanged.
    fn stale(&self) -> bool {
        !self.episodes_read
            || (self
                .last_modified
                .is_some()
                && self.read_modified != self.last_modified)
    }
}

/// A provider series to read the episodes of, at the list revision
/// (`last_modified`) the read starts from.
#[derive(Debug, Clone, PartialEq)]
pub struct SeriesRead {
    pub series_id: String,
    pub last_modified: Option<String>,
}

/// What the add-on has for a library episode.
#[derive(Debug, Default)]
pub struct EpisodeLookup {
    pub versions: Vec<IptvVersion>,
    /// Matched provider series whose episodes are unread or out of date, so
    /// the episode may be missing only because they weren't read yet.
    pub stale: Vec<SeriesRead>,
}

/// An Xtream add-on's series and their episodes, in `iptv_items` as
/// `kind = 'series'` and `'episode'`. Refresh IPTV stores the whole series
/// list; a series' episodes are read the first time one is asked for, and
/// again when the provider changes the series.
pub struct IptvSeries;

impl IptvSeries {
    /// One query per rule, like [`IptvVod::FIND_SQL`]; a matched series
    /// without the episode still comes back (episode columns NULL) so it
    /// keeps its precedence, and says whether its episodes are current.
    const FIND_SQL: &str = "SELECT s.series_id, s.episodes_read, s.last_modified, s.read_modified, \
         e.name, e.url, e.added, e.width, s.name AS series_name, \
         s.tmdb_id, s.year FROM iptv_items s \
         LEFT JOIN iptv_items e ON e.kind = 'episode' AND e.addon_id = s.addon_id \
         AND e.series_id = s.series_id AND e.season = ?5 AND e.episode = ?6 \
         WHERE s.addon_id = ?1 AND s.kind = 'series' AND s.tmdb_id = ?2 \
         UNION ALL \
         SELECT s.series_id, s.episodes_read, s.last_modified, s.read_modified, \
         e.name, e.url, e.added, e.width, s.name AS series_name, \
         s.tmdb_id, s.year FROM iptv_items s \
         LEFT JOIN iptv_items e ON e.kind = 'episode' AND e.addon_id = s.addon_id \
         AND e.series_id = s.series_id AND e.season = ?5 AND e.episode = ?6 \
         WHERE s.addon_id = ?1 AND s.kind = 'series' AND s.title_key = ?3 AND s.year = ?4 \
         AND (?2 IS NULL OR s.tmdb_id IS NOT ?2)";

    /// Store the provider's series list: each series' match keys and
    /// `last_modified`, leaving what was read of its episodes. Series no
    /// longer listed are dropped with their episodes. Unchanged rows are not
    /// rewritten.
    pub async fn save_list(
        db: &SqlitePool,
        addon_id: Uuid,
        listed: &[crate::iptv::SeriesEntry],
    ) -> Result<()> {
        let mut tx = db
            .begin()
            .await?;
        for chunk in listed.chunks(500) {
            let mut query = sqlx::QueryBuilder::new(
                "INSERT INTO iptv_items \
                 (addon_id, kind, series_id, tmdb_id, title_key, year, last_modified, name) ",
            );
            query.push_values(chunk, |mut b, s| {
                let (title, _) = crate::iptv::xtream::split_title_year(&s.name);
                b.push_bind(addon_id)
                    .push_bind("series")
                    .push_bind(&s.series_id)
                    .push_bind(s.tmdb)
                    .push_bind(crate::iptv::xtream::title_key(title))
                    .push_bind(s.year)
                    .push_bind(&s.last_modified)
                    .push_bind(&s.name);
            });
            query.push(
                " ON CONFLICT (addon_id, series_id) WHERE kind = 'series' DO UPDATE SET \
                 tmdb_id = excluded.tmdb_id, title_key = excluded.title_key, \
                 year = excluded.year, last_modified = excluded.last_modified, \
                 name = excluded.name \
                 WHERE tmdb_id IS NOT excluded.tmdb_id OR title_key IS NOT excluded.title_key \
                 OR year IS NOT excluded.year OR last_modified IS NOT excluded.last_modified \
                 OR name IS NOT excluded.name",
            );
            query
                .build()
                .execute(&mut *tx)
                .await?;
        }
        let listed_ids: std::collections::HashSet<&str> = listed
            .iter()
            .map(|s| {
                s.series_id
                    .as_str()
            })
            .collect();
        let stored: Vec<String> = sqlx::query_scalar(
            "SELECT series_id FROM iptv_items WHERE addon_id = ?1 AND kind = 'series'",
        )
        .bind(addon_id)
        .fetch_all(&mut *tx)
        .await?;
        let gone: Vec<&String> = stored
            .iter()
            .filter(|id| !listed_ids.contains(id.as_str()))
            .collect();
        for chunk in gone.chunks(500) {
            let mut query =
                sqlx::QueryBuilder::new("DELETE FROM iptv_items WHERE addon_id = ");
            query
                .push_bind(addon_id)
                .push(" AND kind IN ('series', 'episode') AND series_id IN (");
            let mut ids = query.separated(", ");
            for id in chunk {
                ids.push_bind(*id);
            }
            query.push(")");
            query
                .build()
                .execute(&mut *tx)
                .await?;
        }
        tx.commit()
            .await?;
        Ok(())
    }

    /// Series whose episodes were read before and that the provider changed
    /// since: a refresh reads them again, so series in use stay current
    /// without waiting for the next request.
    pub async fn changed_since_read(
        db: &SqlitePool,
        addon_id: Uuid,
    ) -> Result<Vec<SeriesRead>> {
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT series_id, last_modified FROM iptv_items WHERE addon_id = ?1 \
             AND kind = 'series' AND episodes_read = 1 AND last_modified IS NOT NULL \
             AND read_modified IS NOT last_modified",
        )
        .bind(addon_id)
        .fetch_all(db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(series_id, last_modified)| SeriesRead {
                series_id,
                last_modified,
            })
            .collect())
    }

    /// Replace a listed series' episodes with `episodes`, recorded as read
    /// at `read.last_modified`, the list revision the read started from. A
    /// refresh that stored a newer revision meanwhile leaves the series
    /// stale, so it is read again. Returns `false`, writing nothing, when the
    /// series is no longer listed (a refresh dropped it meanwhile).
    pub async fn save_episodes(
        db: &SqlitePool,
        addon_id: Uuid,
        read: &SeriesRead,
        episodes: &[crate::iptv::EpisodeEntry],
    ) -> Result<bool> {
        let series_id = read
            .series_id
            .as_str();
        let mut tx = db
            .begin()
            .await?;
        let listed = sqlx::query(
            "UPDATE iptv_items SET episodes_read = 1, read_modified = ?3 \
             WHERE addon_id = ?1 AND kind = 'series' AND series_id = ?2",
        )
        .bind(addon_id)
        .bind(series_id)
        .bind(&read.last_modified)
        .execute(&mut *tx)
        .await?;
        if listed.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query(
            "DELETE FROM iptv_items WHERE addon_id = ?1 AND kind = 'episode' AND series_id = ?2",
        )
        .bind(addon_id)
        .bind(series_id)
        .execute(&mut *tx)
        .await?;
        for chunk in episodes.chunks(500) {
            let mut query = sqlx::QueryBuilder::new(
                "INSERT INTO iptv_items \
                 (addon_id, kind, series_id, season, episode, name, url, added, width) ",
            );
            query.push_values(chunk, |mut b, e| {
                b.push_bind(addon_id)
                    .push_bind("episode")
                    .push_bind(series_id)
                    .push_bind(e.season)
                    .push_bind(e.episode)
                    .push_bind(&e.name)
                    .push_bind(&e.url)
                    .push_bind(e.added)
                    .push_bind(e.width);
            });
            query
                .build()
                .execute(&mut *tx)
                .await?;
        }
        tx.commit()
            .await?;
        Ok(true)
    }

    /// The add-on's copies of a library episode: its series matched like a
    /// VOD movie, then the episode by season and episode number. One query.
    /// When there is none, `stale` names the matched series worth reading.
    pub async fn find_episode(
        db: &SqlitePool,
        addon_id: Uuid,
        series_tmdb: Option<i64>,
        series_title: &str,
        series_year: Option<i32>,
        season: i64,
        episode: i64,
    ) -> Result<EpisodeLookup> {
        let key = series_year.and(crate::iptv::xtream::title_key(series_title));
        if series_tmdb.is_none() && key.is_none() {
            return Ok(EpisodeLookup::default());
        }
        let rows = sqlx::query_as::<_, EpisodeRow>(Self::FIND_SQL)
            .bind(addon_id)
            .bind(series_tmdb)
            .bind(key)
            .bind(series_year)
            .bind(season)
            .bind(episode)
            .fetch_all(db)
            .await?;
        let mut lookup = EpisodeLookup::default();
        for row in matching(rows, series_tmdb, series_year) {
            if row.stale() {
                lookup
                    .stale
                    .push(SeriesRead {
                        series_id: row
                            .series_id
                            .clone(),
                        last_modified: row
                            .last_modified
                            .clone(),
                    });
            }
            if let (Some(name), Some(url)) = (row.name, row.url) {
                lookup
                    .versions
                    .push(IptvVersion {
                        name,
                        url,
                        added: row.added,
                        width: row.width,
                        series_name: row.series_name,
                        keys: row.keys,
                    });
            }
        }
        Ok(lookup)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iptv::{EpisodeEntry, SeriesEntry, VodEntry};

    async fn migrated(url: &str) -> SqlitePool {
        let db = crate::db::connect(url, 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        db
    }

    /// Any add-on row; the migrations seed a few.
    async fn some_addon(db: &SqlitePool) -> Uuid {
        sqlx::query_scalar("SELECT id FROM addons LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap()
    }

    fn vod(name: &str, tmdb: Option<i64>, year: Option<i32>) -> VodEntry {
        VodEntry {
            name: name.into(),
            url: format!("http://vod/{name}"),
            tmdb,
            year,
            added: None,
            vod_id: name.into(),
        }
    }

    async fn names(
        db: &SqlitePool,
        addon: Uuid,
        tmdb: Option<i64>,
        title: &str,
        year: Option<i32>,
    ) -> Vec<String> {
        IptvVod::find(db, addon, tmdb, title, year)
            .await
            .unwrap()
            .versions
            .into_iter()
            .map(|v| v.name)
            .collect()
    }

    #[tokio::test]
    async fn a_vod_movie_matches_by_tmdb_id_then_by_title_and_year() {
        let db = migrated("sqlite::memory:").await;
        let addon = some_addon(&db).await;
        IptvVod::replace(
            &db,
            addon,
            &[
                vod("Dune (2021)", Some(438631), Some(2021)),
                vod("Dune 4K", Some(438631), None),
                vod("Dune", None, Some(1984)),
                vod("Spider Man: No Way Home", None, Some(2021)),
                vod("Heat", Some(949), Some(1995)),
            ],
        )
        .await
        .unwrap();

        // The TMDB id wins over the title, and finds every copy.
        assert_eq!(
            names(&db, addon, Some(438631), "Dune", Some(2021)).await,
            ["Dune (2021)", "Dune 4K"]
        );
        // Without an id match: exact title (punctuation and case aside) and year.
        assert_eq!(names(&db, addon, None, "Dune", Some(1984)).await, ["Dune"]);
        assert_eq!(
            names(
                &db,
                addon,
                Some(634649),
                "Spider-Man: No Way Home",
                Some(2021)
            )
            .await,
            ["Spider Man: No Way Home"]
        );
        // Wrong year, missing year, another TMDB id, or another add-on: no match.
        assert!(
            names(&db, addon, None, "Dune", Some(2000))
                .await
                .is_empty()
        );
        assert!(
            names(&db, addon, None, "Dune", None)
                .await
                .is_empty()
        );
        assert!(
            names(&db, addon, Some(1), "Heat", Some(1995))
                .await
                .is_empty()
        );
        assert!(
            names(&db, addon, None, "Dune Part Two", Some(2024))
                .await
                .is_empty()
        );
        assert!(
            names(&db, Uuid::new_v4(), Some(949), "Heat", Some(1995))
                .await
                .is_empty()
        );

        // A refresh replaces the add-on's list.
        IptvVod::replace(&db, addon, &[vod("Heat", Some(949), Some(1995))])
            .await
            .unwrap();
        assert!(
            names(&db, addon, Some(438631), "Dune", Some(2021))
                .await
                .is_empty()
        );
        assert_eq!(
            names(&db, addon, Some(949), "Heat", Some(1995)).await,
            ["Heat"]
        );
    }

    /// An unchanged list is not written again; its hash lives in `settings`
    /// and goes with the list.
    #[tokio::test]
    async fn a_list_refresh_keeps_details_answers_and_drops_unlisted_copies() {
        let db = migrated("sqlite::memory:").await;
        let addon = some_addon(&db).await;
        let unconfirmed = |tmdb| {
            let db = db.clone();
            async move {
                IptvVod::find(&db, addon, tmdb, "Halloween", Some(2018))
                    .await
                    .unwrap()
                    .unconfirmed
            }
        };
        let list = [
            vod("Halloween (2018)", None, Some(2018)),
            VodEntry {
                vod_id: "2".into(),
                url: "http://vod/2".into(),
                ..vod("Halloween (2018)", None, Some(2018))
            },
        ];
        IptvVod::replace(&db, addon, &list)
            .await
            .unwrap();
        let (a, b) = (&list[0].vod_id, &list[1].vod_id);
        // Only a movie with a TMDB id has anything to confirm.
        assert_eq!(unconfirmed(Some(424139)).await, [a.clone(), b.clone()]);
        assert!(
            unconfirmed(None)
                .await
                .is_empty()
        );
        assert!(
            IptvVod::save_details_tmdb(&db, addon, a, Some(1015))
                .await
                .unwrap()
        );
        assert!(
            IptvVod::save_details_tmdb(&db, addon, b, None)
                .await
                .unwrap()
        );
        assert!(
            !IptvVod::save_details_tmdb(&db, addon, "gone", None)
                .await
                .unwrap()
        );
        assert!(
            unconfirmed(Some(424139))
                .await
                .is_empty()
        );
        let urls = || {
            let db = db.clone();
            async move {
                IptvVod::find(&db, addon, Some(424139), "Halloween", Some(2018))
                    .await
                    .unwrap()
                    .versions
                    .into_iter()
                    .map(|v| v.url)
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(urls().await, ["http://vod/2"]);

        // Changed and refreshed: the answers stay with the stream ids.
        let mut changed = list.clone();
        changed[1].url = "http://vod/2.mkv".into();
        IptvVod::replace(&db, addon, &changed)
            .await
            .unwrap();
        assert_eq!(urls().await, ["http://vod/2.mkv"]);
        assert!(
            unconfirmed(Some(424139))
                .await
                .is_empty()
        );
        // The list's own id wins over the details'; an unlisted copy goes.
        let relisted = [vod("Halloween (2018)", Some(424139), Some(2018))];
        IptvVod::replace(&db, addon, &relisted)
            .await
            .unwrap();
        assert_eq!(urls().await, ["http://vod/Halloween (2018)"]);
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM iptv_items WHERE kind = 'movie'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn an_unchanged_vod_list_is_not_rewritten() {
        let db = migrated("sqlite::memory:").await;
        let addon = some_addon(&db).await;
        let list = [
            vod("Heat", Some(949), Some(1995)),
            vod("Dune", None, Some(1984)),
        ];
        let key = IptvVod::hash_key(addon);
        let marker = || async {
            sqlx::query(
                "UPDATE iptv_items SET name = 'marker' WHERE url = 'http://vod/Heat'",
            )
            .execute(&db)
            .await
            .unwrap();
        };
        assert!(
            IptvVod::replace(&db, addon, &list)
                .await
                .unwrap()
        );
        assert!(
            crate::db::Settings::get(&db, &key)
                .await
                .unwrap()
                .is_some()
        );

        // Same list: nothing written, so the marker survives.
        marker().await;
        assert!(
            !IptvVod::replace(&db, addon, &list)
                .await
                .unwrap()
        );
        assert_eq!(
            names(&db, addon, Some(949), "Heat", Some(1995)).await,
            ["marker"]
        );

        // A changed list replaces the rows.
        let changed = [vod("Heat", Some(949), Some(1995))];
        assert!(
            IptvVod::replace(&db, addon, &changed)
                .await
                .unwrap()
        );
        assert_eq!(
            names(&db, addon, Some(949), "Heat", Some(1995)).await,
            ["Heat"]
        );
        assert!(
            names(&db, addon, None, "Dune", Some(1984))
                .await
                .is_empty()
        );

        // Clearing drops the hash too; a gone add-on's hash is pruned.
        IptvVod::clear(&db, addon)
            .await
            .unwrap();
        assert!(
            crate::db::Settings::get(&db, &key)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            IptvVod::replace(&db, addon, &changed)
                .await
                .unwrap()
        );
        let gone = IptvVod::hash_key(Uuid::new_v4());
        crate::db::Settings::set(&db, &gone, "x")
            .await
            .unwrap();
        assert_eq!(
            IptvVod::prune_hashes(&db)
                .await
                .unwrap(),
            1
        );
        assert!(
            crate::db::Settings::get(&db, &gone)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            crate::db::Settings::get(&db, &key)
                .await
                .unwrap()
                .is_some()
        );
    }

    /// A lookup reads the two indexes, never the whole table.
    #[tokio::test]
    async fn a_vod_lookup_uses_the_indexes() {
        use sqlx::Row;
        let db = migrated("sqlite::memory:").await;
        let plan = sqlx::query(&format!("EXPLAIN QUERY PLAN {}", IptvVod::FIND_SQL))
            .bind(Uuid::nil())
            .bind(949_i64)
            .bind("heat")
            .bind(1995_i64)
            .fetch_all(&db)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<String, _>(3))
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(plan.contains("idx_iptv_items_tmdb"), "plan: {plan}");
        assert!(plan.contains("idx_iptv_items_title"), "plan: {plan}");
        assert!(!plan.contains("SCAN"), "plan: {plan}");
    }

    #[tokio::test]
    async fn the_provider_lists_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path()
                .join("remux.db")
                .display()
        );
        let db = migrated(&url).await;
        let addon = some_addon(&db).await;
        IptvVod::replace(&db, addon, &[vod("Heat", Some(949), Some(1995))])
            .await
            .unwrap();
        IptvSeries::save_list(&db, addon, &[series("1", "Dark", None, Some(2017))])
            .await
            .unwrap();
        IptvSeries::save_episodes(&db, addon, &at("1", "1"), &[ep(1, 1, "Secrets")])
            .await
            .unwrap();
        db.close()
            .await;

        let db = migrated(&url).await;
        assert_eq!(
            names(&db, addon, Some(949), "Heat", Some(1995)).await,
            ["Heat"]
        );
        assert_eq!(
            episode_names(&db, addon, None, "Dark", Some(2017), (1, 1)).await,
            ["Secrets"]
        );
    }

    fn series(
        id: &str,
        name: &str,
        tmdb: Option<i64>,
        year: Option<i32>,
    ) -> SeriesEntry {
        SeriesEntry {
            series_id: id.into(),
            name: name.into(),
            tmdb,
            year,
            last_modified: Some("1".into()),
        }
    }

    /// A read of series `id` starting at list revision `last_modified`.
    fn at(id: &str, last_modified: &str) -> SeriesRead {
        SeriesRead {
            series_id: id.into(),
            last_modified: Some(last_modified.into()),
        }
    }

    fn ep(season: i64, episode: i64, name: &str) -> EpisodeEntry {
        EpisodeEntry {
            season,
            episode,
            name: name.into(),
            url: format!("http://ep/{name}"),
            added: None,
            width: None,
        }
    }

    #[tokio::test]
    async fn versions_come_back_with_their_added_time_width_and_series_name() {
        let db = migrated("sqlite::memory:").await;
        let addon = some_addon(&db).await;
        let mut movie = vod("Coco (Lat)", Some(354912), Some(2017));
        movie.added = Some(1_700_000_000);
        IptvVod::replace(&db, addon, &[movie])
            .await
            .unwrap();
        let found = IptvVod::find(&db, addon, Some(354912), "Coco", Some(2017))
            .await
            .unwrap()
            .versions;
        assert_eq!(
            (
                found[0].added,
                found[0].width,
                found[0]
                    .series_name
                    .clone()
            ),
            (Some(1_700_000_000), None, None)
        );

        let mut pilot = ep(1, 1, "Pilot");
        pilot.added = Some(5);
        pilot.width = Some(1920);
        IptvSeries::save_list(
            &db,
            addon,
            &[series("9", "Friends (Lat)", Some(1668), None)],
        )
        .await
        .unwrap();
        IptvSeries::save_episodes(&db, addon, &at("9", "1"), &[pilot])
            .await
            .unwrap();
        let found =
            IptvSeries::find_episode(&db, addon, Some(1668), "Friends", None, 1, 1)
                .await
                .unwrap()
                .versions;
        assert_eq!(
            (
                found[0].added,
                found[0].width,
                found[0]
                    .series_name
                    .as_deref()
            ),
            (Some(5), Some(1920), Some("Friends (Lat)"))
        );
    }

    async fn episode_names(
        db: &SqlitePool,
        addon: Uuid,
        tmdb: Option<i64>,
        title: &str,
        year: Option<i32>,
        number: (i64, i64),
    ) -> Vec<String> {
        IptvSeries::find_episode(db, addon, tmdb, title, year, number.0, number.1)
            .await
            .unwrap()
            .versions
            .into_iter()
            .map(|v| v.name)
            .collect()
    }

    #[tokio::test]
    async fn a_series_episode_matches_like_a_vod_movie() {
        let db = migrated("sqlite::memory:").await;
        let addon = some_addon(&db).await;
        let list = vec![
            series("1", "The Office", Some(2316), Some(2005)),
            series("2", "The Office (2005)", None, Some(2005)),
            series("3", "The Office", Some(2996), Some(2001)),
            series("4", "Dark", None, Some(2017)),
        ];
        IptvSeries::save_list(&db, addon, &list)
            .await
            .unwrap();
        for (id, eps) in [
            ("1", vec![ep(1, 1, "Pilot")]),
            ("2", vec![ep(1, 1, "Pilot EN"), ep(1, 2, "Diversity Day")]),
            ("3", vec![ep(1, 1, "UK Pilot")]),
            ("4", vec![ep(1, 1, "Secrets")]),
        ] {
            assert!(
                IptvSeries::save_episodes(&db, addon, &at(id, "1"), &eps)
                    .await
                    .unwrap()
            );
        }

        // A provider series with the TMDB id wins, even without the episode.
        assert_eq!(
            episode_names(&db, addon, Some(2316), "The Office", Some(2005), (1, 1))
                .await,
            ["Pilot"]
        );
        assert!(
            episode_names(&db, addon, Some(2316), "The Office", Some(2005), (1, 2))
                .await
                .is_empty()
        );
        // No series with the id: title and year, never one with another id.
        assert_eq!(
            episode_names(&db, addon, Some(1), "The Office", Some(2005), (1, 2)).await,
            ["Diversity Day"]
        );
        assert!(
            episode_names(&db, addon, Some(1), "The Office", Some(2001), (1, 1))
                .await
                .is_empty()
        );
        assert_eq!(
            episode_names(&db, addon, Some(70523), "Dark", Some(2017), (1, 1)).await,
            ["Secrets"]
        );
        assert!(
            episode_names(&db, addon, None, "Dark", None, (1, 1))
                .await
                .is_empty()
        );

        // Reading a series again replaces its episodes.
        IptvSeries::save_episodes(&db, addon, &at("4", "1"), &[ep(1, 1, "Secrets v2")])
            .await
            .unwrap();
        assert_eq!(
            episode_names(&db, addon, None, "Dark", Some(2017), (1, 1)).await,
            ["Secrets v2"]
        );
        // A series dropped from the list goes with its episodes, and a read
        // finishing after that stores nothing.
        IptvSeries::save_list(&db, addon, &list[..3])
            .await
            .unwrap();
        assert!(
            episode_names(&db, addon, None, "Dark", Some(2017), (1, 1))
                .await
                .is_empty()
        );
        assert!(
            !IptvSeries::save_episodes(&db, addon, &at("4", "1"), &[ep(1, 1, "Late")])
                .await
                .unwrap()
        );
        let left: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM iptv_items WHERE series_id = '4'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(left, 0);
    }

    /// The add-on keeps its own record of which series' episodes it read
    /// and at which `last_modified`: a lookup names the matched series that
    /// are unread or changed, and a refresh reads again only those read
    /// before.
    #[tokio::test]
    async fn the_index_tracks_which_series_episodes_are_current() {
        let db = migrated("sqlite::memory:").await;
        let addon = some_addon(&db).await;
        let stale = |db: SqlitePool| async move {
            IptvSeries::find_episode(
                &db,
                addon,
                Some(2316),
                "The Office",
                Some(2005),
                1,
                1,
            )
            .await
            .unwrap()
            .stale
        };
        let mut office = series("1", "The Office", Some(2316), Some(2005));
        let dark = series("2", "Dark", None, Some(2017));
        IptvSeries::save_list(&db, addon, &[office.clone(), dark.clone()])
            .await
            .unwrap();

        // Listed but never read: stale, and not a refresh's job.
        assert_eq!(stale(db.clone()).await, [at("1", "1")]);
        assert!(
            IptvSeries::changed_since_read(&db, addon)
                .await
                .unwrap()
                .is_empty()
        );

        // Read: current, also after an unchanged list.
        IptvSeries::save_episodes(&db, addon, &at("1", "1"), &[ep(1, 1, "Pilot")])
            .await
            .unwrap();
        IptvSeries::save_list(&db, addon, &[office.clone(), dark.clone()])
            .await
            .unwrap();
        assert!(
            stale(db.clone())
                .await
                .is_empty()
        );

        // The provider changed it: stale again, and a refresh reads it again.
        // Dark was never read, so a refresh leaves it to the first request.
        office.last_modified = Some("2".into());
        IptvSeries::save_list(&db, addon, &[office.clone(), dark.clone()])
            .await
            .unwrap();
        assert_eq!(stale(db.clone()).await, [at("1", "2")]);
        assert_eq!(
            IptvSeries::changed_since_read(&db, addon)
                .await
                .unwrap(),
            [at("1", "2")]
        );
        IptvSeries::save_episodes(&db, addon, &at("1", "2"), &[ep(1, 1, "Pilot")])
            .await
            .unwrap();
        assert!(
            IptvSeries::changed_since_read(&db, addon)
                .await
                .unwrap()
                .is_empty()
        );

        // A read that started at revision 2 finishes after a refresh stored
        // revision 3: it is recorded as read at 2, so the series stays stale
        // and is read again.
        office.last_modified = Some("3".into());
        IptvSeries::save_list(&db, addon, &[office, dark])
            .await
            .unwrap();
        IptvSeries::save_episodes(&db, addon, &at("1", "2"), &[ep(1, 1, "Pilot")])
            .await
            .unwrap();
        assert_eq!(stale(db.clone()).await, [at("1", "3")]);
        assert_eq!(
            IptvSeries::changed_since_read(&db, addon)
                .await
                .unwrap(),
            [at("1", "3")]
        );
    }

    #[tokio::test]
    async fn an_episode_lookup_uses_the_indexes() {
        use sqlx::Row;
        let db = migrated("sqlite::memory:").await;
        let plan = sqlx::query(&format!("EXPLAIN QUERY PLAN {}", IptvSeries::FIND_SQL))
            .bind(Uuid::nil())
            .bind(2316_i64)
            .bind("the office")
            .bind(2005_i64)
            .bind(1_i64)
            .bind(1_i64)
            .fetch_all(&db)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<String, _>(3))
            .collect::<Vec<_>>()
            .join(" | ");
        for index in [
            "idx_iptv_items_tmdb",
            "idx_iptv_items_title",
            "idx_iptv_items_episode",
        ] {
            assert!(plan.contains(index), "{index} missing; plan: {plan}");
        }
        assert!(!plan.contains("SCAN"), "plan: {plan}");
    }
}
