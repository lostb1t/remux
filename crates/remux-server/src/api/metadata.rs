use axum::{
    Json,
    extract::{Path, State},
    response::IntoResponse,
};
use axum_extra::extract::Query;
use remux_macros::get;
use uuid::Uuid;

use crate::{AppState, OptionExt, api, db, db::auth};
use axum_anyhow::ApiResult as Result;

#[get("/studios")]
pub async fn studios(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Query(q): Query<api::GetItemsQuery>,
) -> Result<impl IntoResponse> {
    let result = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &db::MediaFilter {
            kind: Some(vec![db::MediaKind::Studio]),
            limit: q.limit,
            offset: q.start_index,
            title_contains: q
                .search_term
                .clone(),
            total_count: true,
            user_state: api::items::favorite_user_state(
                &q,
                session
                    .user
                    .id,
            ),
            ..Default::default()
        },
    )
    .await?;
    Ok(Json(api::BaseItemDtoQueryResult {
        items: result
            .records
            .into_iter()
            .map(|m| api::db_media_to_item(m, false, &db::Translations::none()))
            .collect(),
        total_record_count: result.total_count as i64,
        start_index: q
            .start_index
            .unwrap_or(0),
    }))
}

#[get("/studios/{name}")]
pub async fn studio_by_name(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Path(name): Path<String>,
) -> Result<impl IntoResponse> {
    let record = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &db::MediaFilter {
            kind: Some(vec![db::MediaKind::Studio]),
            title_contains: Some(name.clone()),
            limit: Some(1),
            ..Default::default()
        },
    )
    .await?
    .records
    .into_iter()
    .next()
    .context_not_found("Studio not found")?;
    Ok(Json(api::db_media_to_item(
        record,
        false,
        &db::Translations::none(),
    )))
}

#[get("/years")]
pub async fn years(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Query(q): Query<api::GetItemsQuery>,
) -> Result<impl IntoResponse> {
    let kinds: Vec<db::MediaKind> = q
        .include_item_types
        .unwrap_or_else(|| vec![api::MediaType::Movie, api::MediaType::Series])
        .into_iter()
        .filter_map(|t| db::MediaKind::try_from(t).ok())
        .collect();

    let year_vals = db::Media::get_distinct_years(
        &state
            .ctx
            .db,
        &kinds,
    )
    .await?;
    let items: Vec<api::BaseItemDto> = year_vals
        .into_iter()
        .map(|y| {
            let id = Uuid::new_v5(
                &Uuid::NAMESPACE_OID,
                y.to_string()
                    .as_bytes(),
            );
            api::BaseItemDto {
                id,
                name: Some(y.to_string()),
                type_: api::MediaType::Year,
                production_year: Some(y),
                ..Default::default()
            }
        })
        .collect();

    let total = items.len() as i64;
    let start = q
        .start_index
        .unwrap_or(0);
    Ok(Json(api::BaseItemDtoQueryResult {
        items,
        total_record_count: total,
        start_index: start,
    }))
}

#[get("/years/{year}")]
pub async fn year_by_value(
    _state: State<AppState>,
    _session: auth::AuthSession,
    Path(year): Path<i64>,
) -> Result<impl IntoResponse> {
    let id = Uuid::new_v5(
        &Uuid::NAMESPACE_OID,
        year.to_string()
            .as_bytes(),
    );
    Ok(Json(api::BaseItemDto {
        id,
        name: Some(year.to_string()),
        type_: api::MediaType::Year,
        production_year: Some(year),
        ..Default::default()
    }))
}

#[get("/persons/{name}")]
pub async fn person_by_name(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Path(name): Path<String>,
) -> Result<impl IntoResponse> {
    let record = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &db::MediaFilter {
            kind: Some(vec![db::MediaKind::Person]),
            title_contains: Some(name.clone()),
            limit: Some(1),
            ..Default::default()
        },
    )
    .await?
    .records
    .into_iter()
    .next()
    .context_not_found("Person not found")?;
    Ok(Json(api::db_media_to_item(
        record,
        false,
        &db::Translations::none(),
    )))
}

#[get("/genres/{name}")]
pub async fn genre_by_name(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(name): Path<String>,
) -> Result<impl IntoResponse> {
    let record = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &db::MediaFilter {
            kind: Some(vec![db::MediaKind::Genre]),
            title_contains: Some(name.clone()),
            limit: Some(1),
            metadata_language: session
                .metadata_language(
                    &state
                        .ctx
                        .db,
                )
                .await,
            ..Default::default()
        },
    )
    .await?
    .records
    .into_iter()
    .next()
    .context_not_found("Genre not found")?;
    let translations = session
        .translations(
            &state
                .ctx
                .db,
            std::slice::from_ref(&record),
        )
        .await;
    Ok(Json(api::db_media_to_item(record, false, &translations)))
}
