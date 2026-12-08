//! Catalogs an admin defines as a TMDB discover query, in the TMDB addon's
//! `discover_catalogs` option. Each one is a catalog like the built-in TMDB
//! ones: the library refresh imports it on its own schedule, collections and
//! smart collections (the `catalog` rule, `CatalogOrder` sort) are built on
//! it, and views read the stored members, never TMDB.

use anyhow::{Result, bail};
use chrono::NaiveDate;
use futures::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use tracing::warn;
use uuid::Uuid;

use super::{movie_result_to_stub, series_result_to_stub};
use crate::{
    addons::{
        CatalogCompleteness, CatalogInfo, CatalogStream, catalog_window::YearlyWindow,
    },
    db, sdks,
};

/// Addon config key holding the definitions, a JSON array.
pub const CFG_KEY: &str = "discover_catalogs";
/// Local catalog id prefix, so a definition can never shadow a built-in.
const ID_PREFIX: &str = "discover:";
/// TMDB serves discover pages 1 to 500 only.
pub const TMDB_LAST_PAGE: u32 = 500;

/// A library-only catalog stops paging after this many pages in a row
/// without a library match, unless set per catalog.
pub const DEFAULT_MAX_EMPTY_PAGES: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiscoverKind {
    Movie,
    Series,
}

impl DiscoverKind {
    fn media_kind(self) -> db::MediaKind {
        match self {
            Self::Movie => db::MediaKind::Movie,
            Self::Series => db::MediaKind::Series,
        }
    }
}

/// One catalog defined as a TMDB discover query. List filters take TMDB's
/// own syntax: `,` for all of, `|` for any of (`"182804|244147"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoverCatalog {
    /// Stable id; renaming it starts a new catalog.
    pub id: String,
    pub name: String,
    pub kind: DiscoverKind,
    pub with_keywords: Option<String>,
    pub without_keywords: Option<String>,
    pub with_genres: Option<String>,
    pub without_genres: Option<String>,
    /// Series only.
    pub with_networks: Option<String>,
    /// Series only: TMDB show types, `0` Documentary, `1` News, `2`
    /// Miniseries, `3` Reality, `4` Scripted, `5` Talk Show, `6` Video.
    pub with_type: Option<String>,
    pub with_companies: Option<String>,
    /// Movies only.
    pub with_people: Option<String>,
    pub with_origin_country: Option<String>,
    pub with_original_language: Option<String>,
    /// Movies only: release dates (and popularity) of this country.
    pub region: Option<String>,
    /// Country whose streaming offers `with_watch_providers` and
    /// `with_watch_monetization_types` refer to.
    pub watch_region: Option<String>,
    pub with_watch_providers: Option<String>,
    pub with_watch_monetization_types: Option<String>,
    /// First release (movies) or first air date (series) on or after.
    pub released_from: Option<NaiveDate>,
    /// First release or first air date on or before.
    pub released_to: Option<NaiveDate>,
    /// Released in the last N days, counted from each refresh.
    pub released_within_days: Option<u32>,
    /// Released more than N days ago, counted from each refresh.
    pub released_before_days: Option<u32>,
    /// TMDB sort, `popularity.desc` when unset.
    pub sort_by: Option<String>,
    pub vote_count_min: Option<u32>,
    pub vote_count_max: Option<u32>,
    pub vote_average_min: Option<f32>,
    /// Runtime in minutes (series: episode runtime).
    pub runtime_min: Option<u32>,
    pub runtime_max: Option<u32>,
    /// Default item cap, changeable per catalog like any other; unset
    /// follows the server's catalog item limit.
    pub cap: Option<i64>,
    /// Most TMDB pages (20 titles each) one refresh reads, all 500 when
    /// unset. Paging stops earlier once the cap is reached.
    pub max_pages: Option<u32>,
    /// Keep only titles already in the library, never add new ones.
    #[serde(default)]
    pub library_only: bool,
    /// With `library_only`: stop after this many pages in a row without a
    /// library match (default 5).
    pub max_empty_pages: Option<u32>,
    /// Days of the year the catalog is in season.
    pub window: Option<YearlyWindow>,
}

/// Reads the definitions from the addon config. The dashboard stores the
/// option as text, so a JSON string is accepted as well as an array; an
/// invalid definition rejects the whole config, so a typo is reported when
/// it is saved instead of silently dropping a catalog.
pub fn parse_cfg(cfg: &serde_json::Value) -> Result<Vec<DiscoverCatalog>> {
    let catalogs: Vec<DiscoverCatalog> = match cfg.get(CFG_KEY) {
        None | Some(serde_json::Value::Null) => return Ok(vec![]),
        Some(serde_json::Value::String(s))
            if s.trim()
                .is_empty() =>
        {
            return Ok(vec![]);
        }
        Some(serde_json::Value::String(s)) => serde_json::from_str(s)?,
        Some(v) => serde_json::from_value(v.clone())?,
    };
    let mut ids = HashSet::new();
    for c in &catalogs {
        c.check()?;
        if !ids.insert(c.id.as_str()) {
            bail!("discover catalog id '{}' is used twice", c.id);
        }
    }
    Ok(catalogs)
}

/// The definition a `discover:` local catalog id refers to.
pub fn find<'a>(
    catalogs: &'a [DiscoverCatalog],
    local_id: &str,
) -> Option<&'a DiscoverCatalog> {
    let id = local_id.strip_prefix(ID_PREFIX)?;
    catalogs
        .iter()
        .find(|c| c.id == id)
}

impl DiscoverCatalog {
    fn check(&self) -> Result<()> {
        let id = &self.id;
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("discover catalog id '{id}' must be letters, digits, '-' or '_'");
        }
        if self
            .name
            .trim()
            .is_empty()
        {
            bail!("discover catalog '{id}' needs a name");
        }
        let (movie_only, series_only) = match self.kind {
            DiscoverKind::Movie => (
                None,
                self.with_networks
                    .as_ref()
                    .map(|_| "with_networks")
                    .or(self
                        .with_type
                        .as_ref()
                        .map(|_| "with_type")),
            ),
            DiscoverKind::Series => (
                self.with_people
                    .as_ref()
                    .map(|_| "with_people")
                    .or(self
                        .region
                        .as_ref()
                        .map(|_| "region")),
                None,
            ),
        };
        if let Some(field) = movie_only {
            bail!("discover catalog '{id}': {field} is for movies only");
        }
        if let Some(field) = series_only {
            bail!("discover catalog '{id}': {field} is for series only");
        }
        if let Some(pages) = self.max_pages
            && !(1..=TMDB_LAST_PAGE).contains(&pages)
        {
            bail!("discover catalog '{id}': max_pages must be 1 to {TMDB_LAST_PAGE}");
        }
        if let Some(pages) = self.max_empty_pages {
            if !self.library_only {
                bail!("discover catalog '{id}': max_empty_pages needs library_only");
            }
            if !(1..=TMDB_LAST_PAGE).contains(&pages) {
                bail!(
                    "discover catalog '{id}': max_empty_pages must be 1 to {TMDB_LAST_PAGE}"
                );
            }
        }
        for (field, min, max) in [
            ("vote_count", self.vote_count_min, self.vote_count_max),
            ("runtime", self.runtime_min, self.runtime_max),
        ] {
            if let (Some(min), Some(max)) = (min, max)
                && min > max
            {
                bail!("discover catalog '{id}': {field}_min is above {field}_max");
            }
        }
        if let Some(cap) = self.cap
            && cap < 1
        {
            bail!("discover catalog '{id}': cap must be at least 1");
        }
        if let Some(sort) = &self.sort_by
            && !sort
                .rsplit_once('.')
                .is_some_and(|(field, dir)| {
                    !field.is_empty()
                        && field
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c == '_')
                        && matches!(dir, "asc" | "desc")
                })
        {
            bail!(
                "discover catalog '{id}': sort_by '{sort}' is not a TMDB sort (field.asc|desc)"
            );
        }
        Ok(())
    }

    pub fn local_id(&self) -> String {
        format!("{ID_PREFIX}{}", self.id)
    }

    pub fn media_kind(&self) -> db::MediaKind {
        self.kind
            .media_kind()
    }

    pub fn catalog_info(&self) -> CatalogInfo {
        let kind = self.media_kind();
        CatalogInfo {
            // Defined on purpose, so on until switched off.
            default_enabled: true,
            default_max_items: self.cap,
            collection_media_kind: Some(match kind {
                db::MediaKind::Movie => db::CollectionMediaKind::Movie,
                _ => db::CollectionMediaKind::Series,
            }),
            media_kind: Some(kind),
            window: self.window,
            ..CatalogInfo::new(
                self.local_id(),
                self.name
                    .clone(),
            )
        }
    }

    pub fn max_pages(&self) -> u32 {
        self.max_pages
            .unwrap_or(TMDB_LAST_PAGE)
    }

    pub fn max_empty_pages(&self) -> u32 {
        self.max_empty_pages
            .unwrap_or(DEFAULT_MAX_EMPTY_PAGES)
    }

    /// The TMDB request, without the page. `today` anchors
    /// `released_within_days` and `released_before_days`.
    pub fn query(&self, today: NaiveDate) -> sdks::tmdb::DiscoverQuery {
        let date = |d: NaiveDate| {
            d.format("%Y-%m-%d")
                .to_string()
        };
        let from = self
            .released_within_days
            .map(|days| today - chrono::Days::new(days.into()))
            .max(self.released_from)
            .map(date);
        let to = match (
            self.released_before_days
                .map(|days| today - chrono::Days::new(days.into())),
            self.released_to,
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
        .map(date);
        let mut q = sdks::tmdb::DiscoverQuery {
            sort_by: Some(
                self.sort_by
                    .clone()
                    .unwrap_or_else(|| "popularity.desc".into()),
            ),
            with_keywords: self
                .with_keywords
                .clone(),
            without_keywords: self
                .without_keywords
                .clone(),
            with_genres: self
                .with_genres
                .clone(),
            without_genres: self
                .without_genres
                .clone(),
            with_networks: self
                .with_networks
                .clone(),
            with_type: self
                .with_type
                .clone(),
            with_companies: self
                .with_companies
                .clone(),
            with_people: self
                .with_people
                .clone(),
            with_origin_country: self
                .with_origin_country
                .clone(),
            with_original_language: self
                .with_original_language
                .clone(),
            region: self
                .region
                .clone(),
            watch_region: self
                .watch_region
                .clone(),
            with_watch_providers: self
                .with_watch_providers
                .clone(),
            with_watch_monetization_types: self
                .with_watch_monetization_types
                .clone(),
            vote_count_gte: self.vote_count_min,
            vote_count_lte: self.vote_count_max,
            vote_average_gte: self.vote_average_min,
            with_runtime_gte: self.runtime_min,
            with_runtime_lte: self.runtime_max,
            ..Default::default()
        };
        match self.kind {
            DiscoverKind::Movie => {
                q.primary_release_date_gte = from;
                q.primary_release_date_lte = to;
            }
            DiscoverKind::Series => {
                q.first_air_date_gte = from;
                q.first_air_date_lte = to;
            }
        }
        q
    }

    /// The catalog's titles in TMDB's order, reading at most `max_pages`
    /// pages. A failed page ends the stream marked incomplete, so the import
    /// keeps the members it did not see this time.
    pub fn stream(
        &self,
        client: sdks::RestClient<sdks::BearerAuth>,
        db: sqlx::SqlitePool,
        today: NaiveDate,
    ) -> CatalogStream {
        let completeness = CatalogCompleteness::default();
        let pages = discover_pages(
            client,
            self.kind,
            self.query(today),
            self.max_pages(),
            completeness.clone(),
        );
        let stream: std::pin::Pin<Box<dyn Stream<Item = db::Media> + Send>> = if self
            .library_only
        {
            let kind = self.media_kind();
            let max_empty = self.max_empty_pages();
            let failed = completeness.clone();
            Box::pin(
                    pages
                        .then(move |page| {
                            let db = db.clone();
                            let kind = kind.clone();
                            let failed = failed.clone();
                            async move {
                                keep_in_library(&db, &kind, page)
                                    .await
                                    .unwrap_or_else(|e| {
                                        warn!(error = %e, "could not match TMDB discover titles to the library");
                                        failed.mark_incomplete();
                                        vec![]
                                    })
                            }
                        })
                        // Library matches thin out deep in TMDB's order, so
                        // a run of pages without one ends the scan.
                        .scan(0u32, move |empty_run, kept| {
                            *empty_run = if kept.is_empty() { *empty_run + 1 } else { 0 };
                            let go_on = *empty_run < max_empty;
                            futures::future::ready(go_on.then_some(kept))
                        })
                        .flat_map(futures::stream::iter),
                )
        } else {
            Box::pin(pages.flat_map(futures::stream::iter))
        };
        CatalogStream::new(stream, completeness)
    }
}

/// Discover results one page at a time, pages 1 to `last_page` (at most
/// TMDB's 500). Pages are only requested while the consumer pulls, so an
/// import that reached its cap stops paging.
pub fn discover_pages(
    client: sdks::RestClient<sdks::BearerAuth>,
    kind: DiscoverKind,
    query: sdks::tmdb::DiscoverQuery,
    last_page: u32,
    completeness: CatalogCompleteness,
) -> impl Stream<Item = Vec<db::Media>> + Send {
    let last_page = last_page.min(TMDB_LAST_PAGE);
    futures::stream::unfold(
        (client, query, Some(1u32)),
        move |(client, query, maybe_page)| {
            let completeness = completeness.clone();
            async move {
                let page = maybe_page.filter(|p| *p <= last_page)?;
                let page_query = sdks::tmdb::DiscoverQuery {
                    page: Some(page),
                    ..query.clone()
                };
                let (items, total_pages) = match kind {
                    DiscoverKind::Movie => client
                        .execute(sdks::tmdb::DiscoverMovieEndpoint {
                            query: page_query,
                        })
                        .await
                        .map(|r| {
                            (
                                r.results
                                    .into_iter()
                                    .map(movie_result_to_stub)
                                    .collect::<Vec<_>>(),
                                r.total_pages,
                            )
                        }),
                    DiscoverKind::Series => client
                        .execute(sdks::tmdb::DiscoverTvEndpoint { query: page_query })
                        .await
                        .map(|r| {
                            (
                                r.results
                                    .into_iter()
                                    .map(series_result_to_stub)
                                    .collect::<Vec<_>>(),
                                r.total_pages,
                            )
                        }),
                }
                .inspect_err(|e| {
                    warn!(page, error = %e, "TMDB discover page failed");
                    completeness.mark_incomplete();
                })
                .ok()?;
                if items.is_empty() {
                    return None;
                }
                let next = (page < total_pages).then_some(page + 1);
                Some((items, (client, query, next)))
            }
        },
    )
}

/// The titles of `page` that are already in the library, pointed at their
/// stored rows so the import only links them. One indexed lookup per page.
async fn keep_in_library(
    db: &sqlx::SqlitePool,
    kind: &db::MediaKind,
    page: Vec<db::Media>,
) -> Result<Vec<db::Media>> {
    let tmdb_ids: Vec<i64> = page
        .iter()
        .filter_map(|m| {
            m.external_ids
                .tmdb
        })
        .collect();
    if tmdb_ids.is_empty() {
        return Ok(vec![]);
    }
    // The kind is a literal so SQLite can use the partial unique index on
    // (kind, tmdb id).
    let kind_sql = match kind {
        db::MediaKind::Movie => "movie",
        _ => "series",
    };
    let stored: HashMap<i64, Uuid> = sqlx::query_as::<_, (i64, Uuid)>(&format!(
        "SELECT json_extract(external_ids, '$.tmdb'), id FROM media \
         WHERE kind = '{kind_sql}' \
         AND json_extract(external_ids, '$.tmdb') IS NOT NULL \
         AND json_extract(external_ids, '$.tmdb') IN (SELECT value FROM json_each(?))"
    ))
    .bind(serde_json::to_string(&tmdb_ids)?)
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    Ok(page
        .into_iter()
        .filter_map(|mut m| {
            m.id = *stored.get(
                &m.external_ids
                    .tmdb?,
            )?;
            Some(m)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog(json: serde_json::Value) -> DiscoverCatalog {
        let cfg = serde_json::json!({ CFG_KEY: [json] });
        parse_cfg(&cfg)
            .unwrap()
            .remove(0)
    }

    fn page(results: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"page": 1, "total_pages": 1, "total_results": 2, "results": results})
    }

    async fn db() -> (crate::integration_test::TestGuard, sqlx::SqlitePool) {
        let guard = crate::integration_test::new_test_server()
            .await
            .unwrap()
            .1;
        let db = guard
            .0
            .db
            .clone();
        (guard, db)
    }

    #[test]
    fn config_is_read_from_text_and_checked() {
        let text = r#"[{"id": "home", "name": "Home Makeover", "kind": "series",
                        "with_networks": "210|625|4519", "library_only": true, "cap": 300}]"#;
        let parsed = parse_cfg(&serde_json::json!({ CFG_KEY: text })).unwrap();
        assert_eq!(parsed[0].local_id(), "discover:home");
        let info = parsed[0].catalog_info();
        assert!(info.default_enabled);
        assert_eq!(info.default_max_items, Some(300));
        assert_eq!(info.media_kind, Some(db::MediaKind::Series));
        // Unset, the cap follows the server's catalog limit and paging may
        // go as deep as TMDB serves.
        let plain =
            catalog(serde_json::json!({"id": "p", "name": "P", "kind": "movie"}));
        assert_eq!(
            plain
                .catalog_info()
                .default_max_items,
            None
        );
        assert_eq!(plain.max_pages(), TMDB_LAST_PAGE);

        assert!(
            parse_cfg(&serde_json::json!({}))
                .unwrap()
                .is_empty()
        );
        assert!(
            parse_cfg(&serde_json::json!({ CFG_KEY: " " }))
                .unwrap()
                .is_empty()
        );
        for bad in [
            serde_json::json!([{"id": "a b", "name": "x", "kind": "movie"}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie", "with_networks": "210"}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "series", "with_people": "1"}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie", "with_type": "2"}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie",
                                "runtime_min": 90, "runtime_max": 60}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie",
                                "vote_count_min": 900, "vote_count_max": 30}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie", "max_pages": 501}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie", "max_empty_pages": 3}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie",
                                "library_only": true, "max_empty_pages": 0}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie", "sort_by": "popularity"}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie", "typo": 1}]),
            serde_json::json!([{"id": "a", "name": "x", "kind": "movie"},
                               {"id": "a", "name": "y", "kind": "movie"}]),
        ] {
            assert!(
                parse_cfg(&serde_json::json!({ CFG_KEY: bad })).is_err(),
                "{bad} must be rejected"
            );
        }
    }

    /// Every parameter of a definition reaches the TMDB request, the
    /// release window under the kind's own date filter; the relative bounds
    /// count from today and the tighter of the two upper bounds wins.
    #[tokio::test]
    async fn parameters_reach_the_tmdb_request() {
        let tmdb = httpmock::MockServer::start();
        let movies = tmdb.mock(|when, then| {
            when.path("/discover/movie")
                .query_param("page", "1")
                .query_param("sort_by", "vote_average.desc")
                .query_param("with_keywords", "207317")
                .query_param("without_keywords", "9715")
                .query_param("with_genres", "10751|35")
                .query_param("without_genres", "27")
                .query_param("with_companies", "2")
                .query_param("with_people", "287")
                .query_param("with_origin_country", "MX")
                .query_param("with_original_language", "es")
                .query_param("region", "MX")
                .query_param("watch_region", "MX")
                .query_param("with_watch_monetization_types", "flatrate|free")
                .query_param("primary_release_date.gte", "2025-12-01")
                .query_param("primary_release_date.lte", "2026-11-01")
                .query_param("vote_count.gte", "50")
                .query_param("vote_count.lte", "800")
                .query_param("with_runtime.gte", "60")
                .query_param("with_runtime.lte", "100")
                .query_param("vote_average.gte", "6.5");
            then.status(200)
                .json_body(page(serde_json::json!([{"id": 1, "title": "One"}])));
        });
        let tv = tmdb.mock(|when, then| {
            when.path("/discover/tv")
                .query_param("sort_by", "popularity.desc")
                .query_param("with_networks", "210|625")
                .query_param("with_type", "2")
                .query_param("first_air_date.gte", "2025-12-01")
                .query_param("first_air_date.lte", "2026-11-01");
            then.status(200)
                .json_body(page(serde_json::json!([{"id": 2, "name": "Two"}])));
        });
        let (_guard, db) = db().await;
        let client = super::super::tmdb_client("key", &tmdb.base_url()).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();

        let movie = catalog(serde_json::json!({
            "id": "m", "name": "M", "kind": "movie",
            "with_keywords": "207317", "without_keywords": "9715",
            "with_genres": "10751|35", "without_genres": "27",
            "with_companies": "2", "with_people": "287",
            "with_origin_country": "MX", "with_original_language": "es",
            "region": "MX", "watch_region": "MX",
            "with_watch_monetization_types": "flatrate|free",
            "released_from": "2020-01-01", "released_within_days": 365,
            "released_to": "2026-11-30",
            "sort_by": "vote_average.desc", "vote_count_min": 50, "vote_count_max": 800,
            "vote_average_min": 6.5, "runtime_min": 60, "runtime_max": 100,
            "released_before_days": 30
        }));
        let items: Vec<db::Media> = movie
            .stream(client.clone(), db.clone(), today)
            .collect()
            .await;
        movies.assert();
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0]
                .external_ids
                .tmdb,
            Some(1)
        );

        let series = catalog(serde_json::json!({
            "id": "s", "name": "S", "kind": "series",
            "with_networks": "210|625", "with_type": "2", "released_within_days": 365,
            "released_before_days": 30
        }));
        let items: Vec<db::Media> = series
            .stream(client, db, today)
            .collect()
            .await;
        tv.assert();
        assert_eq!(items[0].kind, db::MediaKind::Series);
    }

    /// `max_pages` bounds the paging even when TMDB has more.
    #[tokio::test]
    async fn paging_stops_at_max_pages() {
        let tmdb = httpmock::MockServer::start();
        let pages = tmdb.mock(|when, then| {
            when.path("/discover/movie");
            then.status(200)
                .json_body(serde_json::json!({"page": 1, "total_pages": 50, "total_results": 1000,
                    "results": [{"id": 1, "title": "One"}]}));
        });
        let (_guard, db) = db().await;
        let client = super::super::tmdb_client("key", &tmdb.base_url()).unwrap();
        let def = catalog(
            serde_json::json!({"id": "m", "name": "M", "kind": "movie", "max_pages": 3}),
        );
        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let stream = def.stream(client, db, today);
        let completeness = stream.completeness();
        let n = stream
            .count()
            .await;
        assert_eq!(n, 3);
        pages.assert_hits(3);
        assert!(completeness.is_complete());
    }

    /// A library-only catalog keeps the titles the library has, pointed at
    /// their stored rows, and never yields a new one.
    #[tokio::test]
    async fn library_only_keeps_stored_titles() {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/discover/tv");
            then.status(200)
                .json_body(page(serde_json::json!([
                    {"id": 501, "name": "Not in the library"},
                    {"id": 502, "name": "Fixer Upper"},
                ])));
        });
        let (_guard, db) = db().await;
        let mut stored = db::Media {
            id: Uuid::new_v4(),
            kind: db::MediaKind::Series,
            title: "Fixer Upper".into(),
            external_ids: db::ExternalIds {
                tmdb: Some(502),
                ..Default::default()
            },
            ..Default::default()
        };
        stored
            .save(&db)
            .await
            .unwrap();
        // A movie with the same TMDB id is a different title.
        let mut movie = db::Media {
            id: Uuid::new_v4(),
            kind: db::MediaKind::Movie,
            title: "Movie 501".into(),
            external_ids: db::ExternalIds {
                tmdb: Some(501),
                ..Default::default()
            },
            ..Default::default()
        };
        movie
            .save(&db)
            .await
            .unwrap();

        let client = super::super::tmdb_client("key", &tmdb.base_url()).unwrap();
        let def = catalog(serde_json::json!({
            "id": "home", "name": "Home", "kind": "series", "library_only": true
        }));
        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let items: Vec<db::Media> = def
            .stream(client, db, today)
            .collect()
            .await;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, stored.id);
        assert_eq!(
            items[0]
                .external_ids
                .tmdb,
            Some(502)
        );
    }

    /// A library-only catalog stops after `max_empty_pages` pages in a row
    /// without a library match (default 5) instead of reading all of them.
    #[tokio::test]
    async fn library_only_stops_after_pages_without_a_match() {
        let tmdb = httpmock::MockServer::start();
        let first = tmdb.mock(|when, then| {
            when.path("/discover/movie")
                .query_param("page", "1");
            then.status(200)
                .json_body(serde_json::json!({"page": 1, "total_pages": 500, "total_results": 10000,
                    "results": [{"id": 7, "title": "Stored"}]}));
        });
        let rest = tmdb.mock(|when, then| {
            when.path("/discover/movie");
            then.status(200)
                .json_body(serde_json::json!({"page": 2, "total_pages": 500, "total_results": 10000,
                    "results": [{"id": 8, "title": "Not stored"}]}));
        });
        let (_guard, db) = db().await;
        let mut stored = db::Media {
            id: Uuid::new_v4(),
            kind: db::MediaKind::Movie,
            title: "Stored".into(),
            external_ids: db::ExternalIds {
                tmdb: Some(7),
                ..Default::default()
            },
            ..Default::default()
        };
        stored
            .save(&db)
            .await
            .unwrap();
        let client = super::super::tmdb_client("key", &tmdb.base_url()).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();

        let set = catalog(serde_json::json!({
            "id": "x", "name": "X", "kind": "movie", "library_only": true, "max_empty_pages": 2
        }));
        let items: Vec<db::Media> = set
            .stream(client.clone(), db.clone(), today)
            .collect()
            .await;
        assert_eq!(items.len(), 1);
        first.assert_hits(1);
        rest.assert_hits(2);

        let default = catalog(serde_json::json!({
            "id": "y", "name": "Y", "kind": "movie", "library_only": true
        }));
        let items: Vec<db::Media> = default
            .stream(client, db, today)
            .collect()
            .await;
        assert_eq!(items.len(), 1);
        first.assert_hits(2);
        rest.assert_hits(2 + DEFAULT_MAX_EMPTY_PAGES as usize);
    }

    /// A failed page marks the stream incomplete, so the import keeps the
    /// catalog's members instead of dropping everything it did not see.
    #[tokio::test]
    async fn failed_page_marks_the_stream_incomplete() {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/discover/movie");
            then.status(401)
                .json_body(serde_json::json!({"status_code": 7}));
        });
        let (_guard, db) = db().await;
        let client = super::super::tmdb_client("key", &tmdb.base_url()).unwrap();
        let def = catalog(serde_json::json!({"id": "m", "name": "M", "kind": "movie"}));
        let stream =
            def.stream(client, db, NaiveDate::from_ymd_opt(2026, 12, 1).unwrap());
        let completeness = stream.completeness();
        assert_eq!(
            stream
                .count()
                .await,
            0
        );
        assert!(!completeness.is_complete());
    }
}
