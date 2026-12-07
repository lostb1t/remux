//! Admin-only TMDB lookups for the dashboard's discover catalog editor.

use axum::{
    Json,
    extract::{Query, State},
};
use axum_anyhow::{ApiResult as Result, bad_request};
use remux_macros::get;
use remux_sdks::remux::{
    GetTmdbGenres, GetTmdbNames, GetTmdbWatchProviders, SearchTmdb, TmdbEntity,
    TmdbNamedId,
};

use crate::{AppState, ResultExt, addons::tmdb::lookup, db::auth};

#[get("/remux/tmdb/search")]
pub async fn search_tmdb(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Query(query): Query<SearchTmdb>,
) -> Result<Json<Vec<TmdbNamedId>>> {
    if query.kind == TmdbEntity::Network {
        return Err(bad_request(
            "Unsupported search",
            "TMDB has no network search, look networks up by id",
        ));
    }
    let (client, _) = lookup::client(&state.ctx).await?;
    Ok(Json(
        lookup::search(&client, query.kind, &query.query).await?,
    ))
}

#[get("/remux/tmdb/names")]
pub async fn get_tmdb_names(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Query(query): Query<GetTmdbNames>,
) -> Result<Json<Vec<TmdbNamedId>>> {
    let ids = lookup::parse_ids(&query.ids).context_bad_request("Invalid ids")?;
    if ids.is_empty() {
        return Ok(Json(vec![]));
    }
    let (client, _) = lookup::client(&state.ctx).await?;
    Ok(Json(lookup::names(&client, query.kind, &ids).await))
}

#[get("/remux/tmdb/genres")]
pub async fn get_tmdb_genres(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Query(query): Query<GetTmdbGenres>,
) -> Result<Json<Vec<TmdbNamedId>>> {
    let (client, language) = lookup::client(&state.ctx).await?;
    Ok(Json(lookup::genres(&client, query.media, language).await?))
}

#[get("/remux/tmdb/watchproviders")]
pub async fn get_tmdb_watch_providers(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Query(query): Query<GetTmdbWatchProviders>,
) -> Result<Json<Vec<TmdbNamedId>>> {
    let region = lookup::parse_region(
        query
            .watch_region
            .as_deref(),
    )
    .context_bad_request("Invalid watch region")?;
    let (client, _) = lookup::client(&state.ctx).await?;
    Ok(Json(
        lookup::watch_providers(&client, query.media, region).await?,
    ))
}
