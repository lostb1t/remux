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

    /// Newest entries first, with the number of entries that match.
    pub async fn list(
        db: &SqlitePool,
        filter: &ActivityLogFilter,
        start_index: i64,
        limit: i64,
    ) -> Result<(Vec<Self>, i64)> {
        let mut count = sqlx::QueryBuilder::new("SELECT COUNT(*) FROM activity_log");
        filter.push_where(&mut count);
        let total: i64 = count
            .build_query_scalar()
            .fetch_one(db)
            .await?;

        let mut rows = sqlx::QueryBuilder::new("SELECT * FROM activity_log");
        filter.push_where(&mut rows);
        rows.push(" ORDER BY timestamp DESC, id LIMIT ")
            .push_bind(limit)
            .push(" OFFSET ")
            .push_bind(start_index);
        let rows = rows
            .build_query_as()
            .fetch_all(db)
            .await?;

        Ok((rows, total))
    }
}

/// Which entries to list. Empty fields filter nothing.
#[derive(Debug, Clone, Default)]
pub struct ActivityLogFilter {
    /// Part of the user, target, action, device, item or details.
    pub search_term: Option<String>,
    /// Part of the entry's type, as Jellyfin's `type`: `Playback` covers all
    /// playback entries.
    pub type_: Option<String>,
    /// Leaves out what `type_` with this value would list.
    pub exclude_type: Option<String>,
}

impl ActivityLogFilter {
    fn push_where(&self, qb: &mut sqlx::QueryBuilder<'_, sqlx::Sqlite>) {
        let pattern = |value: &Option<String>| {
            value
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(|v| format!("%{v}%"))
        };
        qb.push(" WHERE 1");
        if let Some(p) = pattern(&self.search_term) {
            qb.push(" AND (0");
            for column in [
                "user_name",
                "target_user_name",
                "action",
                "device_name",
                "item_name",
                "details",
            ] {
                qb.push(format!(" OR {column} LIKE "))
                    .push_bind(p.clone());
            }
            qb.push(")");
        }
        if let Some(p) = pattern(&self.type_) {
            qb.push(" AND action LIKE ")
                .push_bind(p);
        }
        if let Some(p) = pattern(&self.exclude_type) {
            qb.push(" AND action NOT LIKE ")
                .push_bind(p);
        }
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

        let (rows, total) =
            ActivityLog::list(&db, &ActivityLogFilter::default(), 0, 50)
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

        let (page1, total) =
            ActivityLog::list(&db, &ActivityLogFilter::default(), 0, 2)
                .await
                .unwrap();
        assert_eq!(total, 5);
        assert_eq!(page1.len(), 2);

        let (page2, _) = ActivityLog::list(&db, &ActivityLogFilter::default(), 2, 2)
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

        let (rows, _) = ActivityLog::list(&db, &ActivityLogFilter::default(), 0, 10)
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

    #[tokio::test]
    async fn filters_by_details_and_type() {
        let db = test_db().await;
        let uid = Uuid::new_v4();
        for (action, details) in [
            ("VideoPlayback", Some("Client: Wholphin\nIP: 10.0.0.7")),
            ("AudioPlaybackStopped", Some("Client: Finamp")),
            ("password_changed", None),
        ] {
            ActivityLog::insert(
                &db, &uid, "u", action, None, None, None, None, details, None,
            )
            .await
            .unwrap();
        }
        let term = |v: &str| Some(v.to_string());
        for (filter, expected) in [
            (
                ActivityLogFilter {
                    search_term: term("10.0.0.7"),
                    ..Default::default()
                },
                vec!["VideoPlayback"],
            ),
            (
                ActivityLogFilter {
                    type_: term("Playback"),
                    ..Default::default()
                },
                vec!["AudioPlaybackStopped", "VideoPlayback"],
            ),
            (
                ActivityLogFilter {
                    type_: term("Playback"),
                    search_term: term("finamp"),
                    ..Default::default()
                },
                vec!["AudioPlaybackStopped"],
            ),
            (
                ActivityLogFilter {
                    exclude_type: term("Playback"),
                    ..Default::default()
                },
                vec!["password_changed"],
            ),
        ] {
            let (rows, total) = ActivityLog::list(&db, &filter, 0, 10)
                .await
                .unwrap();
            let mut actions: Vec<_> = rows
                .iter()
                .map(|r| {
                    r.action
                        .as_str()
                })
                .collect();
            actions.sort();
            assert_eq!(actions, expected, "{filter:?}");
            assert_eq!(total, expected.len() as i64, "{filter:?}");
        }
    }
}
