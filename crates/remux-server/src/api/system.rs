use axum::{
    Json,
    extract::{Query, State},
    http::header,
    response::{IntoResponse, Response},
};
use http::{HeaderMap, StatusCode};
use remux_macros::{get, post, query, route};
use serde_json::json;
use std::time::Duration;
use tracing::info;
use uuid::Uuid;

use crate::{
    AppState, OptionExt, ResultExt, api,
    common::{self, get_uuid, server_id},
    db::{self, auth},
    intro,
};
use anyhow;
use axum_anyhow::ApiResult as Result;
use remux_sdks::remux::IntroOptions;

fn request_local_address(headers: &HeaderMap, fallback_port: u16) -> String {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| {
            value
                .to_str()
                .ok()
        })
        .and_then(|value| {
            value
                .split(',')
                .next()
        })
        .map(str::trim)
        .filter(|value| matches!(*value, "http" | "https"))
        .unwrap_or("http");

    let authority = [headers.get("x-forwarded-host"), headers.get(header::HOST)]
        .into_iter()
        .flatten()
        .filter_map(|value| {
            value
                .to_str()
                .ok()
        })
        .filter_map(|value| {
            value
                .split(',')
                .next()
        })
        .map(str::trim)
        .find_map(|value| {
            value
                .parse::<http::uri::Authority>()
                .ok()
        });

    authority.map_or_else(
        || format!("http://127.0.0.1:{fallback_port}"),
        |authority| format!("{scheme}://{authority}"),
    )
}

#[get("/system/info/public", response = crate::api::PublicSystemInfo)]
pub async fn system_info_public(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<impl IntoResponse> {
    let config = crate::db::Settings::get_config(
        &state
            .ctx
            .db,
    )
    .await?;
    Ok(Json(api::PublicSystemInfo {
        // Jellyfin clients persist LocalAddress as part of the server identity.
        // Report the request authority so saved authentication state remains
        // associated with the endpoint the client actually reached.
        local_address: request_local_address(
            &headers,
            state
                .ctx
                .config
                .port,
        ),
        server_name: config
            .server_name
            .unwrap_or_default(),
        product_name: "Jellyfin Server".to_string(),
        startup_wizard_completed: config
            .is_startup_wizard_completed
            .unwrap_or(false),
        // some clients dont like adding a suffix like "-remux"
        version: state
            .ctx
            .config
            .jellyfin_version
            .clone(),
        remux_version: env!("CARGO_PKG_VERSION").to_string(),
        id: server_id(),
        remux_started_at: Some(
            state
                .ctx
                .started_at
                .to_rfc3339(),
        ),
        remux_force_default_view_order: config
            .force_default_view_order
            .unwrap_or(false),
        ..Default::default()
    }))
}

#[get("/system/ping")]
pub async fn system_ping(State(_state): State<AppState>) -> Result<impl IntoResponse> {
    Ok(Json(json!("Remux Server")))
}

/// Healthcheck endpoint for orchestrators (e.g. docker compose)
#[get("/health")]
pub async fn health() -> &'static str {
    "Healthy"
}

#[get("/web/manifest.json")]
pub async fn web_manifest() -> impl IntoResponse {
    Json(json!({
        "name": "Jellyfin",
        "description": "The Free Software Media System",
        "lang": "en-US",
        "short_name": "Jellyfin",
        "start_url": "index.html#/home",
        "theme_color": "#101010",
        "background_color": "#101010",
        "display": "standalone",
        "icons": [
            { "sizes": "72x72",   "src": "favicons/touchicon72.png",  "type": "image/png" },
            { "sizes": "114x114", "src": "favicons/touchicon114.png", "type": "image/png" },
            { "sizes": "144x144", "src": "favicons/touchicon144.png", "type": "image/png" },
            { "sizes": "512x512", "src": "favicons/touchicon512.png", "type": "image/png" }
        ]
    }))
}

/// Get storage information
#[get("/system/info/storage")]
pub async fn system_info_storage(
    State(_state): State<AppState>,
    _session: auth::AdminSession,
) -> Result<impl IntoResponse> {
    // Create storage information following the Jellyfin SystemStorageInfo structure
    let system_storage_info = api::SystemStorageInfo {
        program_data_folder: Some(api::FolderStorageInfo {
            path: Some("/data".to_string()),
            free_space: Some(500000000),
            used_space: Some(500000000),
            storage_type: Some("DefaultFileSystem".to_string()),
            device_id: Some("data-device".to_string()),
            ..Default::default()
        }),
        web_folder: Some(api::FolderStorageInfo {
            path: Some("/web".to_string()),
            free_space: Some(1000000000),
            used_space: Some(100000000),
            storage_type: Some("DefaultFileSystem".to_string()),
            device_id: Some("web-device".to_string()),
            ..Default::default()
        }),
        image_cache_folder: Some(api::FolderStorageInfo {
            path: Some("/cache/images".to_string()),
            free_space: Some(800000000),
            used_space: Some(200000000),
            storage_type: Some("DefaultFileSystem".to_string()),
            device_id: Some("cache-device".to_string()),
            ..Default::default()
        }),
        cache_folder: Some(api::FolderStorageInfo {
            path: Some("/tmp".to_string()),
            free_space: Some(900000000),
            used_space: Some(100000000),
            storage_type: Some("DefaultFileSystem".to_string()),
            device_id: Some("tmp-device".to_string()),
            ..Default::default()
        }),
        log_folder: Some(api::FolderStorageInfo {
            path: Some("/logs".to_string()),
            free_space: Some(700000000),
            used_space: Some(300000000),
            storage_type: Some("DefaultFileSystem".to_string()),
            device_id: Some("log-device".to_string()),
            ..Default::default()
        }),
        internal_metadata_folder: Some(api::FolderStorageInfo {
            path: Some("/metadata".to_string()),
            free_space: Some(600000000),
            used_space: Some(400000000),
            storage_type: Some("DefaultFileSystem".to_string()),
            device_id: Some("metadata-device".to_string()),
            ..Default::default()
        }),
        transcoding_temp_folder: Some(api::FolderStorageInfo {
            path: Some("/transcodes".to_string()),
            free_space: Some(1500000000),
            used_space: Some(500000000),
            storage_type: Some("DefaultFileSystem".to_string()),
            device_id: Some("transcode-device".to_string()),
            ..Default::default()
        }),
        libraries: Some(vec![
            api::LibraryStorageInfo {
                id: Some("movies-library-id".to_string()),
                name: Some("Movies".to_string()),
                folders: Some(vec![api::FolderStorageInfo {
                    path: Some("/media/movies".to_string()),
                    free_space: Some(2000000000),
                    used_space: Some(1000000000),
                    storage_type: Some("DefaultFileSystem".to_string()),
                    device_id: Some("media-device".to_string()),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            api::LibraryStorageInfo {
                id: Some("series-library-id".to_string()),
                name: Some("TV Shows".to_string()),
                folders: Some(vec![api::FolderStorageInfo {
                    path: Some("/media/tv".to_string()),
                    free_space: Some(2000000000),
                    used_space: Some(1500000000),
                    storage_type: Some("DefaultFileSystem".to_string()),
                    device_id: Some("media-device".to_string()),
                    ..Default::default()
                }]),
                ..Default::default()
            },
        ]),
        ..Default::default()
    };

    Ok(Json(system_storage_info))
}

/// Get server configuration
#[get("/system/configuration")]
pub async fn system_configuration(
    State(state): State<AppState>,
    _session: auth::AdminSession,
) -> Result<impl IntoResponse> {
    let mut config = crate::db::Settings::get_config(
        &state
            .ctx
            .db,
    )
    .await?;
    config.default_web_client = Some(crate::web_client::normalize_web_client(
        config.default_web_client,
    ));
    Ok(Json(config))
}

/// Update server configuration
#[post("/system/configuration")]
pub async fn update_system_configuration(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Json(mut config): Json<api::ServerConfiguration>,
) -> Result<impl IntoResponse> {
    config.default_web_client = Some(crate::web_client::normalize_web_client(
        config.default_web_client,
    ));
    let p2p_enabled = config
        .p2p_enabled
        .unwrap_or(true);
    state
        .ctx
        .set_p2p_enabled(p2p_enabled)
        .await?;
    if p2p_enabled {
        if let Some(mgr) = state
            .ctx
            .torrent
            .read()
            .await
            .clone()
        {
            mgr.update_limits(
                config
                    .p2p_upload_speed_kbps
                    .unwrap_or(0),
                config
                    .p2p_download_speed_kbps
                    .unwrap_or(0),
            );
        }
    }
    crate::db::Settings::set_config(
        &state
            .ctx
            .db,
        &config,
    )
    .await?;
    state
        .ctx
        .store
        .delete(crate::addons::tmdb::TRANSLATION_LANGUAGES_CACHE_KEY);

    Ok(StatusCode::NO_CONTENT)
}

/// Get encoding configuration
///
/// Readable by any signed-in user, like Jellyfin's `GET
/// /System/Configuration/{key}`: jellyfin-web reads it before rendering an
/// ASS/SSA subtitle (to check `EnableFallbackFont`) and gives up on the
/// subtitle if the request fails, so a non-admin would never see one.
/// Changing it stays admin-only.
#[get("/system/configuration/encoding")]
pub async fn get_encoding_configuration(
    State(state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    let opts = crate::db::Settings::get_encoding_config(
        &state
            .ctx
            .db,
    )
    .await?;
    Ok(Json(opts))
}

/// Update encoding configuration
#[post("/system/configuration/encoding")]
pub async fn update_encoding_configuration(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Json(opts): Json<api::EncodingOptions>,
) -> Result<impl IntoResponse> {
    crate::db::Settings::set_encoding_config(
        &state
            .ctx
            .db,
        &opts,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Get live TV configuration
#[get("/system/configuration/livetv")]
pub async fn get_live_tv_configuration(
    State(state): State<AppState>,
    _session: auth::AdminSession,
) -> Result<impl IntoResponse> {
    Ok(Json(
        db::Settings::get_live_tv_config(
            &state
                .ctx
                .db,
        )
        .await?,
    ))
}

/// Update live TV configuration
#[post("/system/configuration/livetv")]
pub async fn update_live_tv_configuration(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Json(opts): Json<api::LiveTvOptions>,
) -> Result<impl IntoResponse> {
    db::Settings::set_live_tv_config(
        &state
            .ctx
            .db,
        &opts,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Get intro configuration
#[get("/system/configuration/intro")]
pub async fn get_intro_configuration(
    State(state): State<AppState>,
    _session: auth::AdminSession,
) -> axum_anyhow::ApiResult<impl IntoResponse> {
    let opts = db::Settings::get_intro_config(
        &state
            .ctx
            .db,
    )
    .await?;
    Ok(Json(opts))
}

/// Update intro configuration
#[post("/system/configuration/intro")]
pub async fn update_intro_configuration(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Json(opts): Json<IntroOptions>,
) -> axum_anyhow::ApiResult<impl IntoResponse> {
    db::Settings::set_intro_config(
        &state
            .ctx
            .db,
        &opts,
    )
    .await?;
    let ctx = state
        .ctx
        .clone();
    tokio::spawn(async move {
        if let Err(e) = intro::sync_intros(&ctx).await {
            tracing::warn!(err = ?e, "intro sync failed after config update");
        }
    });
    Ok(StatusCode::NO_CONTENT)
}

#[get("/system/endpoint")]
pub async fn system_endpoint(
    State(_state): State<AppState>,
) -> Result<impl IntoResponse> {
    Ok(Json(json!({
        "IsLocal": false,
        "IsInNetwork": false,

    })))
}

#[get("/syncplay/list")]
pub async fn syncplay_list(
    State(_state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    Ok(Json(Vec::<serde_json::Value>::new()))
}

#[route("/quickconnect/enabled", method = "GET", method = "POST")]
pub async fn quickconnect_enabled(
    State(state): State<AppState>,
) -> Result<impl IntoResponse> {
    let cfg = db::Settings::get_config(
        &state
            .ctx
            .db,
    )
    .await?;
    let enabled = cfg
        .quick_connect_available
        .unwrap_or(true);
    Ok(Json(enabled))
}

#[derive(Clone)]
pub struct QuickConnectEntry {
    pub code: String,
    pub authenticated: bool,
    pub user_id: Option<Uuid>,
    pub device_id: String,
    pub device_name: String,
    pub app_name: String,
    pub app_version: String,
    pub date_added: chrono::DateTime<chrono::Utc>,
}

#[post("/quickconnect/initiate")]
pub async fn quickconnect_initiate(
    State(state): State<AppState>,
    auth_header: auth::JellyfinAuthHeader,
) -> Result<impl IntoResponse> {
    let cfg = db::Settings::get_config(
        &state
            .ctx
            .db,
    )
    .await?;
    if !cfg
        .quick_connect_available
        .unwrap_or(true)
    {
        return Err(anyhow::anyhow!("QuickConnect is disabled"))
            .context_forbidden("QuickConnect is disabled on this server");
    }

    let secret = get_uuid()
        .simple()
        .to_string();
    let code = format!("{:06}", get_uuid().as_u128() % 1_000_000);

    let device_id = auth_header
        .device_id
        .unwrap_or_default();
    let device_name = auth_header
        .device
        .unwrap_or_default();
    let app_name = auth_header
        .client
        .unwrap_or_default();
    let app_version = auth_header
        .version
        .unwrap_or_default();

    let date_added = chrono::Utc::now();
    let entry = QuickConnectEntry {
        code: code.clone(),
        authenticated: false,
        user_id: None,
        device_id: device_id.clone(),
        device_name: device_name.clone(),
        app_name: app_name.clone(),
        app_version: app_version.clone(),
        date_added,
    };
    state
        .ctx
        .store
        .save(
            crate::store_keys::quick_connect(&secret),
            entry,
            Duration::from_secs(600),
        );
    state
        .ctx
        .store
        .save(
            crate::store_keys::quick_connect_code(&code),
            secret.clone(),
            Duration::from_secs(600),
        );

    Ok(Json(api::QuickConnectResult {
        secret,
        code,
        authenticated: false,
        date_added,
        authentication_token: None,
        device_id: Some(device_id),
        device_name: Some(device_name),
        app_name: Some(app_name),
        app_version: Some(app_version),
    }))
}

#[query]
pub struct QuickConnectSecretQuery {
    pub secret: String,
}

#[query]
pub struct QuickConnectCodeQuery {
    pub code: String,
}

#[get("/quickconnect/connect")]
pub async fn quickconnect_connect(
    State(state): State<AppState>,
    Query(q): Query<QuickConnectSecretQuery>,
) -> Result<impl IntoResponse> {
    let entry = state
        .ctx
        .store
        .get::<QuickConnectEntry>(crate::store_keys::quick_connect(&q.secret))
        .context_not_found("QuickConnect request not found or expired")?;

    Ok(Json(api::QuickConnectResult {
        secret: q
            .secret
            .clone(),
        code: entry
            .code
            .clone(),
        authenticated: entry.authenticated,
        authentication_token: if entry.authenticated {
            Some(
                q.secret
                    .clone(),
            )
        } else {
            None
        },
        date_added: entry.date_added,
        device_id: Some(
            entry
                .device_id
                .clone(),
        ),
        device_name: Some(
            entry
                .device_name
                .clone(),
        ),
        app_name: Some(
            entry
                .app_name
                .clone(),
        ),
        app_version: Some(
            entry
                .app_version
                .clone(),
        ),
    }))
}

#[post("/quickconnect/authorize")]
pub async fn quickconnect_authorize(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(target): auth::TargetUser,
    Query(q): Query<QuickConnectCodeQuery>,
) -> Result<impl IntoResponse> {
    let approved_user_id = target.id;

    let secret = state
        .ctx
        .store
        .get::<String>(crate::store_keys::quick_connect_code(&q.code))
        .context_not_found("QuickConnect code not found or expired")?;

    let entry = state
        .ctx
        .store
        .get::<QuickConnectEntry>(crate::store_keys::quick_connect(&secret))
        .context_not_found("QuickConnect request not found or expired")?;

    state
        .ctx
        .store
        .save(
            crate::store_keys::quick_connect(&secret),
            QuickConnectEntry {
                authenticated: true,
                user_id: Some(approved_user_id),
                ..(*entry).clone()
            },
            Duration::from_secs(300),
        );

    Ok(Json(true))
}

const BRANDING_CONFIG_KEY: &str = "branding_configuration";

#[get("/branding/configuration")]
pub async fn get_branding_configuration(
    State(state): State<AppState>,
) -> Result<impl IntoResponse> {
    let config = match crate::db::Settings::get(
        &state
            .ctx
            .db,
        BRANDING_CONFIG_KEY,
    )
    .await?
    {
        Some(json) => serde_json::from_str(&json)
            .unwrap_or_else(|_| api::BrandingOptions::default()),
        None => api::BrandingOptions::default(),
    };
    Ok(Json(config))
}

#[post("/branding/configuration")]
pub async fn update_branding_configuration_legacy(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Json(config): Json<api::BrandingOptions>,
) -> Result<impl IntoResponse> {
    let json = serde_json::to_string(&config)?;
    crate::db::Settings::set(
        &state
            .ctx
            .db,
        BRANDING_CONFIG_KEY,
        &json,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

// Jellyfin web posts branding updates here (System/Configuration/Branding)
#[post("/system/configuration/branding")]
pub async fn update_branding_configuration(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Json(config): Json<api::BrandingOptions>,
) -> Result<impl IntoResponse> {
    let json = serde_json::to_string(&config)?;
    crate::db::Settings::set(
        &state
            .ctx
            .db,
        BRANDING_CONFIG_KEY,
        &json,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn branding_css_response(state: &AppState) -> Result<Response> {
    let config: api::BrandingOptions = match crate::db::Settings::get(
        &state
            .ctx
            .db,
        BRANDING_CONFIG_KEY,
    )
    .await?
    {
        Some(json) => serde_json::from_str(&json)
            .unwrap_or_else(|_| api::BrandingOptions::default()),
        None => api::BrandingOptions::default(),
    };
    match config
        .custom_css
        .filter(|s| !s.is_empty())
    {
        Some(css) => Ok(([(header::CONTENT_TYPE, "text/css")], css).into_response()),
        None => Ok(StatusCode::NO_CONTENT.into_response()),
    }
}

#[get("/branding/css")]
pub async fn get_branding_css(
    State(state): State<AppState>,
) -> Result<impl IntoResponse> {
    branding_css_response(&state).await
}

#[get("/branding/css.css")]
pub async fn get_branding_css_dotcss(
    State(state): State<AppState>,
) -> Result<impl IntoResponse> {
    branding_css_response(&state).await
}

#[query]
#[derive(Default)]
pub struct ActivityLogQuery {
    #[serde(rename = "startIndex", alias = "StartIndex")]
    start_index: Option<i64>,
    #[serde(alias = "Limit")]
    limit: Option<i64>,
    #[serde(rename = "searchTerm", alias = "SearchTerm")]
    search_term: Option<String>,
    #[serde(rename = "type", alias = "Type")]
    type_: Option<String>,
    /// Remux only: leaves out the entries `type` with this value would list.
    #[serde(rename = "excludeType", alias = "ExcludeType")]
    exclude_type: Option<String>,
}

fn action_display_name(action: &str) -> String {
    match action {
        "session_revoked" => "Session revoked",
        "all_sessions_revoked" => "All sessions revoked",
        "password_changed" => "Password changed",
        "user_created" => "User created",
        _ => action,
    }
    .to_string()
}

/// A stored user id in Jellyfin's form, without dashes, as `/Users` gives it:
/// jellyfin-web's Activity page finds an entry's user by that id. The log
/// stores user ids with dashes.
fn jellyfin_user_id(id: String) -> String {
    Uuid::parse_str(&id)
        .map(|u| {
            u.simple()
                .to_string()
        })
        .unwrap_or(id)
}

/// The label of an entry: Jellyfin's sentence for a playback start or stop,
/// built from the entry's raw parts, or the action's display name.
fn entry_display_name(entry: &db::ActivityLog) -> String {
    let verb = match entry
        .action
        .as_str()
    {
        "VideoPlayback" | "AudioPlayback" => "is playing",
        "VideoPlaybackStopped" | "AudioPlaybackStopped" => "has finished playing",
        action => return action_display_name(action),
    };
    let item = entry
        .item_name
        .as_deref()
        .unwrap_or_default();
    match entry
        .device_name
        .as_deref()
    {
        Some(device) => format!("{} {verb} {item} on {device}", entry.user_name),
        None => format!("{} {verb} {item}", entry.user_name),
    }
}

/// Get activity log entries
#[get("/system/activitylog/entries")]
pub async fn system_activity_log(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Query(q): Query<ActivityLogQuery>,
) -> Result<impl IntoResponse> {
    let start_index = q
        .start_index
        .unwrap_or(0)
        .max(0);
    let limit = q
        .limit
        .unwrap_or(50)
        .clamp(0, 200);
    use remux_sdks::remux::{
        ActivityLogEntry, ActivityLogEntryRemux, ActivityLogResult,
    };
    let (rows, total) = db::ActivityLog::list(
        &state
            .ctx
            .db,
        &db::ActivityLogFilter {
            search_term: q.search_term,
            type_: q.type_,
            exclude_type: q.exclude_type,
        },
        start_index,
        limit,
    )
    .await?;
    let items: Vec<ActivityLogEntry> = rows
        .into_iter()
        .map(|r| ActivityLogEntry {
            name: Some(entry_display_name(&r)),
            id: Some(r.id),
            overview: r.details,
            short_overview: None,
            type_: Some(r.action),
            item_id: r.item_id,
            date: Some(r.timestamp),
            user_id: Some(jellyfin_user_id(r.user_id)),
            severity: Some("Information".to_string()),
            remux: Some(ActivityLogEntryRemux {
                user_name: Some(r.user_name),
                target_user_id: r
                    .target_user_id
                    .map(jellyfin_user_id),
                target_user_name: r.target_user_name,
                device_id: r.device_id,
                device_name: r.device_name,
                item_name: r.item_name,
            }),
        })
        .collect();
    Ok(Json(ActivityLogResult {
        items,
        total_record_count: total,
    }))
}

/// Return the current UTC time (no auth required — Jellyfin calls this before login)
#[get("/getutctime")]
pub async fn get_utc_time() -> impl IntoResponse {
    use chrono::Utc;
    let now = Utc::now();
    Json(crate::api::UtcTimeResponse {
        request_reception_time: now,
        response_transmission_time: Utc::now(),
    })
}

/// Restart the server (Admin only)
#[post("/system/restart")]
pub async fn system_restart(
    State(state): State<AppState>,
    session: auth::AdminSession,
) -> Result<impl IntoResponse> {
    info!(
        "Server restart requested by user: {}",
        session
            .user
            .username
    );

    // Exit runs no destructors, so stop ffmpeg first. Not after the spawn:
    // the successor binds the port once this process exits. Not the full
    // `AppContext::shutdown`: its torrent HTTP listener stays bound, so a
    // failed restart could not bring P2P back.
    state
        .ctx
        .sessions
        .stop_all()
        .await;

    // Returns only if the new process could not be spawned: this one keeps
    // serving, so it must transcode again.
    if let Err(e) = restart_server().await {
        state
            .ctx
            .sessions
            .reopen();
        return Err(e);
    }

    Ok(Json(json!({
        "Message": "Server restart initiated",
        "RestartPending": true
    })))
}

/// Actually restart the server process
async fn restart_server() -> Result<()> {
    info!("Initiating server restart...");

    // Get the current executable path and arguments
    let current_exe = std::env::current_exe()?;
    let args: Vec<String> = std::env::args().collect();

    info!("Restarting with: {:?} {:?}", current_exe, args);

    // Spawn the new process
    let mut command = std::process::Command::new(current_exe);
    common::HideConsole::hide_console(&mut command);
    command.args(&args[1..]); // Skip the first argument (program name)

    // Set environment variables from current process
    for (key, value) in std::env::vars() {
        command.env(key, value);
    }

    // Start the new process
    let child = command.spawn()?;

    info!("New server process started with PID: {}", child.id());

    // Give the new process a moment to start
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    // Exit the current process
    std::process::exit(0);
}

/// Shutdown the server (Admin only)
#[post("/system/shutdown")]
pub async fn system_shutdown(
    State(state): State<AppState>,
    session: auth::AdminSession,
) -> Result<impl IntoResponse> {
    info!(
        "Server shutdown requested by user: {}",
        session
            .user
            .username
    );

    // Exit runs no destructors, so stop ffmpeg first.
    state
        .ctx
        .shutdown()
        .await;

    shutdown_server().await?;

    Ok(Json(json!({
        "Message": "Server shutdown initiated",
        "IsShuttingDown": true
    })))
}

/// Actually shutdown the server process
async fn shutdown_server() -> Result<()> {
    info!("Initiating server shutdown...");

    // Perform graceful shutdown
    info!("Server is shutting down gracefully");

    // Give a moment for cleanup
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    // Exit the process
    std::process::exit(0);
}

#[get("/system/info", response = crate::api::SystemInfo)]
pub async fn system_info(
    State(state): State<AppState>,
    session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    let config = crate::db::Settings::get_config(
        &state
            .ctx
            .db,
    )
    .await?;
    Ok(Json(api::SystemInfo {
        id: Some(server_id()),
        server_name: config.server_name,
        product_name: "Jellyfin Server".to_string(),
        version: state
            .ctx
            .config
            .jellyfin_version
            .clone(),
        remux_version: env!("CARGO_PKG_VERSION").to_string(),
        remux_force_default_view_order: config
            .force_default_view_order
            .unwrap_or(false),
        can_self_restart: Some(true),
        has_pending_restart: false,
        is_shutting_down: false,
        supports_library_monitor: true,
        web_socket_port_number: 3000,
        // A server path, so only admins see it (the dashboard shows the
        // default backup directory under it).
        program_data_path: session
            .user
            .is_admin
            .then(|| {
                state
                    .ctx
                    .config
                    .data_dir
                    .display()
                    .to_string()
            }),
        ..Default::default()
    }))
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::integration_test::{
        auth_header_with_token, authenticated_server, new_test_server,
    };
    use axum_test::expect_json;
    use http::header::HeaderValue;
    use serde_json::json;

    #[tokio::test]
    async fn web_manifest_test() {
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();

        let resp = server
            .get("/web/manifest.json")
            .await;

        resp.assert_status_ok();
        resp.assert_json_contains(&json!({
            "name": "Jellyfin",
            "short_name": "Jellyfin",
            "display": "standalone",
        }));
    }

    #[tokio::test]
    async fn test_system_info_public() {
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();

        let resp = server
            .get("/system/info/public")
            .add_header(header::HOST, HeaderValue::from_static("192.168.1.2:3000"))
            .await;

        resp.assert_status_ok();
        resp.assert_json_contains(&json!({
            "Id": expect_json::uuid(),
            "LocalAddress": "http://192.168.1.2:3000",
            "ServerName": "Remux",
            "ProductName": "Jellyfin Server",
            "Version": crate::default_jellyfin_version(),
            "RemuxVersion": env!("CARGO_PKG_VERSION"),
            "StartupWizardCompleted": true,
            "RemuxForceDefaultViewOrder": false,
        }));

        let mut cfg = crate::db::Settings::get_config_or_default(
            &_ctx
                .0
                .db,
        )
        .await;
        cfg.force_default_view_order = Some(true);
        crate::db::Settings::set_config(
            &_ctx
                .0
                .db,
            &cfg,
        )
        .await
        .unwrap();
        server
            .get("/system/info/public")
            .await
            .assert_json_contains(&json!({ "RemuxForceDefaultViewOrder": true }));
    }

    #[tokio::test]
    async fn system_endpoints_exist_and_protected() {
        use crate::integration_test::new_test_server;
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();

        // Unauthenticated requests should return 401, not 404
        let response = server
            .post("/system/restart")
            .expect_failure()
            .await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);

        let response = server
            .post("/system/shutdown")
            .expect_failure()
            .await;
        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn system_restart_requires_auth() {
        use crate::integration_test::new_test_server;

        let (server, _ctx) = new_test_server()
            .await
            .unwrap();
        // Unauthenticated → 401
        let response = server
            .post("/system/restart")
            .expect_failure()
            .await;
        response.assert_status(StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn system_shutdown_requires_auth() {
        use crate::integration_test::new_test_server;

        let (server, _ctx) = new_test_server()
            .await
            .unwrap();
        // Unauthenticated → 401
        let response = server
            .post("/system/shutdown")
            .expect_failure()
            .await;
        response.assert_status(StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn system_info_shows_capabilities() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let response = server
            .get("/system/info")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        response.assert_status_ok();
        let system_info: crate::api::SystemInfo = response.json();

        // Check that restart capabilities are properly indicated
        assert_eq!(system_info.can_self_restart, Some(true));
        assert_eq!(system_info.has_pending_restart, false);
        assert_eq!(system_info.is_shutting_down, false);
    }

    #[tokio::test]
    async fn system_info_shows_the_data_path_to_admins_only() {
        let (server, ctx, admin_token) = authenticated_server().await;
        let admin_auth = auth_header_with_token(&admin_token);
        let get_info = |auth: String| {
            server
                .get("/system/info")
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
        };

        let admin: crate::api::SystemInfo = get_info(admin_auth.clone())
            .await
            .json();
        assert_eq!(
            admin.program_data_path,
            Some(
                ctx.0
                    .config
                    .data_dir
                    .display()
                    .to_string()
            )
        );

        server
            .post("/users/new")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&admin_auth).unwrap(),
            )
            .json(&json!({ "Name": "regularuser", "Password": "pass1234" }))
            .await
            .assert_status_ok();
        let resp = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(crate::integration_test::AUTH_HEADER),
            )
            .json(&json!({ "Username": "regularuser", "Pw": "pass1234" }))
            .await;
        resp.assert_status_ok();
        let regular_auth = auth_header_with_token(
            resp.json::<serde_json::Value>()["AccessToken"]
                .as_str()
                .unwrap(),
        );
        let regular: crate::api::SystemInfo = get_info(regular_auth)
            .await
            .json();
        assert_eq!(regular.program_data_path, None);
    }

    // --- GET /system/configuration ---

    #[tokio::test]
    async fn system_configuration_requires_auth() {
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();
        server
            .get("/system/configuration")
            .expect_failure()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn system_configuration_get_test() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let resp = server
            .get("/system/configuration")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        resp.assert_status_ok();
        resp.assert_json_contains(&json!({
            "ServerName": "Remux",
            "IsPortAuthorized": true,
        }));
    }

    #[tokio::test]
    async fn system_configuration_update_test() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        // Read current config
        let resp = server
            .get("/system/configuration")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let mut config: serde_json::Value = resp.json();

        // Modify ServerName
        config["ServerName"] = serde_json::Value::String("TestUpdated".to_string());

        // POST modified config → 204
        let post_resp = server
            .post("/system/configuration")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&config)
            .await;
        post_resp.assert_status(StatusCode::NO_CONTENT);

        // GET again and verify the change persisted
        let resp2 = server
            .get("/system/configuration")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp2.assert_status_ok();
        resp2.assert_json_contains(&json!({ "ServerName": "TestUpdated" }));
    }

    // --- GET /system/configuration/encoding ---

    #[tokio::test]
    async fn encoding_configuration_is_readable_but_not_writable_by_non_admins() {
        let (server, _ctx, admin_token) = authenticated_server().await;
        let admin_auth = auth_header_with_token(&admin_token);

        server
            .post("/users/new")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&admin_auth).unwrap(),
            )
            .json(&json!({ "Name": "regularuser", "Password": "pass1234" }))
            .await
            .assert_status_ok();
        let resp = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(crate::integration_test::AUTH_HEADER),
            )
            .json(&json!({ "Username": "regularuser", "Pw": "pass1234" }))
            .await;
        resp.assert_status_ok();
        let regular_auth = auth_header_with_token(
            resp.json::<serde_json::Value>()["AccessToken"]
                .as_str()
                .unwrap(),
        );

        let resp = server
            .get("/system/configuration/encoding")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&regular_auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let config: serde_json::Value = resp.json();

        server
            .post("/system/configuration/encoding")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&regular_auth).unwrap(),
            )
            .json(&config)
            .expect_failure()
            .await;

        server
            .get("/system/configuration/encoding")
            .expect_failure()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }

    // --- GET /system/endpoint ---

    #[tokio::test]
    async fn system_endpoint_test() {
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();

        let resp = server
            .get("/system/endpoint")
            .await;

        resp.assert_status_ok();
        resp.assert_json(&json!({
            "IsLocal": false,
            "IsInNetwork": false,
        }));
    }

    // --- GET /syncplay/list ---

    #[tokio::test]
    async fn syncplay_list_requires_auth() {
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();
        server
            .get("/syncplay/list")
            .expect_failure()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn syncplay_list_test() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let resp = server
            .get("/syncplay/list")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        resp.assert_status_ok();
        resp.assert_json(&json!([]));
    }

    // --- GET+POST /quickconnect/enabled ---

    #[tokio::test]
    async fn quickconnect_enabled_get_test() {
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();

        let resp = server
            .get("/quickconnect/enabled")
            .await;

        resp.assert_status_ok();
        assert!(
            resp.text()
                .contains("true")
        );
    }

    #[tokio::test]
    async fn quickconnect_enabled_post_test() {
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();

        let resp = server
            .post("/quickconnect/enabled")
            .await;

        resp.assert_status_ok();
        assert!(
            resp.text()
                .contains("true")
        );
    }

    // --- GET /branding/configuration ---

    #[tokio::test]
    async fn branding_configuration_default_test() {
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();

        let resp = server
            .get("/branding/configuration")
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let css = body["CustomCss"]
            .as_str()
            .expect("default branding should include CSS");
        assert!(css.contains("ElegantFin-jellyfin-theme-build-latest-minified.css"));
        assert!(css.contains("ElegantFin-jf12-modern-latest.css"));
    }

    // --- POST /branding/configuration ---

    #[tokio::test]
    async fn branding_configuration_requires_auth() {
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();
        server
            .post("/branding/configuration")
            .json(&json!({ "SplashscreenEnabled": false }))
            .expect_failure()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn branding_configuration_update_test() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        // POST new branding config → 204
        server
            .post("/branding/configuration")
            .add_header(http::header::AUTHORIZATION, HeaderValue::from_str(&auth).unwrap())
            .json(&json!({ "CustomCss": "body{color:red}", "SplashscreenEnabled": false }))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        // GET and verify the CSS persisted
        let resp = server
            .get("/branding/configuration")
            .await;
        resp.assert_status_ok();
        resp.assert_json_contains(&json!({ "CustomCss": "body{color:red}" }));
    }

    // --- POST /system/configuration/branding ---

    #[tokio::test]
    async fn system_configuration_branding_update_test() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        // POST to /system/configuration/branding → 204
        server
            .post("/system/configuration/branding")
            .add_header(http::header::AUTHORIZATION, HeaderValue::from_str(&auth).unwrap())
            .json(&json!({ "CustomCss": "h1{font-size:2em}", "SplashscreenEnabled": false }))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        // GET /branding/configuration verifies the same store was updated
        let resp = server
            .get("/branding/configuration")
            .await;
        resp.assert_status_ok();
        resp.assert_json_contains(&json!({ "CustomCss": "h1{font-size:2em}" }));
    }

    // --- GET /branding/css + GET /branding/css.css ---

    #[tokio::test]
    async fn branding_css_empty_test() {
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();

        server
            .get("/branding/css")
            .await
            .assert_status_ok();
    }

    #[tokio::test]
    async fn branding_css_dotcss_empty_test() {
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();

        server
            .get("/branding/css.css")
            .await
            .assert_status_ok();
    }

    #[tokio::test]
    async fn branding_css_with_css_test() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let css = "body{background:blue}";

        // POST CSS via /branding/configuration
        server
            .post("/branding/configuration")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "CustomCss": css, "SplashscreenEnabled": false }))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        // GET /branding/css → 200 + body equals CSS
        let css_resp = server
            .get("/branding/css")
            .await;
        css_resp.assert_status_ok();
        assert_eq!(css_resp.text(), css);

        // GET /branding/css.css → 200 + same body
        let dotcss_resp = server
            .get("/branding/css.css")
            .await;
        dotcss_resp.assert_status_ok();
        assert_eq!(dotcss_resp.text(), css);
    }

    #[tokio::test]
    async fn branding_custom_js_roundtrip_test() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let js = "console.log('hello')";

        server
            .post("/branding/configuration")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "remux": { "custom_js": js } }))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        let resp = server
            .get("/branding/configuration")
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["remux"]["custom_js"].as_str(),
            Some(js),
            "custom_js should round-trip through branding config"
        );
    }
}
