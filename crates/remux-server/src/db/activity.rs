use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
#[serde(rename_all = "PascalCase")]
pub struct ActivityLog {
    pub id: String,
    pub timestamp: DateTime<Utc>,
    pub user_id: String,
    pub user_name: String,
    pub action: String,
    pub target_user_id: Option<String>,
    pub target_user_name: Option<String>,
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub details: Option<String>,
    /// The item a playback entry is about. The entry's label is built from
    /// these raw parts when it is read.
    pub item_id: Option<String>,
    pub item_name: Option<String>,
}

/// The item an entry is about, like the movie or episode that was played.
#[derive(Debug, Clone, Copy)]
pub struct ActivityItem<'a> {
    pub id: &'a Uuid,
    pub name: &'a str,
}

impl ActivityLog {
    pub async fn insert(
        db: &SqlitePool,
        user_id: &Uuid,
        user_name: &str,
        action: &str,
        target_user_id: Option<&Uuid>,
        target_user_name: Option<&str>,
        device_id: Option<&str>,
        device_name: Option<&str>,
        details: Option<&str>,
        item: Option<ActivityItem<'_>>,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO activity_log (id, user_id, user_name, action, target_user_id, target_user_name, device_id, device_name, details, item_id, item_name) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(user_id.to_string())
        .bind(user_name)
        .bind(action)
        .bind(target_user_id.map(|u| u.to_string()))
        .bind(target_user_name)
        .bind(device_id)
        .bind(device_name)
        .bind(details)
        .bind(item.map(|i| i.id.simple().to_string()))
        .bind(item.map(|i| i.name))
        .execute(db)
        .await?;
        Ok(())
    }

    /// Deletes entries older than `retention_days`. `0` keeps every entry,
    /// like the log file settings, instead of emptying the log.
    pub async fn rotate(db: &SqlitePool, retention_days: u32) -> Result<()> {
        if retention_days == 0 {
            return Ok(());
        }
        sqlx::query(
            "DELETE FROM activity_log WHERE timestamp < datetime('now', '-' || ? || ' days')",
        )
        .bind(retention_days)
        .execute(db)
        .await?;
        Ok(())
    }

    pub async fn list(
        db: &SqlitePool,
        start_index: i64,
        limit: i64,
        search_term: Option<&str>,
    ) -> Result<(Vec<Self>, i64)> {
        let pattern = search_term
            .filter(|s| !s.is_empty())
            .map(|t| format!("%{t}%"));

        let total: i64 = if let Some(ref p) = pattern {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM activity_log \
                 WHERE user_name LIKE ?1 OR target_user_name LIKE ?1 \
                 OR action LIKE ?1 OR device_name LIKE ?1 OR item_name LIKE ?1",
            )
            .bind(p)
            .fetch_one(db)
            .await?
        } else {
            sqlx::query_scalar("SELECT COUNT(*) FROM activity_log")
                .fetch_one(db)
                .await?
        };

        let rows = if let Some(ref p) = pattern {
            sqlx::query_as::<_, Self>(
                "SELECT * FROM activity_log \
                 WHERE user_name LIKE ?1 OR target_user_name LIKE ?1 \
                 OR action LIKE ?1 OR device_name LIKE ?1 OR item_name LIKE ?1 \
                 ORDER BY timestamp DESC, id LIMIT ?2 OFFSET ?3",
            )
            .bind(p)
            .bind(limit)
            .bind(start_index)
            .fetch_all(db)
            .await?
        } else {
            sqlx::query_as::<_, Self>(
                "SELECT * FROM activity_log ORDER BY timestamp DESC, id LIMIT ?1 OFFSET ?2",
            )
            .bind(limit)
            .bind(start_index)
            .fetch_all(db)
            .await?
        };

        Ok((rows, total))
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

    #[tokio::test]
    async fn insert_and_list() {
        let db = test_db().await;
        let uid = Uuid::new_v4();

        ActivityLog::insert(
            &db,
            &uid,
            "alice",
            "session_revoked",
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        ActivityLog::insert(
            &db,
            &uid,
            "alice",
            "password_changed",
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let (rows, total) = ActivityLog::list(&db, 0, 50, None)
            .await
            .unwrap();
        assert_eq!(total, 2);
        assert_eq!(rows.len(), 2);
        let actions: Vec<&str> = rows
            .iter()
            .map(|r| {
                r.action
                    .as_str()
            })
            .collect();
        assert!(actions.contains(&"session_revoked"));
        assert!(actions.contains(&"password_changed"));
    }

    #[tokio::test]
    async fn list_pagination() {
        let db = test_db().await;
        let uid = Uuid::new_v4();

        for i in 0..5 {
            ActivityLog::insert(
                &db,
                &uid,
                "alice",
                &format!("action_{i}"),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        }

        let (page1, total) = ActivityLog::list(&db, 0, 2, None)
            .await
            .unwrap();
        assert_eq!(total, 5);
        assert_eq!(page1.len(), 2);

        let (page2, _) = ActivityLog::list(&db, 2, 2, None)
            .await
            .unwrap();
        assert_eq!(page2.len(), 2);
    }

    #[tokio::test]
    async fn insert_with_target_fields() {
        let db = test_db().await;
        let actor = Uuid::new_v4();
        let target = Uuid::new_v4();

        ActivityLog::insert(
            &db,
            &actor,
            "admin",
            "session_revoked",
            Some(&target),
            Some("bob"),
            Some("dev-id"),
            Some("Bob's phone"),
            Some("forced"),
            None,
        )
        .await
        .unwrap();

        let (rows, _) = ActivityLog::list(&db, 0, 10, None)
            .await
            .unwrap();
        let row = &rows[0];
        assert_eq!(
            row.target_user_name
                .as_deref(),
            Some("bob")
        );
        assert_eq!(
            row.device_name
                .as_deref(),
            Some("Bob's phone")
        );
        assert_eq!(
            row.details
                .as_deref(),
            Some("forced")
        );
    }

    #[tokio::test]
    async fn rotate_keeps_everything_when_retention_is_zero() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let uid = Uuid::new_v4();
        ActivityLog::insert(db, &uid, "u", "old", None, None, None, None, None, None)
            .await
            .unwrap();
        sqlx::query("UPDATE activity_log SET timestamp = datetime('now', '-400 days')")
            .execute(db)
            .await
            .unwrap();
        let count = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM activity_log WHERE user_id = ?",
            )
            .bind(uid.to_string())
            .fetch_one(db)
            .await
            .unwrap()
        };

        ActivityLog::rotate(db, 0)
            .await
            .unwrap();
        assert_eq!(count().await, 1);
        ActivityLog::rotate(db, 90)
            .await
            .unwrap();
        assert_eq!(count().await, 0);
    }
}
