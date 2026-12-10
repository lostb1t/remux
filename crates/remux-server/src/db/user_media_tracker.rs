use anyhow::Result;
use chrono::{NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::addons::media_tracker::{
    MediaTrackerCredentials, MediaTrackerError, MediaTrackerEventKind,
};

/// One item an import found watched on a tracker, named the way the tracker
/// names it rather than by the local item it matched, so an item that fails
/// to match the library on some import is not taken for one un-watched there.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct TrackedItem {
    /// The tracker's own id for the movie or series, else its imdb, tmdb or
    /// tvdb id; plus season and episode for an episode.
    pub item: String,
    /// The ids it came with, to find the local item once it is gone.
    pub imdb: Option<String>,
    pub tmdb: Option<i64>,
    pub tvdb: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
}

impl TrackedItem {
    pub fn is_episode(&self) -> bool {
        self.episode
            .is_some()
    }
}

/// Health of one user's connection to a media tracker, as shown on their
/// connected services page.
pub use remux_sdks::remux::{MediaTrackerErrorKind, MediaTrackerStatus};

impl From<&MediaTrackerError> for MediaTrackerErrorKind {
    fn from(err: &MediaTrackerError) -> Self {
        if err.is_retryable() {
            Self::Retryable
        } else {
            Self::Permanent
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct UserMediaTracker {
    pub id: Uuid,
    pub addon_id: Uuid,
    pub user_id: Uuid,
    pub status: MediaTrackerStatus,
    #[sqlx(json)]
    #[serde(skip_serializing)]
    pub credentials: MediaTrackerCredentials,
    #[sqlx(json)]
    pub event_filters: Vec<MediaTrackerEventKind>,
    pub last_success_at: Option<NaiveDateTime>,
    pub last_error_at: Option<NaiveDateTime>,
    pub last_error: Option<String>,
    pub last_error_kind: Option<MediaTrackerErrorKind>,
    /// The provider's activity marker as of the last full import.
    pub activity_marker: Option<String>,
    /// When the history was last read in full.
    pub imported_at: Option<NaiveDateTime>,
    /// Un-play an item the tracker no longer has as watched, when an earlier
    /// import found it there. Off unless the user turns it on.
    pub mirror_unwatched: bool,
    /// Minutes to hold a finished watch before sending it, so a tracker some
    /// other app also reports to is told only what it does not have. 0 sends
    /// at once.
    pub defer_minutes: i64,
    /// With a deferred push, leave out finishes that look like an app syncing
    /// an offline watch. Off unless the user turns it on.
    pub skip_syncs: bool,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

const COLS: &str = "id, addon_id, user_id, status, credentials, event_filters, \
     last_success_at, last_error_at, last_error, last_error_kind, activity_marker, \
     imported_at, mirror_unwatched, defer_minutes, skip_syncs, created_at, updated_at";

impl UserMediaTracker {
    pub fn new(
        user_id: Uuid,
        addon_id: Uuid,
        credentials: MediaTrackerCredentials,
        event_filters: Vec<MediaTrackerEventKind>,
    ) -> Self {
        let now = Utc::now().naive_utc();
        Self {
            id: crate::common::get_uuid(),
            addon_id,
            user_id,
            status: MediaTrackerStatus::Connected,
            credentials,
            event_filters,
            last_success_at: None,
            last_error_at: None,
            last_error: None,
            last_error_kind: None,
            activity_marker: None,
            imported_at: None,
            mirror_unwatched: false,
            defer_minutes: 0,
            skip_syncs: false,
            created_at: now,
            updated_at: now,
        }
    }

    /// Whether this connection should receive `kind`.
    pub fn wants(&self, kind: MediaTrackerEventKind) -> bool {
        self.status == MediaTrackerStatus::Connected
            && self
                .event_filters
                .contains(&kind)
    }

    pub async fn get(db: &SqlitePool, id: Uuid) -> Result<Option<Self>> {
        Ok(sqlx::query_as::<_, Self>(&format!(
            "SELECT {COLS} FROM user_media_trackers WHERE id = ?1"
        ))
        .bind(id)
        .fetch_optional(db)
        .await?)
    }

    pub async fn get_for_user_and_addon(
        db: &SqlitePool,
        user_id: Uuid,
        addon_id: Uuid,
    ) -> Result<Option<Self>> {
        Ok(sqlx::query_as::<_, Self>(&format!(
            "SELECT {COLS} FROM user_media_trackers WHERE user_id = ?1 AND addon_id = ?2"
        ))
        .bind(user_id)
        .bind(addon_id)
        .fetch_optional(db)
        .await?)
    }

    pub async fn list_for_user(db: &SqlitePool, user_id: Uuid) -> Result<Vec<Self>> {
        Ok(sqlx::query_as::<_, Self>(&format!(
            "SELECT {COLS} FROM user_media_trackers WHERE user_id = ?1 \
             ORDER BY created_at ASC"
        ))
        .bind(user_id)
        .fetch_all(db)
        .await?)
    }

    pub async fn list_for_addon(db: &SqlitePool, addon_id: Uuid) -> Result<Vec<Self>> {
        Ok(sqlx::query_as::<_, Self>(&format!(
            "SELECT {COLS} FROM user_media_trackers WHERE addon_id = ?1 \
             ORDER BY created_at ASC"
        ))
        .bind(addon_id)
        .fetch_all(db)
        .await?)
    }

    /// Every working connection, across all users. A connection whose
    /// credentials were rejected waits for its user to reconnect instead.
    pub async fn list_connected(db: &SqlitePool) -> Result<Vec<Self>> {
        Ok(sqlx::query_as::<_, Self>(&format!(
            "SELECT {COLS} FROM user_media_trackers WHERE status = 'connected' \
             ORDER BY created_at ASC"
        ))
        .fetch_all(db)
        .await?)
    }

    /// Connections the import skips, by status: what an import that found
    /// nothing to do reports, so an admin can tell why.
    pub async fn count_not_connected(
        db: &SqlitePool,
    ) -> Result<Vec<(MediaTrackerStatus, i64)>> {
        Ok(sqlx::query_as::<_, (MediaTrackerStatus, i64)>(
            "SELECT status, COUNT(*) FROM user_media_trackers \
             WHERE status != 'connected' GROUP BY status ORDER BY status",
        )
        .fetch_all(db)
        .await?)
    }

    /// Every connection that wants `kind`, across all users. The dispatcher's
    /// fan-out query.
    pub async fn list_subscribed(
        db: &SqlitePool,
        addon_id: Uuid,
        kind: MediaTrackerEventKind,
    ) -> Result<Vec<Self>> {
        let rows = Self::list_for_addon(db, addon_id).await?;
        Ok(rows
            .into_iter()
            .filter(|r| r.wants(kind))
            .collect())
    }

    /// Insert, or replace the credentials and filters of an existing
    /// connection. Reconnecting keeps the row so its id stays stable for
    /// anything referencing it.
    pub async fn upsert(&self, db: &SqlitePool) -> Result<()> {
        let mut tx = db
            .begin()
            .await?;
        // A sign-in may be to another account: what the old one had watched
        // says nothing about the new one, so un-plays start from scratch.
        sqlx::query(
            "DELETE FROM user_media_tracker_imports WHERE tracker_id IN \
             (SELECT id FROM user_media_trackers WHERE addon_id = ?1 AND user_id = ?2)",
        )
        .bind(self.addon_id)
        .bind(self.user_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO user_media_trackers \
             (id, addon_id, user_id, status, credentials, event_filters, \
              last_success_at, last_error_at, last_error, last_error_kind, \
              created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
             ON CONFLICT(addon_id, user_id) DO UPDATE SET \
                 status = excluded.status, \
                 credentials = excluded.credentials, \
                 event_filters = excluded.event_filters, \
                 activity_marker = NULL, imported_at = NULL, \
                 updated_at = excluded.updated_at",
        )
        .bind(self.id)
        .bind(self.addon_id)
        .bind(self.user_id)
        .bind(self.status)
        .bind(sqlx::types::Json(&self.credentials))
        .bind(sqlx::types::Json(&self.event_filters))
        .bind(self.last_success_at)
        .bind(self.last_error_at)
        .bind(&self.last_error)
        .bind(self.last_error_kind)
        .bind(self.created_at)
        .bind(self.updated_at)
        .execute(&mut *tx)
        .await?;
        tx.commit()
            .await?;
        Ok(())
    }

    /// Replace the event filter without touching credentials, so changing what
    /// is synced never requires reconnecting.
    pub async fn set_event_filters(
        db: &SqlitePool,
        id: Uuid,
        filters: &[MediaTrackerEventKind],
    ) -> Result<()> {
        sqlx::query(
            "UPDATE user_media_trackers SET event_filters = ?2, updated_at = ?3 \
             WHERE id = ?1",
        )
        .bind(id)
        .bind(sqlx::types::Json(filters))
        .bind(Utc::now().naive_utc())
        .execute(db)
        .await?;
        Ok(())
    }

    pub async fn set_defer_minutes(
        db: &SqlitePool,
        id: Uuid,
        minutes: i64,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE user_media_trackers SET defer_minutes = ?2, updated_at = ?3 \
             WHERE id = ?1",
        )
        .bind(id)
        .bind(minutes)
        .bind(Utc::now().naive_utc())
        .execute(db)
        .await?;
        if minutes == 0 {
            // Nothing is held any more, so nothing should be sent late.
            sqlx::query(
                "DELETE FROM user_media_tracker_deferred WHERE tracker_id = ?1",
            )
            .bind(id)
            .execute(db)
            .await?;
        }
        Ok(())
    }

    pub async fn set_skip_syncs(db: &SqlitePool, id: Uuid, on: bool) -> Result<()> {
        sqlx::query(
            "UPDATE user_media_trackers SET skip_syncs = ?2, updated_at = ?3 WHERE id = ?1",
        )
        .bind(id)
        .bind(on)
        .bind(Utc::now().naive_utc())
        .execute(db)
        .await?;
        Ok(())
    }

    /// Turn mirroring of un-watched items on or off. Turning it off drops the
    /// record of what was imported, so turning it on again starts from the
    /// next import rather than from a stale list.
    pub async fn set_mirror_unwatched(
        db: &SqlitePool,
        id: Uuid,
        on: bool,
    ) -> Result<()> {
        let mut tx = db
            .begin()
            .await?;
        sqlx::query(
            "UPDATE user_media_trackers SET mirror_unwatched = ?2, updated_at = ?3 \
             WHERE id = ?1",
        )
        .bind(id)
        .bind(on)
        .bind(Utc::now().naive_utc())
        .execute(&mut *tx)
        .await?;
        if !on {
            sqlx::query("DELETE FROM user_media_tracker_imports WHERE tracker_id = ?1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit()
            .await?;
        Ok(())
    }

    /// What the last import found watched on the tracker.
    pub async fn imported_items(db: &SqlitePool, id: Uuid) -> Result<Vec<TrackedItem>> {
        Ok(sqlx::query_as(
            "SELECT item, imdb, tmdb, tvdb, season, episode \
             FROM user_media_tracker_imports WHERE tracker_id = ?1",
        )
        .bind(id)
        .fetch_all(db)
        .await?)
    }

    /// Replace the record of what the tracker has watched with `items`.
    pub async fn set_imported_items(
        db: &SqlitePool,
        id: Uuid,
        items: &[TrackedItem],
    ) -> Result<()> {
        let mut tx = db
            .begin()
            .await?;
        sqlx::query("DELETE FROM user_media_tracker_imports WHERE tracker_id = ?1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // 7 binds a row, well under SQLite's 32766.
        for chunk in items.chunks(500) {
            let mut q = sqlx::QueryBuilder::new(
                "INSERT OR IGNORE INTO user_media_tracker_imports \
                 (tracker_id, item, imdb, tmdb, tvdb, season, episode) ",
            );
            q.push_values(chunk, |mut row, item| {
                row.push_bind(id)
                    .push_bind(&item.item)
                    .push_bind(&item.imdb)
                    .push_bind(item.tmdb)
                    .push_bind(item.tvdb)
                    .push_bind(item.season)
                    .push_bind(item.episode);
            });
            q.build()
                .execute(&mut *tx)
                .await?;
        }
        tx.commit()
            .await?;
        Ok(())
    }

    /// Store refreshed credentials on an existing connection. An update by
    /// id, unlike [`Self::upsert`]: a connection deleted meanwhile stays
    /// deleted, and its status and filters are left as they are now.
    pub async fn set_credentials(
        db: &SqlitePool,
        id: Uuid,
        credentials: &MediaTrackerCredentials,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE user_media_trackers SET credentials = ?2, updated_at = ?3 \
             WHERE id = ?1",
        )
        .bind(id)
        .bind(sqlx::types::Json(credentials))
        .bind(Utc::now().naive_utc())
        .execute(db)
        .await?;
        Ok(())
    }

    /// Record a finished full import and the marker read before it.
    pub async fn set_imported(
        db: &SqlitePool,
        id: Uuid,
        activity_marker: Option<&str>,
        at: NaiveDateTime,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE user_media_trackers SET activity_marker = ?2, imported_at = ?3 \
             WHERE id = ?1",
        )
        .bind(id)
        .bind(activity_marker)
        .bind(at)
        .execute(db)
        .await?;
        Ok(())
    }

    pub async fn mark_success(db: &SqlitePool, id: Uuid) -> Result<()> {
        let now = Utc::now().naive_utc();
        sqlx::query(
            "UPDATE user_media_trackers \
             SET status = 'connected', last_success_at = ?2, \
                 last_error = NULL, last_error_at = NULL, last_error_kind = NULL, \
                 updated_at = ?2 \
             WHERE id = ?1",
        )
        .bind(id)
        .bind(now)
        .execute(db)
        .await?;
        Ok(())
    }

    /// A retryable failure leaves the status alone: the dispatcher will try
    /// again, and flipping to `error` would nag the user about a blip.
    pub async fn mark_failure(
        db: &SqlitePool,
        id: Uuid,
        err: &MediaTrackerError,
    ) -> Result<()> {
        let kind = MediaTrackerErrorKind::from(err);
        // `status` is about the connection, `last_error` is about the last
        // delivery. Only a rejected credential is the connection's fault, and
        // a status change stops every later event, so one item a provider
        // could not match must not cost the user the whole connection.
        let status = err
            .requires_reauth()
            .then_some(MediaTrackerStatus::AuthExpired);
        let now = Utc::now().naive_utc();
        sqlx::query(
            "UPDATE user_media_trackers \
             SET status = COALESCE(?2, status), last_error = ?3, \
                 last_error_at = ?4, last_error_kind = ?5, updated_at = ?4 \
             WHERE id = ?1",
        )
        .bind(id)
        .bind(status)
        .bind(err.to_string())
        .bind(now)
        .bind(kind)
        .execute(db)
        .await?;
        Ok(())
    }

    pub async fn delete(db: &SqlitePool, id: Uuid) -> Result<()> {
        sqlx::query("DELETE FROM user_media_trackers WHERE id = ?1")
            .bind(id)
            .execute(db)
            .await?;
        Ok(())
    }
}

/// A finished watch held back until `due_at`, to be sent to one connection
/// unless another app has reported it by then.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DeferredWatch {
    pub tracker_id: Uuid,
    pub media_id: Uuid,
    pub happened_at: NaiveDateTime,
    pub due_at: NaiveDateTime,
    /// `None` for a finished watch; else where playback stopped.
    pub position_ticks: Option<i64>,
    pub attempts: i64,
}

impl DeferredWatch {
    /// Holds a watch, replacing one already held for the same item. A resume
    /// point (`position_ticks`) never replaces a finished watch.
    pub async fn hold(
        db: &SqlitePool,
        tracker_id: Uuid,
        media_id: Uuid,
        happened_at: NaiveDateTime,
        due_at: NaiveDateTime,
        position_ticks: Option<i64>,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO user_media_tracker_deferred \
             (tracker_id, media_id, happened_at, due_at, position_ticks, attempts) \
             VALUES (?1, ?2, ?3, ?4, ?5, 0) \
             ON CONFLICT (tracker_id, media_id) DO UPDATE SET \
             happened_at = excluded.happened_at, due_at = excluded.due_at, \
             position_ticks = excluded.position_ticks, attempts = 0 \
             WHERE excluded.position_ticks IS NULL \
             OR user_media_tracker_deferred.position_ticks IS NOT NULL",
        )
        .bind(tracker_id)
        .bind(media_id)
        .bind(happened_at)
        .bind(due_at)
        .bind(position_ticks)
        .execute(db)
        .await?;
        Ok(())
    }

    /// When the earliest held watch falls due.
    pub async fn next_due(db: &SqlitePool) -> Result<Option<NaiveDateTime>> {
        Ok(sqlx::query_scalar::<_, Option<NaiveDateTime>>(
            "SELECT MIN(due_at) FROM user_media_tracker_deferred",
        )
        .fetch_one(db)
        .await?)
    }

    pub async fn due(db: &SqlitePool, now: NaiveDateTime) -> Result<Vec<Self>> {
        Ok(sqlx::query_as::<_, Self>(
            "SELECT tracker_id, media_id, happened_at, due_at, position_ticks, attempts \
             FROM user_media_tracker_deferred WHERE due_at <= ?1 ORDER BY due_at ASC",
        )
        .bind(now)
        .fetch_all(db)
        .await?)
    }

    pub async fn retry_at(
        db: &SqlitePool,
        tracker_id: Uuid,
        media_id: Uuid,
        due_at: NaiveDateTime,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE user_media_tracker_deferred SET due_at = ?3, attempts = attempts + 1 \
             WHERE tracker_id = ?1 AND media_id = ?2",
        )
        .bind(tracker_id)
        .bind(media_id)
        .bind(due_at)
        .execute(db)
        .await?;
        Ok(())
    }

    pub async fn release(
        db: &SqlitePool,
        tracker_id: Uuid,
        media_id: Uuid,
    ) -> Result<()> {
        sqlx::query(
            "DELETE FROM user_media_tracker_deferred \
             WHERE tracker_id = ?1 AND media_id = ?2",
        )
        .bind(tracker_id)
        .bind(media_id)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Drops what is held for an item one user has since un-marked.
    pub async fn cancel_for_user(
        db: &SqlitePool,
        user_id: Uuid,
        media_id: Uuid,
    ) -> Result<()> {
        sqlx::query(
            "DELETE FROM user_media_tracker_deferred WHERE media_id = ?2 AND tracker_id IN \
             (SELECT id FROM user_media_trackers WHERE user_id = ?1)",
        )
        .bind(user_id)
        .bind(media_id)
        .execute(db)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integration_test::new_test_server;

    async fn seed_addon(db: &SqlitePool) -> Uuid {
        let id = crate::common::get_uuid();
        sqlx::query(
            "INSERT INTO addons (id, name, preset, resources, types, enabled, \
             priority, created_at, updated_at, system, is_default) \
             VALUES (?1, 'yamtrack', '{\"kind\":\"yamtrack\",\"config\":{}}', \
             '[]', '[]', 1, 0, datetime('now'), datetime('now'), 0, 1)",
        )
        .bind(id)
        .execute(db)
        .await
        .unwrap();
        id
    }

    async fn seed_user(db: &SqlitePool, name: &str) -> Uuid {
        let mut user =
            crate::db::User::new_with_password(String::new(), name.into(), "pw", None)
                .unwrap();
        user.save(db)
            .await
            .unwrap();
        user.id
    }

    fn creds(token: &str) -> MediaTrackerCredentials {
        MediaTrackerCredentials::new(serde_json::json!({ "token": token }))
    }

    #[tokio::test]
    async fn round_trips_through_the_database() {
        let (_srv, guard) = new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let addon = seed_addon(db).await;
        let user = seed_user(db, "alice").await;

        let row = UserMediaTracker::new(
            user,
            addon,
            creds("abc"),
            vec![MediaTrackerEventKind::PlaybackStop],
        );
        row.upsert(db)
            .await
            .unwrap();

        let got = UserMediaTracker::get_for_user_and_addon(db, user, addon)
            .await
            .unwrap()
            .expect("row should exist");
        assert_eq!(got.id, row.id);
        assert_eq!(got.status, MediaTrackerStatus::Connected);
        assert_eq!(
            got.credentials
                .get_str("token"),
            Some("abc")
        );
        assert_eq!(got.event_filters, vec![MediaTrackerEventKind::PlaybackStop]);
    }

    #[tokio::test]
    async fn reconnecting_replaces_credentials_and_keeps_the_row_id() {
        let (_srv, guard) = new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let addon = seed_addon(db).await;
        let user = seed_user(db, "alice").await;

        let first = UserMediaTracker::new(user, addon, creds("old"), vec![]);
        first
            .upsert(db)
            .await
            .unwrap();

        let second = UserMediaTracker::new(
            user,
            addon,
            creds("new"),
            vec![MediaTrackerEventKind::MarkPlayed],
        );
        second
            .upsert(db)
            .await
            .unwrap();

        let rows = UserMediaTracker::list_for_user(db, user)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "the unique constraint should collapse these");
        assert_eq!(
            rows[0].id, first.id,
            "the original id must survive a reconnect"
        );
        assert_eq!(
            rows[0]
                .credentials
                .get_str("token"),
            Some("new")
        );
    }

    #[tokio::test]
    async fn users_do_not_see_each_others_connections() {
        let (_srv, guard) = new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let addon = seed_addon(db).await;
        let alice = seed_user(db, "alice").await;
        let bob = seed_user(db, "bob").await;

        UserMediaTracker::new(alice, addon, creds("a"), vec![])
            .upsert(db)
            .await
            .unwrap();
        UserMediaTracker::new(bob, addon, creds("b"), vec![])
            .upsert(db)
            .await
            .unwrap();

        let for_alice = UserMediaTracker::list_for_user(db, alice)
            .await
            .unwrap();
        assert_eq!(for_alice.len(), 1);
        assert_eq!(
            for_alice[0]
                .credentials
                .get_str("token"),
            Some("a")
        );
        assert_eq!(
            UserMediaTracker::list_for_addon(db, addon)
                .await
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn only_connected_rows_matching_the_filter_are_dispatched_to() {
        let (_srv, guard) = new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let addon = seed_addon(db).await;
        let subscribed = seed_user(db, "subscribed").await;
        let unsubscribed = seed_user(db, "unsubscribed").await;
        let broken = seed_user(db, "broken").await;

        UserMediaTracker::new(
            subscribed,
            addon,
            creds("a"),
            vec![MediaTrackerEventKind::PlaybackStop],
        )
        .upsert(db)
        .await
        .unwrap();
        UserMediaTracker::new(
            unsubscribed,
            addon,
            creds("b"),
            vec![MediaTrackerEventKind::MarkPlayed],
        )
        .upsert(db)
        .await
        .unwrap();
        let broken_row = UserMediaTracker::new(
            broken,
            addon,
            creds("c"),
            vec![MediaTrackerEventKind::PlaybackStop],
        );
        broken_row
            .upsert(db)
            .await
            .unwrap();
        UserMediaTracker::mark_failure(
            db,
            broken_row.id,
            &MediaTrackerError::reauth("401"),
        )
        .await
        .unwrap();

        let got = UserMediaTracker::list_subscribed(
            db,
            addon,
            MediaTrackerEventKind::PlaybackStop,
        )
        .await
        .unwrap();
        assert_eq!(
            got.len(),
            1,
            "auth_expired and unsubscribed must be skipped"
        );
        assert_eq!(got[0].user_id, subscribed);
    }

    #[tokio::test]
    async fn a_retryable_failure_does_not_disconnect_the_user() {
        let (_srv, guard) = new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let addon = seed_addon(db).await;
        let user = seed_user(db, "alice").await;
        let row = UserMediaTracker::new(
            user,
            addon,
            creds("a"),
            vec![MediaTrackerEventKind::PlaybackStop],
        );
        row.upsert(db)
            .await
            .unwrap();

        UserMediaTracker::mark_failure(
            db,
            row.id,
            &MediaTrackerError::retryable("503"),
        )
        .await
        .unwrap();

        let got = UserMediaTracker::get(db, row.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            got.status,
            MediaTrackerStatus::Connected,
            "a blip must not nag the user"
        );
        assert_eq!(got.last_error_kind, Some(MediaTrackerErrorKind::Retryable));
        assert!(
            got.wants(MediaTrackerEventKind::PlaybackStop),
            "still dispatched to while retrying"
        );
    }

    #[tokio::test]
    async fn a_permanent_failure_distinguishes_bad_credentials_from_everything_else() {
        let (_srv, guard) = new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let addon = seed_addon(db).await;
        let alice = seed_user(db, "alice").await;
        let bob = seed_user(db, "bob").await;

        let auth = UserMediaTracker::new(alice, addon, creds("a"), vec![]);
        auth.upsert(db)
            .await
            .unwrap();
        UserMediaTracker::mark_failure(db, auth.id, &MediaTrackerError::reauth("401"))
            .await
            .unwrap();

        let other = UserMediaTracker::new(bob, addon, creds("b"), vec![]);
        other
            .upsert(db)
            .await
            .unwrap();
        UserMediaTracker::mark_failure(
            db,
            other.id,
            &MediaTrackerError::permanent("400"),
        )
        .await
        .unwrap();

        assert_eq!(
            UserMediaTracker::get(db, auth.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            MediaTrackerStatus::AuthExpired
        );
        let other = UserMediaTracker::get(db, other.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            other.status,
            MediaTrackerStatus::Connected,
            "one undeliverable item is not a broken connection"
        );
        assert_eq!(
            other.last_error,
            Some("400".to_string()),
            "it is still the last thing that went wrong"
        );
    }

    #[tokio::test]
    async fn success_clears_a_previous_error() {
        let (_srv, guard) = new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let addon = seed_addon(db).await;
        let user = seed_user(db, "alice").await;
        let row = UserMediaTracker::new(user, addon, creds("a"), vec![]);
        row.upsert(db)
            .await
            .unwrap();

        UserMediaTracker::mark_failure(db, row.id, &MediaTrackerError::reauth("401"))
            .await
            .unwrap();
        UserMediaTracker::mark_success(db, row.id)
            .await
            .unwrap();

        let got = UserMediaTracker::get(db, row.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.status, MediaTrackerStatus::Connected);
        assert!(
            got.last_error
                .is_none()
        );
        assert!(
            got.last_error_kind
                .is_none()
        );
        assert!(
            got.last_success_at
                .is_some()
        );
    }

    #[tokio::test]
    async fn filters_change_without_touching_credentials() {
        let (_srv, guard) = new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let addon = seed_addon(db).await;
        let user = seed_user(db, "alice").await;
        let row = UserMediaTracker::new(
            user,
            addon,
            creds("secret"),
            vec![MediaTrackerEventKind::PlaybackStop],
        );
        row.upsert(db)
            .await
            .unwrap();

        UserMediaTracker::set_event_filters(
            db,
            row.id,
            &[
                MediaTrackerEventKind::MarkPlayed,
                MediaTrackerEventKind::MarkFavorite,
            ],
        )
        .await
        .unwrap();

        let got = UserMediaTracker::get(db, row.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            got.event_filters,
            vec![
                MediaTrackerEventKind::MarkPlayed,
                MediaTrackerEventKind::MarkFavorite
            ]
        );
        assert_eq!(
            got.credentials
                .get_str("token"),
            Some("secret"),
            "changing filters must not require reconnecting"
        );
    }

    #[tokio::test]
    async fn deleting_a_user_takes_their_connections_with_them() {
        let (_srv, guard) = new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let addon = seed_addon(db).await;
        let user = seed_user(db, "alice").await;
        UserMediaTracker::new(user, addon, creds("a"), vec![])
            .upsert(db)
            .await
            .unwrap();

        crate::db::User::delete(db, &user)
            .await
            .unwrap();

        assert!(
            UserMediaTracker::list_for_user(db, user)
                .await
                .unwrap()
                .is_empty(),
            "credentials must not outlive the account"
        );
    }

    #[tokio::test]
    async fn credentials_are_never_serialised_outward() {
        // The API returns this struct; the blob must not ride along.
        let row = UserMediaTracker::new(
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            creds("super-secret"),
            vec![],
        );
        let json = serde_json::to_string(&row).unwrap();
        assert!(
            !json.contains("super-secret"),
            "credentials leaked into the wire format: {json}"
        );
    }

    #[tokio::test]
    async fn set_credentials_only_updates_a_connection_that_still_exists() {
        let (_srv, guard) = new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let addon = seed_addon(db).await;
        let user = seed_user(db, "alice").await;
        let row = UserMediaTracker::new(
            user,
            addon,
            creds("abc"),
            vec![MediaTrackerEventKind::PlaybackStop],
        );
        row.upsert(db)
            .await
            .unwrap();
        UserMediaTracker::set_event_filters(db, row.id, &[])
            .await
            .unwrap();

        UserMediaTracker::set_credentials(db, row.id, &creds("def"))
            .await
            .unwrap();

        let got = UserMediaTracker::get(db, row.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            got.credentials
                .get_str("token"),
            Some("def")
        );
        // A filter change made meanwhile is kept; upserting the older
        // snapshot would have put the filter back.
        assert!(
            got.event_filters
                .is_empty()
        );

        UserMediaTracker::delete(db, row.id)
            .await
            .unwrap();
        UserMediaTracker::set_credentials(db, row.id, &creds("ghi"))
            .await
            .unwrap();
        assert!(
            UserMediaTracker::get(db, row.id)
                .await
                .unwrap()
                .is_none()
        );
    }
}
