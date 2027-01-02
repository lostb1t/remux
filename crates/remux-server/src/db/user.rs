use super::{FilterResult, QueryBuilderExt, Settings};
use crate::{
    IntoApiError, OptionExt,
    api::{ScrollDirection, SortOrder, UpdateUserItemDataDto},
    common::get_uuid,
};
use anyhow::{Result, anyhow};
use argon2::{
    Argon2,
    password_hash::{
        PasswordHash, PasswordHasher, PasswordVerifier, SaltString, rand_core::OsRng,
    },
};
use axum::{extract::FromRequestParts, http::request::Parts};
use axum_anyhow::ApiError;
use chrono::prelude::*;
use default2;
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};
use std::{self, collections::HashMap};
use tracing::{self, debug, warn};
use uuid::Uuid;

#[derive(Debug, Clone, Default, Serialize, Deserialize, sqlx::FromRow)]
pub struct User {
    pub id: Uuid,
    pub username: String,
    #[serde(skip_serializing)]
    pub password_hash: remux_utils::Secret<String>,
    #[serde(skip_serializing)]
    pub aio_url: Option<remux_utils::Secret<String>>,
    pub configuration: Option<sqlx::types::Json<crate::api::UserConfiguration>>,
    pub is_admin: bool,
    pub policy: Option<sqlx::types::Json<crate::api::UserPolicy>>,
}

#[derive(Debug, Clone, default2::Default, Serialize, Deserialize, sqlx::FromRow)]
pub struct UserFilter {
    pub id: Option<Vec<Uuid>>,
    pub username: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub total_count: bool,
}

impl User {
    /// This user's metadata language when it differs from the server
    /// default.
    pub async fn metadata_language(
        &self,
        db: &SqlitePool,
    ) -> Option<remux_sdks::remux::MetadataLanguage> {
        let config = &self
            .configuration
            .as_ref()?
            .0;
        config
            .remux
            .as_ref()?
            .metadata_language
            .as_ref()?;
        let server = crate::db::Settings::get_config_or_default(db).await;
        config.metadata_language_override(
            server
                .preferred_metadata_language
                .as_deref(),
        )
    }

    /// Titles and overviews of `media` in this user's metadata language.
    pub async fn translations<'a>(
        &self,
        db: &SqlitePool,
        media: impl IntoIterator<Item = &'a crate::db::Media>,
    ) -> crate::db::Translations {
        crate::db::Translations::load(
            db,
            self.metadata_language(db)
                .await
                .as_ref(),
            media,
        )
        .await
    }

    /// The admin turned this account off (`Policy.IsDisabled`): it can't sign
    /// in, and the tokens it already has stop working.
    pub fn is_disabled(&self) -> bool {
        self.policy
            .as_ref()
            .is_some_and(|p| p.is_disabled)
    }

    /// Whether this user may download media
    /// (`Policy.EnableContentDownloading`). Like Jellyfin, admins get no
    /// exception.
    pub fn can_download(&self) -> bool {
        self.policy
            .as_ref()
            .is_none_or(|p| p.enable_content_downloading)
    }

    /// Whether this user may delete media (`Policy.EnableContentDeletion`).
    /// Like Jellyfin, admins get no exception. Collections and playlists are
    /// not media: those take an admin. The first admin has no stored policy and
    /// may, as Jellyfin's may.
    pub fn can_delete_content(&self) -> bool {
        self.policy
            .as_ref()
            .map_or(self.is_admin, |p| p.enable_content_deletion)
    }

    /// Whether this user may schedule, cancel and delete recordings
    /// (`Policy.EnableLiveTvManagement`). Admins always may.
    pub fn can_manage_live_tv(&self) -> bool {
        self.is_admin
            || self
                .policy
                .as_ref()
                .is_some_and(|p| p.enable_live_tv_management)
    }

    /// Whether this user may search for subtitles and save one for everyone
    /// (`Policy.EnableSubtitleManagement`). Admins always may.
    pub fn can_manage_subtitles(&self) -> bool {
        self.is_admin
            || self
                .policy
                .as_ref()
                .is_some_and(|p| p.enable_subtitle_management)
    }

    pub async fn save(&mut self, db: &SqlitePool) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO users (id, username, password_hash, aio_url, configuration, is_admin, policy)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(id) DO UPDATE SET
                username      = excluded.username,
                password_hash = excluded.password_hash,
                aio_url       = excluded.aio_url,
                configuration = excluded.configuration,
                is_admin      = excluded.is_admin,
                policy        = excluded.policy
            "#,
        )
        .bind(self.id)
        .bind(&self.username)
        .bind(&self.password_hash)
        .bind(&self.aio_url)
        .bind(&self.configuration)
        .bind(self.is_admin)
        .bind(&self.policy)
        .execute(db)
        .await?;

        Ok(())
    }

    pub async fn save_by_username(&mut self, db: &SqlitePool) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO users (id, username, password_hash, aio_url, configuration, is_admin, policy)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(username) DO UPDATE SET
                password_hash = excluded.password_hash,
                aio_url       = excluded.aio_url,
                is_admin      = excluded.is_admin
            "#,
        )
        .bind(self.id)
        .bind(&self.username)
        .bind(&self.password_hash)
        .bind(&self.aio_url)
        .bind(&self.configuration)
        .bind(self.is_admin)
        .bind(&self.policy)
        .execute(db)
        .await?;

        Ok(())
    }

    pub async fn save_configuration(
        db: &SqlitePool,
        id: &Uuid,
        config: &crate::api::UserConfiguration,
    ) -> Result<()> {
        let mut config = config.clone();
        if config
            .remux
            .is_none()
        {
            let stored = Self::get_by_id(db, id)
                .await?
                .and_then(|u| u.configuration)
                .map(|c| c.0);
            config.keep_remux_extension_from(stored.as_ref());
        }
        let json = sqlx::types::Json(config);
        sqlx::query(r#"UPDATE users SET configuration = ?1 WHERE id = ?2"#)
            .bind(&json)
            .bind(id)
            .execute(db)
            .await?;
        Ok(())
    }

    pub async fn get_by_id(db: &SqlitePool, id: &Uuid) -> Result<Option<Self>> {
        let row = sqlx::query_as::<_, Self>(
            r#"
        SELECT *
        FROM users
        WHERE id = ?1
        "#,
        )
        .bind(id)
        .fetch_optional(db)
        .await?;

        Ok(row)
    }

    pub async fn get_by_ids(db: &SqlitePool, ids: &[Uuid]) -> Result<Vec<Self>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let mut results = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(500) {
            let placeholders = chunk
                .iter()
                .map(|_| "?")
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!("SELECT * FROM users WHERE id IN ({placeholders})");
            let mut q = sqlx::query_as::<_, Self>(&sql);
            for id in chunk {
                q = q.bind(id);
            }
            results.extend(
                q.fetch_all(db)
                    .await?,
            );
        }
        Ok(results)
    }

    /// The user with this name, ignoring case as Jellyfin does
    /// (`UserManager.GetUserByName`). If users whose names differ only in case
    /// already exist, the exact match wins. SQLite's `NOCASE` folds ASCII
    /// letters only.
    pub async fn get_by_username(
        db: &SqlitePool,
        username: &str,
    ) -> Result<Option<Self>> {
        let row = sqlx::query_as::<_, Self>(
            r#"
        SELECT *
        FROM users
        WHERE username = ?1 COLLATE NOCASE
        ORDER BY username = ?1 DESC
        LIMIT 1
        "#,
        )
        .bind(username)
        .fetch_optional(db)
        .await?;

        Ok(row)
    }

    pub fn new_with_password(
        _key: String,
        username: String,
        password: &str,
        aio_url: Option<String>,
    ) -> Result<Self> {
        let password_hash = Self::hash_password(password)?;
        Ok(Self {
            id: get_uuid(),
            username,
            password_hash: password_hash.into(),
            aio_url: aio_url.map(Into::into),
            ..Default::default()
        })
    }

    pub async fn get_by_filter(
        db: &sqlx::SqlitePool,
        filter: &UserFilter,
    ) -> Result<FilterResult<User>> {
        let mut count_qb =
            sqlx::QueryBuilder::new("SELECT COUNT(*) as count FROM users WHERE 1=1");
        let mut records_qb = sqlx::QueryBuilder::new("SELECT * FROM users WHERE 1=1");

        for qb in [&mut count_qb, &mut records_qb] {
            if let Some(id) = &filter.id {
                qb.push_in("id", &id);
            }
            if let Some(username) = &filter.username {
                qb.push(" AND username = ")
                    .push_bind(username);
            }
        }

        if let Some(limit) = &filter.limit {
            records_qb
                .push(" LIMIT ")
                .push_bind(limit);
        }

        if let Some(offset) = &filter.offset {
            records_qb
                .push(" OFFSET ")
                .push_bind(offset);
        }

        let (count, records) = tokio::join!(
            async {
                let query = count_qb.build();
                let row = query
                    .fetch_one(db)
                    .await;
                row.map(|r| r.get::<i64, _>(0) as usize)
            },
            async {
                let query = records_qb.build_query_as::<User>();
                query
                    .fetch_all(db)
                    .await
            }
        );

        Ok(FilterResult {
            records: records?,
            total_count: if filter.total_count { count? } else { 0 },
        })
    }

    pub fn set_password(&mut self, password: &str) -> Result<()> {
        self.password_hash = Self::hash_password(password)?.into();
        Ok(())
    }

    pub fn verify_password(&self, password: &str) -> Result<bool> {
        let parsed = PasswordHash::new(
            self.password_hash
                .expose(),
        )
        .map_err(|e| anyhow!("invalid stored password hash: {e}"))?;

        Ok(Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok())
    }

    pub fn hash_password(password: &str) -> Result<String> {
        let salt = SaltString::generate(&mut OsRng);
        let hash = Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map_err(|e| anyhow!("password hashing failed: {e}"))?;

        Ok(hash.to_string())
    }

    pub async fn authenticate(
        db: &SqlitePool,
        username: &str,
        password: &str,
    ) -> Result<Option<Self>> {
        let Some(user) = Self::get_by_username(db, username).await? else {
            return Ok(None);
        };

        if user.verify_password(password)? {
            Ok(Some(user))
        } else {
            Ok(None)
        }
    }

    pub async fn delete(db: &SqlitePool, id: &Uuid) -> Result<bool> {
        sqlx::query("DELETE FROM devices WHERE user_id = ?1")
            .bind(id)
            .execute(db)
            .await?;
        // user_media_state is intentionally not cleaned up — see schema comment
        let result = sqlx::query("DELETE FROM users WHERE id = ?1")
            .bind(id)
            .execute(db)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// The most a source picked for this user should need, from the policy's
    /// `RemoteClientBitrateLimit`; `None` when it is 0 (no limit). Remux has
    /// no local network to exempt, so it holds for all of the user's clients.
    pub fn bitrate_limit(&self) -> Option<i64> {
        self.policy
            .as_deref()
            .map(|p| p.remote_client_bitrate_limit)
            .filter(|b| *b > 0)
    }

    pub fn can_remote_control_others(&self) -> bool {
        self.is_admin
            || self
                .policy
                .as_deref()
                .map_or(false, |p| p.enable_remote_control_of_other_users)
    }

    pub async fn get_media_state(
        &self,
        db: &SqlitePool,
        media: &super::Media,
    ) -> Result<Option<UserMediaState>> {
        Ok(UserMediaState::get_by_user_and_media(db, self, media).await?)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct CustomData {
    pub id: String,
    // #[serde(with = "serde_json")]
    // pub data: Json
    //pub data: Option<HashMap<String, Option<String>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaIdRaw {
    pub kind: super::MediaKind,
    pub external_ids: super::ExternalIds,
    pub season: Option<i64>,
    pub episode: Option<i64>,
}

impl MediaIdRaw {
    pub fn canonical(&self) -> Option<String> {
        use super::MediaKind;
        match self.kind {
            MediaKind::Movie | MediaKind::Series | MediaKind::TvProgram => self
                .external_ids
                .candidate_ids(&self.kind, None, None, None)
                .into_iter()
                .next(),
            // Season/Episode carry no meaningful external id of their own;
            // `Media::identity_raw` substitutes the grandparent series'
            // `external_ids` here before calling `canonical()`, so this
            // checks the *series'* identity using the same priority fields —
            // `season`/`episode` (not consulted here) disambiguate via
            // `identity_key()`, not this string. A row that still carries
            // its own (near-always id-less) `external_ids` correctly falls
            // through to `None`.
            MediaKind::Season | MediaKind::Episode => self
                .external_ids
                .candidate_ids(&MediaKind::Series, None, None, None)
                .into_iter()
                .next(),
            MediaKind::Artist => self
                .external_ids
                .deezer_artist
                .map(|id| id.to_string()),
            MediaKind::Album => self
                .external_ids
                .deezer_album
                .map(|id| id.to_string())
                .or_else(|| {
                    self.external_ids
                        .youtube_id
                        .clone()
                }),
            MediaKind::Track => self
                .external_ids
                .deezer_track
                .map(|id| id.to_string())
                .or_else(|| {
                    self.external_ids
                        .youtube_id
                        .clone()
                }),
            MediaKind::Person => self
                .external_ids
                .tmdb
                .map(|id| id.to_string()),
            _ => None,
        }
    }

    /// A compact `"{kind}:{canonical}[:{season}[:{episode}]]"` identity
    /// string — what `user_media_state.media_raw` actually stores and is
    /// matched on.
    ///
    /// Deliberately not the full JSON of `self`: two writers that each know
    /// only a *subset* of an item's external ids (e.g. Jellyfin import,
    /// which only ever sees Imdb/Tmdb/Tvdb, never a Stremio-sourced item's
    /// `custom_stremio_id`) would serialize to different JSON even when
    /// they agree on the canonical id — silently failing to match on exact
    /// string equality. This string only encodes what `canonical()` already
    /// reduced everything to, so any two callers that agree on the winning
    /// id (and, for Season/Episode, the position) always match.
    pub fn identity_key(&self) -> Option<String> {
        let canonical = self.canonical()?;
        Some(match (self.season, self.episode) {
            (Some(s), Some(e)) => format!("{}:{canonical}:{s}:{e}", self.kind),
            (Some(s), None) => format!("{}:{canonical}:{s}", self.kind),
            _ => format!("{}:{canonical}", self.kind),
        })
    }
}

impl From<&MediaIdRaw> for Uuid {
    fn from(raw: &MediaIdRaw) -> Uuid {
        crate::common::stable_media_uuid(
            &raw.kind,
            &raw.canonical()
                .unwrap_or_default(),
        )
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct UserMediaState {
    pub user_id: Uuid,
    pub media_id: Uuid,
    pub media_raw: Option<String>,
    pub stream_id: Option<Uuid>,
    pub favorite: bool,
    pub play_count: i64,
    pub played_at: Option<NaiveDateTime>,
    pub playback_position: i64,
    pub last_played_at: Option<NaiveDateTime>,
    pub subtitle_idx: Option<i64>,
    pub audio_idx: Option<i64>,
    /// Two-letter code of the audio language the user last chose here.
    pub audio_lang: Option<String>,
    /// `off` or a two-letter code, as [`remux_sdks::remux::RememberedSubtitle`] stores it.
    pub audio_lang_at: Option<NaiveDateTime>,
    pub subtitle_lang: Option<String>,
    pub subtitle_lang_at: Option<NaiveDateTime>,
    /// Set via [`UserMediaState::set_rating`] so it only holds parsed [`UserRating`]s.
    pub rating: Option<f64>,
    /// Set via [`UserMediaState::set_flag`] so `watchlisted_at` stays in step.
    pub watchlist: bool,
    pub ignored: bool,
    pub watchlisted_at: Option<NaiveDateTime>,
}

/// Per-user marks on an item that Jellyfin has no concept of, kept next to
/// `favorite`. Exposed to clients under the `remux` namespace.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    strum::Display,
    strum::EnumString,
    Serialize,
    Deserialize,
)]
#[strum(serialize_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum UserFlag {
    Watchlist,
    Ignored,
}

/// A personal rating on Jellyfin's 0-10 scale. Jellyfin stores no `Likes`
/// field, deriving it from this at [`UserRating::LIKE_THRESHOLD`].
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct UserRating(f64);

#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
pub enum UserRatingError {
    #[error("rating must be a finite number")]
    NotFinite,
    #[error("rating must be between 0 and 10")]
    OutOfRange(f64),
}

impl UserRating {
    /// Jellyfin's `UserItemData.MinLikeValue`.
    pub const LIKE_THRESHOLD: f64 = 6.5;
    pub const MIN: f64 = 0.0;
    pub const MAX: f64 = 10.0;

    /// Jellyfin's `Likes` setter: a like is 10, a dislike is 1.
    pub fn from_likes(likes: bool) -> Self {
        Self(if likes { 10.0 } else { 1.0 })
    }

    pub fn value(self) -> f64 {
        self.0
    }

    pub fn likes(self) -> bool {
        self.0 >= Self::LIKE_THRESHOLD
    }
}

impl TryFrom<f64> for UserRating {
    type Error = UserRatingError;

    fn try_from(value: f64) -> std::result::Result<Self, Self::Error> {
        // NaN needs its own arm: every comparison against it is false, so a
        // bare range check would pass it through to the database.
        if !value.is_finite() {
            return Err(UserRatingError::NotFinite);
        }
        if !(Self::MIN..=Self::MAX).contains(&value) {
            return Err(UserRatingError::OutOfRange(value));
        }
        Ok(Self(value))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UserMediaStateFilter {
    pub user_id: Option<Uuid>,
    pub media_id: Option<Vec<Uuid>>,
    pub played: Option<bool>,
    pub favorite: Option<bool>,
    pub watchlist: Option<bool>,
    pub ignored: Option<bool>,
    pub resumable: Option<bool>,
    /// Jellyfin's `IsLiked`: `true` keeps items rated at or above
    /// [`UserRating::LIKE_THRESHOLD`], `false` keeps every other item.
    pub liked: Option<bool>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

/// The grandparent series' `ExternalIds` for a Season/Episode row, used to
/// build an identity that won't collide across shows (see `Media::identity_raw`).
/// Prefers an already-preloaded `media.grandparent`; otherwise loads it via
/// `grandparent_id`/`parent_id`. Returns `None` for non-Season/Episode kinds,
/// or when no ancestor can be resolved.
pub(super) async fn load_ancestor_ext(
    db: &SqlitePool,
    media: &super::Media,
) -> Option<super::ExternalIds> {
    if !matches!(
        media.kind,
        super::MediaKind::Season | super::MediaKind::Episode
    ) {
        return None;
    }
    if let Some(gp) = &media.grandparent {
        return Some(
            gp.external_ids
                .clone(),
        );
    }
    let gp_id = media
        .grandparent_id
        .or(media.parent_id)?;
    super::Media::get_by_id(db, &gp_id)
        .await
        .ok()
        .flatten()
        .map(|gp| gp.external_ids)
}

impl UserMediaState {
    /// The rows `user_id` already has for `media_ids`, keyed by media id. A
    /// cheap first look for bulk writers: it skips the identity match
    /// [`Self::get_or_new`] does, so a missing entry is not proof of no state.
    pub async fn get_many_by_media_ids(
        db: &SqlitePool,
        user_id: Uuid,
        media_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Self>> {
        let mut out = HashMap::with_capacity(media_ids.len());
        for chunk in media_ids.chunks(super::media::SQLITE_VAR_LIMIT - 1) {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT * FROM user_media_state WHERE user_id = ",
            );
            qb.push_bind(user_id);
            qb.push(" AND media_id IN (");
            let mut list = qb.separated(", ");
            for id in chunk {
                list.push_bind(*id);
            }
            qb.push(")");
            let rows: Vec<Self> = qb
                .build_query_as()
                .fetch_all(db)
                .await?;
            out.extend(
                rows.into_iter()
                    .map(|row| (row.media_id, row)),
            );
        }
        Ok(out)
    }

    pub async fn get_by_user_and_media(
        db: &SqlitePool,
        user: &User,
        media: &super::Media,
    ) -> Result<Option<Self>> {
        let row = sqlx::query_as::<_, Self>(
            "SELECT * FROM user_media_state WHERE user_id = ?1 AND media_id = ?2",
        )
        .bind(user.id)
        .bind(media.id)
        .fetch_optional(db)
        .await?;

        Ok(row)
    }

    /// Moves every user's state of each old id to the episode it was
    /// renumbered to, under that episode's identity: keeping the old one would
    /// let `remap_orphaned_for` hand it to whatever episode takes the old
    /// number. All state is taken out before any is put back, since an episode
    /// can move to a row whose own episode moves on.
    pub async fn move_rows(
        conn: &mut sqlx::SqliteConnection,
        moves: &[(Uuid, &super::Media)],
        series_ext: &super::ExternalIds,
    ) -> Result<()> {
        let mut moved: Vec<Self> = Vec::new();
        for &(old_id, new) in moves {
            let media_raw = new
                .identity_raw(Some(series_ext))
                .identity_key();
            let rows: Vec<Self> = sqlx::query_as(
                "DELETE FROM user_media_state WHERE media_id = ? RETURNING *",
            )
            .bind(old_id)
            .fetch_all(&mut *conn)
            .await?;
            moved.extend(
                rows.into_iter()
                    .map(|row| Self {
                        media_id: new.id,
                        media_raw: media_raw.clone(),
                        ..row
                    }),
            );
        }
        for row in moved {
            let (user_id, new_id) = (row.user_id, row.media_id);
            Self::merge_rows_in(conn, user_id, row, new_id).await?;
        }
        Ok(())
    }

    /// Moves every user's state of `old_id` to `new_id`, another row of the
    /// same title, combined with the state a user already has there.
    pub async fn move_to_duplicate(
        conn: &mut sqlx::SqliteConnection,
        old_id: Uuid,
        new_id: Uuid,
    ) -> Result<()> {
        let rows: Vec<Self> =
            sqlx::query_as("SELECT * FROM user_media_state WHERE media_id = ?")
                .bind(old_id)
                .fetch_all(&mut *conn)
                .await?;
        for row in rows {
            Self::merge_rows_in(conn, row.user_id, row, new_id).await?;
        }
        Ok(())
    }

    /// Moves `old_row` (currently sitting under some other `media_id`) onto
    /// `new_media_id` for `user_id`. A row can already exist there too — the
    /// user interacted with the reimported item before this row got
    /// remapped — in which case blindly overwriting either side with the
    /// other loses data (and a plain UPDATE would violate the
    /// `(user_id, media_id)` primary key). Instead: favourites/play counts
    /// are monotonic (OR / MAX — they should never regress), everything
    /// else defers to whichever side has the more recent `last_played_at`.
    /// Runs in a transaction so the delete+upsert can't interleave with a
    /// concurrent write to either row.
    async fn merge_rows(
        db: &SqlitePool,
        user_id: Uuid,
        old_row: Self,
        new_media_id: Uuid,
    ) -> Result<Self> {
        let mut tx = db
            .begin()
            .await?;
        let merged =
            Self::merge_rows_in(&mut tx, user_id, old_row, new_media_id).await?;
        tx.commit()
            .await?;
        Ok(merged)
    }

    /// [`Self::merge_rows`] inside the caller's transaction.
    async fn merge_rows_in(
        conn: &mut sqlx::SqliteConnection,
        user_id: Uuid,
        old_row: Self,
        new_media_id: Uuid,
    ) -> Result<Self> {
        let existing: Option<Self> = sqlx::query_as(
            "SELECT * FROM user_media_state WHERE user_id = ? AND media_id = ?",
        )
        .bind(user_id)
        .bind(new_media_id)
        .fetch_optional(&mut *conn)
        .await?;

        let merged = match existing {
            None => Self {
                media_id: new_media_id,
                ..old_row.clone()
            },
            Some(existing) => {
                let (primary, other) =
                    if existing.last_played_at >= old_row.last_played_at {
                        (&existing, &old_row)
                    } else {
                        (&old_row, &existing)
                    };
                Self {
                    user_id,
                    media_id: new_media_id,
                    media_raw: primary
                        .media_raw
                        .clone()
                        .or_else(|| {
                            other
                                .media_raw
                                .clone()
                        }),
                    stream_id: primary
                        .stream_id
                        .or(other.stream_id),
                    favorite: existing.favorite || old_row.favorite,
                    watchlist: existing.watchlist || old_row.watchlist,
                    ignored: existing.ignored || old_row.ignored,
                    watchlisted_at: match (
                        existing.watchlisted_at,
                        old_row.watchlisted_at,
                    ) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    },
                    play_count: existing
                        .play_count
                        .max(old_row.play_count),
                    played_at: existing
                        .played_at
                        .max(old_row.played_at),
                    playback_position: primary.playback_position,
                    last_played_at: existing
                        .last_played_at
                        .max(old_row.last_played_at),
                    subtitle_idx: primary.subtitle_idx,
                    audio_idx: primary.audio_idx,
                    audio_lang: primary
                        .audio_lang
                        .clone()
                        .or_else(|| {
                            other
                                .audio_lang
                                .clone()
                        }),
                    audio_lang_at: primary
                        .audio_lang_at
                        .or(other.audio_lang_at),
                    subtitle_lang: primary
                        .subtitle_lang
                        .clone()
                        .or_else(|| {
                            other
                                .subtitle_lang
                                .clone()
                        }),
                    subtitle_lang_at: primary
                        .subtitle_lang_at
                        .or(other.subtitle_lang_at),
                    rating: primary
                        .rating
                        .or(other.rating),
                }
            }
        };

        if old_row.media_id != new_media_id {
            sqlx::query(
                "DELETE FROM user_media_state WHERE user_id = ? AND media_id = ?",
            )
            .bind(user_id)
            .bind(old_row.media_id)
            .execute(&mut *conn)
            .await?;
        }

        sqlx::query(
            r#"
            INSERT INTO user_media_state (
                user_id, media_id, media_raw, stream_id, favorite, play_count,
                played_at, playback_position, last_played_at, subtitle_idx, audio_idx, rating,
                watchlist, ignored, watchlisted_at, audio_lang, audio_lang_at,
                subtitle_lang, subtitle_lang_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
            ON CONFLICT(user_id, media_id) DO UPDATE SET
                media_raw = excluded.media_raw,
                stream_id = excluded.stream_id,
                favorite = excluded.favorite,
                play_count = excluded.play_count,
                played_at = excluded.played_at,
                playback_position = excluded.playback_position,
                last_played_at = excluded.last_played_at,
                subtitle_idx = excluded.subtitle_idx,
                audio_idx = excluded.audio_idx,
                rating = excluded.rating,
                watchlist = excluded.watchlist,
                ignored = excluded.ignored,
                watchlisted_at = excluded.watchlisted_at,
                audio_lang = excluded.audio_lang,
                audio_lang_at = excluded.audio_lang_at,
                subtitle_lang = excluded.subtitle_lang,
                subtitle_lang_at = excluded.subtitle_lang_at
            "#,
        )
        .bind(merged.user_id)
        .bind(merged.media_id)
        .bind(&merged.media_raw)
        .bind(merged.stream_id)
        .bind(merged.favorite)
        .bind(merged.play_count)
        .bind(merged.played_at)
        .bind(merged.playback_position)
        .bind(merged.last_played_at)
        .bind(merged.subtitle_idx)
        .bind(merged.audio_idx)
        .bind(merged.rating)
        .bind(merged.watchlist)
        .bind(merged.ignored)
        .bind(merged.watchlisted_at)
        .bind(&merged.audio_lang)
        .bind(merged.audio_lang_at)
        .bind(&merged.subtitle_lang)
        .bind(merged.subtitle_lang_at)
        .execute(&mut *conn)
        .await?;
        Ok(merged)
    }

    pub async fn get_or_new(
        db: &SqlitePool,
        user: &User,
        media: &super::Media,
    ) -> Result<Self> {
        let ancestor_ext = load_ancestor_ext(db, media).await;
        let raw = media.identity_raw(ancestor_ext.as_ref());
        let media_raw_json = raw.identity_key();

        if let Some(ref raw_json) = media_raw_json {
            if let Some(row) = sqlx::query_as::<_, Self>(
                "SELECT * FROM user_media_state WHERE user_id = ? AND media_raw = ? LIMIT 1",
            )
            .bind(user.id)
            .bind(raw_json)
            .fetch_optional(db)
            .await?
            {
                if row.media_id != media.id {
                    return Self::merge_rows(db, user.id, row, media.id).await;
                }
                return Ok(row);
            }

            // media_raw found nothing, but a row can already exist for this
            // exact (user_id, media_id) with a stale/missing media_raw — e.g.
            // written before this scheme existed, or before backfill ran.
            // Without this, save() would upsert a blank state over it.
            if let Some(mut row) = sqlx::query_as::<_, Self>(
                "SELECT * FROM user_media_state WHERE user_id = ? AND media_id = ?",
            )
            .bind(user.id)
            .bind(media.id)
            .fetch_optional(db)
            .await?
            {
                if row
                    .media_raw
                    .is_none()
                {
                    row.media_raw = media_raw_json;
                }
                return Ok(row);
            }

            return Ok(Self {
                user_id: user.id,
                media_id: media.id,
                media_raw: media_raw_json,
                ..Default::default()
            });
        }

        // No external identity anywhere in the ancestry (item and — for
        // Season/Episode — its series both lack one). Nothing to reattach by;
        // the only sane match is the exact id this call was made with.
        if let Some(row) = sqlx::query_as::<_, Self>(
            "SELECT * FROM user_media_state WHERE user_id = ? AND media_id = ?",
        )
        .bind(user.id)
        .bind(media.id)
        .fetch_optional(db)
        .await?
        {
            return Ok(row);
        }

        Ok(Self {
            user_id: user.id,
            media_id: media.id,
            media_raw: None,
            ..Default::default()
        })
    }

    /// After a media item is (re-)imported, remap any `user_media_state` rows
    /// that are still keyed to an old UUID for that item. Covers all users.
    ///
    /// Useful when the same content is purged and re-imported with a new UUID:
    /// rather than waiting for each user to play the item before their state is
    /// migrated lazily by `get_or_new`, this sweeps the whole table immediately.
    pub async fn remap_orphaned_for(db: &SqlitePool, items: &[super::Media]) {
        // Identity-keyed, so each item contributes exactly one (media_raw,
        // new_id) pair — no candidate fan-out, no risk of matching an
        // unrelated row. Season/Episode use their series' external ids (via
        // `load_ancestor_ext`) rather than their own, which are normally
        // empty.
        let mut raw_to_new: HashMap<String, Uuid> = HashMap::with_capacity(items.len());
        for item in items {
            let ancestor_ext = load_ancestor_ext(db, item).await;
            let raw = item.identity_raw(ancestor_ext.as_ref());
            if let Some(raw_json) = raw.identity_key() {
                raw_to_new.insert(raw_json, item.id);
            }
        }
        if raw_to_new.is_empty() {
            return;
        }

        // Every row currently sitting under one of these identities (any
        // user), regardless of what media_id it's at right now.
        let raw_jsons: Vec<&String> = raw_to_new
            .keys()
            .collect();
        let placeholders = raw_jsons
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT * FROM user_media_state WHERE media_raw IN ({placeholders})"
        );
        let mut q = sqlx::query_as::<_, Self>(&sql);
        for r in &raw_jsons {
            q = q.bind(r.as_str());
        }
        let stale_rows: Vec<Self> = q
            .fetch_all(db)
            .await
            .unwrap_or_default();

        let moves: Vec<Self> = stale_rows
            .into_iter()
            .filter(|row| {
                row.media_raw
                    .as_deref()
                    .and_then(|r| raw_to_new.get(r))
                    .is_some_and(|&new_id| new_id != row.media_id)
            })
            .collect();
        if moves.is_empty() {
            return;
        }

        // (user_id, target new media_id) pairs that already have a row —
        // those are collisions: the user interacted with the reimported item
        // before this sweep ran. A blind UPDATE there would violate the
        // (user_id, media_id) primary key, or silently clobber one side.
        let new_ids: Vec<Uuid> = moves
            .iter()
            .filter_map(|row| {
                row.media_raw
                    .as_deref()
                    .and_then(|r| raw_to_new.get(r))
                    .copied()
            })
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let placeholders = new_ids
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT user_id, media_id FROM user_media_state WHERE media_id IN ({placeholders})"
        );
        let mut q = sqlx::query_as::<_, (Uuid, Uuid)>(&sql);
        for id in &new_ids {
            q = q.bind(id);
        }
        let existing: std::collections::HashSet<(Uuid, Uuid)> = q
            .fetch_all(db)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();

        // An old media_id is only safe to batch if *every* row sitting under
        // it is non-colliding; if even one user collides, handle all of that
        // id's rows individually via `merge_rows` so the batch can't race a
        // concurrent per-row merge on the same old id.
        let mut colliding_old_ids: std::collections::HashSet<Uuid> =
            std::collections::HashSet::new();
        for row in &moves {
            let new_id = raw_to_new[row
                .media_raw
                .as_deref()
                .expect("moves only contains rows with a matched media_raw")];
            if existing.contains(&(row.user_id, new_id)) {
                colliding_old_ids.insert(row.media_id);
            }
        }

        let mut batch_pairs: Vec<(Uuid, Uuid)> = Vec::with_capacity(moves.len());
        for row in moves {
            let new_id = raw_to_new[row
                .media_raw
                .as_deref()
                .expect("moves only contains rows with a matched media_raw")];
            if colliding_old_ids.contains(&row.media_id) {
                let user_id = row.user_id;
                let old_id = row.media_id;
                if let Err(e) = Self::merge_rows(db, user_id, row, new_id).await {
                    warn!(
                        %user_id, old_id = %old_id, new_id = %new_id, error = %e,
                        "remap_orphaned_for: per-row merge failed"
                    );
                }
            } else {
                batch_pairs.push((row.media_id, new_id));
            }
        }

        if batch_pairs.is_empty() {
            return;
        }

        // Each pair needs 3 bind slots (WHEN ?, THEN ?, IN ?).
        // SQLite's limit is 999; use 300 pairs per batch to stay well under it.
        for chunk in batch_pairs.chunks(300) {
            let mut sql =
                String::from("UPDATE user_media_state SET media_id = CASE media_id");
            for _ in chunk {
                sql.push_str(" WHEN ? THEN ?");
            }
            sql.push_str(" END WHERE media_id IN (");
            for i in 0..chunk.len() {
                if i > 0 {
                    sql.push(',');
                }
                sql.push('?');
            }
            sql.push(')');

            let mut q = sqlx::query(&sql);
            for (old_id, new_id) in chunk {
                q = q
                    .bind(old_id)
                    .bind(new_id);
            }
            for (old_id, _) in chunk {
                q = q.bind(old_id);
            }
            q.execute(db)
                .await
                .ok();
        }
    }

    /// Set or clear the personal rating.
    pub async fn set_rating(
        db: &SqlitePool,
        user: &User,
        media: &super::Media,
        rating: Option<UserRating>,
    ) -> Result<Self> {
        let mut ms = Self::get_or_new(db, user, media).await?;
        ms.rating = rating.map(UserRating::value);
        ms.save(db)
            .await?;
        Ok(ms)
    }

    /// Applies a Jellyfin-compatible partial user-data update (`POST
    /// /useritems/{id}/userdata`). Deliberately dumb, mirroring Jellyfin's own
    /// `UserDataManager.SaveUserData(User, BaseItem, UpdateUserItemDataDto,
    /// _)`: each present field is written independently, with none of
    /// `Media::mark_played`/`update_playback`'s threshold math, parent/child
    /// cascading, or automatic `playback_position` reset. Callers that want
    /// that richer behavior (normal playback reporting, the played-state
    /// toggle in the UI) should keep using those instead — this exists
    /// specifically for sync clients (e.g. CrossWatch) restoring state
    /// verbatim from another server.
    pub async fn apply_update(
        db: &SqlitePool,
        user: &User,
        media: &super::Media,
        update: &UpdateUserItemDataDto,
    ) -> Result<Self> {
        let mut ms = Self::get_or_new(db, user, media).await?;

        if let Some(ticks) = update.playback_position_ticks {
            ms.playback_position = ticks / 10_000_000;
        }
        if let Some(count) = update.play_count {
            ms.play_count = count as i64;
        }
        if let Some(favorite) = update.is_favorite {
            ms.favorite = favorite;
        }
        if let Some(date) = update.last_played_date {
            ms.last_played_at = Some(date.naive_utc());
        }
        // `played` has no dedicated column — `db_state_to_dto` derives it as
        // `play_count > 0 || played_at.is_some()` — so honoring an explicit
        // `false` here means clearing both, not just one. Setting `true` only
        // needs `play_count` bumped; unlike `Media::apply_played`, this must
        // not also zero `playback_position` — a real request from CrossWatch
        // sets both `Played` and `PlaybackPositionTicks` together, and this
        // path must not overwrite the latter as a side effect of the former.
        if let Some(played) = update.played {
            if played {
                ms.play_count = ms
                    .play_count
                    .max(1);
            } else {
                ms.play_count = 0;
                ms.played_at = None;
            }
        }
        if let Some(rating) = update.rating {
            ms.rating = Some(rating);
        } else if let Some(likes) = update.likes {
            ms.rating = Some(UserRating::from_likes(likes).value());
        }

        ms.save(db)
            .await?;
        Ok(ms)
    }

    /// True when this state records nothing a client could act on: never
    /// played, no resume point, no favourite/watchlist/ignore mark, no rating, no remembered
    /// stream/track selection. Such a row is not worth creating.
    pub fn is_blank(&self) -> bool {
        self.play_count == 0
            && self
                .played_at
                .is_none()
            && self.playback_position == 0
            && !self.favorite
            && !self.watchlist
            && !self.ignored
            && self
                .rating
                .is_none()
            && self
                .stream_id
                .is_none()
            && self
                .audio_idx
                .is_none()
            && self
                .subtitle_idx
                .is_none()
            && self
                .audio_lang
                .is_none()
            && self
                .subtitle_lang
                .is_none()
            && self
                .last_played_at
                .is_none()
    }

    /// Jellyfin does not persist `Likes`; it derives it from the rating.
    pub fn likes(&self) -> Option<bool> {
        self.rating
            .map(|r| r >= UserRating::LIKE_THRESHOLD)
    }

    /// Sets or clears `flag`. A watchlist entry keeps the time it was first
    /// added, so setting it again does not move it to the front.
    pub fn set_flag(&mut self, flag: UserFlag, on: bool, now: NaiveDateTime) {
        match flag {
            UserFlag::Watchlist => {
                self.watchlist = on;
                self.watchlisted_at = if on {
                    self.watchlisted_at
                        .or(Some(now))
                } else {
                    None
                };
            }
            UserFlag::Ignored => self.ignored = on,
        }
    }

    /// Persist playback position (and optionally stream-selection preferences)
    /// for a user/media pair.
    ///
    /// * `position_ticks` – current playback position in 100-nanosecond ticks.
    /// * `audio_idx` / `subtitle_idx` – stream selections to remember; pass
    ///   `None` to leave existing values unchanged.
    /// * `source_id` – the media source those selections were made on. An
    ///   index means nothing in another release, so a change of source drops
    ///   the index of the other kind that this report leaves unchanged.
    /// * `runtime_seconds` – the length the position is judged against. When
    ///   `Some`, the resume and played thresholds are applied, as Jellyfin's
    ///   `UpdatePlayState` does for both progress and stop reports. `None` (no
    ///   known length) only saves the position unless `outro_start_ticks` is
    ///   crossed.
    /// - `outro_start_ticks`: start of the played release's outro segment, when
    ///   known on stop. A position at or past a positive outro start counts as
    ///   played, the same as passing `MaxResumePct`.
    ///
    /// Returns whether this report crossed the played threshold, which is
    /// always `false` when `runtime_seconds` is `None` and no outro marker was
    /// crossed.
    pub async fn update_playback(
        db: &SqlitePool,
        user: &User,
        media: &super::Media,
        position_ticks: i64,
        audio_idx: Option<i64>,
        subtitle_idx: Option<i64>,
        source_id: Option<Uuid>,
        runtime_seconds: Option<i64>,
        outro_start_ticks: Option<i64>,
    ) -> Result<bool> {
        let mut ms = Self::get_or_new(db, user, media).await?;
        let position_seconds = position_ticks / 10_000_000;
        // Only what is stored is cleared for live TV. The reported position
        // still decides completion below, as in Jellyfin's `UpdatePlayState`.
        ms.playback_position = if media
            .kind
            .supports_position_resume()
        {
            position_seconds
        } else {
            0
        };

        if (audio_idx.is_some() || subtitle_idx.is_some()) && ms.stream_id != source_id
        {
            ms.stream_id = source_id;
            ms.audio_idx = None;
            ms.subtitle_idx = None;
        }
        if let Some(idx) = audio_idx {
            ms.audio_idx = Some(idx);
        }
        if let Some(idx) = subtitle_idx {
            ms.subtitle_idx = Some(idx);
        }

        // Apply the resume and played thresholds from the server config.
        let past_outro =
            outro_start_ticks.is_some_and(|start| start > 0 && position_ticks >= start);
        let crossed_played_threshold = if let Some(runtime) = runtime_seconds {
            let server_config = Settings::get_config_or_default(db).await;
            let min_pct = server_config
                .min_resume_pct
                .unwrap_or(5);
            let max_pct = server_config
                .max_resume_pct
                .unwrap_or(90);
            let min_duration = server_config
                .min_resume_duration_seconds
                .unwrap_or(90);

            // Past the played percentage, within a second of the end (as in
            // Jellyfin's `UpdatePlayState`), or at/past the release's outro.
            let played = past_outro
                || (runtime > 0
                    && (position_seconds >= runtime * max_pct / 100
                        || position_ticks >= (runtime - 1) * 10_000_000));
            let no_resume = runtime > 0
                && (runtime < min_duration
                    || position_seconds < runtime * min_pct / 100);

            if played {
                ms.playback_position = 0;
                ms.save(db)
                    .await?;
                media
                    .mark_played(db, user, true, server_config.release_date_threshold())
                    .await?;
                sqlx::query(
                    "UPDATE user_media_state SET playback_position = 0 \
                     WHERE user_id = ? AND media_id = ?",
                )
                .bind(user.id)
                .bind(media.id)
                .execute(db)
                .await?;
            } else if no_resume {
                ms.playback_position = 0;
                // Nothing kept and nothing known before: don't create a row.
                // A row would only carry a fresh `last_played_at`, which
                // Jellyfin never writes on a stop (that comes from playback
                // start), and some clients read "last played, position
                // 0, not played" as a fully watched episode.
                if ms.is_blank() {
                    return Ok(false);
                }
                ms.save(db)
                    .await?;
            } else {
                ms.save(db)
                    .await?;
            }
            played
        } else if past_outro {
            let server_config = Settings::get_config_or_default(db).await;
            ms.playback_position = 0;
            ms.save(db)
                .await?;
            media
                .mark_played(db, user, true, server_config.release_date_threshold())
                .await?;
            sqlx::query(
                "UPDATE user_media_state SET playback_position = 0 \
                 WHERE user_id = ? AND media_id = ?",
            )
            .bind(user.id)
            .bind(media.id)
            .execute(db)
            .await?;
            true
        } else {
            ms.save(db)
                .await?;
            false
        };

        Ok(crossed_played_threshold)
    }

    /// The languages `user_id` last chose, for resolving the default tracks
    /// of `media_id`: its own row's when it has one, else those of the most
    /// recently played row that has one. Audio and subtitles each look on
    /// their own, so a title never chosen subtitles for still follows the
    /// user's last subtitle choice.
    pub async fn remembered_languages(
        db: &SqlitePool,
        user_id: &Uuid,
        media_id: &Uuid,
    ) -> remux_sdks::remux::RememberedLanguages {
        let audio =
            Self::remembered_language(db, user_id, media_id, "audio_lang").await;
        let subtitle =
            Self::remembered_language(db, user_id, media_id, "subtitle_lang").await;
        remux_sdks::remux::RememberedLanguages {
            audio: audio
                .as_deref()
                .and_then(remux_sdks::remux::lang_to_two_letter),
            subtitle: subtitle
                .as_deref()
                .and_then(remux_sdks::remux::RememberedSubtitle::parse),
            indexes_source: None,
        }
    }

    /// The remembered audio and subtitle indexes with the media source they
    /// were picked on. Indexes saved without their source are left out: they
    /// may come from any release of the title and point at another language
    /// in this one.
    pub fn remembered_indexes(&self) -> (Option<i64>, Option<i64>, Option<Uuid>) {
        match self.stream_id {
            Some(source) => (self.audio_idx, self.subtitle_idx, Some(source)),
            None => (None, None, None),
        }
    }

    /// `column` is one of this module's own column names, never user input.
    async fn remembered_language(
        db: &SqlitePool,
        user_id: &Uuid,
        media_id: &Uuid,
        column: &'static str,
    ) -> Option<String> {
        use crate::errors::LogErr;
        let own: Option<Option<String>> = sqlx::query_scalar(&format!(
            "SELECT {column} FROM user_media_state WHERE user_id = ?1 AND media_id = ?2"
        ))
        .bind(user_id)
        .bind(media_id)
        .fetch_optional(db)
        .await
        .log_err("failed to read the item's remembered language")
        .ok()
        .flatten();
        if let Some(own) = own.flatten() {
            return Some(own);
        }
        sqlx::query_scalar(&format!(
            "SELECT {column} FROM user_media_state \
             WHERE user_id = ?1 AND {column} IS NOT NULL \
             ORDER BY {column}_at DESC LIMIT 1"
        ))
        .bind(user_id)
        .fetch_optional(db)
        .await
        .log_err("failed to read the user's last chosen language")
        .ok()
        .flatten()
    }

    /// Record the languages the user just chose on `media`. `None` leaves that
    /// side as it was.
    pub async fn remember_languages(
        db: &SqlitePool,
        user: &User,
        media: &super::Media,
        audio: Option<&str>,
        subtitle: Option<&remux_sdks::remux::RememberedSubtitle>,
    ) -> Result<()> {
        if audio.is_none() && subtitle.is_none() {
            return Ok(());
        }
        let mut ms = Self::get_or_new(db, user, media).await?;
        let now = chrono::Utc::now().naive_utc();
        if let Some(audio) = audio {
            ms.audio_lang = Some(audio.to_string());
            ms.audio_lang_at = Some(now);
        }
        if let Some(subtitle) = subtitle {
            ms.subtitle_lang_at = Some(now);
            ms.subtitle_lang = Some(
                subtitle
                    .as_stored()
                    .to_string(),
            );
        }
        ms.save(db)
            .await
    }

    pub async fn save(&self, db: &SqlitePool) -> Result<()> {
        debug!(
            "Saving user media state for user {} and media_id {}",
            self.user_id, self.media_id
        );

        sqlx::query(
            r#"
            INSERT INTO user_media_state (
                user_id,
                media_id,
                media_raw,
                stream_id,
                favorite,
                play_count,
                played_at,
                playback_position,
                last_played_at,
                subtitle_idx,
                audio_idx,
                rating,
                watchlist,
                ignored,
                watchlisted_at,
                audio_lang,
                audio_lang_at,
                subtitle_lang,
                subtitle_lang_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
            ON CONFLICT(user_id, media_id)
            DO UPDATE SET
                media_raw = excluded.media_raw,
                stream_id = excluded.stream_id,
                favorite = excluded.favorite,
                play_count = excluded.play_count,
                played_at = excluded.played_at,
                playback_position = excluded.playback_position,
                last_played_at = excluded.last_played_at,
                subtitle_idx = excluded.subtitle_idx,
                audio_idx = excluded.audio_idx,
                rating = excluded.rating,
                watchlist = excluded.watchlist,
                ignored = excluded.ignored,
                watchlisted_at = excluded.watchlisted_at,
                audio_lang = excluded.audio_lang,
                audio_lang_at = excluded.audio_lang_at,
                subtitle_lang = excluded.subtitle_lang,
                subtitle_lang_at = excluded.subtitle_lang_at
            "#,
        )
        .bind(self.user_id)
        .bind(self.media_id)
        .bind(&self.media_raw)
        .bind(self.stream_id)
        .bind(self.favorite)
        .bind(self.play_count)
        .bind(self.played_at)
        .bind(self.playback_position)
        .bind(self.last_played_at)
        .bind(self.subtitle_idx)
        .bind(self.audio_idx)
        .bind(self.rating)
        .bind(self.watchlist)
        .bind(self.ignored)
        .bind(self.watchlisted_at)
        .bind(&self.audio_lang)
        .bind(self.audio_lang_at)
        .bind(&self.subtitle_lang)
        .bind(self.subtitle_lang_at)
        .execute(db)
        .await?;

        Ok(())
    }

    pub async fn get_by_filter(
        db: &SqlitePool,
        filter: &UserMediaStateFilter,
    ) -> Result<FilterResult<Self>> {
        let mut count_qb = sqlx::QueryBuilder::new(
            "SELECT COUNT(*) as count FROM user_media_state WHERE 1=1",
        );
        let mut records_qb =
            sqlx::QueryBuilder::new("SELECT * FROM user_media_state WHERE 1=1");

        for qb in [&mut count_qb, &mut records_qb] {
            if let Some(user_id) = &filter.user_id {
                qb.push(" AND user_id = ")
                    .push_bind(user_id);
            }
            if let Some(media_ids) = &filter.media_id {
                qb.push_in("media_id", &media_ids);
            }
            if let Some(played) = filter.played {
                qb.push(if played {
                    " AND play_count > 0"
                } else {
                    " AND play_count = 0"
                });
            }
            if let Some(favorite) = &filter.favorite {
                qb.push(" AND favorite = ")
                    .push_bind(favorite);
            }
            if let Some(watchlist) = &filter.watchlist {
                qb.push(" AND watchlist = ")
                    .push_bind(watchlist);
            }
            if let Some(ignored) = &filter.ignored {
                qb.push(" AND ignored = ")
                    .push_bind(ignored);
            }
        }

        if let Some(limit) = &filter.limit {
            records_qb
                .push(" LIMIT ")
                .push_bind(limit);
        }
        if let Some(offset) = &filter.offset {
            records_qb
                .push(" OFFSET ")
                .push_bind(offset);
        }

        let (count, records) = tokio::join!(
            async {
                let query = count_qb.build();
                let row = query
                    .fetch_one(db)
                    .await;
                row.map(|r| r.get::<i64, _>(0) as usize)
            },
            async {
                let query = records_qb.build_query_as::<UserMediaState>();
                query
                    .fetch_all(db)
                    .await
            }
        );

        Ok(FilterResult {
            records: records?,
            total_count: count?,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct HomeSection {
    pub order: i64,
    pub kind: String,
}

#[derive(Debug, Clone, default2::Default, Serialize, Deserialize, sqlx::FromRow)]
pub struct JellyfinDisplayPrefsData {
    pub view_type: Option<String>,
    pub sort_by: Option<String>,
    pub index_by: Option<String>,
    #[default(false)]
    pub remember_indexing: bool,
    #[default(250)]
    pub primary_image_height: i64,
    #[default(250)]
    pub primary_image_width: i64,
    #[serde(default)]
    pub custom_prefs: HashMap<String, Option<String>>,
    #[default(ScrollDirection::Horizontal)]
    pub scroll_direction: ScrollDirection,
    #[default(true)]
    pub show_backdrop: bool,
    pub remember_sorting: bool,
    #[default(SortOrder::Ascending)]
    pub sort_order: SortOrder,
    pub show_sidebar: bool,
    pub home_sections: Option<Vec<HomeSection>>,
}

pub fn default_homescreen_custom_prefs() -> HashMap<String, Option<String>> {
    [
        ("homesection0", "smalllibrarytiles"),
        ("homesection1", "resume"),
        ("homesection2", "nextup"),
        ("homesection3", "latestmedia"),
        ("homesection4", "livetv"),
        ("homesection5", "none"),
        ("homesection6", "none"),
        ("homesection7", "none"),
        ("homesection8", "none"),
        ("homesection9", "none"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), Some(v.to_string())))
    .collect()
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct JellyfinDisplayPrefs {
    pub id: String,
    pub user_id: Uuid,
    pub client: Option<String>,
    pub data: sqlx::types::Json<JellyfinDisplayPrefsData>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, sqlx::FromRow)]
pub struct JellyfinDisplayPrefsFilter {
    pub id: Option<Vec<String>>,
    pub user_id: Option<Uuid>,
    pub client: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub total_count: bool,
}

impl JellyfinDisplayPrefs {
    pub async fn save(&self, db: &SqlitePool) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO jellyfin_display_prefs (id, user_id, client, data)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(id, user_id, client) DO UPDATE SET
                data = excluded.data
            "#,
        )
        .bind(&self.id)
        .bind(self.user_id)
        .bind(&self.client)
        .bind(&self.data)
        .execute(db)
        .await?;

        Ok(())
    }

    pub async fn get_by_filter(
        db: &sqlx::SqlitePool,
        filter: &JellyfinDisplayPrefsFilter,
    ) -> Result<FilterResult<Self>> {
        let mut count_qb = sqlx::QueryBuilder::new(
            "SELECT COUNT(*) as count FROM jellyfin_display_prefs WHERE 1=1",
        );
        let mut records_qb =
            sqlx::QueryBuilder::new("SELECT * FROM jellyfin_display_prefs WHERE 1=1");

        for qb in [&mut count_qb, &mut records_qb] {
            if let Some(id) = &filter.id {
                qb.push_in("id", &id);
            }
            if let Some(client) = &filter.client {
                qb.push(" AND client = ")
                    .push_bind(client);
            }
            if let Some(user_id) = &filter.user_id {
                qb.push(" AND user_id = ")
                    .push_bind(user_id);
            }
        }

        if let Some(limit) = &filter.limit {
            records_qb
                .push(" LIMIT ")
                .push_bind(limit);
        }

        if let Some(offset) = &filter.offset {
            records_qb
                .push(" OFFSET ")
                .push_bind(offset);
        }

        let (count, records) = tokio::join!(
            async {
                let query = count_qb.build();
                let row = query
                    .fetch_one(db)
                    .await;
                row.map(|r| r.get::<i64, _>(0) as usize)
            },
            async {
                let query = records_qb.build_query_as::<Self>();
                query
                    .fetch_all(db)
                    .await
            }
        );

        Ok(FilterResult {
            records: records?,
            total_count: if filter.total_count { count? } else { 0 },
        })
    }
}

/// Resolves the target user from `user_id` path param or `userId` query param.
/// Falls back to the session user when neither is present.
/// Admins may target any user; non-admins may only target themselves.
impl FromRequestParts<crate::AppState> for User {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &crate::AppState,
    ) -> Result<Self, Self::Rejection> {
        use crate::db::auth::AuthSession;
        use axum::extract::Path;

        let session = AuthSession::from_request_parts(parts, state).await?;

        let user_id = Path::<HashMap<String, String>>::from_request_parts(parts, state)
            .await
            .ok()
            .and_then(|Path(p)| {
                p.get("user_id")
                    .and_then(|s| Uuid::parse_str(s).ok())
            })
            .or_else(|| {
                parts
                    .uri
                    .query()
                    .and_then(|q| {
                        serde_urlencoded::from_str::<HashMap<String, String>>(q).ok()
                    })
                    .and_then(|m| {
                        m.get("userId")
                            .and_then(|s| Uuid::parse_str(s).ok())
                    })
            })
            .unwrap_or(
                session
                    .user
                    .id,
            );

        if user_id
            == session
                .user
                .id
        {
            return Ok(session.user);
        }

        if !session
            .user
            .is_admin
        {
            return Err(anyhow!("Forbidden").context_forbidden("Forbidden"));
        }

        User::get_by_id(
            &state
                .ctx
                .db,
            &user_id,
        )
        .await
        .map_err(|e| anyhow!(e).context_internal("db error"))?
        .context_not_found("user not found")
    }
}

#[cfg(test)]
mod rating_tests {
    use super::*;

    /// The representable value immediately below the threshold, so the `>=`
    /// is pinned rather than merely exercised.
    fn just_under_threshold() -> f64 {
        UserRating::LIKE_THRESHOLD.next_down()
    }

    #[test]
    fn the_range_bounds_are_inclusive() {
        for v in [
            UserRating::MIN,
            0.5,
            UserRating::LIKE_THRESHOLD,
            9.5,
            UserRating::MAX,
        ] {
            assert_eq!(
                UserRating::try_from(v).map(UserRating::value),
                Ok(v),
                "{v} should be accepted"
            );
        }
    }

    #[test]
    fn values_outside_the_range_are_rejected() {
        for v in [
            UserRating::MIN.next_down(),
            -1.0,
            UserRating::MAX.next_up(),
            11.0,
            f64::MIN,
            f64::MAX,
        ] {
            assert_eq!(
                UserRating::try_from(v),
                Err(UserRatingError::OutOfRange(v)),
                "{v} should be rejected"
            );
        }
    }

    #[test]
    fn non_finite_values_are_rejected() {
        for v in [f64::NAN, -f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                UserRating::try_from(v),
                Err(UserRatingError::NotFinite),
                "{v} should be rejected"
            );
        }
    }

    #[test]
    fn negative_zero_is_in_range() {
        let r = UserRating::try_from(-0.0).unwrap();
        assert_eq!(r.value(), 0.0);
        assert!(!r.likes());
    }

    #[test]
    fn likes_flips_at_the_threshold() {
        assert!(
            !UserRating::try_from(UserRating::MIN)
                .unwrap()
                .likes()
        );
        assert!(
            !UserRating::try_from(just_under_threshold())
                .unwrap()
                .likes()
        );
        assert!(
            UserRating::try_from(UserRating::LIKE_THRESHOLD)
                .unwrap()
                .likes()
        );
        assert!(
            UserRating::try_from(UserRating::MAX)
                .unwrap()
                .likes()
        );
    }

    #[test]
    fn the_likes_shorthand_writes_jellyfins_values() {
        assert_eq!(UserRating::from_likes(true).value(), 10.0);
        assert_eq!(UserRating::from_likes(false).value(), 1.0);
        assert!(UserRating::from_likes(true).likes());
        assert!(!UserRating::from_likes(false).likes());
    }

    #[test]
    fn likes_is_derived_from_the_stored_column() {
        let state = |rating| UserMediaState {
            rating,
            ..Default::default()
        };
        assert_eq!(state(None).likes(), None);
        assert_eq!(state(Some(just_under_threshold())).likes(), Some(false));
        assert_eq!(state(Some(UserRating::LIKE_THRESHOLD)).likes(), Some(true));
    }
}

#[cfg(test)]
mod playback_threshold_tests {
    use super::*;
    use crate::{db, integration_test::new_test_server};

    use crate::integration_test::MOVIE_RUNTIME_SECONDS as RUNTIME;

    fn ticks(seconds: i64) -> i64 {
        seconds * 10_000_000
    }

    async fn stop_at(
        ctx: &crate::AppContext,
        user: &User,
        media: &db::Media,
        secs: i64,
    ) -> bool {
        UserMediaState::update_playback(
            &ctx.db,
            user,
            media,
            ticks(secs),
            None,
            None,
            None,
            media.runtime,
            None,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_rewatch_that_stops_early_is_not_a_second_watch() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let media = crate::integration_test::seed_movie(ctx).await;

        assert!(
            stop_at(ctx, &user, &media, RUNTIME * 95 / 100).await,
            "stopping past the threshold is a watch"
        );

        assert!(
            !stop_at(ctx, &user, &media, RUNTIME * 10 / 100).await,
            "stopping early is not a watch, even once the item is already played"
        );

        // The distinction only exists while `played_at` stays set, so a cleared
        // one would make the assertion above pass for the wrong reason.
        assert!(
            UserMediaState::get_or_new(&ctx.db, &user, &media)
                .await
                .unwrap()
                .played_at
                .is_some(),
            "the earlier watch should still stand"
        );
    }

    #[tokio::test]
    async fn a_progress_report_never_claims_a_threshold_it_did_not_check() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let media = crate::integration_test::seed_movie(ctx).await;

        stop_at(ctx, &user, &media, RUNTIME * 95 / 100).await;

        let crossed = UserMediaState::update_playback(
            &ctx.db,
            &user,
            &media,
            ticks(RUNTIME * 99 / 100),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(!crossed, "no runtime means no threshold was applied");
    }

    #[tokio::test]
    async fn a_position_within_a_second_of_the_end_is_played() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let mut config = db::Settings::get_config_or_default(&ctx.db).await;
        config.max_resume_pct = Some(100);
        db::Settings::set_config(&ctx.db, &config)
            .await
            .unwrap();
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let media = crate::integration_test::seed_movie(ctx).await;

        let played = |at: i64| {
            UserMediaState::update_playback(
                &ctx.db,
                &user,
                &media,
                at,
                None,
                None,
                None,
                media.runtime,
                None,
            )
        };
        assert!(
            !played(ticks(RUNTIME - 2))
                .await
                .unwrap()
        );
        assert!(
            played(ticks(RUNTIME) - 5_000_000)
                .await
                .unwrap(),
            "half a second before the end counts as played"
        );
    }

    #[tokio::test]
    async fn stopping_at_or_past_outro_marks_played_below_max_resume_pct() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let media = crate::integration_test::seed_movie(ctx).await;
        let outro_start = ticks(RUNTIME * 80 / 100);

        // Before outro (75%): stays resumable, not played.
        assert!(
            !UserMediaState::update_playback(
                &ctx.db,
                &user,
                &media,
                ticks(RUNTIME * 75 / 100),
                None,
                None,
                None,
                media.runtime,
                Some(outro_start),
            )
            .await
            .unwrap()
        );
        let state = UserMediaState::get_or_new(&ctx.db, &user, &media)
            .await
            .unwrap();
        assert_eq!(state.playback_position, RUNTIME * 75 / 100);
        assert!(
            state
                .played_at
                .is_none()
        );

        // Zero or negative outro start is ignored.
        assert!(
            !UserMediaState::update_playback(
                &ctx.db,
                &user,
                &media,
                0,
                None,
                None,
                None,
                media.runtime,
                Some(0),
            )
            .await
            .unwrap()
        );

        // At outro start (80% < 90% MaxResumePct): marks played and zeroes position.
        assert!(
            UserMediaState::update_playback(
                &ctx.db,
                &user,
                &media,
                outro_start,
                None,
                None,
                None,
                media.runtime,
                Some(outro_start),
            )
            .await
            .unwrap()
        );
        let state = UserMediaState::get_or_new(&ctx.db, &user, &media)
            .await
            .unwrap();
        assert_eq!(state.playback_position, 0);
        assert!(
            state
                .played_at
                .is_some()
        );

        // Even without runtime_seconds, crossing outro_start marks played.
        let media_no_runtime = crate::integration_test::seed_movie(ctx).await;
        assert!(
            UserMediaState::update_playback(
                &ctx.db,
                &user,
                &media_no_runtime,
                outro_start,
                None,
                None,
                None,
                None,
                Some(outro_start),
            )
            .await
            .unwrap()
        );
        let state_no_rt = UserMediaState::get_or_new(&ctx.db, &user, &media_no_runtime)
            .await
            .unwrap();
        assert_eq!(state_no_rt.playback_position, 0);
        assert!(
            state_no_rt
                .played_at
                .is_some()
        );
    }
}

#[cfg(test)]
mod live_tv_position_tests {
    use super::*;
    use crate::{db, integration_test::new_test_server};

    async fn report(
        ctx: &crate::AppContext,
        user: &User,
        media: &db::Media,
    ) -> Result<bool> {
        UserMediaState::update_playback(
            &ctx.db,
            user,
            media,
            212 * 10_000_000,
            None,
            None,
            None,
            None,
            None,
        )
        .await
    }

    /// Jellyfin stores 0 for live TV (`SupportsPositionTicksResume` is false),
    /// so a channel is never opened at an offset.
    #[tokio::test]
    async fn a_channel_keeps_no_playback_position() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let mut channel = crate::integration_test::seed_movie(ctx).await;
        channel.kind = db::MediaKind::TvChannel;

        report(ctx, &user, &channel)
            .await
            .unwrap();
        let state = UserMediaState::get_or_new(&ctx.db, &user, &channel)
            .await
            .unwrap();
        assert_eq!(state.playback_position, 0);

        // Anything recorded before is not handed to clients either.
        let mut stale = state;
        stale.playback_position = 835;
        let dto = crate::api::models::db_state_to_dto(stale, &channel);
        assert_eq!(dto.playback_position_ticks, 0);

        let movie = crate::integration_test::seed_movie(ctx).await;
        report(ctx, &user, &movie)
            .await
            .unwrap();
        let state = UserMediaState::get_or_new(&ctx.db, &user, &movie)
            .await
            .unwrap();
        assert_eq!(state.playback_position, 212, "a movie still resumes");
    }

    /// Clearing the stored position must not hide that a program with a known
    /// duration was watched to the end.
    #[tokio::test]
    async fn a_program_watched_to_the_end_is_still_marked_played() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let mut program = crate::integration_test::seed_movie(ctx).await;
        program.kind = db::MediaKind::TvProgram;
        let runtime = program
            .runtime
            .expect("seeded runtime");

        let played = UserMediaState::update_playback(
            &ctx.db,
            &user,
            &program,
            runtime * 95 / 100 * 10_000_000,
            None,
            None,
            None,
            program.runtime,
            None,
        )
        .await
        .unwrap();

        assert!(played, "95% of a program is watched");
        let state = UserMediaState::get_or_new(&ctx.db, &user, &program)
            .await
            .unwrap();
        assert_eq!(state.playback_position, 0);
    }
}

#[cfg(test)]
mod remembered_index_tests {
    use super::*;
    use crate::{db, integration_test::new_test_server};

    /// Track indexes are saved with the release they were picked on, and a
    /// report from another release drops the index it leaves unchanged.
    #[tokio::test]
    async fn indexes_are_saved_with_their_release() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let media = crate::integration_test::seed_movie(ctx).await;
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let report = |audio, subtitle, release| {
            UserMediaState::update_playback(
                &ctx.db, &user, &media, 10_000_000, audio, subtitle, release, None,
                None,
            )
        };
        let indexes = || async {
            UserMediaState::get_or_new(&ctx.db, &user, &media)
                .await
                .unwrap()
                .remembered_indexes()
        };

        report(Some(1), Some(3), Some(first))
            .await
            .unwrap();
        assert_eq!(indexes().await, (Some(1), Some(3), Some(first)));

        report(Some(2), None, Some(second))
            .await
            .unwrap();
        assert_eq!(
            indexes().await,
            (Some(2), None, Some(second)),
            "subtitle 3 was picked on the first release"
        );

        report(Some(1), None, None)
            .await
            .unwrap();
        assert_eq!(
            indexes().await,
            (None, None, None),
            "an index without its release is not recalled"
        );
    }
}

#[cfg(test)]
mod identity_reattach_tests {
    use super::*;
    use crate::{db, integration_test::new_test_server};

    /// Phase 1: `get_or_new` must reattach state by `media_raw` identity, not
    /// just by UUID, so a purge + reimport under a fresh uuid4 doesn't
    /// silently detach favourites/play count.
    #[tokio::test]
    async fn purge_and_reimport_reattaches_state_by_external_ids() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let media = crate::integration_test::seed_movie(ctx).await;

        let mut state = UserMediaState::get_or_new(&ctx.db, &user, &media)
            .await
            .unwrap();
        state.favorite = true;
        state.play_count = 3;
        state
            .save(&ctx.db)
            .await
            .unwrap();

        // Purge: delete the row entirely, as a library rescan would.
        db::Media::delete(&ctx.db, &media.id)
            .await
            .unwrap();

        // Re-import: same external ids, but a fresh uuid4 rather than the
        // derived id — what every new row gets once Phase 3 lands.
        let mut reimported = db::Media {
            id: Uuid::new_v4(),
            title: media
                .title
                .clone(),
            kind: media
                .kind
                .clone(),
            runtime: media.runtime,
            external_ids: media
                .external_ids
                .clone(),
            ..Default::default()
        };
        assert_ne!(
            reimported.id, media.id,
            "must simulate a genuinely different id"
        );
        reimported
            .save(&ctx.db)
            .await
            .unwrap();

        let reattached = UserMediaState::get_or_new(&ctx.db, &user, &reimported)
            .await
            .unwrap();
        assert!(
            reattached.favorite,
            "favorite should survive the purge+reimport"
        );
        assert_eq!(
            reattached.play_count, 3,
            "play count should survive the purge+reimport"
        );
        assert_eq!(
            reattached.media_id, reimported.id,
            "state should now point at the new row"
        );
    }

    /// Same scenario, but via `remap_orphaned_for`'s bulk sweep rather than
    /// the lazy `get_or_new` path.
    #[tokio::test]
    async fn remap_orphaned_for_reattaches_state_by_external_ids() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let media = crate::integration_test::seed_movie(ctx).await;

        let mut state = UserMediaState::get_or_new(&ctx.db, &user, &media)
            .await
            .unwrap();
        state.favorite = true;
        state.play_count = 5;
        state
            .save(&ctx.db)
            .await
            .unwrap();

        db::Media::delete(&ctx.db, &media.id)
            .await
            .unwrap();

        let mut reimported = db::Media {
            id: Uuid::new_v4(),
            title: media
                .title
                .clone(),
            kind: media
                .kind
                .clone(),
            runtime: media.runtime,
            external_ids: media
                .external_ids
                .clone(),
            ..Default::default()
        };
        reimported
            .save(&ctx.db)
            .await
            .unwrap();

        UserMediaState::remap_orphaned_for(&ctx.db, std::slice::from_ref(&reimported))
            .await;

        let row: UserMediaState = sqlx::query_as(
            "SELECT * FROM user_media_state WHERE user_id = ? AND media_id = ?",
        )
        .bind(user.id)
        .bind(reimported.id)
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert!(row.favorite);
        assert_eq!(row.play_count, 5);
    }

    /// Season/Episode have no meaningful external id of their own — their
    /// reattachment identity is the *series'* external ids plus
    /// season/episode index (`Media::identity_raw`). This purges the whole
    /// series/season/episode tree and reimports it under entirely fresh
    /// uuid4s (same series external ids), and asserts episode state still
    /// reattaches — not just Movie/Series.
    #[tokio::test]
    async fn episode_state_reattaches_via_series_identity_after_purge() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let episode = crate::integration_test::seed_episode(ctx).await;
        let series_id = episode
            .grandparent_id
            .unwrap();
        let series = db::Media::get_by_id(&ctx.db, &series_id)
            .await
            .unwrap()
            .unwrap();

        let mut state = UserMediaState::get_or_new(&ctx.db, &user, &episode)
            .await
            .unwrap();
        state.favorite = true;
        state.play_count = 2;
        state
            .save(&ctx.db)
            .await
            .unwrap();

        // Purge the whole tree, child-first, as a library rescan would.
        db::Media::delete(&ctx.db, &episode.id)
            .await
            .unwrap();
        db::Media::delete(
            &ctx.db,
            &episode
                .parent_id
                .unwrap(),
        )
        .await
        .unwrap();
        db::Media::delete(&ctx.db, &series_id)
            .await
            .unwrap();

        // Reimport under entirely fresh uuid4s, same series external ids.
        let mut new_series = db::Media {
            id: Uuid::new_v4(),
            title: series
                .title
                .clone(),
            kind: db::MediaKind::Series,
            external_ids: series
                .external_ids
                .clone(),
            ..Default::default()
        };
        new_series
            .save(&ctx.db)
            .await
            .unwrap();
        let mut new_season = db::Media {
            id: Uuid::new_v4(),
            title: "Season 1".into(),
            kind: db::MediaKind::Season,
            parent_id: Some(new_series.id),
            grandparent_id: Some(new_series.id),
            idx: Some(1),
            ..Default::default()
        };
        new_season
            .save(&ctx.db)
            .await
            .unwrap();
        let new_episode = db::Media {
            id: Uuid::new_v4(),
            title: "The Target".into(),
            kind: db::MediaKind::Episode,
            parent_id: Some(new_season.id),
            grandparent_id: Some(new_series.id),
            idx: Some(1),
            parent_idx: Some(1),
            ..Default::default()
        };

        let reattached = UserMediaState::get_or_new(&ctx.db, &user, &new_episode)
            .await
            .unwrap();
        assert!(
            reattached.favorite,
            "favorite should survive the purge+reimport"
        );
        assert_eq!(reattached.play_count, 2);
        assert_eq!(reattached.media_id, new_episode.id);
    }

    /// A writer that only knows a *subset* of an item's external ids (e.g.
    /// `tasks::jellyfin_import`, which only ever sees Imdb/Tmdb/Tvdb) must
    /// still match a real row that carries more fields. `media_raw` used to
    /// be the full JSON of `MediaIdRaw`, so a real row with an extra field
    /// (here `custom_stremio_id`) serialized differently and silently never
    /// matched — `identity_key()` fixes this by reducing both sides to just
    /// the canonical id.
    #[tokio::test]
    async fn a_partial_identity_write_matches_a_fuller_real_row() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();

        // Simulates a jellyfin_import-style write: only imdb known, made
        // before the real media row exists (media_id is a throwaway guess).
        let partial_raw = db::MediaIdRaw {
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt0113277".to_string()).ok(),
                ..Default::default()
            },
            season: None,
            episode: None,
        };
        let pre_existing = UserMediaState {
            user_id: user.id,
            media_id: Uuid::new_v4(),
            media_raw: partial_raw.identity_key(),
            favorite: true,
            play_count: 4,
            ..Default::default()
        };
        pre_existing
            .save(&ctx.db)
            .await
            .unwrap();

        // The real row, resolved later, knows more: imdb plus a stremio id.
        let mut media = db::Media {
            id: Uuid::new_v4(),
            title: "Heat".into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt0113277".to_string()).ok(),
                custom_stremio_id: Some("tt0113277".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        media
            .save(&ctx.db)
            .await
            .unwrap();

        let found = UserMediaState::get_or_new(&ctx.db, &user, &media)
            .await
            .unwrap();
        assert!(
            found.favorite,
            "the partial-identity write should have been found despite the extra field"
        );
        assert_eq!(found.play_count, 4);
        assert_eq!(found.media_id, media.id);
    }

    /// A row already sitting at the exact `(user_id, media_id)` this call was
    /// made with — but with a stale/missing `media_raw` (legacy row, or
    /// written before backfill ran) — must never be replaced by a blank
    /// default just because the `media_raw` lookup missed. Regression: an
    /// earlier version of `get_or_new` fell straight to `Self::default()`
    /// here, and the caller's next `.save()` would upsert that over the
    /// existing row, silently clearing favorite/play_count/position.
    #[tokio::test]
    async fn a_legacy_row_with_no_media_raw_is_not_overwritten_by_a_blank_default() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let media = crate::integration_test::seed_movie(ctx).await;

        sqlx::query(
            "INSERT INTO user_media_state (user_id, media_id, media_raw, favorite, play_count) \
             VALUES (?, ?, NULL, 1, 7)",
        )
        .bind(user.id)
        .bind(media.id)
        .execute(&ctx.db)
        .await
        .unwrap();

        let found = UserMediaState::get_or_new(&ctx.db, &user, &media)
            .await
            .unwrap();
        assert!(
            found.favorite,
            "the legacy row must be found, not replaced by a blank default"
        );
        assert_eq!(found.play_count, 7);

        found
            .save(&ctx.db)
            .await
            .unwrap();
        let row: UserMediaState = sqlx::query_as(
            "SELECT * FROM user_media_state WHERE user_id = ? AND media_id = ?",
        )
        .bind(user.id)
        .bind(media.id)
        .fetch_one(&ctx.db)
        .await
        .unwrap();
        assert!(row.favorite, "save() must not have wiped it");
        assert_eq!(row.play_count, 7);
    }

    /// A title with no choice of its own follows the language chosen most
    /// recently, not the title played most recently: replaying an old title
    /// moves `last_played_at`, which is not a choice.
    #[tokio::test]
    async fn the_last_chosen_language_wins_over_the_last_played_title() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let movie = async |imdb: &str| {
            let mut movie = db::Media {
                title: imdb.to_string(),
                kind: db::MediaKind::Movie,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new(imdb.to_string()).ok(),
                    ..Default::default()
                },
                ..Default::default()
            };
            movie
                .save(&ctx.db)
                .await
                .unwrap();
            movie
        };
        let (a, b, c) = (
            movie("tt0000001").await,
            movie("tt0000002").await,
            movie("tt0000003").await,
        );
        let off = remux_sdks::remux::RememberedSubtitle::Off;
        UserMediaState::remember_languages(&ctx.db, &user, &a, Some("fr"), Some(&off))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        UserMediaState::remember_languages(&ctx.db, &user, &b, Some("en"), None)
            .await
            .unwrap();
        // Replaying `a` moves its play time past `b`'s.
        sqlx::query(
            "UPDATE user_media_state SET last_played_at = ? WHERE media_id = ?",
        )
        .bind(chrono::Utc::now().naive_utc() + chrono::Duration::minutes(1))
        .bind(a.id)
        .execute(&ctx.db)
        .await
        .unwrap();

        let for_c =
            UserMediaState::remembered_languages(&ctx.db, &user.id, &c.id).await;
        assert_eq!(
            for_c
                .audio
                .as_deref(),
            Some("en")
        );
        // Audio and subtitles look separately: only `a` ever chose subtitles.
        assert_eq!(for_c.subtitle, Some(off));
        // A title's own choice comes first.
        let for_a =
            UserMediaState::remembered_languages(&ctx.db, &user.id, &a.id).await;
        assert_eq!(
            for_a
                .audio
                .as_deref(),
            Some("fr")
        );
    }

    /// A row can already exist at the *target* id when `get_or_new` goes to
    /// move an identity-matched row there — e.g. the user watched the
    /// reimported item before this sweep ran. Regression: an earlier version
    /// blindly `UPDATE`d the old row's `media_id`, which either violates the
    /// `(user_id, media_id)` primary key (silently swallowed via `.ok()`) or,
    /// once returned and `save()`d, upserts the old row's data over the
    /// newer one — losing whichever side didn't win. Favourites/play counts
    /// must be unioned, not overwritten.
    #[tokio::test]
    async fn get_or_new_merges_instead_of_clobbering_on_id_collision() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let media = crate::integration_test::seed_movie(ctx).await;

        let old_time = chrono::Utc::now().naive_utc() - chrono::Duration::hours(2);
        let new_time = chrono::Utc::now().naive_utc();

        // The old row: identity-matched, richer progress, but stale timing.
        let raw = media.identity_raw(None);
        sqlx::query(
            "INSERT INTO user_media_state \
             (user_id, media_id, media_raw, favorite, play_count, last_played_at, \
              watchlist, ignored, watchlisted_at) \
             VALUES (?, ?, ?, 1, 5, ?, 1, 1, ?)",
        )
        .bind(user.id)
        .bind(media.id)
        .bind(raw.identity_key())
        .bind(old_time)
        .bind(old_time)
        .execute(&ctx.db)
        .await
        .unwrap();

        db::Media::delete(&ctx.db, &media.id)
            .await
            .unwrap();

        // Reimported under a fresh id — and the user already interacted
        // with it under the new id before any remap ran.
        let mut reimported = db::Media {
            id: Uuid::new_v4(),
            title: media
                .title
                .clone(),
            kind: media
                .kind
                .clone(),
            runtime: media.runtime,
            external_ids: media
                .external_ids
                .clone(),
            ..Default::default()
        };
        reimported
            .save(&ctx.db)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO user_media_state \
             (user_id, media_id, favorite, play_count, last_played_at) \
             VALUES (?, ?, 0, 2, ?)",
        )
        .bind(user.id)
        .bind(reimported.id)
        .bind(new_time)
        .execute(&ctx.db)
        .await
        .unwrap();

        let merged = UserMediaState::get_or_new(&ctx.db, &user, &reimported)
            .await
            .unwrap();
        assert!(
            merged.favorite,
            "favorite is monotonic — must survive from the old row"
        );
        assert_eq!(
            merged.play_count, 5,
            "play_count must take the max, not whichever side happened to win"
        );
        assert_eq!(merged.media_id, reimported.id);
        assert!(
            merged.watchlist && merged.ignored,
            "watchlist and ignored are monotonic too"
        );
        assert_eq!(
            merged.watchlisted_at,
            Some(old_time),
            "the watchlist keeps when the item was first added"
        );

        // No duplicate/orphaned row should remain at the old id, and the
        // merge must actually be persisted, not just returned in memory.
        let remaining: Vec<Uuid> = sqlx::query_scalar(
            "SELECT media_id FROM user_media_state WHERE user_id = ?",
        )
        .bind(user.id)
        .fetch_all(&ctx.db)
        .await
        .unwrap();
        assert_eq!(
            remaining,
            vec![reimported.id],
            "exactly one row should remain, at the new id"
        );
    }

    /// Same collision scenario as above, but through the bulk
    /// `remap_orphaned_for` sweep rather than the lazy `get_or_new` path.
    #[tokio::test]
    async fn remap_orphaned_for_merges_instead_of_clobbering_on_id_collision() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let media = crate::integration_test::seed_movie(ctx).await;

        let raw = media.identity_raw(None);
        sqlx::query(
            "INSERT INTO user_media_state \
             (user_id, media_id, media_raw, favorite, play_count) \
             VALUES (?, ?, ?, 0, 3)",
        )
        .bind(user.id)
        .bind(media.id)
        .bind(raw.identity_key())
        .execute(&ctx.db)
        .await
        .unwrap();

        db::Media::delete(&ctx.db, &media.id)
            .await
            .unwrap();

        let mut reimported = db::Media {
            id: Uuid::new_v4(),
            title: media
                .title
                .clone(),
            kind: media
                .kind
                .clone(),
            runtime: media.runtime,
            external_ids: media
                .external_ids
                .clone(),
            ..Default::default()
        };
        reimported
            .save(&ctx.db)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO user_media_state (user_id, media_id, favorite, play_count) \
             VALUES (?, ?, 1, 1)",
        )
        .bind(user.id)
        .bind(reimported.id)
        .execute(&ctx.db)
        .await
        .unwrap();

        UserMediaState::remap_orphaned_for(&ctx.db, std::slice::from_ref(&reimported))
            .await;

        let rows: Vec<UserMediaState> =
            sqlx::query_as("SELECT * FROM user_media_state WHERE user_id = ?")
                .bind(user.id)
                .fetch_all(&ctx.db)
                .await
                .unwrap();
        assert_eq!(rows.len(), 1, "the collision must resolve to one row");
        assert_eq!(rows[0].media_id, reimported.id);
        assert!(rows[0].favorite, "favorite from either side must survive");
        assert_eq!(rows[0].play_count, 3, "play_count must take the max");
    }

    /// A row orphaned by a purge (its `media_id` no longer resolves to any
    /// `media` row) written in the old full-JSON `media_raw` format must
    /// still be reattachable once the item is reimported. Regression: the
    /// backfill used to rebuild `media_raw` by re-deriving identity from the
    /// *current* `media` row (`Media::get_by_id`), which returns `None` for
    /// an orphaned row — silently skipping exactly the rows a purge leaves
    /// behind, and permanently stranding their watch state.
    #[tokio::test]
    async fn backfill_converts_orphaned_legacy_json_rows() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();

        let ext = db::ExternalIds {
            imdb: db::NonEmptyString::try_new("tt0113277".to_string()).ok(),
            ..Default::default()
        };
        let old_raw = db::MediaIdRaw {
            kind: db::MediaKind::Movie,
            external_ids: ext.clone(),
            season: None,
            episode: None,
        };
        // A media_id with no corresponding row in `media` at all — exactly
        // what's left after a purge — carrying the pre-Phase-4 full-JSON
        // media_raw format.
        let orphaned_media_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO user_media_state \
             (user_id, media_id, media_raw, favorite, play_count) \
             VALUES (?, ?, ?, 1, 9)",
        )
        .bind(user.id)
        .bind(orphaned_media_id)
        .bind(serde_json::to_string(&old_raw).unwrap())
        .execute(&ctx.db)
        .await
        .unwrap();

        db::backfill_user_media_raw(&ctx.db)
            .await
            .unwrap();

        let mut reimported = db::Media {
            id: Uuid::new_v4(),
            title: "Heat".into(),
            kind: db::MediaKind::Movie,
            external_ids: ext,
            ..Default::default()
        };
        reimported
            .save(&ctx.db)
            .await
            .unwrap();

        let reattached = UserMediaState::get_or_new(&ctx.db, &user, &reimported)
            .await
            .unwrap();
        assert!(
            reattached.favorite,
            "the orphaned legacy row should have been found via the backfilled identity"
        );
        assert_eq!(reattached.play_count, 9);
    }
}
