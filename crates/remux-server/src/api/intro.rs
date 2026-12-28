use axum::{Json, response::IntoResponse};
use tracing::{debug, info};
use uuid::Uuid;

use crate::{
    AppState,
    api::{self, db_media_to_item},
    db::{self, MediaKind, UserMediaState, auth},
    intro,
};
use axum_anyhow::ApiResult as Result;

/// Core intro selection logic, called from the route stubs in items.rs and users.rs.
pub async fn get_intros_inner(
    state: AppState,
    session: auth::AuthSession,
    id: Uuid,
) -> Result<impl IntoResponse> {
    let opts = db::Settings::get_intro_config(
        &state
            .ctx
            .db,
    )
    .await?;
    if opts
        .intro_dir
        .is_none()
    {
        return Ok(Json(api::BaseItemDtoQueryResult::empty()));
    }

    let media = match db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await?
    {
        Some(m) => m,
        None => return Ok(Json(api::BaseItemDtoQueryResult::empty())),
    };

    let triggered = match media.kind {
        MediaKind::Movie => {
            opts.triggers
                .movies
        }
        MediaKind::Episode => {
            (opts
                .triggers
                .season_premieres
                && media.idx == Some(1))
                || opts
                    .triggers
                    .all_episodes
        }
        _ => false,
    };
    if !triggered {
        debug!(item_id = %id, kind = ?media.kind, "intro: no trigger match");
        return Ok(Json(api::BaseItemDtoQueryResult::empty()));
    }

    if opts.skip_resume {
        if let Ok(Some(state_row)) = UserMediaState::get_by_user_and_media(
            &state
                .ctx
                .db,
            &session.user,
            &media,
        )
        .await
        {
            if state_row.playback_position > 0 {
                debug!(item_id = %id, pos = state_row.playback_position, "intro: skipping — user resuming");
                return Ok(Json(api::BaseItemDtoQueryResult::empty()));
            }
        }
    }

    let intros = intro::all_intros(
        &state
            .ctx
            .db,
    )
    .await?;
    let chosen = match intro::pick_intro(
        &intros,
        opts.order,
        &state
            .ctx
            .store,
    ) {
        Some(m) => m.clone(),
        None => return Ok(Json(api::BaseItemDtoQueryResult::empty())),
    };

    info!(intro_id = %chosen.id, item_id = %id, kind = ?media.kind, "intro selected");

    let dto = db_media_to_item(chosen, false, &db::Translations::none());
    Ok(Json(api::BaseItemDtoQueryResult::single(dto)))
}

#[cfg(test)]
mod tests {
    use http::header::{AUTHORIZATION, HeaderValue};
    use remux_sdks::remux::IntroOptions;
    use serde_json::{Value, json};

    use crate::{
        db,
        integration_test::{auth_header_with_token, authenticated_server},
    };

    /// Wholphin reads `MediaSources` off the `/Intros` response, as Jellyfin
    /// sends it, and skips an intro without one.
    #[tokio::test]
    async fn intro_carries_a_source_that_plays() {
        let (server, guard, token) = authenticated_server().await;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let ctx = &guard.0;

        let dir = std::env::temp_dir().join(format!("intro-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Intro.mp4");
        std::fs::write(&file, b"intro-bytes").unwrap();

        let opts: IntroOptions =
            serde_json::from_value(json!({ "IntroDir": dir.to_string_lossy() }))
                .unwrap();
        db::Settings::set_intro_config(&ctx.db, &opts)
            .await
            .unwrap();

        let mut intro = db::Media {
            title: "Intro".to_string(),
            kind: db::MediaKind::Intro,
            runtime: Some(8),
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(file.clone()),
                filename: Some("Intro.mp4".to_string()),
                ..Default::default()
            }),
            probe_data: Some(crate::api::MediaSourceInfo {
                container: Some(remux_sdks::remux::VideoContainer::Mp4),
                run_time_ticks: Some(80_000_000),
                media_streams: vec![crate::api::MediaStream {
                    codec: Some("h264".to_string()),
                    type_: crate::api::MediaStreamType::Video,
                    index: 0,
                    width: Some(1920),
                    height: Some(1080),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        intro
            .save(&ctx.db)
            .await
            .unwrap();
        let mut movie = db::Media {
            title: "Movie".to_string(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: Some(
                    db::NonEmptyString::try_new("tt7777777".to_string()).unwrap(),
                ),
                ..Default::default()
            },
            ..Default::default()
        };
        movie
            .save(&ctx.db)
            .await
            .unwrap();

        let intros: Value = server
            .get(&format!("/items/{}/intros", movie.id))
            .add_header(AUTHORIZATION, auth.clone())
            .await
            .json();
        let item = &intros["Items"][0];
        let sources = item["MediaSources"]
            .as_array()
            .expect("intro has MediaSources");
        assert_eq!(sources.len(), 1, "{sources:?}");
        assert_eq!(sources[0]["Id"], item["Id"]);
        assert!(
            sources[0]["MediaStreams"]
                .as_array()
                .is_some_and(|s| !s.is_empty()),
            "{sources:?}"
        );

        let id = item["Id"]
            .as_str()
            .unwrap();
        let info: Value = server
            .post(&format!("/items/{id}/playbackinfo"))
            .add_header(AUTHORIZATION, auth.clone())
            .json(&json!({ "MediaSourceId": sources[0]["Id"] }))
            .await
            .json();
        let played = &info["MediaSources"][0];
        assert_eq!(played["Id"], item["Id"], "{info}");
        assert_eq!(played["SupportsDirectPlay"], true, "{info}");

        let stream = server
            .get(&format!("/videos/{id}/stream"))
            .add_query_params(&[("static", "true"), ("mediaSourceId", id)])
            .add_header(AUTHORIZATION, auth)
            .await;
        stream.assert_status_ok();
        assert_eq!(
            stream
                .as_bytes()
                .as_ref(),
            b"intro-bytes"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
