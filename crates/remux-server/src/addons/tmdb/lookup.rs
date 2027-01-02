//! TMDB lookups behind the dashboard's discover catalog editor: search
//! keywords, companies and people by name, list genres and watch providers,
//! and name the ids a stored catalog already holds.

use anyhow::{Result, bail};
use futures::{StreamExt, stream};
use std::{collections::HashSet, time::Duration};

use crate::{
    AppContext,
    sdks::{
        self, CachedEndpoint,
        remux::{GetTmdbNames, TmdbEntity, TmdbMedia, TmdbNamedId},
    },
};

type Client = sdks::RestClient<sdks::BearerAuth>;

const SEARCH_TTL: Duration = Duration::from_secs(3600);
const LIST_TTL: Duration = Duration::from_secs(86400);
/// Longer queries are cut, TMDB matches on the start anyway.
const MAX_QUERY_CHARS: usize = 100;
/// Name lookups in flight at once for one request.
const NAME_LOOKUPS_AT_ONCE: usize = 4;

/// The TMDB client of the server settings, and the metadata language.
pub async fn client(ctx: &AppContext) -> Result<(Client, String)> {
    let (client, config) = super::tmdb_client_from_ctx(ctx).await?;
    let language = config
        .preferred_metadata_language
        .unwrap_or_else(|| "en".to_string());
    Ok((client, language))
}

fn named(entity: sdks::tmdb::NamedEntity) -> TmdbNamedId {
    TmdbNamedId {
        id: entity.id,
        name: entity.name,
    }
}

/// The first page of TMDB matches for `query`; none for a blank query.
pub async fn search(
    client: &Client,
    kind: TmdbEntity,
    query: &str,
) -> Result<Vec<TmdbNamedId>> {
    let query: String = query
        .trim()
        .chars()
        .take(MAX_QUERY_CHARS)
        .collect();
    if query.is_empty() {
        return Ok(vec![]);
    }
    let results = match kind {
        TmdbEntity::Keyword => {
            client
                .execute(
                    sdks::tmdb::KeywordSearchEndpoint { query }.with_cache(SEARCH_TTL),
                )
                .await?
                .results
        }
        TmdbEntity::Company => {
            client
                .execute(
                    sdks::tmdb::CompanySearchEndpoint { query }.with_cache(SEARCH_TTL),
                )
                .await?
                .results
        }
        TmdbEntity::Person => client
            .execute(sdks::tmdb::PersonSearchEndpoint { query }.with_cache(SEARCH_TTL))
            .await?
            .results
            .into_iter()
            .map(|p| sdks::tmdb::NamedEntity {
                id: p.id,
                name: p.name,
            })
            .collect(),
        TmdbEntity::Network => bail!("TMDB has no network search"),
    };
    Ok(results
        .into_iter()
        .map(named)
        .collect())
}

/// Parses the `ids` parameter of [`GetTmdbNames`]: comma separated, also
/// accepting TMDB's `|`, duplicates dropped, at most `MAX_IDS`.
pub fn parse_ids(ids: &str) -> Result<Vec<i64>> {
    let mut seen = HashSet::new();
    let mut out = vec![];
    for part in ids
        .split([',', '|'])
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        let Ok(id) = part.parse::<i64>() else {
            bail!("'{part}' is not a TMDB id");
        };
        if seen.insert(id) {
            out.push(id);
        }
    }
    out.truncate(GetTmdbNames::MAX_IDS);
    Ok(out)
}

/// The names of `ids`, in that order; ids TMDB does not know are left out.
pub async fn names(client: &Client, kind: TmdbEntity, ids: &[i64]) -> Vec<TmdbNamedId> {
    stream::iter(
        ids.iter()
            .copied(),
    )
    .map(|id| async move {
        let entity = match kind {
            TmdbEntity::Keyword => {
                client
                    .execute(sdks::tmdb::KeywordEndpoint { id }.with_cache(LIST_TTL))
                    .await
            }
            TmdbEntity::Company => {
                client
                    .execute(sdks::tmdb::CompanyEndpoint { id }.with_cache(LIST_TTL))
                    .await
            }
            TmdbEntity::Network => {
                client
                    .execute(sdks::tmdb::NetworkEndpoint { id }.with_cache(LIST_TTL))
                    .await
            }
            TmdbEntity::Person => {
                client
                    .execute(sdks::tmdb::PersonNameEndpoint { id }.with_cache(LIST_TTL))
                    .await
            }
        };
        entity
            .ok()
            .map(named)
    })
    .buffered(NAME_LOOKUPS_AT_ONCE)
    .filter_map(futures::future::ready)
    .collect()
    .await
}

/// TMDB's genres for movies or series, in English when it has no names in
/// `language`.
pub async fn genres(
    client: &Client,
    media: TmdbMedia,
    language: String,
) -> Result<Vec<TmdbNamedId>> {
    let kind = match media {
        TmdbMedia::Movie => sdks::tmdb::GenreListKind::Movie,
        TmdbMedia::Series => sdks::tmdb::GenreListKind::Tv,
    };
    let list = |language| {
        client.execute(
            sdks::tmdb::GenreListEndpoint { kind, language }.with_cache(LIST_TTL),
        )
    };
    let mut genres = list(language)
        .await?
        .genres;
    if genres.is_empty() {
        genres = list("en".to_string())
            .await?
            .genres;
    }
    Ok(genres
        .into_iter()
        .map(|g| TmdbNamedId {
            id: g.id as i64,
            name: g.name,
        })
        .collect())
}

/// A watch region as TMDB takes it, two letters upper case.
pub fn parse_region(region: Option<&str>) -> Result<Option<String>> {
    let Some(region) = region
        .map(str::trim)
        .filter(|r| !r.is_empty())
    else {
        return Ok(None);
    };
    if region.len() != 2
        || !region
            .chars()
            .all(|c| c.is_ascii_alphabetic())
    {
        bail!("'{region}' is not a two letter country code");
    }
    Ok(Some(region.to_ascii_uppercase()))
}

/// The watch providers of movies or series, in TMDB's order; in one region
/// or, without one, in any.
pub async fn watch_providers(
    client: &Client,
    media: TmdbMedia,
    watch_region: Option<String>,
) -> Result<Vec<TmdbNamedId>> {
    let response = match media {
        TmdbMedia::Movie => {
            client
                .execute(
                    sdks::tmdb::AllMovieWatchProvidersEndpoint {
                        language: None,
                        watch_region,
                    }
                    .with_cache(LIST_TTL),
                )
                .await?
        }
        TmdbMedia::Series => {
            client
                .execute(
                    sdks::tmdb::AllTvWatchProvidersEndpoint {
                        language: None,
                        watch_region,
                    }
                    .with_cache(LIST_TTL),
                )
                .await?
        }
    };
    Ok(response
        .results
        .into_iter()
        .map(|p| TmdbNamedId {
            id: p.provider_id,
            name: p.provider_name,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(tmdb: &httpmock::MockServer) -> Client {
        super::super::tmdb_client("key", &tmdb.base_url()).unwrap()
    }

    #[test]
    fn ids_parse_either_separator_once_each() {
        assert_eq!(parse_ids(" 213, 49|213 ,").unwrap(), vec![213, 49]);
        assert_eq!(parse_ids("").unwrap(), Vec::<i64>::new());
        assert!(parse_ids("213,netflix").is_err());
        let many = (1..=80)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(
            parse_ids(&many)
                .unwrap()
                .len(),
            GetTmdbNames::MAX_IDS
        );
    }

    #[test]
    fn regions_are_two_letters() {
        assert_eq!(parse_region(Some(" mx ")).unwrap(), Some("MX".to_string()));
        assert_eq!(parse_region(Some("")).unwrap(), None);
        assert_eq!(parse_region(None).unwrap(), None);
        assert!(parse_region(Some("MEX")).is_err());
        assert!(parse_region(Some("1A")).is_err());
    }

    #[tokio::test]
    async fn search_reads_the_kinds_endpoint() {
        let tmdb = httpmock::MockServer::start();
        let keywords = tmdb.mock(|when, then| {
            when.path("/search/keyword")
                .query_param("query", "christmas");
            then.status(200)
                .json_body(serde_json::json!({
                    "page": 1, "total_pages": 1, "total_results": 1,
                    "results": [{"id": 207317, "name": "christmas"}],
                }));
        });
        let companies = tmdb.mock(|when, then| {
            when.path("/search/company")
                .query_param("query", "pixar");
            then.status(200)
                .json_body(serde_json::json!({
                    "page": 1, "total_pages": 1, "total_results": 1,
                    "results": [{"id": 3, "name": "Pixar", "logo_path": null, "origin_country": "US"}],
                }));
        });
        let client = client(&tmdb);

        assert_eq!(
            search(&client, TmdbEntity::Keyword, " christmas ")
                .await
                .unwrap(),
            vec![TmdbNamedId {
                id: 207317,
                name: "christmas".into()
            }]
        );
        assert_eq!(
            search(&client, TmdbEntity::Company, "pixar")
                .await
                .unwrap()[0]
                .name,
            "Pixar"
        );
        assert!(
            search(&client, TmdbEntity::Keyword, "  ")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            search(&client, TmdbEntity::Network, "netflix")
                .await
                .is_err()
        );
        keywords.assert_hits(1);
        companies.assert_hits(1);
    }

    /// Ids keep their order, an id TMDB does not know is left out.
    #[tokio::test]
    async fn names_resolve_known_ids_in_order() {
        let tmdb = httpmock::MockServer::start();
        tmdb.mock(|when, then| {
            when.path("/network/213");
            then.status(200)
                .json_body(serde_json::json!({"id": 213, "name": "Netflix", "origin_country": ""}));
        });
        tmdb.mock(|when, then| {
            when.path("/network/49");
            then.status(200)
                .json_body(serde_json::json!({"id": 49, "name": "HBO", "origin_country": "US"}));
        });
        tmdb.mock(|when, then| {
            when.path("/network/999999");
            then.status(404)
                .json_body(serde_json::json!({"success": false, "status_code": 34}));
        });
        let names =
            names(&client(&tmdb), TmdbEntity::Network, &[49, 999999, 213]).await;
        assert_eq!(
            names
                .iter()
                .map(|n| n
                    .name
                    .as_str())
                .collect::<Vec<_>>(),
            ["HBO", "Netflix"]
        );
    }

    #[tokio::test]
    async fn genres_without_names_in_the_language_are_listed_in_english() {
        let tmdb = httpmock::MockServer::start();
        for (language, name) in [("hr", None), ("en", Some("Comedy"))] {
            tmdb.mock(|when, then| {
                when.path("/genre/movie/list")
                    .query_param("language", language);
                then.status(200)
                    .json_body(
                        serde_json::json!({"genres": [{"id": 35, "name": name}]}),
                    );
            });
        }
        let genres = genres(&client(&tmdb), TmdbMedia::Movie, "hr".into())
            .await
            .unwrap();
        assert_eq!(genres[0].name, "Comedy");
    }

    #[tokio::test]
    async fn lists_read_the_media_kinds_endpoint() {
        let tmdb = httpmock::MockServer::start();
        let genres_tv = tmdb.mock(|when, then| {
            when.path("/genre/tv/list")
                .query_param("language", "es-MX");
            then.status(200)
                .json_body(serde_json::json!({"genres": [{"id": 10759, "name": "Acción y Aventura"}]}));
        });
        let providers_tv = tmdb.mock(|when, then| {
            when.path("/watch/providers/tv")
                .query_param("watch_region", "MX");
            then.status(200)
                .json_body(serde_json::json!({"results": [
                    {"provider_id": 8, "provider_name": "Netflix", "logo_path": null, "display_priority": 1},
                ]}));
        });
        let providers_movie = tmdb.mock(|when, then| {
            when.path("/watch/providers/movie");
            then.status(200)
                .json_body(serde_json::json!({"results": [
                    {"provider_id": 337, "provider_name": "Disney Plus", "logo_path": null},
                ]}));
        });
        let client = client(&tmdb);

        let genres = genres(&client, TmdbMedia::Series, "es-MX".into())
            .await
            .unwrap();
        assert_eq!(genres[0].id, 10759);
        let tv = watch_providers(&client, TmdbMedia::Series, Some("MX".into()))
            .await
            .unwrap();
        assert_eq!(tv[0].name, "Netflix");
        let movie = watch_providers(&client, TmdbMedia::Movie, None)
            .await
            .unwrap();
        assert_eq!(movie[0].id, 337);
        genres_tv.assert();
        providers_tv.assert();
        providers_movie.assert();
    }
}
