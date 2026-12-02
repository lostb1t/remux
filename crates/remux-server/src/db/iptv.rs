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
    #[sqlx(flatten)]
    keys: MatchKeys,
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

/// An Xtream add-on's VOD movies, filled by Refresh IPTV.
pub struct IptvVod;

impl IptvVod {
    /// Two index searches, one per rule; the second skips rows the first
    /// already returned.
    const FIND_SQL: &str = "SELECT name, url, tmdb_id, year FROM iptv_vod \
         WHERE addon_id = ?1 AND tmdb_id = ?2 \
         UNION ALL \
         SELECT name, url, tmdb_id, year FROM iptv_vod \
         WHERE addon_id = ?1 AND title_key = ?3 AND year = ?4 \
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
            for field in [&e.name, &e.url] {
                hasher.update((field.len() as u64).to_le_bytes());
                hasher.update(field.as_bytes());
            }
        }
        format!("{:x}", hasher.finalize())
    }

    /// Replace an add-on's VOD movies with `entries`. Writes nothing and
    /// returns `false` when the list is the one already stored.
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
        sqlx::query("DELETE FROM iptv_vod WHERE addon_id = ?1")
            .bind(addon_id)
            .execute(&mut *tx)
            .await?;
        for chunk in entries.chunks(500) {
            let mut query = sqlx::QueryBuilder::new(
                "INSERT INTO iptv_vod (addon_id, tmdb_id, title_key, year, name, url) ",
            );
            query.push_values(chunk, |mut b, e| {
                let (title, _) = crate::iptv::xtream::split_title_year(&e.name);
                b.push_bind(addon_id)
                    .push_bind(e.tmdb)
                    .push_bind(crate::iptv::xtream::title_key(title))
                    .push_bind(e.year)
                    .push_bind(&e.name)
                    .push_bind(&e.url);
            });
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

    pub async fn clear(db: &SqlitePool, addon_id: Uuid) -> Result<()> {
        let mut tx = db
            .begin()
            .await?;
        sqlx::query("DELETE FROM iptv_vod WHERE addon_id = ?1")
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
    /// by normalized title and year. One indexed query.
    pub async fn find(
        db: &SqlitePool,
        addon_id: Uuid,
        tmdb: Option<i64>,
        title: &str,
        year: Option<i32>,
    ) -> Result<Vec<IptvVersion>> {
        let key = year.and(crate::iptv::xtream::title_key(title));
        if tmdb.is_none() && key.is_none() {
            return Ok(vec![]);
        }
        let rows = sqlx::query_as::<_, IptvVersion>(Self::FIND_SQL)
            .bind(addon_id)
            .bind(tmdb)
            .bind(key)
            .bind(year)
            .fetch_all(db)
            .await?;
        Ok(matching(rows, tmdb, year))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iptv::VodEntry;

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
                "UPDATE iptv_vod SET name = 'marker' WHERE url = 'http://vod/Heat'",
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
        assert!(plan.contains("idx_iptv_vod_tmdb"), "plan: {plan}");
        assert!(plan.contains("idx_iptv_vod_title"), "plan: {plan}");
        assert!(!plan.contains("SCAN iptv_vod"), "plan: {plan}");
    }

    #[tokio::test]
    async fn the_vod_list_survives_a_restart() {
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
        db.close()
            .await;

        let db = migrated(&url).await;
        assert_eq!(
            names(&db, addon, Some(949), "Heat", Some(1995)).await,
            ["Heat"]
        );
    }
}
