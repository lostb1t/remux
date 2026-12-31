use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
};
use axum_extra::extract::Query;
use chrono::Datelike;
use remux_macros::{delete, get, post, query};
use serde::Deserialize;
use tracing::warn;
use uuid::Uuid;

use crate::{
    AppState, OptionExt, ResultExt, api,
    api::hls::{etag_matches, if_none_match},
    db,
    db::{ImageKind, auth},
    sdks,
    services::image::{ImageProcessOptions, ImageService},
};
use axum_anyhow::ApiResult as Result;

static IMAGE_CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .user_agent("remux-server/1.0")
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .expect("failed to build image proxy client")
    });

/// Fetch an upstream URL, returning (bytes, content_type).
async fn fetch_upstream(url: &str) -> anyhow::Result<(Vec<u8>, String)> {
    let (bytes, ct, _) = fetch_seen(url).await?;
    Ok((bytes, ct))
}

/// As [`fetch_upstream`], with what tells later whether it was changed.
async fn fetch_seen(url: &str) -> anyhow::Result<(Vec<u8>, String, db::SeenImage)> {
    let resp = remux_utils::retry! {
        attempts: 3,
        delay: 500,
        { IMAGE_CLIENT.get(url).send().await }
    }
    .map_err(|e| anyhow::anyhow!("image fetch failed: {e}"))?;
    let mut seen = seen_image(resp.headers());
    let (bytes, ct) = read_image(resp).await?;
    seen.content = Some(fingerprint(&bytes));
    Ok((bytes, ct, seen))
}

/// Asks the provider of `url` what it has now. `etag` is the one it gave
/// before, with which most answer that nothing changed without sending it.
/// `None` when the provider answers, but not with a picture. An error means that
/// the provider itself has trouble.
pub(crate) async fn fetch_changed(
    url: &str,
    etag: Option<&str>,
) -> anyhow::Result<Option<db::SeenImage>> {
    let mut request = IMAGE_CLIENT.get(url);
    if let Some(etag) = etag {
        request = request.header(header::IF_NONE_MATCH, etag);
    }
    let resp = request
        .send()
        .await?;
    let status = resp.status();
    if status.is_server_error()
        || matches!(
            status,
            StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
        )
    {
        anyhow::bail!("upstream image returned {status}");
    }
    let mut seen = seen_image(resp.headers());
    if status != StatusCode::NOT_MODIFIED {
        let Ok((bytes, _)) = read_image(resp).await else {
            return Ok(None);
        };
        seen.content = Some(fingerprint(&bytes));
    }
    Ok(Some(seen))
}

/// Names a picture by its content.
fn fingerprint(bytes: &[u8]) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, bytes).to_string()
}

fn seen_image(headers: &HeaderMap) -> db::SeenImage {
    let text = |name| {
        headers
            .get(name)
            .and_then(|v: &header::HeaderValue| {
                v.to_str()
                    .ok()
            })
    };
    let max_age = text(header::CACHE_CONTROL)
        .and_then(|value| {
            value
                .split(',')
                .find_map(|part| {
                    part.trim()
                        .strip_prefix("max-age=")
                })
        })
        .and_then(|seconds| {
            seconds
                .parse::<u32>()
                .ok()
        })
        .unwrap_or(0);
    db::SeenImage {
        content: None,
        etag: text(header::ETAG).map(str::to_owned),
        fresh_for: chrono::TimeDelta::seconds(max_age.into()),
    }
}

/// The bytes and type of the image in an upstream's answer.
async fn read_image(resp: reqwest::Response) -> anyhow::Result<(Vec<u8>, String)> {
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("upstream image returned {status}");
    }
    let declared = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| {
            v.to_str()
                .ok()
        })
        .map(str::to_owned);
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| anyhow::anyhow!("image read failed: {e}"))?
        .to_vec();
    let ct = image_content_type(declared.as_deref(), &bytes)
        .ok_or_else(|| anyhow::anyhow!("upstream returned no image ({declared:?})"))?;
    Ok((bytes, ct))
}

/// Notes what was sent for `img`, so that a later change of it is noticed. On
/// its own, so that the client does not wait for the database.
fn remember(db: &sqlx::SqlitePool, img: &db::MediaImage, seen: db::SeenImage) {
    let (db, id) = (db.clone(), img.id);
    tokio::spawn(async move {
        if let Err(e) = db::MediaImage::seen(&db, id, &seen).await {
            warn!(%id, error = %e, "remembering an image failed");
        }
    });
}

/// The bytes and type of the web picture `img` of `media`. A channel logo is
/// kept on disk: a guide asks for hundreds at once.
async fn fetch_item_image(
    db: &sqlx::SqlitePool,
    data_dir: &std::path::Path,
    media: &db::Media,
    img: &db::MediaImage,
) -> anyhow::Result<(Vec<u8>, String)> {
    if media.kind != db::MediaKind::TvChannel {
        let (bytes, ct, seen) = fetch_seen(&img.path).await?;
        remember(db, img, seen);
        return Ok((bytes, ct));
    }
    if let Some((bytes, ct)) = ImageService::cached_remote(data_dir, img).await {
        return Ok((bytes, ct.to_string()));
    }
    let (bytes, ct, seen) = fetch_seen(&img.path).await?;
    remember(db, img, seen);
    if let Err(e) = ImageService::cache_remote(data_dir, img, &bytes).await {
        warn!(id = %media.id, error = %e, "caching channel logo failed");
    }
    Ok((bytes, ct))
}

/// The type to serve a fetched image as: the declared one when it is an image
/// type, else the format its bytes start with. `None` when it is no image.
fn image_content_type(declared: Option<&str>, bytes: &[u8]) -> Option<String> {
    declared
        .filter(|ct| {
            ct.trim_start()
                .get(..6)
                .is_some_and(|t| t.eq_ignore_ascii_case("image/"))
        })
        .map(str::to_owned)
        .or_else(|| {
            image::guess_format(bytes)
                .ok()
                .map(|f| {
                    f.to_mime_type()
                        .to_owned()
                })
        })
}

async fn items_images_inner(
    state: AppState,
    id: Uuid,
    image_type: api::ImageType,
    q: api::ImageQuery,
    headers: HeaderMap,
) -> Result<impl IntoResponse> {
    let opts = ImageProcessOptions {
        fill_width: q.fill_width,
        fill_height: q.fill_height,
        width: q.width,
        height: q.height,
        max_width: q.max_width,
        max_height: q.max_height,
        quality: q.quality,
        blur: q.blur,
        background_color: q
            .background_color
            .clone(),
        format: q
            .format
            .clone(),
    };

    // Resolve to (raw_bytes, content_type, source_key_for_cache, is_remote).
    // is_remote=true means the bytes came from an external URL and must not be
    // re-encoded — proxy them as-is.
    let (bytes, raw_ct, source_key, is_remote): (Vec<u8>, String, String, bool) = {
        let key = id.to_string();
        // A picked group's version id is no row of its own: serve its title's.
        let id = match db::Media::get_by_id(
            &state
                .ctx
                .db,
            &id,
        )
        .await?
        {
            Some(_) => id,
            None => crate::services::VersionId::decode(
                &state
                    .ctx
                    .db,
                id,
            )
            .await
            .map_or(id, |v| v.owner),
        };
        if let Some(media) = db::Media::get_by_id(
            &state
                .ctx
                .db,
            &id,
        )
        .await?
        {
            let kind: ImageKind = image_type
                .to_string()
                .parse()
                .unwrap_or(ImageKind::Primary);
            // A picked version comes back as an item with its own id but
            // the owner's image tags (see `item_for_user`), and a version
            // has no artwork of its own. A tag is the image row's id, so it
            // finds the owner's image without a user; a stream group is
            // shared between titles and has no other way to its owner.
            let media = if matches!(
                media.kind,
                db::MediaKind::Stream | db::MediaKind::StreamGroup
            ) && media
                .images
                .get(kind)
                .is_none()
            {
                let tagged = match q
                    .tag
                    .as_deref()
                    .and_then(|t| Uuid::parse_str(t).ok())
                {
                    Some(tag) => db::MediaImage::get_by_id(
                        &state
                            .ctx
                            .db,
                        &tag,
                    )
                    .await?
                    .map(|img| img.media_id),
                    None => None,
                };
                let owner = match tagged.or(media.parent_id) {
                    Some(owner) => {
                        db::Media::get_by_id(
                            &state
                                .ctx
                                .db,
                            &owner,
                        )
                        .await?
                    }
                    None => None,
                };
                owner.unwrap_or(media)
            } else {
                media
            };
            let is_collection = matches!(media.kind, db::MediaKind::Collection);
            // A generated cover older than the collection's last change
            // (members added or removed) is dropped and redrawn below.
            let media = if is_collection
                && matches!(image_type, api::ImageType::Primary | api::ImageType::Thumb)
                && ImageService::drop_stale_generated_cover(
                    &state
                        .ctx
                        .config
                        .data_dir,
                    &media,
                    &state
                        .ctx
                        .db,
                )
                .await
                .unwrap_or(false)
            {
                db::Media::get_by_id(
                    &state
                        .ctx
                        .db,
                    &id,
                )
                .await?
                .unwrap_or(media)
            } else {
                media
            };
            // Thumb falls back to a synthesized Backdrop+Logo composite
            // (below) when a Backdrop exists; only falls back to Primary
            // outright when there's no Backdrop to synthesize from either.
            // Collections have no dedicated Thumb of their own — Thumb is
            // just the generated Primary artwork (same image, same tag;
            // see `ImageTags` in api/models.rs). Backdrop, unlike Thumb, is
            // NOT derived from Primary: a collection's backdrop must be a
            // real, separately-uploaded image (typically textless) or none
            // at all — it must never silently alias the text-overlaid
            // Primary artwork.
            let img_row = media
                .images
                .get(kind)
                .or_else(|| {
                    if kind == ImageKind::Thumb
                        && !is_collection
                        && media
                            .images
                            .get(ImageKind::Backdrop)
                            .is_none()
                    {
                        media
                            .images
                            .get(ImageKind::Primary)
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    if kind == ImageKind::Thumb && is_collection {
                        media
                            .images
                            .get(ImageKind::Primary)
                    } else {
                        None
                    }
                });

            // A collection's Primary/Thumb can always be regenerated on
            // demand (see the `library_image` branch below) — so for a
            // collection, a DB row whose file has since gone missing (or
            // whose remote URL no longer resolves) should fall through to
            // regenerating it instead of 404ing outright, same as having no
            // row at all. Backdrop is deliberately excluded: it must be a
            // real, separately-uploaded image or nothing — never silently
            // substituted with the (text-overlaid) generated artwork.
            let can_regenerate = is_collection
                && matches!(
                    image_type,
                    api::ImageType::Primary | api::ImageType::Thumb
                );
            // A tag can name another of the item's images of this type,
            // such as a poster in the reader's language. When that one
            // can't be loaded, the stored image is served instead.
            let tagged_row = match q
                .tag
                .as_deref()
                .and_then(|t| Uuid::parse_str(t).ok())
            {
                Some(tag) if img_row.is_none_or(|img| img.id != tag) => {
                    db::MediaImage::get_by_id(
                        &state
                            .ctx
                            .db,
                        &tag,
                    )
                    .await?
                    .filter(|img| {
                        img.media_id == media.id && img.image_type == kind.to_string()
                    })
                }
                _ => None,
            };
            let from_tagged_row = match &tagged_row {
                Some(img) => {
                    let loaded = if img
                        .path
                        .starts_with('/')
                    {
                        ImageService::serve_local(&std::path::PathBuf::from(&img.path))
                            .await
                            .map(|(b, ct)| (b, ct.to_string(), false))
                    } else {
                        fetch_item_image(
                            &state
                                .ctx
                                .db,
                            &state
                                .ctx
                                .config
                                .data_dir,
                            &media,
                            img,
                        )
                        .await
                        .map(|(b, ct)| (b, ct, true))
                    };
                    match loaded {
                        Ok((b, ct, upstream)) => Some((
                            b,
                            ct,
                            img.id
                                .to_string(),
                            upstream,
                        )),
                        Err(e) => {
                            warn!(id = %id, error = %e, "tagged image unavailable, serving the stored one");
                            None
                        }
                    }
                }
                None => None,
            };
            let served_from_row = match from_tagged_row {
                Some(t) => Some(t),
                None => match img_row {
                    Some(img) => {
                        let source_key = img
                            .id
                            .to_string();
                        if img
                            .path
                            .starts_with('/')
                        {
                            let path = std::path::PathBuf::from(&img.path);
                            match ImageService::serve_local(&path).await {
                                Ok((b, ct)) => {
                                    Some((b, ct.to_string(), source_key, false))
                                }
                                Err(e) if can_regenerate => {
                                    warn!(id = %id, error = %e, "stored collection image file missing, regenerating");
                                    None
                                }
                                Err(e) => {
                                    return Err(e)
                                        .context_not_found("image file not found");
                                }
                            }
                        } else {
                            // Always proxy external URLs rather than redirecting — some clients
                            // (e.g. Infuse) do not follow redirects for image requests.
                            match fetch_item_image(
                                &state
                                    .ctx
                                    .db,
                                &state
                                    .ctx
                                    .config
                                    .data_dir,
                                &media,
                                &img,
                            )
                            .await
                            {
                                Ok((b, ct)) => Some((b, ct, source_key, true)),
                                Err(e) if can_regenerate => {
                                    warn!(id = %id, error = %e, "stored collection image fetch failed, regenerating");
                                    None
                                }
                                Err(e) => {
                                    return Err(e)
                                        .context_not_found("image fetch failed");
                                }
                            }
                        }
                    }
                    None => None,
                },
            };

            if let Some(t) = served_from_row {
                t
            } else if kind == ImageKind::Thumb
                && !is_collection
                && let Some(backdrop) = media
                    .images
                    .get(ImageKind::Backdrop)
            {
                let logo = media
                    .images
                    .get(ImageKind::Logo);
                let (bytes, cache_key) = ImageService::cached_synthetic_thumb(
                    &state
                        .ctx
                        .config
                        .data_dir,
                    backdrop.id,
                    logo.map(|l| l.id),
                    &backdrop.path,
                    logo.map(|l| {
                        l.path
                            .as_str()
                    }),
                    &media.title,
                )
                .await
                .context_internal("thumb generation failed")?;
                (bytes, "image/jpeg".to_string(), cache_key, false)
            } else if kind == ImageKind::Primary
                && matches!(media.kind, db::MediaKind::Movie | db::MediaKind::Series)
            {
                // No poster: a generated title card, never stored, so a poster
                // added by a later refresh takes over (see `ImageTags` in
                // api/models.rs for the tag).
                let year = media
                    .released_at
                    .map(|d| d.year());
                let title = title_card_title(
                    &state
                        .ctx
                        .db,
                    &media,
                    year,
                    q.tag
                        .as_deref(),
                )
                .await;
                let (bytes, cache_key) = ImageService::cached_title_card(
                    &state
                        .ctx
                        .config
                        .data_dir,
                    media.id,
                    &title,
                    year,
                )
                .await
                .context_internal("title card generation failed")?;
                (bytes, "image/jpeg".to_string(), cache_key, false)
            } else if can_regenerate {
                let b = ImageService::library_image(
                    &state
                        .ctx
                        .config
                        .data_dir,
                    id,
                    &media.title,
                    &state
                        .ctx
                        .db,
                )
                .await
                .context_not_found("no backdrop available for library")?;
                // Reload the newly-inserted image row to get its stable UUID
                let img_row = db::MediaImage::get_for_media(
                    &state
                        .ctx
                        .db,
                    &id,
                )
                .await
                .unwrap_or_default()
                .primary
                .into_iter()
                .find(|i| i.image_index == 0);
                let source_key = img_row
                    .map(|i| {
                        i.id.to_string()
                    })
                    .unwrap_or_else(|| format!("placeholder:{id}"));
                (b, "image/jpeg".to_string(), source_key, false)
            } else {
                return Err(anyhow::anyhow!("image not found"))
                    .context_not_found("image not found");
            }
        } else {
            // Not in DB — cached search result.
            let url = state
                .ctx
                .store
                .get::<db::Media>(key.clone())
                .and_then(|m| match image_type {
                    api::ImageType::Primary | api::ImageType::Thumb => m
                        .get_image(ImageKind::Primary)
                        .map(str::to_owned),
                    api::ImageType::Backdrop => m
                        .get_image(ImageKind::Backdrop)
                        .map(str::to_owned),
                    api::ImageType::Logo | api::ImageType::LogoImageAspectRatio => m
                        .get_image(ImageKind::Logo)
                        .map(str::to_owned),
                });
            let url = url.context_not_found("media image not found")?;
            let (b, ct) = fetch_upstream(&url)
                .await
                .context_not_found("image fetch failed")?;
            (b, ct, url, true)
        }
    };

    // Apply resize/quality/blur/format transforms (cached) for local images only.
    // Remote images are proxied as-is — re-encoding adds latency with no benefit.
    let (final_bytes, content_type): (Vec<u8>, String) = if is_remote {
        (bytes, raw_ct)
    } else {
        let (b, ct) = ImageService::process_image(
            &state
                .ctx
                .config
                .data_dir,
            bytes,
            &opts,
            &source_key,
        )
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
        .context_internal("image processing failed")?;
        (b, ct.to_string())
    };

    // Told by its content: a tag also names the picture sent in place of one
    // that can't be loaded right now.
    let etag = format!("\"{}\"", fingerprint(&final_bytes));
    let caching = [
        (header::CACHE_CONTROL, "max-age=86400".to_string()),
        (header::ETAG, etag.clone()),
    ];
    if etag_matches(if_none_match(&headers).as_deref(), &etag) {
        return Ok((StatusCode::NOT_MODIFIED, caching).into_response());
    }

    Ok((
        [
            (header::CONTENT_TYPE, content_type),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            (header::CONTENT_SECURITY_POLICY, IMAGE_CSP.to_string()),
        ],
        caching,
        final_bytes,
    )
        .into_response())
}

/// The title a movie's or series' title card shows: the one of its stored and
/// translated titles whose card `tag` names, else the stored title.
async fn title_card_title(
    db: &sqlx::SqlitePool,
    media: &db::Media,
    year: Option<i32>,
    tag: Option<&str>,
) -> String {
    let Some(tag) = tag else {
        return media
            .title
            .clone();
    };
    let translated = db::MediaTranslation::titles_without_primary(db, media.id)
        .await
        .unwrap_or_else(|e| {
            warn!(id = %media.id, error = %e, "loading translated titles failed");
            Vec::new()
        });
    std::iter::once(
        media
            .title
            .clone(),
    )
    .chain(
        translated
            .into_iter()
            .map(|(_, title)| {
                title
                    .trim()
                    .to_string()
            }),
    )
    .find(|title| ImageService::title_card_tag(title, year) == tag)
    .unwrap_or_else(|| {
        media
            .title
            .clone()
    })
}

/// Opened on its own, an image (an SVG, say) runs no script and gets no origin.
const IMAGE_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; sandbox";

// --- GET ---

#[get("/items/{id}/images")]
pub async fn get_item_image_infos(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct ImageInfo {
        image_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        image_index: Option<i64>,
        image_tag: String,
        path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        width: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        height: Option<i64>,
        size: u64,
    }

    let images = db::MediaImage::get_for_media(
        &state
            .ctx
            .db,
        &id,
    )
    .await?;

    let infos: Vec<ImageInfo> = images
        .into_iter()
        .map(|img| {
            let size = if img
                .path
                .starts_with('/')
            {
                std::fs::metadata(&img.path)
                    .map(|m| m.len())
                    .unwrap_or(0)
            } else {
                0
            };
            let image_type = match img
                .image_type
                .as_str()
            {
                "primary" => "Primary",
                "backdrop" => "Backdrop",
                "logo" => "Logo",
                "thumb" => "Thumb",
                other => other,
            }
            .to_owned();
            ImageInfo {
                image_type,
                image_index: if img.image_index == 0 {
                    None
                } else {
                    Some(img.image_index)
                },
                image_tag: img
                    .id
                    .simple()
                    .to_string(),
                path: img.path,
                width: img.width,
                height: img.height,
                size,
            }
        })
        .collect();

    Ok(axum::Json(infos))
}

#[get("/items/{id}/images/{image_type}")]
pub async fn items_images(
    State(state): State<AppState>,
    Path((id, image_type)): Path<(Uuid, api::ImageType)>,
    Query(q): Query<api::ImageQuery>,
    headers: HeaderMap,
) -> Result<impl IntoResponse> {
    items_images_inner(state, id, image_type, q, headers).await
}

#[get("/items/{id}/images/{image_type}/{index}")]
pub async fn items_images_indexed(
    State(state): State<AppState>,
    Path((id, image_type, _index)): Path<(Uuid, api::ImageType, usize)>,
    Query(q): Query<api::ImageQuery>,
    headers: HeaderMap,
) -> Result<impl IntoResponse> {
    items_images_inner(state, id, image_type, q, headers).await
}

/// Render a collection's generated image from draft, unsaved config — nothing
/// is written to disk or the DB. Lets the dashboard's "Update preview" show
/// what a config/filter change would produce without persisting it; only the
/// real Save action (`PATCH /items/{id}`) commits anything.
#[post("/items/{id}/imagepreview")]
pub async fn preview_collection_image(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Path(id): Path<Uuid>,
    Json(payload): Json<sdks::remux::PreviewCollectionImagePayload>,
) -> Result<impl IntoResponse> {
    let media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await?
    .context_not_found("item not found")?;

    let (bytes, content_type) = ImageService::generate_preview(
        id,
        &media.title,
        &state
            .ctx
            .db,
        &payload.image_config,
        payload
            .smart_filter
            .as_ref(),
    )
    .await
    .context_internal("failed to generate preview")?;

    // The dashboard SDK client always reads responses as JSON text (see
    // Client::execute_arc), so raw image bytes can't go back as the body —
    // base64-envelope them instead. The dashboard turns this straight back
    // into a `data:` URL, matching the format its local-file picker already
    // produces client-side.
    use base64::Engine;
    Ok(axum::Json(api::CollectionImagePreviewResponse {
        content_type: content_type.to_string(),
        data: base64::engine::general_purpose::STANDARD.encode(&bytes),
    }))
}

// --- POST (upload) ---

async fn upload_item_image_inner(
    state: AppState,
    id: Uuid,
    kind: ImageKind,
    image: api::image::JellyfinImage,
) -> Result<impl IntoResponse> {
    // A GIF poster is always served as-is to preserve animation, so it can
    // never be composite source material for the collection image
    // configurator (which flattens everything to a static JPEG). Gate on the
    // upload itself rather than a mode/setting so this can't be misconfigured.
    let is_gif = crate::api::image::detect_content_type(&image.bytes) == "image/gif";
    let (is_collection_kind, is_collection_source, title) = {
        let media = db::Media::get_by_id(
            &state
                .ctx
                .db,
            &id,
        )
        .await?
        .context_not_found("item not found")?;
        let is_collection_kind = kind == ImageKind::Primary
            && matches!(
                media.kind,
                db::MediaKind::Collection | db::MediaKind::Folder
            );
        (
            is_collection_kind,
            is_collection_kind
                && !is_gif
                && media
                    .collection_image_config
                    .is_some(),
            media
                .title
                .clone(),
        )
    };
    let storage_kind = if is_collection_source {
        ImageKind::Backdrop
    } else {
        kind
    };

    ImageService::save_image(
        &state
            .ctx
            .config
            .data_dir,
        id,
        storage_kind,
        &image.bytes,
        &state
            .ctx
            .db,
    )
    .await
    .context_internal("failed to save image")?;

    if is_collection_source {
        // Keep the uploaded file as the source image and regenerate Primary
        // from it whenever the collection overlay changes.
        ImageService::delete_image(
            &state
                .ctx
                .config
                .data_dir,
            id,
            ImageKind::Primary,
            &state
                .ctx
                .db,
        )
        .await
        .context_internal("failed to clear generated image")?;
        ImageService::library_image(
            &state
                .ctx
                .config
                .data_dir,
            id,
            &title,
            &state
                .ctx
                .db,
        )
        .await
        .context_internal("failed to generate collection image")?;
    } else if is_collection_kind && is_gif {
        // Drop any existing image config: it no longer applies once the
        // collection has a raw GIF poster, and this also hides the
        // layout/overlay configurator in the dashboard for it.
        sqlx::query("UPDATE media SET collection_image_config = NULL WHERE id = ?")
            .bind(id)
            .execute(
                &state
                    .ctx
                    .db,
            )
            .await
            .context_internal("failed to clear collection image config")?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Remux extension: the metadata language an uploaded or deleted image is
/// for. Without it, or in the server language, the change is to the image
/// every reader sees.
#[query]
#[derive(Debug)]
pub struct ImageLanguageQuery {
    remux_metadata_language: Option<sdks::remux::MetadataLanguage>,
}

/// The non-default language `q` targets. Only Primary images are stored per
/// language.
async fn image_language(
    state: &AppState,
    session: &auth::AdminSession,
    kind: ImageKind,
    q: ImageLanguageQuery,
) -> Result<Option<sdks::remux::MetadataLanguage>> {
    let Some(requested) = q.remux_metadata_language else {
        return Ok(None);
    };
    let language = session
        .editing_language(
            &state
                .ctx
                .db,
            Some(requested),
        )
        .await;
    if language.is_some() && kind != ImageKind::Primary {
        return None.context_bad_request("only Primary images can be set per language");
    }
    Ok(language)
}

async fn upload_item_image_for(
    state: AppState,
    session: auth::AdminSession,
    id: Uuid,
    kind: ImageKind,
    q: ImageLanguageQuery,
    image: api::image::JellyfinImage,
) -> Result<axum::response::Response> {
    let Some(language) = image_language(&state, &session, kind, q).await? else {
        return Ok(upload_item_image_inner(state, id, kind, image)
            .await?
            .into_response());
    };
    db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await?
    .context_not_found("item not found")?;
    ImageService::save_translated_image(
        &state
            .ctx
            .config
            .data_dir,
        id,
        kind,
        &language,
        &image.bytes,
        &state
            .ctx
            .db,
    )
    .await
    .context_internal("failed to save image")?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[post("/items/{id}/images/{image_type}")]
pub async fn upload_item_image(
    State(state): State<AppState>,
    session: auth::AdminSession,
    Path((id, image_type)): Path<(Uuid, String)>,
    Query(q): Query<ImageLanguageQuery>,
    image: api::image::JellyfinImage,
) -> Result<impl IntoResponse> {
    upload_item_image_for(state, session, id, parse_image_kind(&image_type), q, image)
        .await
}

#[post("/items/{id}/images/{image_type}/{index}")]
pub async fn upload_item_image_indexed(
    State(state): State<AppState>,
    session: auth::AdminSession,
    Path((id, image_type, _index)): Path<(Uuid, String, usize)>,
    Query(q): Query<ImageLanguageQuery>,
    image: api::image::JellyfinImage,
) -> Result<impl IntoResponse> {
    upload_item_image_for(state, session, id, parse_image_kind(&image_type), q, image)
        .await
}

// --- DELETE ---

async fn delete_item_image_inner(
    state: AppState,
    id: Uuid,
    kind: ImageKind,
) -> Result<impl IntoResponse> {
    let has_collection_source = {
        let media = db::Media::get_by_id(
            &state
                .ctx
                .db,
            &id,
        )
        .await?;
        kind == ImageKind::Primary
            && media
                .as_ref()
                .is_some_and(|item| {
                    matches!(
                        item.kind,
                        db::MediaKind::Collection | db::MediaKind::Folder
                    ) && item
                        .collection_image_config
                        .is_some()
                })
    };
    ImageService::delete_image(
        &state
            .ctx
            .config
            .data_dir,
        id,
        kind,
        &state
            .ctx
            .db,
    )
    .await
    .context_internal("failed to delete image")?;
    if has_collection_source {
        ImageService::delete_image(
            &state
                .ctx
                .config
                .data_dir,
            id,
            ImageKind::Backdrop,
            &state
                .ctx
                .db,
        )
        .await
        .context_internal("failed to delete custom collection source")?;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_item_image_for(
    state: AppState,
    session: auth::AdminSession,
    id: Uuid,
    kind: ImageKind,
    q: ImageLanguageQuery,
) -> Result<axum::response::Response> {
    let Some(language) = image_language(&state, &session, kind, q).await? else {
        return Ok(delete_item_image_inner(state, id, kind)
            .await?
            .into_response());
    };
    ImageService::delete_translated_image(
        &state
            .ctx
            .config
            .data_dir,
        id,
        kind,
        &language,
        &state
            .ctx
            .db,
    )
    .await
    .context_internal("failed to delete image")?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[delete("/items/{id}/images/{image_type}")]
pub async fn delete_item_image(
    State(state): State<AppState>,
    session: auth::AdminSession,
    Path((id, image_type)): Path<(Uuid, String)>,
    Query(q): Query<ImageLanguageQuery>,
) -> Result<impl IntoResponse> {
    delete_item_image_for(state, session, id, parse_image_kind(&image_type), q).await
}

#[delete("/items/{id}/images/{image_type}/{index}")]
pub async fn delete_item_image_indexed(
    State(state): State<AppState>,
    session: auth::AdminSession,
    Path((id, image_type, _index)): Path<(Uuid, String, usize)>,
    Query(q): Query<ImageLanguageQuery>,
) -> Result<impl IntoResponse> {
    delete_item_image_for(state, session, id, parse_image_kind(&image_type), q).await
}

#[derive(::schemars::JsonSchema, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RemoteImageDownloadQuery {
    #[serde(rename = "Type")]
    pub image_type: String,
    #[serde(rename = "ImageUrl")]
    pub image_url: String,
}

#[post("/items/{id}/remoteimages/download")]
pub async fn download_remote_image(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Path(id): Path<Uuid>,
    Query(q): Query<RemoteImageDownloadQuery>,
) -> Result<impl IntoResponse> {
    let (bytes, _ct) = fetch_upstream(&q.image_url)
        .await
        .context_bad_request("failed to fetch remote image")?;
    let kind = parse_image_kind(&q.image_type);
    ImageService::save_image(
        &state
            .ctx
            .config
            .data_dir,
        id,
        kind,
        &bytes,
        &state
            .ctx
            .db,
    )
    .await
    .context_internal("failed to save image")?;
    Ok(StatusCode::NO_CONTENT)
}

/// Convert a Jellyfin URL path segment (e.g. "Thumb", "Primary") to `ImageKind`.
/// Routes through `api::ImageType` so Thumb→Primary and LogoImageAspectRatio→Logo
/// semantics are preserved.
fn parse_image_kind(s: &str) -> ImageKind {
    s.parse::<api::ImageType>()
        .map(|t| {
            t.to_string()
                .parse()
                .unwrap_or(ImageKind::Primary)
        })
        .unwrap_or(ImageKind::Primary)
}

#[cfg(test)]
mod tests {
    use crate::{
        db,
        integration_test::{AUTH_HEADER, auth_header_with_token, authenticated_server},
    };
    use axum::http::{HeaderValue, StatusCode, header::AUTHORIZATION};
    use axum_test::TestServer;
    use base64::Engine as _;
    use serde_json::json;

    /// A test server whose images land in a temp data dir, signed in as admin.
    async fn image_server() -> (
        TestServer,
        crate::integration_test::TestGuard,
        String,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (server, guard) =
            crate::integration_test::new_test_server_with_config(crate::Config {
                database_url: Some("sqlite::memory:".into()),
                data_dir: dir
                    .path()
                    .to_path_buf(),
                torrent_http_port: None,
                torrent_peer_port: None,
                disable_dht: true,
                disable_startup_tasks: true,
                ..Default::default()
            })
            .await
            .unwrap();
        let body: serde_json::Value = server
            .post("/users/authenticatebyname")
            .add_header(AUTHORIZATION, HeaderValue::from_static(AUTH_HEADER))
            .json(&json!({"Username": "test", "Pw": "test"}))
            .await
            .json();
        let auth = auth_header_with_token(
            body["AccessToken"]
                .as_str()
                .unwrap(),
        );
        (server, guard, auth, dir)
    }

    async fn collection(db: &sqlx::SqlitePool) -> db::Media {
        let mut collection = db::Media {
            title: "Heist Night".into(),
            kind: db::MediaKind::Collection,
            ..Default::default()
        };
        collection
            .save(db)
            .await
            .unwrap();
        collection
    }

    async fn collection_cover(
        server: &TestServer,
        auth: &str,
        id: uuid::Uuid,
    ) -> serde_json::Value {
        let item: serde_json::Value = server
            .get(&format!("/items/{id}"))
            .add_header(AUTHORIZATION, HeaderValue::from_str(auth).unwrap())
            .await
            .json();
        item["Remux"]["CollectionCover"].clone()
    }

    async fn save_text_overlay(server: &TestServer, auth: &str, id: uuid::Uuid) {
        server
            .patch(&format!("/items/{id}"))
            .add_header(AUTHORIZATION, HeaderValue::from_str(auth).unwrap())
            .json(&json!({
                "ImageConfig": {"overlay": {"type": "text"}, "layout": "none"}
            }))
            .await
            .assert_status_success();
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::RgbImage::from_pixel(width, height, image::Rgb([200, 40, 40]))
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        bytes
    }

    /// Asks twice for the picture of a `kind` item, then once more after its
    /// images were refreshed. Returns how often the picture's host was asked
    /// after the second and the third request.
    async fn upstream_hits(kind: db::MediaKind) -> (usize, usize) {
        let (server, guard, _auth, _dir) = image_server().await;
        let upstream = httpmock::MockServer::start_async().await;
        let picture = png(8, 8);
        let mock = upstream
            .mock_async(|when, then| {
                when.path("/logo");
                then.status(200)
                    .header("content-type", "image/png")
                    .body(&picture);
            })
            .await;
        let db = &guard
            .0
            .db;
        let mut item = db::Media {
            title: "NRK 1".into(),
            kind,
            ..Default::default()
        };
        item.save(db)
            .await
            .unwrap();
        db::MediaImage::save(
            db,
            item.id,
            db::ImageKind::Primary,
            &upstream.url("/logo"),
            None,
            None,
        )
        .await
        .unwrap();
        let url = format!("/items/{}/images/primary", item.id);
        let get = async || {
            let resp = server
                .get(&url)
                .await;
            resp.assert_status_ok();
            assert_eq!(resp.header("content-type"), "image/png");
            assert_eq!(
                resp.as_bytes()
                    .as_ref(),
                picture.as_slice()
            );
        };

        get().await;
        get().await;
        let twice = mock
            .hits_async()
            .await;
        db::MediaImage::rotate_remote_ids(db, &[item.id])
            .await
            .unwrap();
        get().await;
        (
            twice,
            mock.hits_async()
                .await,
        )
    }

    /// A channel logo is fetched once, and again after an image refresh.
    #[tokio::test]
    async fn a_channel_logo_is_fetched_once() {
        assert_eq!(upstream_hits(db::MediaKind::TvChannel).await, (1, 2));
    }

    /// Other web pictures are not kept on disk.
    #[tokio::test]
    async fn other_web_pictures_are_not_cached() {
        assert_eq!(upstream_hits(db::MediaKind::Collection).await, (2, 3));
    }

    /// A cover uploaded before the collection had an image config (before the
    /// configurator existed) is offered to it, and the first saved config
    /// keeps it as the source image instead of replacing it with a collage.
    #[tokio::test]
    async fn first_image_config_keeps_an_uploaded_cover() {
        let (server, guard, auth, _dir) = image_server().await;
        let db = &guard
            .0
            .db;
        let collection = collection(db).await;
        let cover = png(200, 300);
        server
            .post(&format!("/items/{}/images/primary", collection.id))
            .add_header(AUTHORIZATION, HeaderValue::from_str(&auth).unwrap())
            .text(base64::engine::general_purpose::STANDARD.encode(&cover))
            .await
            .assert_status_success();
        assert_eq!(
            collection_cover(&server, &auth, collection.id).await,
            json!("uploaded")
        );

        save_text_overlay(&server, &auth, collection.id).await;

        let images = db::MediaImage::get_for_media(db, &collection.id)
            .await
            .unwrap();
        let source = images
            .get(db::ImageKind::Backdrop)
            .expect("the cover is kept as the source image");
        assert_eq!(
            tokio::fs::read(&source.path)
                .await
                .unwrap(),
            cover
        );
        assert!(
            images
                .get(db::ImageKind::Primary)
                .is_none(),
            "Primary is regenerated from the source with the overlay"
        );
        assert_eq!(
            collection_cover(&server, &auth, collection.id).await,
            json!(null)
        );
        let generated = server
            .get(&format!("/items/{}/images/primary", collection.id))
            .await;
        generated.assert_status_ok();
        assert_eq!(
            generated.header("content-type"),
            "image/jpeg",
            "{}",
            generated.text()
        );
    }

    /// The fallback cover is saved under a marked name, so the configurator
    /// knows it is generated; an upload drops it and is offered as the source.
    #[tokio::test]
    async fn the_generated_cover_is_marked_and_an_upload_replaces_it() {
        let (server, guard, auth, _dir) = image_server().await;
        let db = &guard
            .0
            .db;
        let collection = collection(db).await;
        server
            .get(&format!("/items/{}/images/primary", collection.id))
            .await
            .assert_status_ok();
        let generated = db::MediaImage::get_for_media(db, &collection.id)
            .await
            .unwrap()
            .get(db::ImageKind::Primary)
            .cloned()
            .expect("the fallback cover is stored");
        assert!(
            generated
                .path
                .contains("primary.generated."),
            "{}",
            generated.path
        );
        assert_eq!(
            collection_cover(&server, &auth, collection.id).await,
            json!(null)
        );

        server
            .post(&format!("/items/{}/images/primary", collection.id))
            .add_header(AUTHORIZATION, HeaderValue::from_str(&auth).unwrap())
            .text(base64::engine::general_purpose::STANDARD.encode(png(200, 300)))
            .await
            .assert_status_success();
        assert!(!std::path::Path::new(&generated.path).exists());
        assert_eq!(
            collection_cover(&server, &auth, collection.id).await,
            json!("uploaded")
        );
    }

    /// A fallback cover generated before the collection had a config is just
    /// regenerated: keeping it would draw the old title under the overlay.
    #[tokio::test]
    async fn first_image_config_replaces_a_generated_cover() {
        let (server, guard, auth, dir) = image_server().await;
        let db = &guard
            .0
            .db;
        let collection = collection(db).await;
        let path = dir
            .path()
            .join("primary.jpg");
        tokio::fs::write(&path, b"generated")
            .await
            .unwrap();
        db::MediaImage::save(
            db,
            collection.id,
            db::ImageKind::Primary,
            path.to_str()
                .unwrap(),
            Some(960),
            Some(540),
        )
        .await
        .unwrap();
        assert_eq!(
            collection_cover(&server, &auth, collection.id).await,
            json!(null),
            "the configurator is not hidden for it"
        );

        save_text_overlay(&server, &auth, collection.id).await;

        assert!(
            db::MediaImage::get_for_media(db, &collection.id)
                .await
                .unwrap()
                .get(db::ImageKind::Backdrop)
                .is_none()
        );
    }

    /// A GIF cover keeps the configurator hidden and is never flattened.
    #[tokio::test]
    async fn a_gif_cover_is_not_taken_as_a_source() {
        let (server, guard, auth, _dir) = image_server().await;
        let db = &guard
            .0
            .db;
        let collection = collection(db).await;
        server
            .post(&format!("/items/{}/images/primary", collection.id))
            .add_header(AUTHORIZATION, HeaderValue::from_str(&auth).unwrap())
            .text("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7")
            .await
            .assert_status_success();
        assert_eq!(
            collection_cover(&server, &auth, collection.id).await,
            json!("gif")
        );

        save_text_overlay(&server, &auth, collection.id).await;

        assert!(
            db::MediaImage::get_for_media(db, &collection.id)
                .await
                .unwrap()
                .get(db::ImageKind::Backdrop)
                .is_none()
        );
    }

    /// As in Jellyfin (`RequiresElevation`), only admins change an item's
    /// artwork; any user could replace or delete posters before.
    #[tokio::test]
    async fn only_admins_change_item_artwork() {
        let (server, guard, admin_token) = authenticated_server().await;
        let ctx = &guard.0;
        let admin = auth_header_with_token(&admin_token);
        let mut movie = db::Media {
            title: "Movie".into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: Some(
                    db::NonEmptyString::try_new("tt0000001".to_string()).unwrap(),
                ),
                ..Default::default()
            },
            ..Default::default()
        };
        movie
            .save(&ctx.db)
            .await
            .unwrap();
        db::MediaImage::save(
            &ctx.db,
            movie.id,
            db::ImageKind::Primary,
            "/poster.png",
            None,
            None,
        )
        .await
        .unwrap();

        server
            .post("/users/new")
            .add_header(AUTHORIZATION, HeaderValue::from_str(&admin).unwrap())
            .json(&json!({"Name": "viewer", "Password": "viewer"}))
            .await
            .assert_status_ok();
        let viewer: remux_sdks::remux::AuthenticationInfo = server
            .post("/users/authenticatebyname")
            .add_header(AUTHORIZATION, HeaderValue::from_static(AUTH_HEADER))
            .json(&json!({"Username": "viewer", "Pw": "viewer"}))
            .await
            .json();
        let viewer = auth_header_with_token(
            viewer
                .access_token
                .as_deref()
                .unwrap(),
        );

        let path = format!("/items/{}/images/primary", movie.id);
        server
            .delete(&path)
            .add_header(AUTHORIZATION, HeaderValue::from_str(&viewer).unwrap())
            .expect_failure()
            .await
            .assert_status(StatusCode::FORBIDDEN);
        server
            .post(&path)
            .add_header(AUTHORIZATION, HeaderValue::from_str(&viewer).unwrap())
            .text("aGVsbG8=")
            .expect_failure()
            .await
            .assert_status(StatusCode::FORBIDDEN);
        assert!(
            db::MediaImage::get_for_media(&ctx.db, &movie.id)
                .await
                .unwrap()
                .get(db::ImageKind::Primary)
                .is_some(),
            "the poster is untouched"
        );

        server
            .delete(&path)
            .add_header(AUTHORIZATION, HeaderValue::from_str(&admin).unwrap())
            .await
            .assert_status_success();
    }

    /// A local upstream that serves each path's (content type, body) and
    /// counts the requests it gets.
    async fn upstream(
        routes: Vec<(&'static str, &'static str, Vec<u8>)>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use axum::{http::header::CONTENT_TYPE, routing::get};
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut router = axum::Router::new();
        for (path, content_type, body) in routes {
            let hits = hits.clone();
            router = router.route(
                path,
                get(move || async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    ([(CONTENT_TYPE, content_type)], body)
                }),
            );
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await });
        (format!("http://{addr}"), hits)
    }

    async fn movie(db: &sqlx::SqlitePool) -> db::Media {
        let external_ids = db::ExternalIds {
            imdb: Some(db::NonEmptyString::try_new("tt0000001".to_string()).unwrap()),
            ..Default::default()
        };
        let mut movie = db::Media {
            id: uuid::Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Movie,
                external_ids: external_ids.clone(),
                season: None,
                episode: None,
            }),
            title: "Heist Night".into(),
            kind: db::MediaKind::Movie,
            external_ids,
            ..Default::default()
        };
        movie
            .save(db)
            .await
            .unwrap();
        movie
    }

    const PAGE: &str = "<!doctype html><script>document.title = 'ran'</script>";

    /// A URL in `tag` is never fetched: the item's own image is served, and an
    /// unknown item is a 404 whatever the tag says.
    #[tokio::test]
    async fn a_url_tag_is_not_fetched() {
        let (server, guard, auth, _dir) = image_server().await;
        let db = &guard
            .0
            .db;
        let (base, hits) = upstream(vec![(
            "/page.html",
            "text/html",
            PAGE.as_bytes()
                .to_vec(),
        )])
        .await;
        let target = format!("{base}/page.html");
        let movie = movie(db).await;
        let poster = png(20, 30);
        server
            .post(&format!("/items/{}/images/primary", movie.id))
            .add_header(AUTHORIZATION, HeaderValue::from_str(&auth).unwrap())
            .text(base64::engine::general_purpose::STANDARD.encode(&poster))
            .await
            .assert_status_success();

        for name in ["tag", "Tag"] {
            let unknown = server
                .get(&format!("/items/{}/images/primary", uuid::Uuid::new_v4()))
                .add_query_param(name, &target)
                .expect_failure()
                .await;
            unknown.assert_status(StatusCode::NOT_FOUND);

            let known = server
                .get(&format!("/items/{}/images/primary", movie.id))
                .add_query_param(name, &target)
                .await;
            known.assert_status_ok();
            assert_eq!(known.header("content-type"), "image/png");
            assert!(
                !known
                    .text()
                    .contains("<script>")
            );

            server
                .get(&format!("/items/{}/images/backdrop/0", movie.id))
                .add_query_param(name, &target)
                .expect_failure()
                .await
                .assert_status(StatusCode::NOT_FOUND);
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_image_a_client_kept_is_not_sent_again() {
        let (server, guard, _auth, _dir) = image_server().await;
        let db = &guard
            .0
            .db;
        let poster = png(20, 30);
        let (base, _hits) =
            upstream(vec![("/poster.png", "image/png", poster.clone())]).await;
        let movie = movie(db).await;
        db::MediaImage::save(
            db,
            movie.id,
            db::ImageKind::Primary,
            &format!("{base}/poster.png"),
            None,
            None,
        )
        .await
        .unwrap();
        let url = format!("/items/{}/images/primary", movie.id);

        let first = server
            .get(&url)
            .await;
        assert_eq!(
            first
                .as_bytes()
                .as_ref(),
            poster
        );
        let ask = |etag: HeaderValue| {
            server
                .get(&url)
                .add_header(axum::http::header::IF_NONE_MATCH, etag)
        };
        let same = ask(first.header("etag"))
            .expect_failure()
            .await;
        assert_eq!(same.status_code(), StatusCode::NOT_MODIFIED);
        assert!(
            same.as_bytes()
                .is_empty()
        );
        assert_eq!(same.header("etag"), first.header("etag"));
        let other = ask(HeaderValue::from_static("\"other\"")).await;
        assert_eq!(other.as_bytes(), first.as_bytes());
    }

    /// A stored remote image is served only when the upstream sends an image:
    /// an unlabelled one gets the type its bytes show, anything else is a 404.
    #[tokio::test]
    async fn a_remote_image_must_be_an_image() {
        let (server, guard, _auth, _dir) = image_server().await;
        let db = &guard
            .0
            .db;
        let poster = png(20, 30);
        let (base, _hits) = upstream(vec![
            (
                "/page.html",
                "text/html",
                PAGE.as_bytes()
                    .to_vec(),
            ),
            ("/poster", "application/octet-stream", poster.clone()),
            (
                "/logo.svg",
                "image/svg+xml",
                b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec(),
            ),
        ])
        .await;
        let movie = movie(db).await;
        let serve = async |kind: db::ImageKind, path: &str| {
            db::MediaImage::save(
                db,
                movie.id,
                kind,
                &format!("{base}{path}"),
                None,
                None,
            )
            .await
            .unwrap();
            server.get(&format!("/items/{}/images/{kind}", movie.id))
        };

        serve(db::ImageKind::Primary, "/page.html")
            .await
            .expect_failure()
            .await
            .assert_status(StatusCode::NOT_FOUND);

        let poster_res = serve(db::ImageKind::Primary, "/poster")
            .await
            .await;
        poster_res.assert_status_ok();
        assert_eq!(poster_res.header("content-type"), "image/png");
        assert_eq!(
            poster_res
                .as_bytes()
                .to_vec(),
            poster
        );

        let logo = serve(db::ImageKind::Logo, "/logo.svg")
            .await
            .await;
        logo.assert_status_ok();
        assert_eq!(logo.header("content-type"), "image/svg+xml");
        assert_eq!(logo.header("x-content-type-options"), "nosniff");
        assert!(
            logo.header("content-security-policy")
                .to_str()
                .unwrap()
                .contains("sandbox")
        );
    }

    #[test]
    fn content_type_of_a_fetched_image() {
        use super::image_content_type;
        let png = png(1, 1);
        assert_eq!(
            image_content_type(Some("image/webp"), b"").as_deref(),
            Some("image/webp")
        );
        assert_eq!(
            image_content_type(Some("Image/JPEG; charset=binary"), b"").as_deref(),
            Some("Image/JPEG; charset=binary")
        );
        for declared in [None, Some("application/octet-stream"), Some("text/html")] {
            assert_eq!(
                image_content_type(declared, &png).as_deref(),
                Some("image/png"),
                "{declared:?}"
            );
            assert_eq!(image_content_type(declared, PAGE.as_bytes()), None);
        }
    }

    /// `?RemuxMetadataLanguage=` uploads and deletes a Primary image for that
    /// language's readers, without touching the one everyone else sees.
    #[tokio::test]
    async fn admin_sets_a_poster_per_language() {
        let (server, guard, admin_token) = authenticated_server().await;
        let ctx = &guard.0;
        let admin = auth_header_with_token(&admin_token);
        let mut movie = db::Media {
            title: "Movie".into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: Some(
                    db::NonEmptyString::try_new("tt0000002".to_string()).unwrap(),
                ),
                ..Default::default()
            },
            ..Default::default()
        };
        movie
            .save(&ctx.db)
            .await
            .unwrap();
        db::MediaImage::save(
            &ctx.db,
            movie.id,
            db::ImageKind::Primary,
            "/poster.png",
            None,
            None,
        )
        .await
        .unwrap();
        let es = "es"
            .parse()
            .unwrap();
        let spanish = || async {
            db::MediaImage::get_translated(
                &ctx.db,
                &[movie.id],
                &es,
                db::ImageKind::Primary,
            )
            .await
            .unwrap()
            .remove(&movie.id)
        };
        let auth = HeaderValue::from_str(&admin).unwrap();

        server
            .post(&format!(
                "/items/{}/images/primary?RemuxMetadataLanguage=es",
                movie.id
            ))
            .add_header(AUTHORIZATION, auth.clone())
            .text("aGVsbG8=")
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let uploaded = spanish()
            .await
            .expect("the Spanish poster is stored");
        assert!(
            std::path::Path::new(&uploaded.path).exists(),
            "{}",
            uploaded.path
        );
        let default = || async {
            db::MediaImage::get_for_media(&ctx.db, &movie.id)
                .await
                .unwrap()
                .get(db::ImageKind::Primary)
                .map(|i| {
                    i.path
                        .clone()
                })
        };
        assert_eq!(
            default()
                .await
                .as_deref(),
            Some("/poster.png")
        );

        server
            .post(&format!(
                "/items/{}/images/backdrop?RemuxMetadataLanguage=es",
                movie.id
            ))
            .add_header(AUTHORIZATION, auth.clone())
            .text("aGVsbG8=")
            .expect_failure()
            .await
            .assert_status(StatusCode::BAD_REQUEST);

        server
            .delete(&format!(
                "/items/{}/images/primary?RemuxMetadataLanguage=es",
                movie.id
            ))
            .add_header(AUTHORIZATION, auth.clone())
            .await
            .assert_status(StatusCode::NO_CONTENT);
        assert!(
            spanish()
                .await
                .is_none()
        );
        assert!(!std::path::Path::new(&uploaded.path).exists());
        assert_eq!(
            default()
                .await
                .as_deref(),
            Some("/poster.png")
        );
    }

    /// A request served from an existing generated cover file draws
    /// nothing: not for an overlay that doesn't show the name, and not again
    /// for a language cover that is missing.
    #[tokio::test]
    async fn cached_collection_cover_is_not_drawn_again() {
        use remux_sdks::remux::{
            CollectionImageConfig, CollectionOverlay, CollectionPosterLayout,
        };
        let (server, guard, _) = authenticated_server().await;
        let ctx = &guard.0;
        let upstream = httpmock::MockServer::start();
        let mut png = Vec::new();
        image::RgbaImage::new(2, 2)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let es = "es"
            .parse()
            .unwrap();
        for (path, text) in [("/fixed.png", Some("Movies")), ("/named.png", None)] {
            let backdrop = upstream.mock(|when, then| {
                when.path(path);
                then.status(200)
                    .body(&png);
            });
            let mut collection = db::Media {
                title: "Comedy".into(),
                kind: db::MediaKind::Collection,
                collection_image_config: Some(CollectionImageConfig {
                    overlay: CollectionOverlay::Text {
                        text: text.map(Into::into),
                        font_size: None,
                        font_family: None,
                        font_weight: None,
                    },
                    layout: CollectionPosterLayout::None,
                    background_color: None,
                }),
                ..Default::default()
            };
            collection
                .save(&ctx.db)
                .await
                .unwrap();
            db::MediaImage::save(
                &ctx.db,
                collection.id,
                db::ImageKind::Backdrop,
                &upstream.url(path),
                None,
                None,
            )
            .await
            .unwrap();
            db::MediaTranslation::set_manual(
                &ctx.db,
                collection.id,
                &es,
                Some("Comedia"),
                None,
            )
            .await
            .unwrap();
            server
                .get(&format!("/items/{}/images/primary", collection.id))
                .await
                .assert_status_ok();
            backdrop.assert_hits(1);
            // With no Primary rows left, Primary and Thumb requests fall
            // back to the cover file on disk.
            sqlx::query(
                "DELETE FROM media_images WHERE media_id = ? AND image_type = 'primary'",
            )
            .bind(collection.id)
            .execute(&ctx.db)
            .await
            .unwrap();
            for kind in ["primary", "thumb", "primary"] {
                server
                    .get(&format!("/items/{}/images/{kind}", collection.id))
                    .await
                    .assert_status_ok();
            }
            backdrop.assert_hits(1);
            assert!(
                db::MediaImage::get_translated(
                    &ctx.db,
                    &[collection.id],
                    &es,
                    db::ImageKind::Primary,
                )
                .await
                .unwrap()
                .is_empty()
            );
            let _ = std::fs::remove_dir_all(
                crate::services::image::ImageService::image_dir(
                    &ctx.config
                        .data_dir,
                    collection.id,
                ),
            );
        }
    }

    /// A generated collection cover that shows the collection's name is also
    /// drawn with each translated title, for that language's readers. A
    /// changed title redraws it; an admin's upload for a language is kept.
    #[tokio::test]
    async fn generated_collection_cover_shows_translated_titles() {
        use remux_sdks::remux::{
            CollectionImageConfig, CollectionOverlay, CollectionPosterLayout,
        };
        let (server, guard, admin_token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth =
            HeaderValue::from_str(&auth_header_with_token(&admin_token)).unwrap();
        let mut collection = db::Media {
            title: "Comedy".into(),
            kind: db::MediaKind::Collection,
            collection_image_config: Some(CollectionImageConfig {
                overlay: CollectionOverlay::Text {
                    text: None,
                    font_size: None,
                    font_family: None,
                    font_weight: None,
                },
                layout: CollectionPosterLayout::None,
                background_color: None,
            }),
            ..Default::default()
        };
        collection
            .save(&ctx.db)
            .await
            .unwrap();
        let es = "es"
            .parse()
            .unwrap();
        db::MediaTranslation::set_manual(
            &ctx.db,
            collection.id,
            &es,
            Some("Comedia"),
            None,
        )
        .await
        .unwrap();
        let spanish = || async {
            db::MediaImage::get_translated(
                &ctx.db,
                &[collection.id],
                &es,
                db::ImageKind::Primary,
            )
            .await
            .unwrap()
            .remove(&collection.id)
        };
        let cover = || async {
            server
                .get(&format!("/items/{}/images/primary", collection.id))
                .await
                .assert_status_ok();
        };

        cover().await;
        let generated = spanish()
            .await
            .expect("a Spanish cover is generated");
        assert!(
            generated
                .path
                .contains(".generated."),
            "{}",
            generated.path
        );
        let default = db::MediaImage::get_for_media(&ctx.db, &collection.id)
            .await
            .unwrap()
            .get(db::ImageKind::Primary)
            .cloned()
            .unwrap();
        let first = std::fs::read(&generated.path).unwrap();
        assert_ne!(first, std::fs::read(&default.path).unwrap());

        // Editing the Spanish title redraws only the Spanish cover.
        server
            .post(&format!(
                "/items/{}?RemuxMetadataLanguage=es",
                collection.id
            ))
            .add_header(AUTHORIZATION, auth.clone())
            .json(&json!({ "Name": "Comedias" }))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let redrawn = spanish()
            .await
            .expect("the Spanish cover is generated again");
        assert_ne!(redrawn.id, generated.id);
        assert_ne!(std::fs::read(&redrawn.path).unwrap(), first);
        assert_eq!(
            db::MediaImage::get_for_media(&ctx.db, &collection.id)
                .await
                .unwrap()
                .get(db::ImageKind::Primary)
                .map(|i| i.id),
            Some(default.id),
            "the default cover is kept"
        );

        // An admin's Spanish upload survives regenerating the cover.
        server
            .post(&format!(
                "/items/{}/images/primary?RemuxMetadataLanguage=es",
                collection.id
            ))
            .add_header(AUTHORIZATION, auth.clone())
            .text("aGVsbG8=")
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let uploaded = spanish()
            .await
            .unwrap();
        assert!(
            !uploaded
                .path
                .contains(".generated.")
        );
        server
            .post(&format!(
                "/remux/collections/{}/image/regenerate",
                collection.id
            ))
            .add_header(AUTHORIZATION, auth.clone())
            .await
            .assert_status_success();
        cover().await;
        assert_eq!(
            spanish()
                .await
                .map(|i| i.path),
            Some(uploaded.path)
        );
        let _ =
            std::fs::remove_dir_all(crate::services::image::ImageService::image_dir(
                &ctx.config
                    .data_dir,
                collection.id,
            ));
    }

    /// The plain fallback cover of a collection with no image config: a
    /// title added later gets its language's cover, a retitle redraws only
    /// that language's, and an admin's upload for a language is kept.
    #[tokio::test]
    async fn fallback_cover_follows_translated_titles_without_config() {
        let (server, guard, admin_token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth =
            HeaderValue::from_str(&auth_header_with_token(&admin_token)).unwrap();
        let mut collection = db::Media {
            title: "Comedy".into(),
            kind: db::MediaKind::Collection,
            ..Default::default()
        };
        collection
            .save(&ctx.db)
            .await
            .unwrap();
        let cover = |language: &'static str| async move {
            db::MediaImage::get_translated(
                &ctx.db,
                &[collection.id],
                &language
                    .parse()
                    .unwrap(),
                db::ImageKind::Primary,
            )
            .await
            .unwrap()
            .remove(&collection.id)
        };
        let retitle = |language: &'static str, name: &'static str| {
            let auth = auth.clone();
            let server = &server;
            async move {
                server
                    .post(&format!(
                        "/items/{}?RemuxMetadataLanguage={language}",
                        collection.id
                    ))
                    .add_header(AUTHORIZATION, auth)
                    .json(&json!({ "Name": name }))
                    .await
                    .assert_status(StatusCode::NO_CONTENT);
            }
        };
        retitle("es", "Comedia").await;
        server
            .get(&format!("/items/{}/images/primary", collection.id))
            .await
            .assert_status_ok();
        let spanish = cover("es")
            .await
            .expect("a Spanish cover is generated");
        assert!(
            cover("fr")
                .await
                .is_none()
        );

        // A title added after the default cover exists gets its own cover.
        retitle("fr", "Comédie").await;
        let french = cover("fr")
            .await
            .expect("a French cover is generated");
        assert!(
            french
                .path
                .contains(".generated.")
        );
        assert_eq!(
            cover("es")
                .await
                .map(|i| i.id),
            Some(spanish.id),
            "the Spanish cover is untouched"
        );

        // A Spanish retitle redraws only the Spanish cover.
        let first = std::fs::read(&spanish.path).unwrap();
        retitle("es", "Comedias").await;
        let redrawn = cover("es")
            .await
            .unwrap();
        assert_ne!(redrawn.id, spanish.id);
        assert_ne!(std::fs::read(&redrawn.path).unwrap(), first);
        assert_eq!(
            cover("fr")
                .await
                .map(|i| i.id),
            Some(french.id)
        );

        // An admin's Spanish upload survives a Spanish retitle.
        server
            .post(&format!(
                "/items/{}/images/primary?RemuxMetadataLanguage=es",
                collection.id
            ))
            .add_header(AUTHORIZATION, auth.clone())
            .text("aGVsbG8=")
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let uploaded = cover("es")
            .await
            .unwrap();
        retitle("es", "Comedia").await;
        assert_eq!(
            cover("es")
                .await
                .map(|i| i.path),
            Some(uploaded.path)
        );
        let _ =
            std::fs::remove_dir_all(crate::services::image::ImageService::image_dir(
                &ctx.config
                    .data_dir,
                collection.id,
            ));
    }

    /// A movie the provider has no poster for gets a title card rather than
    /// a 404, or clients that draw a frame from the video show the "No
    /// streams available" clip as its poster. Nothing is stored for it, so a
    /// poster found by a later refresh takes over.
    #[tokio::test]
    async fn a_movie_without_a_poster_gets_a_title_card() {
        let (server, guard, auth, _dir) = image_server().await;
        let ctx = &guard.0;
        let movie = movie(&ctx.db).await;

        let card = server
            .get(&format!("/items/{}/images/primary", movie.id))
            .await;
        card.assert_status_ok();
        assert_eq!(card.header("content-type"), "image/jpeg");
        let image = image::load_from_memory(card.as_bytes()).unwrap();
        assert_eq!((image.width(), image.height()), (600, 900));

        let item: serde_json::Value = server
            .get(&format!("/items/{}", movie.id))
            .add_header(AUTHORIZATION, HeaderValue::from_str(&auth).unwrap())
            .await
            .json();
        let tag = item["ImageTags"]["Primary"]
            .as_str()
            .expect("the item has a Primary tag");
        server
            .get(&format!("/items/{}/images/primary?tag={tag}", movie.id))
            .await
            .assert_status_ok();
        assert!(
            db::MediaImage::get_for_media(&ctx.db, &movie.id)
                .await
                .unwrap()
                .primary
                .is_empty(),
            "the card is not stored as an image"
        );
    }

    /// A reader's translated title gets its own tag, and that tag its own card.
    #[tokio::test]
    async fn a_translated_title_gets_its_own_title_card() {
        let (server, guard, _auth, _dir) = image_server().await;
        let ctx = &guard.0;
        let movie = movie(&ctx.db).await;
        let es: remux_sdks::remux::MetadataLanguage = "es"
            .parse()
            .unwrap();
        db::MediaTranslation::set_manual(
            &ctx.db,
            movie.id,
            &es,
            Some("Noche de atraco"),
            None,
        )
        .await
        .unwrap();
        let mut tags = Vec::new();
        for language in [None, Some(&es)] {
            let translations =
                db::Translations::load(&ctx.db, language, [&movie]).await;
            tags.push(
                crate::api::db_media_to_item(movie.clone(), false, &translations)
                    .image_tags
                    .and_then(|tags| tags.primary)
                    .expect("the item has a Primary tag"),
            );
        }
        let card = |tag: String| {
            let server = &server;
            async move {
                let res = server
                    .get(&format!("/items/{}/images/primary?tag={tag}", movie.id))
                    .await;
                res.assert_status_ok();
                res.as_bytes()
                    .to_vec()
            }
        };
        let (default_tag, spanish_tag) = (tags[0].clone(), tags[1].clone());
        assert_ne!(default_tag, spanish_tag);
        let default_card = card(default_tag).await;
        assert_ne!(default_card, card(spanish_tag).await);
        assert_eq!(
            card("unknown".into()).await,
            default_card,
            "an unknown tag gets the stored title's card"
        );
    }

    /// A movie with a poster keeps its poster's tag.
    #[tokio::test]
    async fn a_movie_with_a_poster_keeps_its_tag() {
        let (server, guard, auth, _dir) = image_server().await;
        let ctx = &guard.0;
        let movie = movie(&ctx.db).await;
        db::MediaImage::save(
            &ctx.db,
            movie.id,
            db::ImageKind::Primary,
            "/poster.png",
            None,
            None,
        )
        .await
        .unwrap();
        let poster = db::MediaImage::get_for_media(&ctx.db, &movie.id)
            .await
            .unwrap()
            .primary
            .remove(0);
        let item: serde_json::Value = server
            .get(&format!("/items/{}", movie.id))
            .add_header(AUTHORIZATION, HeaderValue::from_str(&auth).unwrap())
            .await
            .json();
        assert_eq!(
            item["ImageTags"]["Primary"],
            json!(
                poster
                    .id
                    .to_string()
            )
        );
    }
}
