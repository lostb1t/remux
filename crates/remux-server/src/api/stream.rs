use axum::{
    extract::{Path, State},
    response::IntoResponse,
};
use axum_extra::extract::Query;
use remux_macros::{get, query};
use uuid::Uuid;

use crate::{OptionExt, ResultExt};
use axum_anyhow::ApiResult as Result;

use crate::{AppState, db, stream::StreamDescriptor};

#[query]
pub struct StreamLinkQuery {
    pub token: Option<String>,
    /// Serve a torrent's Matroska file as its lean view
    /// ([`crate::mkv_lean`]); set by the transcoder on its own input.
    pub lean: Option<bool>,
}

/// Proxy any stream stored in `db::Media.stream_info` to the caller.
///
/// Handles all URL schemes transparently via [`crate::stream::StreamSource`].
/// Addon-owned streams (`Opendal`) are dispatched to the addon's `serve_stream`.
///
/// Only for this server's own ffmpeg and ffprobe, which send no credentials:
/// the link must carry the token [`StreamDescriptor::server_input`] puts on it.
/// Stream ids are derived from public data (the title's id and the torrent
/// hash), so without the token anyone could stream through this server, past
/// every user policy.
#[get("/stream/{id}")]
pub async fn stream_proxy(
    headers: axum::http::HeaderMap,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Query(q): Query<StreamLinkQuery>,
) -> Result<impl IntoResponse> {
    if !q
        .token
        .as_deref()
        .is_some_and(|token| crate::stream::is_stream_link_token(id, token))
    {
        return Err(anyhow::anyhow!("missing or invalid stream link token"))
            .context_not_found("not found");
    }
    let media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await?
    .context_not_found("not found")?;

    let descriptor = media
        .stream_info
        .map(|si| si.descriptor)
        .context_not_found("media has no URL")?;

    if let Some(addon_id) = descriptor.addon_id() {
        let addon = state
            .ctx
            .addons
            .get(addon_id)
            .context_not_found("addon not found")?;
        let stream = addon
            .stream
            .as_ref()
            .context_not_found("addon does not support streams")?;
        return stream
            .serve_stream(&descriptor, &headers)
            .await;
    }

    // Live streams go through the transcoder, never this proxy.
    if matches!(descriptor, StreamDescriptor::Rtsp { .. }) {
        return Err(anyhow::anyhow!("rtsp streams are not proxied"))
            .context_bad_request("RTSP streams play through the transcoder");
    }

    if matches!(descriptor, StreamDescriptor::Torrent { .. }) {
        let cfg = db::Settings::get_config_or_default(
            &state
                .ctx
                .db,
        )
        .await;
        if !cfg
            .p2p_enabled
            .unwrap_or(true)
        {
            return Err(anyhow::anyhow!("P2P disabled")).context_bad_request(
                "P2P streams are disabled by the server administrator",
            );
        }
    }

    if q.lean == Some(true) && matches!(descriptor, StreamDescriptor::Torrent { .. }) {
        return serve_lean(&state, id, descriptor, &headers).await;
    }

    descriptor
        .into_source()
        .serve(&state, &headers)
        .await
}

/// How much of the head [`crate::mkv_lean::patches`] reads: the SeekHead and
/// the headers in front of the first cluster sit well inside it.
const LEAN_HEAD: usize = 64 * 1024;
/// The patches are a fact of the file, so they keep as long as its streams.
const LEAN_PATCHES_TTL: std::time::Duration =
    std::time::Duration::from_secs(6 * 60 * 60);

/// The lean view's patches for stream `id`, worked out from its head on
/// first use. A failed head read leaves the file as it is, uncached.
async fn lean_patches(
    state: &AppState,
    id: Uuid,
    descriptor: &StreamDescriptor,
) -> std::sync::Arc<Vec<crate::mkv_lean::Patch>> {
    use futures::StreamExt;
    let key = format!("mkv_lean:{id}");
    if let Some(patches) = state
        .ctx
        .store
        .get::<Vec<crate::mkv_lean::Patch>>(key.as_str())
    {
        return patches;
    }
    let head = async {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::RANGE,
            axum::http::HeaderValue::from_static("bytes=0-"),
        );
        let response = descriptor
            .clone()
            .into_source()
            .serve(state, &headers)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(
            response
                .status()
                .is_success(),
            "head read answered {}",
            response.status()
        );
        let mut body = response
            .into_body()
            .into_data_stream();
        let mut head = Vec::with_capacity(LEAN_HEAD);
        while head.len() < LEAN_HEAD {
            match body
                .next()
                .await
            {
                Some(chunk) => head.extend_from_slice(&chunk?),
                None => break,
            }
        }
        anyhow::Ok(head)
    };
    match head.await {
        Ok(head) => {
            let patches = crate::mkv_lean::patches(&head);
            if !patches.is_empty() {
                tracing::debug!(%id, patches = patches.len(), "matroska lean view");
            }
            let shared = std::sync::Arc::new(patches.clone());
            state
                .ctx
                .store
                .save(key, patches, LEAN_PATCHES_TTL);
            shared
        }
        Err(error) => {
            tracing::debug!(%id, "no matroska lean view: {error:#}");
            Default::default()
        }
    }
}

/// Serves a torrent stream with the lean view's patches laid over the body.
async fn serve_lean(
    state: &AppState,
    id: Uuid,
    descriptor: StreamDescriptor,
    headers: &axum::http::HeaderMap,
) -> Result<axum::response::Response> {
    use futures::StreamExt;
    let patches = lean_patches(state, id, &descriptor).await;
    let response = descriptor
        .into_source()
        .serve(state, headers)
        .await?;
    if patches.is_empty() {
        return Ok(response);
    }
    // Where the body starts in the file: a 206 says, a 200 is the whole file.
    let start = if response.status() == axum::http::StatusCode::PARTIAL_CONTENT {
        response
            .headers()
            .get(axum::http::header::CONTENT_RANGE)
            .and_then(|v| {
                v.to_str()
                    .ok()
            })
            .and_then(|v| v.strip_prefix("bytes "))
            .and_then(|v| v.split_once('-'))
            .and_then(|(start, _)| {
                start
                    .parse::<u64>()
                    .ok()
            })
    } else if response.status() == axum::http::StatusCode::OK {
        Some(0)
    } else {
        None
    };
    let Some(start) = start else {
        return Ok(response);
    };
    let (parts, body) = response.into_parts();
    let stream = async_stream::stream! {
        let mut offset = start;
        let mut body = body.into_data_stream();
        while let Some(chunk) = body.next().await {
            let Ok(chunk) = chunk else {
                yield chunk;
                break;
            };
            let len = chunk.len() as u64;
            let chunk = if crate::mkv_lean::touches(&patches, offset, len) {
                let mut patched = chunk.to_vec();
                crate::mkv_lean::apply(&patches, offset, &mut patched);
                bytes::Bytes::from(patched)
            } else {
                chunk
            };
            offset += len;
            yield Ok(chunk);
        }
    };
    Ok(axum::response::Response::from_parts(
        parts,
        axum::body::Body::from_stream(stream),
    ))
}

#[cfg(test)]
mod tests {
    use crate::{
        integration_test::{authenticated_server, insert_test_source},
        stream::{StreamDescriptor, stream_link_token},
    };

    /// The proxy serves only links this server made for its own ffmpeg: a
    /// stream id alone, which anyone can derive, gets nothing.
    #[tokio::test]
    async fn stream_proxy_requires_the_servers_own_link_token() {
        let (server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let dir = tempfile::tempdir().unwrap();
        let file = dir
            .path()
            .join("movie.mkv");
        std::fs::write(&file, b"release").unwrap();
        let mut source = insert_test_source(ctx).await;
        source
            .stream_info
            .as_mut()
            .unwrap()
            .descriptor = StreamDescriptor::Local(file);
        source
            .save(&ctx.db)
            .await
            .unwrap();
        let id = source.id;

        server
            .get(&format!("/stream/{id}"))
            .expect_failure()
            .await
            .assert_status_not_found();
        server
            .get(&format!(
                "/stream/{id}?token={}",
                stream_link_token(uuid::Uuid::new_v4())
            ))
            .expect_failure()
            .await
            .assert_status_not_found();

        let served = server
            .get(&format!("/stream/{id}?token={}", stream_link_token(id)))
            .await;
        served.assert_status_ok();
        assert_eq!(
            served
                .as_bytes()
                .as_ref(),
            b"release"
        );
    }

    #[test]
    fn a_stream_link_token_only_fits_its_own_id() {
        let id = uuid::Uuid::new_v4();
        let token = stream_link_token(id);
        assert!(crate::stream::is_stream_link_token(id, &token));
        assert!(!crate::stream::is_stream_link_token(
            uuid::Uuid::new_v4(),
            &token
        ));
        assert!(!crate::stream::is_stream_link_token(id, ""));
        assert!(!crate::stream::is_stream_link_token(id, "zz"));
        assert!(!crate::stream::is_stream_link_token(
            id,
            &token[..token.len() - 1]
        ));
    }
}
