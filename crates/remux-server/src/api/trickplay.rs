//! Jellyfin's trickplay sheets, made by [`crate::services::seek_previews`].

use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response},
};
use axum_anyhow::ApiResult as Result;
use axum_extra::extract::Query;
use http::{StatusCode, header};
use remux_macros::{get, query};
use uuid::Uuid;

use crate::{
    AppContext, AppState, db,
    db::auth,
    ids::UserId,
    services::{
        StreamService,
        seek_previews::{self, Sheet},
    },
};

#[query]
pub struct TrickplaySheetQuery {
    pub media_source_id: Option<Uuid>,
}

/// One sheet of pictures. A sheet that isn't made yet answers 503 and not
/// Jellyfin's 404: Android clients remember a 404 and never ask again.
#[get("/videos/{id}/trickplay/{width}/{file}")]
pub async fn trickplay_sheet(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path((id, width, file)): Path<(Uuid, u32, String)>,
    Query(q): Query<TrickplaySheetQuery>,
) -> Result<Response> {
    let ctx = &state.ctx;
    let number = file
        .strip_suffix(".jpg")
        .and_then(|n| {
            n.parse::<u32>()
                .ok()
        });
    let Some(number) = number.filter(|_| width == seek_previews::WIDTH) else {
        return Ok(no_sheet(StatusCode::NOT_FOUND));
    };
    let (owner, source) = StreamService::version_target(
        ctx,
        Some(UserId(
            session
                .user
                .id,
        )),
        id,
        q.media_source_id,
    )
    .await;
    if let Some(item) = db::Media::get_by_id(&ctx.db, &owner).await?
        && item
            .is_hidden_by_policy(&ctx.db, &session.user)
            .await?
    {
        return Ok(no_sheet(StatusCode::NOT_FOUND));
    }
    let Some(stream) = played_stream(
        ctx,
        &session
            .device
            .id,
        owner,
        source,
    )
    .await?
    else {
        return Ok(no_sheet(StatusCode::SERVICE_UNAVAILABLE));
    };
    if stream
        .stream_info
        .as_ref()
        .is_none_or(|info| !seek_previews::supports(ctx, info))
    {
        return Ok(no_sheet(StatusCode::NOT_FOUND));
    }
    let root = seek_previews::root_dir(
        &ctx.config
            .data_dir,
    );
    Ok(match seek_previews::sheet(&root, stream.id, number).await {
        Sheet::Ready(bytes) => (
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "private, no-cache"),
            ],
            bytes,
        )
            .into_response(),
        Sheet::Pending => no_sheet(StatusCode::SERVICE_UNAVAILABLE),
        Sheet::Missing => no_sheet(StatusCode::NOT_FOUND),
    })
}

/// The stream `device_id` plays for `owner`: the one its PlaybackInfo picked,
/// else the version the request names.
async fn played_stream(
    ctx: &AppContext,
    device_id: &str,
    owner: Uuid,
    source: Option<Uuid>,
) -> anyhow::Result<Option<db::Media>> {
    let picked =
        StreamService::selected_stream_id(ctx, Some(device_id), owner, source, None);
    let Some(id) = picked.or(source) else {
        return Ok(None);
    };
    Ok(db::Media::get_by_id(&ctx.db, &id)
        .await?
        .filter(|m| m.kind == db::MediaKind::Stream))
}

fn no_sheet(status: StatusCode) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")]).into_response()
}
