use crate::{IntoApiError, OptionExt};
use anyhow::{Result, anyhow};
use axum::{extract::FromRequestParts, http::request::Parts};
use axum_anyhow::ApiError;
use chrono::{Duration, Utc, prelude::*};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::{self, collections::HashMap};
use tracing::{self};
use uuid::Uuid;

use crate::{AppState, common::get_uuid, db};

/// A device has a row per sign-in (see [`Device::save_sign_in`]). Device lists
/// read from this CTE, `device_rows`, which keeps each device's most recently
/// active row, so a device shows up once.
const DEVICE_ROWS: &str = r#"
    WITH device_rows AS (
        SELECT * FROM devices d0
        WHERE d0.rowid = (
            SELECT d1.rowid FROM devices d1
            WHERE d1.user_id = d0.user_id AND d1.id = d0.id
            ORDER BY d1.last_activity_at DESC, d1.rowid DESC
            LIMIT 1
        )
    )
"#;

/// How stale a device's `last_activity_at` may get before a signed-in
/// request writes it again. Device name, client, version and IP changes are
/// written at once.
const ACTIVITY_WRITE_INTERVAL: Duration = Duration::seconds(60);

#[derive(Debug, Clone, Default, Serialize, Deserialize, sqlx::FromRow)]
#[serde(rename_all = "PascalCase")]
pub struct Device {
    pub id: String,
    pub access_token: remux_utils::Secret<String>,
    pub user_id: Uuid,
    pub name: String,
    pub app_name: String,
    pub app_version: String,
    pub last_activity_at: Option<DateTime<Utc>>,
    pub capabilities: Option<sqlx::types::Json<crate::api::ClientCapabilitiesDto>>,
    pub device_profile: Option<sqlx::types::Json<remux_sdks::remux::DeviceProfile>>,
    /// `None` until known. Playback fills it in only while it is `None`
    /// (`mark_4k_capable`); an admin can set either value or clear it.
    #[serde(skip)]
    pub is_4k_capable: Option<bool>,
    pub remote_ip: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
}

impl Device {
    pub fn four_k_support(&self) -> crate::api::FourKSupport {
        match self.is_4k_capable {
            None => crate::api::FourKSupport::Auto,
            Some(true) => crate::api::FourKSupport::Supported,
            Some(false) => crate::api::FourKSupport::Unsupported,
        }
    }

    /// Set whether this user's device supports 4K. Auto clears it, so
    /// playback can fill it in again. Returns false when no such device
    /// exists.
    pub async fn set_4k_support(
        db: &SqlitePool,
        user_id: Uuid,
        device_id: &str,
        support: crate::api::FourKSupport,
    ) -> Result<bool> {
        let value = match support {
            crate::api::FourKSupport::Auto => None,
            crate::api::FourKSupport::Supported => Some(true),
            crate::api::FourKSupport::Unsupported => Some(false),
        };
        let result = sqlx::query(
            "UPDATE devices SET is_4k_capable = ? \
             WHERE user_id = ? AND lower(id) = lower(?)",
        )
        .bind(value)
        .bind(user_id)
        .bind(device_id)
        .execute(db)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub fn jellyfin_client(&self) -> Box<dyn crate::jellyfin_client::JellyfinClient> {
        crate::jellyfin_client::from_device(self)
    }

    /// Sign this device in with its access token: insert a row for it and
    /// delete the device's other rows, so their tokens stop working.
    pub async fn save(&self, db: &SqlitePool) -> Result<()> {
        self.save_replacing(db, None)
            .await
    }

    /// The tokens this user's device holds now. A sign-in reads them when it
    /// starts and passes them to [`Self::save_sign_in`].
    pub async fn tokens_at_sign_in(
        db: &SqlitePool,
        username: &str,
        device_id: Option<&str>,
    ) -> Result<Vec<String>> {
        let Some(device_id) = device_id else {
            return Ok(Vec::new());
        };
        let tokens = sqlx::query_scalar(
            r#"
            SELECT d.access_token
            FROM devices d
            WHERE d.id = ?2 AND d.user_id = (
                -- The user `User::get_by_username` finds.
                SELECT id
                FROM users
                WHERE username = ?1 COLLATE NOCASE
                ORDER BY username = ?1 DESC
                LIMIT 1
            )
            "#,
        )
        .bind(username)
        .bind(device_id)
        .fetch_all(db)
        .await?;
        Ok(tokens)
    }

    /// Insert a row for this sign-in and delete the device's rows whose tokens
    /// are in `earlier_tokens` (from [`Self::tokens_at_sign_in`]).
    ///
    /// As in Jellyfin, each sign-in has its own row and logs out only the rows
    /// that existed when it started, so sign-ins from one device that overlap
    /// (a client starting several components at once, or retrying) all keep a
    /// working token. The device's next sign-in ends them all.
    pub async fn save_sign_in(
        &self,
        db: &SqlitePool,
        earlier_tokens: &[String],
    ) -> Result<()> {
        self.save_replacing(db, Some(earlier_tokens))
            .await
    }

    /// Insert this row, carrying over the device's per-device state, then
    /// delete the device's other rows: those in `replace`, or all of them.
    async fn save_replacing(
        &self,
        db: &SqlitePool,
        replace: Option<&[String]>,
    ) -> Result<()> {
        let replace = replace
            .map(serde_json::to_string)
            .transpose()?;
        let mut tx = db
            .begin()
            .await?;
        sqlx::query(
            r#"
            INSERT INTO devices
                (user_id, access_token, id, name, app_name, app_version, created_at,
                 capabilities, device_profile, is_4k_capable, remote_ip)
            SELECT ?1, ?2, ?3, ?4, ?5, ?6, COALESCE(prev.created_at, ?7),
                prev.capabilities, prev.device_profile, prev.is_4k_capable,
                prev.remote_ip
            FROM (SELECT 1)
            LEFT JOIN (
                SELECT * FROM devices
                WHERE user_id = ?1 AND id = ?3
                ORDER BY last_activity_at DESC, rowid DESC
                LIMIT 1
            ) prev
            WHERE true
            ON CONFLICT(access_token) DO UPDATE SET
                name        = excluded.name,
                app_name    = excluded.app_name,
                app_version = excluded.app_version
            "#,
        )
        .bind(self.user_id)
        .bind(&self.access_token)
        .bind(&self.id)
        .bind(&self.name)
        .bind(&self.app_name)
        .bind(&self.app_version)
        .bind(Utc::now())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"
            DELETE FROM devices
            WHERE user_id = ?1 AND id = ?2 AND access_token != ?3
                AND (?4 IS NULL OR access_token IN (SELECT value FROM json_each(?4)))
            "#,
        )
        .bind(self.user_id)
        .bind(&self.id)
        .bind(&self.access_token)
        .bind(replace)
        .execute(&mut *tx)
        .await?;
        tx.commit()
            .await?;

        Ok(())
    }

    pub fn new_from_header(
        header: JellyfinAuthHeader,
        user: &db::User,
    ) -> Result<Self> {
        Ok(Self {
            id: header
                .device_id
                .unwrap_or_else(|| get_uuid().to_string()),
            name: header
                .device
                .unwrap_or_else(|| "Unknown Device".to_string()),
            app_name: header
                .client
                .unwrap_or_else(|| "Unknown Client".to_string()),
            app_version: header
                .version
                .unwrap_or_else(|| "1.0".to_string()),
            user_id: user
                .id
                .clone(),
            access_token: get_uuid()
                .to_string()
                .into(),
            ..Default::default()
        })
    }

    pub async fn get_by_access_token(
        db: &SqlitePool,
        token: &str,
    ) -> Result<Option<Self>> {
        let row = sqlx::query_as::<_, Self>(
            r#"
        SELECT *
        FROM devices
        WHERE access_token = ?1
        "#,
        )
        .bind(token)
        .fetch_optional(db)
        .await?;

        Ok(row)
    }

    pub async fn get_by_id(db: &SqlitePool, device_id: &str) -> Result<Option<Self>> {
        sqlx::query_as::<_, Self>(
            "SELECT * FROM devices WHERE lower(id) = lower(?1) \
             ORDER BY last_activity_at DESC, rowid DESC LIMIT 1",
        )
        .bind(device_id)
        .fetch_optional(db)
        .await
        .map_err(Into::into)
    }

    /// Every user's device with this id: a device id is only unique per user.
    pub async fn get_all_by_id(db: &SqlitePool, device_id: &str) -> Result<Vec<Self>> {
        sqlx::query_as::<_, Self>(&format!(
            "{DEVICE_ROWS} SELECT * FROM device_rows WHERE lower(id) = lower(?1)"
        ))
        .bind(device_id)
        .fetch_all(db)
        .await
        .map_err(Into::into)
    }

    /// Get all devices, optionally filtering to those active since `since`.
    pub async fn get_all(
        db: &SqlitePool,

        active_within: Option<std::time::Duration>,
    ) -> Result<Vec<Self>> {
        let devices = if let Some(duration) = active_within {
            let since = Utc::now()
                - Duration::from_std(duration)
                    .map_err(|e| anyhow::anyhow!("invalid duration: {e}"))?;

            sqlx::query_as::<_, Self>(&format!(
                "{DEVICE_ROWS} SELECT * FROM device_rows \
                 WHERE last_activity_at >= ? ORDER BY name"
            ))
            .bind(since)
            .fetch_all(db)
            .await?
        } else {
            sqlx::query_as::<_, Self>(&format!(
                "{DEVICE_ROWS} SELECT * FROM device_rows ORDER BY name"
            ))
            .fetch_all(db)
            .await?
        };

        Ok(devices)
    }

    /// Get devices with pagination; returns (items, total_count).
    /// When `username_filter` is provided, only devices belonging to users whose
    /// username contains the filter (case-insensitive) are returned.
    pub async fn get_paged(
        db: &SqlitePool,
        offset: i64,
        limit: Option<i64>,
        username_filter: Option<&str>,
    ) -> Result<(Vec<Self>, i64)> {
        // SQLite reads a negative limit as no limit.
        let limit = limit.unwrap_or(-1);
        let (total, items) = if let Some(pattern) = username_filter {
            let total: i64 = sqlx::query_scalar(&format!(
                "{DEVICE_ROWS} SELECT COUNT(*) FROM device_rows d JOIN users u ON d.user_id = u.id WHERE lower(u.username) LIKE ?"
            ))
            .bind(pattern)
            .fetch_one(db)
            .await?;

            let items = sqlx::query_as::<_, Self>(&format!(
                "{DEVICE_ROWS} SELECT d.* FROM device_rows d JOIN users u ON d.user_id = u.id WHERE lower(u.username) LIKE ? ORDER BY d.name LIMIT ? OFFSET ?"
            ))
            .bind(pattern)
            .bind(limit)
            .bind(offset)
            .fetch_all(db)
            .await?;

            (total, items)
        } else {
            let total: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM (SELECT DISTINCT user_id, id FROM devices)",
            )
            .fetch_one(db)
            .await?;

            let items = sqlx::query_as::<_, Self>(&format!(
                "{DEVICE_ROWS} SELECT * FROM device_rows ORDER BY name LIMIT ? OFFSET ?"
            ))
            .bind(limit)
            .bind(offset)
            .fetch_all(db)
            .await?;

            (total, items)
        };

        Ok((items, total))
    }

    /// Log out one sign-in: delete the row of this token only, as in Jellyfin.
    /// The device's other sign-ins keep working.
    pub async fn delete_by_access_token(db: &SqlitePool, token: &str) -> Result<bool> {
        let result = sqlx::query("DELETE FROM devices WHERE access_token = ?")
            .bind(token)
            .execute(db)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Revoke a device: delete all of its rows, except the one with
    /// `except_token` (e.g. the caller's own). Returns whether any was deleted.
    pub async fn delete_by_id(
        db: &SqlitePool,
        device_id: &str,
        user_id: &Uuid,
        except_token: Option<&str>,
    ) -> Result<bool> {
        let result = sqlx::query(
            "DELETE FROM devices WHERE id = ?1 AND user_id = ?2 \
             AND (?3 IS NULL OR access_token != ?3)",
        )
        .bind(device_id)
        .bind(user_id)
        .bind(except_token)
        .execute(db)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Delete all devices for a user, optionally skipping one token (e.g. the caller's own).
    pub async fn delete_all_for_user(
        db: &SqlitePool,
        user_id: &Uuid,
        except_token: Option<&str>,
    ) -> Result<u64> {
        let result = if let Some(token) = except_token {
            sqlx::query("DELETE FROM devices WHERE user_id = ? AND access_token != ?")
                .bind(user_id)
                .bind(token)
                .execute(db)
                .await?
        } else {
            sqlx::query("DELETE FROM devices WHERE user_id = ?")
                .bind(user_id)
                .execute(db)
                .await?
        };
        Ok(result.rows_affected())
    }

    /// Take the device name, client and version from the auth header.
    /// Returns true when any of them changed.
    fn merge_runtime_metadata_from_header(
        &mut self,
        header: &JellyfinAuthHeader,
    ) -> bool {
        // Only trust metadata updates for this exact device identity.
        if let Some(device_id) = header
            .device_id
            .as_deref()
        {
            if device_id != self.id {
                return false;
            }
        }

        let mut changed = false;
        for (field, value) in [
            (&mut self.name, &header.device),
            (&mut self.app_name, &header.client),
            (&mut self.app_version, &header.version),
        ] {
            if let Some(value) = value
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                && *field != value
            {
                *field = value.to_string();
                changed = true;
            }
        }
        changed
    }

    /// Record a signed-in request on this device. The row is written only
    /// when the name, client, version or IP changed, or when the stored
    /// activity time is at least `ACTIVITY_WRITE_INTERVAL` old, so a burst of
    /// requests doesn't write the same row on every one of them. Returns
    /// whether it wrote.
    pub async fn record_activity(
        &mut self,
        db: &SqlitePool,
        header: &JellyfinAuthHeader,
        remote_ip: Option<&str>,
    ) -> Result<bool> {
        let metadata_changed = self.merge_runtime_metadata_from_header(header);
        let ip_changed = remote_ip.is_some_and(|ip| {
            self.remote_ip
                .as_deref()
                != Some(ip)
        });
        let recent = self
            .last_activity_at
            .is_some_and(|at| {
                let age = Utc::now() - at;
                age >= Duration::zero() && age < ACTIVITY_WRITE_INTERVAL
            });
        if recent && !metadata_changed && !ip_changed {
            return Ok(false);
        }
        self.touch(db, remote_ip)
            .await?;
        Ok(true)
    }

    /// Update last_activity_at to now and refresh runtime-identifying fields
    /// (device name/client/version) when present.
    pub async fn touch(&self, db: &SqlitePool, remote_ip: Option<&str>) -> Result<()> {
        sqlx::query(
            "UPDATE devices SET last_activity_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), \
             remote_ip = COALESCE(?, remote_ip), \
             name = COALESCE(NULLIF(?, ''), name), \
             app_name = COALESCE(NULLIF(?, ''), app_name), \
             app_version = COALESCE(NULLIF(?, ''), app_version) \
             WHERE id = ? AND user_id = ?",
        )
        .bind(remote_ip)
        .bind(&self.name)
        .bind(&self.app_name)
        .bind(&self.app_version)
        .bind(&self.id)
        .bind(self.user_id)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Store client capabilities JSON for this device.
    pub async fn save_capabilities(
        db: &SqlitePool,
        user_id: Uuid,
        device_id: &str,
        caps: &crate::api::ClientCapabilitiesDto,
    ) -> Result<()> {
        // A device is (user_id, id): a client-supplied device id is not unique
        // across users, so filtering by id alone can update another user's
        // device. This updates all of the device's rows (one per sign-in).
        sqlx::query(
            "UPDATE devices SET capabilities = ? WHERE user_id = ? AND lower(id) = lower(?)",
        )
        .bind(sqlx::types::Json(caps))
        .bind(user_id)
        .bind(device_id)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Get the stored capabilities for this device, if present.
    pub fn parsed_capabilities(&self) -> Option<crate::api::ClientCapabilitiesDto> {
        self.capabilities
            .as_ref()
            .map(|j| {
                j.0.clone()
            })
    }

    /// Store the Jellyfin DeviceProfile for this device (used to sort MediaSources
    /// by capability on later requests that don't resend the full profile).
    pub async fn save_device_profile(
        db: &SqlitePool,
        user_id: Uuid,
        device_id: &str,
        profile: &remux_sdks::remux::DeviceProfile,
    ) -> Result<()> {
        // Same reasoning as save_capabilities: a device is (user_id, id), so a
        // device id alone can match another user's device.
        sqlx::query(
            "UPDATE devices SET device_profile = ? WHERE user_id = ? AND lower(id) = lower(?)",
        )
        .bind(sqlx::types::Json(profile))
        .bind(user_id)
        .bind(device_id)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Get the stored DeviceProfile for this device, if present.
    pub fn parsed_device_profile(&self) -> Option<remux_sdks::remux::DeviceProfile> {
        self.device_profile
            .as_ref()
            .map(|j| {
                j.0.clone()
            })
    }

    /// Record a confirmed 4K playback for this user's device. Only an
    /// unknown value is filled in, so an admin's choice stands; ordinary
    /// lower-resolution playback never clears it.
    pub async fn mark_4k_capable(
        db: &SqlitePool,
        user_id: Uuid,
        device_id: &str,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE devices SET is_4k_capable = 1 \
             WHERE user_id = ? AND lower(id) = lower(?) \
             AND is_4k_capable IS NULL",
        )
        .bind(user_id)
        .bind(device_id)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Load the user this device belongs to.
    pub async fn user(&self, db: &SqlitePool) -> Result<Option<db::User>> {
        db::User::get_by_id(db, &self.user_id).await
    }

    /// Get devices by user ID
    pub async fn get_by_user_id(db: &SqlitePool, user_id: &Uuid) -> Result<Vec<Self>> {
        let devices = sqlx::query_as::<_, Self>(&format!(
            "{DEVICE_ROWS} SELECT * FROM device_rows WHERE user_id = ?1 ORDER BY name"
        ))
        .bind(user_id)
        .fetch_all(db)
        .await?;

        Ok(devices)
    }
}

#[derive(Clone)]
pub struct AuthSession {
    pub device: Device,
    pub user: db::User,
}

impl AuthSession {
    /// This user's metadata language when it differs from the server
    /// default.
    pub async fn metadata_language(
        &self,
        db: &SqlitePool,
    ) -> Option<remux_sdks::remux::MetadataLanguage> {
        self.user
            .metadata_language(db)
            .await
    }
    /// The language an admin's edit applies to: `requested` when given,
    /// otherwise their own metadata language. `None` means the server
    /// language, stored on the media row.
    pub async fn editing_language(
        &self,
        db: &SqlitePool,
        requested: Option<remux_sdks::remux::MetadataLanguage>,
    ) -> Option<remux_sdks::remux::MetadataLanguage> {
        let Some(language) = requested else {
            return self
                .metadata_language(db)
                .await;
        };
        let server: Option<remux_sdks::remux::MetadataLanguage> =
            db::Settings::get_config_or_default(db)
                .await
                .preferred_metadata_language
                .and_then(|s| {
                    s.parse()
                        .ok()
                });
        (!server.is_some_and(|s| language.is_covered_by(&s))).then_some(language)
    }

    /// What this user sees instead of the server-language text and Primary
    /// image of `media`, for turning it into a response.
    pub async fn translations<'a>(
        &self,
        db: &SqlitePool,
        media: impl IntoIterator<Item = &'a db::Media>,
    ) -> db::Translations {
        self.user
            .translations(db, media)
            .await
    }
}

//#[async_trait]
impl FromRequestParts<AppState> for AuthSession {
    type Rejection = ApiError;

    /// Resolved once per request: a handler that also takes [`TargetUser`]
    /// extracts the session twice, and each resolve touches the device row.
    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if let Some(session) = parts
            .extensions
            .get::<AuthSession>()
        {
            return Ok(session.clone());
        }
        let session = Self::resolve(parts, state).await?;
        parts
            .extensions
            .insert(session.clone());
        Ok(session)
    }
}

/// The client's IP: what the reverse proxy says, else the address the
/// connection comes from. Anyone can send the headers, so this is only for
/// showing.
fn client_ip(
    headers: &http::HeaderMap,
    extensions: &http::Extensions,
) -> Option<String> {
    let header = |name: &str| {
        headers
            .get(name)?
            .to_str()
            .ok()?
            .split(',')
            .next()
            .map(str::trim)
            .filter(|ip| !ip.is_empty())
            .map(str::to_string)
    };
    header("X-Forwarded-For")
        .or_else(|| header("X-Real-IP"))
        .or_else(|| {
            extensions
                .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                .map(|peer| {
                    peer.0
                        .ip()
                        .to_canonical()
                        .to_string()
                })
        })
}

impl AuthSession {
    async fn resolve(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let jfauth = JellyfinAuthHeader::from_request_parts(parts, state).await?;
        let token = jfauth
            .token
            .as_deref()
            .context_unauthorized("forbidden")?;

        // device_id is optional — query-param-only auth (e.g. ?token=...)
        // doesn't carry a DeviceId. The device is looked up by token alone.
        let _device_id = jfauth
            .device_id
            .as_deref();

        let remote_ip = client_ip(&parts.headers, &parts.extensions);

        // First try the devices table (normal session token).
        if let Some(mut device) = Device::get_by_access_token(
            &state
                .ctx
                .db,
            token,
        )
        .await?
        {
            let _ = device
                .record_activity(
                    &state
                        .ctx
                        .db,
                    &jfauth,
                    remote_ip.as_deref(),
                )
                .await;
            let user = db::User::get_by_id(
                &state
                    .ctx
                    .db,
                &device.user_id,
            )
            .await?
            .context_unauthorized("forbidden")?;
            // A disabled account's existing tokens stop working, as in Jellyfin.
            if user.is_disabled() {
                return Err(anyhow!("user account is disabled")
                    .context_unauthorized("User account has been disabled."));
            }
            tracing::Span::current().record(
                "user",
                user.username
                    .as_str(),
            );
            return Ok(AuthSession { device, user });
        }

        // Fall back to the api_keys table. API keys are admin-scoped tokens.
        let api_key = db::ApiKey::get_by_token(
            &state
                .ctx
                .db,
            token,
        )
        .await?
        .context_unauthorized("forbidden")?;

        let user = sqlx::query_as::<_, db::User>(
            "SELECT * FROM users WHERE is_admin = 1 LIMIT 1",
        )
        .fetch_optional(
            &state
                .ctx
                .db,
        )
        .await?
        .context_unauthorized("forbidden")?;

        let synthetic_device = Device {
            id: format!(
                "apikey-{}",
                api_key
                    .access_token
                    .expose()
            ),
            access_token: api_key.access_token,
            user_id: user.id,
            name: api_key
                .app_name
                .clone(),
            app_name: api_key.app_name,
            app_version: String::new(),
            last_activity_at: None,
            capabilities: None,
            device_profile: None,
            is_4k_capable: None,
            remote_ip: None,
            created_at: None,
        };

        tracing::Span::current().record(
            "user",
            user.username
                .as_str(),
        );
        Ok(AuthSession {
            device: synthetic_device,
            user,
        })
    }
}

/// Best-effort user resolution from a device/API-key token, for endpoints
/// that must stay reachable without a session (e.g. Infuse's direct stream
/// URL, which carries `ApiKey` but no cookie or `PlaySessionId`) but still
/// want the caller's identity — for per-user cache scoping — when a valid
/// token is present. Unlike `AuthSession::from_request_parts`, an invalid or
/// missing token yields `None` instead of rejecting the request.
pub async fn resolve_user_id_from_token(db: &SqlitePool, token: &str) -> Option<Uuid> {
    if let Some(device) = Device::get_by_access_token(db, token)
        .await
        .ok()
        .flatten()
    {
        return Some(device.user_id);
    }
    db::ApiKey::get_by_token(db, token)
        .await
        .ok()
        .flatten()?;
    sqlx::query_as::<_, db::User>("SELECT * FROM users WHERE is_admin = 1 LIMIT 1")
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .map(|u| u.id)
}

/// Extractor that resolves a target `db::User` from the `user_id` path param
/// or `userId`/`UserId` query param. Falls back to the session user when absent.
/// Non-admins may only target themselves.
pub struct TargetUser(pub super::User);

impl FromRequestParts<AppState> for TargetUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let session = AuthSession::from_request_parts(parts, state).await?;

        let user_id = axum::extract::Path::<std::collections::HashMap<String, String>>::from_request_parts(parts, state)
            .await
            .ok()
            .and_then(|axum::extract::Path(p)| p.get("user_id").and_then(|s| s.parse::<Uuid>().ok()))
            .or_else(|| {
                // Query names match in any case, as in ASP.NET, plus the
                // `user_id` spelling every `#[query]` struct accepts.
                parts.uri.query()
                    .and_then(|q| serde_urlencoded::from_str::<Vec<(String, String)>>(q).ok())
                    .and_then(|pairs| {
                        pairs.into_iter().find_map(|(k, v)| {
                            k.replace('_', "")
                                .eq_ignore_ascii_case("userid")
                                .then(|| v.parse::<Uuid>().ok())
                                .flatten()
                        })
                    })
            })
            // Jellyfin treats an empty GUID as no user named.
            .filter(|id| !id.is_nil())
            .unwrap_or(session.user.id);

        if user_id
            == session
                .user
                .id
        {
            return Ok(TargetUser(session.user));
        }

        if !session
            .user
            .is_admin
        {
            return Err(anyhow!("Forbidden").context_forbidden("Forbidden"));
        }

        let user = super::User::get_by_id(
            &state
                .ctx
                .db,
            &user_id,
        )
        .await
        .map_err(|e| anyhow!(e).context_internal("db error"))?
        .context_not_found("user not found")?;

        Ok(TargetUser(user))
    }
}

/// Extractor that only succeeds for admin users. Derefs to AuthSession.
pub struct AdminSession(pub AuthSession);

impl FromRequestParts<AppState> for AdminSession {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let session = AuthSession::from_request_parts(parts, state).await?;
        if !session
            .user
            .is_admin
        {
            return Err(anyhow::anyhow!("forbidden").context_forbidden("forbidden"));
        }
        Ok(AdminSession(session))
    }
}

impl std::ops::Deref for AdminSession {
    type Target = AuthSession;
    fn deref(&self) -> &AuthSession {
        &self.0
    }
}

// todo theres also an old emby airh header. Should we support this?
#[derive(Debug, Clone, Default)]
pub struct JellyfinAuthHeader {
    pub client: Option<String>,
    pub device: Option<String>,
    pub device_id: Option<String>,
    pub version: Option<String>,
    pub token: Option<String>,
}

impl JellyfinAuthHeader {
    fn decode_header_text(value: &str) -> String {
        // Some clients send header values percent-encoded (for example
        // Jellyfin%20Web). Decode once so active-session labels are readable.
        let wrapped = format!("v={value}");
        url::form_urlencoded::parse(wrapped.as_bytes())
            .find_map(|(k, v)| if k == "v" { Some(v.into_owned()) } else { None })
            .unwrap_or_else(|| value.to_string())
    }

    fn from_str(header: &str) -> Result<Self> {
        let mut map = HashMap::new();
        let mut parts = header.splitn(2, ' ');

        let scheme = parts
            .next()
            .unwrap_or("");
        let rest = match parts.next() {
            Some(r) => r,
            None => return Ok(JellyfinAuthHeader::default()),
        };

        if !scheme.eq_ignore_ascii_case("MediaBrowser")
            && !scheme.eq_ignore_ascii_case("Emby")
        {
            return Ok(JellyfinAuthHeader::default());
        }

        for item in rest.split(',') {
            let item = item.trim();
            let mut kv = item.splitn(2, '=');
            if let (Some(key), Some(val)) = (kv.next(), kv.next()) {
                let unquoted = val
                    .trim()
                    .trim_matches('"')
                    .to_string();
                map.insert(key.to_string(), unquoted);
            }
        }

        Ok(Self {
            client: map
                .get("Client")
                .map(|v| Self::decode_header_text(v)),
            device: map
                .get("Device")
                .map(|v| Self::decode_header_text(v)),
            device_id: map
                .get("DeviceId")
                .map(|v| Self::decode_header_text(v)),
            version: map
                .get("Version")
                .map(|v| Self::decode_header_text(v)),
            token: map
                .get("Token")
                .cloned(),
            ..Default::default()
        })
    }
}

/// Lossily decode a header value's raw bytes as UTF-8. `HeaderValue::to_str()`
/// rejects any byte >= 0x80, which is enough to lose the whole Authorization
/// header — macOS gives new Macs a smart/curly apostrophe (U+2019) in the
/// default computer name (e.g. "Jonas's MacBook Pro"), and Jellyfin Media
/// Player sends that raw UTF-8 in the header's `Device=` field. `to_str()`
/// failing there silently drops the Token too, since the whole header is
/// parsed as one unit — turning every authenticated request into a 401 for
/// any device name (or other field) containing a non-ASCII character.
fn header_text_lossy(v: &http::HeaderValue) -> String {
    String::from_utf8_lossy(v.as_bytes()).into_owned()
}

impl FromRequestParts<AppState> for JellyfinAuthHeader {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if let Some(auth) = parts
            .headers
            .get(http::header::AUTHORIZATION)
            .or_else(|| {
                parts
                    .headers
                    .get("X-Emby-Authorization")
            })
            .map(header_text_lossy)
            .and_then(|raw| JellyfinAuthHeader::from_str(&raw).ok())
        {
            return Ok(auth);
        }

        // Try X-Emby / MediaBrowser token headers
        let token = parts
            .headers
            .get("X-Emby-Token")
            .or_else(|| {
                parts
                    .headers
                    .get("X-MediaBrowser-Token")
            })
            .map(header_text_lossy);

        if let Some(token) = token {
            return Ok(JellyfinAuthHeader {
                token: Some(token),
                ..Default::default()
            });
        }

        // Query params fallback
        if let Some(query) = parts
            .uri
            .query()
        {
            for pair in query.split('&') {
                let mut kv = pair.splitn(2, '=');
                if let (Some(key), Some(val)) = (kv.next(), kv.next()) {
                    if key.eq_ignore_ascii_case("api_key")
                        || key.eq_ignore_ascii_case("apikey")
                        || key.eq_ignore_ascii_case("token")
                    {
                        return Ok(JellyfinAuthHeader {
                            token: Some(val.to_string()),
                            ..Default::default()
                        });
                    }
                }
            }
        }

        Ok(JellyfinAuthHeader::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_db() -> SqlitePool {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        db
    }

    async fn insert_device(db: &SqlitePool, user_id: Uuid, token: &str) {
        Device {
            id: Uuid::new_v4().to_string(),
            access_token: token
                .to_string()
                .into(),
            user_id,
            name: "Test Device".to_string(),
            app_name: "Test".to_string(),
            app_version: "1.0".to_string(),
            ..Default::default()
        }
        .save(db)
        .await
        .unwrap();
    }

    async fn token_works(db: &SqlitePool, token: &str) -> bool {
        Device::get_by_access_token(db, token)
            .await
            .unwrap()
            .is_some()
    }

    fn sign_in_device(user_id: Uuid, token: &str) -> Device {
        Device {
            id: "dev".to_string(),
            access_token: token
                .to_string()
                .into(),
            user_id,
            name: "Test Device".to_string(),
            app_name: "Test".to_string(),
            app_version: "1.0".to_string(),
            ..Default::default()
        }
    }

    /// Counts the `devices` rows written by UPDATE.
    async fn count_device_writes(db: &SqlitePool) {
        sqlx::query("CREATE TABLE device_writes (n INTEGER)")
            .execute(db)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER count_device_writes AFTER UPDATE ON devices \
             BEGIN INSERT INTO device_writes VALUES (1); END",
        )
        .execute(db)
        .await
        .unwrap();
    }

    async fn device_writes(db: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM device_writes")
            .fetch_one(db)
            .await
            .unwrap()
    }

    /// One signed-in request: load the device by token and record it.
    async fn request(
        db: &SqlitePool,
        header: &JellyfinAuthHeader,
        ip: Option<&str>,
    ) -> bool {
        Device::get_by_access_token(db, "tok")
            .await
            .unwrap()
            .unwrap()
            .record_activity(db, header, ip)
            .await
            .unwrap()
    }

    fn header(version: &str) -> JellyfinAuthHeader {
        JellyfinAuthHeader {
            client: Some("Test".to_string()),
            device: Some("Test Device".to_string()),
            device_id: Some("dev".to_string()),
            version: Some(version.to_string()),
            token: Some("tok".to_string()),
        }
    }

    #[tokio::test]
    async fn repeated_requests_write_the_device_once() {
        let db = test_db().await;
        sign_in_device(Uuid::new_v4(), "tok")
            .save(&db)
            .await
            .unwrap();
        count_device_writes(&db).await;

        for _ in 0..100 {
            request(&db, &header("1.0"), Some("10.0.0.1")).await;
        }
        assert_eq!(device_writes(&db).await, 1);
        let device = Device::get_by_access_token(&db, "tok")
            .await
            .unwrap()
            .unwrap();
        assert!(
            device
                .last_activity_at
                .is_some()
        );
        assert_eq!(
            device
                .remote_ip
                .as_deref(),
            Some("10.0.0.1")
        );
    }

    #[test]
    fn the_proxys_ip_comes_before_the_connections() {
        let ip = |headers: &[(&'static str, &str)], peer: Option<&str>| {
            let headers = headers
                .iter()
                .map(|(name, value)| {
                    (
                        http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                        value
                            .parse()
                            .unwrap(),
                    )
                })
                .collect();
            let mut extensions = http::Extensions::new();
            if let Some(peer) = peer {
                extensions.insert(axum::extract::ConnectInfo(
                    peer.parse::<std::net::SocketAddr>()
                        .unwrap(),
                ));
            }
            client_ip(&headers, &extensions)
        };
        let lan = Some("192.168.1.20:51000");
        assert_eq!(ip(&[], lan).as_deref(), Some("192.168.1.20"));
        // An IPv4 client of a server that listens on IPv6.
        assert_eq!(
            ip(&[], Some("[::ffff:192.168.1.20]:51000")).as_deref(),
            Some("192.168.1.20")
        );
        assert_eq!(
            ip(&[("x-forwarded-for", "203.0.113.4, 10.0.0.1")], lan).as_deref(),
            Some("203.0.113.4")
        );
        assert_eq!(
            ip(&[("x-real-ip", "203.0.113.5")], lan).as_deref(),
            Some("203.0.113.5")
        );
        assert_eq!(
            ip(&[("x-forwarded-for", "")], lan).as_deref(),
            Some("192.168.1.20")
        );
        assert_eq!(ip(&[], None), None);
    }

    #[tokio::test]
    async fn changed_ip_or_version_writes_at_once() {
        let db = test_db().await;
        sign_in_device(Uuid::new_v4(), "tok")
            .save(&db)
            .await
            .unwrap();
        count_device_writes(&db).await;

        assert!(request(&db, &header("1.0"), Some("10.0.0.1")).await);
        assert!(!request(&db, &header("1.0"), Some("10.0.0.1")).await);
        // No IP keeps the stored one, so nothing to write.
        assert!(!request(&db, &header("1.0"), None).await);
        assert!(request(&db, &header("1.0"), Some("10.0.0.2")).await);
        assert!(request(&db, &header("1.1"), Some("10.0.0.2")).await);
        assert_eq!(device_writes(&db).await, 3);
        let device = Device::get_by_access_token(&db, "tok")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            device
                .remote_ip
                .as_deref(),
            Some("10.0.0.2")
        );
        assert_eq!(device.app_version, "1.1");
    }

    #[tokio::test]
    async fn stale_activity_is_written_again() {
        let db = test_db().await;
        sign_in_device(Uuid::new_v4(), "tok")
            .save(&db)
            .await
            .unwrap();
        // A sign-in has just set the activity time.
        assert!(!request(&db, &header("1.0"), None).await);
        sqlx::query(
            "UPDATE devices SET last_activity_at = \
             strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-61 seconds')",
        )
        .execute(&db)
        .await
        .unwrap();
        assert!(request(&db, &header("1.0"), None).await);
        assert!(!request(&db, &header("1.0"), None).await);
    }

    /// As in Jellyfin, a sign-in deletes the device's rows that existed when
    /// it started, not those of sign-ins that overlap it.
    #[tokio::test]
    async fn overlapping_sign_ins_keep_each_others_rows() {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        sign_in_device(user_id, "old")
            .save(&db)
            .await
            .unwrap();
        // A and B start together, so both see only "old".
        let earlier = vec!["old".to_string()];
        sign_in_device(user_id, "a")
            .save_sign_in(&db, &earlier)
            .await
            .unwrap();
        sign_in_device(user_id, "b")
            .save_sign_in(&db, &earlier)
            .await
            .unwrap();
        assert!(!token_works(&db, "old").await);
        assert!(token_works(&db, "a").await);
        assert!(token_works(&db, "b").await);
        assert_eq!(
            Device::get_by_user_id(&db, &user_id)
                .await
                .unwrap()
                .len(),
            1
        );

        // C starts after both and ends them.
        sign_in_device(user_id, "c")
            .save(&db)
            .await
            .unwrap();
        assert!(!token_works(&db, "a").await);
        assert!(!token_works(&db, "b").await);
        assert!(token_works(&db, "c").await);
    }

    /// Per-device state is kept across sign-ins and set on all of the
    /// device's rows.
    #[tokio::test]
    async fn per_device_state_survives_a_new_sign_in() {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        sign_in_device(user_id, "a")
            .save(&db)
            .await
            .unwrap();
        Device::set_4k_support(
            &db,
            user_id,
            "dev",
            crate::api::FourKSupport::Unsupported,
        )
        .await
        .unwrap();
        sign_in_device(user_id, "b")
            .save_sign_in(&db, &[])
            .await
            .unwrap();
        let b = Device::get_by_access_token(&db, "b")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(b.is_4k_capable, Some(false));

        Device::set_4k_support(
            &db,
            user_id,
            "dev",
            crate::api::FourKSupport::Supported,
        )
        .await
        .unwrap();
        for token in ["a", "b"] {
            let device = Device::get_by_access_token(&db, token)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(device.is_4k_capable, Some(true));
        }
    }

    /// An API key authenticates without a row in `devices`, so its session gets
    /// a device built here, with an id derived from the token. The id has to
    /// carry the real token: two keys that derive the same id share one playback
    /// session, and each overwrites the other's progress.
    #[tokio::test]
    async fn each_api_key_gets_its_own_synthetic_device_id() {
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use http::header::{AUTHORIZATION, HeaderValue};

        let (server, guard, admin_token) = authenticated_server().await;
        let admin_auth = auth_header_with_token(&admin_token);

        let mut keys = Vec::new();
        for app in ["first", "second"] {
            let resp = server
                .post(&format!("/auth/keys?app={app}"))
                .add_header(AUTHORIZATION, HeaderValue::from_str(&admin_auth).unwrap())
                .await;
            resp.assert_status_ok();
            let info: crate::api::AuthenticationInfo = resp.json();
            keys.push(
                info.access_token
                    .expect("a new key returns its token"),
            );
        }

        for (i, key) in keys
            .iter()
            .enumerate()
        {
            server
                .post("/sessions/playing")
                .add_header("X-Emby-Token", HeaderValue::from_str(key).unwrap())
                .json(&serde_json::json!({
                    "ItemId": Uuid::new_v4().simple().to_string(),
                    "PlaySessionId": format!("api-key-session-{i}"),
                }))
                .await
                .assert_status(http::StatusCode::NO_CONTENT);
        }

        let device_ids: std::collections::HashSet<String> = guard
            .0
            .sessions
            .get_all()
            .into_iter()
            .map(|s| s.device_id)
            .collect();
        for key in &keys {
            assert!(
                device_ids.contains(&format!("apikey-{key}")),
                "each key should own a session under its own device id: {device_ids:?}"
            );
        }
    }

    #[tokio::test]
    async fn delete_all_removes_every_device_for_user() {
        let db = test_db().await;
        let uid = Uuid::new_v4();

        insert_device(&db, uid, "token-a").await;
        insert_device(&db, uid, "token-b").await;

        let deleted = Device::delete_all_for_user(&db, &uid, None)
            .await
            .unwrap();
        assert_eq!(deleted, 2);

        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM devices WHERE user_id = ?")
                .bind(uid)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn delete_all_except_current_token() {
        let db = test_db().await;
        let uid = Uuid::new_v4();

        insert_device(&db, uid, "token-keep").await;
        insert_device(&db, uid, "token-del-1").await;
        insert_device(&db, uid, "token-del-2").await;

        let deleted = Device::delete_all_for_user(&db, &uid, Some("token-keep"))
            .await
            .unwrap();
        assert_eq!(deleted, 2);

        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM devices WHERE user_id = ?")
                .bind(uid)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn delete_all_does_not_touch_other_users() {
        let db = test_db().await;
        let uid_a = Uuid::new_v4();
        let uid_b = Uuid::new_v4();

        insert_device(&db, uid_a, "token-a").await;
        insert_device(&db, uid_b, "token-b").await;

        Device::delete_all_for_user(&db, &uid_a, None)
            .await
            .unwrap();

        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM devices WHERE user_id = ?")
                .bind(uid_b)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(count, 1);
    }

    async fn device_with_token(db: &SqlitePool, token: &str) -> Device {
        Device::get_by_access_token(db, token)
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn learning_4k_fills_in_an_unknown_value() {
        let db = test_db().await;
        let uid = Uuid::new_v4();
        insert_device(&db, uid, "token-a").await;
        let device = device_with_token(&db, "token-a").await;
        assert_eq!(device.is_4k_capable, None);
        assert_eq!(device.four_k_support(), crate::api::FourKSupport::Auto);

        Device::mark_4k_capable(&db, uid, &device.id)
            .await
            .unwrap();
        let device = device_with_token(&db, "token-a").await;
        assert_eq!(device.is_4k_capable, Some(true));
        assert_eq!(device.four_k_support(), crate::api::FourKSupport::Supported);
    }

    #[tokio::test]
    async fn learning_4k_never_overwrites_an_admins_choice() {
        use crate::api::FourKSupport;

        let db = test_db().await;
        let uid = Uuid::new_v4();
        insert_device(&db, uid, "token-a").await;
        let id = device_with_token(&db, "token-a")
            .await
            .id;

        for (choice, stored) in [
            (FourKSupport::Unsupported, Some(false)),
            (FourKSupport::Supported, Some(true)),
        ] {
            assert!(
                Device::set_4k_support(&db, uid, &id, choice)
                    .await
                    .unwrap()
            );
            Device::mark_4k_capable(&db, uid, &id)
                .await
                .unwrap();
            let device = device_with_token(&db, "token-a").await;
            assert_eq!(device.is_4k_capable, stored);
            assert_eq!(device.four_k_support(), choice);
        }
    }

    #[tokio::test]
    async fn auto_lets_learning_fill_it_in_again() {
        use crate::api::FourKSupport;

        let db = test_db().await;
        let uid = Uuid::new_v4();
        insert_device(&db, uid, "token-a").await;
        let id = device_with_token(&db, "token-a")
            .await
            .id;

        for choice in [FourKSupport::Unsupported, FourKSupport::Supported] {
            Device::set_4k_support(&db, uid, &id, choice)
                .await
                .unwrap();
            Device::set_4k_support(&db, uid, &id, FourKSupport::Auto)
                .await
                .unwrap();
            assert_eq!(
                device_with_token(&db, "token-a")
                    .await
                    .is_4k_capable,
                None
            );
            Device::mark_4k_capable(&db, uid, &id)
                .await
                .unwrap();
            assert_eq!(
                device_with_token(&db, "token-a")
                    .await
                    .is_4k_capable,
                Some(true)
            );
        }
    }

    #[tokio::test]
    async fn setting_4k_support_needs_the_owners_id() {
        let db = test_db().await;
        let uid = Uuid::new_v4();
        insert_device(&db, uid, "token-a").await;
        let id = device_with_token(&db, "token-a")
            .await
            .id;

        assert!(
            !Device::set_4k_support(
                &db,
                Uuid::new_v4(),
                &id,
                crate::api::FourKSupport::Supported
            )
            .await
            .unwrap()
        );
        assert_eq!(
            device_with_token(&db, "token-a")
                .await
                .is_4k_capable,
            None
        );
    }

    #[tokio::test]
    async fn admin_session_returns_403_for_non_admin_and_401_for_unauthenticated() {
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use http::{
            StatusCode,
            header::{AUTHORIZATION, HeaderValue},
        };
        use serde_json::json;

        let (server, _guard, admin_token) = authenticated_server().await;
        let admin_header = auth_header_with_token(&admin_token);

        // Unauthenticated request to an AdminSession-guarded route must stay 401.
        server
            .get("/remux/logs")
            .expect_failure()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);

        // Create a non-admin viewer and authenticate as them.
        server
            .post("/users/new")
            .add_header(AUTHORIZATION, HeaderValue::from_str(&admin_header).unwrap())
            .json(&json!({"Name": "viewer-403", "Password": "pw"}))
            .await
            .assert_status_ok();

        let auth_resp = server
            .post("/users/authenticatebyname")
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static(
                    r#"MediaBrowser Client="Test", Device="Test", DeviceId="viewer-403-dev", Version="1.0""#,
                ),
            )
            .json(&json!({"Username": "viewer-403", "Pw": "pw"}))
            .await;
        auth_resp.assert_status_ok();
        let viewer: remux_sdks::remux::AuthenticationInfo = auth_resp.json();
        let viewer_header = auth_header_with_token(
            viewer
                .access_token
                .as_deref()
                .unwrap(),
        );

        // Authenticated non-admin must receive 403 Forbidden, not 401 Unauthorized.
        server
            .get("/remux/logs")
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_str(&viewer_header).unwrap(),
            )
            .expect_failure()
            .await
            .assert_status(StatusCode::FORBIDDEN);
    }
}
