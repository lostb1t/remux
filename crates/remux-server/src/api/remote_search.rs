use axum::{
    Json,
    extract::{Path, State},
    response::IntoResponse,
};
use axum_extra::extract::Query;
use http::StatusCode;
use remux_macros::{delete, get, post};
use uuid::Uuid;

use crate::{AppState, IntoApiError, OptionExt, api, common, db, db::auth, sdks};
use axum_anyhow::ApiResult as Result;
use chrono::Datelike;

fn lang_three_letter(lang: &str) -> Option<String> {
    use std::str::FromStr;
    let lang = lang
        .trim()
        .to_lowercase();
    isolang::Language::from_639_1(&lang)
        .or_else(|| isolang::Language::from_639_3(&lang))
        .or_else(|| isolang::Language::from_str(&lang).ok())
        .map(|l| {
            l.to_639_3()
                .to_string()
        })
}

fn subtitle_format_from_url(url: &str) -> Option<String> {
    url.rsplit('.')
        .next()
        .and_then(|ext| {
            let low = ext.to_lowercase();
            matches!(low.as_str(), "srt" | "vtt" | "ass" | "ssa" | "sub")
                .then(|| low.to_uppercase())
        })
}

#[post("/items/remotesearch/movie")]
pub async fn remote_search_movie(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Json(query): Json<api::RemoteSearchQuery>,
) -> Result<impl IntoResponse> {
    let info = query
        .search_info
        .unwrap_or_default();
    let Some(client) = common::tmdb_client(
        &state
            .ctx
            .db,
        &state
            .ctx
            .config
            .tmdb_base_url,
    )
    .await
    else {
        return Ok(Json(Vec::<api::RemoteSearchResult>::new()).into_response());
    };
    let name = info
        .name
        .unwrap_or_default();
    if name.is_empty() {
        return Ok(Json(Vec::<api::RemoteSearchResult>::new()).into_response());
    }
    let resp = client
        .execute(sdks::tmdb::SearchMovieEndpoint {
            query: name,
            year: info.year,
            language: None,
        })
        .await
        .unwrap_or_default();
    let results: Vec<api::RemoteSearchResult> = resp
        .results
        .into_iter()
        .map(|r| {
            let mut provider_ids = std::collections::HashMap::new();
            provider_ids.insert("Tmdb".to_string(), r.id.to_string());
            api::RemoteSearchResult {
                name: Some(r.title),
                production_year: r
                    .release_date
                    .map(|d| d.year() as i64),
                image_url: r
                    .poster_path
                    .map(|p| format!("https://image.tmdb.org/t/p/w500{}", p)),
                search_provider_name: Some("TheMovieDb".to_string()),
                provider_ids,
                premiere_date: r
                    .release_date
                    .and_then(|d| d.and_hms_opt(0, 0, 0))
                    .map(|ndt| {
                        ndt.and_utc()
                            .to_rfc3339()
                    }),
                ..Default::default()
            }
        })
        .collect();
    Ok(Json(results).into_response())
}

#[post("/items/remotesearch/series")]
pub async fn remote_search_series(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Json(query): Json<api::RemoteSearchQuery>,
) -> Result<impl IntoResponse> {
    let info = query
        .search_info
        .unwrap_or_default();
    let Some(client) = common::tmdb_client(
        &state
            .ctx
            .db,
        &state
            .ctx
            .config
            .tmdb_base_url,
    )
    .await
    else {
        return Ok(Json(Vec::<api::RemoteSearchResult>::new()).into_response());
    };
    let name = info
        .name
        .unwrap_or_default();
    if name.is_empty() {
        return Ok(Json(Vec::<api::RemoteSearchResult>::new()).into_response());
    }
    let resp = client
        .execute(sdks::tmdb::SearchTvEndpoint {
            query: name,
            language: None,
        })
        .await
        .unwrap_or_default();
    let results: Vec<api::RemoteSearchResult> = resp
        .results
        .into_iter()
        .map(|r| {
            let mut provider_ids = std::collections::HashMap::new();
            provider_ids.insert("Tmdb".to_string(), r.id.to_string());
            api::RemoteSearchResult {
                name: Some(r.name),
                production_year: r
                    .first_air_date
                    .map(|d| d.year() as i64),
                image_url: r
                    .poster_path
                    .map(|p| format!("https://image.tmdb.org/t/p/w500{}", p)),
                search_provider_name: Some("TheMovieDb".to_string()),
                provider_ids,
                premiere_date: r
                    .first_air_date
                    .and_then(|d| d.and_hms_opt(0, 0, 0))
                    .map(|ndt| {
                        ndt.and_utc()
                            .to_rfc3339()
                    }),
                ..Default::default()
            }
        })
        .collect();
    Ok(Json(results).into_response())
}

macro_rules! stub_search {
    ($fn_name:ident, $path:literal) => {
        #[post($path)]
        pub async fn $fn_name(
            State(_state): State<AppState>,
            _session: auth::AuthSession,
            Json(_q): Json<api::RemoteSearchQuery>,
        ) -> Result<impl IntoResponse> {
            Ok(Json(Vec::<api::RemoteSearchResult>::new()))
        }
    };
}

stub_search!(remote_search_musicalbum, "/items/remotesearch/musicalbum");
stub_search!(remote_search_musicartist, "/items/remotesearch/musicartist");
stub_search!(remote_search_musicvideo, "/items/remotesearch/musicvideo");
stub_search!(remote_search_person, "/items/remotesearch/person");
stub_search!(remote_search_boxset, "/items/remotesearch/boxset");
stub_search!(remote_search_trailer, "/items/remotesearch/trailer");
stub_search!(remote_search_book, "/items/remotesearch/book");

#[post("/items/remotesearch/apply/{itemid}")]
pub async fn remote_search_apply(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Path(item_id): Path<Uuid>,
    Json(body): Json<api::ApplySearchResultRequest>,
) -> Result<impl IntoResponse> {
    let mut media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &item_id,
    )
    .await?
    .context_not_found("item not found")?;

    if let Some(ref pids) = body.provider_ids {
        if let Some(s) = pids.get("Tmdb") {
            if let Ok(n) = s.parse::<i64>() {
                media
                    .external_ids
                    .tmdb = Some(n);
            }
        }
        if let Some(s) = pids.get("Imdb") {
            media
                .external_ids
                .imdb = db::NonEmptyString::try_new(s.clone()).ok();
        }
        if let Some(s) = pids.get("Tvdb") {
            if let Ok(n) = s.parse::<i64>() {
                media
                    .external_ids
                    .tvdb = Some(n);
            }
        }
    }

    media
        .save(
            &state
                .ctx
                .db,
        )
        .await
        .map_err(|e| e.context_internal("failed to save item"))?;

    state
        .ctx
        .addons
        .process_meta_batch(vec![media], &state.ctx, true, None)
        .await
        .map_err(|e| e.context_internal("metadata refresh failed"))?;

    Ok(StatusCode::NO_CONTENT)
}

#[remux_macros::query]
#[derive(::schemars::JsonSchema, Debug, Default)]
pub struct SubtitleSearchQuery {
    pub is_perfect_match: Option<bool>,
}

/// A search result, kept until the app asks to download it.
struct FoundSubtitle {
    item_id: Uuid,
    /// Its id is the addon's name and id: ids are only unique per addon.
    subtitle: crate::addons::SubtitleInfo,
    name: String,
}

/// A readable one-line name for a search result: the release it was made for,
/// else the provider's id when that says something, else the language.
fn subtitle_display_name(sub: &crate::addons::SubtitleInfo) -> String {
    let one_line = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let name = sub
        .filename
        .as_deref()
        .map(one_line)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| {
            // SubDL's ids are release names: "[HI]Movie.WEB-DL-GRP_12".
            let id = one_line(&sub.id);
            let id = id
                .strip_prefix("[HI]")
                .unwrap_or(&id);
            match id.rsplit_once('_') {
                Some((name, n))
                    if !name.is_empty()
                        && !n.is_empty()
                        && n.bytes()
                            .all(|b| b.is_ascii_digit()) =>
                {
                    name.to_string()
                }
                _ => id.to_string(),
            }
        });
    let name = match name.rsplit_once('.') {
        Some((stem, _))
            if !stem.is_empty() && subtitle_format_from_url(&name).is_some() =>
        {
            stem.to_string()
        }
        _ => name,
    };
    if name
        .bytes()
        .all(|b| b.is_ascii_digit())
    {
        let language = sub
            .lang
            .as_deref()
            .map(api::language_label)
            .unwrap_or_else(|| "Subtitle".to_string());
        return format!("{language} {name}")
            .trim_end()
            .to_string();
    }
    name
}

/// Searching and saving subtitles is a permission of its own in Jellyfin
/// (`SubtitleManagement`): a saved one is shown to everyone.
fn require_subtitle_management(session: &auth::AuthSession) -> Result<()> {
    if session
        .user
        .can_manage_subtitles()
    {
        Ok(())
    } else {
        Err(anyhow::anyhow!("forbidden")
            .context_forbidden("this user may not manage subtitles"))
    }
}

/// The title, or 404 when there is none this user may see.
async fn visible_title(
    state: &AppState,
    session: &auth::AuthSession,
    id: Uuid,
) -> Result<db::Media> {
    let db = &state
        .ctx
        .db;
    let media = db::Media::get_by_id(db, &id)
        .await?
        .context_not_found("item not found")?;
    if media
        .is_hidden_by_policy(db, &session.user)
        .await?
    {
        return Err(
            anyhow::anyhow!("item not found").context_not_found("item not found")
        );
    }
    Ok(media)
}

/// The title `id` stands for, and the file name of the release this device
/// plays of it: `id` may be the title, or one of its sources (Wholphin sends
/// the source it is playing).
async fn title_and_release(
    state: &AppState,
    session: &auth::AuthSession,
    title: Option<Uuid>,
    id: Uuid,
) -> (Uuid, Option<String>) {
    use crate::services::StreamService;
    let ctx = &state.ctx;
    let user = crate::ids::UserId(
        session
            .user
            .id,
    );
    let device_id = &session
        .device
        .id;
    let (owner, version) =
        StreamService::version_target(ctx, Some(user), id, None).await;
    let title = title.unwrap_or(owner);
    let last_played = || {
        ctx.store
            .get::<Uuid>(crate::store_keys::last_offered_stream(device_id, title))
            .map(|id| *id)
    };
    let selected =
        || StreamService::device_selected_stream_for(ctx, device_id, title, id);
    // The title's own id means whichever release was played last. What was
    // selected under that id can be older: another version has an id of its own.
    let picked = if id == title {
        last_played().or_else(selected)
    } else {
        selected()
            .or(version.filter(|v| *v != title))
            .or_else(last_played)
    };
    // Not played here yet: only certain when the title has one release.
    let picked = match picked {
        Some(id) => Some(id),
        None => sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM media WHERE parent_id = ? AND kind = ? LIMIT 2",
        )
        .bind(title)
        .bind(db::MediaKind::Stream)
        .fetch_all(&ctx.db)
        .await
        .ok()
        .and_then(|ids| match ids[..] {
            [id] => Some(id),
            _ => None,
        }),
    };
    let release = match picked {
        Some(stream) => db::Media::get_by_id(&ctx.db, &stream)
            .await
            .ok()
            .flatten()
            .and_then(|row| {
                row.stream_info
                    .as_ref()
                    .and_then(|info| {
                        info.filename
                            .clone()
                    })
            }),
        None => None,
    };
    (title, release)
}

#[get("/items/{itemid}/remotesearch/subtitles/{param}")]
pub async fn search_remote_subtitles(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path((item_id, language)): Path<(Uuid, String)>,
    Query(_q): Query<SubtitleSearchQuery>,
) -> Result<impl IntoResponse> {
    require_subtitle_management(&session)?;
    let (item_id, release) = title_and_release(&state, &session, None, item_id).await;
    let mut media = visible_title(&state, &session, item_id).await?;

    let subs = state
        .ctx
        .addons
        .fetch_named_subtitles(
            &mut media,
            &crate::addons::SubtitleQuery::default(),
            &state.ctx,
            false,
            Some(
                session
                    .user
                    .id,
            ),
        )
        .await;

    let wanted = crate::subtitle_selection::normalized_language(Some(&language));
    let mut found: Vec<_> = subs
        .into_iter()
        .filter(|(_, sub)| {
            sub.lang
                .is_some()
                && crate::subtitle_selection::normalized_language(
                    sub.lang
                        .as_deref(),
                ) == wanted
        })
        .map(|(addon, mut sub)| {
            sub.is_hi |= crate::subtitle_selection::has_hi_marker(
                Some(&sub.id),
                sub.lang
                    .as_deref(),
            );
            let name = subtitle_display_name(&sub);
            // Judge the name that is shown: some addons put it in the id.
            let named = crate::addons::SubtitleInfo {
                filename: Some(
                    sub.filename
                        .clone()
                        .unwrap_or_else(|| name.clone()),
                ),
                ..sub.clone()
            };
            let fit =
                crate::subtitle_selection::release_fit(&named, release.as_deref());
            (fit, addon, sub, name)
        })
        .collect();
    // Best match first; the sort is stable, so the addons' order breaks ties.
    found.sort_by_key(|(fit, ..)| *fit);

    let results: Vec<api::RemoteSubtitleInfo> = found
        .into_iter()
        .map(|(fit, addon, sub, name)| {
            let id = Uuid::new_v4().to_string();
            let matches = fit == crate::subtitle_selection::ReleaseFit::Match;
            let info = api::RemoteSubtitleInfo {
                id: id.clone(),
                // In the name, as that is the only text every app shows.
                name: Some(if matches {
                    format!("[Match] {name}")
                } else {
                    name.clone()
                }),
                provider_name: Some(addon.clone()),
                three_letter_iso_language_name: lang_three_letter(
                    sub.lang
                        .as_deref()
                        .unwrap_or(""),
                ),
                format: subtitle_format_from_url(
                    crate::api::subtitles::subtitle_path_hint(&sub),
                )
                .or_else(|| {
                    sub.filename
                        .as_deref()
                        .and_then(subtitle_format_from_url)
                }),
                is_hash_match: Some(false),
                ai_translated: Some(
                    sub.ai_translated
                        .unwrap_or(false),
                ),
                machine_translated: Some(false),
                forced: Some(sub.is_forced),
                hearing_impaired: Some(sub.is_hi),
            };
            state
                .ctx
                .store
                .save(
                    crate::store_keys::remote_subtitle(&id),
                    FoundSubtitle {
                        item_id,
                        subtitle: crate::addons::SubtitleInfo {
                            id: format!("{addon}/{}", sub.id),
                            ..sub
                        },
                        name,
                    },
                    std::time::Duration::from_secs(3600),
                );
            info
        })
        .collect();

    Ok(Json(results))
}

/// Keeps the picked subtitle with the title. Done before answering: apps
/// reload the item right after.
#[post("/items/{itemid}/remotesearch/subtitles/{param}")]
pub async fn download_remote_subtitle(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path((item_id, subtitle_id)): Path<(Uuid, String)>,
) -> Result<impl IntoResponse> {
    require_subtitle_management(&session)?;
    let found = state
        .ctx
        .store
        .get::<FoundSubtitle>(crate::store_keys::remote_subtitle(&subtitle_id))
        .context_not_found("subtitle not found, search again")?;
    let descriptor = found
        .subtitle
        .url
        .as_ref()
        .context_not_found("subtitle has no link")?;
    let (title, release) =
        title_and_release(&state, &session, Some(found.item_id), item_id).await;
    visible_title(&state, &session, title).await?;
    let bytes =
        crate::api::subtitles::fetch_external_subtitle_bytes(&state, descriptor)
            .await
            .map_err(|e| e.context_internal("could not download the subtitle"))?;
    // Some providers answer with an error page, or one as a one-line subtitle.
    if !crate::api::subtitles::is_cacheable_subtitle(&bytes) {
        return Err(anyhow::anyhow!("the provider did not send a subtitle")
            .context_internal("the provider did not send a subtitle"));
    }
    crate::downloaded_subtitles::save(
        &state
            .ctx
            .config
            .data_dir,
        title,
        &found.subtitle,
        &found.name,
        release.as_deref(),
        &bytes,
    )
    .await
    .map_err(|e| e.context_internal("could not save the subtitle"))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Deletes a downloaded subtitle by the index this device was shown on the
/// item. Tracks of the video and files next to it are never touched.
#[delete("/videos/{itemid}/subtitles/{index}")]
pub async fn delete_subtitle(
    State(state): State<AppState>,
    auth::AdminSession(session): auth::AdminSession,
    Path((item_id, index)): Path<(Uuid, i64)>,
) -> Result<impl IntoResponse> {
    let (title, _) = title_and_release(&state, &session, None, item_id).await;
    let id = state
        .ctx
        .store
        .get::<Vec<(i64, Uuid)>>(crate::store_keys::listed_downloads(
            &session
                .device
                .id,
            item_id,
        ))
        .and_then(|listed| {
            listed
                .iter()
                .find(|(i, _)| *i == index)
                .map(|(_, id)| *id)
        })
        .context_not_found("not a downloaded subtitle")?;
    if !crate::downloaded_subtitles::delete(
        &state
            .ctx
            .config
            .data_dir,
        title,
        id,
    )
    .await
    .map_err(|e| anyhow::Error::from(e).context_internal("could not delete it"))?
    {
        return Err(
            anyhow::anyhow!("already deleted").context_not_found("already deleted")
        );
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use http::{StatusCode, header::HeaderValue};
    use serde_json::json;

    use crate::{
        db,
        integration_test::{auth_header_with_token, authenticated_server},
    };

    #[tokio::test]
    async fn test_remote_search_movie_returns_json_array() {
        let (server, _guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let resp = server
            .post("/items/remotesearch/movie")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "SearchInfo": { "Name": "Inception", "Year": 2010 }
            }))
            .await;

        resp.assert_status_ok();
        let _body: Vec<serde_json::Value> = resp.json();
    }

    #[tokio::test]
    async fn test_remote_search_series_returns_json_array() {
        let (server, _guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let resp = server
            .post("/items/remotesearch/series")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "SearchInfo": { "Name": "Breaking Bad" } }))
            .await;

        resp.assert_status_ok();
        let _body: Vec<serde_json::Value> = resp.json();
    }

    #[tokio::test]
    async fn test_remote_search_stub_routes_return_empty() {
        let (server, _guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let routes = [
            "/items/remotesearch/musicalbum",
            "/items/remotesearch/musicartist",
            "/items/remotesearch/musicvideo",
            "/items/remotesearch/person",
            "/items/remotesearch/boxset",
            "/items/remotesearch/trailer",
            "/items/remotesearch/book",
        ];
        for route in routes {
            let resp = server
                .post(route)
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .json(&json!({ "SearchInfo": { "Name": "Test" } }))
                .await;
            resp.assert_status_ok();
            let body: Vec<serde_json::Value> = resp.json();
            assert!(body.is_empty(), "route {} must return empty array", route);
        }
    }

    #[tokio::test]
    async fn test_remote_search_apply_not_found_returns_404() {
        let (server, _guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let fake_id = uuid::Uuid::new_v4();

        server
            .post(&format!("/items/remotesearch/apply/{}", fake_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .expect_failure()
            .json(&json!({
                "Name": "Inception",
                "ProviderIds": { "Tmdb": "27205" }
            }))
            .await
            .assert_status(StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_remote_search_apply_updates_external_ids() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let now = Utc::now().naive_utc();

        let mut media = db::Media {
            title: "Inception".to_string(),
            kind: db::MediaKind::Stream,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        media
            .save(
                &guard
                    .0
                    .db,
            )
            .await
            .unwrap();
        let media_id = media.id;

        let resp = server
            .post(&format!("/items/remotesearch/apply/{}", media_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "Name": "Inception",
                "ProviderIds": { "Tmdb": "27205", "Imdb": "tt1375666" }
            }))
            .await;

        resp.assert_status(StatusCode::NO_CONTENT);

        let updated = db::Media::get_by_id(
            &guard
                .0
                .db,
            &media_id,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            updated
                .external_ids
                .tmdb,
            Some(27205)
        );
        assert_eq!(
            updated
                .external_ids
                .imdb
                .as_ref()
                .map(|s| s.as_str()),
            Some("tt1375666")
        );
    }

    #[tokio::test]
    async fn test_subtitle_search_item_not_found() {
        let (server, _guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let fake_id = uuid::Uuid::new_v4();

        server
            .get(&format!("/items/{}/remotesearch/subtitles/en", fake_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .expect_failure()
            .await
            .assert_status(StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_subtitle_search_no_addons_returns_empty() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let now = Utc::now().naive_utc();

        let mut media = db::Media {
            title: "Test Movie".to_string(),
            kind: db::MediaKind::Stream,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        media
            .save(
                &guard
                    .0
                    .db,
            )
            .await
            .unwrap();

        let resp = server
            .get(&format!("/items/{}/remotesearch/subtitles/en", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        resp.assert_status_ok();
        let body: Vec<serde_json::Value> = resp.json();
        assert!(
            body.is_empty(),
            "no addons configured → must return empty array"
        );
    }

    /// Every subtitle an addon in these tests offers, from one mock server.
    struct ScriptedSubtitles(Vec<crate::addons::SubtitleInfo>);

    #[async_trait::async_trait]
    impl crate::addons::SubtitleAddon for ScriptedSubtitles {
        fn supports(&self, _media: &db::Media) -> bool {
            true
        }

        async fn subtitle_fetch(
            &self,
            _media: &db::Media,
            _query: &crate::addons::SubtitleQuery,
            _db: &sqlx::SqlitePool,
        ) -> anyhow::Result<Vec<crate::addons::SubtitleInfo>> {
            Ok(self
                .0
                .clone())
        }
    }

    fn found(
        id: &str,
        filename: Option<&str>,
        url: String,
    ) -> crate::addons::SubtitleInfo {
        crate::addons::SubtitleInfo {
            id: id.into(),
            url: Some(crate::stream::StreamDescriptor::http(url)),
            lang: Some("eng".into()),
            is_forced: false,
            is_hi: false,
            filename: filename.map(Into::into),
            from_trusted: None,
            ai_translated: None,
        }
    }

    fn install_addon(
        ctx: &crate::AppContext,
        name: &str,
        subs: Vec<crate::addons::SubtitleInfo>,
    ) {
        install_addons(ctx, vec![(name, subs)]);
    }

    fn install_addons(
        ctx: &crate::AppContext,
        addons: Vec<(&str, Vec<crate::addons::SubtitleInfo>)>,
    ) {
        let now = Utc::now().naive_utc();
        let runtimes = addons
            .into_iter()
            .map(|(name, subs)| crate::addons::AddonRuntime {
                row: crate::addons::addon::Addon {
                    id: uuid::Uuid::new_v4(),
                    name: name.into(),
                    preset: crate::addons::AddonPresetRef {
                        kind: "scripted".into(),
                        config: serde_json::Value::Null.into(),
                    },
                    resources: vec![crate::sdks::stremio::ResourceType::Subtitles],
                    types: None,
                    enabled: true,
                    priority: 0,
                    created_at: now,
                    updated_at: now,
                    system: false,
                    is_default: true,
                    http_redirect_stream: false,
                    subtitle_extraction: false,
                    probe_on_scan: false,
                    seek_previews: false,
                    service_filter: vec![],
                },
                caps: crate::addons::AddonCapabilities {
                    subtitle: Some(std::sync::Arc::new(ScriptedSubtitles(subs))),
                    ..Default::default()
                },
            })
            .collect();
        ctx.addons
            .replace_runtimes_for_test(runtimes);
    }

    /// The movie `tmdb` with one more probed release, named `filename`. Tests
    /// share a data folder, so each that downloads needs a movie of its own.
    async fn movie_with_release(
        ctx: &crate::AppContext,
        tmdb: u32,
        filename: &str,
    ) -> (db::Media, db::Media) {
        let external_ids = db::ExternalIds {
            tmdb: Some(tmdb.into()),
            ..Default::default()
        };
        let mut movie = db::Media {
            id: uuid::Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Movie,
                external_ids: external_ids.clone(),
                season: None,
                episode: None,
            }),
            title: "Heat".into(),
            kind: db::MediaKind::Movie,
            runtime: Some(6000),
            external_ids,
            ..Default::default()
        };
        movie
            .save(&ctx.db)
            .await
            .unwrap();
        let mut source = crate::integration_test::insert_test_source(ctx).await;
        let mut info = source
            .stream_info
            .clone()
            .unwrap();
        info.filename = Some(filename.into());
        source.stream_info = Some(info);
        let mut probe = source
            .probe_data
            .clone()
            .unwrap();
        probe.remux = Some(crate::api::MediaSourceRemuxInfo {
            source: Some(crate::api::ProbeOrigin::Ffprobe),
            provider_info: None,
        });
        source.probe_data = Some(probe);
        source
            .save(&ctx.db)
            .await
            .unwrap();
        // `save` leaves an existing row's parent alone.
        sqlx::query("UPDATE media SET parent_id = ? WHERE id = ?")
            .bind(movie.id)
            .bind(source.id)
            .execute(&ctx.db)
            .await
            .unwrap();
        sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
            .bind(Utc::now().naive_utc() - chrono::Duration::seconds(30))
            .bind(movie.id)
            .execute(&ctx.db)
            .await
            .unwrap();
        (movie, source)
    }

    /// The external subtitles the first source in `body` lists.
    fn externals(body: &serde_json::Value) -> Vec<serde_json::Value> {
        body["MediaSources"][0]["MediaStreams"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["Type"] == "Subtitle" && s["IsExternal"] == true)
            .cloned()
            .collect()
    }

    /// What apps do: play, search, pick one, reload the item, load the track.
    #[tokio::test]
    async fn a_picked_subtitle_is_listed_served_and_deleted() {
        let upstream = httpmock::MockServer::start_async().await;
        let served = upstream
            .mock_async(|when, then| {
                when.path("/file/2");
                then.status(200)
                    .body("1\n00:00:01,000 --> 00:00:02,000\nPicked\n\n2\n00:00:03,000 --> 00:00:04,000\nAgain\n");
            })
            .await;
        upstream
            .mock_async(|when, then| {
                when.path("/file/3");
                then.status(200)
                    .body("<html>quota</html>");
            })
            .await;
        upstream
            .mock_async(|when, then| {
                when.path("/file/1");
                then.status(200)
                    .body("1\n00:00:01,000 --> 00:00:02,000\nOther\n\n2\n00:00:03,000 --> 00:00:04,000\nRelease\n");
            })
            .await;
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let (movie, source) =
            movie_with_release(ctx, 990_001, "Heat.1995.1080p.BluRay.x264-GRP.mkv")
                .await;
        let mut config = db::Settings::get_config(&ctx.db)
            .await
            .unwrap();
        config.max_external_subtitles_per_language = Some(10);
        config.deduplicate_subtitle_tracks = Some(false);
        db::Settings::set_config(&ctx.db, &config)
            .await
            .unwrap();
        install_addon(
            ctx,
            "SubSource",
            vec![
                found(
                    "111",
                    Some("Heat.1995.720p.WEB-DL-OTHER.srt"),
                    upstream.url("/file/1"),
                ),
                found(
                    "[HI]Heat.1995.720p.BluRay.x264-GRP_12",
                    None,
                    upstream.url("/file/2"),
                ),
                found("333", None, upstream.url("/file/3")),
            ],
        );
        let get = |path: String| {
            server
                .get(&path)
                .add_header(http::header::AUTHORIZATION, auth.clone())
        };
        let playback_info = || async {
            server
                .post(&format!("/items/{}/playbackinfo", movie.id))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .json(&json!({}))
                .await
                .json::<serde_json::Value>()
        };
        let playing = externals(&playback_info().await);
        let before = playing.len();
        // What a player gets for the tracks it was given when it started.
        let playing_texts = || async {
            let mut texts = Vec::new();
            for track in &playing {
                texts.push(
                    get(track["DeliveryUrl"]
                        .as_str()
                        .unwrap()
                        .to_string())
                    .await
                    .text(),
                );
            }
            texts
        };
        let texts = playing_texts().await;
        assert!(texts.len() > 1);

        let results: Vec<serde_json::Value> =
            get(format!("/items/{}/remotesearch/subtitles/eng", movie.id))
                .await
                .json();
        let names: Vec<_> = results
            .iter()
            .map(|r| {
                r["Name"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        assert_eq!(
            names,
            [
                "[Match] Heat.1995.720p.BluRay.x264-GRP",
                "English 333",
                "Heat.1995.720p.WEB-DL-OTHER",
            ]
        );
        assert_eq!(results[0]["ProviderName"], "SubSource");
        assert_eq!(results[0]["ThreeLetterISOLanguageName"], "eng");
        assert_eq!(results[0]["HearingImpaired"], true);

        let download = |id: uuid::Uuid, n: usize| {
            server
                .post(&format!(
                    "/items/{id}/remotesearch/subtitles/{}",
                    results[n]["Id"]
                        .as_str()
                        .unwrap()
                ))
                .add_header(http::header::AUTHORIZATION, auth.clone())
        };
        // Wholphin names the source it plays, the others the item.
        download(source.id, 0)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        download(movie.id, 0)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        served
            .assert_async()
            .await;
        // Tracks of a playback that is already going don't move.
        assert_eq!(playing_texts().await, texts);
        // An error page is reported, not listed.
        download(movie.id, 1)
            .expect_failure()
            .await
            .assert_status(StatusCode::INTERNAL_SERVER_ERROR);

        let item: serde_json::Value = get(format!("/items/{}", movie.id))
            .await
            .json();
        let listed = externals(&item);
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0]["Path"], "Heat.1995.720p.BluRay.x264-GRP.srt");
        assert_eq!(listed[0]["Language"], "eng");
        let index = listed[0]["Index"]
            .as_i64()
            .unwrap();

        let played = externals(&playback_info().await);
        assert_eq!(played.len(), before + 1);
        let track = played
            .iter()
            .find(|s| s["Index"] == index)
            .expect("the same index in PlaybackInfo");
        assert_eq!(track["Path"], listed[0]["Path"]);
        for url in [&listed[0]["DeliveryUrl"], &track["DeliveryUrl"]] {
            let text = get(url
                .as_str()
                .unwrap()
                .to_string())
            .await
            .text();
            assert!(text.contains("Picked"), "{text}");
        }
        // The addon's own subtitles still resolve after the new one.
        let addon_track = played
            .iter()
            .find(|s| s["Path"].is_null())
            .expect("an addon subtitle");
        assert!(
            addon_track["Index"]
                .as_i64()
                .unwrap()
                > index
        );

        let delete = |index: i64| {
            server
                .delete(&format!("/videos/{}/subtitles/{index}", movie.id))
                .add_header(http::header::AUTHORIZATION, auth.clone())
        };
        delete(0)
            .expect_failure()
            .await
            .assert_status(StatusCode::NOT_FOUND);
        delete(index)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let item: serde_json::Value = get(format!("/items/{}", movie.id))
            .await
            .json();
        assert!(externals(&item).is_empty());
    }

    /// The item lists a downloaded subtitle even when its first release isn't
    /// probed yet: picking it there must select it once playback probed it.
    #[tokio::test]
    async fn a_picked_subtitle_shows_on_an_unprobed_release() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let (movie, mut source) =
            movie_with_release(ctx, 990_003, "Heat.1995.WEB-DL-GRP.mkv").await;
        crate::downloaded_subtitles::save(
            &ctx.config
                .data_dir,
            movie.id,
            &found("picked", None, String::new()),
            "Picked",
            None,
            b"1\n00:00:01,000 --> 00:00:02,000\nPicked\n",
        )
        .await
        .unwrap();
        let mut set_origin = async |origin| {
            let mut probe = source
                .probe_data
                .clone()
                .unwrap();
            probe.remux = Some(crate::api::MediaSourceRemuxInfo {
                source: Some(origin),
                provider_info: None,
            });
            source.probe_data = Some(probe);
            source
                .save(&ctx.db)
                .await
                .unwrap();
        };
        set_origin(crate::api::ProbeOrigin::FilenameGuess).await;
        let item: serde_json::Value = server
            .get(&format!("/items/{}", movie.id))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .json();
        let listed = externals(&item);
        assert_eq!(listed.len(), 1, "{item}");
        let index = listed[0]["Index"]
            .as_i64()
            .unwrap();
        let text = server
            .get(
                listed[0]["DeliveryUrl"]
                    .as_str()
                    .unwrap(),
            )
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .text();
        assert!(text.contains("Picked"), "{text}");

        set_origin(crate::api::ProbeOrigin::Ffprobe).await;
        let played: serde_json::Value = server
            .post(&format!("/items/{}/playbackinfo", movie.id))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&json!({ "SubtitleStreamIndex": index }))
            .await
            .json();
        let track = &externals(&played)[0];
        assert_ne!(track["Index"], index);
        assert_eq!(
            played["MediaSources"][0]["DefaultSubtitleStreamIndex"],
            track["Index"]
        );
    }

    /// Releases number their tracks differently, so the same index is another
    /// subtitle on each: deleting must go by the one the app was shown.
    #[tokio::test]
    async fn deleting_goes_by_the_release_that_was_shown() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let (movie, _) =
            movie_with_release(ctx, 990_002, "Heat.1995.BluRay-ONE.mkv").await;
        let (_, mut second) =
            movie_with_release(ctx, 990_002, "Heat.1995.WEB-DL-TWO.mkv").await;
        let mut probe = second
            .probe_data
            .clone()
            .unwrap();
        probe
            .media_streams
            .push(crate::api::MediaStream {
                index: 2,
                type_: crate::api::MediaStreamType::Audio,
                codec: Some("aac".into()),
                ..Default::default()
            });
        second.probe_data = Some(probe);
        second
            .save(&ctx.db)
            .await
            .unwrap();
        for name in ["First", "Second"] {
            crate::downloaded_subtitles::save(
                &ctx.config
                    .data_dir,
                movie.id,
                &found(name, None, String::new()),
                name,
                None,
                b"1\n00:00:01,000 --> 00:00:02,000\nHi\n",
            )
            .await
            .unwrap();
        }
        let item = || async {
            server
                .get(&format!("/items/{}", movie.id))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .await
                .json::<serde_json::Value>()
        };
        let body = item().await;
        let sources = body["MediaSources"]
            .as_array()
            .unwrap();
        assert_eq!(sources.len(), 2);
        let index_of = |source: &serde_json::Value, path: &str| {
            source["MediaStreams"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["Path"] == path)
                .unwrap()["Index"]
                .as_i64()
                .unwrap()
        };
        assert_ne!(
            index_of(&sources[0], "First.srt"),
            index_of(&sources[1], "First.srt")
        );
        server
            .delete(&format!(
                "/videos/{}/subtitles/{}",
                sources[1]["Id"]
                    .as_str()
                    .unwrap(),
                index_of(&sources[1], "First.srt")
            ))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let left: Vec<_> = externals(&item().await)
            .iter()
            .map(|s| s["Path"].clone())
            .collect();
        assert_eq!(left, ["Second.srt"]);
    }

    /// A saved subtitle is shown to everyone, so it takes the permission, and a
    /// title hidden from the user is as good as absent.
    #[tokio::test]
    async fn searching_and_saving_take_the_subtitle_permission() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let movie = crate::integration_test::seed_movie(ctx).await;
        sqlx::query("UPDATE media SET certification_age = 18 WHERE id = ?")
            .bind(movie.id)
            .execute(&ctx.db)
            .await
            .unwrap();
        // Nothing was searched, so a save that is let through finds nothing.
        for (is_admin, allowed, max_parental_rating, search, save) in [
            (true, false, None, StatusCode::OK, StatusCode::NOT_FOUND),
            (
                false,
                false,
                None,
                StatusCode::FORBIDDEN,
                StatusCode::FORBIDDEN,
            ),
            (false, true, None, StatusCode::OK, StatusCode::NOT_FOUND),
            (
                false,
                true,
                Some(12),
                StatusCode::NOT_FOUND,
                StatusCode::NOT_FOUND,
            ),
        ] {
            let mut user = db::User::get_by_username(&ctx.db, "test")
                .await
                .unwrap()
                .unwrap();
            user.is_admin = is_admin;
            user.policy = Some(sqlx::types::Json(crate::api::UserPolicy {
                enable_subtitle_management: allowed,
                max_parental_rating,
                ..Default::default()
            }));
            user.save(&ctx.db)
                .await
                .unwrap();
            // What apps go by to show the search at all.
            let me: serde_json::Value = server
                .get("/users/me")
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .await
                .json();
            assert_eq!(
                me["Policy"]["EnableSubtitleManagement"],
                is_admin || allowed
            );
            let url = format!("/items/{}/remotesearch/subtitles", movie.id);
            for (request, expected) in [
                (server.get(&format!("{url}/en")), search),
                (server.post(&format!("{url}/unknown")), save),
            ] {
                let request =
                    request.add_header(http::header::AUTHORIZATION, auth.clone());
                let request = if expected == StatusCode::OK {
                    request
                } else {
                    request.expect_failure()
                };
                request
                    .await
                    .assert_status(expected);
            }
        }
    }

    /// Apps search by the title's id whichever version is playing.
    #[tokio::test]
    async fn a_match_is_for_the_version_played_last() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let (movie, _) =
            movie_with_release(ctx, 990_005, "Heat.1995.1080p.BluRay.x264-ONE.mkv")
                .await;
        movie_with_release(ctx, 990_005, "Heat.1995.1080p.WEB-DL.H.264-TWO.mkv").await;
        install_addon(
            ctx,
            "SubSource",
            vec![
                found(
                    "1",
                    Some("Heat.1995.720p.BluRay.x264-ONE.srt"),
                    String::new(),
                ),
                found(
                    "2",
                    Some("Heat.1995.720p.WEB-DL.H.264-TWO.srt"),
                    String::new(),
                ),
            ],
        );
        let play = |body: serde_json::Value| {
            server
                .post(&format!("/items/{}/playbackinfo", movie.id))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .json(&body)
        };
        let auto: serde_json::Value = play(json!({}))
            .await
            .json();
        let sources = auto["MediaSources"]
            .as_array()
            .unwrap();
        assert_eq!(sources.len(), 2);
        // The first has the title's id here, the second its own; then back.
        for source in [&sources[0], &sources[1], &sources[0]] {
            let played: serde_json::Value =
                play(json!({ "MediaSourceId": source["Id"] }))
                    .await
                    .json();
            let results: Vec<serde_json::Value> = server
                .get(&format!("/items/{}/remotesearch/subtitles/eng", movie.id))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .await
                .json();
            let group = if played["MediaSources"][0]
                .to_string()
                .contains("-ONE")
            {
                "-ONE"
            } else {
                "-TWO"
            };
            let matches: Vec<_> = results
                .iter()
                .filter_map(|r| r["Name"].as_str())
                .filter(|name| name.starts_with("[Match]"))
                .collect();
            assert_eq!(matches.len(), 1, "{results:?}");
            assert!(matches[0].ends_with(group), "{group}: {matches:?}");
        }
    }

    /// Two addons that use the same id, one of them for a styled subtitle, and
    /// an error sent as a subtitle.
    #[tokio::test]
    async fn addons_may_share_ids_send_ass_or_send_errors() {
        let upstream = httpmock::MockServer::start_async().await;
        for (path, body) in [
            (
                "/srt",
                "1\n00:00:01,000 --> 00:00:02,000\nPlain\n\n2\n00:00:03,000 --> 00:00:04,000\nAgain\n",
            ),
            (
                "/ass",
                "[Script Info]\nTitle: x\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\i1}Styled{\\i0}\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Again\n",
            ),
            (
                "/error",
                "1\n00:00:01,000 --> 00:10:00,000\nDaily quota reached\n",
            ),
        ] {
            upstream
                .mock_async(|when, then| {
                    when.path(path);
                    then.status(200)
                        .body(body);
                })
                .await;
        }
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let (movie, _) = movie_with_release(ctx, 990_004, "Heat.1995-GRP.mkv").await;
        install_addons(
            ctx,
            vec![
                (
                    "One",
                    vec![
                        found("7", Some("Plain.srt"), upstream.url("/srt")),
                        found("8", Some("Error.srt"), upstream.url("/error")),
                    ],
                ),
                (
                    "Two",
                    vec![found("7", Some("Styled.ass"), upstream.url("/ass"))],
                ),
            ],
        );
        let results: Vec<serde_json::Value> = server
            .get(&format!("/items/{}/remotesearch/subtitles/eng", movie.id))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .json();
        assert_eq!(results.len(), 3, "{results:?}");
        for result in &results {
            let request = server
                .post(&format!(
                    "/items/{}/remotesearch/subtitles/{}",
                    movie.id,
                    result["Id"]
                        .as_str()
                        .unwrap()
                ))
                .add_header(http::header::AUTHORIZATION, auth.clone());
            if result["Name"] == "Error" {
                request
                    .expect_failure()
                    .await
                    .assert_status(StatusCode::INTERNAL_SERVER_ERROR);
            } else {
                request
                    .await
                    .assert_status(StatusCode::NO_CONTENT);
            }
        }
        let item: serde_json::Value = server
            .get(&format!("/items/{}", movie.id))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .json();
        let listed = externals(&item);
        assert_eq!(listed.len(), 2, "{listed:?}");
        for (path, line) in [("Plain.srt", "Plain"), ("Styled.ass", "Styled")] {
            let url = listed
                .iter()
                .find(|s| s["Path"] == path)
                .unwrap()["DeliveryUrl"]
                .as_str()
                .unwrap()
                .replace("Stream.ass", "Stream.vtt")
                .replace("Stream.srt", "Stream.vtt");
            assert!(url.contains("Stream.vtt"), "{url}");
            let text = server
                .get(&url)
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .await
                .text();
            assert!(text.starts_with("WEBVTT"), "{text}");
            assert!(
                text.contains(&format!("00:00:01.000 --> 00:00:02.000\n{line}\n")),
                "{text}"
            );
        }
    }

    #[tokio::test]
    async fn an_unknown_search_result_is_not_found() {
        let (server, _guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        server
            .post(&format!(
                "/items/{}/remotesearch/subtitles/{}",
                uuid::Uuid::new_v4(),
                uuid::Uuid::new_v4()
            ))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .expect_failure()
            .await
            .assert_status(StatusCode::NOT_FOUND);
    }

    #[test]
    fn search_results_get_a_readable_one_line_name() {
        let name = |id: &str, filename: Option<&str>| {
            super::subtitle_display_name(&found(id, filename, String::new()))
        };
        assert_eq!(name("14168752", Some("Film.WEB-GRP.srt")), "Film.WEB-GRP");
        assert_eq!(
            name("1", Some("Film.A-GRP\nFilm.B-GRP")),
            "Film.A-GRP Film.B-GRP"
        );
        assert_eq!(name("[HI]Film.WEB-GRP_10", None), "Film.WEB-GRP");
        assert_eq!(name("14168752", None), "English 14168752");
        assert_eq!(name("", None), "English");
    }
}
