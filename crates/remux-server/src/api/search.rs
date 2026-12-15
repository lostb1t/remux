use axum::{Json, extract::State, response::IntoResponse};
use axum_extra::extract::Query;
use remux_macros::get;

use crate::{AppState, api, db::auth};
use axum_anyhow::ApiResult as Result;

#[get("/search/hints")]
pub async fn search_hints(
    State(state): State<AppState>,
    session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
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

    let result = super::items::get_items(
        state.clone(),
        &user,
        &session.device,
        items_query,
        true,
    )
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

/// The kinds a hints search covers, following Jellyfin's `SearchManager`.
/// Kinds are the explicit `IncludeItemTypes`, or else the media kinds plus the
/// genre, person, studio and artist kinds, each gated by its `Include*` switch
/// (all on by default). `ExcludeItemTypes` and every kind whose switch is off
/// are then removed, also from explicit types. `None` when nothing is left.
fn hint_item_types(q: &api::SearchHintsQuery) -> Option<Vec<api::MediaType>> {
    use api::MediaType as T;
    let on = |switch: Option<bool>| switch != Some(false);
    let mut switched: Vec<(bool, &[T])> = vec![
        (
            on(q.include_media),
            &[
                T::Movie,
                T::Series,
                T::Episode,
                T::Audio,
                T::MusicAlbum,
                T::TvChannel,
                T::TvProgram,
            ],
        ),
        (on(q.include_genres), &[T::Genre, T::MusicGenre]),
        (on(q.include_people), &[T::Person]),
        (on(q.include_studios), &[T::Studio]),
        (on(q.include_artists), &[T::MusicArtist]),
    ];
    let mut types = match q
        .include_item_types
        .clone()
        .filter(|t| !t.is_empty())
    {
        Some(explicit) => explicit,
        None => switched
            .iter()
            .filter(|(enabled, _)| *enabled)
            .flat_map(|(_, kinds)| {
                kinds
                    .iter()
                    .cloned()
            })
            .collect(),
    };
    for (enabled, kinds) in switched.drain(..) {
        if !enabled {
            types.retain(|t| !kinds.contains(t));
        }
    }
    if let Some(exclude) = &q.exclude_item_types {
        types.retain(|t| !exclude.contains(t));
    }
    (!types.is_empty()).then_some(types)
}

fn item_to_hint(item: api::BaseItemDto) -> api::SearchHint {
    let own_thumb = item
        .image_tags
        .as_ref()
        .and_then(|t| {
            t.thumb
                .clone()
        });
    let (thumb_tag, thumb_item_id) = match own_thumb {
        Some(tag) => (Some(tag), Some(item.id)),
        None => (
            item.parent_thumb_image_tag
                .clone(),
            item.parent_thumb_item_id,
        ),
    };

    let own_backdrop = item
        .backdrop_image_tags
        .first()
        .cloned();
    let (backdrop_tag, backdrop_item_id) = match own_backdrop {
        Some(tag) => (Some(tag), Some(item.id)),
        None => (
            item.parent_backdrop_image_tags
                .as_ref()
                .and_then(|t| {
                    t.first()
                        .cloned()
                }),
            item.parent_backdrop_item_id,
        ),
    };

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
        for kind in [
            MediaType::Person,
            MediaType::Movie,
            MediaType::MusicArtist,
            MediaType::Genre,
            MediaType::MusicGenre,
            MediaType::Studio,
        ] {
            assert!(all.contains(&kind), "{kind:?}");
        }

        let no_people = types("searchTerm=x&IncludePeople=false").unwrap();
        assert!(!no_people.contains(&MediaType::Person));
        assert!(no_people.contains(&MediaType::Movie));

        let no_genres = types("searchTerm=x&IncludeGenres=false").unwrap();
        assert!(!no_genres.contains(&MediaType::Genre));
        assert!(!no_genres.contains(&MediaType::MusicGenre));
        assert!(no_genres.contains(&MediaType::Studio));

        let no_studios = types("searchTerm=x&IncludeStudios=false").unwrap();
        assert!(!no_studios.contains(&MediaType::Studio));
        assert!(no_studios.contains(&MediaType::Genre));

        // Without media, only the kinds whose switch is on remain.
        let mut only = types("searchTerm=x&IncludeMedia=false").unwrap();
        only.sort_by_key(|t| format!("{t:?}"));
        assert_eq!(
            only,
            vec![
                MediaType::Genre,
                MediaType::MusicArtist,
                MediaType::MusicGenre,
                MediaType::Person,
                MediaType::Studio
            ]
        );
        assert_eq!(
            types(
                "searchTerm=x&includeMedia=false&includeGenres=false&includeStudios=false&includePeople=false"
            ),
            Some(vec![MediaType::MusicArtist])
        );
        assert_eq!(
            types(
                "searchTerm=x&IncludeMedia=false&IncludeArtists=false&IncludePeople=false&IncludeGenres=false&IncludeStudios=false"
            ),
            None
        );

        // Explicit item types are kept, but a switch that is off still removes
        // its kinds, and ExcludeItemTypes applies too.
        assert_eq!(
            types("searchTerm=x&IncludeItemTypes=Movie&IncludePeople=true"),
            Some(vec![MediaType::Movie])
        );
        assert_eq!(
            types("searchTerm=x&IncludeItemTypes=Person&IncludePeople=false"),
            None
        );
        assert_eq!(
            types(
                "searchTerm=x&IncludeItemTypes=Movie,Person,Studio&IncludePeople=false"
            ),
            Some(vec![MediaType::Movie, MediaType::Studio])
        );
        assert_eq!(
            types(
                "searchTerm=x&IncludeItemTypes=Genre,Studio&IncludeGenres=false&IncludeStudios=false"
            ),
            None
        );
        assert_eq!(
            types("searchTerm=x&IncludeItemTypes=Movie,Person&ExcludeItemTypes=Movie"),
            Some(vec![MediaType::Person])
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
        for (kind, title, imdb) in [
            (db::MediaKind::Person, "Hintperson Welkerton", "nm0001840"),
            (db::MediaKind::Genre, "Hintgenre Welkerton", "gn0000001"),
            (db::MediaKind::Studio, "Hintstudio Welkerton", "co0000001"),
        ] {
            let external_ids = ExternalIds {
                imdb: Some(NonEmptyString::try_new(imdb.to_string()).unwrap()),
                ..Default::default()
            };
            let mut media = db::Media {
                id: Uuid::from(&MediaIdRaw {
                    kind: kind.clone(),
                    external_ids: external_ids.clone(),
                    season: None,
                    episode: None,
                }),
                title: title.to_string(),
                kind,
                external_ids,
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            media
                .save(db)
                .await
                .unwrap();
        }

        let all = vec![
            "Hintgenre Welkerton",
            "Hintperson Welkerton",
            "Hintstudio Welkerton",
        ];
        for (params, expected) in [
            (vec![], all.clone()),
            (vec![("IncludePeople", "true")], all.clone()),
            (
                vec![("IncludePeople", "false")],
                vec!["Hintgenre Welkerton", "Hintstudio Welkerton"],
            ),
            (
                vec![("IncludeGenres", "false")],
                vec!["Hintperson Welkerton", "Hintstudio Welkerton"],
            ),
            (
                vec![("IncludeStudios", "false")],
                vec!["Hintgenre Welkerton", "Hintperson Welkerton"],
            ),
            (
                vec![("IncludeMedia", "false"), ("IncludePeople", "false")],
                vec!["Hintgenre Welkerton", "Hintstudio Welkerton"],
            ),
            (
                vec![
                    ("IncludeItemTypes", "Person,Studio"),
                    ("IncludePeople", "false"),
                ],
                vec!["Hintstudio Welkerton"],
            ),
            (
                vec![("IncludeItemTypes", "Person"), ("IncludePeople", "false")],
                vec![],
            ),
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
            let mut names: Vec<&str> = response["SearchHints"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|h| h["Name"].as_str())
                .collect();
            names.sort();
            assert_eq!(names, expected, "{params:?}");
        }
    }

    #[test]
    fn item_to_hint_uses_own_item_id_for_own_thumb_and_backdrop() {
        let item_id = Uuid::new_v4();
        let parent_id = Uuid::new_v4();
        let mut dto = crate::api::BaseItemDto {
            id: item_id,
            name: Some("Own Images Item".into()),
            type_: crate::api::MediaType::Movie,
            image_tags: Some(crate::api::ImageTags {
                thumb: Some("own-thumb".into()),
                ..Default::default()
            }),
            backdrop_image_tags: vec!["own-backdrop".into()],
            parent_thumb_item_id: Some(parent_id),
            parent_thumb_image_tag: Some("parent-thumb".into()),
            parent_backdrop_item_id: Some(parent_id),
            parent_backdrop_image_tags: Some(vec!["parent-backdrop".into()]),
            ..Default::default()
        };
        let hint_own = super::item_to_hint(dto.clone());
        assert_eq!(
            hint_own
                .thumb_image_tag
                .as_deref(),
            Some("own-thumb")
        );
        assert_eq!(hint_own.thumb_image_item_id, Some(item_id));
        assert_eq!(
            hint_own
                .backdrop_image_tag
                .as_deref(),
            Some("own-backdrop")
        );
        assert_eq!(hint_own.backdrop_image_item_id, Some(item_id));

        // Falls back to parent item id when own image tags are absent.
        dto.image_tags = None;
        dto.backdrop_image_tags
            .clear();
        let hint_parent = super::item_to_hint(dto);
        assert_eq!(
            hint_parent
                .thumb_image_tag
                .as_deref(),
            Some("parent-thumb")
        );
        assert_eq!(hint_parent.thumb_image_item_id, Some(parent_id));
        assert_eq!(
            hint_parent
                .backdrop_image_tag
                .as_deref(),
            Some("parent-backdrop")
        );
        assert_eq!(hint_parent.backdrop_image_item_id, Some(parent_id));
    }
}
