use axum::{Json, extract::State, response::IntoResponse};
use axum_extra::extract::Query;
use remux_macros::get;

use crate::{AppState, api, db::auth};
use axum_anyhow::ApiResult as Result;

#[get("/search/hints")]
pub async fn search_hints(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Query(q): Query<api::SearchHintsQuery>,
) -> Result<impl IntoResponse> {
    let Some(include_item_types) = hint_item_types(&q) else {
        return Ok(Json(api::SearchHintResult {
            search_hints: vec![],
            total_record_count: 0,
        }));
    };

    let term = q
        .search_term
        .unwrap_or_default();
    if term.is_empty() {
        return Ok(Json(api::SearchHintResult {
            search_hints: vec![],
            total_record_count: 0,
        }));
    }

    let items_query = api::GetItemsQuery {
        search_term: Some(term),
        limit: q
            .limit
            .or(Some(20)),
        start_index: q.start_index,
        include_item_types: Some(include_item_types),
        exclude_item_types: q.exclude_item_types,
        media_types: q.media_types,
        parent_id: q.parent_id,
        ..Default::default()
    };

    let result = super::items::get_items(state.clone(), session, items_query, true)
        .await?
        .with_client_patches()
        .build(
            &state
                .ctx
                .db,
        )
        .await;

    let total = result.total_count;
    let hints: Vec<api::SearchHint> = result
        .items
        .into_iter()
        .map(item_to_hint)
        .collect();

    Ok(Json(api::SearchHintResult {
        search_hints: hints,
        total_record_count: total,
    }))
}

/// The kinds a hints search covers. Explicit `IncludeItemTypes` win; otherwise
/// Jellyfin's `IncludeMedia` / `IncludeArtists` / `IncludePeople` switches
/// (all on by default) pick the media kinds, artists and people. `None` when
/// every switch is off.
fn hint_item_types(q: &api::SearchHintsQuery) -> Option<Vec<api::MediaType>> {
    if let Some(types) = q
        .include_item_types
        .clone()
        .filter(|t| !t.is_empty())
    {
        return Some(types);
    }
    let mut types = api::GetItemsQuery::default().get_requested_item_types();
    if q.include_media == Some(false) {
        types.retain(|t| *t == api::MediaType::MusicArtist);
    }
    if q.include_artists == Some(false) {
        types.retain(|t| *t != api::MediaType::MusicArtist);
    }
    if q.include_people != Some(false) {
        types.push(api::MediaType::Person);
    }
    (!types.is_empty()).then_some(types)
}

fn item_to_hint(item: api::BaseItemDto) -> api::SearchHint {
    let thumb_tag = item
        .image_tags
        .as_ref()
        .and_then(|t| {
            t.thumb
                .clone()
        })
        .or_else(|| {
            item.parent_thumb_image_tag
                .clone()
        });
    let thumb_item_id = item.parent_thumb_item_id;

    let backdrop_tag = item
        .backdrop_image_tags
        .first()
        .cloned()
        .or_else(|| {
            item.parent_backdrop_image_tags
                .as_ref()
                .and_then(|t| {
                    t.first()
                        .cloned()
                })
        });
    let backdrop_item_id = item.parent_backdrop_item_id;

    let primary_image_tag = item
        .image_tags
        .and_then(|t| t.primary);

    api::SearchHint {
        id: item.id,
        item_id: item.id,
        name: item.name,
        type_: item.type_,
        primary_image_tag,
        production_year: item.production_year,
        run_time_ticks: item.run_time_ticks,
        is_folder: Some(item.is_folder),
        media_type: Some(
            item.media_type
                .to_string(),
        ),
        series_id: item.series_id,
        series_name: item.series_name,
        index_number: item.index_number,
        parent_index_number: item.parent_index_number,
        thumb_image_tag: thumb_tag,
        thumb_image_item_id: thumb_item_id,
        backdrop_image_tag: backdrop_tag,
        backdrop_image_item_id: backdrop_item_id,
        album: item.album,
        album_id: item.album_id,
        album_artist: item.album_artist,
        artists: item.artists,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use http::header::HeaderValue;
    use remux_sdks::remux::{MediaType, SearchHintsQuery, ServerConfiguration};
    use uuid::Uuid;

    use super::hint_item_types;
    use crate::{
        db,
        db::{ExternalIds, MediaIdRaw, NonEmptyString, Settings},
        integration_test::{auth_header_with_token, authenticated_server},
    };

    fn types(query: &str) -> Option<Vec<MediaType>> {
        hint_item_types(&serde_urlencoded::from_str::<SearchHintsQuery>(query).unwrap())
    }

    #[test]
    fn hint_item_types_follow_include_switches() {
        let all = types("searchTerm=x").unwrap();
        assert!(all.contains(&MediaType::Person));
        assert!(all.contains(&MediaType::Movie));
        assert!(all.contains(&MediaType::MusicArtist));

        let no_people = types("searchTerm=x&IncludePeople=false").unwrap();
        assert!(!no_people.contains(&MediaType::Person));
        assert!(no_people.contains(&MediaType::Movie));

        assert_eq!(
            types("searchTerm=x&IncludeMedia=false&IncludeArtists=false"),
            Some(vec![MediaType::Person])
        );
        assert_eq!(
            types("searchTerm=x&includeMedia=false&includePeople=false"),
            Some(vec![MediaType::MusicArtist])
        );
        assert_eq!(
            types(
                "searchTerm=x&IncludeMedia=false&IncludeArtists=false&IncludePeople=false"
            ),
            None
        );
        // Explicit item types win over the switches.
        assert_eq!(
            types("searchTerm=x&IncludeItemTypes=Movie&IncludePeople=true"),
            Some(vec![MediaType::Movie])
        );
    }

    /// Jellyfin's `/Search/Hints` covers people unless `IncludePeople=false`,
    /// so searching an actor's name finds the actor.
    #[tokio::test]
    async fn search_hints_include_people() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;
        // People are searched locally, so the test doesn't depend on any addon.
        Settings::set_config(
            db,
            &ServerConfiguration {
                search_remote_enabled: Some(vec![
                    "movie".to_string(),
                    "series".to_string(),
                ]),
                ..ServerConfiguration::default()
            },
        )
        .await
        .unwrap();
        let now = Utc::now().naive_utc();
        let external_ids = ExternalIds {
            imdb: Some(NonEmptyString::try_new("nm0001840".to_string()).unwrap()),
            ..Default::default()
        };
        let mut person = db::Media {
            id: Uuid::from(&MediaIdRaw {
                kind: db::MediaKind::Person,
                external_ids: external_ids.clone(),
                season: None,
                episode: None,
            }),
            title: "Hintperson Welkerton".to_string(),
            kind: db::MediaKind::Person,
            external_ids,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        person
            .save(db)
            .await
            .unwrap();

        for (params, expected) in [
            (vec![], vec!["Hintperson Welkerton"]),
            (
                vec![("IncludePeople", "true")],
                vec!["Hintperson Welkerton"],
            ),
            (vec![("IncludePeople", "false")], vec![]),
        ] {
            let response: serde_json::Value = server
                .get("/search/hints")
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .add_query_param("searchTerm", "Welkerton")
                .add_query_params(&params)
                .await
                .json();
            let people: Vec<&str> = response["SearchHints"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|h| h["Type"] == "Person")
                .filter_map(|h| h["Name"].as_str())
                .collect();
            assert_eq!(people, expected, "{params:?}");
        }
    }
}
