pub mod codecs;

pub mod discover_catalog;
pub mod metadata_language;
pub mod provider_ids;
#[cfg(test)]
mod schema_tests;
pub mod tmdb_lookup;
pub use codecs::{
    AudioCodec, AudioContainer, CodecProfileType, DlnaProfileType, SubtitleCodec,
    TranscodingProtocol, VideoCodec, VideoContainer,
};
pub use discover_catalog::*;
pub use metadata_language::{InvalidMetadataLanguage, MetadataLanguage};
pub use provider_ids::{AnyProviderIds, ExternalIdProvider};
pub use tmdb_lookup::*;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use http::{HeaderValue, Method};
use nutype::nutype;
use remux_macros::{dto, query};
use serde::{Deserialize, Deserializer, Serialize};
use serde_aux::prelude::*;
use serde_with::{serde_as, skip_serializing_none};
use std::{collections::HashMap, str::FromStr};
use uuid::Uuid;

pub use crate::stremio::ResourceType;
use crate::{Auth, Body, Endpoint, RestClient, stremio};

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "PascalCase")]
#[strum(serialize_all = "PascalCase")]
pub enum WebhookEvent {
    #[serde(alias = "PlaybackStarted")]
    #[strum(to_string = "PlaybackStart", serialize = "PlaybackStarted")]
    PlaybackStart,
    PlaybackProgress,
    #[serde(alias = "PlaybackStopped")]
    #[strum(to_string = "PlaybackStop", serialize = "PlaybackStopped")]
    PlaybackStop,
    UserDataSaved,
    UserUpdated,
    UserDeleted,
    /// A task (scheduled, startup or run by hand) finished, with or without an error.
    TaskCompleted,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HttpWebhookConfig {
    pub url: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", content = "config", rename_all = "snake_case")]
pub enum WebhookDestination {
    Http(HttpWebhookConfig),
}

impl Default for WebhookDestination {
    fn default() -> Self {
        Self::Http(HttpWebhookConfig::default())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WebhookConfig {
    pub id: Uuid,
    pub name: String,
    pub enabled: bool,
    #[serde(default)]
    pub destination: WebhookDestination,
    #[serde(default)]
    pub events: Vec<WebhookEvent>,
    #[serde(default)]
    pub user_ids: Vec<Uuid>,
    #[serde(default)]
    pub media_types: Vec<String>,
    #[serde(default)]
    pub template: String,
    #[serde(default)]
    pub fields: HashMap<String, String>,
    #[serde(default)]
    pub send_all_properties: bool,
    #[serde(default)]
    pub trim_whitespace: bool,
    #[serde(default)]
    pub skip_empty_body: bool,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Default)]
pub struct GetWebhooks;
impl Endpoint for GetWebhooks {
    type Output = Vec<WebhookConfig>;
    fn path(&self) -> String {
        "/remux/webhooks".into()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CreateWebhook {
    pub config: WebhookConfig,
}
impl Endpoint for CreateWebhook {
    type Output = WebhookConfig;
    fn path(&self) -> String {
        "/remux/webhooks".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.config).unwrap_or_default())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateWebhook {
    pub config: WebhookConfig,
}
impl Endpoint for UpdateWebhook {
    type Output = WebhookConfig;
    fn path(&self) -> String {
        format!(
            "/remux/webhooks/{}",
            self.config
                .id
        )
    }
    fn method(&self) -> Method {
        Method::PUT
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.config).unwrap_or_default())
    }
}

#[derive(Debug, Clone)]
pub struct DeleteWebhook {
    pub id: Uuid,
}
impl Endpoint for DeleteWebhook {
    type Output = serde_json::Value;
    fn path(&self) -> String {
        format!("/remux/webhooks/{}", self.id)
    }
    fn method(&self) -> Method {
        Method::DELETE
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewWebhook {
    pub template: String,
    pub send_all_properties: bool,
    pub trim_whitespace: bool,
}
impl Endpoint for PreviewWebhook {
    type Output = WebhookTestResponse;
    fn path(&self) -> String {
        "/remux/webhooks/preview".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(self).unwrap_or_default())
    }
}

#[derive(Debug, Clone)]
pub struct TestWebhook {
    pub id: Uuid,
}
impl Endpoint for TestWebhook {
    type Output = WebhookTestResponse;
    fn path(&self) -> String {
        format!("/remux/webhooks/{}/test", self.id)
    }
    fn method(&self) -> Method {
        Method::POST
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WebhookTestResponse {
    pub body: String,
}

fn serialize_comma<S>(v: &[String], s: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    s.serialize_str(&v.join(","))
}

fn serialize_comma_opt<S, T>(v: &Option<Vec<T>>, s: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
    T: std::fmt::Display,
{
    match v {
        Some(list) => s.serialize_str(
            &list
                .iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join(","),
        ),
        None => s.serialize_none(),
    }
}

#[derive(Clone, Debug)]
pub struct JellyfinAuth {
    pub client: String,
    pub device: String,
    pub device_id: String,
    pub version: String,
    pub token: Option<String>,
}

impl JellyfinAuth {
    pub fn new(device_id: impl Into<String>) -> Self {
        Self {
            client: "Remux Dashboard".to_string(),
            device: "Browser".to_string(),
            device_id: device_id.into(),
            version: "1.0.0".to_string(),
            token: None,
        }
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }
}

impl Auth for JellyfinAuth {
    fn apply(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut val = format!(
            r#"MediaBrowser Client="{}", Device="{}", DeviceId="{}", Version="{}""#,
            self.client, self.device, self.device_id, self.version
        );
        if let Some(token) = &self.token {
            val.push_str(&format!(r#", Token="{}""#, token));
        }
        match HeaderValue::from_str(&val) {
            Ok(v) => req.header(http::header::AUTHORIZATION, v),
            Err(_) => req,
        }
    }
}

pub fn client(base: &str) -> Result<RestClient, url::ParseError> {
    Ok(RestClient::new(base)?)
}

pub fn authed_client(
    base: &str,
    device_id: impl Into<String>,
    token: impl Into<String>,
) -> Result<RestClient<JellyfinAuth>, url::ParseError> {
    Ok(
        RestClient::new(base)?
            .with_auth(JellyfinAuth::new(device_id).with_token(token)),
    )
}

/// Form schema for one configurable option on an addon kind. The dashboard
/// renders the create/edit form generically by reading `Vec<AddonOption>`.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddonOption {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    #[serde(default)]
    pub required: bool,
    pub default: Option<serde_json::Value>,
    #[serde(rename = "type")]
    pub kind: AddonOptionType,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum AddonOptionType {
    String,
    Url,
    Number {
        min: Option<i64>,
        max: Option<i64>,
    },
    Boolean,
    Password,
    Textarea,
    Select {
        options: Vec<AddonSelectOption>,
    },
    MultiSelect {
        options: Vec<AddonSelectOption>,
    },
    /// Repeatable input — e.g. multiple Deezer playlist IDs on one addon.
    StringList,
    /// TMDB discover catalog definitions, stored as JSON text like
    /// `Textarea` and edited with a form in the dashboard.
    DiscoverCatalogs,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddonSelectOption {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AddonPresetRef {
    pub kind: String,
    /// Holds every `Password`-kind option value.
    #[serde(default)]
    pub config: remux_utils::Secret<serde_json::Value>,
}

/// Static metadata describing one kind of addon. Returned by `GET /addon-kinds`
/// so the dashboard can populate the kind picker and config form.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddonMetadata {
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub icon: Option<String>,
    pub supported_resources: Vec<crate::stremio::ResourceRef>,
    pub supported_types: Vec<MediaKind>,
    /// Resources available when this addon is used in user (non-default) scope.
    /// Excludes Catalog and Meta; empty means the addon cannot be used in user scope.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_resources_user: Vec<ResourceType>,
    /// Content types available when used in user scope.
    /// Excludes TvChannel; empty means the addon cannot be used in user scope.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_types_user: Vec<MediaKind>,
    pub options: Vec<AddonOption>,
}

impl AddonMetadata {
    /// Build a `ResourceRef` with no type or idPrefix restrictions — used when
    /// constructing static preset metadata where the manifest isn't available.
    pub fn simple_resource(
        name: crate::stremio::ResourceType,
    ) -> crate::stremio::ResourceRef {
        crate::stremio::ResourceRef {
            name,
            types: vec![],
            id_prefixes: None,
        }
    }
}

/// API representation of a stored addon instance.
#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddonDto {
    pub id: Uuid,
    pub kind: String,
    pub name: String,
    pub config: serde_json::Value,
    /// User-enabled resources (subset of `supported_resources`).
    pub resources: Vec<ResourceType>,
    /// User-enabled content types (subset of `supported_types`). Absent = all
    /// supported types, empty = none.
    #[serde(default)]
    pub types: Option<Vec<MediaKind>>,
    pub enabled: bool,
    /// All resources the addon actually provides. For Stremio addons this is
    /// populated from the manifest; for other kinds it mirrors the static kind
    /// metadata. Used by the dashboard as the checkbox option list.
    #[serde(default)]
    pub supported_resources: Vec<ResourceType>,
    /// Content types the addon supports. For Stremio addons this comes from
    /// the manifest; for other kinds from the static preset metadata.
    #[serde(default)]
    pub supported_types: Vec<MediaKind>,
    /// Resources available when used in user (non-default) scope. Excludes Catalog/Meta.
    #[serde(default)]
    pub supported_resources_user: Vec<ResourceType>,
    /// Content types available in user scope. Excludes TvChannel.
    #[serde(default)]
    pub supported_types_user: Vec<MediaKind>,
    pub priority: i64,
    #[serde(default)]
    pub system: bool,
    /// Included in the default addon list (users with no override see this addon).
    #[serde(default = "default_true")]
    pub is_default: bool,
    #[serde(default)]
    pub http_redirect_stream: bool,
    #[serde(default)]
    pub subtitle_extraction: bool,
    #[serde(default)]
    pub probe_on_scan: bool,
    #[serde(default)]
    pub service_filter: Vec<String>,
    pub description: Option<String>,
    /// The addon's manifest could not be fetched when it was loaded, so the
    /// supported resources/types shown are the static fallback.
    #[serde(default)]
    pub manifest_unreachable: bool,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

/// Create payload — `POST /addons`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateAddonRequest {
    pub preset: AddonPresetRef,
    pub name: String,
    #[serde(default)]
    pub resources: Vec<ResourceType>,
    #[serde(default)]
    pub types: Vec<MediaKind>,
    #[serde(default)]
    pub priority: i64,
    #[serde(default = "default_true")]
    pub is_default: bool,
}

/// Update payload — `POST /addons/{id}`.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAddonRequest {
    pub name: Option<String>,
    pub config: Option<serde_json::Value>,
    pub resources: Option<Vec<ResourceType>>,
    pub types: Option<Vec<MediaKind>>,
    pub enabled: Option<bool>,
    pub priority: Option<i64>,
    pub is_default: Option<bool>,
    pub http_redirect_stream: Option<bool>,
    pub subtitle_extraction: Option<bool>,
    pub probe_on_scan: Option<bool>,
    pub service_filter: Option<Vec<String>>,
}

/// One catalog exposed by an addon, merged with its current config state.
/// Returned by `GET /addons/{id}/catalogs`.
#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddonCatalogDto {
    /// The full catalog_id string: `addon:{addon_uuid}:{local_id}`.
    pub catalog_id: String,
    pub name: String,
    /// Whether this catalog is enabled for import.
    pub enabled: bool,
    /// Per-catalog item limit override.
    pub max_items: Option<i64>,
    /// Tags applied to all media in this catalog.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Deterministic UUID of the catalog collection item for this catalog.
    pub collection_id: Option<Uuid>,
    /// Whether a manual collection mirroring this catalog (items and order)
    /// is kept in sync on every library refresh.
    #[serde(default)]
    pub collection: bool,
    /// Days of the year the catalog is in season; `None` is all year.
    pub window: Option<YearlyWindow>,
}

/// Per-catalog settings update — one entry in `POST /addons/{id}/catalogs`.
#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAddonCatalogRequest {
    /// The local catalog id (provider_catalog_id, e.g. `top/movie`).
    pub catalog_id: String,
    pub enabled: bool,
    pub max_items: Option<i64>,
    /// Tags to assign to all media in this catalog.
    pub tags: Option<Vec<String>>,
    /// Keep a manual collection in sync with this catalog. `None` keeps the
    /// current setting.
    pub collection: Option<bool>,
    /// Days of the year the catalog is in season; `None` is all year.
    pub window: Option<YearlyWindow>,
}

fn deserialize_optional<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    T: FromStr,
    D: serde::Deserializer<'de>,
{
    let s: Option<String> = Option::deserialize(d)?;
    Ok(s.and_then(|s| {
        s.parse()
            .ok()
    }))
}

/// A value this build doesn't know reads as `None`.
fn deserialize_known<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Option::<serde_json::Value>::deserialize(d)?;
    Ok(value.and_then(|v| serde_json::from_value(v).ok()))
}

fn deserialize_optional_with_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    T: FromStr + Default,
    D: serde::Deserializer<'de>,
{
    let s: Option<String> = Option::deserialize(d)?;
    Ok(s.and_then(|s| {
        s.parse()
            .ok()
    })
    .unwrap_or_default())
}

#[derive(
    ::schemars::JsonSchema, Debug, Clone, Copy, PartialEq, Eq, Serialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum DefaultWebClient {
    #[default]
    Jellyfin,
    Remux,
}

impl DefaultWebClient {
    pub const ALL: [Self; 2] = [Self::Remux, Self::Jellyfin];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Jellyfin => "jellyfin",
            Self::Remux => "remux",
        }
    }

    /// Where the server mounts this client.
    pub const fn path(self) -> &'static str {
        match self {
            Self::Jellyfin => "/web/",
            Self::Remux => "/remux/",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Jellyfin => "Jellyfin Web",
            Self::Remux => "Remux Web",
        }
    }

    /// Unknown values (an older or hand-edited config) fall back to Jellyfin.
    pub fn from_str_lossy(value: &str) -> Self {
        match value
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "remux" => Self::Remux,
            _ => Self::Jellyfin,
        }
    }
}

impl<'de> Deserialize<'de> for DefaultWebClient {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(Self::from_str_lossy(&value))
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub struct QueryResult<T> {
    pub items: Vec<T>,
    pub total_record_count: i64,
    pub start_index: i32,
}

#[serde_with::skip_serializing_none]
#[derive(
    ::schemars::JsonSchema,
    Debug,
    Clone,
    PartialEq,
    serde::Serialize,
    serde::Deserialize,
    Default,
)]
pub struct RemuxBrandingExtensions {
    pub custom_js: Option<String>,
}

#[dto]
pub struct BrandingOptions {
    pub login_disclaimer: Option<String>,
    #[default(Some(concat!(
        "/* Main ElegantFin CSS */\n",
        "@import url(\"https://cdn.jsdelivr.net/gh/lscambo13/ElegantFin@main/Theme/ElegantFin-jellyfin-theme-build-latest-minified.css\");\n",
        "/* ElegantFin 12 Companion CSS */\n",
        "@import url(\"https://cdn.jsdelivr.net/gh/mihaif7/elegantfin-jf12@main/Theme/ElegantFin-jf12-modern-latest.css\");"
    ).to_string()))]
    pub custom_css: Option<String>,
    pub splashscreen_enabled: Option<bool>,
    #[serde(rename = "remux")]
    pub remux: Option<RemuxBrandingExtensions>,
}

#[dto]
pub struct QuickConnectResult {
    pub secret: String,
    pub code: String,
    pub authenticated: bool,
    pub date_added: DateTime<Utc>,
    pub authentication_token: Option<String>,
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub app_name: Option<String>,
    pub app_version: Option<String>,
}

#[dto]
pub struct AuthenticateWithQuickConnect {
    #[serde(alias = "secret", default)]
    pub secret: String,
}

/// A sanitized, non-empty URL string used for IPTV channel sources and EPG feeds.
#[nutype(
    sanitize(trim),
    validate(not_empty),
    derive(Debug, Clone, Display, PartialEq, Serialize, Deserialize, AsRef, Deref)
)]
pub struct SourceUrl(String);

/// A validated Jellyfin-compatible username.
///
/// Rules (mirrors Jellyfin's `UserManager.ThrowIfInvalidUsername`):
/// - Leading/trailing whitespace is trimmed.
/// - Must not be empty after trimming.
/// - Maximum 255 characters.
/// - Characters restricted to: word characters (`\w`), spaces, `-`, `'`, `.`, `_`, `@`, `+`.
#[nutype(
    sanitize(trim),
    validate(not_empty, len_char_max = 255, regex = r"^[\w \-'._@+]+$"),
    derive(Debug, Clone, PartialEq, Serialize, Deserialize, AsRef, Deref, Display)
)]
pub struct Username(String);

/// A sanitized and validated AIO service URL.
///
/// On construction (including serde deserialization) the value is trimmed and
/// stripped of any trailing `/`, `/manifest.json`, or `/configure` suffix so
/// callers always receive a clean base URL.
#[nutype(
    sanitize(trim, with = |s: String| {
        let s = s.trim_end_matches('/');
        let s = s.strip_suffix("/manifest.json").unwrap_or(s);
        s.strip_suffix("/configure").unwrap_or(s).to_string()
    }),
    validate(not_empty),
    derive(Debug, Clone, PartialEq, Serialize, Deserialize, AsRef, Deref)
)]
pub struct AioUrl(String);

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    Default,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "PascalCase")]
#[strum(serialize_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum SortMediaSourcesMode {
    /// No capability-based sorting — MediaSources stay in probe/addon order.
    Disabled,
    /// Direct Play and Direct Stream are treated as equally good (both are
    /// low-overhead — Direct Stream is just a container remux, no re-encode),
    /// so quality decides within that group and a higher-bitrate remux-only
    /// version outranks a lower-bitrate direct-play one. Anything that
    /// actually needs a re-encode (audio, then video) still ranks below both.
    /// The default: a mix of the other two modes.
    #[default]
    Best,
    /// Never prefer a version that needs any transcode over one that direct
    /// plays, and never prefer a remux-only version over a true direct play,
    /// even if the transcode-needing one is technically higher quality.
    Compatibility,
    /// Best quality always wins, regardless of whether it needs a transcode.
    Quality,
    /// Only what decides whether a version plays well is compared: whether it
    /// suits the device's resolution, whether it is ready to play (a confirmed
    /// cache hit, or a direct stream with no service behind it), a plausible
    /// bitrate, and playback cost as in `Best`. Ties keep the addons' order
    /// (addon priority, then each addon's own order), so an addon that
    /// already ranks its streams decides between the ones that play alike.
    AddonOrder,
}

#[dto]
pub struct ServerConfiguration {
    #[default(Some(false))]
    pub enable_metrics: Option<bool>,
    #[default(Some(true))]
    pub is_port_authorized: Option<bool>,
    #[default(Some(true))]
    pub quick_connect_available: Option<bool>,
    #[default(Some(true))]
    pub enable_case_sensitive_item_ids: Option<bool>,
    #[default(Some("/metadata".to_string()))]
    pub metadata_path: Option<String>,
    #[default(Some("en".to_string()))]
    pub preferred_metadata_language: Option<String>,
    #[default(Some("US".to_string()))]
    pub metadata_country_code: Option<String>,
    #[default(Some("/usr/bin/ffmpeg".to_string()))]
    pub ffmpeg_path: Option<String>,
    #[default(Some("/usr/bin/ffprobe".to_string()))]
    pub ffprobe_path: Option<String>,
    #[default(Some("/cache".to_string()))]
    pub cache_path: Option<String>,
    #[default(Some(3))]
    pub log_file_retention_days: Option<i32>,
    /// Directory the Backup Database task writes to; unset means `<data dir>/backups`.
    #[default(None)]
    pub database_backup_path: Option<String>,
    /// How many database backups the Backup Database task keeps (at least 1).
    #[default(Some(3))]
    pub database_backup_keep: Option<i32>,
    #[default(Some(false))]
    pub is_startup_wizard_completed: Option<bool>,
    #[default(Some(DefaultWebClient::Jellyfin))]
    pub default_web_client: Option<DefaultWebClient>,
    #[default(Some("Remux".to_string()))]
    pub server_name: Option<String>,
    #[default(Some("en-US".to_string()))]
    pub ui_language_culture: Option<String>,
    #[default(Some(false))]
    pub enable_automatic_updates: Option<bool>,
    #[default(Some("/transcodes".to_string()))]
    pub transcoding_temp_path: Option<String>,
    #[default(Some(250_i64))]
    pub catalog_max_items: Option<i64>,
    /// Number of items to process concurrently during metadata fetch (default: 14).
    #[default(14_i64)]
    pub meta_concurrency: i64,
    /// Max time (seconds) to wait for a single metadata addon's response
    /// before treating it as failed and moving on (default: 5).
    #[default(Some(5_i64))]
    pub addon_fetch_timeout_secs: Option<i64>,
    /// How long (seconds) an addon's stream list for an item is reused
    /// before the addon is asked again (default: 60). Read it through
    /// [`ServerConfiguration::stream_ttl_secs`], which keeps it in bounds.
    #[default(Some(Self::DEFAULT_STREAM_TTL_SECS))]
    pub stream_ttl_secs: Option<i64>,
    /// How many cast members a series keeps, the ones in the most episodes
    /// (default: 50, 0 keeps everyone). Read it through
    /// [`ServerConfiguration::series_cast_limit`].
    #[default(Some(Self::DEFAULT_SERIES_CAST_LIMIT))]
    pub series_cast_limit: Option<i64>,
    #[default(Some(true))]
    pub p2p_enabled: Option<bool>,
    #[default(Some(0_i64))]
    pub p2p_upload_speed_kbps: Option<i64>,
    #[default(Some(0_i64))]
    pub p2p_download_speed_kbps: Option<i64>,
    #[default(true)]
    pub filter_by_digital_release_date: bool,
    #[default(0_i64)]
    pub digital_release_buffer_days: i64,
    pub tmdb_api_key: Option<String>,
    pub subtitle_languages: Option<Vec<String>>,
    #[default(Some(false))]
    pub enable_subtitles_detail: Option<bool>,
    pub jellyfin_url: Option<String>,
    pub jellyfin_api_key: Option<String>,
    /// Kinds that use remote (addon) search. None = all remote-capable kinds enabled.
    /// Values are snake_case MediaKind strings: "movie", "series", "track", "album", "artist", "person".
    pub search_remote_enabled: Option<Vec<String>>,
    /// Probe timeout in seconds for HTTP/local streams (default: 20).
    #[default(Some(20_i64))]
    pub probe_timeout_secs: Option<i64>,
    /// Probe timeout in seconds for P2P (torrent) streams (default: 60).
    #[default(Some(60_i64))]
    pub probe_timeout_p2p_secs: Option<i64>,
    /// When probe fails, automatically try the next stream with matching resolution and type.
    #[default(Some(true))]
    pub auto_next_stream_on_probe_fail: Option<bool>,
    /// Maximum number of alternative streams to try before giving up (default: 3).
    #[default(Some(3_i64))]
    pub max_probe_fallback_streams: Option<i64>,
    /// Group streams at all (default true). Off ignores every stream group
    /// without touching their own enabled flags.
    #[default(Some(true))]
    pub stream_groups_enabled: Option<bool>,
    /// Show streams that don't match any group individually (default true).
    #[default(Some(true))]
    pub stream_groups_show_ungrouped: Option<bool>,
    /// Keep the streams a group stands in for listed below the groups too, so
    /// the groups act as shortcuts above the full list (default false).
    #[default(Some(false))]
    pub stream_groups_list_grouped: Option<bool>,
    /// Rank the stream groups themselves with the media source sort mode, by
    /// the best stream in each. Off keeps the order set on the groups page.
    #[default(Some(false))]
    pub stream_groups_auto_sort: Option<bool>,
    /// Enable submitting probe data to remuxdb (default true).
    #[default(Some(true))]
    pub remuxdb_enabled: Option<bool>,
    /// Bearer token for remuxdb submissions.
    pub remuxdb_token: Option<String>,
    /// Minimum playback position percentage (of runtime) to create a resume point.
    /// Below this threshold the position is reset to 0 on stop. Default: 5.
    #[default(Some(5_i64))]
    pub min_resume_pct: Option<i64>,
    /// Playback position percentage (of runtime) at which an item is marked as played. Default: 90.
    #[default(Some(90_i64))]
    pub max_resume_pct: Option<i64>,
    /// Minimum item runtime in seconds for resume to apply.
    /// Items shorter than this are never shown in continue-watching. Default: 90.
    #[default(Some(90_i64))]
    pub min_resume_duration_seconds: Option<i64>,
    /// Include the next released episode of started series in Continue Watching.
    /// Disabled by default to retain Jellyfin's standard resume-only behaviour.
    #[default(Some(false))]
    pub enable_next_up_in_continue_watching: Option<bool>,
    /// Ignore each user's saved `OrderedViews` and serve the admin's default
    /// library order (dashboard drag-reorder) from `/userviews` and the user's
    /// configuration. Saved user orders are kept and apply again once this is off.
    #[default(Some(false))]
    pub force_default_view_order: Option<bool>,
    /// How to order MediaSources for the requesting device when a DeviceProfile
    /// is available: `Disabled` (leave probe/addon order alone), `Best`
    /// (default — Direct Play and Direct Stream count equally, so quality
    /// picks the winner between them; a real transcode still ranks below
    /// both), `Compatibility` (never prefer any transcode-needing version,
    /// and never prefer a remux over a true direct play), `Quality` (best
    /// quality always wins, regardless of transcode cost), or `AddonOrder`
    /// (device fit, readiness and cost only; otherwise the addons' order).
    #[default(Some(SortMediaSourcesMode::Best))]
    pub sort_media_sources: Option<SortMediaSourcesMode>,
    /// Append the playback decision ("Direct Play" / "Direct Stream" /
    /// "Transcode") to each MediaSource's display title, when a DeviceProfile
    /// is available to judge it against. Default: true.
    #[default(Some(true))]
    pub show_playback_decision_in_title: Option<bool>,
    /// When two subtitle options exist for the same language (one embedded,
    /// one addon-external), show only the one that actually plays without a
    /// slow re-encode/extraction, instead of listing both. Default: true.
    #[default(Some(true))]
    pub deduplicate_subtitle_tracks: Option<bool>,
    /// Only used when `deduplicate_subtitle_tracks` is false: caps how many
    /// addon-external subtitle candidates are added per language. Embedded
    /// tracks are never capped by this (a source has at most one per
    /// language anyway). Default: 1.
    #[default(Some(1_i64))]
    pub max_external_subtitles_per_language: Option<i64>,
    /// Make trick play pictures (seek previews) in the background while a
    /// video plays, by reading a file from an addon that has the "seek
    /// previews" resource switched on: the version being played, another
    /// version of the same length, or a stream of an addon kept for seek
    /// previews only. Disabled by default: it can more than double what each
    /// play fetches.
    #[default(Some(false))]
    pub trickplay_while_streaming: Option<bool>,
    /// Disk space for seek previews, in MB. The ones shown longest ago are
    /// deleted first. Default: 1024.
    #[default(Some(1024_i64))]
    pub trickplay_cache_size_mb: Option<i64>,
    /// Days seek previews are kept after they were last shown. 0 never
    /// deletes them by age. Default: 30.
    #[default(Some(30_i64))]
    pub trickplay_keep_days: Option<i64>,
    /// Start making trick play pictures at the position being watched and
    /// follow seeks, instead of in order from the start of the file. Disabled
    /// by default: until a file's pictures are finished there can be a gap
    /// below the viewer. Read only while `trickplay_while_streaming` is on.
    #[default(Some(false))]
    pub trickplay_start_at_position: Option<bool>,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    Default,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[derive(::schemars::JsonSchema)]
pub enum HardwareAccelerationType {
    /// Software encoding only.
    #[default]
    None,
    #[strum(to_string = "VAAPI")]
    Vaapi,
    #[strum(to_string = "NVENC")]
    Nvenc,
    #[strum(to_string = "QSV")]
    Qsv,
    #[strum(to_string = "AMF")]
    Amf,
    #[strum(to_string = "VideoToolbox")]
    VideoToolbox,
    #[strum(to_string = "V4L2M2M")]
    V4l2m2m,
    #[strum(to_string = "RKMPP")]
    Rkmpp,
}

/// FFmpeg encoding speed preset (valid for libx264, libx265, and most software encoders).
/// Ordered from fastest (lowest quality) to slowest (highest quality).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    Default,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[derive(::schemars::JsonSchema)]
pub enum EncodingPreset {
    #[default]
    Ultrafast,
    Superfast,
    Veryfast,
    Faster,
    Fast,
    Medium,
    Slow,
    Slower,
    Slowest,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ::schemars::JsonSchema,
)]
pub enum RecordingStatus {
    New,
    InProgress,
    Completed,
    Cancelled,
    ConflictedOk,
    ConflictedNotOk,
    Error,
}

/// A planned or running live TV recording.
#[dto]
pub struct TimerInfoDto {
    pub id: Option<String>,
    pub series_timer_id: Option<String>,
    #[default("Timer".to_string())]
    pub type_: String,
    pub server_id: Option<String>,
    pub channel_id: Option<Uuid>,
    pub channel_name: Option<String>,
    pub program_id: Option<String>,
    pub name: Option<String>,
    pub overview: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    #[serde(
        deserialize_with = "serde_aux::field_attributes::deserialize_number_from_string"
    )]
    pub priority: i64,
    #[serde(
        deserialize_with = "serde_aux::field_attributes::deserialize_number_from_string"
    )]
    pub pre_padding_seconds: i64,
    #[serde(
        deserialize_with = "serde_aux::field_attributes::deserialize_number_from_string"
    )]
    pub post_padding_seconds: i64,
    pub is_pre_padding_required: bool,
    pub is_post_padding_required: bool,
    #[default("UntilDeleted".to_string())]
    pub keep_until: String,
    pub status: Option<RecordingStatus>,
    pub run_time_ticks: Option<i64>,
    pub program_info: Option<Box<BaseItemDto>>,
}

/// A timer that records every showing of a programme.
#[dto]
pub struct SeriesTimerInfoDto {
    pub id: Option<String>,
    #[default("SeriesTimer".to_string())]
    pub type_: String,
    pub server_id: Option<String>,
    pub channel_id: Option<Uuid>,
    pub channel_name: Option<String>,
    pub program_id: Option<String>,
    pub name: Option<String>,
    pub overview: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    #[serde(
        deserialize_with = "serde_aux::field_attributes::deserialize_number_from_string"
    )]
    pub priority: i64,
    #[serde(
        deserialize_with = "serde_aux::field_attributes::deserialize_number_from_string"
    )]
    pub pre_padding_seconds: i64,
    #[serde(
        deserialize_with = "serde_aux::field_attributes::deserialize_number_from_string"
    )]
    pub post_padding_seconds: i64,
    pub is_pre_padding_required: bool,
    pub is_post_padding_required: bool,
    #[default("UntilDeleted".to_string())]
    pub keep_until: String,
    #[default(true)]
    pub record_any_time: bool,
    pub skip_episodes_in_library: bool,
    pub record_any_channel: bool,
    /// jellyfin-web sends what a form field holds: a number as text.
    #[serde(
        deserialize_with = "serde_aux::field_attributes::deserialize_number_from_string"
    )]
    pub keep_up_to: i64,
    #[default(true)]
    pub record_new_only: bool,
    pub days: Vec<String>,
    pub day_pattern: Option<String>,
}

/// Jellyfin's `livetv` configuration, as far as Remux uses it.
#[dto]
pub struct LiveTvOptions {
    /// Where recordings go. Empty: `recordings` in the data folder.
    pub recording_path: Option<String>,
    /// How long before a programme its recording starts, unless its timer
    /// says otherwise.
    #[serde(
        deserialize_with = "serde_aux::field_attributes::deserialize_number_from_string"
    )]
    pub pre_padding_seconds: i64,
    /// How long after a programme its recording stops.
    #[serde(
        deserialize_with = "serde_aux::field_attributes::deserialize_number_from_string"
    )]
    pub post_padding_seconds: i64,
}

#[dto]
pub struct EncodingOptions {
    #[default(Some(EncodingPreset::Ultrafast))]
    pub encoding_preset: Option<EncodingPreset>,
    #[default(Some(HardwareAccelerationType::None))]
    pub hardware_acceleration_type: Option<HardwareAccelerationType>,
    /// VAAPI render device path (used when hardware_acceleration_type is vaapi or qsv).
    #[default(Some("/dev/dri/renderD128".to_string()))]
    pub vaapi_device: Option<String>,
    /// VAAPI driver name to pass via `driver=` in `-init_hw_device vaapi=...`.
    /// Auto-detected at startup: "iHD" for Intel, empty for others.
    #[default(None)]
    pub vaapi_driver: Option<String>,
    /// When true, the server probes available hardware at startup and saves the
    /// detected type to hardware_acceleration_type automatically.
    #[default(Some(true))]
    pub auto_detect_hardware_acceleration: Option<bool>,
    /// HDR→SDR tone mapping. Runs `tonemap_opencl` on the GPU with QSV or
    /// VAAPI when an OpenCL runtime is present, otherwise the tonemapx
    /// filter (CPU).
    #[default(Some(false))]
    pub enable_tonemapping: Option<bool>,
    /// Hardware HDR→SDR tone mapping via tonemap_vaapi (Intel VAAPI/QSV only).
    #[default(Some(false))]
    pub enable_vpp_tonemapping: Option<bool>,
    /// Tone-mapping algorithm: hable, reinhard, mobius, bt2390, bt2446a, none.
    /// OpenCL has no bt2446a and uses bt2390 instead.
    #[default(Some("hable".to_string()))]
    pub tonemapping_algorithm: Option<String>,
    /// Desaturation coefficient for tonemapx (0.0 = disabled).
    #[default(Some(0.0_f32))]
    pub tonemapping_desat: Option<f32>,
    /// Peak luminance for tonemapx (nits). 0 = auto.
    #[default(Some(0.0_f32))]
    pub tonemapping_peak: Option<f32>,
    /// Allow HEVC (H.265) hardware/software encoding.
    #[default(Some(false))]
    pub allow_hevc_encoding: Option<bool>,
    /// Allow AV1 hardware/software encoding.
    #[default(Some(false))]
    pub allow_av1_encoding: Option<bool>,
    /// CRF quality level for software H.264 (libx264). Lower = better quality.
    #[default(Some(23u32))]
    pub h264_crf: Option<u32>,
    /// CRF quality level for software H.265 (libx265). Lower = better quality.
    #[default(Some(28u32))]
    pub h265_crf: Option<u32>,
    /// Allow video codec re-encoding during transcoding. When false, the video
    /// stream is always copied (remux). Remuxing and audio transcoding are
    /// unaffected by this setting.
    #[default(Some(true))]
    pub enable_video_transcoding: Option<bool>,
    /// Allow audio codec re-encoding during transcoding. When false, audio is
    /// always copied. Stacks AND with the per-user EnableAudioPlaybackTranscoding
    /// policy flag.
    #[default(Some(true))]
    pub enable_audio_transcoding: Option<bool>,
    /// Allow container remuxing (video=copy, audio=copy). When false, a pure
    /// remux request falls back to direct play; permitted audio/video re-encoding
    /// remains available. Stacks AND with the per-user EnablePlaybackRemuxing
    /// policy flag.
    #[default(Some(true))]
    pub enable_remuxing: Option<bool>,
    /// Apply loudness normalization (`loudnorm=I=-14:TP=-1:LRA=11`) to the
    /// audio stream when transcoding. Has no effect when audio_codec is "copy".
    /// Defaults to false.
    #[default(Some(false))]
    pub normalize_audio_loudness: Option<bool>,
    /// Fallback for an unsupported embedded subtitle when extraction isn't
    /// attempted — extraction only ever happens for local sources, so this
    /// always applies to remote ones, and to local ones when extraction
    /// itself failed.
    /// Burn: encode into video (default). Strip: remove from media source so
    /// the client never sees them.
    #[default(Some(EmbeddedSubtitleHandling::Burn))]
    pub subtitle_mode: Option<EmbeddedSubtitleHandling>,
}

// --- Embedded subtitle handling ---

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    Serialize,
    Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "PascalCase")]
#[strum(serialize_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum EmbeddedSubtitleHandling {
    /// Burn unsupported embedded subtitles into the video during transcoding.
    /// This is the fallback when extraction isn't attempted — extraction
    /// itself is no longer a chosen mode, it's attempted automatically for
    /// local files and never for remote ones.
    #[default]
    Burn,
    /// Remove unsupported embedded subtitle streams from the media source
    /// entirely when extraction isn't attempted. No transcoding is triggered
    /// for subtitles; they simply won't be available.
    ///
    /// Accepts the removed `Extract` value as a legacy alias for existing
    /// installs — closest original intent, since both mean "don't burn in".
    #[serde(alias = "Extract")]
    #[strum(to_string = "Strip", serialize = "Extract")]
    Strip,
}

// --- Preroll configuration ---

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    Serialize,
    Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[derive(::schemars::JsonSchema)]
pub enum IntroOrder {
    #[default]
    Random,
    Sequential,
}

#[derive(::schemars::JsonSchema, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct IntroTriggers {
    pub movies: bool,
    pub season_premieres: bool,
    pub all_episodes: bool,
}

impl Default for IntroTriggers {
    fn default() -> Self {
        Self {
            movies: true,
            season_premieres: true,
            all_episodes: false,
        }
    }
}

fn default_intro_skip_resume() -> bool {
    true
}

#[dto]
pub struct IntroOptions {
    /// Absolute path to folder of intro video files. None = disabled.
    pub intro_dir: Option<String>,
    #[serde(default)]
    pub order: IntroOrder,
    #[serde(default)]
    pub triggers: IntroTriggers,
    #[serde(default = "default_intro_skip_resume")]
    pub skip_resume: bool,
}

// --- Jellyfin import models (used to consume a remote Jellyfin server) ---
#[dto]
pub struct JellyfinUserPolicy {
    pub is_administrator: Option<bool>,
}

#[dto]
pub struct JellyfinUserDto {
    pub id: Option<String>,
    pub name: Option<String>,
    pub policy: Option<JellyfinUserPolicy>,
}

#[dto]
pub struct JellyfinUserData {
    pub play_count: Option<i64>,
    pub playback_position_ticks: Option<i64>,
    pub last_played_date: Option<DateTime<Utc>>,
    pub played: Option<bool>,
    pub is_favorite: Option<bool>,
}

#[dto]
pub struct JellyfinItem {
    pub id: Option<String>,
    pub name: Option<String>,
    #[serde(rename = "Type")]
    pub item_type: Option<String>,
    pub index_number: Option<i64>,
    pub parent_index_number: Option<i64>,
    pub series_id: Option<String>,
    pub provider_ids: Option<HashMap<String, String>>,
    pub series_provider_ids: Option<HashMap<String, String>>,
    pub user_data: Option<JellyfinUserData>,
    pub overview: Option<String>,
    pub production_year: Option<i64>,
    pub run_time_ticks: Option<i64>,
}

impl ServerConfiguration {
    /// Default for `series_cast_limit`.
    pub const DEFAULT_SERIES_CAST_LIMIT: i64 = 50;

    /// How many cast members a series keeps, from `series_cast_limit`
    /// (default 50). `None` means no limit: 0 is configured for that, and a
    /// negative value is read the same way.
    pub fn series_cast_limit(&self) -> Option<usize> {
        let n = self
            .series_cast_limit
            .unwrap_or(Self::DEFAULT_SERIES_CAST_LIMIT);
        usize::try_from(n)
            .ok()
            .filter(|n| *n > 0)
    }

    const DEFAULT_TMDB_KEY: &'static str = "eyJhbGciOiJIUzI1NiJ9.eyJhdWQiOiIwZDczZTBjYjkxZjM5ZTY3MGIwZWZhNjkxM2FmYmQ1OCIsIm5iZiI6MTUzMjkzOTA3My41MzcsInN1YiI6IjViNWVjYjQxMGUwYTI2MmU5MDA0NjNjMCIsInNjb3BlcyI6WyJhcGlfcmVhZCJdLCJ2ZXJzaW9uIjoxfQ.vfOGe8_35CxhjjZXdnR2iAwdOMIY0VFYMBQrLWuRqn8";

    /// Cap on a single addon call, from `addon_fetch_timeout_secs` (default 5 s, at least 1 s).
    pub fn addon_fetch_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.addon_fetch_timeout_secs
                .unwrap_or(5)
                .max(1) as u64,
        )
    }

    /// Default for `stream_ttl_secs`.
    pub const DEFAULT_STREAM_TTL_SECS: i64 = 60;
    /// The values `stream_ttl_secs` may take. Below 10 s an item's detail
    /// view and the playback request that follows it would each ask the
    /// addons; stored stream rows are dropped after a day anyway.
    pub const STREAM_TTL_SECS_RANGE: std::ops::RangeInclusive<i64> = 10..=3600;

    /// How long an addon's stream list for an item is reused, from
    /// `stream_ttl_secs` (default 60 s), clamped to
    /// [`Self::STREAM_TTL_SECS_RANGE`].
    pub fn stream_ttl_secs(&self) -> i64 {
        self.stream_ttl_secs
            .unwrap_or(Self::DEFAULT_STREAM_TTL_SECS)
            .clamp(
                *Self::STREAM_TTL_SECS_RANGE.start(),
                *Self::STREAM_TTL_SECS_RANGE.end(),
            )
    }

    pub fn get_tmdb_key(&self) -> &str {
        self.tmdb_api_key
            .as_deref()
            .filter(|k| !k.is_empty())
            .unwrap_or(Self::DEFAULT_TMDB_KEY)
    }

    pub fn release_date_threshold(&self) -> Option<NaiveDateTime> {
        if !self.filter_by_digital_release_date {
            return None;
        }
        Some(
            Utc::now().naive_utc()
                + chrono::Duration::days(self.digital_release_buffer_days),
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub struct StartupConfiguration {
    pub server_name: Option<String>,
    pub preferred_metadata_language: Option<String>,
    pub metadata_country_code: Option<String>,
    pub default_web_client: Option<DefaultWebClient>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub struct StartupUser {
    pub name: Option<Username>,
    pub password: Option<String>,
    pub password_confirm: Option<String>,
}

#[dto]
pub struct LocalizationOption {
    pub name: String,
    pub value: String,
}

#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ParentalRatingScore {
    #[serde(alias = "score")]
    pub score: i32,
    #[serde(alias = "subScore")]
    pub sub_score: Option<i32>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ParentalRating {
    pub name: String,
    pub value: Option<i32>,
    pub rating_score: Option<ParentalRatingScore>,
}

impl ParentalRating {
    pub fn scored(name: &str, score: i32, sub_score: Option<i32>) -> Self {
        let rating_score = ParentalRatingScore { score, sub_score };
        Self {
            name: name.to_string(),
            value: Some(score),
            rating_score: Some(rating_score),
        }
    }

    pub fn unrated(name: &str) -> Self {
        Self {
            name: name.to_string(),
            value: None,
            rating_score: None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct CountryInfo {
    pub name: String,
    pub display_name: String,
    pub two_letter_iso_region_name: String,
    pub three_letter_iso_region_name: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct CultureDto {
    pub name: String,
    pub display_name: String,
    #[serde(rename = "TwoLetterISOLanguageName")]
    pub two_letter_iso_language_name: String,
    #[serde(rename = "ThreeLetterISOLanguageName")]
    pub three_letter_iso_language_name: String,
    #[serde(rename = "ThreeLetterISOLanguageNames")]
    pub three_letter_iso_language_names: Vec<String>,
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct AuthenticateUserByName {
    pub pw: Option<String>,
    pub username: Option<String>,
}

impl<'de> serde::Deserialize<'de> for AuthenticateUserByName {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{IgnoredAny, MapAccess, Visitor};
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = AuthenticateUserByName;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("AuthenticateUserByName object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut pw: Option<String> = None;
                let mut password: Option<String> = None;
                let mut username: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key
                        .to_ascii_lowercase()
                        .as_str()
                    {
                        "pw" => pw = map.next_value()?,
                        "password" => password = map.next_value()?,
                        "username" => username = map.next_value()?,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(AuthenticateUserByName {
                    pw: pw.or(password),
                    username,
                })
            }
        }
        d.deserialize_map(V)
    }
}

#[dto]
pub struct AuthenticationResult {
    pub access_token: Option<String>,
    pub server_id: String,
    pub session_info: Option<SessionInfoDto>,
    pub user: Option<UserDto>,
}

pub type AuthenticateUserByNameResult = AuthenticationResult;

#[dto]
pub struct PublicSystemInfo {
    pub id: String,
    pub local_address: String,
    pub product_name: String,
    pub server_name: String,
    pub startup_wizard_completed: bool,
    pub version: String,
    pub remux_version: String,
    pub operating_system: String,
    pub remux_started_at: Option<String>,
    /// Mirrors `ForceDefaultViewOrder`: when true, users cannot reorder their
    /// home screen libraries, so clients can disable their reorder controls.
    pub remux_force_default_view_order: bool,
}

#[derive(::schemars::JsonSchema, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CastReceiverApplication {
    pub id: String,
    pub name: String,
}

#[dto]
pub struct SystemInfo {
    pub operating_system_display_name: Option<String>,
    pub product_name: String,
    pub version: String,
    pub remux_version: String,
    /// See `PublicSystemInfo::remux_force_default_view_order`.
    pub remux_force_default_view_order: bool,
    #[default(false)]
    pub has_pending_restart: bool,
    #[default(false)]
    pub is_shutting_down: bool,
    #[default(true)]
    pub supports_library_monitor: bool,
    #[default(8096_u16)]
    pub web_socket_port_number: u16,
    pub completed_installations: Option<Vec<String>>,
    pub can_self_restart: Option<bool>,
    pub can_launch_web_browser: Option<bool>,
    pub program_data_path: Option<String>,
    pub web_path: Option<String>,
    pub items_by_name_path: Option<String>,
    pub cache_path: Option<String>,
    pub log_path: Option<String>,
    pub internal_metadata_path: Option<String>,
    pub transcoding_temp_path: Option<String>,
    pub has_update_available: Option<bool>,
    pub encoder_location: Option<String>,
    pub system_architecture: Option<String>,
    pub local_address: Option<String>,
    pub server_name: Option<String>,
    pub operating_system: Option<String>,
    pub id: Option<String>,
    #[default(vec![
        CastReceiverApplication { id: "F007D354".to_string(), name: "Stable".to_string() },
        CastReceiverApplication { id: "6F511C87".to_string(), name: "Unstable".to_string() },
    ])]
    pub cast_receiver_applications: Vec<CastReceiverApplication>,
}

#[dto]
pub struct VirtualFolderInfo {
    pub name: Option<String>,
    pub locations: Vec<String>,
    pub collection_type: Option<CollectionType>,
    pub library_options: LibraryOptions,
    pub item_id: Option<String>,
    pub primary_image_item_id: Option<String>,
    pub refresh_progress: Option<f64>,
    pub refresh_status: Option<String>,
    pub collection_kind: Option<String>,
    pub promoted: Option<bool>,
    pub collection_max_items: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CreateVirtualFolderPayload {
    pub name: String,
    pub collection_type: Option<String>,
    pub collection_kind: Option<String>,
    pub promoted: Option<bool>,
    pub sort_order: Option<i64>,
}

/// A single catalog discovered from a user-configured Stremio manifest.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct StremioManifestCatalogInfo {
    /// `"{manifest_url}||{kind}:{catalog_id}"` — the provider_catalog_id understood by StremioProvider.
    pub stremio_id: String,
    pub manifest_url: String,
    pub manifest_name: String,
    pub name: String,
    pub enabled: Option<bool>,
    pub max_items: Option<i64>,
    /// UUID of the DB media row if the catalog has been persisted.
    pub media_id: Option<String>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UpdateStremioManifestUrlsPayload {
    pub urls: Vec<String>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UpdateStremioCatalogSettingsPayload {
    pub stremio_id: String,
    pub enabled: bool,
    pub max_items: Option<i64>,
    pub name: Option<String>,
}

/// A user-created playlist catalog (e.g. a Deezer playlist).
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PlaylistInfo {
    pub id: String,
    pub title: String,
    pub provider: String,
    pub provider_id: String,
    pub enabled: Option<bool>,
    pub max_items: Option<i64>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CreatePlaylistPayload {
    pub title: String,
    pub provider: String,
    /// Playlist URL (e.g. `https://www.deezer.com/playlist/12345`) or bare ID.
    pub url: String,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UpdatePlaylistSettingsPayload {
    pub enabled: bool,
    pub max_items: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UpdateVirtualFolderPayload {
    pub id: String,
    pub name: String,
    pub collection_type: Option<String>,
    pub collection_kind: Option<String>,
    pub promoted: Option<bool>,
    pub collection_max_items: Option<i64>,
}

#[dto]
pub struct PatchItemPayload {
    pub name: Option<String>,
    pub collection_type: Option<String>,
    pub collection_kind: Option<String>,
    pub smart_filter: Option<CollectionFilter>,
    pub promoted: Option<bool>,
    pub tags: Option<Vec<String>>,
    pub sort_order: Option<i64>,
    pub latest_auto_unplayed: Option<bool>,
    pub latest_sort_digital: Option<bool>,
    /// How many of the first items of Latest are shuffled on every load; 0 is off.
    pub latest_shuffle: Option<i64>,
    pub collection_default_sort: Option<Vec<ItemSortBy>>,
    pub collection_default_sort_order: Option<Vec<SortOrder>>,
    pub image_config: Option<CollectionImageConfig>,
}

#[dto]
pub struct FolderStorageInfo {
    pub path: Option<String>,
    pub free_space: Option<i64>,
    pub used_space: Option<i64>,
    pub storage_type: Option<String>,
    pub device_id: Option<String>,
}

#[dto]
pub struct LibraryStorageInfo {
    pub id: Option<String>,
    pub name: Option<String>,
    pub folders: Option<Vec<FolderStorageInfo>>,
}

#[dto]
pub struct SystemStorageInfo {
    pub program_data_folder: Option<FolderStorageInfo>,
    pub web_folder: Option<FolderStorageInfo>,
    pub image_cache_folder: Option<FolderStorageInfo>,
    pub cache_folder: Option<FolderStorageInfo>,
    pub log_folder: Option<FolderStorageInfo>,
    pub internal_metadata_folder: Option<FolderStorageInfo>,
    pub transcoding_temp_folder: Option<FolderStorageInfo>,
    pub libraries: Option<Vec<LibraryStorageInfo>>,
}

#[dto]
pub struct ItemCounts {
    pub movie_count: i32,
    pub series_count: i32,
    pub episode_count: i32,
    pub artist_count: i32,
    pub program_count: i32,
    pub trailer_count: i32,
    pub song_count: i32,
    pub album_count: i32,
    pub music_video_count: i32,
    pub box_set_count: i32,
    pub book_count: i32,
    pub item_count: i32,
}

#[dto]
pub struct DeviceInfo {
    pub name: Option<String>,
    pub custom_name: Option<String>,
    pub access_token: Option<String>,
    pub id: Option<String>,
    pub last_user_name: Option<String>,
    pub app_name: Option<String>,
    pub app_version: Option<String>,
    pub last_user_id: Option<Uuid>,
    pub date_last_activity: Option<DateTime<Utc>>,
    pub icon_url: Option<String>,
    pub date_created: Option<DateTime<Utc>>,
    pub remux: Option<DeviceInfoRemux>,
}

#[derive(
    ::schemars::JsonSchema, Debug, Clone, Default, PartialEq, Serialize, Deserialize,
)]
pub struct DeviceInfoRemux {
    pub remote_end_point: Option<String>,
    pub user_id: Option<Uuid>,
    pub is_current_session: Option<bool>,
    pub four_k: Option<FourKSupport>,
}

/// Whether a device is treated as able to show 4K when versions are ranked.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    Serialize,
    Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "PascalCase")]
#[strum(serialize_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum FourKSupport {
    /// Not known yet. Becomes Supported once the device has played 4K for
    /// ten minutes.
    #[default]
    Auto,
    Supported,
    Unsupported,
}

// Jellyfin-compatible activity log entry shape.
// remux-specific fields (actor name, target, device) are nested under `remux`.
#[dto]
pub struct ActivityLogEntry {
    pub id: Option<String>,
    pub name: Option<String>,
    pub overview: Option<String>,
    pub short_overview: Option<String>,
    pub type_: Option<String>,
    pub item_id: Option<String>,
    pub date: Option<DateTime<Utc>>,
    pub user_id: Option<String>,
    pub severity: Option<String>,
    pub remux: Option<ActivityLogEntryRemux>,
}

#[derive(
    ::schemars::JsonSchema, Debug, Clone, Default, PartialEq, Serialize, Deserialize,
)]
pub struct ActivityLogEntryRemux {
    pub user_name: Option<String>,
    pub target_user_id: Option<String>,
    pub target_user_name: Option<String>,
    pub device_id: Option<String>,
    pub device_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ActivityLogResult {
    pub items: Vec<ActivityLogEntry>,
    pub total_record_count: i64,
}

#[dto]
pub struct LibraryOptions {
    pub enable_photos: Option<bool>,
    pub enable_realtime_monitor: Option<bool>,
    pub enable_chapter_image_extraction: Option<bool>,
    pub extract_chapter_images_during_library_scan: Option<bool>,
    pub prefer_embedded_titles: Option<bool>,
    pub enable_internet_providers: Option<bool>,
    pub enable_automatic_series_grouping: Option<bool>,
    pub save_local_metadata: Option<bool>,
    /// The library's folders. Jellyfin always sends this, as an empty list
    /// when there are none, and clients such as Tunarr require it. Remux
    /// libraries have no folders on disk, so it stays empty.
    pub path_infos: Vec<MediaPathInfo>,
}

/// One folder of a library (`LibraryOptions.PathInfos`).
#[dto]
pub struct MediaPathInfo {
    pub path: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SpecialViewOptionDto {
    pub name: Option<String>,
    pub id: Option<String>,
}

// ordering of macros is very important. keep as is
#[query]
#[serde_as]
#[derive(
    ::schemars::JsonSchema, default2::Default, Debug, Serialize, Deserialize, Clone,
)]
#[serde(rename_all(serialize = "PascalCase"))]
#[skip_serializing_none]
pub struct GetItemsQuery {
    pub user_id: Option<Uuid>,
    pub max_official_rating: Option<String>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub has_theme_song: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub has_theme_video: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub has_subtitles: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub has_special_feature: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub has_trailer: Option<bool>,
    pub adjacent_to: Option<String>,
    pub season: Option<i64>,
    pub parent_index_number: Option<i64>,
    pub index_number: Option<i64>,
    pub start_index: Option<u32>,
    /// Defaults to [`DEFAULT_ITEMS_LIMIT`] when a request omits it, so a bare
    /// `/items` cannot load the whole library.
    #[serde(default = "default_items_limit")]
    pub limit: Option<u32>,
    pub search_term: Option<String>,
    /// Emby `AnyProviderIdEquals` — `Tmdb.123,Imdb.tt456,Tvdb.789`.
    #[serde(
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub any_provider_id_equals: Option<Vec<String>>,
    pub parent_id: Option<Uuid>,
    pub season_id: Option<Uuid>,
    /// Internal server-side constraint. This is not a Jellyfin query parameter.
    #[serde(skip)]
    pub promoted: Option<bool>,
    /// Internal list query: do not reinterpret a single ID as a details lookup.
    #[serde(skip)]
    pub strict_item_filters: bool,
    // #[serde_as(as = "Option<StringWithSeparator::<CommaSeparator, ItemFields>>")]
    //#[serde_as(as = "Option<StringWithSeparator<CommaSeparator, ItemFields>>")]
    #[serde(
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub fields: Option<Vec<ItemFields>>,
    #[serde(
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub exclude_item_types: Option<Vec<MediaType>>,
    #[serde(
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub include_item_types: Option<Vec<MediaType>>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub is_favorite: Option<bool>,
    pub image_type_limit: Option<i64>,
    #[serde(
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub enable_image_types: Option<Vec<String>>,
    pub name_starts_with_or_greater: Option<String>,
    pub name_starts_with: Option<String>,
    pub name_less_than: Option<String>,
    //#[serde_as(as = "Option<StringWithSeparator::<CommaSeparator, ItemSortBy>>")]
    //pub sort_by: Option<Vec<ItemSortBy>>,
    //#[serde_as(as = "Option<StringWithSeparator::<CommaSeparator, SortOrder>>")]
    //pub sort_order: Option<SortOrder>,
    #[serde(
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub sort_by: Option<Vec<ItemSortBy>>,
    #[serde(
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub sort_order: Option<Vec<SortOrder>>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub enable_images: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub enable_user_data: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub enable_total_record_count: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub enable_resumable: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub enable_rewatching: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub disable_first_episode: Option<bool>,
    #[serde(skip)]
    pub exclude_ids: Option<Vec<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_next_up_date_cutoff")]
    pub next_up_date_cutoff: Option<String>,
    #[serde(
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub years: Option<Vec<i64>>,
    #[serde(
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub genres: Option<Vec<String>>,
    #[serde(
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub genre_ids: Option<Vec<String>>,
    #[serde(
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub official_ratings: Option<Vec<String>>,
    #[serde(
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub tags: Option<Vec<String>>,
    /// Jellyfin `SeriesStatus`: `Continuing`, `Ended` or `Unreleased`.
    #[serde(
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub series_status: Option<Vec<Status>>,
    #[serde(
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub media_types: Option<Vec<MediaType>>,
    #[serde(
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub filters: Option<Vec<ItemFilter>>,
    #[serde(
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub person_ids: Option<Vec<String>>,
    #[serde(
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub person_types: Option<Vec<String>>,
    #[serde(
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub studios: Option<Vec<String>>,
    #[serde(
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub studio_ids: Option<Vec<String>>,
    #[serde(
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub exclude_artist_ids: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub artist_ids: Option<Vec<Uuid>>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub contributing_artist_ids: Option<Vec<Uuid>>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub album_artist_ids: Option<Vec<Uuid>>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub album_ids: Option<Vec<Uuid>>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub ids: Option<Vec<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_bool_from_anything")]
    pub recursive: bool,
    pub series_id: Option<Uuid>,
    pub start_item_id: Option<Uuid>,
    /// Remux extension: when true, include collections/folders that have no items.
    /// Regular Jellyfin clients never send this; it is used by the admin dashboard.
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub include_childless: Option<bool>,
    /// Remux extension: only items on (`true`) or off (`false`) the user's
    /// watchlist. `Filters=IsWatchlist` is the same as `true`.
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub is_watchlist: Option<bool>,
    /// Remux extension: only items the user ignores (`true`) or does not
    /// ignore (`false`). `Filters=IsIgnored` is the same as `true`.
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub is_ignored: Option<bool>,
}

impl GetItemsQuery {
    /// The watchlist constraint, from `IsWatchlist=` or `Filters=IsWatchlist`.
    pub fn watchlist(&self) -> Option<bool> {
        self.is_watchlist
            .or_else(|| {
                self.filters
                    .as_deref()
                    .unwrap_or(&[])
                    .contains(&ItemFilter::IsWatchlist)
                    .then_some(true)
            })
    }

    /// The ignore constraint, from `IsIgnored=` or `Filters=IsIgnored`.
    pub fn ignored(&self) -> Option<bool> {
        self.is_ignored
            .or_else(|| {
                self.filters
                    .as_deref()
                    .unwrap_or(&[])
                    .contains(&ItemFilter::IsIgnored)
                    .then_some(true)
            })
    }

    /// The favorite constraint, from `IsFavorite=` or `Filters=IsFavorite`.
    pub fn favorite(&self) -> Option<bool> {
        self.is_favorite
            .or_else(|| {
                self.filters
                    .as_deref()
                    .unwrap_or(&[])
                    .contains(&ItemFilter::IsFavorite)
                    .then_some(true)
            })
    }

    /// The like constraint, from `Filters=Likes` (liked) or `Filters=Dislikes`
    /// (everything not liked, unrated items included, as in Jellyfin).
    pub fn liked(&self) -> Option<bool> {
        let filters = self
            .filters
            .as_deref()
            .unwrap_or(&[]);
        if filters.contains(&ItemFilter::Likes) {
            Some(true)
        } else if filters.contains(&ItemFilter::Dislikes) {
            Some(false)
        } else {
            None
        }
    }
}

impl GetItemsQuery {
    pub fn get_requested_item_types(&self) -> Vec<MediaType> {
        let mut requested: Vec<MediaType> = vec![
            MediaType::Movie,
            MediaType::Series,
            MediaType::Episode,
            MediaType::Audio,
            MediaType::MusicAlbum,
            MediaType::MusicArtist,
            MediaType::TvChannel,
            MediaType::TvProgram,
        ];

        if let Some(include_types) = &self.include_item_types {
            requested = include_types
                .iter()
                .filter(|t| {
                    matches!(
                        t,
                        MediaType::Movie
                            | MediaType::Series
                            | MediaType::Episode
                            | MediaType::Audio
                            | MediaType::MusicAlbum
                            | MediaType::MusicArtist
                            | MediaType::TvChannel
                            | MediaType::LiveTvChannel
                            | MediaType::TvProgram
                            | MediaType::LiveTvProgram
                            | MediaType::Program
                    )
                })
                .cloned()
                .collect();
        }

        if let Some(exclude_types) = &self.exclude_item_types {
            requested.retain(|t| !exclude_types.contains(t));
        }

        //if let Some(media_types) = &self.media_types {
        //    if media_types.iter().any(|mt| mt == "Video") {
        //        requested.retain(|t| t != &MediaType::Series);
        //    }
        //}

        requested
    }

    /// `None` when the client did not send Emby `AnyProviderIdEquals`.
    /// `Some` (possibly empty) when it did, so callers can return no rows
    /// instead of ignoring a malformed filter.
    pub fn any_provider_ids(&self) -> Option<AnyProviderIds> {
        self.any_provider_id_equals
            .as_ref()
            .map(|tokens| AnyProviderIds::parse(tokens))
    }
}

pub fn deserialize_query_bool_from_anything<'de, D>(d: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_bool_from_anything(d)
}

/// An optional id that a client may send as an empty string when it has none:
/// Jellyfin for Android sends `"MediaSourceId": ""` on every Play. Jellyfin
/// reads an empty id as unset, so an empty or blank value is `None` here too;
/// any other value must be a UUID. `#[query]` adds it to every `Option<Uuid>`.
pub fn deserialize_option_uuid_empty_as_none<'de, D>(
    d: D,
) -> Result<Option<Uuid>, D::Error>
where
    D: Deserializer<'de>,
{
    match Option::<String>::deserialize(d)? {
        Some(s)
            if !s
                .trim()
                .is_empty() =>
        {
            s.trim()
                .parse::<Uuid>()
                .map(Some)
                .map_err(serde::de::Error::custom)
        }
        _ => Ok(None),
    }
}

pub fn deserialize_option_bool_from_anything<'de, D>(
    d: D,
) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<serde_json::Value>::deserialize(d)?;
    match opt {
        None => Ok(None),
        Some(v) => deserialize_bool_from_anything(v)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

pub fn normalize_next_up_date_cutoff(
    cutoff: &str,
) -> std::result::Result<String, &'static str> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(cutoff) {
        return Ok(dt
            .naive_utc()
            .format("%F %T")
            .to_string());
    }

    if let Ok(dt) = NaiveDateTime::parse_from_str(cutoff, "%Y-%m-%d %H:%M:%S") {
        return Ok(dt
            .format("%F %T")
            .to_string());
    }

    if let Ok(date) = NaiveDate::parse_from_str(cutoff, "%Y-%m-%d") {
        return Ok(date
            .and_hms_opt(0, 0, 0)
            .expect("midnight is always valid")
            .format("%F %T")
            .to_string());
    }

    Err("nextUpDateCutoff must be RFC3339, YYYY-MM-DD, or YYYY-MM-DD HH:MM:SS")
}

fn deserialize_next_up_date_cutoff<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let cutoff = Option::<String>::deserialize(deserializer)?;
    cutoff
        .map(|cutoff| {
            normalize_next_up_date_cutoff(&cutoff).map_err(serde::de::Error::custom)
        })
        .transpose()
}

/// Generic helper: deserializes an optional comma-separated (or repeated) query-param
/// value into `Option<Vec<T>>` for any `T: FromStr`.
/// Deserialize a comma- or pipe-separated list into `Vec<T>`.
pub fn deserialize_separated_str<'de, D, T>(
    deserializer: D,
) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: FromStr,
    T::Err: std::fmt::Display,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Input {
        Single(String),
        Multiple(Vec<String>),
    }

    let input = Option::<Input>::deserialize(deserializer)?;
    let type_name = std::any::type_name::<T>();
    let split_one = |s: &str| {
        s.split([',', '|'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter_map(|s| match s.parse::<T>() {
                Ok(v) => Some(v),
                Err(e) => {
                    tracing::warn!(value = %s, error = %e, type_name, "parse failed, ignoring value");
                    None
                }
            })
            .collect::<Vec<T>>()
    };
    let values = match input {
        Some(Input::Single(s)) => split_one(&s),
        Some(Input::Multiple(ss)) => ss
            .iter()
            .flat_map(|s| split_one(s))
            .collect(),
        None => return Ok(None),
    };

    Ok(Some(values))
}

/// Deserializes a comma-separated string into `Option<Vec<T>>`.
/// An absent, empty, or `"*"` value maps to `None` (= no restriction / allow any).
fn deser_csv<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: FromStr,
    T::Err: std::fmt::Display,
{
    let s = Option::<String>::deserialize(deserializer)?;
    let s = match s.as_deref() {
        None | Some("") | Some("*") => return Ok(None),
        Some(s) => s,
    };
    let items: Vec<T> = s
        .split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty() && *e != "*")
        .filter_map(|e| match e.parse::<T>() {
            Ok(v) => Some(v),
            Err(err) => {
                tracing::warn!(value = %e, error = %err, "profile field parse failed, ignoring");
                None
            }
        })
        .collect();
    // An entirely-wildcard list (e.g. "*") degrades to no restriction.
    Ok(if items.is_empty() { None } else { Some(items) })
}

/// Mirrors `deser_csv` so `DeviceProfile` (and friends) round-trip through
/// our own JSON storage in the same comma-separated-string shape they were
/// deserialized from, instead of the default `Vec<T>` JSON array shape that
/// `deser_csv` cannot read back.
fn ser_csv<S, T>(items: &Option<Vec<T>>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
    T: std::fmt::Display,
{
    match items {
        None => serializer.serialize_none(),
        Some(items) => serializer.serialize_str(
            &items
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(","),
        ),
    }
}

fn deser_csv_video_containers<'de, D>(
    d: D,
) -> Result<Option<Vec<VideoContainer>>, D::Error>
where
    D: Deserializer<'de>,
{
    deser_csv(d)
}

fn deser_csv_audio_codecs<'de, D>(d: D) -> Result<Option<Vec<AudioCodec>>, D::Error>
where
    D: Deserializer<'de>,
{
    deser_csv(d)
}

fn deser_csv_video_codecs<'de, D>(d: D) -> Result<Option<Vec<VideoCodec>>, D::Error>
where
    D: Deserializer<'de>,
{
    deser_csv(d)
}

fn deser_csv_strings<'de, D>(d: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let s = Option::<String>::deserialize(d)?;
    Ok(match s.as_deref() {
        None | Some("") | Some("*") => None,
        Some(s) => {
            let items: Vec<String> = s
                .split(',')
                .map(str::trim)
                .filter(|e| !e.is_empty() && *e != "*")
                .map(str::to_owned)
                .collect();
            if items.is_empty() { None } else { Some(items) }
        }
    })
}

fn deser_opt_video_container<'de, D>(d: D) -> Result<Option<VideoContainer>, D::Error>
where
    D: Deserializer<'de>,
{
    let s = Option::<String>::deserialize(d)?;
    Ok(match s.as_deref() {
        None | Some("") | Some("*") => None,
        Some(s) => s
            .trim()
            .parse()
            .ok(),
    })
}

#[query]
#[derive(Default, Debug, Serialize)]
pub struct VideoStreamQuery {
    pub container: Option<String>,
    #[serde(alias = "static", alias = "Static")]
    pub static_: Option<bool>,
    pub params: Option<String>,
    pub tag: Option<String>,
    pub device_profile_id: Option<String>,
    pub play_session_id: Option<String>,
    pub segment_container: Option<String>,
    pub segment_length: Option<i64>,
    pub min_segments: Option<i64>,
    #[serde(alias = "mediaSourceId")]
    pub media_source_id: Option<Uuid>,
    pub device_id: Option<String>,
    pub audio_codec: Option<String>,
    pub video_codec: Option<String>,
    /// Sample-entry fourcc for an HEVC stream copy (`hvc1`/`hev1`), resolved
    /// from the client's DeviceProfile at PlaybackInfo time.
    pub video_codec_tag: Option<String>,
    pub video_bit_rate: Option<i64>,
    /// Remux puts this on the transcode URLs it hands out (`decision.rs`).
    pub max_streaming_bitrate: Option<i64>,
    pub audio_bit_rate: Option<i64>,
    pub audio_channels: Option<i64>,
    pub max_audio_channels: Option<i64>,
    pub audio_sample_rate: Option<i64>,
    pub max_audio_bit_depth: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub max_width: Option<i64>,
    pub max_height: Option<i64>,
    pub framerate: Option<f32>,
    pub max_framerate: Option<f32>,
    pub profile: Option<String>,
    pub level: Option<String>,
    pub subtitle_stream_index: Option<i64>,
    pub subtitle_method: Option<String>,
    pub subtitle_codec: Option<String>,
    pub start_time_ticks: Option<i64>,
    pub copy_timestamps: Option<bool>,
    pub transcode_reasons: Option<String>,
    pub require_avc: Option<bool>,
    pub de_interlace: Option<bool>,
    pub max_ref_frames: Option<i64>,
    pub max_video_bit_depth: Option<i64>,
    pub transcoding_max_audio_channels: Option<i64>,
    pub enable_auto_stream_copy: Option<bool>,
    pub allow_video_stream_copy: Option<bool>,
    pub allow_audio_stream_copy: Option<bool>,
    pub break_on_non_key_frames: Option<bool>,
    pub audio_stream_index: Option<i64>,
    pub video_stream_index: Option<i64>,
    pub context: Option<String>,
    #[serde(skip_deserializing, skip_serializing)]
    pub stream_options: Option<std::collections::HashMap<String, Option<String>>>,
    pub enable_audio_vbr_encoding: Option<bool>,
    pub always_burn_in_subtitle_when_transcoding: Option<bool>,
    pub live_stream_id: Option<String>,
}

#[skip_serializing_none]
#[derive(
    ::schemars::JsonSchema, Default, Debug, Serialize, Deserialize, Clone, PartialEq,
)]
#[serde(rename_all = "PascalCase", default)]
pub struct TranscodingProfile {
    #[serde(deserialize_with = "deser_opt_video_container")]
    pub container: Option<VideoContainer>,
    pub protocol: Option<TranscodingProtocol>,
    #[serde(
        deserialize_with = "deser_csv_video_codecs",
        serialize_with = "ser_csv"
    )]
    pub video_codec: Option<Vec<VideoCodec>>,
    #[serde(
        deserialize_with = "deser_csv_audio_codecs",
        serialize_with = "ser_csv"
    )]
    pub audio_codec: Option<Vec<AudioCodec>>,
    /// Channel cap for audio the server re-encodes for this profile. Clients
    /// send it as a string (`"6"`).
    #[serde(deserialize_with = "deserialize_option_number_from_string")]
    pub max_audio_channels: Option<i64>,
    #[serde(rename = "Type")]
    pub type_: Option<DlnaProfileType>,
}

#[skip_serializing_none]
#[derive(
    ::schemars::JsonSchema, Default, Debug, Serialize, Deserialize, Clone, PartialEq,
)]
#[serde(rename_all = "PascalCase", default)]
pub struct DeviceProfile {
    pub name: Option<String>,
    pub max_streaming_bitrate: Option<i64>,
    pub max_static_bitrate: Option<i64>,
    pub music_streaming_transcoding_bitrate: Option<i64>,
    pub max_static_music_bitrate: Option<i64>,
    pub direct_play_profiles: Vec<DirectPlayProfile>,
    pub transcoding_profiles: Vec<TranscodingProfile>,
    pub container_profiles: Vec<ContainerProfile>,
    pub codec_profiles: Vec<CodecProfile>,
    pub subtitle_profiles: Vec<SubtitleProfile>,
}

#[skip_serializing_none]
#[derive(
    ::schemars::JsonSchema, Default, Debug, Serialize, Deserialize, Clone, PartialEq,
)]
#[serde(rename_all = "PascalCase", default)]
pub struct DirectPlayProfile {
    #[serde(
        deserialize_with = "deser_csv_video_containers",
        serialize_with = "ser_csv"
    )]
    pub container: Option<Vec<VideoContainer>>,
    #[serde(
        deserialize_with = "deser_csv_audio_codecs",
        serialize_with = "ser_csv"
    )]
    pub audio_codec: Option<Vec<AudioCodec>>,
    #[serde(
        deserialize_with = "deser_csv_video_codecs",
        serialize_with = "ser_csv"
    )]
    pub video_codec: Option<Vec<VideoCodec>>,
    #[serde(rename = "Type")]
    pub type_: Option<DlnaProfileType>,
}

#[skip_serializing_none]
#[derive(
    ::schemars::JsonSchema, Default, Debug, Serialize, Deserialize, Clone, PartialEq,
)]
#[serde(rename_all = "PascalCase", default)]
pub struct ContainerProfile {
    #[serde(rename = "Type")]
    pub type_: Option<DlnaProfileType>,
    pub container: Option<String>,
    pub conditions: Vec<ProfileCondition>,
}

#[skip_serializing_none]
#[derive(
    ::schemars::JsonSchema, Default, Debug, Serialize, Deserialize, Clone, PartialEq,
)]
#[serde(rename_all = "PascalCase", default)]
pub struct CodecProfile {
    #[serde(rename = "Type")]
    pub type_: Option<CodecProfileType>,
    #[serde(deserialize_with = "deser_csv_strings", serialize_with = "ser_csv")]
    pub codec: Option<Vec<String>>,
    pub container: Option<String>,
    pub conditions: Vec<ProfileCondition>,
    pub apply_conditions: Vec<ProfileCondition>,
}

#[skip_serializing_none]
#[derive(
    ::schemars::JsonSchema, Default, Debug, Serialize, Deserialize, Clone, PartialEq,
)]
#[serde(rename_all = "PascalCase", default)]
pub struct SubtitleProfile {
    pub format: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional")]
    pub method: Option<SubtitleDeliveryMethod>,
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    strum_macros::EnumString,
    strum_macros::Display,
    strum_macros::EnumIter,
)]
#[strum(ascii_case_insensitive)]
pub enum ProfileConditionType {
    Equals,
    NotEquals,
    EqualsAny,
    LessThanEqual,
    GreaterThanEqual,
    #[strum(default, to_string = "{0}")]
    Other(String),
}

open_string_enum_schema!(
    ProfileConditionType,
    Other,
    "Profile condition operator (`Equals`, `NotEquals`, `EqualsAny`, `LessThanEqual`, `GreaterThanEqual`). Unrecognised values are passed through as-is."
);

impl Serialize for ProfileConditionType {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ProfileConditionType {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(value
            .parse()
            .unwrap_or_else(|_| Self::Other(value)))
    }
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    strum_macros::EnumString,
    strum_macros::Display,
    strum_macros::EnumIter,
)]
#[strum(ascii_case_insensitive)]
pub enum ProfileConditionProperty {
    VideoRangeType,
    VideoCodecTag,
    IsAnamorphic,
    IsInterlaced,
    #[strum(to_string = "IsAVC", serialize = "IsAVC", serialize = "IsAvc")]
    IsAvc,
    VideoBitDepth,
    /// Legacy alias accepted by some clients.
    BitDepth,
    RefFrames,
    NumAudioStreams,
    NumVideoStreams,
    VideoLevel,
    Level,
    VideoProfile,
    Profile,
    Height,
    Width,
    VideoFramerate,
    VideoRotation,
    Framerate,
    VideoBitrate,
    Bitrate,
    AudioBitrate,
    AudioProfile,
    AudioChannels,
    AudioSampleRate,
    AudioBitDepth,
    NumStreams,
    Has64BitOffsets,
    PacketLength,
    VideoTimestamp,
    IsSecondaryAudio,
    #[strum(default, to_string = "{0}")]
    Other(String),
}

open_string_enum_schema!(
    ProfileConditionProperty,
    Other,
    "Stream property a profile condition applies to (for example `VideoBitDepth`, `IsAVC`). Unrecognised values are passed through as-is."
);

impl Serialize for ProfileConditionProperty {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ProfileConditionProperty {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(value
            .parse()
            .unwrap_or_else(|_| Self::Other(value)))
    }
}

#[skip_serializing_none]
#[derive(
    ::schemars::JsonSchema, Default, Debug, Serialize, Deserialize, Clone, PartialEq,
)]
#[serde(rename_all = "PascalCase", default)]
pub struct ProfileCondition {
    pub condition: Option<ProfileConditionType>,
    pub property: Option<ProfileConditionProperty>,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_option_string_from_any"
    )]
    pub value: Option<String>,
    #[serde(rename = "IsRequired")]
    pub is_required: Option<bool>,
}

#[query]
#[derive(Default, Debug, Deserialize, Clone)]
#[serde(default)]
pub struct PlaybackInfoQuery {
    pub user_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    pub max_streaming_bitrate: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    pub start_time_ticks: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    pub audio_stream_index: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    pub subtitle_stream_index: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_option_number_from_string")]
    pub max_audio_channels: Option<i64>,
    pub media_source_id: Option<Uuid>,
    pub live_stream_id: Option<String>,
    pub auto_open_live_stream: Option<bool>,
    pub enable_direct_play: Option<bool>,
    pub enable_direct_stream: Option<bool>,
    pub enable_transcoding: Option<bool>,
    pub allow_video_stream_copy: Option<bool>,
    pub allow_audio_stream_copy: Option<bool>,
    pub always_burn_in_subtitle_when_transcoding: Option<bool>,
    pub device_profile: Option<DeviceProfile>,
}

#[query]
#[derive(Debug, Default, Serialize)]
pub struct ImageQuery {
    pub tag: Option<String>,
    /// Scale down to fit within box width, no upscale, maintain AR.
    pub fill_width: Option<u32>,
    /// Scale down to fit within box height, no upscale, maintain AR.
    pub fill_height: Option<u32>,
    /// Resize to exact width (maintains AR when height is omitted).
    pub width: Option<u32>,
    /// Resize to exact height (maintains AR when width is omitted).
    pub height: Option<u32>,
    /// Cap width; scale down if needed, maintain AR.
    pub max_width: Option<u32>,
    /// Cap height; scale down if needed, maintain AR.
    pub max_height: Option<u32>,
    /// JPEG quality 0–100 (server default 90).
    pub quality: Option<u8>,
    /// Gaussian blur sigma in pixels.
    pub blur: Option<u32>,
    /// Hex background color to composite behind transparent images.
    pub background_color: Option<String>,
    /// Output format: "jpg", "jpeg", "png". Defaults to jpeg.
    pub format: Option<String>,
}

#[dto]
pub struct BaseItemDtoQueryResult {
    #[serde(default)] // Always serialize, even if empty
    pub items: Vec<BaseItemDto>,

    // #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_index: u32,

    // #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_record_count: i64,
}

impl BaseItemDtoQueryResult {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn single(item: BaseItemDto) -> Self {
        Self {
            items: vec![item],
            total_record_count: 1,
            start_index: 0,
        }
    }
}

#[dto]
pub struct ThemeMediaResult {
    pub owner_id: String,
    #[serde(default)]
    pub items: Vec<BaseItemDto>,
    pub start_index: u32,
    pub total_record_count: i64,
}

#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[strum(ascii_case_insensitive)]
#[serde(rename_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum RecommendationType {
    #[default]
    SimilarToRecentlyPlayed,
    SimilarToLikedItem,
    HasDirectorFromRecentlyPlayed,
    HasActorFromRecentlyPlayed,
    HasLikedDirector,
    HasLikedActor,
}

#[dto]
pub struct RecommendationDto {
    pub category_id: Option<Uuid>,
    pub recommendation_type: RecommendationType,
    pub baseline_item_name: Option<String>,
    pub baseline_item_id: Option<Uuid>,
    #[serde(default)]
    pub items: Vec<BaseItemDto>,
}

#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    strum_macros::EnumString,
    strum_macros::EnumMessage,
    strum_macros::EnumDiscriminants,
)]
#[strum(serialize_all = "PascalCase")]
#[strum_discriminants(name(TranscodeReasonKind))]
#[strum_discriminants(
    derive(
        strum_macros::EnumString,
        strum_macros::EnumMessage,
        strum_macros::EnumIter
    ),
    strum(serialize_all = "PascalCase")
)]
pub enum TranscodeReason {
    ContainerNotSupported(String),
    VideoCodecNotSupported(String),
    AudioCodecNotSupported(String),
    SubtitleCodecNotSupported(String),
    VideoRangeTypeNotSupported(String),
    VideoCodecTagNotSupported(String),
    VideoProfileNotSupported(String),
    VideoBitDepthNotSupported(String),
    VideoLevelNotSupported(String),
    VideoResolutionNotSupported(String),
    VideoFramerateNotSupported(String),
    VideoRotationNotSupported(String),
    VideoBitrateNotSupported(String),
    RefFramesNotSupported(String),
    AnamorphicVideoNotSupported(String),
    InterlacedVideoNotSupported(String),
    AudioChannelsNotSupported(String),
    AudioProfileNotSupported(String),
    AudioSampleRateNotSupported(String),
    AudioBitDepthNotSupported(String),
    AudioBitrateNotSupported(String),
    SecondaryAudioNotSupported(String),
    StreamCountExceedsLimit(String),
    ContainerBitrateExceedsLimit,
}

impl TranscodeReason {
    pub fn name(&self) -> &'static str {
        strum::EnumMessage::get_serializations(self)[0]
    }

    pub fn kind(&self) -> TranscodeReasonKind {
        self.into()
    }

    pub fn is_audio(&self) -> bool {
        self.kind()
            .is_audio()
    }

    pub fn is_video(&self) -> bool {
        self.kind()
            .is_video()
    }
}

impl TranscodeReasonKind {
    pub const fn is_audio(self) -> bool {
        matches!(
            self,
            Self::AudioCodecNotSupported
                | Self::AudioChannelsNotSupported
                | Self::AudioProfileNotSupported
                | Self::AudioSampleRateNotSupported
                | Self::AudioBitDepthNotSupported
                | Self::AudioBitrateNotSupported
                | Self::SecondaryAudioNotSupported
        )
    }

    pub const fn is_video(self) -> bool {
        matches!(
            self,
            Self::VideoCodecNotSupported
                | Self::VideoRangeTypeNotSupported
                | Self::VideoProfileNotSupported
                | Self::VideoBitDepthNotSupported
                | Self::VideoLevelNotSupported
                | Self::VideoResolutionNotSupported
                | Self::VideoFramerateNotSupported
                | Self::VideoRotationNotSupported
                | Self::VideoBitrateNotSupported
                | Self::RefFramesNotSupported
                | Self::AnamorphicVideoNotSupported
                | Self::InterlacedVideoNotSupported
        )
    }
}

#[derive(Default, Clone, PartialEq, Eq)]
pub struct TranscodeReasons(pub Vec<TranscodeReason>);

/// On the wire this is an array of reason names (`["ContainerNotSupported"]`);
/// the payload carried by the variants is not serialised, so a derived schema
/// would describe the wrong shape.
impl ::schemars::JsonSchema for TranscodeReasons {
    fn schema_name() -> ::std::borrow::Cow<'static, str> {
        "TranscodeReasons".into()
    }

    fn json_schema(_: &mut ::schemars::SchemaGenerator) -> ::schemars::Schema {
        use ::strum::IntoEnumIterator as _;
        let names: Vec<&'static str> = TranscodeReasonKind::iter()
            .map(|kind| ::strum::EnumMessage::get_serializations(&kind)[0])
            .collect();
        ::schemars::json_schema!({
            "type": "array",
            "items": { "type": "string", "enum": names },
        })
    }
}

impl<'de> serde::Deserialize<'de> for TranscodeReasons {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let names = Vec::<String>::deserialize(d)?;
        Ok(Self::from_query_value(&names.join(",")))
    }
}

impl std::fmt::Debug for TranscodeReasons {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

impl serde::Serialize for TranscodeReasons {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = s.serialize_seq(Some(
            self.0
                .len(),
        ))?;
        for r in &self.0 {
            seq.serialize_element(r.name())?;
        }
        seq.end()
    }
}

impl TranscodeReasons {
    pub fn insert(&mut self, reason: TranscodeReason) {
        if !self.contains(&reason) {
            self.0
                .push(reason);
        }
    }

    pub fn contains(&self, reason: &TranscodeReason) -> bool {
        let d = std::mem::discriminant(reason);
        self.0
            .iter()
            .any(|r| std::mem::discriminant(r) == d)
    }

    pub fn is_empty(&self) -> bool {
        self.0
            .is_empty()
    }

    pub fn to_query_value(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        Some(
            self.0
                .iter()
                .map(|r| r.name())
                .collect::<Vec<_>>()
                .join(","),
        )
    }

    pub fn from_query_value(s: &str) -> Self {
        let mut out = Self::default();
        for part in s.split(',') {
            if let Ok(reason) = part
                .trim()
                .parse::<TranscodeReason>()
            {
                out.insert(reason);
            }
        }
        out
    }
}

#[dto]
pub struct TranscodingInfo {
    pub audio_codec: Option<String>,
    pub video_codec: Option<String>,
    pub container: Option<String>,
    pub is_video_direct: bool,
    pub is_audio_direct: bool,
    pub bitrate: Option<i64>,
    pub framerate: Option<f32>,
    pub completion_percentage: Option<f64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub audio_channels: Option<i32>,
    pub hardware_acceleration_type: Option<String>,
    pub transcode_reasons: TranscodeReasons,
}

#[dto]
pub struct MediaSourceInfo {
    pub analyze_duration_ms: Option<i64>,
    pub bitrate: Option<i64>,
    pub buffer_ms: Option<i64>,
    pub container: Option<VideoContainer>,
    pub default_audio_stream_index: Option<i64>,
    pub default_subtitle_stream_index: Option<i64>,
    pub e_tag: Uuid,
    pub encoder_path: Option<String>,
    //  pub encoder_protocol: Option<MediaProtocol>,
    pub fallback_max_streaming_bitrate: Option<i64>,
    pub formats: Option<Vec<String>>,
    #[default(false)]
    pub gen_pts_input: bool,
    #[default(false)]
    pub has_segments: bool,
    pub id: Uuid,
    #[default(false)]
    pub ignore_dts: bool,
    #[default(false)]
    pub ignore_index: bool,
    #[default(false)]
    pub is_infinite_stream: bool,
    #[default(false)]
    pub is_remote: bool,
    //pub iso_type: Option<IsoType>,
    pub live_stream_id: Option<String>,
    /// Files attached to the container (MKV fonts for ASS/SSA subtitles).
    /// jellyfin-web loads the font ones into its libass renderer. `None` in a
    /// stored probe means they were never read (a RemuxDB record, or a probe
    /// from before they were recorded); `Some([])` means the file has none.
    pub media_attachments: Option<Vec<MediaAttachment>>,
    #[default(vec![])]
    pub media_streams: Vec<MediaStream>,
    pub name: Option<String>,
    pub open_token: Option<String>,
    pub path: Option<String>,
    pub protocol: MediaProtocol,
    #[default(false)]
    pub read_at_native_framerate: bool,
    pub required_http_headers: Option<HashMap<String, String>>,
    #[default(false)]
    pub requires_closing: bool,
    #[default(false)]
    pub requires_looping: bool,
    #[default(false)]
    pub requires_opening: bool,
    pub run_time_ticks: Option<i64>,
    pub size: Option<i64>,
    #[default(true)]
    pub supports_direct_play: bool,
    #[default(true)]
    pub supports_direct_stream: bool,
    pub supports_external_stream: Option<bool>,
    #[default(true)]
    pub supports_probing: bool,
    #[default(true)]
    pub supports_transcoding: bool,
    //  pub timestamp: Option<TransportStreamTimestamp>,
    pub transcoding_container: Option<String>,
    #[default("http".to_string())]
    pub transcoding_sub_protocol: String,
    pub transcoding_url: Option<String>,
    pub type_: MediaSourceType,
    #[default(false)]
    pub use_most_compatible_transcoding_profile: bool,
    //  pub video3_d_format: Option<Video3DFormat>,
    pub video_type: VideoType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segments: Option<MediaSegments>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remux: Option<MediaSourceRemuxInfo>,
    #[serde(default, skip_serializing_if = "TranscodeReasons::is_empty")]
    pub transcoding_reasons: TranscodeReasons,
}

/// What the user last chose for subtitles: none at all, or a language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RememberedSubtitle {
    Off,
    Language(String),
}

impl RememberedSubtitle {
    const OFF: &'static str = "off";

    /// The stored form: `off`, or a two-letter language code.
    pub fn parse(stored: &str) -> Option<Self> {
        let stored = stored.trim();
        if stored.eq_ignore_ascii_case(Self::OFF) {
            Some(Self::Off)
        } else {
            lang_to_two_letter(stored).map(Self::Language)
        }
    }

    pub fn as_stored(&self) -> &str {
        match self {
            Self::Off => Self::OFF,
            Self::Language(lang) => lang,
        }
    }
}

/// The languages a user last chose, as two-letter codes. Looked up per play
/// rather than per file, so the choice follows the user across releases and
/// titles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RememberedLanguages {
    pub audio: Option<String>,
    pub subtitle: Option<RememberedSubtitle>,
    /// The media source the remembered track *indexes* were saved on. An
    /// index only means something in that file: another release of the same
    /// title can carry a different language at the same position. `None`
    /// puts no limit on the indexes.
    pub indexes_source: Option<Uuid>,
}

/// Normalize a language tag (two-letter code, three-letter ISO 639-3 code, or
/// full name) to its two-letter ISO 639-1 form. Returns `None` when the tag
/// cannot be mapped or is empty.
pub fn lang_to_two_letter(lang: &str) -> Option<String> {
    use std::str::FromStr;
    let lang = lang
        .trim()
        .to_lowercase();
    if lang.is_empty() {
        return None;
    }
    if lang.len() == 2 {
        return Some(lang);
    }
    if let Some(language) = rust_iso639::from_code_2b(&lang) {
        if !language
            .code
            .is_empty()
        {
            return Some(
                language
                    .code
                    .to_string(),
            );
        }
    }
    isolang::Language::from_639_3(&lang)
        .or_else(|| isolang::Language::from_str(&lang).ok())
        .or_else(|| isolang::Language::from_name_lowercase(&lang))
        .and_then(|l| l.to_639_1())
        .map(|s| s.to_string())
}

/// A language preference counts as "set" only when it holds a non-empty value.
/// Jellyfin clients serialize unset preferences as `""` (empty string), which
/// must be treated the same as `null`: the preference is unset, so the server's
/// global metadata-language fallback may fire.
/// The subtitle languages a user prefers, as two-letter codes: their own
/// preference, else the server's metadata language. Empty means any language.
fn preferred_subtitle_languages(
    user: &UserConfiguration,
    server_metadata_language: Option<&str>,
) -> Vec<String> {
    let preference = if lang_pref_set(&user.subtitle_language_preference) {
        user.subtitle_language_preference
            .as_deref()
    } else {
        server_metadata_language
    };
    preference
        .and_then(lang_to_two_letter)
        .into_iter()
        .collect()
}

pub fn lang_pref_set(pref: &Option<String>) -> bool {
    pref.as_deref()
        .is_some_and(|s| {
            !s.trim()
                .is_empty()
        })
}

impl MediaSourceInfo {
    /// The container's default audio stream: the first stream flagged `default`
    /// in the container, or `None` when nothing is flagged.
    pub fn default_audio_stream(&self) -> Option<&MediaStream> {
        self.media_streams
            .iter()
            .find(|s| matches!(s.type_, MediaStreamType::Audio) && s.is_default)
    }

    /// The container's default subtitle stream: the first stream flagged
    /// `default` in the container, or `None` when nothing is flagged.
    pub fn default_subtitle_stream(&self) -> Option<&MediaStream> {
        self.media_streams
            .iter()
            .find(|s| matches!(s.type_, MediaStreamType::Subtitle) && s.is_default)
    }

    fn stream_exists(&self, index: i64, kind: MediaStreamType) -> bool {
        self.media_streams
            .iter()
            .any(|s| s.index == index && s.type_ == kind)
    }

    /// Among subtitle streams matching `target`'s two-letter language, prefer
    /// a text-format one (SRT/ASS/VTT/...) over an image-format one
    /// (PGS/VobSub/DVDSub) — text works almost everywhere with no burn-in or
    /// OCR needed, so a release with both an image and a text track in the
    /// same language should default to the text one.
    fn audio_stream_for_language(&self, target: &str) -> Option<&MediaStream> {
        self.media_streams
            .iter()
            .find(|s| {
                matches!(s.type_, MediaStreamType::Audio)
                    && s.language
                        .as_deref()
                        .and_then(lang_to_two_letter)
                        .as_deref()
                        == Some(target)
            })
    }

    fn best_subtitle_for_language(&self, target: &str) -> Option<&MediaStream> {
        let matches_lang = |s: &&MediaStream| {
            matches!(s.type_, MediaStreamType::Subtitle)
                && !s.skip_default_selection
                && s.language
                    .as_deref()
                    .and_then(lang_to_two_letter)
                    .as_deref()
                    == Some(target)
        };
        // The file's own tracks before addon subtitles (as in
        // `subtitle_for_mode`, so a second pass with addon subtitles appended
        // keeps the choice the playback plan was built on), then full
        // subtitles before a forced-only track, text before image, then the
        // file's own order.
        self.media_streams
            .iter()
            .filter(matches_lang)
            .enumerate()
            .min_by_key(|(position, s)| {
                (
                    s.from_addon,
                    s.is_forced,
                    !s.is_text_subtitle_stream(),
                    *position,
                )
            })
            .map(|(_, s)| s)
    }

    /// Resolve `default_audio_stream_index` and `default_subtitle_stream_index`
    /// for this source from the user's configuration, the request context and
    /// the container facts on the source itself. These two fields are purely
    /// API-layer values — they are never persisted; this method derives them
    /// per request.
    ///
    /// Audio precedence when `play_default_audio_track` is true:
    ///   client-requested → remembered → original-language (from TMDB metadata) →
    ///   container embedded default → first audio track.
    /// Audio precedence when `play_default_audio_track` is false:
    ///   client-requested → remembered → audio_language_preference →
    ///   container embedded default → first audio track.
    /// Subtitle precedence (independent of `play_default_audio_track`):
    ///   client-requested → remembered (not in mode "None") → the user's
    ///   subtitle mode over their preferred languages (their preference, else
    ///   the server metadata language), as Jellyfin's
    ///   `GetDefaultSubtitleStreamIndex`.
    /// Per-stream `is_default` flags are container metadata and are never modified.
    pub fn resolve_default_streams(
        &mut self,
        user: &UserConfiguration,
        server_metadata_language: Option<&str>,
        original_language: Option<&str>,
        requested_audio: Option<i64>,
        requested_subtitle: Option<i64>,
        remembered_audio: Option<i64>,
        remembered_subtitle: Option<i64>,
    ) {
        self.resolve_default_streams_remembering(
            user,
            server_metadata_language,
            original_language,
            requested_audio,
            requested_subtitle,
            remembered_audio,
            remembered_subtitle,
            &RememberedLanguages::default(),
        );
    }

    /// [`Self::resolve_default_streams`] that also knows the languages the user
    /// last chose. A remembered language beats a remembered index (an index
    /// only means something in the file it was saved for) and is looked for in
    /// this source's own tracks; one this source lacks is skipped. Remembered
    /// indexes saved on another source (see
    /// [`RememberedLanguages::indexes_source`]) are ignored.
    pub fn resolve_default_streams_remembering(
        &mut self,
        user: &UserConfiguration,
        server_metadata_language: Option<&str>,
        original_language: Option<&str>,
        requested_audio: Option<i64>,
        requested_subtitle: Option<i64>,
        remembered_audio: Option<i64>,
        remembered_subtitle: Option<i64>,
        languages: &RememberedLanguages,
    ) {
        // An index saved on another release of this title would pick whatever
        // that position holds here, often another language.
        let indexes_apply = languages
            .indexes_source
            .is_none_or(|source| source == self.id);
        let remembered_audio = remembered_audio.filter(|_| indexes_apply);
        let remembered_subtitle = remembered_subtitle.filter(|_| indexes_apply);

        // -1 is Jellyfin's sentinel for "not set"; treat it the same as None.
        let client_wants_audio = requested_audio
            .map(|x| x >= 0)
            .unwrap_or(false);
        let client_wants_subtitle = requested_subtitle
            .map(|x| x >= 0)
            .unwrap_or(false);

        // Track which layers have already pinned a stream. The container default
        // does NOT count: language preferences and the server metadata-language
        // fallback override it, matching Jellyfin's behaviour.
        let mut audio_decided = false;
        let mut subtitle_decided = false;
        // The user last watched without subtitles: no subtitle mode turns them
        // back on.

        // --- client explicit selection wins ---
        if client_wants_audio {
            if let Some(idx) = requested_audio {
                if self.stream_exists(idx, MediaStreamType::Audio) {
                    self.default_audio_stream_index = Some(idx);
                    audio_decided = true;
                }
            }
        }
        if client_wants_subtitle {
            if let Some(idx) = requested_subtitle {
                if self.stream_exists(idx, MediaStreamType::Subtitle) {
                    self.default_subtitle_stream_index = Some(idx);
                    subtitle_decided = true;
                }
            }
        }

        // --- remembered languages ---
        if !client_wants_audio && user.remember_audio_selections {
            if let Some(stream) = languages
                .audio
                .as_deref()
                .and_then(|lang| self.audio_stream_for_language(lang))
            {
                self.default_audio_stream_index = Some(stream.index);
                audio_decided = true;
            }
        }
        // Subtitle mode "None" turns remembered subtitles off too, as in
        // Jellyfin's `SetDefaultSubtitleStreamIndex`.
        let remember_subtitles = user.remember_subtitle_selections
            && user.subtitle_mode != SubtitleMode::None;
        if !client_wants_subtitle && remember_subtitles {
            match &languages.subtitle {
                Some(RememberedSubtitle::Off) => {
                    self.default_subtitle_stream_index = None;
                    subtitle_decided = true;
                }
                Some(RememberedSubtitle::Language(lang)) => {
                    if let Some(stream) = self.best_subtitle_for_language(lang) {
                        self.default_subtitle_stream_index = Some(stream.index);
                        subtitle_decided = true;
                    }
                }
                None => {}
            }
        }

        // --- remembered selections ---
        // A remembered language that this release lacks must not fall back to
        // an index: the index belongs to another release and would pick an
        // unrelated language. It only serves rows saved before languages were.
        if !client_wants_audio
            && !audio_decided
            && languages
                .audio
                .is_none()
            && user.remember_audio_selections
        {
            if let Some(idx) = remembered_audio {
                if self.stream_exists(idx, MediaStreamType::Audio) {
                    self.default_audio_stream_index = Some(idx);
                    audio_decided = true;
                }
            }
        }
        if !client_wants_subtitle
            && !subtitle_decided
            && languages
                .subtitle
                .is_none()
            && remember_subtitles
        {
            if let Some(idx) = remembered_subtitle {
                // A saved index may now name a subtitle for another episode
                // (addon results change); only an explicit request picks one.
                let selectable = self
                    .media_streams
                    .iter()
                    .any(|s| {
                        s.index == idx
                            && matches!(s.type_, MediaStreamType::Subtitle)
                            && !s.skip_default_selection
                    });
                if selectable {
                    self.default_subtitle_stream_index = Some(idx);
                    subtitle_decided = true;
                }
            }
        }

        // --- audio track selection ---
        if !audio_decided {
            if user.play_default_audio_track {
                // Trust our DB metadata over the container's embedded default
                // flag: find the first audio stream whose language matches the
                // title's original language, then fall back to the container
                // embedded default when no match is found.
                if let Some(lang) = original_language {
                    if let Some(target) = lang_to_two_letter(lang) {
                        if let Some(stream) = self
                            .media_streams
                            .iter()
                            .find(|s| {
                                matches!(s.type_, MediaStreamType::Audio)
                                    && s.language
                                        .as_deref()
                                        .and_then(lang_to_two_letter)
                                        .as_deref()
                                        == Some(target.as_str())
                            })
                        {
                            self.default_audio_stream_index = Some(stream.index);
                        }
                    }
                }
            } else if lang_pref_set(&user.audio_language_preference) {
                if let Some(ref pref) = user.audio_language_preference {
                    let pref_two = lang_to_two_letter(pref);
                    if let Some(ref target) = pref_two {
                        if let Some(stream) = self
                            .media_streams
                            .iter()
                            .find(|s| {
                                matches!(s.type_, MediaStreamType::Audio)
                                    && s.language
                                        .as_deref()
                                        .and_then(lang_to_two_letter)
                                        .as_deref()
                                        == Some(target.as_str())
                            })
                        {
                            self.default_audio_stream_index = Some(stream.index);
                        }
                    }
                }
            }
        }

        // --- container default, then the first audio track ---
        // A stream flagged `default` in the container comes first. Without
        // one (MPEG-TS, so every live channel, never flags a track), the
        // first audio track is the default, as in Jellyfin's
        // `MediaStreamSelector.GetDefaultAudioStreamIndex`: clients such as
        // Moonfin on Roku otherwise guess a track and can play silence. A
        // filename guess gets no default: its tracks are not the file's.
        if self
            .default_audio_stream_index
            .is_none()
        {
            if let Some(s) = self.default_audio_stream() {
                self.default_audio_stream_index = Some(s.index);
            } else if !self.is_filename_guess() {
                self.default_audio_stream_index = self
                    .media_streams
                    .iter()
                    .find(|s| matches!(s.type_, MediaStreamType::Audio))
                    .map(|s| s.index);
            }
        }
        // --- subtitle mode ---
        // Jellyfin's `MediaStreamSelector.GetDefaultSubtitleStreamIndex`: a
        // choice already made ("off" included) stands, everything else is the
        // user's subtitle mode over their preferred languages.
        if !subtitle_decided {
            let preferred =
                preferred_subtitle_languages(user, server_metadata_language);
            let audio_language = self
                .default_audio_stream_index
                .and_then(|idx| {
                    self.media_streams
                        .iter()
                        .find(|s| {
                            s.index == idx && matches!(s.type_, MediaStreamType::Audio)
                        })
                })
                .and_then(|s| {
                    s.language
                        .as_deref()
                })
                .and_then(lang_to_two_letter);
            self.default_subtitle_stream_index = self.subtitle_for_mode(
                &user.subtitle_mode,
                &preferred,
                audio_language.as_deref(),
            );
        }
    }

    /// The subtitle Jellyfin's `GetDefaultSubtitleStreamIndex` picks for
    /// `mode`. Streams are ordered as Jellyfin does (a file next to the video
    /// first, then the file's default flag, then the preferred languages),
    /// except that addon subtitles ([`MediaStream::from_addon`]) come after the
    /// file's own tracks: those are always in sync. Addon subtitles still
    /// count as external, so "Default" mode turns one on when the file has no
    /// default or forced track. Equal streams keep their order, so the addon
    /// ranking (release match, then the addon's own order) holds.
    /// Streams marked [`MediaStream::skip_default_selection`] are never picked.
    fn subtitle_for_mode(
        &self,
        mode: &SubtitleMode,
        preferred: &[String],
        audio_language: Option<&str>,
    ) -> Option<i64> {
        let language = |s: &MediaStream| {
            s.language
                .as_deref()
                .and_then(lang_to_two_letter)
        };
        let undefined = |s: &MediaStream| {
            s.language
                .as_deref()
                .is_none_or(|l| {
                    l.is_empty()
                        || ["und", "unknown", "undetermined", "mul", "zxx"]
                            .iter()
                            .any(|u| l.eq_ignore_ascii_case(u))
                })
        };
        // An empty preference list means any language, as in Jellyfin.
        let matches_preferred = |s: &MediaStream| {
            preferred.is_empty()
                || language(s).is_some_and(|l| {
                    preferred
                        .iter()
                        .any(|p| *p == l)
                })
        };
        let rank = |s: &MediaStream| {
            language(s)
                .and_then(|l| {
                    preferred
                        .iter()
                        .position(|p| *p == l)
                })
                .unwrap_or(usize::MAX)
        };
        let mut sorted: Vec<&MediaStream> = self
            .media_streams
            .iter()
            .filter(|s| {
                matches!(s.type_, MediaStreamType::Subtitle)
                    && !s.skip_default_selection
            })
            .collect();
        sorted.sort_by_key(|s| {
            (
                s.from_addon,
                !s.is_external,
                !s.is_default,
                !(!s.is_forced && matches_preferred(s)),
                !(s.is_forced && matches_preferred(s)),
                rank(s),
                !(s.is_forced && undefined(s)),
                !s.is_forced,
                // Not in Jellyfin: text before image, which needs no burn-in.
                !s.is_text_subtitle_stream(),
            )
        });
        let only_forced = || {
            sorted
                .iter()
                .filter(|s| s.is_forced && (matches_preferred(s) || undefined(s)))
                .min_by_key(|s| (!matches_preferred(s), !undefined(s)))
                .copied()
        };
        let stream = match mode {
            SubtitleMode::None => None,
            SubtitleMode::Default => sorted
                .iter()
                .find(|s| s.is_external || s.is_default || s.is_forced)
                .copied(),
            SubtitleMode::Smart => {
                if audio_language.is_some_and(|a| {
                    preferred
                        .iter()
                        .any(|p| p == a)
                }) {
                    only_forced()
                } else {
                    sorted
                        .iter()
                        .find(|s| matches_preferred(s))
                        .copied()
                }
            }
            SubtitleMode::Always => sorted
                .iter()
                .find(|s| !s.is_forced && matches_preferred(s))
                .copied()
                .or_else(only_forced),
            SubtitleMode::OnlyForced => only_forced(),
        };
        stream.map(|s| s.index)
    }
}

/// Where a `MediaSourceInfo`'s `media_streams`/container/bitrate facts came
/// from. `Ffprobe` and `RemuxDb` are measured/matched and trustworthy —
/// consumers may treat them as a completed probe. `FilenameGuess` is a
/// best-effort parse of the release filename and must never count as a
/// completed probe: it must not block a real ffprobe attempt or a RemuxDB
/// lookup, and must never be used for playback/transcode decisions.
/// `Container` is a measured length only, read from the file's own header as
/// it was relayed; every other fact is what it was before (a filename guess,
/// or nothing), so like `FilenameGuess` it is never a completed probe.
#[derive(
    ::schemars::JsonSchema, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ProbeOrigin {
    Ffprobe,
    RemuxDb,
    FilenameGuess,
    Container,
    /// A live HLS master playlist ffmpeg refuses by mistake, so the client
    /// plays the provider's playlist itself: nothing is known about its
    /// tracks. Temporary, until ffmpeg reads these playlists again
    /// (https://github.com/FFmpeg/FFmpeg/commit/8191fa0b8c).
    Passthrough,
    /// An origin this build doesn't know, from a newer server or one that
    /// dropped it, so the source still deserializes.
    #[serde(other)]
    Other,
}

#[dto]
pub struct MediaSourceRemuxInfo {
    pub provider_info: Option<serde_json::Value>,
    pub source: Option<ProbeOrigin>,
}

impl MediaSourceInfo {
    /// True when this source's facts are a filename guess, not a completed
    /// probe, also when only its length was since read from its header
    /// (`ProbeOrigin::Container`). Callers deciding whether to skip a real
    /// probe/RemuxDB lookup must check this — `video_stream().is_some()`
    /// alone is not enough.
    pub fn is_filename_guess(&self) -> bool {
        matches!(
            self.remux
                .as_ref()
                .and_then(|r| r.source),
            Some(ProbeOrigin::FilenameGuess | ProbeOrigin::Container)
        )
    }

    /// True when the client plays this source's playlist itself, unprobed
    /// (see [`ProbeOrigin::Passthrough`]).
    pub fn is_passthrough(&self) -> bool {
        matches!(
            self.remux
                .as_ref()
                .and_then(|r| r.source),
            Some(ProbeOrigin::Passthrough)
        )
    }

    pub fn video_stream(&self) -> Option<&MediaStream> {
        self.media_streams
            .iter()
            .find(|s| matches!(s.type_, MediaStreamType::Video))
    }

    pub fn audio_stream(&self) -> Option<&MediaStream> {
        self.media_streams
            .iter()
            .find(|s| matches!(s.type_, MediaStreamType::Audio))
    }

    pub fn subtitle_stream(&self) -> Option<&MediaStream> {
        self.media_streams
            .iter()
            .find(|s| matches!(s.type_, MediaStreamType::Subtitle))
    }

    /// Returns the video stream's bitrate, falling back to container total minus
    /// summed non-video bitrates when the stream-level value is absent (mirrors
    /// Jellyfin's bitrate estimation — requires all audio bitrates to be known).
    pub fn video_bitrate(&self) -> Option<i64> {
        if let Some(br) = self
            .video_stream()
            .and_then(|s| s.bit_rate)
        {
            return Some(br);
        }
        let total = self.bitrate?;
        let non_video: Vec<&MediaStream> = self
            .media_streams
            .iter()
            .filter(|s| !matches!(s.type_, MediaStreamType::Video) && !s.is_external)
            .collect();
        let all_audio_known = non_video
            .iter()
            .filter(|s| matches!(s.type_, MediaStreamType::Audio))
            .all(|s| {
                s.bit_rate
                    .is_some()
            });
        if !all_audio_known {
            return Some(total);
        }
        let other_sum: i64 = non_video
            .iter()
            .map(|s| {
                s.bit_rate
                    .unwrap_or(0)
            })
            .sum();
        let estimated = total - other_sum;
        Some(if estimated > 0 { estimated } else { total })
    }
}

#[derive(::schemars::JsonSchema, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum PlaybackErrorCode {
    NotAllowed,
    NoCompatibleStream,
    RateLimitExceeded,
}

#[dto]
pub struct PlaybackInfoResponse {
    pub error_code: Option<PlaybackErrorCode>,
    pub media_sources: Vec<MediaSourceInfo>,
    pub play_session_id: Option<String>,
}

#[dto]
pub struct QueryFiltersLegacy {
    pub genres: Option<Vec<String>>,
    pub official_ratings: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
    pub years: Option<Vec<i64>>,
}

#[derive(Default, Deserialize, Serialize, Clone, Debug)]
#[serde(rename_all = "PascalCase")]
pub struct MetadataEditorInfo {
    pub parental_rating_options: Vec<ParentalRating>,
    pub countries: Vec<CountryInfo>,
    pub cultures: Vec<CultureDto>,
    pub external_id_infos: Vec<ExternalIdInfo>,
    pub content_type: Option<String>,
    pub content_type_options: Vec<String>,
}

#[dto]
pub struct UserConfiguration {
    pub audio_language_preference: Option<String>,
    #[default(true)]
    pub play_default_audio_track: bool,
    pub subtitle_language_preference: Option<String>,
    pub display_missing_episodes: bool,
    #[serde(default)]
    pub grouped_folders: Vec<String>,
    #[default(SubtitleMode::Default)]
    #[serde(default, deserialize_with = "deserialize_optional_with_default")]
    pub subtitle_mode: SubtitleMode,
    pub display_collections_view: bool,
    pub enable_local_password: bool,
    #[serde(default)]
    pub ordered_views: Vec<String>,
    #[serde(default)]
    pub latest_items_excludes: Vec<String>,
    #[serde(default)]
    pub my_media_excludes: Vec<String>,
    #[default(true)]
    pub hide_played_in_latest: bool,
    #[default(true)]
    pub remember_audio_selections: bool,
    #[default(true)]
    pub remember_subtitle_selections: bool,
    #[default(true)]
    pub enable_next_episode_auto_play: bool,
    pub cast_receiver_id: Option<String>,
    #[serde(rename = "remux")]
    pub remux: Option<UserConfigurationRemux>,
}

#[serde_with::skip_serializing_none]
#[derive(
    ::schemars::JsonSchema,
    Debug,
    Clone,
    PartialEq,
    serde::Serialize,
    serde::Deserialize,
    Default,
)]
pub struct UserConfigurationRemux {
    /// Language for titles, descriptions and genre names. Unset (or empty)
    /// means the server's `preferred_metadata_language`.
    #[serde(default, deserialize_with = "MetadataLanguage::deserialize_optional")]
    pub metadata_language: Option<MetadataLanguage>,
}

impl UserConfiguration {
    /// Carry over the stored `remux` extension when an incoming config
    /// omits it, as Jellyfin clients' settings saves do.
    pub fn keep_remux_extension_from(&mut self, stored: Option<&UserConfiguration>) {
        if self
            .remux
            .is_none()
        {
            self.remux = stored.and_then(|s| {
                s.remux
                    .clone()
            });
        }
    }

    /// The metadata language this user reads in, when it differs from the
    /// server default.
    pub fn metadata_language_override(
        &self,
        server_metadata_language: Option<&str>,
    ) -> Option<MetadataLanguage> {
        let user = self
            .remux
            .as_ref()?
            .metadata_language
            .clone()?;
        let server: Option<MetadataLanguage> = server_metadata_language.and_then(|s| {
            s.parse()
                .ok()
        });
        (!server.is_some_and(|s| user.is_covered_by(&s))).then_some(user)
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DisplayPreferencesDto {
    pub id: Option<String>,
    pub view_type: Option<String>,
    pub sort_by: Option<String>,
    pub index_by: Option<String>,
    pub remember_indexing: bool,
    pub primary_image_height: i64,
    pub primary_image_width: i64,
    #[serde(default)]
    pub custom_prefs: HashMap<String, Option<String>>,
    #[serde(default, deserialize_with = "deserialize_optional_with_default")]
    pub scroll_direction: ScrollDirection,
    pub show_backdrop: bool,
    pub remember_sorting: bool,
    #[serde(default, deserialize_with = "deserialize_optional_with_default")]
    pub sort_order: SortOrder,
    pub show_sidebar: bool,
    pub client: Option<String>,
}

#[derive(
    Default,
    strum_macros::EnumString,
    strum_macros::Display,
    Debug,
    Clone,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "PascalCase")]
#[strum(serialize_all = "PascalCase")]
pub enum ScrollDirection {
    Horizontal,
    #[default]
    Vertical,
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::EnumString,
    strum_macros::Display,
)]
#[serde(rename_all = "PascalCase")]
#[strum(serialize_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum PlayMethod {
    Transcode,
    DirectStream,
    DirectPlay,
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::EnumString,
    strum_macros::Display,
)]
#[serde(rename_all = "PascalCase")]
#[strum(serialize_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum RepeatMode {
    RepeatNone,
    RepeatAll,
    RepeatOne,
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::EnumString,
    strum_macros::Display,
)]
#[serde(rename_all = "PascalCase")]
#[strum(serialize_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum SubtitleDeliveryMethod {
    Encode,
    Embed,
    External,
    Hls,
    Drop,
}

#[derive(
    Debug,
    Clone,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::EnumString,
    strum_macros::Display,
)]
#[serde(rename_all = "PascalCase")]
#[strum(serialize_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum SubtitleMode {
    #[default]
    Default,
    Always,
    OnlyForced,
    None,
    Smart,
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase", ascii_case_insensitive)]
pub enum ImageType {
    Primary,
    Backdrop,
    Logo,
    #[strum(serialize = "logo")]
    LogoImageAspectRatio,
    Thumb,
}

/// Jellyfin renders user ids without dashes.
fn serialize_uuid_simple<S: serde::Serializer>(
    id: &Uuid,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&id.simple())
}

#[skip_serializing_none]
#[derive(::schemars::JsonSchema, Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub struct UserDto {
    pub configuration: Option<UserConfiguration>,
    pub enable_auto_login: Option<bool>,
    pub has_configured_easy_password: bool,
    pub has_configured_password: bool,
    pub has_password: bool,
    #[serde(serialize_with = "serialize_uuid_simple")]
    pub id: Uuid,
    pub last_activity_date: Option<DateTime<Utc>>,
    pub last_login_date: Option<DateTime<Utc>>,
    pub name: String,
    pub policy: UserPolicy,
    pub primary_image_aspect_ratio: Option<f64>,
    pub primary_image_tag: Option<String>,
    pub server_id: String,
    pub server_name: Option<String>,
}

impl Default for UserDto {
    fn default() -> Self {
        Self {
            configuration: Some(UserConfiguration::default()),
            enable_auto_login: Some(false),
            has_configured_easy_password: false,
            has_configured_password: true,
            has_password: true,
            id: Uuid::new_v4(),
            last_activity_date: None,
            last_login_date: None,
            name: "default".to_string(),
            policy: UserPolicy::default(),
            primary_image_aspect_ratio: None,
            primary_image_tag: None,
            server_id: "remux".to_string(),
            server_name: None,
        }
    }
}

#[derive(
    Default,
    Debug,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::EnumString,
    strum_macros::Display,
)]
#[serde(rename_all = "PascalCase")]
#[strum(serialize_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum SyncPlayUserAccessType {
    CreateAndJoinGroups,
    JoinGroups,
    #[default]
    None,
}

#[dto]
pub struct UserPolicy {
    pub is_administrator: bool,
    #[default(true)]
    pub is_hidden: bool,
    #[default(false)]
    pub enable_collection_management: bool,
    #[default(false)]
    pub enable_subtitle_management: bool,
    #[default(false)]
    pub enable_lyric_management: bool,
    #[default(false)]
    pub is_disabled: bool,
    pub max_parental_rating: Option<i32>,
    pub max_parental_sub_rating: Option<i32>,
    #[serde(default)]
    pub blocked_tags: Vec<String>,
    #[serde(default)]
    pub allowed_tags: Vec<String>,
    /// Per-user filter rules applied on every item query (same engine as smart collections).
    pub filter_rules: Option<CollectionFilter>,
    /// Per-user stream filter applied during playback. Restricts which streams are offered.
    pub stream_filter: Option<StreamFilter>,
    /// When false, search falls back to local DB only (no addon/remote sources).
    #[serde(default = "default_true")]
    #[default(true)]
    pub enable_remote_search: bool,
    #[default(true)]
    pub enable_user_preference_access: bool,
    #[serde(default)]
    pub access_schedules: Vec<String>,
    #[serde(default)]
    pub block_unrated_items: Vec<String>,
    pub enable_remote_control_of_other_users: bool,
    #[default(true)]
    pub enable_shared_device_control: bool,
    #[default(true)]
    pub enable_remote_access: bool,
    /// Lets a user record live TV. Off by default, as in Jellyfin; admins
    /// always can.
    #[default(false)]
    pub enable_live_tv_management: bool,
    #[default(true)]
    pub enable_live_tv_access: bool,
    #[default(true)]
    pub enable_media_playback: bool,
    #[default(true)]
    pub enable_audio_playback_transcoding: bool,
    #[default(true)]
    pub enable_video_playback_transcoding: bool,
    #[default(true)]
    pub enable_playback_remuxing: bool,
    pub force_remote_source_transcoding: bool,
    pub enable_content_deletion: bool,
    #[serde(default)]
    pub enable_content_deletion_from_folders: Vec<String>,
    #[default(true)]
    pub enable_content_downloading: bool,
    #[default(true)]
    pub enable_sync_transcoding: bool,
    #[default(true)]
    pub enable_media_conversion: bool,
    #[serde(default)]
    pub enabled_devices: Vec<String>,
    #[default(true)]
    pub enable_all_devices: bool,
    #[serde(default)]
    pub enabled_channels: Vec<String>,
    #[default(true)]
    pub enable_all_channels: bool,
    #[serde(default)]
    pub enabled_folders: Vec<String>,
    #[default(true)]
    pub enable_all_folders: bool,
    pub invalid_login_attempt_count: i64,
    #[default(-1)]
    pub login_attempts_before_lockout: i64,
    #[serde(default, deserialize_with = "deserialize_max_sessions")]
    pub max_active_sessions: i64,
    #[default(true)]
    pub enable_public_sharing: bool,
    #[serde(default)]
    pub blocked_media_folders: Vec<String>,
    #[serde(default)]
    pub blocked_channels: Vec<String>,
    pub remote_client_bitrate_limit: i64,
    #[default("Jellyfin.Server.Implementations.Users.DefaultAuthenticationProvider".to_string())]
    #[serde(default = "default_authentication_provider_id")]
    pub authentication_provider_id: String,
    #[default("Jellyfin.Server.Implementations.Users.DefaultPasswordResetProvider".to_string())]
    #[serde(default = "default_password_reset_provider_id")]
    pub password_reset_provider_id: String,
    #[serde(default, deserialize_with = "deserialize_optional_with_default")]
    #[default(SyncPlayUserAccessType::None)]
    pub sync_play_access: SyncPlayUserAccessType,
}

impl UserPolicy {
    /// Whether this policy hides any content from the user: filter rules, a
    /// parental rating limit, or blocked/allowed tags. `CollectionId` and
    /// `CollectionTag` rules only hide collection rows, not content, so they
    /// don't count.
    pub fn restricts_content(&self) -> bool {
        self.filter_rules
            .iter()
            .flat_map(|f| &f.groups)
            .flat_map(|g| &g.rules)
            .any(|r| !r.is_collection_visibility())
            || self
                .max_parental_rating
                .is_some()
            || !self
                .blocked_tags
                .is_empty()
            || !self
                .allowed_tags
                .is_empty()
    }
}

pub const DEFAULT_ITEMS_LIMIT: u32 = 250;

fn default_items_limit() -> Option<u32> {
    Some(DEFAULT_ITEMS_LIMIT)
}

fn default_true() -> bool {
    true
}

fn deserialize_max_sessions<'de, D>(d: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let n: Option<i64> = Option::deserialize(d)?;
    Ok(n.unwrap_or(0)
        .max(0))
}

fn default_authentication_provider_id() -> String {
    "Jellyfin.Server.Implementations.Users.DefaultAuthenticationProvider".to_string()
}

fn default_password_reset_provider_id() -> String {
    "Jellyfin.Server.Implementations.Users.DefaultPasswordResetProvider".to_string()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CreateUserByName {
    pub name: Username,
    pub password: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UpdateUserPassword {
    pub current_pw: Option<String>,
    pub new_pw: Option<String>,
    pub reset_password: Option<bool>,
}

/// An attachment stream of a media source (Jellyfin `MediaAttachment`).
#[dto]
pub struct MediaAttachment {
    pub codec: Option<String>,
    pub codec_tag: Option<String>,
    pub comment: Option<String>,
    /// Container stream index (ffmpeg's absolute stream index).
    pub index: i64,
    pub file_name: Option<String>,
    pub mime_type: Option<String>,
    pub delivery_url: Option<String>,
}

#[dto]
pub struct MediaStream {
    pub aspect_ratio: Option<String>,
    pub audio_spatial_format: Option<String>,
    pub average_frame_rate: Option<f32>,
    pub bit_depth: Option<i64>,
    pub bit_rate: Option<i64>,
    pub bl_present_flag: Option<i64>,
    pub channel_layout: Option<String>,
    pub channels: Option<i64>,
    pub codec: Option<String>,
    pub codec_tag: Option<String>,
    pub codec_time_base: Option<String>,
    pub color_primaries: Option<String>,
    pub color_range: Option<String>,
    pub color_space: Option<String>,
    pub color_transfer: Option<String>,
    pub comment: Option<String>,
    pub delivery_method: Option<SubtitleDeliveryMethod>,
    pub delivery_url: Option<String>,
    pub display_title: Option<String>,
    pub dv_bl_signal_compatibility_id: Option<i64>,
    pub dv_level: Option<i64>,
    pub dv_profile: Option<i64>,
    pub dv_version_major: Option<i64>,
    pub dv_version_minor: Option<i64>,
    pub el_present_flag: Option<i64>,
    pub hdr10_plus_present_flag: Option<bool>,
    pub height: Option<i64>,
    #[serde(default)]
    pub index: i64,
    pub is_anamorphic: Option<bool>,
    #[serde(rename = "IsAVC", alias = "IsAvc")]
    pub is_avc: Option<bool>,
    /// Always sent: Jellyfin 12 clients' models require it.
    #[serde(default)]
    pub is_default: bool,
    #[serde(default)]
    pub is_external: bool,
    pub is_external_url: Option<bool>,
    /// Server-side only: listed for manual choice but never picked as the
    /// default subtitle, e.g. an addon subtitle named for another episode.
    #[serde(skip)]
    pub skip_default_selection: bool,
    /// Server-side only: a subtitle an addon offers, not a file that belongs
    /// to the video. It ranks after the file's own tracks.
    #[serde(skip)]
    pub from_addon: bool,
    #[serde(default)]
    pub is_forced: bool,
    #[serde(default)]
    pub is_hearing_impaired: bool,
    #[serde(default)]
    pub is_interlaced: bool,
    /// Jellyfin 12 marks the track in the title's original language. Its
    /// clients' models require the field, so it is always sent.
    #[serde(default)]
    pub is_original: bool,
    #[serde(default, skip_deserializing)]
    pub is_text_subtitle_stream: bool,
    pub language: Option<String>,
    pub level: Option<f64>,
    pub localized_default: Option<String>,
    pub localized_external: Option<String>,
    pub localized_forced: Option<String>,
    pub localized_hearing_impaired: Option<String>,
    pub localized_undefined: Option<String>,
    pub nal_length_size: Option<String>,
    pub packet_length: Option<i64>,
    pub path: Option<String>,
    pub pixel_format: Option<String>,
    pub profile: Option<String>,
    pub real_frame_rate: Option<f32>,
    pub ref_frames: Option<i64>,
    pub reference_frame_rate: Option<f32>,
    pub rotation: Option<i64>,
    pub rpu_present_flag: Option<i64>,
    pub sample_rate: Option<i64>,
    pub score: Option<i64>,
    pub supports_external_stream: bool,
    pub time_base: Option<String>,
    pub title: Option<String>,
    /// Jellyfin 12 clients' models require it. A stored stream of a kind
    /// RemuxDB didn't name was saved without one; it reads back as data.
    #[serde(default = "MediaStreamType::data")]
    pub type_: MediaStreamType,
    pub video_do_vi_title: Option<String>,
    pub video_range: Option<VideoRange>,
    pub video_range_type: Option<VideoRangeType>,
    pub width: Option<i64>,
}

impl MediaStream {
    /// The video's range from its colour transfer and Dolby Vision
    /// configuration, as Jellyfin's `MediaStream.GetVideoColorRange` names
    /// it. Where Jellyfin would say `DOVIInvalid` (a Dolby Vision
    /// configuration that doesn't match the picture), this names the range of
    /// the picture itself, which is what a player shows.
    pub fn video_color_range(&self) -> (VideoRange, VideoRangeType) {
        let transfer = self
            .color_transfer
            .as_deref()
            .map(str::to_ascii_lowercase);
        let is_pq = transfer.as_deref() == Some("smpte2084");
        let is_hlg = transfer.as_deref() == Some("arib-std-b67");
        let hdr10_plus = self.hdr10_plus_present_flag == Some(true);
        let base = if is_pq {
            (
                VideoRange::Hdr,
                if hdr10_plus {
                    VideoRangeType::Hdr10Plus
                } else {
                    VideoRangeType::Hdr10
                },
            )
        } else if is_hlg {
            (VideoRange::Hdr, VideoRangeType::Hlg)
        } else {
            (VideoRange::Sdr, VideoRangeType::Sdr)
        };

        let compat = self.dv_bl_signal_compatibility_id;
        // A flag that is missing (RemuxDB stores only the profile) is not
        // taken as absent.
        let configured = matches!(self.dv_profile, Some(5 | 7 | 8 | 10))
            && self.rpu_present_flag != Some(0)
            && self.bl_present_flag != Some(0)
            && matches!(compat, None | Some(0 | 1 | 2 | 4 | 6));
        let tagged = self
            .codec_tag
            .as_deref()
            .is_some_and(|tag| {
                ["dovi", "dvh1", "dvhe", "dav1"]
                    .iter()
                    .any(|dv| tag.eq_ignore_ascii_case(dv))
            });
        if !configured && !tagged {
            return base;
        }

        let with_base = |compat: Option<i64>| match compat {
            Some(1) => Some((VideoRange::Hdr, VideoRangeType::DoviWithHdr10)),
            Some(4) => Some((VideoRange::Hdr, VideoRangeType::DoviWithHlg)),
            Some(2) => Some((VideoRange::Sdr, VideoRangeType::DoviWithSdr)),
            _ => None,
        };
        let dolby_vision = match self.dv_profile {
            Some(5) => Some((VideoRange::Hdr, VideoRangeType::Dovi)),
            Some(7) => Some((VideoRange::Hdr, VideoRangeType::DoviWithEl)),
            Some(8) => with_base(compat),
            Some(10) if compat == Some(0) => {
                Some((VideoRange::Hdr, VideoRangeType::Dovi))
            }
            Some(10) => with_base(compat),
            _ => None,
        };
        let Some((range, range_type)) = dolby_vision else {
            return base;
        };

        let expected_transfer = match range_type {
            VideoRangeType::DoviWithHdr10 | VideoRangeType::DoviWithEl => {
                Some("smpte2084")
            }
            VideoRangeType::DoviWithHlg => Some("arib-std-b67"),
            _ => None,
        };
        // ffprobe says "bt2020nc", RemuxDB "bt2020_nc".
        let is = |value: &Option<String>, expected: &str| {
            value
                .as_deref()
                .is_some_and(|value| {
                    value
                        .replace('_', "")
                        .eq_ignore_ascii_case(expected)
                })
        };
        if let Some(expected) = expected_transfer {
            if !is(&self.color_space, "bt2020nc")
                || !is(&self.color_transfer, expected)
                || !is(&self.color_primaries, "bt2020")
            {
                return base;
            }
        }

        if hdr10_plus {
            match range_type {
                VideoRangeType::DoviWithHdr10 => {
                    return (VideoRange::Hdr, VideoRangeType::DoviWithHdr10Plus);
                }
                VideoRangeType::DoviWithEl => {
                    return (VideoRange::Hdr, VideoRangeType::DoviWithElHdr10Plus);
                }
                _ => {}
            }
        }
        (range, range_type)
    }

    pub fn subtitle_codec(&self) -> Option<SubtitleCodec> {
        self.codec
            .as_deref()?
            .parse()
            .ok()
    }

    pub fn video_codec(&self) -> Option<VideoCodec> {
        self.codec
            .as_deref()?
            .parse()
            .ok()
    }

    pub fn audio_codec(&self) -> Option<AudioCodec> {
        self.codec
            .as_deref()?
            .parse()
            .ok()
    }

    pub fn is_text_subtitle_stream(&self) -> bool {
        // Unknown codec → assume text (image codecs are a known closed set).
        self.subtitle_codec()
            .map(|c| c.is_text())
            .unwrap_or(true)
    }

    /// Whether an embedded track title such as "[SRT] ENG Forced" names the
    /// track forced. Some releases say so only in the title and leave the
    /// container's forced flag unset.
    pub fn title_marks_forced(title: &str) -> bool {
        title_words(title).any(|word| word.eq_ignore_ascii_case("forced"))
    }

    /// Whether an embedded track title such as "[SRT] ENG SDH" names the
    /// track for the hearing impaired, for releases that leave the
    /// container's hearing-impaired flag unset.
    pub fn title_marks_hearing_impaired(title: &str) -> bool {
        let words: Vec<&str> = title_words(title).collect();
        words
            .iter()
            .any(|word| word.eq_ignore_ascii_case("sdh"))
            || words
                .windows(2)
                .any(|pair| {
                    pair[0].eq_ignore_ascii_case("hearing")
                        && pair[1].eq_ignore_ascii_case("impaired")
                })
    }
}

/// The words of a track title: "[SRT] ENG Forced" → "SRT", "ENG", "Forced".
fn title_words(title: &str) -> impl Iterator<Item = &str> {
    title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

#[dto]
pub struct ImageTags {
    pub primary: Option<String>,
    pub logo: Option<String>,
    pub thumb: Option<String>,
    pub backdrop: Option<String>,
}

#[dto]
pub struct ImageBlurHashes {
    pub backdrop: Option<HashMap<String, String>>,
    pub primary: Option<HashMap<String, String>>,
    pub logo: Option<HashMap<String, String>>,
}

// todo: should be an hashmap
#[dto]
pub struct ProviderIds {
    pub imdb: Option<String>,
    pub tmdb: Option<String>,
    pub tvdb: Option<String>,
}

#[dto]
pub struct UserItemDataDto {
    /// Jellyfin's `UserItemData.Rating`: a 0-10 double, with `Likes` derived
    /// from it rather than sent separately.
    pub rating: Option<f64>,
    #[default(false)]
    pub played: bool,
    pub last_played_date: Option<DateTime<Utc>>,
    #[default(0_i64)]
    pub playback_position_ticks: i64,
    #[default(0_i32)]
    pub play_count: i32,
    #[default(false)]
    pub is_favorite: bool,
    pub likes: Option<bool>,
    pub last_liked_date: Option<DateTime<Utc>>,
    pub favorite_added_date: Option<DateTime<Utc>>,
    pub played_percentage: Option<f32>,
    pub last_updated: Option<DateTime<Utc>>,
    pub unplayed_item_count: Option<i64>,
    #[default(String::new())]
    pub key: String,
    pub item_id: Uuid,
}

/// Request body for `POST /useritems/{id}/userdata`. Mirrors Jellyfin's
/// `UpdateUserItemDataDto`: every field is independently optional, and each
/// present field is applied on its own with no side effects on the others
/// (no watched-threshold math, no cascading to parent/child rows) — see
/// `UserDataManager.SaveUserData` in Jellyfin's own server for the reference
/// behavior this mirrors.
#[dto]
pub struct UpdateUserItemDataDto {
    pub rating: Option<f64>,
    pub playback_position_ticks: Option<i64>,
    pub play_count: Option<i32>,
    pub is_favorite: Option<bool>,
    pub likes: Option<bool>,
    pub last_played_date: Option<DateTime<Utc>>,
    pub played: Option<bool>,
}

#[derive(
    Default,
    Clone,
    Debug,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::EnumString,
    strum_macros::Display,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[derive(::schemars::JsonSchema)]
pub enum RemuxCollectionKind {
    #[default]
    Manual,
    Smart,
}

#[derive(
    ::schemars::JsonSchema, Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "PascalCase")]
pub enum MediaProtocol {
    #[default]
    File,
    Http,
}

#[derive(
    ::schemars::JsonSchema, Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "PascalCase")]
pub enum MediaSourceType {
    #[default]
    Default,
    Placeholder,
}

#[derive(
    ::schemars::JsonSchema, Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "PascalCase")]
pub enum VideoType {
    #[default]
    VideoFile,
    BluRay,
    Dvd,
    Iso,
    HdDvd,
}

#[derive(
    ::schemars::JsonSchema, Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "PascalCase")]
pub enum LocationType {
    #[default]
    FileSystem,
    Remote,
    Virtual,
    Offline,
}

#[derive(
    Default,
    Clone,
    Debug,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::EnumString,
    strum_macros::Display,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[derive(::schemars::JsonSchema)]
pub enum MediaKind {
    #[default]
    Movie,
    Series,
    Mixed,
    Season,
    Episode,
    Collection,
    Folder,
    Genre,
    Person,
    Studio,
    Stream,
    TvChannel,
    TvProgram,
    Track,
    Album,
    Artist,
    Playlist,
    Recording,
}

impl From<stremio::MediaType> for MediaKind {
    fn from(t: stremio::MediaType) -> Self {
        match t {
            stremio::MediaType::Movie => Self::Movie,
            stremio::MediaType::Series => Self::Series,
            stremio::MediaType::Tv | stremio::MediaType::Channel => Self::TvChannel,
            stremio::MediaType::Album => Self::Album,
            stremio::MediaType::Artist => Self::Artist,
            stremio::MediaType::Track => Self::Track,
            stremio::MediaType::Events => Self::TvChannel,
            stremio::MediaType::Other(s) => match s.as_str() {
                "episode" => Self::Episode,
                "season" => Self::Season,
                "person" => Self::Person,
                "genre" => Self::Genre,
                "studio" => Self::Studio,
                "collection" => Self::Collection,
                "folder" => Self::Folder,
                "stream" => Self::Stream,
                "playlist" => Self::Playlist,
                _ => Self::Movie,
            },
        }
    }
}

/// Operators for numeric fields (Year, Rating, Size).
#[derive(
    ::schemars::JsonSchema, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum NumericOp {
    Eq,
    NotEq,
    Gt,
    Lt,
    Gte,
    Lte,
}

/// Operators for text/set fields (Genre, Tag, Studio, etc.).
#[derive(
    ::schemars::JsonSchema, Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SetOp {
    #[default]
    Is,
    IsNot,
    In,
    NotIn,
}

/// One condition in a smart collection filter.
/// Each variant carries its own typed value(s) and only the operators valid for that field.
#[derive(::schemars::JsonSchema, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "field", rename_all = "snake_case")]
pub enum FilterRule {
    Genre {
        op: SetOp,
        values: Vec<String>,
    },
    Year {
        op: NumericOp,
        value: i64,
    },
    RatingAudience {
        op: NumericOp,
        value: f64,
    },
    RatingCritic {
        op: NumericOp,
        value: f64,
    },
    ParentalRating {
        op: NumericOp,
        value: i64,
    },
    /// Matches items by their own runtime, in whole minutes. Items without a
    /// runtime never match.
    Runtime {
        op: NumericOp,
        value: i64,
    },
    /// Matches items by their all-time popularity score from RemuxDB (0-100).
    /// Items without a score never match.
    Popularity {
        op: NumericOp,
        value: f64,
    },
    /// Matches items by how many days ago they were added to the library:
    /// `lt 30` lists what was added in the last 30 days.
    DateAdded {
        op: NumericOp,
        value: i64,
    },
    /// Matches series whose status ("continuing", "ended" or "unreleased") is (or is not)
    /// in the given set.
    SeriesStatus {
        op: SetOp,
        values: Vec<String>,
    },
    /// Matches series by their number of seasons, specials not counted. Other
    /// items have no seasons and never match.
    SeasonCount {
        op: NumericOp,
        value: i64,
    },
    Certification {
        op: SetOp,
        values: Vec<String>,
    },
    Tag {
        op: SetOp,
        values: Vec<String>,
    },
    Studio {
        op: SetOp,
        values: Vec<String>,
    },
    HasTrailer {
        value: bool,
    },
    Country {
        op: SetOp,
        values: Vec<String>,
    },
    Person {
        op: SetOp,
        values: Vec<String>,
    },
    OriginalLanguage {
        op: SetOp,
        values: Vec<String>,
    },
    /// Matches items that belong to (or don't belong to) any of the given catalog collections.
    Catalog {
        #[serde(default)]
        op: SetOp,
        catalog_ids: Vec<Uuid>,
    },
    /// Matches items that are (or are not) children of any group container
    /// (a manual collection with `collection_media_kind = 'collection'`).
    GroupContainer {
        value: bool,
    },
    /// Matches items that are (or are not) explicit children of the given manual collection(s)
    /// via the `media_relations` `role = 'collection'` edge.
    CollectionMember {
        #[serde(default)]
        op: SetOp,
        collection_ids: Vec<Uuid>,
    },
    /// Matches collections whose own ID is (or is not) in the given list.
    /// Used by smart group containers to include or exclude specific collections.
    CollectionId {
        #[serde(default)]
        op: SetOp,
        ids: Vec<Uuid>,
    },
    /// Matches collections that have (or don't have) any of the given tags.
    /// In a user policy, like `CollectionId`, it shows or hides collection
    /// rows by tag and never filters their content.
    CollectionTag {
        #[serde(default)]
        op: SetOp,
        values: Vec<String>,
    },
    /// Matches items the requesting user has (or has not) marked as a favourite.
    Favorite {
        value: bool,
    },
    /// Matches items the requesting user has (or has not) put on their watchlist.
    Watchlist {
        value: bool,
    },
    /// Matches items the requesting user has (or has not) played (play_count > 0).
    #[serde(alias = "watched")]
    Played {
        value: bool,
    },
    /// Matches what the requesting user has started but not finished: a movie
    /// or episode with a resume position, or a series with a played or partly
    /// watched episode and an aired episode (specials aside) they haven't
    /// played. Without a requesting user nothing is in progress.
    InProgress {
        value: bool,
    },
    /// Matches items whose media kind is (or is not) in the given set.
    /// Accepted values: "movie", "series", "music", "live_tv".
    /// "music" expands to track/album/artist/musicgenre; "live_tv" to tvchannel/tvprogram.
    MediaKind {
        op: SetOp,
        values: Vec<String>,
    },
    /// Matches items that are coming but not out yet, with a meaning per kind:
    /// a movie or series whose release date is still to come; an episode
    /// that is the first not-yet-aired one of a series the requesting user
    /// follows (has started, or has on their watchlist or favourites). Items
    /// without a release date never match.
    Upcoming {
        value: bool,
    },
    /// Recommends titles for the requesting user from what they played
    /// lately (their play history, including history a media tracker
    /// imported; an episode counts as its series) and their favorites. Those
    /// titles give a weight to each attribute of `dimension` they carry: a
    /// title counts by how much the user liked it (their own rating, else
    /// its rating; ignored titles not at all), double as a favorite, more
    /// when newer, and a series by how much of it was played; an attribute
    /// counts more the fewer titles share it (the rarity weight Similar
    /// uses). Attributes most of the library has are dropped and only the
    /// strongest are kept. A title of the same kind as one of those plays
    /// matches when it shares enough of them (in `genre` mode, also a person
    /// in common; in `mixed` mode, an actor, director or writer), the
    /// user may see it and hasn't played it; its rating,
    /// weighted by its vote count, scales its score. The best `limit`
    /// matches are kept. The collection lists them best first unless it or
    /// the client picks another sort. Every field has a default, so
    /// `{"field": "for_you", "dimension": "director"}` is a full rule.
    /// Without a requesting user nothing matches.
    ///
    /// With `fill_with_genres` (`mixed` mode only, off by default) a row
    /// the person matches leave shorter than `limit` is topped up with
    /// titles that share the user's strongest genres, rated and ranked the
    /// same way. They always come after every person match.
    ForYou {
        #[serde(default)]
        dimension: ForYouDimension,
        /// How many of the most recent distinct plays to start from
        /// (default 50), plus up to as many favorites.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seeds: Option<u32>,
        /// Ignore plays older than this many days.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_days: Option<u32>,
        /// How many of the strongest attributes to keep (default 12, 4 for
        /// genres). In `mixed` mode, per dimension, genres keeping at most 4.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        top_attributes: Option<u32>,
        /// Drop attributes carried by more than this share (0-1) of the
        /// titles of a kind.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_share: Option<f64>,
        /// How many of the kept attributes a title must share (default 1, 2
        /// for genres).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_overlap: Option<u32>,
        /// How many of the best matches to keep; 0 keeps them all.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
        /// In `mixed` mode, fill the row up to `limit` with genre matches
        /// (no person in common) when the person matches fall short. Off by
        /// default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fill_with_genres: Option<bool>,
    },
    /// One recommendation row per seed: titles like one thing the requesting
    /// user played lately, ranked the way `ForYou` ranks them. `seed` picks
    /// what the row is about and `index` which one (1 = the first):
    /// - `title`: the `index`th most recent distinct play (an episode counts
    ///   as its series). A title of the same kind matches when it shares at
    ///   least `min_overlap` of that play's genres, top-billed cast,
    ///   directors and creators, writers and studios, each weighted by rarity.
    /// - `genre`, `actor`, `director`, `writer`, `studio`: the `index`th
    ///   strongest attribute of that dimension in the user's recent plays (as
    ///   `ForYou` weighs them). A title matches when it has it. With
    ///   `of_title`, the seed is instead the `index`th of that dimension on
    ///   the `of_title`th most recent distinct play, in billing order (e.g.
    ///   "More with {seed}" next to "Because you watched {seed}").
    ///
    /// Only plays of the kinds the collection lists count. `name`, when set,
    /// is the collection's name for the requesting user, with `{seed}`
    /// replaced by the seed's name (e.g. "Because you watched {seed}").
    /// Without a requesting user, or a seed at `index`, nothing matches.
    RecentSeed {
        #[serde(default)]
        seed: RecentSeedKind,
        /// Which seed, from 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        index: Option<u32>,
        /// For an attribute seed: take it from this recent play (from 1, as
        /// `title` counts them) rather than from the user's whole taste.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        of_title: Option<u32>,
        /// The collection's name for the requesting user; `{seed}` is
        /// replaced by the seed's name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Ignore plays older than this many days.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_days: Option<u32>,
        /// For `title`: how many of the play's attributes a title must share.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_overlap: Option<u32>,
        /// How many of the best matches to keep; 0 keeps them all.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
        /// For `title`: when fewer than `limit` titles share `min_overlap`
        /// attributes, fill the row up to `limit` with titles sharing at
        /// least one, ranked after every full match. Off by default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fill_with_partial_matches: Option<bool>,
    },
}

/// Whether all rules must match (AND) or any rule must match (OR).
#[derive(
    ::schemars::JsonSchema, Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum FilterMatchMode {
    #[default]
    All,
    Any,
}

/// Which attribute of a title a `ForYou` rule recommends by.
#[derive(
    ::schemars::JsonSchema,
    Default,
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ForYouDimension {
    #[default]
    Genre,
    /// The top-billed cast.
    Actor,
    /// Directors, and the creators of series.
    Director,
    Writer,
    Studio,
    /// All of the above at once: the strongest attributes of each
    /// dimension, each weighted by rarity, so a match shares several kinds
    /// of taste rather than one.
    Mixed,
}

/// What a `RecentSeed` row is about.
#[derive(
    ::schemars::JsonSchema,
    Default,
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RecentSeedKind {
    /// One recently played title.
    #[default]
    Title,
    Genre,
    /// A top-billed actor.
    Actor,
    /// A director, or the creator of a series.
    Director,
    Writer,
    Studio,
}

impl RecentSeedKind {
    /// The `ForYou` dimension of an attribute seed; `None` for `Title`.
    pub fn dimension(self) -> Option<ForYouDimension> {
        match self {
            Self::Title => None,
            Self::Genre => Some(ForYouDimension::Genre),
            Self::Actor => Some(ForYouDimension::Actor),
            Self::Director => Some(ForYouDimension::Director),
            Self::Writer => Some(ForYouDimension::Writer),
            Self::Studio => Some(ForYouDimension::Studio),
        }
    }
}

impl FilterRule {
    /// Whether, in a user policy, this rule decides which collection rows the
    /// user sees rather than which content.
    pub fn is_collection_visibility(&self) -> bool {
        matches!(
            self,
            FilterRule::CollectionId { .. } | FilterRule::CollectionTag { .. }
        )
    }
}

impl CollectionFilter {
    /// Whether the result depends on who asks: a rule on the requesting user's
    /// own favourites, watchlist or play state. Such a collection has no one
    /// list of items, so anything shared by all users (its generated poster)
    /// must not be built from it.
    pub fn is_per_user(&self) -> bool {
        self.groups
            .iter()
            .flat_map(|g| {
                g.rules
                    .iter()
            })
            .any(|r| {
                matches!(
                    r,
                    FilterRule::InProgress { .. }
                        | FilterRule::Favorite { .. }
                        | FilterRule::Watchlist { .. }
                        | FilterRule::Played { .. }
                        | FilterRule::ForYou { .. }
                        | FilterRule::RecentSeed { .. }
                )
            })
    }

    /// The first ranked rule (`ForYou` or `RecentSeed`) in the filter. A
    /// collection with one lists its matches best first unless it or the
    /// client chose another order.
    pub fn for_you_rule(&self) -> Option<&FilterRule> {
        self.groups
            .iter()
            .flat_map(|g| {
                g.rules
                    .iter()
            })
            .find(|r| {
                matches!(r, FilterRule::ForYou { .. } | FilterRule::RecentSeed { .. })
            })
    }

    /// The first `RecentSeed` rule with a `name` template.
    pub fn recent_seed_name_rule(&self) -> Option<&FilterRule> {
        self.groups
            .iter()
            .flat_map(|g| {
                g.rules
                    .iter()
            })
            .find(|r| matches!(r, FilterRule::RecentSeed { name: Some(_), .. }))
    }

    /// Whether every item this filter returns is upcoming, which makes the
    /// server-wide "hide unreleased" setting pointless for it. An AND needs one
    /// operand that requires `Upcoming`; an OR needs all of its (non-empty)
    /// operands to, as any other branch could return released items.
    pub fn requires_upcoming(&self) -> bool {
        let mut groups = self
            .groups
            .iter()
            .filter(|g| {
                !g.rules
                    .is_empty()
            })
            .map(FilterGroup::requires_upcoming);
        match self.match_mode {
            FilterMatchMode::All => groups.any(|r| r),
            FilterMatchMode::Any => {
                let mut seen = false;
                groups.all(|r| {
                    seen = true;
                    r
                }) && seen
            }
        }
    }
}

impl FilterGroup {
    fn requires_upcoming(&self) -> bool {
        let is_upcoming =
            |r: &FilterRule| matches!(r, FilterRule::Upcoming { value: true });
        match self.match_mode {
            FilterMatchMode::All => self
                .rules
                .iter()
                .any(is_upcoming),
            FilterMatchMode::Any => self
                .rules
                .iter()
                .all(is_upcoming),
        }
    }
}

/// A group of filter rules combined with their own AND/OR match mode.
#[derive(
    ::schemars::JsonSchema, Default, Clone, Debug, PartialEq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub struct FilterGroup {
    #[serde(default)]
    pub match_mode: FilterMatchMode,
    #[serde(default, deserialize_with = "deserialize_filter_rules")]
    pub rules: Vec<FilterRule>,
}

/// The filter config stored on a smart collection or user policy.
/// Groups are combined with the top-level `match_mode` (AND/OR between groups).
#[derive(
    ::schemars::JsonSchema, Default, Clone, Debug, PartialEq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub struct CollectionFilter {
    #[serde(default)]
    pub match_mode: FilterMatchMode,
    #[serde(default)]
    pub groups: Vec<FilterGroup>,
}

fn deserialize_filter_rules<'de, D>(
    deserializer: D,
) -> Result<Vec<FilterRule>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Vec<serde_json::Value> = Vec::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .map(|mut v| {
            // Compat: old rows stored a single UUID as catalog_id instead of catalog_ids:[...]
            if v.get("field")
                .and_then(|f| f.as_str())
                == Some("catalog")
            {
                if let Some(old_id) = v
                    .get("catalog_id")
                    .cloned()
                {
                    if let Some(obj) = v.as_object_mut() {
                        obj.remove("catalog_id");
                        obj.insert(
                            "catalog_ids".into(),
                            serde_json::Value::Array(vec![old_id]),
                        );
                    }
                }
            }
            v
        })
        .filter_map(|v| serde_json::from_value::<FilterRule>(v).ok())
        .collect())
}

/// Overlay rendered on top of a collection's generated poster grid.
#[derive(::schemars::JsonSchema, Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CollectionOverlay {
    None,
    Text {
        /// Custom text; falls back to collection name when absent.
        text: Option<String>,
        /// Font size in pixels (default 80).
        font_size: Option<u32>,
        /// Typeface used by the overlay (defaults to Roboto).
        font_family: Option<CollectionFontFamily>,
        /// Weight used by the overlay (defaults to bold).
        font_weight: Option<CollectionFontWeight>,
    },
    StreamingLogo {
        provider_id: i64,
        provider_name: Option<String>,
        /// TMDB logo path, e.g. "/t2yyOv40HZeVlLjYsCsPHnWLk4W.jpg"
        logo_path: Option<String>,
    },
}

/// Typeface choices bundled for collection image text overlays.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[derive(::schemars::JsonSchema)]
pub enum CollectionFontFamily {
    #[default]
    #[serde(alias = "bold", alias = "regular")]
    #[strum(serialize = "roboto", serialize = "bold", serialize = "regular")]
    Roboto,
    OpenSans,
    Lato,
    Montserrat,
    Poppins,
    Oswald,
    Raleway,
    Merriweather,
    PlayfairDisplay,
    BebasNeue,
}

/// Weight choices for collection image text overlays.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[derive(::schemars::JsonSchema)]
pub enum CollectionFontWeight {
    Regular,
    #[default]
    Bold,
}

impl Default for CollectionOverlay {
    fn default() -> Self {
        CollectionOverlay::None
    }
}

/// Layout for a collection's generated image.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[derive(::schemars::JsonSchema)]
pub enum CollectionPosterLayout {
    /// No poster grid — the overlay is centered on a plain or custom background.
    None,
    /// Four-by-four poster grid, skewed as a single oversized background plane.
    #[default]
    #[serde(alias = "cascade", alias = "mosaic")]
    #[strum(serialize = "grid", serialize = "cascade", serialize = "mosaic")]
    Grid,
    /// Clean horizontal shelf with minimal spacing.
    Row,
    /// Wide artistic scatter with bold angles.
    Scatter,
    /// Member posters as full-height slices recoloured into the background
    /// color's palette over a soft color mesh. Portrait for a member of a
    /// collection of collections, landscape otherwise.
    Duotone,
}

/// Stored in `media.collection_image_config` (JSON).
#[nutype(
    sanitize(with = |value: String| {
        let value = value.trim().to_string();
        if value.starts_with('#') {
            value
        } else {
            format!("#{value}")
        }
    }),
    validate(regex = r"^#[0-9a-fA-F]{6}$"),
    derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, AsRef, Deref, Display)
)]
pub struct HexColor(String);

impl ::schemars::JsonSchema for HexColor {
    fn schema_name() -> ::std::borrow::Cow<'static, str> {
        "HexColor".into()
    }

    fn json_schema(_: &mut ::schemars::SchemaGenerator) -> ::schemars::Schema {
        ::schemars::json_schema!({ "type": "string", "pattern": "^#[0-9a-fA-F]{6}$" })
    }
}

/// A collection's Primary image from before it had an image config.
#[derive(
    ::schemars::JsonSchema, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CollectionCover {
    /// An uploaded or provider cover. Saving an image config keeps it as
    /// the configurator's source image.
    Uploaded,
    /// A GIF, served as-is to keep its animation, so it gets no image config.
    Gif,
}

/// Stored in `media.collection_image_config` (JSON).
#[derive(
    ::schemars::JsonSchema, Clone, Debug, Default, Serialize, Deserialize, PartialEq,
)]
pub struct CollectionImageConfig {
    #[serde(default)]
    pub overlay: CollectionOverlay,
    #[serde(default)]
    pub layout: CollectionPosterLayout,
    /// Hex background color used for the generated artwork gradient.
    #[serde(default)]
    pub background_color: Option<HexColor>,
}

#[dto]
pub struct RemuxInfo {
    pub collection_kind: Option<RemuxCollectionKind>,
    /// `None` for a kind this build doesn't know, so one new kind of library
    /// from a newer server doesn't fail a client's whole list.
    #[serde(default, deserialize_with = "deserialize_known")]
    pub collection_media_kind: Option<MediaKind>,
    pub collection_max_items: Option<i64>,
    pub smart_filter: Option<CollectionFilter>,
    pub promoted: Option<bool>,
    pub digital_release_date: Option<DateTime<Utc>>,
    pub latest_auto_unplayed: Option<bool>,
    pub latest_sort_digital: Option<bool>,
    /// How many of the first items of Latest are shuffled on every load; 0 is off.
    pub latest_shuffle: Option<i64>,
    pub collection_default_sort: Option<Vec<ItemSortBy>>,
    pub collection_default_sort_order: Option<Vec<SortOrder>>,
    pub image_config: Option<CollectionImageConfig>,
    /// Set when a collection without an image config already has a cover.
    pub collection_cover: Option<CollectionCover>,
    /// Stored display order (`DisplayOrder` sort); `None` sorts last.
    pub sort_order: Option<i64>,
    /// Whether the requesting user has this item on their watchlist.
    pub watchlist: Option<bool>,
    /// Whether the requesting user ignores this item.
    pub ignored: Option<bool>,
    /// The id Stremio addons know this item by, when it has its own: for an
    /// episode, what stream addons are asked for first (the series' IMDb id
    /// with the season and episode in TVDB's order, e.g. `tt3121722:2:9`).
    pub stremio_id: Option<String>,
}

/// A user's remux-only marks on one item, as returned by the watchlist and
/// ignore endpoints.
#[dto]
pub struct RemuxUserFlags {
    #[default(false)]
    pub watchlist: bool,
    #[default(false)]
    pub ignored: bool,
}

#[dto]
pub struct BaseItemDto {
    pub id: Uuid,
    #[default("remux".to_string())]
    pub server_id: String,
    pub name: Option<String>,
    pub original_title: Option<String>,
    pub original_title_sortable: Option<String>,
    pub original_language: Option<String>,
    pub etag: Option<Uuid>,
    pub source_type: Option<String>,
    pub playlist_item_id: Option<String>,
    pub date_created: Option<String>,
    pub date_last_media_added: Option<String>,
    pub extra_type: Option<String>,
    pub airs_before_season_number: Option<i64>,
    pub airs_after_season_number: Option<i64>,
    pub airs_before_episode_number: Option<i64>,
    pub can_delete: Option<bool>,
    pub can_download: Option<bool>,
    pub has_subtitles: Option<bool>,
    pub has_lyrics: Option<bool>,
    pub preferred_metadata_language: Option<String>,
    pub preferred_metadata_country_code: Option<String>,
    pub supports_sync: Option<bool>,
    pub container: Option<String>,
    pub bitrate: Option<i64>,
    pub sort_name: Option<String>,
    pub forced_sort_name: Option<String>,
    pub video_3d_format: Option<String>,
    //#[serde_as(as = "Option<DisplayFromStr>")]
    pub premiere_date: Option<DateTime<Utc>>,
    #[serde(default)]
    pub external_urls: Vec<ExternalUrl>,
    pub media_sources: Option<Vec<MediaSourceInfo>>,
    pub critic_rating: Option<f64>,
    pub production_locations: Option<Vec<String>>,
    pub path: Option<String>,
    pub official_rating: Option<String>,
    pub custom_rating: Option<String>,
    pub channel_id: Option<Uuid>,
    pub channel_name: Option<String>,
    pub overview: Option<String>,
    #[serde(default)]
    pub taglines: Vec<String>,
    #[serde(default)]
    pub genres: Vec<String>,
    pub community_rating: Option<f64>,
    pub cumulative_run_time_ticks: Option<i64>,
    pub run_time_ticks: Option<i64>,
    pub play_access: Option<String>,
    pub aspect_ratio: Option<String>,
    pub production_year: Option<i64>,
    pub is_place_holder: Option<bool>,
    pub number: Option<String>,
    pub channel_number: Option<String>,
    pub index_number: Option<i64>,
    pub index_number_end: Option<i64>,
    pub parent_index_number: Option<i64>,
    pub critic_rating_summary: Option<String>,
    pub is_hd: Option<bool>,
    pub is_folder: bool,
    pub parent_id: Option<Uuid>,
    #[default(MediaType::Movie)]
    pub type_: MediaType,
    #[serde(default)]
    pub people: Vec<BaseItemPerson>,
    #[serde(default)]
    pub studios: Vec<NameIdPair>,
    #[serde(default)]
    pub genre_items: Vec<NameIdPair>,
    pub parent_logo_item_id: Option<Uuid>,
    pub parent_logo_image_tag: Option<String>,
    pub parent_backdrop_item_id: Option<Uuid>,
    pub parent_backdrop_image_tags: Option<Vec<String>>,
    pub local_trailer_count: Option<i64>,
    #[serde(default)]
    pub remote_trailers: Vec<ExternalUrl>,
    pub user_data: Option<UserItemDataDto>,
    pub recursive_item_count: Option<i64>,
    pub child_count: Option<i64>,
    pub series_name: Option<String>,
    pub series_id: Option<Uuid>,
    pub season_id: Option<Uuid>,
    pub special_feature_count: Option<i64>,
    pub display_preferences_id: Option<String>,
    pub status: Option<Status>,
    pub air_time: Option<String>,
    pub air_days: Option<Vec<String>>,
    #[serde(default)]
    pub tags: Vec<String>,

    // TODO: compute from actual image dimensions rather than a hardcoded default
    pub primary_image_aspect_ratio: Option<f32>,
    //pub artists: Option<Vec<String>>,
    //pub artist_items: Option<Vec<NameIdPair>>,
    #[serde(default)]
    pub artists: Vec<String>,
    #[serde(default)]
    pub artist_items: Vec<NameIdPair>,
    pub album: Option<String>,
    pub collection_type: Option<CollectionType>,
    pub display_order: Option<String>,
    pub album_id: Option<Uuid>,
    pub album_primary_image_tag: Option<String>,
    pub series_primary_image_tag: Option<String>,
    pub album_artist: Option<String>,
    #[serde(default)]
    pub album_artists: Vec<NameIdPair>,
    pub season_name: Option<String>,
    pub media_streams: Option<Vec<MediaStream>>,
    pub video_type: Option<VideoType>,
    pub part_count: Option<i64>,
    pub media_source_count: Option<i64>,
    pub image_tags: Option<ImageTags>,
    #[serde(default)]
    pub backdrop_image_tags: Vec<String>,
    pub image_blur_hashes: Option<ImageBlurHashes>,
    pub screenshot_image_tags: Option<Vec<String>>,
    pub parent_thumb_item_id: Option<Uuid>,
    pub parent_thumb_image_tag: Option<String>,
    pub parent_primary_image_item_id: Option<Uuid>,
    pub parent_primary_image_tag: Option<String>,
    //pub chapters: Option<Vec<ChapterInfo>>,
    #[default(LocationType::FileSystem)]
    pub location_type: LocationType,
    pub iso_type: Option<String>,
    #[default(MediaType::Other)]
    pub media_type: MediaType,
    pub end_date: Option<String>,
    #[serde(default)]
    pub locked_fields: Vec<String>,
    pub trailer_count: Option<i64>,
    pub movie_count: Option<i64>,
    pub series_count: Option<i64>,
    pub program_count: Option<i64>,
    pub episode_count: Option<i64>,
    pub song_count: Option<i64>,
    pub album_count: Option<i64>,
    pub artist_count: Option<i64>,
    pub music_video_count: Option<i64>,
    pub lock_data: Option<bool>,
    #[default(Some(true))]
    pub enable_media_source_display: Option<bool>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub software: Option<String>,
    pub exposure_time: Option<f64>,
    pub focal_length: Option<f64>,
    pub image_orientation: Option<String>,
    pub aperture: Option<f64>,
    pub shutter_speed: Option<f64>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub altitude: Option<f64>,
    pub iso_speed_rating: Option<i64>,
    pub series_timer_id: Option<String>,
    pub program_id: Option<String>,
    pub channel_primary_image_tag: Option<String>,
    pub start_date: Option<String>,
    pub completion_percentage: Option<i64>,
    pub is_repeat: Option<bool>,
    pub episode_title: Option<String>,
    pub channel_type: Option<String>,
    pub audio: Option<String>,
    pub is_movie: Option<bool>,
    pub is_sports: Option<bool>,
    pub is_series: Option<bool>,
    pub is_live: Option<bool>,
    pub is_news: Option<bool>,
    pub is_kids: Option<bool>,
    pub is_premiere: Option<bool>,
    pub timer_id: Option<String>,
    // pub current_program: Option<Box<BaseItemDto>>,
    pub has_series_timer: Option<bool>,
    pub has_timer: Option<bool>,
    pub provider_ids: Option<ProviderIds>,
    /// Jellyfin's trick play manifest: media source id, then width, then info.
    pub trickplay: Option<HashMap<String, HashMap<String, TrickplayInfoDto>>>,
    pub remux: Option<RemuxInfo>,
}

/// One trick play resolution of one media source, as Jellyfin sends it.
#[dto]
pub struct TrickplayInfoDto {
    pub width: i32,
    pub height: i32,
    pub tile_width: i32,
    pub tile_height: i32,
    pub thumbnail_count: i32,
    pub interval: i32,
    pub bandwidth: i32,
}

#[dto]
pub struct BaseItemPerson {
    pub id: Uuid,
    pub name: String,
    pub role: Option<String>,
    #[serde(rename = "Type")]
    pub type_: Option<String>,
    pub primary_image_tag: Option<String>,
}

#[dto]
pub struct NameIdPair {
    pub id: Uuid,
    pub name: String,
}

#[dto]
pub struct PlayerStateInfo {
    pub position_ticks: Option<i64>,
    pub can_seek: bool,
    pub is_paused: bool,
    pub is_muted: bool,
    pub volume_level: Option<i32>,
    pub audio_stream_index: Option<i32>,
    pub subtitle_stream_index: Option<i32>,
    pub media_source_id: Option<String>,
    pub play_method: Option<String>,
    #[default("RepeatNone".to_string())]
    pub repeat_mode: String,
    #[default("Default".to_string())]
    pub playback_order: String,
}

/// Jellyfin's `GeneralCommandType`. Parsed case-insensitively and always
/// serialized in Jellyfin's spelling.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    strum_macros::EnumString,
    strum_macros::Display,
    strum_macros::EnumIter,
)]
#[strum(ascii_case_insensitive)]
pub enum GeneralCommandType {
    MoveUp,
    MoveDown,
    MoveLeft,
    MoveRight,
    PageUp,
    PageDown,
    PreviousLetter,
    NextLetter,
    ToggleOsd,
    ToggleContextMenu,
    Select,
    Back,
    TakeScreenshot,
    SendKey,
    SendString,
    GoHome,
    GoToSettings,
    VolumeUp,
    VolumeDown,
    Mute,
    Unmute,
    ToggleMute,
    SetVolume,
    SetAudioStreamIndex,
    SetSubtitleStreamIndex,
    ToggleFullscreen,
    DisplayContent,
    GoToSearch,
    DisplayMessage,
    SetRepeatMode,
    ChannelUp,
    ChannelDown,
    Guide,
    ToggleStats,
    PlayMediaSource,
    PlayTrailers,
    SetShuffleQueue,
    PlayState,
    PlayNext,
    ToggleOsdMenu,
    Play,
    SetMaxStreamingBitrate,
    SetPlaybackOrder,
}

/// On the wire this is the Jellyfin name (`Display`), so a derived schema
/// would not match.
impl ::schemars::JsonSchema for GeneralCommandType {
    fn schema_name() -> ::std::borrow::Cow<'static, str> {
        "GeneralCommandType".into()
    }

    fn json_schema(_: &mut ::schemars::SchemaGenerator) -> ::schemars::Schema {
        use ::strum::IntoEnumIterator as _;
        let names: Vec<String> = Self::iter()
            .map(|command| command.to_string())
            .collect();
        ::schemars::json_schema!({ "type": "string", "enum": names })
    }
}

impl Serialize for GeneralCommandType {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for GeneralCommandType {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        value
            .parse()
            .map_err(|_| serde::de::Error::unknown_variant(&value, &[]))
    }
}

/// Reads a list of command names, skipping any that are not a
/// `GeneralCommandType`.
fn deserialize_known_commands<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<GeneralCommandType>, D::Error> {
    let values = Vec::<String>::deserialize(deserializer)?;
    Ok(values
        .iter()
        .filter_map(|v| {
            v.parse()
                .ok()
        })
        .collect())
}

#[dto]
pub struct ClientCapabilitiesDto {
    pub playable_media_types: Vec<String>,
    #[serde(deserialize_with = "deserialize_known_commands")]
    pub supported_commands: Vec<GeneralCommandType>,
    pub supports_media_control: bool,
    pub supports_persistent_identifier: bool,
    #[serde(default)]
    pub device_profile: Option<DeviceProfile>,
    #[serde(default)]
    pub app_store_url: Option<String>,
    #[serde(default)]
    pub icon_url: Option<String>,
}

#[derive(
    ::schemars::JsonSchema,
    Debug,
    Clone,
    PartialEq,
    default2::Default,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "PascalCase")]
pub struct SessionInfoDto {
    pub play_state: Option<PlayerStateInfo>,
    pub additional_users: Vec<serde_json::Value>,
    pub capabilities: Option<ClientCapabilitiesDto>,
    pub remote_end_point: Option<String>,
    pub playable_media_types: Vec<String>,
    pub id: Option<String>,
    #[default(String::new())]
    pub user_id: String,
    pub user_name: Option<String>,
    pub client: Option<String>,
    #[default(Utc::now())]
    pub last_activity_date: DateTime<Utc>,
    #[default(Utc::now())]
    pub last_playback_check_in: DateTime<Utc>,
    pub last_paused_date: Option<DateTime<Utc>>,
    pub device_name: Option<String>,
    pub device_type: Option<String>,
    pub now_playing_item: Option<BaseItemDto>,
    pub now_viewing_item: Option<BaseItemDto>,
    pub device_id: Option<String>,
    pub application_version: Option<String>,
    pub transcoding_info: Option<TranscodingInfo>,
    pub is_active: bool,
    pub supports_media_control: bool,
    pub supports_remote_control: bool,
    #[serde(default)]
    pub now_playing_queue: Vec<QueueItem>,
    #[serde(default)]
    pub now_playing_queue_full_items: Vec<BaseItemDto>,
    pub has_custom_device_name: bool,
    pub playlist_item_id: Option<String>,
    pub server_id: String,
    pub user_primary_image_tag: Option<String>,
    #[serde(deserialize_with = "deserialize_known_commands")]
    pub supported_commands: Vec<GeneralCommandType>,
}

#[dto]
pub struct PlaybackInfo {
    /// Optional event kind; when absent (legacy payloads) this will be None.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "EventType", default)]
    pub event_type: Option<PlaybackEventKind>,

    pub can_seek: bool,
    pub item_id: Uuid,
    pub session_id: Option<String>,
    pub media_source_id: Option<String>,
    pub audio_stream_index: Option<i32>,
    pub subtitle_stream_index: Option<i32>,
    pub is_paused: bool,
    pub is_muted: bool,
    pub position_ticks: Option<i64>,
    pub playback_start_time_ticks: Option<i64>,
    pub volume_level: Option<i32>,
    pub brightness: Option<i32>,
    pub aspect_ratio: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional")]
    pub play_method: Option<PlayMethod>,
    pub live_stream_id: Option<String>,
    pub play_session_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional")]
    pub repeat_mode: Option<RepeatMode>,
    pub now_playing_queue: Option<Vec<QueueItem>>,
    pub playlist_item_id: Option<String>,
    pub next_media_type: Option<String>,
}

#[derive(
    ::schemars::JsonSchema, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum PlaybackEventKind {
    Start,
    Progress,
    Stop,
}

// Backwards-compatibility type aliases so other crates referring to the old
// names continue to compile until callers are updated. These are deprecated
// but harmless and allow a single type to replace the three legacy structs.
#[deprecated(note = "Use PlaybackInfo instead")]
pub type PlaybackStartInfo = PlaybackInfo;
#[deprecated(note = "Use PlaybackInfo instead")]
pub type PlaybackProgressInfo = PlaybackInfo;
#[deprecated(note = "Use PlaybackInfo instead")]
pub type PlaybackStopInfo = PlaybackInfo;

#[derive(
    ::schemars::JsonSchema, Debug, Default, Clone, PartialEq, Serialize, Deserialize,
)]
#[serde(rename_all = "PascalCase")]
pub struct QueueItem {
    pub id: Uuid,
    #[serde(default)]
    pub playlist_item_id: String,
}

#[derive(
    Copy,
    Serialize,
    Debug,
    Clone,
    Eq,
    PartialEq,
    Deserialize,
    Hash,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[strum(ascii_case_insensitive)]
#[serde(rename_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum ItemFilter {
    IsFolder,
    IsNotFolder,
    #[serde(alias = "IsUnPlayed")]
    IsUnplayed,
    #[serde(alias = "IsPlayed")]
    IsPlayed,
    IsFavorite,
    IsResumable,
    Likes,
    Dislikes,
    IsFavoriteOrLikes,
    /// Remux extension.
    IsWatchlist,
    /// Remux extension.
    IsIgnored,
}

#[derive(
    Copy,
    Serialize,
    Debug,
    Clone,
    Eq,
    PartialEq,
    Deserialize,
    Hash,
    strum_macros::Display,
    strum_macros::EnumString,
    Default,
)]
#[strum(ascii_case_insensitive)]
#[serde(rename_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum MediaType {
    AggregateFolder,
    Audio,
    AudioBook,
    BasePluginFolder,
    Book,
    BoxSet,
    Channel,
    ChannelFolderItem,
    CollectionFolder,
    Episode,
    Folder,
    Genre,
    ManualPlaylistsFolder,
    Movie,
    LiveTvChannel,
    LiveTvProgram,
    MusicAlbum,
    MusicArtist,
    MusicGenre,
    MusicVideo,
    Person,
    Photo,
    PhotoAlbum,
    Playlist,
    PlaylistsFolder,
    Program,
    Recording,
    Season,
    Series,
    Studio,
    Trailer,
    TvChannel,
    TvProgram,
    UserRootFolder,
    UserView,
    Video,
    Year,
    #[default]
    #[serde(rename = "Unknown")]
    Other,
}

#[derive(
    Default,
    Copy,
    Serialize,
    Debug,
    Clone,
    Eq,
    PartialEq,
    Deserialize,
    Hash,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[strum(ascii_case_insensitive)]
#[serde(rename_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum SortOrder {
    #[default]
    Ascending,
    Descending,
}

#[derive(
    Copy,
    Serialize,
    Debug,
    Clone,
    Eq,
    PartialEq,
    Deserialize,
    Hash,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[strum(ascii_case_insensitive)]
#[serde(rename_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum ItemSortBy {
    Default,
    AiredEpisodeOrder,
    Album,
    AlbumArtist,
    Artist,
    DateCreated,
    OfficialRating,
    DatePlayed,
    PremiereDate,
    DigitalReleaseDate,
    StartDate,
    SortName,
    Name,
    Random,
    Runtime,
    CommunityRating,
    ProductionYear,
    PlayCount,
    CriticRating,
    IsFolder,
    IsUnplayed,
    IsPlayed,
    SeriesSortName,
    VideoBitRate,
    AirTime,
    Studio,
    IsFavoriteOrLiked,
    /// Remux extension: when the item was added to the user's watchlist.
    DateWatchlisted,
    DateLastContentAdded,
    SeriesDatePlayed,
    ParentIndexNumber,
    IndexNumber,
    SimilarityScore,
    SearchScore,
    ChannelOrder,
    CatalogOrder,
    DisplayOrder,
    PopularityAllTime,
    PopularityDay,
    PopularityWeek,
    PopularityMonth,
    TrendingWeek,
    TrendingMonth,
}

#[derive(
    Copy,
    Serialize,
    Debug,
    Clone,
    Eq,
    PartialEq,
    Deserialize,
    Hash,
    strum_macros::Display,
    strum_macros::EnumString,
    //  Default,
)]
#[serde(rename_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum Status {
    Continuing,
    Ended,
    Unreleased,
    Released,
}

#[derive(
    Copy,
    Serialize,
    Debug,
    Clone,
    Eq,
    PartialEq,
    Deserialize,
    Hash,
    strum_macros::Display,
)]
#[strum(serialize_all = "PascalCase")]
#[serde(rename_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum ItemFields {
    AirTime,
    CanDelete,
    CanDownload,
    ChannelInfo,
    Chapters,
    Trickplay,
    ChildCount,
    CumulativeRunTimeTicks,
    CustomRating,
    DateCreated,
    DateLastMediaAdded,
    DisplayPreferencesId,
    Etag,
    ExternalUrls,
    Genres,
    HomePageUrl,
    ItemCounts,
    MediaSourceCount,
    MediaSources,
    AlternateMediaSources,
    OriginalTitle,
    Overview,
    ParentId,
    Path,
    People,
    PlayAccess,
    SeriesId,
    SeasonId,
    SeasonName,
    CollectionType,
    LogoImageAspectRatio,
    PremiereDate,
    ProductionLocations,
    ProviderIds,
    PrimaryImageAspectRatio,
    RecursiveItemCount,
    Settings,
    ScreenshotImageTags,
    SeriesPrimaryImage,
    SeriesStudio,
    SortName,
    SpecialEpisodeNumbers,
    Studios,
    Taglines,
    Tags,
    RemoteTrailers,
    MediaStreams,
    SeasonUserData,
    ServiceName,
    ThemeSongIds,
    ThemeVideoIds,
    ExternalEtag,
    PresentationUniqueKey,
    InheritedParentalRatingValue,
    ExternalSeriesId,
    SeriesPresentationUniqueKey,
    DateLastRefreshed,
    DateLastSaved,
    UserData,
    RefreshState,
    ChannelImage,
    EnableMediaSourceDisplay,
    Width,
    Height,
    ExtraIds,
    LocalTrailerCount,
    #[serde(rename = "IsHD")]
    #[strum(serialize = "IsHD")]
    IsHd,
    SpecialFeatureCount,
    OfficialRating,
    CommunityRating,
    CriticRating,
    RunTimeTicks,
    ProductionYear,
    ImageTags,
    BackdropImageTags,
    BasicSyncInfo,
    SeriesName,
    ParentIndexNumber,
    IndexNumber,
    AlbumArtist,
    AlbumArtists,
    Status,
    ParentBackdropItemId,
    ParentBackdropImageTags,
    Id,
    Name,
    Artists,
    AlbumId,
    ArtistItems,
    PrimaryImageTag,
    #[serde(other)]
    Other,
}

impl std::str::FromStr for ItemFields {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        use serde::de::IntoDeserializer;
        let d: serde::de::value::StrDeserializer<serde::de::value::Error> =
            s.into_deserializer();
        Ok(ItemFields::deserialize(d).unwrap_or(ItemFields::Other))
    }
}

#[derive(
    Copy,
    Serialize,
    Debug,
    Clone,
    Eq,
    PartialEq,
    Deserialize,
    Hash,
    strum_macros::Display,
    strum_macros::EnumString,
    Default,
)]
#[serde(rename_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum MediaStreamType {
    /// Jellyfin's default too (the enum's zero value).
    #[default]
    Audio,
    Video,
    Subtitle,
    EmbeddedImage,
    Data,
    Lyric,
}

impl MediaStreamType {
    fn data() -> Self {
        Self::Data
    }
}

#[derive(
    Copy,
    Serialize,
    Debug,
    Clone,
    Eq,
    PartialEq,
    Deserialize,
    Hash,
    strum_macros::Display,
    strum_macros::EnumString,
    // Default,
    ::schemars::JsonSchema,
)]
pub enum VideoRange {
    #[serde(rename = "Unknown")]
    Other,
    #[serde(rename = "SDR")]
    Sdr,
    #[serde(rename = "HDR")]
    Hdr,
}

#[derive(
    Copy,
    Serialize,
    Debug,
    Clone,
    Eq,
    PartialEq,
    Deserialize,
    Hash,
    strum_macros::Display,
    strum_macros::EnumString,
    // Default,
    ::schemars::JsonSchema,
)]
pub enum VideoRangeType {
    #[serde(rename = "Unknown")]
    Other,
    #[serde(rename = "SDR")]
    Sdr,
    #[serde(rename = "HDR10")]
    Hdr10,
    #[serde(rename = "HLG")]
    Hlg,
    #[serde(rename = "DOVI")]
    Dovi,
    #[serde(rename = "DOVIWithHDR10")]
    DoviWithHdr10,
    #[serde(rename = "DOVIWithHLG")]
    DoviWithHlg,
    #[serde(rename = "DOVIWithSDR")]
    DoviWithSdr,
    /// Profile 7: an HDR10 base layer with an enhancement layer.
    #[serde(rename = "DOVIWithEL")]
    DoviWithEl,
    #[serde(rename = "DOVIWithHDR10Plus")]
    DoviWithHdr10Plus,
    #[serde(rename = "DOVIWithELHDR10Plus")]
    DoviWithElHdr10Plus,
    #[serde(rename = "HDR10Plus")]
    Hdr10Plus,
}

impl VideoRangeType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Other => "Unknown",
            Self::Sdr => "SDR",
            Self::Hdr10 => "HDR10",
            Self::Hlg => "HLG",
            Self::Dovi => "DOVI",
            Self::DoviWithHdr10 => "DOVIWithHDR10",
            Self::DoviWithHlg => "DOVIWithHLG",
            Self::DoviWithSdr => "DOVIWithSDR",
            Self::DoviWithEl => "DOVIWithEL",
            Self::DoviWithHdr10Plus => "DOVIWithHDR10Plus",
            Self::DoviWithElHdr10Plus => "DOVIWithELHDR10Plus",
            Self::Hdr10Plus => "HDR10Plus",
        }
    }

    /// The range Jellyfin names `name` (any case).
    pub fn from_jellyfin_name(name: &str) -> Option<Self> {
        [
            Self::Other,
            Self::Sdr,
            Self::Hdr10,
            Self::Hlg,
            Self::Dovi,
            Self::DoviWithHdr10,
            Self::DoviWithHlg,
            Self::DoviWithSdr,
            Self::DoviWithEl,
            Self::DoviWithHdr10Plus,
            Self::DoviWithElHdr10Plus,
            Self::Hdr10Plus,
        ]
        .into_iter()
        .find(|range| {
            range
                .as_str()
                .eq_ignore_ascii_case(name)
        })
    }

    /// Whether the stream carries Dolby Vision.
    pub fn is_dolby_vision(&self) -> bool {
        matches!(
            self,
            Self::Dovi
                | Self::DoviWithHdr10
                | Self::DoviWithHlg
                | Self::DoviWithSdr
                | Self::DoviWithEl
                | Self::DoviWithHdr10Plus
                | Self::DoviWithElHdr10Plus
        )
    }

    /// The ranges a player without Dolby Vision (or HDR10+) shows the stream
    /// as, from its base layer: a Dolby Vision file with an HDR10 base layer
    /// plays as HDR10 there. Plain Dolby Vision has no such layer.
    pub fn fallbacks(&self) -> &'static [VideoRangeType] {
        match self {
            Self::Hdr10Plus | Self::DoviWithHdr10 | Self::DoviWithEl => {
                &[VideoRangeType::Hdr10]
            }
            Self::DoviWithHdr10Plus | Self::DoviWithElHdr10Plus => {
                &[VideoRangeType::Hdr10Plus, VideoRangeType::Hdr10]
            }
            Self::DoviWithHlg => &[VideoRangeType::Hlg],
            Self::DoviWithSdr => &[VideoRangeType::Sdr],
            _ => &[],
        }
    }
}

#[derive(
    ::schemars::JsonSchema, Debug, Clone, PartialEq, Serialize, Deserialize, Default,
)]
pub struct TaskRemuxExt {
    pub destructive: bool,
}

#[dto]
pub struct TaskInfo {
    pub name: String,
    pub state: Option<String>,
    pub current_progress_percentage: Option<f64>,
    pub id: String,
    pub last_execution_result: Option<TaskResult>,
    pub triggers: Option<Vec<TaskTriggerInfo>>,
    pub description: Option<String>,
    pub short_description: Option<String>,
    pub category: Option<String>,
    pub is_hidden: Option<bool>,
    pub is_enabled: Option<bool>,
    pub key: Option<String>,
    pub last_execution_date: Option<String>,
    pub can_be_terminated: Option<bool>,
    pub can_be_deleted: Option<bool>,
    #[serde(rename = "remux")]
    pub remux: Option<TaskRemuxExt>,
}

#[dto]
pub struct TaskResult {
    pub status: Option<String>,
    pub name: Option<String>,
    pub id: Option<String>,
    pub key: Option<String>,
    pub error_message: Option<String>,
    pub long_error_message: Option<String>,
    pub start_time_utc: Option<String>,
    pub end_time_utc: Option<String>,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    strum_macros::Display,
    strum_macros::EnumIter,
    strum_macros::EnumString,
)]
#[strum(serialize_all = "PascalCase")]
#[serde(rename_all = "PascalCase")]
pub enum TaskTriggerInfoType {
    DailyTrigger,
    WeeklyTrigger,
    IntervalTrigger,
    StartupTrigger,
}

impl TryFrom<String> for TaskTriggerInfoType {
    type Error = strum::ParseError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.as_str()
            .try_into()
    }
}

#[dto]
pub struct TaskTriggerInfo {
    pub r#type: Option<String>,
    pub time_of_day_ticks: Option<i64>,
    pub interval_ticks: Option<i64>,
    pub day_of_week: Option<String>,
    pub max_runtime_ticks: Option<i64>,
}

#[dto]
pub struct TaskQueryResult {
    pub items: Vec<TaskInfo>,
    pub total_record_count: i64,
}

#[derive(
    Copy,
    Serialize,
    Debug,
    Clone,
    Eq,
    PartialEq,
    Deserialize,
    Hash,
    strum_macros::Display,
    strum_macros::EnumString,
    // Default,
    ::schemars::JsonSchema,
)]
pub enum CollectionType {
    #[serde(rename = "movies")]
    Movies,
    #[serde(rename = "tvshows")]
    Tvshows,
    #[serde(rename = "mixed")]
    Mixed,
    #[serde(rename = "music")]
    Music,
    #[serde(rename = "musicvideos")]
    Musicvideos,
    #[serde(rename = "trailers")]
    Trailers,
    #[serde(rename = "homevideos")]
    Homevideos,
    #[serde(rename = "boxsets")]
    Boxsets,
    #[serde(rename = "books")]
    Books,
    #[serde(rename = "photos")]
    Photos,
    #[serde(rename = "livetv")]
    Livetv,
    #[serde(rename = "playlists")]
    Playlists,
    #[serde(rename = "folders")]
    Folders,
    /// Also any type this build doesn't know. Serde wants it last.
    #[serde(rename = "unknown", other)]
    Other,
}

#[query]
#[derive(Debug, Default)]
pub struct HlsVideoQuery {
    #[serde(alias = "playSessionId")]
    pub play_session_id: Option<String>,
    #[serde(alias = "mediaSourceId")]
    pub media_source_id: Option<Uuid>,
    pub video_codec: Option<String>,
    /// Sample-entry fourcc for an HEVC stream copy (`hvc1`/`hev1`), resolved
    /// from the client's DeviceProfile at PlaybackInfo time and carried here
    /// because the profile isn't available on this request.
    pub video_codec_tag: Option<String>,
    pub audio_codec: Option<String>,
    /// `ts` or `mp4`: the HLS segment container PlaybackInfo picked from the
    /// client's transcoding profiles, carried here as in Jellyfin.
    pub segment_container: Option<String>,
    pub segment_length: Option<i32>,
    pub start_time_ticks: Option<i64>,
    pub max_width: Option<i32>,
    pub max_height: Option<i32>,
    pub video_bit_rate: Option<i32>,
    pub audio_bit_rate: Option<i32>,
    pub audio_stream_index: Option<i32>,
    pub subtitle_stream_index: Option<i32>,
    pub subtitle_method: Option<SubtitleDeliveryMethod>,
    pub max_streaming_bitrate: Option<i64>,
    /// Channel cap for re-encoded audio the client asked for at PlaybackInfo
    /// time, carried on the transcoding URL like Jellyfin does.
    pub transcoding_max_audio_channels: Option<i64>,
    pub max_audio_channels: Option<i64>,
    pub transcode_reasons: Option<String>,
    /// Cumulative runtime ticks up to the start of this segment.
    #[serde(alias = "runtimeTicks")]
    pub runtime_ticks: Option<i64>,
    /// Length of this segment in ticks.
    #[serde(alias = "actualSegmentLengthTicks")]
    pub actual_segment_length_ticks: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct NetworkConfiguration {
    pub require_https: Option<bool>,
    pub base_url: Option<String>,
    pub public_https_port: Option<i32>,
    pub http_server_port_number: Option<i32>,
    pub https_port_number: Option<i32>,
    pub enable_https: Option<bool>,
    pub is_port_authorized: Option<bool>,
    pub auto_discovery: Option<bool>,
    pub enable_u_pn_p: Option<bool>,
    pub enable_i_pv4: Option<bool>,
    pub enable_i_pv6: Option<bool>,
    pub internal_http_port: Option<i32>,
    pub internal_https_port: Option<i32>,
    pub public_http_port: Option<i32>,
    pub local_network_subnets: Option<Vec<String>>,
    pub local_network_addresses: Option<Vec<String>>,
    pub known_proxies: Option<Vec<String>>,
    pub ignore_virtual_interfaces: Option<bool>,
    pub virtual_interface_names: Option<Vec<String>>,
    pub enable_published_server_uri_by_request: Option<bool>,
    pub published_server_uri_by_subnet: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct AuthenticationInfo {
    pub access_token: Option<String>,
    pub app_name: Option<String>,
    pub date_created: Option<chrono::DateTime<chrono::Utc>>,
    pub is_active: Option<bool>,
}

#[dto]
pub struct SearchHint {
    pub id: Uuid,
    pub item_id: Uuid,
    pub name: Option<String>,
    pub matched_term: Option<String>,
    pub index_number: Option<i64>,
    pub production_year: Option<i64>,
    pub parent_index_number: Option<i64>,
    pub primary_image_tag: Option<String>,
    pub thumb_image_item_id: Option<Uuid>,
    pub thumb_image_tag: Option<String>,
    pub backdrop_image_item_id: Option<Uuid>,
    pub backdrop_image_tag: Option<String>,
    #[serde(rename = "Type")]
    pub type_: MediaType,
    pub is_folder: Option<bool>,
    pub run_time_ticks: Option<i64>,
    pub media_type: Option<String>,
    pub series_id: Option<Uuid>,
    pub series_name: Option<String>,
    pub album: Option<String>,
    pub album_id: Option<Uuid>,
    pub album_artist: Option<String>,
    pub artists: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SearchHintResult {
    pub search_hints: Vec<SearchHint>,
    pub total_record_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UtcTimeResponse {
    pub request_reception_time: DateTime<Utc>,
    pub response_transmission_time: DateTime<Utc>,
}

#[dto]
pub struct QueryFilters {
    pub genres: Option<Vec<NameIdPair>>,
    pub tags: Option<Vec<String>>,
}

#[dto]
pub struct ExternalIdInfo {
    pub name: String,
    pub key: String,
    #[serde(rename = "Type")]
    pub type_: Option<String>,
    pub url_format_string: Option<String>,
}

#[dto]
pub struct RemoteImageInfo {
    pub provider_name: Option<String>,
    pub url: Option<String>,
    pub thumbnail_url: Option<String>,
    #[serde(rename = "Type")]
    pub type_: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

#[dto]
pub struct RemoteImageResult {
    pub images: Option<Vec<RemoteImageInfo>>,
    pub total_record_count: i64,
    pub providers: Option<Vec<String>>,
}

#[query]
#[derive(Debug, Default)]
pub struct SearchHintsQuery {
    pub search_term: Option<String>,
    pub start_index: Option<u32>,
    pub limit: Option<u32>,
    pub user_id: Option<Uuid>,
    #[serde(deserialize_with = "deserialize_separated_str", default)]
    pub include_item_types: Option<Vec<MediaType>>,
    #[serde(deserialize_with = "deserialize_separated_str", default)]
    pub exclude_item_types: Option<Vec<MediaType>>,
    #[serde(deserialize_with = "deserialize_separated_str", default)]
    pub media_types: Option<Vec<MediaType>>,
    pub parent_id: Option<Uuid>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub is_movie: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub is_series: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub is_news: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub is_kids: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub is_sports: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub include_people: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub include_media: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub include_artists: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub include_genres: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_option_bool_from_anything")]
    pub include_studios: Option<bool>,
}

#[dto]
pub struct TunerHostInfo {
    pub id: Option<String>,
    pub url: Option<String>,
    #[serde(rename = "FriendlyName")]
    pub friendly_name: Option<String>,
    #[serde(rename = "Type")]
    pub type_: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub status: Option<String>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpgSourceInfo {
    pub id: Option<String>,
    pub name: String,
    pub url: SourceUrl,
}

#[dto]
pub struct ChannelEditorItem {
    pub id: String,
    pub name: String,
    pub custom_name: Option<String>,
    pub guide_id: Option<String>,
    pub channel_number: Option<i64>,
    pub sort_order: Option<i64>,
    pub enabled: bool,
    pub logo: Option<String>,
    pub group: Option<String>,
    pub country: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PatchChannelRequest {
    pub enabled: Option<bool>,
    pub sort_order: Option<i64>,
    pub custom_name: Option<String>,
    pub guide_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkChannelRequest {
    pub enabled: bool,
    pub search: Option<String>,
}

#[dto]
pub struct IptvChannelsResult {
    pub items: Vec<ChannelEditorItem>,
    pub total_record_count: usize,
}

#[dto]
pub struct ExternalUrl {
    pub name: Option<String>,
    pub url: Option<String>,
}

#[dto]
pub struct LyricLine {
    pub text: String,
    /// Start time in ticks (100-nanosecond units). None for unsynced lyrics.
    pub start: Option<i64>,
}

#[dto]
pub struct LyricMetadata {
    pub artist: Option<String>,
    pub album: Option<String>,
    pub title: Option<String>,
    /// Song length in ticks.
    pub length: Option<i64>,
    pub is_synced: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub struct LyricDto {
    pub metadata: LyricMetadata,
    pub lyrics: Vec<LyricLine>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RemoteLyricInfoDto {
    pub id: String,
    pub provider_name: String,
    pub lyrics: LyricDto,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Serialize,
    Deserialize,
    strum_macros::EnumString,
    strum_macros::Display,
)]
#[serde(rename_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum MediaSegmentType {
    #[serde(rename = "Unknown")]
    Other = 0,
    Commercial = 1,
    Preview = 2,
    Recap = 3,
    Outro = 4,
    Intro = 5,
}

#[derive(
    ::schemars::JsonSchema, Debug, Clone, Default, PartialEq, Serialize, Deserialize,
)]
pub struct Segment {
    pub start_ticks: i64,
    pub end_ticks: i64,
}

#[derive(
    ::schemars::JsonSchema, Debug, Clone, Default, PartialEq, Serialize, Deserialize,
)]
pub struct MediaSegments {
    pub intro: Option<Segment>,
    pub outro: Option<Segment>,
    pub recap: Option<Segment>,
    pub preview: Option<Segment>,
    pub commercial: Option<Segment>,
}

impl MediaSegments {
    pub fn is_empty(&self) -> bool {
        self.intro
            .is_none()
            && self
                .outro
                .is_none()
            && self
                .recap
                .is_none()
            && self
                .preview
                .is_none()
            && self
                .commercial
                .is_none()
    }

    /// Fill types that are `None` in `self` from `other`. Existing values are kept.
    pub fn merge_from(&mut self, other: MediaSegments) {
        if self
            .intro
            .is_none()
        {
            self.intro = other.intro;
        }
        if self
            .outro
            .is_none()
        {
            self.outro = other.outro;
        }
        if self
            .recap
            .is_none()
        {
            self.recap = other.recap;
        }
        if self
            .preview
            .is_none()
        {
            self.preview = other.preview;
        }
        if self
            .commercial
            .is_none()
        {
            self.commercial = other.commercial;
        }
    }

    /// Expand into a flat list of `(type, segment)` pairs, ordered by start tick.
    pub fn to_pairs(&self) -> Vec<(MediaSegmentType, &Segment)> {
        let mut pairs: Vec<(MediaSegmentType, &Segment)> = [
            self.intro
                .as_ref()
                .map(|s| (MediaSegmentType::Intro, s)),
            self.outro
                .as_ref()
                .map(|s| (MediaSegmentType::Outro, s)),
            self.recap
                .as_ref()
                .map(|s| (MediaSegmentType::Recap, s)),
            self.preview
                .as_ref()
                .map(|s| (MediaSegmentType::Preview, s)),
            self.commercial
                .as_ref()
                .map(|s| (MediaSegmentType::Commercial, s)),
        ]
        .into_iter()
        .flatten()
        .collect();
        pairs.sort_by_key(|(_, s)| s.start_ticks);
        pairs
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct MediaSegmentDto {
    pub id: Uuid,
    pub item_id: Uuid,
    pub r#type: MediaSegmentType,
    pub start_ticks: i64,
    pub end_ticks: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PlaylistCreationResult {
    pub id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CreatePlaylistDto {
    pub name: Option<String>,
    #[serde(default)]
    pub ids: Vec<Uuid>,
    pub user_id: Option<Uuid>,
    pub media_type: Option<MediaType>,
    pub is_public: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UpdatePlaylistDto {
    pub name: Option<String>,
    pub ids: Option<Vec<Uuid>>,
    pub is_public: Option<bool>,
}

impl Endpoint for PublicSystemInfo {
    type Output = PublicSystemInfo;

    fn path(&self) -> String {
        "/system/info/public".into()
    }
}

/// `GET /system/info`. `ProgramDataPath` is filled for admins only.
#[derive(Debug, Clone, Default, Serialize)]
pub struct GetSystemInfo;

impl Endpoint for GetSystemInfo {
    type Output = SystemInfo;

    fn path(&self) -> String {
        "/system/info".into()
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RestartServer;

impl Endpoint for RestartServer {
    type Output = serde_json::Value;

    fn path(&self) -> String {
        "/system/restart".into()
    }

    fn method(&self) -> Method {
        Method::POST
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize)]
pub struct GetSessions {
    #[serde(rename = "activeWithinSeconds")]
    pub active_within_seconds: Option<i64>,
}

impl Endpoint for GetSessions {
    type Output = Vec<SessionInfoDto>;

    fn path(&self) -> String {
        "/sessions".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize)]
pub struct GetDevices {
    #[serde(rename = "userId")]
    pub user_id: Option<Uuid>,
    #[serde(rename = "startIndex")]
    pub start_index: Option<i64>,
    pub limit: Option<i64>,
    #[serde(rename = "searchTerm")]
    pub search_term: Option<String>,
}

impl Endpoint for GetDevices {
    type Output = QueryResult<DeviceInfo>;

    fn path(&self) -> String {
        "/devices".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteDevice {
    pub id: String,
}

impl Endpoint for DeleteDevice {
    type Output = ();

    fn path(&self) -> String {
        "/devices".into()
    }

    fn method(&self) -> Method {
        Method::DELETE
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PatchDeviceRequest {
    pub four_k: FourKSupport,
}

#[derive(Debug, Clone, Serialize)]
pub struct PatchDevice {
    pub id: String,
    #[serde(rename = "userId")]
    pub user_id: Uuid,
    #[serde(skip)]
    pub patch: PatchDeviceRequest,
}

impl Endpoint for PatchDevice {
    type Output = ();

    fn path(&self) -> String {
        "/remux/devices".into()
    }

    fn method(&self) -> Method {
        Method::PATCH
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }

    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.patch).unwrap_or_default())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteUserDevices {
    #[serde(rename = "userId")]
    pub user_id: Uuid,
}

impl Endpoint for DeleteUserDevices {
    type Output = ();

    fn path(&self) -> String {
        "/devices".into()
    }

    fn method(&self) -> Method {
        Method::DELETE
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize)]
pub struct GetActivityLog {
    #[serde(rename = "startIndex")]
    pub start_index: Option<i64>,
    pub limit: Option<i64>,
    #[serde(rename = "searchTerm")]
    pub search_term: Option<String>,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    Serialize,
    Deserialize,
    strum_macros::EnumString,
    strum_macros::Display,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[derive(::schemars::JsonSchema)]
pub enum LogLevel {
    #[default]
    All,
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct LogEntry {
    pub timestamp: String,
    pub level: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct LogsResult {
    pub entries: Vec<LogEntry>,
    pub has_more: bool,
}

#[skip_serializing_none]
#[derive(::schemars::JsonSchema, Debug, Clone, Default, Serialize, Deserialize)]
pub struct GetLogs {
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    #[serde(default)]
    pub level: LogLevel,
    pub search: Option<String>,
}

impl Endpoint for GetLogs {
    type Output = LogsResult;

    fn path(&self) -> String {
        "/remux/logs".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[cfg(test)]
mod log_query_tests {
    use super::{GetLogs, LogLevel};

    #[test]
    fn query_round_trips_typed_log_level_and_pagination() {
        let query = GetLogs {
            limit: Some(200),
            offset: Some(200),
            level: LogLevel::Warn,
            search: None,
        };
        let encoded = serde_urlencoded::to_string(&query).unwrap();
        assert_eq!(encoded, "limit=200&offset=200&level=warn");
        let decoded: GetLogs = serde_urlencoded::from_str(&encoded).unwrap();
        assert_eq!(decoded.limit, Some(200));
        assert_eq!(decoded.offset, Some(200));
        assert_eq!(decoded.level, LogLevel::Warn);
        assert_eq!(decoded.search, None);
    }
}

impl Endpoint for GetActivityLog {
    type Output = ActivityLogResult;

    fn path(&self) -> String {
        "/system/activitylog/entries".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize)]
pub struct GetScheduledTasks {
    #[serde(rename = "isHidden")]
    pub is_hidden: Option<bool>,
}

impl Endpoint for GetScheduledTasks {
    type Output = Vec<TaskInfo>;

    fn path(&self) -> String {
        "/scheduledtasks".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[derive(Debug, Clone)]
pub struct GetTask {
    pub task_id: String,
}

impl Endpoint for GetTask {
    type Output = TaskInfo;

    fn path(&self) -> String {
        format!("/scheduledtasks/{}", self.task_id)
    }
}

#[derive(Debug, Clone)]
pub struct GetJellyfinItemsByIds {
    pub ids: Vec<String>,
}

impl Endpoint for GetJellyfinItemsByIds {
    type Output = QueryResult<JellyfinItem>;

    fn path(&self) -> String {
        "/Items".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        #[derive(Serialize)]
        #[serde(rename_all = "PascalCase")]
        struct Q<'a> {
            #[serde(serialize_with = "serialize_comma")]
            ids: &'a [String],
            fields: &'static str,
        }
        Q {
            ids: &self.ids,
            fields: "ProviderIds",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetJellyfinUsers;

impl Endpoint for GetJellyfinUsers {
    type Output = Vec<JellyfinUserDto>;

    fn path(&self) -> String {
        "/Users".into()
    }
}

#[derive(Debug, Clone)]
pub struct GetJellyfinUserItems {
    pub user_id: String,
    pub filter: &'static str,
    pub start_index: i32,
    pub limit: i32,
}

impl Endpoint for GetJellyfinUserItems {
    type Output = QueryResult<JellyfinItem>;

    fn path(&self) -> String {
        format!("/Users/{}/Items", self.user_id)
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        #[derive(Serialize)]
        #[serde(rename_all = "PascalCase")]
        struct Q<'a> {
            recursive: bool,
            fields: &'static str,
            include_item_types: &'static str,
            filters: &'a str,
            start_index: i32,
            limit: i32,
        }
        Q {
            recursive: true,
            fields: "ProviderIds,SeriesProviderIds,UserData,SeriesId,Overview,ProductionYear,RunTimeTicks",
            include_item_types: "Movie,Series,Episode",
            filters: self.filter,
            start_index: self.start_index,
            limit: self.limit,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StartTask {
    pub task_id: String,
}

impl Endpoint for StartTask {
    type Output = ();

    fn path(&self) -> String {
        format!("/scheduledtasks/running/{}", self.task_id)
    }

    fn method(&self) -> Method {
        Method::POST
    }
}

#[derive(Debug, Clone)]
pub struct StopTask {
    pub task_id: String,
}

impl Endpoint for StopTask {
    type Output = ();

    fn path(&self) -> String {
        format!("/scheduledtasks/running/{}", self.task_id)
    }

    fn method(&self) -> Method {
        Method::DELETE
    }
}

#[derive(Debug, Clone)]
pub struct UpdateTaskTriggers {
    pub task_id: String,
    pub triggers: Vec<TaskTriggerInfo>,
}

impl Endpoint for UpdateTaskTriggers {
    type Output = ();
    fn path(&self) -> String {
        format!("/scheduledtasks/{}/triggers", self.task_id)
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.triggers).unwrap_or_default())
    }
}

// --- Stremio endpoints ---

#[derive(Debug, Clone, Default)]
pub struct GetStremioCatalogs;

impl Endpoint for GetStremioCatalogs {
    type Output = Vec<StremioManifestCatalogInfo>;
    fn path(&self) -> String {
        "/stremio/catalogs".into()
    }
}

#[derive(Debug, Clone)]
pub struct UpdateStremioCatalogSettings {
    pub payload: UpdateStremioCatalogSettingsPayload,
}

impl Endpoint for UpdateStremioCatalogSettings {
    type Output = ();
    fn path(&self) -> String {
        "/stremio/catalogs".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.payload).unwrap_or_default())
    }
}

// --- Catalog playlist (remote import source) endpoints ---

#[derive(Debug, Clone, Default)]
pub struct GetCatalogPlaylists;

impl Endpoint for GetCatalogPlaylists {
    type Output = Vec<PlaylistInfo>;
    fn path(&self) -> String {
        "/catalog-playlists".into()
    }
}

#[derive(Debug, Clone)]
pub struct CreateCatalogPlaylist {
    pub payload: CreatePlaylistPayload,
}

impl Endpoint for CreateCatalogPlaylist {
    type Output = PlaylistInfo;
    fn path(&self) -> String {
        "/catalog-playlists".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.payload).unwrap_or_default())
    }
}

#[derive(Debug, Clone)]
pub struct DeleteCatalogPlaylist {
    pub id: String,
}

impl Endpoint for DeleteCatalogPlaylist {
    type Output = ();
    fn path(&self) -> String {
        format!("/catalog-playlists/{}", self.id)
    }
    fn method(&self) -> Method {
        Method::DELETE
    }
}

#[derive(Debug, Clone)]
pub struct UpdateCatalogPlaylistSettings {
    pub id: String,
    pub payload: UpdatePlaylistSettingsPayload,
}

impl Endpoint for UpdateCatalogPlaylistSettings {
    type Output = ();
    fn path(&self) -> String {
        format!("/catalog-playlists/{}", self.id)
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.payload).unwrap_or_default())
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetItems(pub GetItemsQuery);

impl Endpoint for GetItems {
    type Output = QueryResult<BaseItemDto>;

    fn path(&self) -> String {
        "/items".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        &self.0
    }
}

/// Local DB title-contains search for a specific media kind (Genre, Studio, Person, …).
/// Sends `SearchTerm=local:{query}` so the server skips AIO and queries the DB directly.
#[derive(Debug, Clone)]
pub struct GetLocalSuggestions {
    pub kind: String,
    pub search_term: String,
}

impl Endpoint for GetLocalSuggestions {
    type Output = QueryResult<BaseItemDto>;

    fn path(&self) -> String {
        "/items".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        #[derive(Serialize)]
        struct Q<'a> {
            #[serde(rename = "IncludeItemTypes")]
            kind: &'a str,
            #[serde(rename = "SearchTerm")]
            search_term: String,
            #[serde(rename = "Limit")]
            limit: u32,
        }
        Q {
            kind: &self.kind,
            search_term: format!("local:{}", self.search_term),
            limit: 25,
        }
    }
}

/// Fetch distinct tag suggestions from the local DB, optionally filtered.
#[derive(Debug, Clone, Default, Serialize)]
pub struct GetTagSuggestions {
    #[serde(rename = "SearchTerm", skip_serializing_if = "String::is_empty")]
    pub search_term: String,
}

impl Endpoint for GetTagSuggestions {
    type Output = Vec<String>;

    fn path(&self) -> String {
        "/items/tags".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

/// Fetch distinct certification values, optionally filtered.
#[derive(Debug, Clone, Default, Serialize)]
pub struct GetCertificationSuggestions {
    #[serde(rename = "SearchTerm", skip_serializing_if = "String::is_empty")]
    pub search_term: String,
}

impl Endpoint for GetCertificationSuggestions {
    type Output = Vec<String>;

    fn path(&self) -> String {
        "/items/certifications".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

/// Fetch distinct production country names from the local media DB, optionally filtered.
#[derive(Debug, Clone, Default, Serialize)]
pub struct GetCountrySuggestions {
    #[serde(rename = "SearchTerm", skip_serializing_if = "String::is_empty")]
    pub search_term: String,
}

impl Endpoint for GetCountrySuggestions {
    type Output = Vec<String>;

    fn path(&self) -> String {
        "/items/countries".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

/// Fetch distinct original_language codes from the local media DB, optionally filtered.
#[derive(Debug, Clone, Default, Serialize)]
pub struct GetLanguageSuggestions {
    #[serde(rename = "SearchTerm", skip_serializing_if = "String::is_empty")]
    pub search_term: String,
}

impl Endpoint for GetLanguageSuggestions {
    type Output = Vec<String>;

    fn path(&self) -> String {
        "/items/languages".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

/// Fetch the full ISO 3166-1 country list from the locale endpoint.
/// The client filters by name/alpha2 locally (only ~250 entries).
#[derive(Debug, Clone, Default)]
pub struct GetCountries;

impl Endpoint for GetCountries {
    type Output = Vec<CountryInfo>;

    fn path(&self) -> String {
        "/localization/countries".into()
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetCultures;

impl Endpoint for GetCultures {
    type Output = Vec<CultureDto>;

    fn path(&self) -> String {
        "/localization/cultures".into()
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetParentalRatings;

impl Endpoint for GetParentalRatings {
    type Output = Vec<ParentalRating>;

    fn path(&self) -> String {
        "/localization/parentalratings".into()
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetVirtualFolders;

impl Endpoint for GetVirtualFolders {
    type Output = Vec<VirtualFolderInfo>;
    fn path(&self) -> String {
        "/library/virtualfolders".into()
    }
}

#[derive(Debug, Clone)]
pub struct CreateVirtualFolder {
    pub payload: CreateVirtualFolderPayload,
}

impl Endpoint for CreateVirtualFolder {
    type Output = VirtualFolderInfo;
    fn path(&self) -> String {
        "/library/virtualfolders".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.payload).unwrap_or_default())
    }
}

#[derive(Debug, Clone)]
pub struct UpdateVirtualFolder {
    pub payload: UpdateVirtualFolderPayload,
}

impl Endpoint for UpdateVirtualFolder {
    type Output = ();
    fn path(&self) -> String {
        "/library/virtualfolders/LibraryOptions".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.payload).unwrap_or_default())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteVirtualFolder {
    pub name: String,
}

impl Endpoint for DeleteVirtualFolder {
    type Output = ();
    fn path(&self) -> String {
        "/library/virtualfolders".into()
    }
    fn method(&self) -> Method {
        Method::DELETE
    }
    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[derive(Debug, Clone)]
pub struct PatchItem {
    pub item_id: String,
    pub payload: PatchItemPayload,
}

impl Endpoint for PatchItem {
    type Output = ();
    fn path(&self) -> String {
        format!("/items/{}", self.item_id)
    }
    fn method(&self) -> Method {
        Method::PATCH
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.payload).unwrap_or_default())
    }
}

/// Upload an image for a library item (POST /Items/{id}/Images/{type}).
/// Bytes are sent as-is with the given content-type header.
#[derive(Debug, Clone)]
pub struct UploadItemImage {
    pub item_id: String,
    pub image_type: String,
    pub bytes: Vec<u8>,
    pub content_type: &'static str,
}

impl Endpoint for UploadItemImage {
    type Output = ();
    fn path(&self) -> String {
        format!("/Items/{}/Images/{}", self.item_id, self.image_type)
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn headers(&self) -> http::HeaderMap {
        let mut map = http::HeaderMap::new();
        if let Ok(v) = http::HeaderValue::from_str(self.content_type) {
            map.insert(http::header::CONTENT_TYPE, v);
        }
        map
    }
    fn body(&self) -> Body {
        Body::Bytes(
            self.bytes
                .clone(),
        )
    }
}

/// Render a collection's generated image from draft, unsaved config/filter —
/// nothing is persisted server-side. Used for the dashboard's live preview so
/// it never has to PATCH the real collection just to see what a change would
/// produce; only the real save action does that.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PreviewCollectionImagePayload {
    pub image_config: CollectionImageConfig,
    pub smart_filter: Option<CollectionFilter>,
}

#[derive(Debug, Clone)]
pub struct PreviewCollectionImage {
    pub item_id: String,
    pub payload: PreviewCollectionImagePayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionImagePreviewResponse {
    pub content_type: String,
    /// Base64-encoded image bytes — the shared HTTP client always reads
    /// responses as JSON text, so raw binary can't go back as the body.
    pub data: String,
}

impl Endpoint for PreviewCollectionImage {
    type Output = CollectionImagePreviewResponse;
    fn path(&self) -> String {
        format!("/items/{}/imagepreview", self.item_id)
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.payload).unwrap_or_default())
    }
}

/// Delete an image for a library item (DELETE /Items/{id}/Images/{type}).
#[derive(Debug, Clone)]
pub struct DeleteItemImage {
    pub item_id: String,
    pub image_type: String,
}

impl Endpoint for DeleteItemImage {
    type Output = ();
    fn path(&self) -> String {
        format!("/Items/{}/Images/{}", self.item_id, self.image_type)
    }
    fn method(&self) -> Method {
        Method::DELETE
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetSystemConfiguration;

impl Endpoint for GetSystemConfiguration {
    type Output = ServerConfiguration;
    fn path(&self) -> String {
        "/system/configuration".into()
    }
}

#[derive(Debug, Clone)]
pub struct UpdateSystemConfiguration {
    pub config: ServerConfiguration,
}

impl Endpoint for UpdateSystemConfiguration {
    type Output = ();
    fn path(&self) -> String {
        "/system/configuration".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.config).unwrap_or_default())
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetEncodingConfiguration;

impl Endpoint for GetEncodingConfiguration {
    type Output = EncodingOptions;
    fn path(&self) -> String {
        "/system/configuration/encoding".into()
    }
}

#[derive(Debug, Clone)]
pub struct UpdateEncodingConfiguration {
    pub config: EncodingOptions,
}

impl Endpoint for UpdateEncodingConfiguration {
    type Output = ();
    fn path(&self) -> String {
        "/system/configuration/encoding".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.config).unwrap_or_default())
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetBrandingConfiguration;

impl Endpoint for GetBrandingConfiguration {
    type Output = BrandingOptions;
    fn path(&self) -> String {
        "/branding/configuration".into()
    }
}

#[derive(Debug, Clone)]
pub struct UpdateBrandingConfiguration {
    pub config: BrandingOptions,
}

impl Endpoint for UpdateBrandingConfiguration {
    type Output = ();
    fn path(&self) -> String {
        "/system/configuration/branding".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.config).unwrap_or_default())
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetIntroConfiguration;

impl Endpoint for GetIntroConfiguration {
    type Output = IntroOptions;
    fn path(&self) -> String {
        "/system/configuration/intro".into()
    }
}

#[derive(Debug, Clone)]
pub struct UpdateIntroConfiguration {
    pub config: IntroOptions,
}

impl Endpoint for UpdateIntroConfiguration {
    type Output = ();
    fn path(&self) -> String {
        "/system/configuration/intro".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.config).unwrap_or_default())
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetStartupConfiguration;

impl Endpoint for GetStartupConfiguration {
    type Output = StartupConfiguration;
    fn path(&self) -> String {
        "/startup/configuration".into()
    }
}

#[derive(Debug, Clone)]
pub struct PostStartupConfiguration {
    pub payload: StartupConfiguration,
}

impl Endpoint for PostStartupConfiguration {
    type Output = ();
    fn path(&self) -> String {
        "/startup/configuration".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.payload).unwrap_or_default())
    }
}

#[derive(Debug, Clone)]
pub struct PostStartupUser {
    pub payload: StartupUser,
}

impl Endpoint for PostStartupUser {
    type Output = ();
    fn path(&self) -> String {
        "/startup/user".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.payload).unwrap_or_default())
    }
}

#[derive(Debug, Clone, Default)]
pub struct PostStartupRemoteAccess;

impl Endpoint for PostStartupRemoteAccess {
    type Output = ();
    fn path(&self) -> String {
        "/startup/remoteaccess".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
}

#[derive(Debug, Clone, Default)]
pub struct PostStartupComplete;

impl Endpoint for PostStartupComplete {
    type Output = ();
    fn path(&self) -> String {
        "/startup/complete".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetItemCounts;

impl Endpoint for GetItemCounts {
    type Output = ItemCounts;
    fn path(&self) -> String {
        "/items/counts".into()
    }
}

#[dto]
pub struct MetricsStatus {
    pub last_updated_days_ago: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct GetMetricsStatus;

impl Endpoint for GetMetricsStatus {
    type Output = MetricsStatus;
    fn path(&self) -> String {
        "/remux/metrics/status".into()
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetCurrentUser;

impl Endpoint for GetCurrentUser {
    type Output = UserDto;
    fn path(&self) -> String {
        "/users/me".into()
    }
}

#[derive(Debug, Clone)]
pub struct UpdateUserConfiguration {
    pub user_id: Uuid,
    pub config: UserConfiguration,
}

impl Endpoint for UpdateUserConfiguration {
    type Output = ();
    fn path(&self) -> String {
        format!("/users/{}/configuration", self.user_id)
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.config).unwrap_or_default())
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetUsers;

impl Endpoint for GetUsers {
    type Output = Vec<UserDto>;
    fn path(&self) -> String {
        "/users".into()
    }
}

#[derive(Debug, Clone)]
pub struct CreateUser {
    pub name: String,
    pub password: String,
}

impl Endpoint for CreateUser {
    type Output = UserDto;
    fn path(&self) -> String {
        "/users/new".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::json!({ "Name": self.name, "Password": self.password }))
    }
}

#[derive(Debug, Clone)]
pub struct DeleteUser {
    pub user_id: Uuid,
}

impl Endpoint for DeleteUser {
    type Output = ();
    fn path(&self) -> String {
        format!("/users/{}", self.user_id)
    }
    fn method(&self) -> Method {
        Method::DELETE
    }
}

#[derive(Debug, Clone)]
pub struct UpdateUser {
    pub user_id: Uuid,
    pub dto: UserDto,
}

impl Endpoint for UpdateUser {
    type Output = ();
    fn path(&self) -> String {
        format!("/users/{}", self.user_id)
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.dto).unwrap_or_default())
    }
}

#[derive(Debug, Clone)]
pub struct UpdateUserPolicy {
    pub user_id: Uuid,
    pub policy: UserPolicy,
}

impl Endpoint for UpdateUserPolicy {
    type Output = ();
    fn path(&self) -> String {
        format!("/users/{}/policy", self.user_id)
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.policy).unwrap_or_default())
    }
}

#[derive(Debug, Clone)]
pub struct AdminSetPassword {
    pub user_id: Uuid,
    pub new_pw: String,
}

impl Endpoint for AdminSetPassword {
    type Output = ();
    fn path(&self) -> String {
        format!("/users/{}/password", self.user_id)
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::json!({ "NewPw": self.new_pw }))
    }
}

impl Endpoint for AuthenticateUserByName {
    type Output = AuthenticateUserByNameResult;

    fn path(&self) -> String {
        "/users/authenticatebyname".into()
    }

    fn method(&self) -> Method {
        Method::POST
    }

    fn body(&self) -> Body {
        Body::Json(serde_json::json!({
            "Username": self.username,
            "Pw": self.pw,
        }))
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetTunerHosts;

impl Endpoint for GetTunerHosts {
    type Output = Vec<TunerHostInfo>;
    fn path(&self) -> String {
        "/livetv/tunerhosts".into()
    }
}

#[derive(Debug, Clone)]
pub struct AddTunerHost {
    pub info: TunerHostInfo,
}

impl Endpoint for AddTunerHost {
    type Output = TunerHostInfo;
    fn path(&self) -> String {
        "/livetv/tunerhosts".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.info).unwrap_or_default())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteTunerHost {
    pub id: String,
}

impl Endpoint for DeleteTunerHost {
    type Output = ();
    fn path(&self) -> String {
        "/livetv/tunerhosts".into()
    }
    fn method(&self) -> Method {
        Method::DELETE
    }
    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetEpgSources;

impl Endpoint for GetEpgSources {
    type Output = Vec<EpgSourceInfo>;
    fn path(&self) -> String {
        "/remux/iptv/epgsources".into()
    }
}

#[derive(Debug, Clone)]
pub struct SaveEpgSource {
    pub info: EpgSourceInfo,
}

impl Endpoint for SaveEpgSource {
    type Output = EpgSourceInfo;
    fn path(&self) -> String {
        "/remux/iptv/epgsources".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.info).unwrap_or_default())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteEpgSource {
    pub id: String,
}

impl Endpoint for DeleteEpgSource {
    type Output = ();
    fn path(&self) -> String {
        "/remux/iptv/epgsources".into()
    }
    fn method(&self) -> Method {
        Method::DELETE
    }
    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize)]
pub struct GetIptvChannels {
    pub limit: u32,
    pub offset: u32,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub search: String,
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub country: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub group: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sort: String,
}

impl Endpoint for GetIptvChannels {
    type Output = IptvChannelsResult;
    fn path(&self) -> String {
        "/remux/iptv/channels".into()
    }
    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetIptvChannelCountries;

#[derive(Debug, Clone, Default)]
pub struct GetIptvChannelGroups;

impl Endpoint for GetIptvChannelCountries {
    type Output = Vec<String>;
    fn path(&self) -> String {
        "/remux/iptv/channels/countries".into()
    }
}

impl Endpoint for GetIptvChannelGroups {
    type Output = Vec<String>;
    fn path(&self) -> String {
        "/remux/iptv/channels/groups".into()
    }
}

#[derive(Debug, Clone)]
pub struct PatchChannel {
    pub id: String,
    pub patch: PatchChannelRequest,
}

impl Endpoint for PatchChannel {
    type Output = ();
    fn path(&self) -> String {
        format!("/remux/iptv/channels/{}", self.id)
    }
    fn method(&self) -> Method {
        Method::PATCH
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.patch).unwrap_or_default())
    }
}

#[derive(Debug, Clone)]
pub struct BulkChannels {
    pub request: BulkChannelRequest,
}

impl Endpoint for BulkChannels {
    type Output = ();
    fn path(&self) -> String {
        "/remux/iptv/channels/bulk".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.request).unwrap_or_default())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AuthorizeQuickConnect {
    #[serde(rename = "Code")]
    pub code: String,
}

impl Endpoint for AuthorizeQuickConnect {
    type Output = bool;

    fn path(&self) -> String {
        "/quickconnect/authorize".into()
    }

    fn method(&self) -> Method {
        Method::POST
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetApiKeys;

impl Endpoint for GetApiKeys {
    type Output = QueryResult<AuthenticationInfo>;
    fn path(&self) -> String {
        "/auth/keys".into()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CreateApiKey {
    pub app: String,
}

impl Endpoint for CreateApiKey {
    type Output = AuthenticationInfo;
    fn path(&self) -> String {
        "/auth/keys".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

#[derive(Debug, Clone)]
pub struct DeleteApiKey {
    pub key: String,
}

impl Endpoint for DeleteApiKey {
    type Output = ();
    fn path(&self) -> String {
        format!("/auth/keys/{}", self.key)
    }
    fn method(&self) -> Method {
        Method::DELETE
    }
}

// --- Addons ---

#[derive(Debug, Clone, Default)]
pub struct ListAddonKinds;

impl Endpoint for ListAddonKinds {
    type Output = Vec<AddonMetadata>;
    fn path(&self) -> String {
        "/addon-kinds".into()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ListAddons;

impl Endpoint for ListAddons {
    type Output = Vec<AddonDto>;
    fn path(&self) -> String {
        "/addons".into()
    }
}

#[derive(Debug, Clone)]
pub struct CreateAddon {
    pub payload: CreateAddonRequest,
}

impl Endpoint for CreateAddon {
    type Output = AddonDto;
    fn path(&self) -> String {
        "/addons".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.payload).unwrap_or_default())
    }
}

#[derive(Debug, Clone)]
pub struct UpdateAddon {
    pub id: Uuid,
    pub payload: UpdateAddonRequest,
}

impl Endpoint for UpdateAddon {
    type Output = AddonDto;
    fn path(&self) -> String {
        format!("/addons/{}", self.id)
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.payload).unwrap_or_default())
    }
}

#[derive(Debug, Clone)]
pub struct DeleteAddon {
    pub id: Uuid,
}

impl Endpoint for DeleteAddon {
    type Output = ();
    fn path(&self) -> String {
        format!("/addons/{}", self.id)
    }
    fn method(&self) -> Method {
        Method::DELETE
    }
}

/// Fetch catalogs for an addon, auto-registering any new ones in the DB.
#[derive(Debug, Clone)]
pub struct GetAddonCatalogs {
    pub id: Uuid,
}

impl Endpoint for GetAddonCatalogs {
    type Output = Vec<AddonCatalogDto>;
    fn path(&self) -> String {
        format!("/addons/{}/catalogs", self.id)
    }
}

/// Batch-update enabled/max_items for an addon's catalogs.
#[derive(Debug, Clone)]
pub struct UpdateAddonCatalogs {
    pub id: Uuid,
    pub payload: Vec<UpdateAddonCatalogRequest>,
}

impl Endpoint for UpdateAddonCatalogs {
    type Output = ();
    fn path(&self) -> String {
        format!("/addons/{}/catalogs", self.id)
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.payload).unwrap_or_default())
    }
}

/// Get the addon override list for a user (ordered by priority).
/// Returns `[]` when the user has no override.
#[derive(Debug, Clone)]
pub struct GetUserAddons {
    pub user_id: Uuid,
}

impl Endpoint for GetUserAddons {
    type Output = Vec<Uuid>;
    fn path(&self) -> String {
        format!("/users/{}/addons", self.user_id)
    }
}

/// Set the addon override list for a user. Send `[]` to clear the override.
#[derive(Debug, Clone)]
pub struct SetUserAddons {
    pub user_id: Uuid,
    pub addon_ids: Vec<Uuid>,
}

impl Endpoint for SetUserAddons {
    type Output = ();
    fn path(&self) -> String {
        format!("/users/{}/addons", self.user_id)
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.addon_ids).unwrap_or_default())
    }
}

/// What a tracking service can be sent, and what a connection is sent.
#[derive(
    strum_macros::EnumString,
    strum_macros::Display,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum MediaTrackerEventKind {
    PlaybackStart,
    PlaybackProgress,
    PlaybackStop,
    MarkPlayed,
    MarkUnplayed,
    MarkFavorite,
    UnmarkFavorite,
    Rating,
}

/// The state of a user's connection to a tracker.
#[derive(
    strum_macros::EnumString,
    strum_macros::Display,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    Serialize,
    Deserialize,
)]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(type_name = "TEXT", rename_all = "snake_case")
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum MediaTrackerStatus {
    #[default]
    Disconnected,
    Connected,
    /// Last sync failed for a reason the user cannot fix.
    Error,
    /// Credentials rejected. The UI offers a reconnect.
    AuthExpired,
}

/// Whether a tracker's last failure was a blip (retryable) or needs
/// attention (permanent).
#[derive(
    strum_macros::EnumString,
    strum_macros::Display,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
)]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(type_name = "TEXT", rename_all = "snake_case")
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum MediaTrackerErrorKind {
    Retryable,
    Permanent,
}

/// How a tracker signs in, which decides the connect UI.
#[derive(
    strum_macros::EnumString,
    strum_macros::Display,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
)]
pub enum TrackerAuthFlow {
    /// The user pastes a value, described by `connect_fields`.
    #[serde(rename = "token")]
    #[strum(serialize = "token")]
    Token,
    /// The user enters a code on the provider's site; the server polls.
    #[serde(rename = "oauth_device_code")]
    #[strum(serialize = "oauth_device_code")]
    OAuthDeviceCode,
    /// Redirect plus callback. Needs a publicly reachable server.
    #[serde(rename = "oauth_redirect")]
    #[strum(serialize = "oauth_redirect")]
    OAuthRedirect,
}

/// A user's connection to one enabled tracker addon (#207), as listed by
/// `GET /remux/users/{id}/trackers`. Addons the user has not connected are
/// listed too, as `Disconnected`, so a client knows what it can offer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackerConnection {
    pub addon_id: Uuid,
    pub name: String,
    /// Which connect UI to show.
    pub auth_flow: TrackerAuthFlow,
    /// For `token`: the form to fill in, sent back keyed by field id.
    #[serde(default)]
    pub connect_fields: Vec<AddonOption>,
    pub status: MediaTrackerStatus,
    pub last_success_at: Option<NaiveDateTime>,
    pub last_error_at: Option<NaiveDateTime>,
    pub last_error: Option<String>,
    pub last_error_kind: Option<MediaTrackerErrorKind>,
    /// What the tracker can be sent.
    #[serde(default)]
    pub supported_events: Vec<MediaTrackerEventKind>,
    /// What this connection is sent. Empty turns pushing off. Before a
    /// connection exists, what a new one would be sent.
    #[serde(default)]
    pub event_filters: Vec<MediaTrackerEventKind>,
    /// Whether an item no longer watched on the tracker is un-played here,
    /// when an earlier import found it watched there. Off by default.
    #[serde(default)]
    pub mirror_unwatched: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackerDeviceCode {
    pub verification_url: String,
    pub user_code: String,
    /// Send back to the poll endpoint.
    pub poll_token: String,
    /// Seconds. Poll no faster than this.
    pub interval: u64,
    /// Seconds until the code expires.
    pub expires_in: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackerDevicePollStatus {
    /// Not approved yet. Poll again after `interval`.
    Pending,
    /// Declined or expired. Start over.
    Denied,
    Connected,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackerDevicePoll {
    pub status: TrackerDevicePollStatus,
    /// Set once `connected`.
    pub connection: Option<TrackerConnection>,
}

#[derive(Debug, Clone)]
pub struct GetUserTrackers {
    pub user_id: Uuid,
}

impl Endpoint for GetUserTrackers {
    type Output = Vec<TrackerConnection>;
    fn path(&self) -> String {
        format!("/remux/users/{}/trackers", self.user_id)
    }
}

/// Connects a tracker that signs in with a pasted token. `fields` holds its
/// `connectFields`, keyed by id.
#[derive(Debug, Clone)]
pub struct ConnectTrackerWithToken {
    pub user_id: Uuid,
    pub addon_id: Uuid,
    pub fields: serde_json::Value,
}

impl Endpoint for ConnectTrackerWithToken {
    type Output = TrackerConnection;
    fn path(&self) -> String {
        format!(
            "/remux/users/{}/trackers/{}/token",
            self.user_id, self.addon_id
        )
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(
            self.fields
                .clone(),
        )
    }
}

#[derive(Debug, Clone)]
pub struct BeginTrackerDeviceCode {
    pub user_id: Uuid,
    pub addon_id: Uuid,
}

impl Endpoint for BeginTrackerDeviceCode {
    type Output = TrackerDeviceCode;
    fn path(&self) -> String {
        format!(
            "/remux/users/{}/trackers/{}/device",
            self.user_id, self.addon_id
        )
    }
    fn method(&self) -> Method {
        Method::POST
    }
}

#[derive(Debug, Clone)]
pub struct PollTrackerDeviceCode {
    pub user_id: Uuid,
    pub addon_id: Uuid,
    pub poll_token: String,
}

impl Endpoint for PollTrackerDeviceCode {
    type Output = TrackerDevicePoll;
    fn path(&self) -> String {
        format!(
            "/remux/users/{}/trackers/{}/device/poll",
            self.user_id, self.addon_id
        )
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::json!({ "pollToken": self.poll_token }))
    }
}

/// Chooses which events a connection is sent.
#[derive(Debug, Clone)]
pub struct SetTrackerEvents {
    pub user_id: Uuid,
    pub addon_id: Uuid,
    pub event_filters: Vec<MediaTrackerEventKind>,
}

impl Endpoint for SetTrackerEvents {
    type Output = TrackerConnection;
    fn path(&self) -> String {
        format!("/remux/users/{}/trackers/{}", self.user_id, self.addon_id)
    }
    fn method(&self) -> Method {
        Method::PUT
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::json!({ "eventFilters": self.event_filters }))
    }
}

#[derive(Debug, Clone)]
pub struct DisconnectTracker {
    pub user_id: Uuid,
    pub addon_id: Uuid,
}

impl Endpoint for DisconnectTracker {
    type Output = ();
    fn path(&self) -> String {
        format!("/remux/users/{}/trackers/{}", self.user_id, self.addon_id)
    }
    fn method(&self) -> Method {
        Method::DELETE
    }
}

#[derive(
    ::schemars::JsonSchema, Clone, Debug, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum StreamResolution {
    #[serde(rename = "2160p")]
    R2160p,
    #[serde(rename = "1080p")]
    R1080p,
    #[serde(rename = "720p")]
    R720p,
    #[serde(rename = "480p")]
    R480p,
    #[serde(rename = "360p")]
    R360p,
    #[serde(rename = "unknown")]
    Other,
}

impl StreamResolution {
    pub fn label(&self) -> &'static str {
        match self {
            Self::R2160p => "2160p",
            Self::R1080p => "1080p",
            Self::R720p => "720p",
            Self::R480p => "480p",
            Self::R360p => "360p",
            Self::Other => "Unknown",
        }
    }

    pub fn from_hunch(s: &str) -> Option<Self> {
        match s {
            "2160p" => Some(Self::R2160p),
            "1080p" => Some(Self::R1080p),
            "720p" => Some(Self::R720p),
            "480p" => Some(Self::R480p),
            "360p" => Some(Self::R360p),
            _ => None,
        }
    }

    pub fn all() -> &'static [Self] {
        &[
            Self::R2160p,
            Self::R1080p,
            Self::R720p,
            Self::R480p,
            Self::R360p,
            Self::Other,
        ]
    }
}

#[derive(
    ::schemars::JsonSchema, Clone, Debug, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum StreamQuality {
    BluRayRemux,
    BluRay,
    WebDl,
    WebRip,
    Hdtv,
    Dvd,
    Tv,
    #[serde(rename = "unknown")]
    Other,
}

impl StreamQuality {
    pub fn label(&self) -> &'static str {
        match self {
            Self::BluRayRemux => "Blu-ray Remux",
            Self::BluRay => "Blu-ray",
            Self::WebDl => "WEB-DL",
            Self::WebRip => "WEBRip",
            Self::Hdtv => "HDTV",
            Self::Dvd => "DVD",
            Self::Tv => "TV",
            Self::Other => "Unknown",
        }
    }

    pub fn all() -> &'static [Self] {
        &[
            Self::BluRayRemux,
            Self::BluRay,
            Self::WebDl,
            Self::WebRip,
            Self::Hdtv,
            Self::Dvd,
            Self::Tv,
            Self::Other,
        ]
    }
}

#[derive(
    ::schemars::JsonSchema, Clone, Debug, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum StreamCodec {
    H264,
    H265,
    Vp9,
    Vc1,
    Mpeg2,
    #[serde(rename = "unknown")]
    Other,
}

impl StreamCodec {
    pub fn label(&self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::H265 => "H.265",
            Self::Vp9 => "VP9",
            Self::Vc1 => "VC-1",
            Self::Mpeg2 => "MPEG-2",
            Self::Other => "Unknown",
        }
    }

    pub fn from_hunch(s: &str) -> Option<Self> {
        match s {
            "H.264" => Some(Self::H264),
            "H.265" => Some(Self::H265),
            "VP9" => Some(Self::Vp9),
            "VC-1" => Some(Self::Vc1),
            "MPEG-2" => Some(Self::Mpeg2),
            _ => None,
        }
    }

    pub fn all() -> &'static [Self] {
        &[
            Self::H264,
            Self::H265,
            Self::Vp9,
            Self::Vc1,
            Self::Mpeg2,
            Self::Other,
        ]
    }
}

/// Common audio languages for the stream-group UI, alphabetical by display name.
/// Key = ISO 639-2/B code (`MediaStream.language`), value = display name.
pub fn common_audio_languages() -> &'static [(&'static str, &'static str)] {
    &[
        ("ara", "Arabic"),
        ("chi", "Chinese"),
        ("eng", "English"),
        ("fre", "French"),
        ("ger", "German"),
        ("heb", "Hebrew"),
        ("hin", "Hindi"),
        ("ita", "Italian"),
        ("jpn", "Japanese"),
        ("kor", "Korean"),
        ("pol", "Polish"),
        ("por", "Portuguese"),
        ("ron", "Romanian"),
        ("rus", "Russian"),
        ("spa", "Spanish"),
        ("tur", "Turkish"),
        ("ukr", "Ukrainian"),
        ("vie", "Vietnamese"),
    ]
}

/// ISO 639-2/B code for a language named in English, as add-ons and the
/// release-name parser report the audio languages of a release (e.g.
/// AIOStreams' `parsedFile.languages`: "English", "Spanish", "Latino",
/// "Portuguese (Brazil)"). Regional variants map to their base language
/// ("Latino" is Latin American Spanish). Labels that say the release has more
/// audio than listed ("Multi", "Dual Audio", hunch's `mul` / `und`) map to
/// `mul` / `und`, so callers can tell the list is incomplete. Other labels
/// ("Dubbed", "Original", "Unknown") and unknown names return `None`.
pub fn language_code_from_name(name: &str) -> Option<&'static str> {
    let name = name.trim();
    const INCOMPLETE: &[(&str, &str)] = &[
        ("mul", "mul"),
        ("Multi", "mul"),
        ("Multi Audio", "mul"),
        ("Multi-Audio", "mul"),
        ("Dual Audio", "mul"),
        ("Dual-Audio", "mul"),
        ("Dual Language", "mul"),
        ("und", "und"),
    ];
    if let Some((_, code)) = INCOMPLETE
        .iter()
        .find(|(label, _)| label.eq_ignore_ascii_case(name))
    {
        return Some(code);
    }
    if let Some((code, _)) = common_audio_languages()
        .iter()
        .find(|(_, label)| label.eq_ignore_ascii_case(name))
    {
        return Some(code);
    }
    const OTHER: &[(&str, &str)] = &[
        ("Latino", "spa"),
        ("Portuguese (Brazil)", "por"),
        ("Bengali", "ben"),
        ("Bulgarian", "bul"),
        ("Catalan", "cat"),
        ("Croatian", "hrv"),
        ("Czech", "cze"),
        ("Danish", "dan"),
        ("Dutch", "dut"),
        ("Estonian", "est"),
        ("Finnish", "fin"),
        ("Flemish", "dut"),
        ("nl-be", "dut"),
        ("Greek", "gre"),
        ("Gujarati", "guj"),
        ("Hungarian", "hun"),
        ("Indonesian", "ind"),
        ("Kannada", "kan"),
        ("Latvian", "lav"),
        ("Lithuanian", "lit"),
        ("Malay", "may"),
        ("Malayalam", "mal"),
        ("Marathi", "mar"),
        ("Norwegian", "nor"),
        ("Persian", "per"),
        ("Punjabi", "pan"),
        ("Serbian", "srp"),
        ("Slovak", "slo"),
        ("Slovenian", "slv"),
        ("Swedish", "swe"),
        ("Tamil", "tam"),
        ("Telugu", "tel"),
        ("Thai", "tha"),
    ];
    OTHER
        .iter()
        .find(|(label, _)| label.eq_ignore_ascii_case(name))
        .map(|(_, code)| *code)
}

pub fn normalize_lang_code(code: &str) -> String {
    match code
        .to_ascii_lowercase()
        .as_str()
    {
        "fra" => "fre".to_string(),
        "deu" => "ger".to_string(),
        other => other.to_string(),
    }
}

/// Display name for an ISO 639-2/B code, falling back to the raw code.
pub fn language_label(code: &str) -> String {
    let canon = normalize_lang_code(code);
    common_audio_languages()
        .iter()
        .find(|(c, _)| c.eq_ignore_ascii_case(&canon))
        .map(|(_, name)| (*name).to_string())
        .unwrap_or_else(|| code.to_string())
}

/// Human-readable label for a [`StreamRule::Bitrate`] condition, e.g. `"> 8.00 Mbps"`.
pub fn format_bitrate_rule(op: NumericOp, value: i64) -> String {
    let sym = match op {
        NumericOp::Eq => "=",
        NumericOp::NotEq => "≠",
        NumericOp::Gt => ">",
        NumericOp::Lt => "<",
        NumericOp::Gte => "≥",
        NumericOp::Lte => "≤",
    };
    format!("{sym} {:.2} Mbps", value as f64 / 1_000_000.0)
}

/// Human-readable label for a [`StreamRule::Size`] condition, e.g. `"> 18.63 GiB"`.
pub fn format_size_rule(op: NumericOp, value: i64) -> String {
    let sym = match op {
        NumericOp::Eq => "=",
        NumericOp::NotEq => "≠",
        NumericOp::Gt => ">",
        NumericOp::Lt => "<",
        NumericOp::Gte => "≥",
        NumericOp::Lte => "≤",
    };
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    let (n, unit) = if value.unsigned_abs() >= GIB {
        (value as f64 / GIB as f64, "GiB")
    } else {
        (value as f64 / MIB as f64, "MiB")
    };
    format!("{sym} {n:.2} {unit}")
}

/// One condition in a stream group filter. Mirrors `FilterRule` but for stream attributes.
#[derive(::schemars::JsonSchema, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "field", rename_all = "snake_case")]
pub enum StreamRule {
    Resolution {
        op: SetOp,
        values: Vec<StreamResolution>,
    },
    Quality {
        op: SetOp,
        values: Vec<StreamQuality>,
    },
    Codec {
        op: SetOp,
        values: Vec<StreamCodec>,
    },
    /// Minimum/maximum file size in bytes. A stream with unknown size (`None`)
    /// passes the rule so HTTP/debrid/IPTV sources are not silently dropped.
    Size {
        op: NumericOp,
        value: i64,
    },
    /// Audio track language (ISO 639-2/B code, e.g. "rus", "eng"). Matches if any
    /// audio stream in `probe_data` has a listed language. A stream with no probe
    /// data is judged on the audio languages its add-on reports for the release,
    /// else on those parsed from the release name; when none says anything, it
    /// passes the rule so unprobed sources are not silently dropped. A listed
    /// "Multi" / "Dual Audio" marker means the list is incomplete: a listed
    /// language still matches, but a miss passes through. Probe data wins.
    AudioLanguage {
        op: SetOp,
        values: Vec<String>,
    },
    /// The configured addon that produced this stream. A stream whose addon is
    /// unknown passes the rule so it isn't silently dropped.
    Addon {
        op: SetOp,
        values: Vec<Uuid>,
    },
    /// Subtitle track language (ISO 639-2/B code). Matches if any embedded
    /// subtitle stream in `probe_data`, or any subtitle the stream itself
    /// advertises, has a listed language. With neither a match nor probe data
    /// the stream passes the rule so unprobed sources are not silently dropped.
    SubtitleLanguage {
        op: SetOp,
        values: Vec<String>,
    },
    /// Overall bitrate in bits per second: the probed bitrate, or the stream's
    /// size over its runtime. A stream whose bitrate can't be worked out passes
    /// the rule so it isn't silently dropped.
    Bitrate {
        op: NumericOp,
        value: i64,
    },
    /// Whether the upstream service confirmed the stream is cached (`true`), or
    /// confirmed it is not (`false`). A stream with no cache information
    /// passes the rule so it isn't silently dropped.
    Cached {
        value: bool,
    },
}

/// Filter stored on a StreamGroup; analogous to CollectionFilter but evaluated
/// against hunch-parsed stream filenames rather than SQL fields.
#[derive(
    ::schemars::JsonSchema, Default, Clone, Debug, PartialEq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub struct StreamFilter {
    #[serde(default)]
    pub match_mode: FilterMatchMode,
    #[serde(default)]
    pub rules: Vec<StreamRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamGroupDto {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub filter: StreamFilter,
    pub priority: i64,
    pub enabled: bool,
    #[serde(default)]
    pub hidden: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateStreamGroupRequest {
    pub name: String,
    #[serde(default)]
    pub filter: StreamFilter,
    #[serde(default)]
    pub priority: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStreamGroupRequest {
    pub name: String,
    #[serde(default)]
    pub filter: StreamFilter,
    pub priority: i64,
    pub enabled: bool,
    #[serde(default)]
    pub hidden: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ListStreamGroups;

impl Endpoint for ListStreamGroups {
    type Output = Vec<StreamGroupDto>;
    fn path(&self) -> String {
        "/remux/stream-groups".into()
    }
}

#[derive(Debug, Clone)]
pub struct CreateStreamGroup {
    pub payload: CreateStreamGroupRequest,
}

impl Endpoint for CreateStreamGroup {
    type Output = StreamGroupDto;
    fn path(&self) -> String {
        "/remux/stream-groups".into()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.payload).unwrap_or_default())
    }
}

#[derive(Debug, Clone)]
pub struct UpdateStreamGroup {
    pub id: Uuid,
    pub payload: UpdateStreamGroupRequest,
}

impl Endpoint for UpdateStreamGroup {
    type Output = StreamGroupDto;
    fn path(&self) -> String {
        format!("/remux/stream-groups/{}", self.id)
    }
    fn method(&self) -> Method {
        Method::PUT
    }
    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.payload).unwrap_or_default())
    }
}

#[derive(Debug, Clone)]
pub struct DeleteStreamGroup {
    pub id: Uuid,
}

impl Endpoint for DeleteStreamGroup {
    type Output = ();
    fn path(&self) -> String {
        format!("/remux/stream-groups/{}", self.id)
    }
    fn method(&self) -> Method {
        Method::DELETE
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamGroupPreviewGroupDto {
    pub name: String,
    pub hidden: bool,
    pub streams: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamGroupPreviewDto {
    pub groups: Vec<StreamGroupPreviewGroupDto>,
    pub ungrouped: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GetStreamGroupPreview {
    pub imdb_id: String,
}

impl Endpoint for GetStreamGroupPreview {
    type Output = StreamGroupPreviewDto;
    fn path(&self) -> String {
        "/remux/stream-groups/preview".into()
    }
    fn query_params(&self) -> impl serde::Serialize + '_ {
        self
    }
}

// ---------------------------------------------------------------------------
// Item refresh
// ---------------------------------------------------------------------------

#[derive(::schemars::JsonSchema, Debug, Deserialize, Default, PartialEq, Eq)]
pub enum MetadataRefreshMode {
    #[default]
    None,
    ValidationOnly,
    Default,
    #[serde(other)]
    FullRefresh,
}

#[derive(::schemars::JsonSchema, Debug, Deserialize, Default, PartialEq, Eq)]
pub enum ImageRefreshMode {
    #[default]
    None,
    ValidationOnly,
    Default,
    #[serde(other)]
    FullRefresh,
}

#[query]
#[derive(Debug, Default)]
pub struct RefreshItemQuery {
    #[serde(default)]
    pub metadata_refresh_mode: MetadataRefreshMode,
    #[serde(default)]
    pub image_refresh_mode: ImageRefreshMode,
    #[serde(default)]
    pub replace_all_metadata: bool,
    #[serde(default)]
    pub replace_all_images: bool,
    #[serde(default)]
    pub recursive: bool,
    #[serde(default)]
    pub regenerate_trickplay: bool,
}

// ---------------------------------------------------------------------------
// Jellyfin client endpoints used by the web client
// ---------------------------------------------------------------------------

/// Marks (`favorite`) or unmarks an item as a favorite for a user.
#[derive(Debug, Clone)]
pub struct ToggleFavorite {
    pub user_id: Uuid,
    pub item_id: Uuid,
    pub favorite: bool,
}

impl Endpoint for ToggleFavorite {
    type Output = UserItemDataDto;

    fn path(&self) -> String {
        format!("/users/{}/favoriteitems/{}", self.user_id, self.item_id)
    }

    fn method(&self) -> Method {
        if self.favorite {
            Method::POST
        } else {
            Method::DELETE
        }
    }
}

/// Adds an item to (`watchlist`) or removes it from a user's watchlist.
#[derive(Debug, Clone)]
pub struct ToggleWatchlist {
    pub user_id: Uuid,
    pub item_id: Uuid,
    pub watchlist: bool,
}

impl Endpoint for ToggleWatchlist {
    type Output = RemuxUserFlags;

    fn path(&self) -> String {
        format!("/remux/users/{}/watchlist/{}", self.user_id, self.item_id)
    }

    fn method(&self) -> Method {
        if self.watchlist {
            Method::POST
        } else {
            Method::DELETE
        }
    }
}

/// Starts (`ignored`) or stops ignoring an item for a user.
#[derive(Debug, Clone)]
pub struct ToggleIgnored {
    pub user_id: Uuid,
    pub item_id: Uuid,
    pub ignored: bool,
}

impl Endpoint for ToggleIgnored {
    type Output = RemuxUserFlags;

    fn path(&self) -> String {
        format!("/remux/users/{}/ignored/{}", self.user_id, self.item_id)
    }

    fn method(&self) -> Method {
        if self.ignored {
            Method::POST
        } else {
            Method::DELETE
        }
    }
}

/// Marks (`played`) or unmarks an item as played for a user.
#[derive(Debug, Clone)]
pub struct TogglePlayed {
    pub user_id: Uuid,
    pub item_id: Uuid,
    pub played: bool,
}

impl Endpoint for TogglePlayed {
    type Output = UserItemDataDto;

    fn path(&self) -> String {
        format!("/users/{}/playeditems/{}", self.user_id, self.item_id)
    }

    fn method(&self) -> Method {
        if self.played {
            Method::POST
        } else {
            Method::DELETE
        }
    }
}

/// Query of `GET /Items/Filters` (Jellyfin `FilterController.GetQueryFiltersLegacy`).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ItemsFiltersQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Uuid>,
    #[serde(
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_item_types: Option<Vec<MediaType>>,
    #[serde(
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub media_types: Option<Vec<MediaType>>,
}

/// The genres, tags, years and official ratings available below a parent.
#[derive(Debug, Clone, Default)]
pub struct GetItemsFilters(pub ItemsFiltersQuery);

impl Endpoint for GetItemsFilters {
    type Output = QueryFiltersLegacy;

    fn path(&self) -> String {
        "/items/filters".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        &self.0
    }
}

/// Query of `GET /Items/Latest` (Jellyfin `UserLibraryController.GetLatestMedia`).
#[query]
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all(serialize = "PascalCase"))]
pub struct ItemsLatestQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Uuid>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub fields: Option<Vec<ItemFields>>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_item_types: Option<Vec<MediaType>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_played: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_images: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_type_limit: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub enable_image_types: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_user_data: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_items: Option<bool>,
}

impl From<ItemsLatestQuery> for GetItemsQuery {
    fn from(q: ItemsLatestQuery) -> Self {
        let filters = q
            .is_played
            .map(|played| {
                vec![if played {
                    ItemFilter::IsPlayed
                } else {
                    ItemFilter::IsUnplayed
                }]
            });
        Self {
            user_id: q.user_id,
            parent_id: q.parent_id,
            fields: q.fields,
            include_item_types: q.include_item_types,
            enable_images: q.enable_images,
            image_type_limit: q.image_type_limit,
            enable_image_types: q.enable_image_types,
            enable_user_data: q.enable_user_data,
            limit: q.limit,
            filters,
            ..Default::default()
        }
    }
}

/// Recently added items. Unlike the other list endpoints the response is a bare array.
#[derive(Debug, Clone, Default)]
pub struct GetItemsLatest(pub ItemsLatestQuery);

impl Endpoint for GetItemsLatest {
    type Output = Vec<BaseItemDto>;

    fn path(&self) -> String {
        "/items/latest".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        &self.0
    }
}

/// Query of `GET /Genres` (Jellyfin `GenresController.GetGenres`).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct GenresQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_term: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Uuid>,
    #[serde(
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub fields: Option<Vec<ItemFields>>,
    #[serde(
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub exclude_item_types: Option<Vec<MediaType>>,
    #[serde(
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_item_types: Option<Vec<MediaType>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_favorite: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_type_limit: Option<i64>,
    #[serde(
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub enable_image_types: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_starts_with_or_greater: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_starts_with: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_less_than: Option<String>,
    #[serde(
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub sort_by: Option<Vec<ItemSortBy>>,
    #[serde(
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub sort_order: Option<Vec<SortOrder>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_images: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_total_record_count: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct GetGenres(pub GenresQuery);

impl Endpoint for GetGenres {
    type Output = QueryResult<BaseItemDto>;

    fn path(&self) -> String {
        "/genres".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        &self.0
    }
}

/// Query of `GET /Shows/NextUp` (Jellyfin `TvShowsController.GetNextUp`).
#[query]
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all(serialize = "PascalCase"))]
pub struct NextUpQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub fields: Option<Vec<ItemFields>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_first_episode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_images: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_type_limit: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub enable_image_types: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_user_data: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_next_up_date_cutoff")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_up_date_cutoff: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_total_record_count: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_resumable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_rewatching: Option<bool>,
}

impl From<NextUpQuery> for GetItemsQuery {
    fn from(q: NextUpQuery) -> Self {
        Self {
            user_id: q.user_id,
            start_index: q.start_index,
            limit: q.limit,
            fields: q.fields,
            series_id: q.series_id,
            parent_id: q.parent_id,
            disable_first_episode: q.disable_first_episode,
            enable_images: q.enable_images,
            image_type_limit: q.image_type_limit,
            enable_image_types: q.enable_image_types,
            enable_user_data: q.enable_user_data,
            next_up_date_cutoff: q.next_up_date_cutoff,
            enable_total_record_count: q.enable_total_record_count,
            enable_resumable: q.enable_resumable,
            enable_rewatching: q.enable_rewatching,
            ..Default::default()
        }
    }
}

/// Query of `GET /Users/{userId}/Items/Resume` and `/UserItems/Resume`.
#[query]
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all(serialize = "PascalCase"))]
pub struct ResumeItemsQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_term: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series_id: Option<Uuid>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub fields: Option<Vec<ItemFields>>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub media_types: Option<Vec<MediaType>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_user_data: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_type_limit: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub enable_image_types: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub exclude_item_types: Option<Vec<MediaType>>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_item_types: Option<Vec<MediaType>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_total_record_count: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_images: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recursive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_favorite: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude_active_sessions: Option<bool>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub ids: Option<Vec<Uuid>>,
}

impl From<ResumeItemsQuery> for GetItemsQuery {
    fn from(q: ResumeItemsQuery) -> Self {
        Self {
            user_id: q.user_id,
            start_index: q.start_index,
            limit: q.limit,
            search_term: q.search_term,
            parent_id: q.parent_id,
            series_id: q.series_id,
            fields: q.fields,
            media_types: q.media_types,
            enable_user_data: q.enable_user_data,
            image_type_limit: q.image_type_limit,
            enable_image_types: q.enable_image_types,
            exclude_item_types: q.exclude_item_types,
            include_item_types: q.include_item_types,
            enable_total_record_count: q.enable_total_record_count,
            enable_images: q.enable_images,
            recursive: q
                .recursive
                .unwrap_or(false),
            is_favorite: q.is_favorite,
            ids: q.ids,
            ..Default::default()
        }
    }
}

/// Query of `GET /Shows/{id}/Seasons`.
#[query]
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all(serialize = "PascalCase"))]
pub struct SeasonsQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<Uuid>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub fields: Option<Vec<ItemFields>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adjacent_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_images: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_type_limit: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub enable_image_types: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_user_data: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub sort_by: Option<Vec<ItemSortBy>>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub sort_order: Option<Vec<SortOrder>>,
}

impl From<SeasonsQuery> for GetItemsQuery {
    fn from(q: SeasonsQuery) -> Self {
        Self {
            user_id: q.user_id,
            fields: q.fields,
            adjacent_to: q.adjacent_to,
            enable_images: q.enable_images,
            image_type_limit: q.image_type_limit,
            enable_image_types: q.enable_image_types,
            enable_user_data: q.enable_user_data,
            start_index: q.start_index,
            limit: q.limit,
            sort_by: q.sort_by,
            sort_order: q.sort_order,
            ..Default::default()
        }
    }
}

/// Query of `GET /Shows/{id}/Episodes`.
#[query]
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all(serialize = "PascalCase"))]
pub struct EpisodesQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<Uuid>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub fields: Option<Vec<ItemFields>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_index_number: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adjacent_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_item_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_images: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_type_limit: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub enable_image_types: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_user_data: Option<bool>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub sort_by: Option<Vec<ItemSortBy>>,
    #[serde(
        default,
        deserialize_with = "deserialize_separated_str",
        serialize_with = "serialize_comma_opt",
        skip_serializing_if = "Option::is_none"
    )]
    pub sort_order: Option<Vec<SortOrder>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_total_record_count: Option<bool>,
}

impl From<EpisodesQuery> for GetItemsQuery {
    fn from(q: EpisodesQuery) -> Self {
        Self {
            user_id: q.user_id,
            fields: q.fields,
            season: q.season,
            season_id: q.season_id,
            parent_index_number: q.parent_index_number,
            adjacent_to: q.adjacent_to,
            start_item_id: q.start_item_id,
            start_index: q.start_index,
            limit: q.limit,
            enable_images: q.enable_images,
            image_type_limit: q.image_type_limit,
            enable_image_types: q.enable_image_types,
            enable_user_data: q.enable_user_data,
            sort_by: q.sort_by,
            sort_order: q.sort_order,
            enable_total_record_count: q.enable_total_record_count,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct GetNextUp(pub NextUpQuery);

impl Endpoint for GetNextUp {
    type Output = QueryResult<BaseItemDto>;

    fn path(&self) -> String {
        "/shows/nextup".into()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        &self.0
    }
}

/// Body of `POST /Items/{id}/PlaybackInfo` (Jellyfin `PlaybackInfoDto`).
#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct PlaybackInfoRequest {
    pub user_id: Option<Uuid>,
    pub max_streaming_bitrate: Option<i64>,
    pub start_time_ticks: Option<i64>,
    pub audio_stream_index: Option<i32>,
    pub subtitle_stream_index: Option<i32>,
    pub max_audio_channels: Option<i32>,
    pub media_source_id: Option<String>,
    pub live_stream_id: Option<String>,
    pub device_profile: Option<DeviceProfile>,
    pub enable_direct_play: Option<bool>,
    pub enable_direct_stream: Option<bool>,
    pub enable_transcoding: Option<bool>,
    pub allow_video_stream_copy: Option<bool>,
    pub allow_audio_stream_copy: Option<bool>,
    pub auto_open_live_stream: Option<bool>,
}

/// Named `GetPlaybackInfo` because [`PlaybackInfo`] is the playback *report* type.
#[derive(Debug, Clone)]
pub struct GetPlaybackInfo {
    pub item_id: Uuid,
    pub request: PlaybackInfoRequest,
}

impl Endpoint for GetPlaybackInfo {
    type Output = PlaybackInfoResponse;

    fn path(&self) -> String {
        format!("/items/{}/playbackinfo", self.item_id)
    }

    fn method(&self) -> Method {
        Method::POST
    }

    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.request).unwrap_or_default())
    }
}

/// Query shared by the display preferences endpoints. `client` is required by Jellyfin.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
struct DisplayPreferencesQuery<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<Uuid>,
    client: &'a str,
}

#[derive(Debug, Clone)]
pub struct GetDisplayPreferences {
    pub id: String,
    pub user_id: Option<Uuid>,
    pub client: String,
}

impl Endpoint for GetDisplayPreferences {
    type Output = DisplayPreferencesDto;

    fn path(&self) -> String {
        format!("/displaypreferences/{}", self.id)
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        DisplayPreferencesQuery {
            user_id: self.user_id,
            client: &self.client,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SetDisplayPreferences {
    pub id: String,
    pub user_id: Option<Uuid>,
    pub client: String,
    pub preferences: DisplayPreferencesDto,
}

impl Endpoint for SetDisplayPreferences {
    type Output = ();

    fn path(&self) -> String {
        format!("/displaypreferences/{}", self.id)
    }

    fn method(&self) -> Method {
        Method::POST
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        DisplayPreferencesQuery {
            user_id: self.user_id,
            client: &self.client,
        }
    }

    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.preferences).unwrap_or_default())
    }
}

/// Serializes a query struct with PascalCase keys, the way Jellyfin spells them.
/// `#[query]` structs keep snake_case field names for serializing.
fn pascal_case_query<T: Serialize>(query: &T) -> Vec<(String, String)> {
    let encoded = serde_urlencoded::to_string(query).unwrap_or_default();
    serde_urlencoded::from_str::<Vec<(String, String)>>(&encoded)
        .unwrap_or_default()
        .into_iter()
        .map(|(key, value)| {
            let key = key
                .trim_end_matches('_')
                .split('_')
                .map(|word| {
                    let mut chars = word.chars();
                    chars
                        .next()
                        .map(|c| {
                            c.to_ascii_uppercase()
                                .to_string()
                                + chars.as_str()
                        })
                        .unwrap_or_default()
                })
                .collect::<String>();
            (key, value)
        })
        .collect()
}

fn url_with_query(mut url: url::Url, query: &[(String, String)]) -> url::Url {
    if !query.is_empty() {
        url.query_pairs_mut()
            .extend_pairs(query);
    }
    url
}

/// `POST /sessions/playing`: the player started.
#[derive(Debug, Clone)]
pub struct ReportPlaybackStart(pub PlaybackInfo);

impl Endpoint for ReportPlaybackStart {
    type Output = ();

    fn path(&self) -> String {
        "/sessions/playing".into()
    }

    fn method(&self) -> Method {
        Method::POST
    }

    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.0).unwrap_or_default())
    }
}

/// `POST /sessions/playing/progress`: periodic position/pause/stream updates.
#[derive(Debug, Clone)]
pub struct ReportPlaybackProgress(pub PlaybackInfo);

impl Endpoint for ReportPlaybackProgress {
    type Output = ();

    fn path(&self) -> String {
        "/sessions/playing/progress".into()
    }

    fn method(&self) -> Method {
        Method::POST
    }

    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.0).unwrap_or_default())
    }
}

/// `POST /sessions/playing/stopped`: the player stopped.
#[derive(Debug, Clone)]
pub struct ReportPlaybackStopped(pub PlaybackInfo);

impl Endpoint for ReportPlaybackStopped {
    type Output = ();

    fn path(&self) -> String {
        "/sessions/playing/stopped".into()
    }

    fn method(&self) -> Method {
        Method::POST
    }

    fn body(&self) -> Body {
        Body::Json(serde_json::to_value(&self.0).unwrap_or_default())
    }
}

#[derive(Serialize)]
struct PingQuery<'a> {
    #[serde(rename = "playSessionId")]
    play_session_id: &'a str,
}

/// `POST /sessions/playing/ping`: keeps a play session alive while paused.
#[derive(Debug, Clone)]
pub struct PingPlayback {
    pub play_session_id: String,
}

impl Endpoint for PingPlayback {
    type Output = ();

    fn path(&self) -> String {
        "/sessions/playing/ping".into()
    }

    fn method(&self) -> Method {
        Method::POST
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        PingQuery {
            play_session_id: &self.play_session_id,
        }
    }
}

/// `GET /shows/{series_id}/episodes`. `start_item_id` counts from that item, inclusive.
#[derive(Debug, Clone)]
pub struct GetEpisodes {
    pub series_id: Uuid,
    pub query: GetItemsQuery,
}

impl Endpoint for GetEpisodes {
    type Output = QueryResult<BaseItemDto>;

    fn path(&self) -> String {
        format!("/shows/{}/episodes", self.series_id)
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        &self.query
    }
}

/// `GET /shows/{series_id}/seasons`.
#[derive(Debug, Clone)]
pub struct GetSeasons {
    pub series_id: Uuid,
    pub query: GetItemsQuery,
}

impl Endpoint for GetSeasons {
    type Output = QueryResult<BaseItemDto>;

    fn path(&self) -> String {
        format!("/shows/{}/seasons", self.series_id)
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        &self.query
    }
}

/// `GET /videos/{item}/{source}/subtitles/{index}/stream.{format}` as a URL for a
/// `<track>` element. `api_key` goes in the query because a media element cannot
/// send an auth header.
pub fn subtitle_url(
    base: &url::Url,
    item_id: Uuid,
    source_id: Uuid,
    index: i64,
    format: &str,
    api_key: Option<&str>,
) -> url::Url {
    let url = base
        .join(&format!(
            "videos/{item_id}/{source_id}/subtitles/{index}/stream.{format}"
        ))
        .unwrap_or_else(|_| base.clone());
    let pairs: Vec<(String, String)> = api_key
        .map(|key| vec![("ApiKey".to_string(), key.to_string())])
        .unwrap_or_default();
    url_with_query(url, &pairs)
}

/// `GET /items/{id}/images/{type}` as a URL for an `<img>` tag. Nothing is fetched.
pub fn item_image_url(
    base: &url::Url,
    item_id: Uuid,
    image_type: ImageType,
    query: &ImageQuery,
) -> url::Url {
    let url = base
        .join(&format!("items/{item_id}/images/{image_type}"))
        .unwrap_or_else(|_| base.clone());
    url_with_query(url, &pascal_case_query(query))
}

/// `GET /videos/{id}/stream` as a URL for the player. `api_key` goes in the query
/// because a media element cannot send an auth header.
pub fn video_stream_url(
    base: &url::Url,
    item_id: Uuid,
    query: &VideoStreamQuery,
    api_key: Option<&str>,
) -> url::Url {
    let url = base
        .join(&format!("videos/{item_id}/stream"))
        .unwrap_or_else(|_| base.clone());
    let mut pairs = pascal_case_query(query);
    if let Some(key) = api_key {
        pairs.push(("ApiKey".into(), key.into()));
    }
    url_with_query(url, &pairs)
}

// ---------------------------------------------------------------------------
// Remux extension endpoints
// ---------------------------------------------------------------------------

/// `GET /remux/watch-providers`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WatchProviderItem {
    #[serde(rename = "provider_id", alias = "providerId")]
    pub provider_id: i64,
    #[serde(rename = "provider_name", alias = "providerName")]
    pub provider_name: String,
    #[serde(rename = "logo_path", alias = "logoPath")]
    pub logo_path: Option<String>,
    pub color: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct GetWatchProviders;

impl Endpoint for GetWatchProviders {
    type Output = Vec<WatchProviderItem>;
    fn path(&self) -> String {
        "/remux/watch-providers".into()
    }
}

/// `POST /remux/collections/{id}/image/regenerate`
#[derive(Debug, Clone)]
pub struct RegenerateCollectionImage {
    pub item_id: String,
}

impl Endpoint for RegenerateCollectionImage {
    type Output = ();
    fn path(&self) -> String {
        format!("/remux/collections/{}/image/regenerate", self.item_id)
    }
    fn method(&self) -> Method {
        Method::POST
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kodi JellyCon sends `"Playstate"`; Jellyfin's spelling is `PlayState`.
    #[test]
    fn supported_commands_are_canonicalised_and_unknown_ones_dropped() {
        let caps: ClientCapabilitiesDto = serde_json::from_str(
            r#"{"SupportedCommands":["MoveUp","Playstate","playnext","NotACommand"]}"#,
        )
        .unwrap();
        assert_eq!(
            caps.supported_commands,
            vec![
                GeneralCommandType::MoveUp,
                GeneralCommandType::PlayState,
                GeneralCommandType::PlayNext,
            ]
        );

        let out = serde_json::to_value(&caps).unwrap();
        assert_eq!(
            out["SupportedCommands"],
            serde_json::json!(["MoveUp", "PlayState", "PlayNext"])
        );
    }

    #[test]
    fn supported_commands_default_to_empty_when_missing() {
        let caps: ClientCapabilitiesDto =
            serde_json::from_str(r#"{"PlayableMediaTypes":["Video"]}"#).unwrap();
        assert!(
            caps.supported_commands
                .is_empty()
        );
    }

    /// Jellyfin for Android sends `"MediaSourceId": ""` on every Play (#893).
    #[test]
    fn playback_info_reads_an_empty_media_source_id_as_unset() {
        let q: PlaybackInfoQuery = serde_json::from_str(
            r#"{"MaxStreamingBitrate":17337461,"MediaSourceId":"","UserId":"x"}"#,
        )
        .unwrap();
        assert_eq!(q.media_source_id, None);
        assert_eq!(q.max_streaming_bitrate, Some(17337461));

        let id = Uuid::new_v4();
        let q: PlaybackInfoQuery =
            serde_json::from_str(&format!(r#"{{"MediaSourceId":"{}"}}"#, id.simple()))
                .unwrap();
        assert_eq!(q.media_source_id, Some(id));

        let q: PlaybackInfoQuery =
            serde_json::from_str(r#"{"MediaSourceId":null}"#).unwrap();
        assert_eq!(q.media_source_id, None);
        assert!(
            serde_json::from_str::<PlaybackInfoQuery>(r#"{"MediaSourceId":"nope"}"#)
                .is_err()
        );
    }

    /// Every `Option<Uuid>` of a `#[query]` struct reads an empty value as
    /// unset, in a query string too.
    #[test]
    fn query_reads_an_empty_uuid_as_unset() {
        let q: PlaybackInfoQuery =
            serde_urlencoded::from_str("MediaSourceId=&UserId=x").unwrap();
        assert_eq!(q.media_source_id, None);
    }

    #[test]
    fn duotone_layout_round_trips() {
        let config: CollectionImageConfig = serde_json::from_str(
            r##"{"layout":"duotone","background_color":"#1f6feb"}"##,
        )
        .unwrap();
        assert_eq!(config.layout, CollectionPosterLayout::Duotone);
        assert_eq!(
            serde_json::to_value(&config).unwrap()["layout"],
            serde_json::json!("duotone")
        );
        assert_eq!(
            "duotone".parse::<CollectionPosterLayout>(),
            Ok(CollectionPosterLayout::Duotone)
        );
        assert_eq!(CollectionPosterLayout::Duotone.to_string(), "duotone");
    }

    #[test]
    fn only_the_word_forced_in_a_title_marks_it_forced() {
        assert!(MediaStream::title_marks_forced("[SRT] ENG Forced"));
        assert!(MediaStream::title_marks_forced("FORCED"));
        assert!(MediaStream::title_marks_forced("English (forced)"));
        assert!(!MediaStream::title_marks_forced("[SRT] ENG SDH"));
        assert!(!MediaStream::title_marks_forced("Unforced"));
    }

    #[test]
    fn sdh_or_hearing_impaired_in_a_title_marks_it_hearing_impaired() {
        assert!(MediaStream::title_marks_hearing_impaired("[SRT] ENG SDH"));
        assert!(MediaStream::title_marks_hearing_impaired(
            "English (Hearing Impaired)"
        ));
        assert!(!MediaStream::title_marks_hearing_impaired(
            "[SRT] ENG Forced"
        ));
        assert!(!MediaStream::title_marks_hearing_impaired("Hearing"));
    }

    #[test]
    fn an_unknown_probe_origin_is_other() {
        let origin: ProbeOrigin =
            serde_json::from_value(serde_json::json!("ffprobe")).unwrap();
        assert_eq!(origin, ProbeOrigin::Ffprobe);
        let origin: ProbeOrigin =
            serde_json::from_value(serde_json::json!("something_new")).unwrap();
        assert_eq!(origin, ProbeOrigin::Other);
    }

    fn query_pairs(query: &GetItemsQuery) -> Vec<(String, String)> {
        let encoded = serde_urlencoded::to_string(query).unwrap();
        serde_urlencoded::from_str(&encoded).unwrap()
    }

    #[test]
    fn items_query_is_written_with_pascal_case_names() {
        let id = Uuid::new_v4();
        let query = GetItemsQuery {
            include_item_types: Some(vec![MediaType::Movie, MediaType::Series]),
            parent_id: Some(id),
            user_id: Some(id),
            start_index: Some(5),
            search_term: Some("matrix".into()),
            is_watchlist: Some(true),
            person_ids: Some(vec!["a".into(), "b".into()]),
            sort_by: Some(vec![ItemSortBy::SortName]),
            sort_order: Some(vec![SortOrder::Descending]),
            ..Default::default()
        };
        let pairs = query_pairs(&query);
        let get = |key: &str| {
            pairs
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };

        assert_eq!(get("IncludeItemTypes"), Some("Movie,Series"));
        assert_eq!(
            get("ParentId"),
            Some(
                id.to_string()
                    .as_str()
            )
        );
        assert_eq!(
            get("UserId"),
            Some(
                id.to_string()
                    .as_str()
            )
        );
        assert_eq!(get("StartIndex"), Some("5"));
        assert_eq!(get("SearchTerm"), Some("matrix"));
        assert_eq!(get("IsWatchlist"), Some("true"));
        assert_eq!(get("PersonIds"), Some("a,b"));
        assert_eq!(get("SortBy"), Some("SortName"));
        assert_eq!(get("SortOrder"), Some("Descending"));
        assert!(
            pairs
                .iter()
                .all(|(k, _)| k
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_uppercase())),
            "all keys must be PascalCase: {pairs:?}"
        );
    }

    #[test]
    fn items_query_still_reads_every_spelling() {
        let id = Uuid::new_v4();
        let expect = |q: GetItemsQuery| {
            assert_eq!(
                q.include_item_types,
                Some(vec![MediaType::Movie, MediaType::Series])
            );
            assert_eq!(q.parent_id, Some(id));
            assert_eq!(q.start_index, Some(5));
            assert_eq!(
                q.search_term
                    .as_deref(),
                Some("matrix")
            );
            assert_eq!(q.is_watchlist, Some(true));
        };
        for (types, parent, start, term, watch) in [
            (
                "include_item_types",
                "parent_id",
                "start_index",
                "search_term",
                "is_watchlist",
            ),
            (
                "includeItemTypes",
                "parentId",
                "startIndex",
                "searchTerm",
                "isWatchlist",
            ),
            (
                "IncludeItemTypes",
                "ParentId",
                "StartIndex",
                "SearchTerm",
                "IsWatchlist",
            ),
            (
                "includeitemtypes",
                "parentid",
                "startindex",
                "searchterm",
                "iswatchlist",
            ),
        ] {
            let qs = format!(
                "{types}=Movie,Series&{parent}={id}&{start}=5&{term}=matrix&{watch}=true"
            );
            expect(serde_urlencoded::from_str(&qs).unwrap());
        }

        // What the SDK writes must be understood by the server's own reader.
        let written = GetItemsQuery {
            include_item_types: Some(vec![MediaType::Movie, MediaType::Series]),
            parent_id: Some(id),
            start_index: Some(5),
            search_term: Some("matrix".into()),
            is_watchlist: Some(true),
            ..Default::default()
        };
        expect(
            serde_urlencoded::from_str(&serde_urlencoded::to_string(&written).unwrap())
                .unwrap(),
        );
    }

    #[test]
    fn items_query_limit_defaults_only_when_omitted() {
        let omitted: GetItemsQuery = serde_json::from_str("{}").unwrap();
        assert_eq!(omitted.limit, Some(DEFAULT_ITEMS_LIMIT));

        let explicit: GetItemsQuery = serde_json::from_str(r#"{"Limit":7}"#).unwrap();
        assert_eq!(explicit.limit, Some(7));

        // Internal constructions are not limited.
        assert_eq!(GetItemsQuery::default().limit, None);
    }

    #[test]
    fn endpoint_queries_convert_into_get_items_query() {
        let uid = Uuid::new_v4();
        let pid = Uuid::new_v4();
        let sid = Uuid::new_v4();

        let latest_played = GetItemsQuery::from(ItemsLatestQuery {
            user_id: Some(uid),
            parent_id: Some(pid),
            is_played: Some(true),
            limit: None,
            ..Default::default()
        });
        assert_eq!(latest_played.user_id, Some(uid));
        assert_eq!(latest_played.parent_id, Some(pid));
        assert_eq!(latest_played.filters, Some(vec![ItemFilter::IsPlayed]));
        assert_eq!(latest_played.limit, None);

        let latest_unplayed = GetItemsQuery::from(ItemsLatestQuery {
            is_played: Some(false),
            limit: Some(12),
            ..Default::default()
        });
        assert_eq!(latest_unplayed.filters, Some(vec![ItemFilter::IsUnplayed]));
        assert_eq!(latest_unplayed.limit, Some(12));

        let next_up = GetItemsQuery::from(NextUpQuery {
            series_id: Some(sid),
            disable_first_episode: Some(true),
            enable_resumable: Some(false),
            enable_rewatching: Some(true),
            ..Default::default()
        });
        assert_eq!(next_up.series_id, Some(sid));
        assert_eq!(next_up.disable_first_episode, Some(true));
        assert_eq!(next_up.enable_resumable, Some(false));
        assert_eq!(next_up.enable_rewatching, Some(true));
        assert_eq!(next_up.limit, None);

        let resume = GetItemsQuery::from(ResumeItemsQuery {
            is_favorite: Some(true),
            recursive: None,
            limit: None,
            ..Default::default()
        });
        assert_eq!(resume.is_favorite, Some(true));
        assert!(!resume.recursive);
        assert_eq!(resume.limit, None);

        let seasons = GetItemsQuery::from(SeasonsQuery {
            adjacent_to: Some("season-1".into()),
            limit: Some(5),
            ..Default::default()
        });
        assert_eq!(
            seasons
                .adjacent_to
                .as_deref(),
            Some("season-1")
        );
        assert_eq!(seasons.limit, Some(5));

        let episodes = GetItemsQuery::from(EpisodesQuery {
            season_id: Some(pid),
            season: Some(2),
            limit: Some(250),
            ..Default::default()
        });
        assert_eq!(episodes.season_id, Some(pid));
        assert_eq!(episodes.season, Some(2));
        assert_eq!(episodes.limit, Some(250));
    }

    #[test]
    fn branding_defaults_to_elegantfin_stylesheets() {
        let css = BrandingOptions::default()
            .custom_css
            .expect("default branding should include CSS");
        assert!(css.contains("ElegantFin-jellyfin-theme-build-latest-minified.css"));
        assert!(css.contains("ElegantFin-jf12-modern-latest.css"));
    }

    #[test]
    fn webhook_destination_round_trips_as_tagged_config() {
        let destination = WebhookDestination::Http(HttpWebhookConfig {
            url: "https://example.com/hook".to_string(),
            headers: HashMap::from([(
                "Authorization".to_string(),
                "Bearer token".to_string(),
            )]),
        });
        let json = serde_json::to_value(&destination).unwrap();
        assert_eq!(json["kind"], "http");
        assert_eq!(json["config"]["url"], "https://example.com/hook");
        assert_eq!(json["config"]["headers"]["Authorization"], "Bearer token");
        assert_eq!(
            serde_json::from_value::<WebhookDestination>(json).unwrap(),
            destination
        );
    }

    #[test]
    fn get_items_query_deserializes_any_provider_id_equals() {
        let q: GetItemsQuery = serde_json::from_value(serde_json::json!({
            "AnyProviderIdEquals": "Tmdb.27205,Imdb.tt1375666"
        }))
        .unwrap();
        assert_eq!(
            q.any_provider_id_equals
                .as_deref(),
            Some(["Tmdb.27205".to_string(), "Imdb.tt1375666".to_string()].as_slice())
        );
        let ids = q
            .any_provider_ids()
            .unwrap();
        assert_eq!(ids.tmdb, vec![27205]);
        assert_eq!(ids.imdb, vec!["tt1375666".to_string()]);
    }

    #[test]
    fn get_items_query_deserializes_season_case_variants() {
        for query in ["Season=2", "season=2"] {
            let q: GetItemsQuery = serde_urlencoded::from_str(query).unwrap();
            assert_eq!(q.season, Some(2));
        }
    }

    #[test]
    fn user_policy_does_not_advertise_unimplemented_sync_play() {
        assert_eq!(
            UserPolicy::default().sync_play_access,
            SyncPlayUserAccessType::None
        );
        let policy: UserPolicy = serde_json::from_str("{}").unwrap();
        assert_eq!(policy.sync_play_access, SyncPlayUserAccessType::None);
    }

    #[test]
    fn language_normalization_accepts_codes_and_full_names() {
        assert_eq!(lang_to_two_letter("en").as_deref(), Some("en"));
        assert_eq!(lang_to_two_letter("eng").as_deref(), Some("en"));
        assert_eq!(lang_to_two_letter("English").as_deref(), Some("en"));
        assert_eq!(lang_to_two_letter("nld").as_deref(), Some("nl"));
        assert_eq!(lang_to_two_letter("DUT").as_deref(), Some("nl"));
        assert_eq!(lang_to_two_letter("ger").as_deref(), Some("de"));
        assert_eq!(lang_to_two_letter("fre").as_deref(), Some("fr"));
    }

    #[test]
    fn next_up_cutoff_accepts_rfc3339() {
        assert_eq!(
            normalize_next_up_date_cutoff("2026-06-17T23:00:00Z").unwrap(),
            "2026-06-17 23:00:00"
        );
    }

    #[test]
    fn next_up_cutoff_rejects_invalid_input() {
        assert_eq!(
            normalize_next_up_date_cutoff("not-a-date").unwrap_err(),
            "nextUpDateCutoff must be RFC3339, YYYY-MM-DD, or YYYY-MM-DD HH:MM:SS"
        );
    }

    #[test]
    fn embedded_subtitle_handling_default_is_burn() {
        assert_eq!(
            EmbeddedSubtitleHandling::default(),
            EmbeddedSubtitleHandling::Burn
        );
    }

    #[test]
    fn embedded_subtitle_handling_display_round_trips() {
        for (variant, expected) in [
            (EmbeddedSubtitleHandling::Burn, "Burn"),
            (EmbeddedSubtitleHandling::Strip, "Strip"),
        ] {
            assert_eq!(variant.to_string(), expected);
            let parsed: EmbeddedSubtitleHandling = expected
                .parse()
                .unwrap();
            assert_eq!(parsed, variant);
        }
    }

    #[test]
    fn embedded_subtitle_handling_accepts_legacy_extract_alias() {
        // Existing installs may have persisted "Extract" before it was
        // removed as a mode — both the strum EnumString parse and serde
        // deserialize paths must still accept it, landing on Strip.
        let parsed: EmbeddedSubtitleHandling = "Extract"
            .parse()
            .unwrap();
        assert_eq!(parsed, EmbeddedSubtitleHandling::Strip);
        let back: EmbeddedSubtitleHandling =
            serde_json::from_str("\"Extract\"").unwrap();
        assert_eq!(back, EmbeddedSubtitleHandling::Strip);
    }

    #[test]
    fn embedded_subtitle_handling_serde_round_trips() {
        for variant in [
            EmbeddedSubtitleHandling::Burn,
            EmbeddedSubtitleHandling::Strip,
        ] {
            let json = serde_json::to_string(&variant).unwrap();
            let back: EmbeddedSubtitleHandling = serde_json::from_str(&json).unwrap();
            assert_eq!(back, variant);
        }
    }

    /// The dashboard's select uses the `Display` value and the server stores
    /// the serde one; both must name the same variant.
    #[test]
    fn sort_media_sources_mode_round_trips() {
        for (variant, expected) in [
            (SortMediaSourcesMode::Disabled, "Disabled"),
            (SortMediaSourcesMode::Best, "Best"),
            (SortMediaSourcesMode::Compatibility, "Compatibility"),
            (SortMediaSourcesMode::Quality, "Quality"),
            (SortMediaSourcesMode::AddonOrder, "AddonOrder"),
        ] {
            assert_eq!(variant.to_string(), expected);
            let parsed: SortMediaSourcesMode = expected
                .parse()
                .unwrap();
            assert_eq!(parsed, variant);
            let json = serde_json::to_string(&variant).unwrap();
            assert_eq!(json, format!("\"{expected}\""));
            let back: SortMediaSourcesMode = serde_json::from_str(&json).unwrap();
            assert_eq!(back, variant);
        }
    }

    #[test]
    fn search_hints_query_accepts_pascal_and_camel_case_search_term() {
        for query in ["SearchTerm=Naruto", "searchTerm=Naruto"] {
            let parsed: SearchHintsQuery = serde_urlencoded::from_str(query).unwrap();
            assert_eq!(
                parsed
                    .search_term
                    .as_deref(),
                Some("Naruto")
            );
        }
    }

    #[test]
    fn query_macro_parses_case_insensitive_boolean_values() {
        let stream: VideoStreamQuery = serde_urlencoded::from_str(
            "static=True&copyTimestamps=fAlSe&requireAvc=TRUE",
        )
        .unwrap();
        assert_eq!(stream.static_, Some(true));
        assert_eq!(stream.copy_timestamps, Some(false));
        assert_eq!(stream.require_avc, Some(true));

        let refresh: RefreshItemQuery = serde_urlencoded::from_str(
            "replaceAllMetadata=TrUe&replaceAllImages=FALSE&recursive=TRUE&regenerateTrickplay=false",
        )
        .unwrap();
        assert!(refresh.replace_all_metadata);
        assert!(!refresh.replace_all_images);
        assert!(refresh.recursive);
        assert!(!refresh.regenerate_trickplay);
    }

    #[test]
    fn video_stream_query_reads_max_streaming_bitrate() {
        // The progressive transcode URL that decision.rs hands out carries the
        // cap as `MaxStreamingBitrate`; the stream endpoint has to see it.
        let stream: VideoStreamQuery = serde_urlencoded::from_str(
            "VideoCodec=h264&MaxStreamingBitrate=8000000&VideoBitRate=6000000",
        )
        .unwrap();
        assert_eq!(stream.max_streaming_bitrate, Some(8_000_000));
        assert_eq!(stream.video_bit_rate, Some(6_000_000));
    }

    #[test]
    fn playback_info_query_parses_case_insensitive_boolean_values() {
        let query: PlaybackInfoQuery = serde_urlencoded::from_str(
            "EnableDirectPlay=TRUE&enableDirectStream=fAlSe&AllowAudioStreamCopy=True",
        )
        .unwrap();

        assert_eq!(query.enable_direct_play, Some(true));
        assert_eq!(query.enable_direct_stream, Some(false));
        assert_eq!(query.allow_audio_stream_copy, Some(true));
        assert_eq!(query.enable_transcoding, None);
    }

    #[test]
    fn encoding_options_subtitle_mode_defaults_to_burn() {
        let opts = EncodingOptions::default();
        assert_eq!(
            opts.subtitle_mode
                .unwrap_or_default(),
            EmbeddedSubtitleHandling::Burn
        );
    }

    fn parse_query(q: &str) -> GetItemsQuery {
        serde_urlencoded::from_str::<GetItemsQuery>(q).unwrap()
    }

    #[test]
    fn years_filter_parses_comma_separated() {
        let q = parse_query("Years=2020,2021&IncludeItemTypes=Movie");
        assert_eq!(q.years, Some(vec![2020, 2021]));
    }

    #[test]
    fn years_filter_single_value() {
        let q = parse_query("Years=1999");
        assert_eq!(q.years, Some(vec![1999]));
    }

    #[test]
    fn years_filter_skips_garbage_values() {
        let q = parse_query("Years=2020,notayear,2021");
        assert_eq!(q.years, Some(vec![2020, 2021]));
    }

    #[test]
    fn genres_filter_parses_pipe_separated() {
        let q = parse_query("Genres=Action|Comedy");
        assert_eq!(
            q.genres,
            Some(vec!["Action".to_string(), "Comedy".to_string()])
        );
    }

    #[test]
    fn genres_filter_also_accepts_comma_separated() {
        let q = parse_query("Genres=Action,Comedy");
        assert_eq!(
            q.genres,
            Some(vec!["Action".to_string(), "Comedy".to_string()])
        );
    }

    #[test]
    fn official_ratings_filter_parses_pipe() {
        let q = parse_query("OfficialRatings=PG|R");
        assert_eq!(
            q.official_ratings,
            Some(vec!["PG".to_string(), "R".to_string()])
        );
    }

    #[test]
    fn tags_filter_parses_pipe() {
        let q = parse_query("Tags=Christmas|Halloween");
        assert_eq!(
            q.tags,
            Some(vec!["Christmas".to_string(), "Halloween".to_string()])
        );
    }

    #[test]
    fn filter_fields_default_to_none_when_absent() {
        let q = parse_query("IncludeItemTypes=Movie");
        assert!(
            q.years
                .is_none()
        );
        assert!(
            q.genres
                .is_none()
        );
        assert!(
            q.official_ratings
                .is_none()
        );
        assert!(
            q.tags
                .is_none()
        );
    }

    #[test]
    fn stream_rule_audio_language_round_trips() {
        let rule = StreamRule::AudioLanguage {
            op: SetOp::Is,
            values: vec!["rus".to_string()],
        };
        let json = serde_json::to_string(&rule).unwrap();
        assert_eq!(
            json,
            r#"{"field":"audio_language","op":"is","values":["rus"]}"#
        );
        let back: StreamRule = serde_json::from_str(&json).unwrap();
        assert_eq!(rule, back);
    }

    #[test]
    fn stream_rule_size_round_trips() {
        let rule = StreamRule::Size {
            op: NumericOp::Gt,
            value: 20_000_000_000,
        };
        let json = serde_json::to_string(&rule).unwrap();
        assert_eq!(json, r#"{"field":"size","op":"gt","value":20000000000}"#);
        let back: StreamRule = serde_json::from_str(&json).unwrap();
        assert_eq!(rule, back);
    }

    #[test]
    fn language_label_maps_known_codes_and_falls_back() {
        assert_eq!(language_label("rus"), "Russian");
        assert_eq!(language_label("ENG"), "English");
        assert_eq!(language_label("fra"), "French");
        assert_eq!(language_label("deu"), "German");
        assert_eq!(language_label("xxx"), "xxx");
    }

    #[test]
    fn language_code_from_name_maps_addon_language_names() {
        assert_eq!(language_code_from_name("English"), Some("eng"));
        assert_eq!(language_code_from_name("spanish"), Some("spa"));
        assert_eq!(language_code_from_name("Latino"), Some("spa"));
        assert_eq!(language_code_from_name("Portuguese (Brazil)"), Some("por"));
        assert_eq!(language_code_from_name("French"), Some("fre"));
        assert_eq!(language_code_from_name("Dutch"), Some("dut"));
        // Names hunch gives for release-name tags.
        assert_eq!(language_code_from_name("Catalan"), Some("cat"));
        assert_eq!(language_code_from_name("nl-be"), Some("dut"));
        // Markers of more audio than listed.
        for label in ["Multi", "MULTi", "Dual Audio", "mul"] {
            assert_eq!(language_code_from_name(label), Some("mul"), "{label}");
        }
        assert_eq!(language_code_from_name("und"), Some("und"));
        for label in ["Dubbed", "Original", "Unknown", ""] {
            assert_eq!(language_code_from_name(label), None, "{label}");
        }
    }

    #[test]
    fn normalize_lang_code_maps_terminologic_to_bibliographic() {
        assert_eq!(normalize_lang_code("fra"), "fre");
        assert_eq!(normalize_lang_code("DEU"), "ger");
        assert_eq!(normalize_lang_code("rus"), "rus");
    }

    #[test]
    fn common_audio_languages_includes_russian_and_english() {
        let codes: Vec<&str> = common_audio_languages()
            .iter()
            .map(|(c, _)| *c)
            .collect();
        assert!(codes.contains(&"rus"));
        assert!(codes.contains(&"eng"));
        assert!(!codes.contains(&"fra"));
        assert!(!codes.contains(&"deu"));
    }

    #[test]
    fn format_size_rule_picks_gib_for_large_values() {
        let v = 20 * 1024 * 1024 * 1024;
        assert_eq!(format_size_rule(NumericOp::Gt, v), "> 20.00 GiB");
        assert_eq!(format_size_rule(NumericOp::Lt, v), "< 20.00 GiB");
        assert_eq!(format_size_rule(NumericOp::Eq, v), "= 20.00 GiB");
        assert_eq!(format_size_rule(NumericOp::NotEq, v), "≠ 20.00 GiB");
    }

    #[test]
    fn format_bitrate_rule_shows_megabits() {
        assert_eq!(format_bitrate_rule(NumericOp::Gt, 8_000_000), "> 8.00 Mbps");
        assert_eq!(format_bitrate_rule(NumericOp::Lt, 2_500_000), "< 2.50 Mbps");
    }

    #[test]
    fn new_stream_rules_round_trip_through_json() {
        let rules = [
            (
                StreamRule::SubtitleLanguage {
                    op: SetOp::In,
                    values: vec!["por".to_string()],
                },
                serde_json::json!({"field": "subtitle_language", "op": "in", "values": ["por"]}),
            ),
            (
                StreamRule::Bitrate {
                    op: NumericOp::Lt,
                    value: 8_000_000,
                },
                serde_json::json!({"field": "bitrate", "op": "lt", "value": 8_000_000}),
            ),
            (
                StreamRule::Cached { value: true },
                serde_json::json!({"field": "cached", "value": true}),
            ),
        ];
        for (rule, json) in rules {
            assert_eq!(serde_json::to_value(&rule).unwrap(), json);
            assert_eq!(serde_json::from_value::<StreamRule>(json).unwrap(), rule);
        }
    }

    #[test]
    fn format_size_rule_falls_back_to_mib() {
        let v = 500 * 1024 * 1024;
        assert_eq!(format_size_rule(NumericOp::Gt, v), "> 500.00 MiB");
    }

    fn source_with_subs() -> MediaSourceInfo {
        MediaSourceInfo {
            id: uuid::Uuid::new_v4(),
            e_tag: uuid::Uuid::new_v4(),
            media_streams: vec![
                MediaStream {
                    type_: MediaStreamType::Audio,
                    index: 1,
                    language: Some("eng".to_string()),
                    ..Default::default()
                },
                MediaStream {
                    type_: MediaStreamType::Audio,
                    index: 2,
                    language: Some("fra".to_string()),
                    ..Default::default()
                },
                MediaStream {
                    type_: MediaStreamType::Subtitle,
                    index: 3,
                    language: Some("fra".to_string()),
                    is_text_subtitle_stream: true,
                    ..Default::default()
                },
                MediaStream {
                    type_: MediaStreamType::Subtitle,
                    index: 4,
                    language: Some("eng".to_string()),
                    is_text_subtitle_stream: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    fn user_cfg() -> UserConfiguration {
        UserConfiguration::default()
    }

    fn user_cfg_with_metadata_language(lang: &str) -> UserConfiguration {
        UserConfiguration {
            remux: Some(UserConfigurationRemux {
                metadata_language: (!lang.is_empty()).then(|| {
                    lang.parse()
                        .unwrap()
                }),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn metadata_language_override_when_user_differs_from_server() {
        let cfg = user_cfg_with_metadata_language("es");
        assert_eq!(
            cfg.metadata_language_override(Some("en")),
            Some(
                "es".parse()
                    .unwrap()
            )
        );
    }

    #[test]
    fn metadata_language_override_none_when_user_matches_server() {
        let cfg = user_cfg_with_metadata_language("EN");
        assert_eq!(cfg.metadata_language_override(Some("en")), None);
    }

    #[test]
    fn metadata_language_override_none_when_unset_or_empty() {
        assert_eq!(user_cfg().metadata_language_override(Some("en")), None);
        let cfg = user_cfg_with_metadata_language("");
        assert_eq!(cfg.metadata_language_override(Some("en")), None);
    }

    #[test]
    fn metadata_language_override_when_server_unset() {
        let cfg = user_cfg_with_metadata_language("fr");
        assert_eq!(
            cfg.metadata_language_override(None),
            Some(
                "fr".parse()
                    .unwrap()
            )
        );
    }

    #[test]
    fn keep_remux_extension_fills_omitted_extension_only() {
        let stored = user_cfg_with_metadata_language("es");
        let mut incoming = user_cfg();
        incoming.keep_remux_extension_from(Some(&stored));
        assert_eq!(incoming.remux, stored.remux);

        let mut explicit = user_cfg_with_metadata_language("");
        explicit.keep_remux_extension_from(Some(&stored));
        assert_eq!(
            explicit
                .remux
                .unwrap()
                .metadata_language,
            None
        );
    }

    #[test]
    fn user_configuration_rejects_an_invalid_metadata_language() {
        let json = serde_json::json!({ "remux": { "metadata_language": "english" } });
        assert!(serde_json::from_value::<UserConfiguration>(json).is_err());
        let json = serde_json::json!({ "remux": { "metadata_language": "" } });
        let cfg: UserConfiguration = serde_json::from_value(json).unwrap();
        assert_eq!(cfg.remux, Some(UserConfigurationRemux::default()));
    }

    #[test]
    fn user_configuration_remux_round_trips_under_remux_key() {
        let cfg = user_cfg_with_metadata_language("es");
        let json = serde_json::to_value(&cfg).unwrap();
        assert_eq!(json["remux"]["metadata_language"], "es");
        let back: UserConfiguration = serde_json::from_value(json).unwrap();
        assert_eq!(back, cfg);
    }

    /// No prefs, no server language, nothing flagged → the first audio track
    /// is the default, as in Jellyfin, and no subtitle is.
    #[test]
    fn resolve_no_container_default_when_nothing_flagged() {
        let mut src = source_with_subs();
        src.resolve_default_streams(&user_cfg(), None, None, None, None, None, None);
        assert_eq!(src.default_audio_stream_index, Some(1));
        assert_eq!(src.default_subtitle_stream_index, None);
    }

    /// A live MPEG-TS channel flags no track. Its audio is still the default,
    /// or some clients (Moonfin on Roku) play it silent.
    #[test]
    fn resolve_an_unflagged_live_channel_defaults_to_its_audio() {
        let mut src = MediaSourceInfo {
            media_streams: vec![
                MediaStream {
                    type_: MediaStreamType::Video,
                    index: 0,
                    ..Default::default()
                },
                MediaStream {
                    type_: MediaStreamType::Audio,
                    index: 1,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        src.resolve_default_streams(&user_cfg(), None, None, None, None, None, None);
        assert_eq!(src.default_audio_stream_index, Some(1));
        assert!(
            !src.media_streams[1].is_default,
            "the container's flag is left as it is"
        );
    }

    /// A filename guess's tracks are not the file's, so they get no default.
    #[test]
    fn resolve_a_filename_guess_gets_no_default_audio() {
        let mut src = source_with_subs();
        src.remux = Some(MediaSourceRemuxInfo {
            source: Some(ProbeOrigin::FilenameGuess),
            ..Default::default()
        });
        src.resolve_default_streams(&user_cfg(), None, None, None, None, None, None);
        assert_eq!(src.default_audio_stream_index, None);
    }

    /// A flagged stream is the container default.
    #[test]
    fn resolve_flagged_stream_is_container_default() {
        let mut src = source_with_subs();
        src.media_streams[3].is_default = true; // eng sub (index 4) flagged
        src.resolve_default_streams(&user_cfg(), None, None, None, None, None, None);
        assert_eq!(src.default_audio_stream_index, Some(1)); // audio unflagged: first
        assert_eq!(src.default_subtitle_stream_index, Some(4));
    }

    /// In "Always" mode the user's subtitle language wins.
    #[test]
    fn resolve_subtitle_preference_overrides_container_default() {
        let mut src = source_with_subs();
        src.media_streams[2].is_default = true; // fra sub flagged
        let mut cfg = user_cfg();
        cfg.subtitle_mode = SubtitleMode::Always;
        cfg.subtitle_language_preference = Some("eng".to_string());
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, Some(4));
    }

    /// A release with both a PGS (image) and an SRT (text) track in the same
    /// language must default to the text one — it works almost everywhere
    /// with no burn-in/OCR needed, unlike the image track. True regardless of
    /// which one happens to come first in the container's stream order.
    #[test]
    fn resolve_subtitle_prefers_text_over_image_in_same_language() {
        fn source(image_first: bool) -> MediaSourceInfo {
            let image = MediaStream {
                type_: MediaStreamType::Subtitle,
                index: 0,
                language: Some("eng".to_string()),
                codec: Some("pgssub".to_string()),
                ..Default::default()
            };
            let text = MediaStream {
                type_: MediaStreamType::Subtitle,
                index: 1,
                language: Some("eng".to_string()),
                codec: Some("subrip".to_string()),
                ..Default::default()
            };
            MediaSourceInfo {
                media_streams: if image_first {
                    vec![image, text]
                } else {
                    vec![text, image]
                },
                ..Default::default()
            }
        }
        let mut cfg = user_cfg();
        cfg.subtitle_mode = SubtitleMode::Always;
        cfg.subtitle_language_preference = Some("eng".to_string());

        let mut image_first = source(true);
        image_first.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(
            image_first.default_subtitle_stream_index,
            Some(1),
            "text (index 1) must win even though the image track (index 0) \
             comes first"
        );

        let mut text_first = source(false);
        text_first.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(text_first.default_subtitle_stream_index, Some(1));
    }

    /// Server metadata language is the fallback when the user has no preference.
    #[test]
    fn resolve_server_language_fallback() {
        let mut src = source_with_subs();
        let mut cfg = user_cfg();
        cfg.subtitle_mode = SubtitleMode::Always;
        src.resolve_default_streams(&cfg, Some("fr"), None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, Some(3));
    }

    /// Empty-string preference (Jellyfin's unset serialization) must NOT block
    /// the server metadata-language fallback.
    #[test]
    fn resolve_empty_string_pref_is_unset() {
        let mut src = source_with_subs();
        let mut cfg = user_cfg();
        cfg.subtitle_mode = SubtitleMode::Always;
        cfg.subtitle_language_preference = Some(String::new());
        src.resolve_default_streams(&cfg, Some("fr"), None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, Some(3));
    }

    /// User preference set to a language that matches nothing suppresses the
    /// server fallback; nothing is flagged, so there is no default at all.
    #[test]
    fn resolve_pref_set_but_no_match_suppresses_fallback() {
        let mut src = source_with_subs();
        let mut cfg = user_cfg();
        cfg.subtitle_language_preference = Some("jpn".to_string());
        src.resolve_default_streams(&cfg, Some("fr"), None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, None);
    }

    /// Client-requested index wins over everything (and -1 counts as unset).
    #[test]
    fn resolve_client_requested_wins_and_minus_one_is_unset() {
        let mut src = source_with_subs();
        let mut cfg = user_cfg();
        cfg.subtitle_language_preference = Some("fra".to_string());
        src.resolve_default_streams(&cfg, None, None, Some(2), Some(4), None, None);
        assert_eq!(src.default_audio_stream_index, Some(2));
        assert_eq!(src.default_subtitle_stream_index, Some(4));

        let mut src2 = source_with_subs();
        src2.resolve_default_streams(
            &user_cfg(),
            None,
            None,
            Some(-1),
            Some(-1),
            None,
            None,
        );
        assert_eq!(src2.default_audio_stream_index, Some(1));
        assert_eq!(src2.default_subtitle_stream_index, None);
    }

    /// Remembered selections win over language prefs.
    #[test]
    fn resolve_remembered_selection_wins() {
        let mut src = source_with_subs();
        let mut cfg = user_cfg();
        cfg.audio_language_preference = Some("fra".to_string());
        cfg.play_default_audio_track = false;
        src.resolve_default_streams(&cfg, None, None, None, None, Some(2), Some(4));
        assert_eq!(src.default_audio_stream_index, Some(2));
        assert_eq!(src.default_subtitle_stream_index, Some(4));
    }

    fn languages(
        audio: Option<&str>,
        subtitle: Option<RememberedSubtitle>,
    ) -> RememberedLanguages {
        RememberedLanguages {
            audio: audio.map(str::to_string),
            subtitle,
            ..Default::default()
        }
    }

    fn resolve_with(
        src: &mut MediaSourceInfo,
        cfg: &UserConfiguration,
        remembered_audio: Option<i64>,
        languages: &RememberedLanguages,
    ) {
        src.resolve_default_streams_remembering(
            cfg,
            None,
            None,
            None,
            None,
            remembered_audio,
            None,
            languages,
        );
    }

    /// The language the user last chose picks the matching track of *this*
    /// release, even when the remembered index points at another language.
    #[test]
    fn remembered_language_beats_a_remembered_index() {
        let mut src = source_with_subs();
        // Index 1 is English here, but the user last chose French.
        resolve_with(&mut src, &user_cfg(), Some(1), &languages(Some("fr"), None));
        assert_eq!(src.default_audio_stream_index, Some(2));
    }

    /// A language the release has no track for is skipped: the index (or the
    /// language preferences) decide instead of an unrelated track.
    #[test]
    fn remembered_language_missing_in_the_release_falls_through() {
        // The index belongs to another release: it must not pick an
        // unrelated language here.
        let mut src = source_with_subs();
        resolve_with(&mut src, &user_cfg(), Some(2), &languages(Some("de"), None));
        assert_eq!(
            src.default_audio_stream_index,
            Some(1),
            "the first track, not the other release's index"
        );
        let mut cfg = user_cfg();
        cfg.play_default_audio_track = false;
        cfg.audio_language_preference = Some("eng".to_string());
        let mut src = source_with_subs();
        resolve_with(&mut src, &cfg, Some(2), &languages(Some("de"), None));
        assert_eq!(
            src.default_audio_stream_index,
            Some(1),
            "the configured preference decides"
        );
        // Rows saved before languages existed still use their index.
        let mut src = source_with_subs();
        resolve_with(&mut src, &user_cfg(), Some(2), &languages(None, None));
        assert_eq!(src.default_audio_stream_index, Some(2));
    }

    /// A remembered "off" is not undone by a subtitle mode that would pick a
    /// track on its own.
    #[test]
    fn remembered_subtitles_off_beats_the_subtitle_mode() {
        let mut cfg = user_cfg();
        cfg.subtitle_mode = SubtitleMode::Always;
        let mut src = source_with_subs();
        resolve_with(
            &mut src,
            &cfg,
            None,
            &languages(None, Some(RememberedSubtitle::Off)),
        );
        assert_eq!(src.default_subtitle_stream_index, None);
        let mut src = source_with_subs();
        resolve_with(&mut src, &cfg, None, &languages(None, None));
        assert!(
            src.default_subtitle_stream_index
                .is_some()
        );
    }

    /// An explicit request from the client still wins over a remembered
    /// language, and turning remembering off ignores it.
    #[test]
    fn remembered_language_yields_to_the_client_and_to_the_setting() {
        let mut src = source_with_subs();
        src.resolve_default_streams_remembering(
            &user_cfg(),
            None,
            None,
            Some(1),
            None,
            None,
            None,
            &languages(Some("fr"), None),
        );
        assert_eq!(src.default_audio_stream_index, Some(1));

        let mut cfg = user_cfg();
        cfg.remember_audio_selections = false;
        cfg.remember_subtitle_selections = false;
        let mut src = source_with_subs();
        resolve_with(
            &mut src,
            &cfg,
            None,
            &languages(Some("fr"), Some(RememberedSubtitle::Language("fr".into()))),
        );
        assert_eq!(src.default_audio_stream_index, Some(1));
        assert_eq!(src.default_subtitle_stream_index, None);
    }

    /// A remembered index only counts on the source it was saved on. Another
    /// release of the same title can hold a different language at the same
    /// position, so it gets the original-language default instead.
    #[test]
    fn remembered_index_only_applies_to_its_own_source() {
        let saved_on = source_with_subs(); // index 1 = English
        let mut other = source_with_subs();
        other.media_streams[0].language = Some("rus".to_string()); // index 1
        other.media_streams[1].language = Some("eng".to_string()); // index 2
        let mut cfg = user_cfg();
        cfg.play_default_audio_track = true;
        let remembered = RememberedLanguages {
            indexes_source: Some(saved_on.id),
            ..Default::default()
        };
        let resolve = |src: &mut MediaSourceInfo| {
            src.resolve_default_streams_remembering(
                &cfg,
                None,
                Some("en"),
                None,
                None,
                Some(1),
                Some(3),
                &remembered,
            )
        };

        let mut src = saved_on.clone();
        resolve(&mut src);
        assert_eq!(src.default_audio_stream_index, Some(1));
        assert_eq!(src.default_subtitle_stream_index, Some(3));

        let mut src = other.clone();
        resolve(&mut src);
        assert_eq!(
            src.default_audio_stream_index,
            Some(2),
            "the original language decides, not index 1 (Russian here)"
        );
        assert_eq!(
            src.default_subtitle_stream_index, None,
            "the subtitle index belongs to the other release too"
        );
    }

    /// Subtitles follow the remembered language, and "off" stays off even when
    /// the container flags a subtitle as default.
    #[test]
    fn remembered_subtitle_language_and_off() {
        let mut src = source_with_subs();
        resolve_with(
            &mut src,
            &user_cfg(),
            None,
            &languages(None, Some(RememberedSubtitle::Language("fr".into()))),
        );
        assert_eq!(src.default_subtitle_stream_index, Some(3));

        let mut src = source_with_subs();
        src.media_streams[3].is_default = true;
        resolve_with(
            &mut src,
            &user_cfg(),
            None,
            &languages(None, Some(RememberedSubtitle::Off)),
        );
        assert_eq!(src.default_subtitle_stream_index, None);
    }

    #[test]
    fn remembered_subtitle_round_trips_through_its_stored_form() {
        assert_eq!(
            RememberedSubtitle::parse("off"),
            Some(RememberedSubtitle::Off)
        );
        assert_eq!(
            RememberedSubtitle::parse("fra"),
            Some(RememberedSubtitle::Language("fr".into()))
        );
        assert_eq!(RememberedSubtitle::parse(""), None);
        for stored in ["off", "fr"] {
            assert_eq!(
                RememberedSubtitle::parse(stored)
                    .unwrap()
                    .as_stored(),
                stored
            );
        }
    }

    /// PlayDefaultAudioTrack=true selects the track matching the title's
    /// original language from DB metadata (not the embedded default flag).
    #[test]
    fn resolve_play_default_audio_track_prefers_original_language() {
        let mut src = source_with_subs();
        let mut cfg = user_cfg();
        cfg.play_default_audio_track = true;
        src.resolve_default_streams(&cfg, None, Some("fra"), None, None, None, None);
        assert_eq!(src.default_audio_stream_index, Some(2));
    }

    /// PlayDefaultAudioTrack=true with no matching original-language track
    /// falls back to the container's embedded default flag.
    #[test]
    fn resolve_play_default_audio_track_falls_back_to_container_default() {
        let mut src = source_with_subs();
        src.media_streams[0].is_default = true; // eng audio index 1 flagged
        let mut cfg = user_cfg();
        cfg.play_default_audio_track = true;
        // "deu" not present in the source → container default (index 1) wins
        src.resolve_default_streams(&cfg, None, Some("deu"), None, None, None, None);
        assert_eq!(src.default_audio_stream_index, Some(1));
    }

    /// PlayDefaultAudioTrack=true with no original_language falls back to
    /// container embedded default.
    #[test]
    fn resolve_play_default_audio_track_no_original_language_uses_container_default() {
        let mut src = source_with_subs();
        src.media_streams[0].is_default = true; // eng audio index 1 flagged
        let mut cfg = user_cfg();
        cfg.play_default_audio_track = true;
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_audio_stream_index, Some(1));
    }

    /// PlayDefaultAudioTrack=false honors audio_language_preference.
    #[test]
    fn resolve_play_default_audio_false_honors_language_preference() {
        let mut src = source_with_subs();
        let mut cfg = user_cfg();
        cfg.play_default_audio_track = false;
        cfg.audio_language_preference = Some("fra".to_string());
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_audio_stream_index, Some(2));
    }

    /// SubtitleMode::None clears the selection; Always picks first non-forced.
    #[test]
    fn resolve_subtitle_modes() {
        let mut src = source_with_subs();
        let mut cfg = user_cfg();
        cfg.subtitle_mode = SubtitleMode::None;
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, None);

        let mut src = source_with_subs();
        let mut cfg = user_cfg();
        cfg.subtitle_mode = SubtitleMode::Always;
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, Some(3));
    }

    /// OnlyForced restricts the default to forced streams (none here → cleared).
    #[test]
    fn resolve_only_forced_mode() {
        let mut src = source_with_subs();
        src.media_streams[2].is_forced = true; // fra sub index 3 forced
        let mut cfg = user_cfg();
        cfg.subtitle_mode = SubtitleMode::OnlyForced;
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, Some(3));

        let mut src2 = source_with_subs();
        let mut cfg2 = user_cfg();
        cfg2.subtitle_mode = SubtitleMode::OnlyForced;
        src2.resolve_default_streams(&cfg2, None, None, None, None, None, None);
        assert_eq!(src2.default_subtitle_stream_index, None);
    }

    #[test]
    fn dolby_vision_is_named_by_its_profile_and_base_layer() {
        let video =
            |profile: Option<i64>, compat: Option<i64>, transfer: &str| MediaStream {
                type_: MediaStreamType::Video,
                dv_profile: profile,
                dv_bl_signal_compatibility_id: compat,
                rpu_present_flag: profile.map(|_| 1),
                bl_present_flag: profile.map(|_| 1),
                color_transfer: Some(transfer.to_string()),
                color_space: Some("bt2020nc".to_string()),
                color_primaries: Some("bt2020".to_string()),
                ..Default::default()
            };
        let range = |stream: MediaStream| {
            stream
                .video_color_range()
                .1
        };
        assert_eq!(range(video(None, None, "smpte2084")), VideoRangeType::Hdr10);
        assert_eq!(
            range(video(None, None, "arib-std-b67")),
            VideoRangeType::Hlg
        );
        assert_eq!(
            range(video(Some(5), Some(0), "smpte2084")),
            VideoRangeType::Dovi
        );
        assert_eq!(
            range(video(Some(7), Some(6), "smpte2084")),
            VideoRangeType::DoviWithEl
        );
        assert_eq!(
            range(video(Some(8), Some(1), "smpte2084")),
            VideoRangeType::DoviWithHdr10
        );
        assert_eq!(
            range(video(Some(8), Some(4), "arib-std-b67")),
            VideoRangeType::DoviWithHlg
        );
        assert_eq!(
            range(video(Some(8), Some(2), "bt709")),
            VideoRangeType::DoviWithSdr
        );
        assert_eq!(
            range(video(Some(10), Some(0), "smpte2084")),
            VideoRangeType::Dovi
        );

        let mut hdr10_plus = video(Some(8), Some(1), "smpte2084");
        hdr10_plus.hdr10_plus_present_flag = Some(true);
        assert_eq!(range(hdr10_plus), VideoRangeType::DoviWithHdr10Plus);

        // A configuration that doesn't match the picture names the picture.
        assert_eq!(range(video(Some(8), Some(1), "bt709")), VideoRangeType::Sdr);
        assert_eq!(
            range(video(Some(8), Some(6), "smpte2084")),
            VideoRangeType::Hdr10
        );

        // An MP4's Dolby Vision sample entry is enough.
        let mut tagged = video(None, None, "smpte2084");
        tagged.codec_tag = Some("dvh1".to_string());
        tagged.dv_profile = Some(8);
        tagged.dv_bl_signal_compatibility_id = Some(1);
        assert_eq!(range(tagged), VideoRangeType::DoviWithHdr10);
    }

    /// A source with one embedded English subtitle (index 2) and two addon
    /// subtitles appended after it: Dutch (3) and English (4).
    fn source_with_addon_subs() -> MediaSourceInfo {
        let subtitle = |index, lang: &str, is_external| MediaStream {
            type_: MediaStreamType::Subtitle,
            index,
            language: Some(lang.to_string()),
            codec: Some("subrip".to_string()),
            is_external,
            ..Default::default()
        };
        MediaSourceInfo {
            media_streams: vec![
                MediaStream {
                    type_: MediaStreamType::Audio,
                    index: 1,
                    language: Some("eng".to_string()),
                    ..Default::default()
                },
                subtitle(2, "eng", false),
                subtitle(3, "nld", true),
                subtitle(4, "eng", true),
            ],
            ..Default::default()
        }
    }

    /// Jellyfin's "Default" mode turns on an external subtitle, in the
    /// preferred language first, and nothing when there is no external,
    /// default or forced one.
    #[test]
    fn default_mode_turns_on_an_external_subtitle_like_jellyfin() {
        let mut cfg = user_cfg();
        cfg.subtitle_language_preference = Some("nld".to_string());
        let mut src = source_with_addon_subs();
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, Some(3));

        let mut src = source_with_addon_subs();
        src.media_streams
            .retain(|s| !s.is_external);
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, None);
    }

    /// The file's own subtitles come before addon ones: a default-flagged
    /// embedded track wins in "Default", an embedded track in the preferred
    /// language wins in "Always".
    #[test]
    fn embedded_subtitles_outrank_addon_subtitles() {
        let mut cfg = user_cfg();
        cfg.subtitle_language_preference = Some("eng".to_string());
        let addon = |src: &mut MediaSourceInfo| {
            for s in &mut src.media_streams {
                s.from_addon = s.is_external;
            }
        };

        let mut src = source_with_addon_subs();
        addon(&mut src);
        src.media_streams[1].is_default = true;
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, Some(2));

        cfg.subtitle_mode = SubtitleMode::Always;
        let mut src = source_with_addon_subs();
        addon(&mut src);
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, Some(2));

        // Nothing of the file's own flagged: "Default" turns on the addon one.
        cfg.subtitle_mode = SubtitleMode::Default;
        let mut src = source_with_addon_subs();
        addon(&mut src);
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, Some(4));
    }

    /// A remembered index that now names a subtitle for another episode is
    /// not picked automatically; an explicit request still is.
    #[test]
    fn a_remembered_index_skips_a_subtitle_marked_skip() {
        let mut cfg = user_cfg();
        cfg.subtitle_mode = SubtitleMode::OnlyForced;
        cfg.remember_subtitle_selections = true;
        let mut src = source_with_addon_subs();
        src.media_streams[2].skip_default_selection = true;
        src.resolve_default_streams(&cfg, None, None, None, None, None, Some(3));
        assert_eq!(src.default_subtitle_stream_index, None);

        let mut src = source_with_addon_subs();
        src.media_streams[2].skip_default_selection = true;
        src.resolve_default_streams(&cfg, None, None, None, Some(3), None, None);
        assert_eq!(src.default_subtitle_stream_index, Some(3));
    }

    /// A remembered language keeps the file's own track over an addon one,
    /// even when the addon one is text and the file's is an image.
    #[test]
    fn a_remembered_language_keeps_the_files_own_track() {
        let mut src = source_with_addon_subs();
        src.media_streams[1].codec = Some("pgssub".to_string());
        src.media_streams[3].from_addon = true;
        let stream = src
            .best_subtitle_for_language("en")
            .map(|s| s.index);
        assert_eq!(stream, Some(2));
    }

    /// A subtitle marked `skip_default_selection` (named for another episode)
    /// stays listed but is never picked.
    #[test]
    fn a_subtitle_marked_skip_is_never_the_default() {
        let mut cfg = user_cfg();
        cfg.subtitle_mode = SubtitleMode::Always;
        cfg.subtitle_language_preference = Some("nld".to_string());
        let mut src = source_with_addon_subs();
        src.media_streams[2].skip_default_selection = true;
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, None);
    }

    /// "Always" takes the first full subtitle in the preferred language,
    /// external first; "Smart" turns nothing on when the audio is already in
    /// that language.
    #[test]
    fn always_and_smart_follow_the_preferred_language() {
        let mut cfg = user_cfg();
        cfg.subtitle_language_preference = Some("eng".to_string());
        cfg.subtitle_mode = SubtitleMode::Always;
        let mut src = source_with_addon_subs();
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, Some(4));

        cfg.subtitle_mode = SubtitleMode::Smart;
        let mut src = source_with_addon_subs();
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(
            src.default_subtitle_stream_index, None,
            "audio is English already"
        );

        cfg.subtitle_language_preference = Some("nld".to_string());
        let mut src = source_with_addon_subs();
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, Some(3));
    }

    /// Subtitle mode "None" also ignores a remembered subtitle, as in
    /// Jellyfin; a subtitle the client asks for still wins.
    #[test]
    fn none_mode_ignores_remembered_subtitles_but_not_a_request() {
        let mut cfg = user_cfg();
        cfg.subtitle_mode = SubtitleMode::None;
        cfg.remember_subtitle_selections = true;
        let mut src = source_with_addon_subs();
        src.resolve_default_streams(&cfg, None, None, None, None, None, Some(4));
        assert_eq!(src.default_subtitle_stream_index, None);

        let mut src = source_with_addon_subs();
        src.resolve_default_streams(&cfg, None, None, None, Some(3), None, Some(4));
        assert_eq!(src.default_subtitle_stream_index, Some(3));
    }

    /// A subtitle language preference picks the full track, not a forced-only
    /// one listed before it.
    #[test]
    fn a_preferred_language_skips_its_forced_only_tracks() {
        let subtitle = |index, codec: &str, is_forced| MediaStream {
            type_: MediaStreamType::Subtitle,
            index,
            language: Some("eng".to_string()),
            codec: Some(codec.to_string()),
            is_forced,
            ..Default::default()
        };
        let source = || MediaSourceInfo {
            media_streams: vec![
                subtitle(3, "pgssub", true),
                subtitle(4, "subrip", true),
                subtitle(5, "pgssub", false),
                subtitle(6, "subrip", false),
            ],
            ..Default::default()
        };
        let mut cfg = user_cfg();
        cfg.subtitle_mode = SubtitleMode::Always;
        cfg.subtitle_language_preference = Some("eng".to_string());

        let mut src = source();
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, Some(6));

        // Forced only: the text one of the two forced tracks.
        cfg.subtitle_mode = SubtitleMode::OnlyForced;
        let mut src = source();
        src.resolve_default_streams(&cfg, None, None, None, None, None, None);
        assert_eq!(src.default_subtitle_stream_index, Some(4));
    }

    /// Resolving must never rewrite per-stream is_default flags.
    #[test]
    fn resolve_leaves_stream_flags_untouched() {
        let mut src = source_with_subs();
        src.media_streams[3].is_default = true; // eng sub index 4
        let flags_before: Vec<bool> = src
            .media_streams
            .iter()
            .map(|s| s.is_default)
            .collect();
        let mut cfg = user_cfg();
        cfg.subtitle_language_preference = Some("fra".to_string());
        src.resolve_default_streams(&cfg, Some("fr"), None, None, None, None, None);
        let flags_after: Vec<bool> = src
            .media_streams
            .iter()
            .map(|s| s.is_default)
            .collect();
        assert_eq!(flags_before, flags_after);
    }

    #[test]
    fn test_profile_condition_deserializes_numbers_booleans_and_strings() {
        let json_num =
            r#"{"Condition": "Equals", "Property": "AudioChannels", "Value": 6}"#;
        let cond: ProfileCondition = serde_json::from_str(json_num).unwrap();
        assert_eq!(
            cond.value
                .as_deref(),
            Some("6")
        );

        let json_str =
            r#"{"Condition": "Equals", "Property": "AudioChannels", "Value": "6"}"#;
        let cond: ProfileCondition = serde_json::from_str(json_str).unwrap();
        assert_eq!(
            cond.value
                .as_deref(),
            Some("6")
        );

        let json_bool =
            r#"{"Condition": "Equals", "Property": "IsAnamorphic", "Value": true}"#;
        let cond: ProfileCondition = serde_json::from_str(json_bool).unwrap();
        assert_eq!(
            cond.value
                .as_deref(),
            Some("true")
        );

        let json_null =
            r#"{"Condition": "Equals", "Property": "Height", "Value": null}"#;
        let cond: ProfileCondition = serde_json::from_str(json_null).unwrap();
        assert_eq!(cond.value, None);

        let json_empty =
            r#"{"Condition": "Equals", "Property": "Height", "Value": "   "}"#;
        let cond: ProfileCondition = serde_json::from_str(json_empty).unwrap();
        assert_eq!(cond.value, None);
    }

    #[test]
    fn test_base_item_dto_empty_arrays_serialized() {
        let dto = BaseItemDto::default();
        let json = serde_json::to_string(&dto).unwrap();
        assert!(
            json.contains(r#""Studios":[]"#),
            "Expected 'Studios':[] in JSON: {json}"
        );
        assert!(
            json.contains(r#""People":[]"#),
            "Expected 'People':[] in JSON: {json}"
        );
        assert!(
            json.contains(r#""Genres":[]"#),
            "Expected 'Genres':[] in JSON: {json}"
        );
        assert!(
            json.contains(r#""Tags":[]"#),
            "Expected 'Tags':[] in JSON: {json}"
        );
        assert!(
            json.contains(r#""GenreItems":[]"#),
            "Expected 'GenreItems':[] in JSON: {json}"
        );
        assert!(
            json.contains(r#""Artists":[]"#),
            "Expected 'Artists':[] in JSON: {json}"
        );
    }

    #[test]
    fn profile_condition_vocabulary_round_trips_known_and_unknown_values() {
        let rotation: ProfileCondition = serde_json::from_value(serde_json::json!({
            "Condition": "Equals",
            "Property": "VideoRotation",
            "Value": "0",
            "IsRequired": true
        }))
        .unwrap();
        assert_eq!(
            rotation.property,
            Some(ProfileConditionProperty::VideoRotation)
        );

        let profile: ProfileCondition = serde_json::from_value(serde_json::json!({
            "Condition": "LessThanEqual",
            "Property": "FutureJellyfinProperty",
            "Value": "42",
            "IsRequired": true
        }))
        .unwrap();

        assert_eq!(profile.condition, Some(ProfileConditionType::LessThanEqual));
        assert_eq!(
            profile.property,
            Some(ProfileConditionProperty::Other(
                "FutureJellyfinProperty".to_string()
            ))
        );

        let json = serde_json::to_value(profile).unwrap();
        assert_eq!(json["Condition"], "LessThanEqual");
        assert_eq!(json["Property"], "FutureJellyfinProperty");
    }

    #[test]
    fn transcode_reason_names_round_trip_through_strum() {
        let reasons = TranscodeReasons::from_query_value(
            "VideoRotationNotSupported,AudioChannelsNotSupported,FutureReason",
        );

        assert!(
            reasons
                .contains(&TranscodeReason::VideoRotationNotSupported(String::new()))
        );
        assert!(
            reasons
                .contains(&TranscodeReason::AudioChannelsNotSupported(String::new()))
        );
        assert!(TranscodeReason::VideoRotationNotSupported(String::new()).is_video());
        assert!(!TranscodeReason::AudioChannelsNotSupported(String::new()).is_video());
        assert_eq!(
            reasons
                .to_query_value()
                .as_deref(),
            Some("VideoRotationNotSupported,AudioChannelsNotSupported")
        );
    }

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[test]
    fn metadata_rules_round_trip_as_snake_case_fields() {
        for (json, rule) in [
            (
                serde_json::json!({"field": "runtime", "op": "lte", "value": 100}),
                FilterRule::Runtime {
                    op: NumericOp::Lte,
                    value: 100,
                },
            ),
            (
                serde_json::json!({"field": "popularity", "op": "gte", "value": 40.0}),
                FilterRule::Popularity {
                    op: NumericOp::Gte,
                    value: 40.0,
                },
            ),
            (
                serde_json::json!({"field": "date_added", "op": "lt", "value": 7}),
                FilterRule::DateAdded {
                    op: NumericOp::Lt,
                    value: 7,
                },
            ),
            (
                serde_json::json!({"field": "series_status", "op": "is", "values": ["ended"]}),
                FilterRule::SeriesStatus {
                    op: SetOp::Is,
                    values: vec!["ended".into()],
                },
            ),
            (
                serde_json::json!({"field": "season_count", "op": "eq", "value": 1}),
                FilterRule::SeasonCount {
                    op: NumericOp::Eq,
                    value: 1,
                },
            ),
        ] {
            assert_eq!(
                serde_json::from_value::<FilterRule>(json.clone()).unwrap(),
                rule
            );
            assert_eq!(serde_json::to_value(&rule).unwrap(), json);
        }
    }

    #[test]
    fn a_collection_filter_on_user_marks_depends_on_who_asks() {
        let with = |rule| CollectionFilter {
            groups: vec![FilterGroup {
                rules: vec![rule],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(with(FilterRule::InProgress { value: true }).is_per_user());
        assert!(with(FilterRule::Watchlist { value: true }).is_per_user());
        assert!(with(FilterRule::Favorite { value: true }).is_per_user());
        assert!(with(FilterRule::Played { value: false }).is_per_user());
        assert!(
            with(FilterRule::ForYou {
                dimension: ForYouDimension::Genre,
                seeds: None,
                window_days: None,
                top_attributes: None,
                max_share: None,
                min_overlap: None,
                limit: None,
                fill_with_genres: None,
            })
            .is_per_user()
        );
        assert!(!with(FilterRule::HasTrailer { value: true }).is_per_user());
        assert!(!CollectionFilter::default().is_per_user());
    }

    #[test]
    fn for_you_rule_needs_only_its_field() {
        let rule: FilterRule = serde_json::from_str(r#"{"field":"for_you"}"#).unwrap();
        assert_eq!(
            rule,
            FilterRule::ForYou {
                dimension: ForYouDimension::Genre,
                seeds: None,
                window_days: None,
                top_attributes: None,
                max_share: None,
                min_overlap: None,
                limit: None,
                fill_with_genres: None,
            }
        );
        let rule: FilterRule = serde_json::from_str(
            r#"{"field":"for_you","dimension":"director","seeds":5}"#,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&rule).unwrap(),
            serde_json::json!({"field": "for_you", "dimension": "director", "seeds": 5})
        );
        let filter = CollectionFilter {
            groups: vec![FilterGroup {
                rules: vec![rule.clone()],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(filter.for_you_rule(), Some(&rule));
        assert_eq!(CollectionFilter::default().for_you_rule(), None);
    }

    #[test]
    fn for_you_mixed_dimension_round_trips() {
        let mixed: FilterRule =
            serde_json::from_str(r#"{"field":"for_you","dimension":"mixed"}"#).unwrap();
        assert!(matches!(
            mixed,
            FilterRule::ForYou {
                dimension: ForYouDimension::Mixed,
                min_overlap: None,
                ..
            }
        ));
        assert_eq!(
            serde_json::to_value(&mixed).unwrap(),
            serde_json::json!({"field": "for_you", "dimension": "mixed"})
        );
    }

    #[test]
    fn recent_seed_rule_round_trips_of_title() {
        let json = serde_json::json!({
            "field": "recent_seed",
            "seed": "director",
            "of_title": 3,
            "name": "More from {seed}"
        });
        let rule: FilterRule = serde_json::from_value(json.clone()).unwrap();
        assert!(matches!(
            rule,
            FilterRule::RecentSeed {
                seed: RecentSeedKind::Director,
                index: None,
                of_title: Some(3),
                ..
            }
        ));
        assert_eq!(serde_json::to_value(&rule).unwrap(), json);
    }

    #[test]
    fn recent_seed_rule_round_trips_and_is_per_user() {
        let rule: FilterRule = serde_json::from_str(
            r#"{"field":"recent_seed","seed":"actor","index":2,"name":"More with {seed}"}"#,
        )
        .unwrap();
        assert_eq!(
            rule,
            FilterRule::RecentSeed {
                seed: RecentSeedKind::Actor,
                index: Some(2),
                of_title: None,
                name: Some("More with {seed}".into()),
                window_days: None,
                min_overlap: None,
                limit: None,
                fill_with_partial_matches: None,
            }
        );
        assert_eq!(
            serde_json::to_value(&rule).unwrap(),
            serde_json::json!({"field": "recent_seed", "seed": "actor", "index": 2, "name": "More with {seed}"})
        );
        let fill: FilterRule = serde_json::from_str(
            r#"{"field":"recent_seed","fill_with_partial_matches":true}"#,
        )
        .unwrap();
        assert!(matches!(
            fill,
            FilterRule::RecentSeed {
                fill_with_partial_matches: Some(true),
                ..
            }
        ));
        assert_eq!(
            serde_json::to_value(&fill).unwrap(),
            serde_json::json!({"field": "recent_seed", "seed": "title", "fill_with_partial_matches": true})
        );
        let bare: FilterRule =
            serde_json::from_str(r#"{"field":"recent_seed"}"#).unwrap();
        assert!(matches!(
            bare,
            FilterRule::RecentSeed {
                seed: RecentSeedKind::Title,
                name: None,
                ..
            }
        ));
        let filter = |rule: FilterRule| CollectionFilter {
            groups: vec![FilterGroup {
                rules: vec![rule],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(filter(rule.clone()).is_per_user());
        assert_eq!(filter(rule.clone()).for_you_rule(), Some(&rule));
        assert_eq!(filter(rule.clone()).recent_seed_name_rule(), Some(&rule));
        assert_eq!(filter(bare).recent_seed_name_rule(), None);
        assert_eq!(RecentSeedKind::Title.dimension(), None);
        assert_eq!(
            RecentSeedKind::Director.dimension(),
            Some(ForYouDimension::Director)
        );
    }

    #[test]
    fn watchlist_rule_round_trips_as_a_snake_case_field() {
        let rule: FilterRule =
            serde_json::from_str(r#"{"field":"watchlist","value":true}"#).unwrap();
        assert_eq!(rule, FilterRule::Watchlist { value: true });
        assert_eq!(
            serde_json::to_value(&rule).unwrap(),
            serde_json::json!({"field": "watchlist", "value": true})
        );
    }

    #[test]
    fn in_progress_rule_round_trips_as_a_snake_case_field() {
        let json = serde_json::json!({"field": "in_progress", "value": true});
        let rule: FilterRule = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(rule, FilterRule::InProgress { value: true });
        assert_eq!(serde_json::to_value(&rule).unwrap(), json);
    }

    #[test]
    fn watchlist_and_ignored_toggle_between_post_and_delete() {
        let (user_id, item_id) = (id(1), id(2));
        let watch = ToggleWatchlist {
            user_id,
            item_id,
            watchlist: true,
        };
        assert_eq!(watch.method(), Method::POST);
        assert_eq!(
            ToggleWatchlist {
                watchlist: false,
                ..watch.clone()
            }
            .method(),
            Method::DELETE
        );
        assert_eq!(
            watch.path(),
            format!("/remux/users/{user_id}/watchlist/{item_id}")
        );
        let ignore = ToggleIgnored {
            user_id,
            item_id,
            ignored: false,
        };
        assert_eq!(ignore.method(), Method::DELETE);
        assert_eq!(
            ignore.path(),
            format!("/remux/users/{user_id}/ignored/{item_id}")
        );
    }

    #[test]
    fn a_library_of_an_unknown_kind_still_reads() {
        let view = |collection_type: &str, kind: &str| {
            serde_json::from_value::<BaseItemDto>(serde_json::json!({
                "Id": id(1), "Name": "New", "Type": "CollectionFolder",
                "CollectionType": collection_type,
                "Remux": { "CollectionMediaKind": kind, "Promoted": true },
            }))
            .unwrap()
        };
        let known = view("homevideos", "recording");
        assert_eq!(known.collection_type, Some(CollectionType::Homevideos));
        assert_eq!(
            known
                .remux
                .unwrap()
                .collection_media_kind,
            Some(MediaKind::Recording)
        );
        let unknown = view("holograms", "hologram");
        assert_eq!(unknown.collection_type, Some(CollectionType::Other));
        let remux = unknown
            .remux
            .unwrap();
        assert_eq!(remux.collection_media_kind, None);
        assert_eq!(remux.promoted, Some(true));
        assert_eq!(
            serde_json::to_value(CollectionType::Other).unwrap(),
            "unknown"
        );
    }

    #[test]
    fn items_query_reads_watchlist_and_ignored_from_either_form() {
        let filtered = |filter| GetItemsQuery {
            filters: Some(vec![filter]),
            ..Default::default()
        };
        assert_eq!(filtered(ItemFilter::IsWatchlist).watchlist(), Some(true));
        assert_eq!(filtered(ItemFilter::IsIgnored).ignored(), Some(true));
        let explicit = GetItemsQuery {
            is_watchlist: Some(false),
            is_ignored: Some(false),
            filters: Some(vec![ItemFilter::IsWatchlist, ItemFilter::IsIgnored]),
            ..Default::default()
        };
        assert_eq!(explicit.watchlist(), Some(false));
        assert_eq!(explicit.ignored(), Some(false));
        let bare = GetItemsQuery::default();
        assert_eq!((bare.watchlist(), bare.ignored()), (None, None));
    }

    #[test]
    fn favorite_and_played_toggle_between_post_and_delete() {
        let (user_id, item_id) = (id(1), id(2));
        let on = ToggleFavorite {
            user_id,
            item_id,
            favorite: true,
        };
        let off = ToggleFavorite {
            favorite: false,
            ..on.clone()
        };
        assert_eq!(on.method(), Method::POST);
        assert_eq!(off.method(), Method::DELETE);
        assert_eq!(
            on.path(),
            format!("/users/{user_id}/favoriteitems/{item_id}")
        );

        let played = TogglePlayed {
            user_id,
            item_id,
            played: true,
        };
        assert_eq!(played.method(), Method::POST);
        assert_eq!(
            TogglePlayed {
                played: false,
                ..played.clone()
            }
            .method(),
            Method::DELETE
        );
        assert_eq!(
            played.path(),
            format!("/users/{user_id}/playeditems/{item_id}")
        );
    }

    #[test]
    fn latest_query_uses_jellyfin_parameter_names() {
        let ep = GetItemsLatest(ItemsLatestQuery {
            parent_id: Some(id(3)),
            include_item_types: Some(vec![MediaType::Movie, MediaType::Series]),
            limit: Some(12),
            group_items: Some(false),
            ..Default::default()
        });
        let query = ep.query();
        let get = |k: &str| {
            query
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("Limit"), Some("12"));
        assert_eq!(get("GroupItems"), Some("false"));
        assert_eq!(get("IncludeItemTypes"), Some("Movie%2CSeries"));
        assert_eq!(query.len(), 4, "unset options must not be sent: {query:?}");
    }

    #[test]
    fn display_preferences_send_client_and_user_as_query() {
        let get = GetDisplayPreferences {
            id: "usersettings".into(),
            user_id: Some(id(4)),
            client: "remux-web".into(),
        };
        assert_eq!(get.path(), "/displaypreferences/usersettings");
        assert_eq!(
            get.query(),
            vec![
                ("UserId".to_string(), id(4).to_string()),
                ("Client".to_string(), "remux-web".to_string()),
            ]
        );
    }

    #[test]
    fn playback_info_body_is_pascal_case_and_skips_unset_fields() {
        let body = serde_json::to_value(PlaybackInfoRequest {
            enable_direct_play: Some(true),
            max_streaming_bitrate: Some(8_000_000),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            body,
            serde_json::json!({"EnableDirectPlay": true, "MaxStreamingBitrate": 8000000})
        );
        let ep = GetPlaybackInfo {
            item_id: id(5),
            request: PlaybackInfoRequest::default(),
        };
        assert_eq!(ep.method(), Method::POST);
        assert_eq!(ep.path(), format!("/items/{}/playbackinfo", id(5)));
    }

    #[test]
    fn image_url_spells_query_keys_like_jellyfin() {
        let base = url::Url::parse("http://remux.local:3000/").unwrap();
        let url = item_image_url(
            &base,
            id(6),
            ImageType::Primary,
            &ImageQuery {
                max_width: Some(300),
                fill_height: Some(450),
                quality: Some(80),
                ..Default::default()
            },
        );
        assert_eq!(url.path(), format!("/items/{}/images/primary", id(6)));
        assert_eq!(url.query(), Some("FillHeight=450&MaxWidth=300&Quality=80"));
    }

    #[test]
    fn video_stream_url_carries_static_flag_and_api_key() {
        let base = url::Url::parse("http://remux.local:3000/").unwrap();
        let url = video_stream_url(
            &base,
            id(7),
            &VideoStreamQuery {
                static_: Some(true),
                media_source_id: Some(id(8)),
                ..Default::default()
            },
            Some("secret"),
        );
        assert_eq!(url.path(), format!("/videos/{}/stream", id(7)));
        assert_eq!(
            url.query(),
            Some(format!("Static=true&MediaSourceId={}&ApiKey=secret", id(8)).as_str())
        );
    }

    #[test]
    fn media_stream_is_avc_serializes_with_jellyfin_casing() {
        let stream = MediaStream {
            is_avc: Some(true),
            ..Default::default()
        };
        let value = serde_json::to_value(&stream).unwrap();
        assert_eq!(value.get("IsAVC"), Some(&serde_json::json!(true)));
        let parsed: MediaStream =
            serde_json::from_value(serde_json::json!({ "IsAVC": true })).unwrap();
        assert_eq!(parsed.is_avc, Some(true));
    }
}
