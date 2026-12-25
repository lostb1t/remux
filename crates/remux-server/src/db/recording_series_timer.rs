use anyhow::Result;
use chrono::{Duration, NaiveDateTime, NaiveTime, Utc};
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use super::{Media, MediaKind, RecordingStatus, RecordingTimer, User};
use crate::common::get_uuid;

/// How far a showing may start from the time a series timer keeps to, as in
/// Jellyfin.
const SAME_TIME: Duration = Duration::minutes(10);

/// Records every showing of a programme, found in the guide by its title.
#[derive(Debug, Clone, default2::Default, sqlx::FromRow)]
pub struct RecordingSeriesTimer {
    #[default(get_uuid())]
    pub id: Uuid,
    pub user_id: Option<Uuid>,
    pub title: String,
    pub description: Option<String>,
    pub image_url: Option<String>,
    pub channel_id: Uuid,
    pub channel_name: String,
    pub iptv_source_id: Option<String>,
    /// The showing it was made from, UTC.
    #[default(Utc::now().naive_utc())]
    pub start_at: NaiveDateTime,
    #[default(Utc::now().naive_utc())]
    pub end_at: NaiveDateTime,
    #[default(true)]
    pub record_any_time: bool,
    pub record_any_channel: bool,
    #[default(true)]
    pub record_new_only: bool,
    /// Skips an episode that is recorded already. Jellyfin looks for it in the
    /// library, but ours also lists episodes nobody has a file of.
    pub skip_episodes_in_library: bool,
    /// How many recordings to keep; 0 keeps all.
    pub keep_up_to: i64,
    pub pre_padding_secs: i64,
    pub post_padding_secs: i64,
    #[default(Utc::now().naive_utc())]
    pub created_at: NaiveDateTime,
}

/// The time of day where the server is. A showing at 20:00 stays at 20:00 when
/// the clocks change, which moves it an hour in UTC.
fn local_time(at: NaiveDateTime) -> NaiveTime {
    at.and_utc()
        .with_timezone(&chrono::Local)
        .time()
}

/// Whether two times of day are less than [`SAME_TIME`] apart, also around
/// midnight.
fn same_time_of_day(a: NaiveTime, b: NaiveTime) -> bool {
    let apart = (a - b).abs();
    apart.min(Duration::days(1) - apart) < SAME_TIME
}

impl RecordingSeriesTimer {
    pub async fn save(&self, db: &SqlitePool) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO recording_series_timers (
                id, user_id, title, description, image_url, channel_id,
                channel_name, iptv_source_id, start_at, end_at, record_any_time,
                record_any_channel, record_new_only, skip_episodes_in_library,
                keep_up_to, pre_padding_secs, post_padding_secs, created_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14,
                    $15, $16, $17, $18)
            ON CONFLICT (id) DO UPDATE SET
                channel_id               = excluded.channel_id,
                record_any_time          = excluded.record_any_time,
                record_any_channel       = excluded.record_any_channel,
                record_new_only          = excluded.record_new_only,
                skip_episodes_in_library = excluded.skip_episodes_in_library,
                keep_up_to               = excluded.keep_up_to,
                pre_padding_secs         = excluded.pre_padding_secs,
                post_padding_secs        = excluded.post_padding_secs
            "#,
        )
        .bind(self.id)
        .bind(self.user_id)
        .bind(&self.title)
        .bind(&self.description)
        .bind(&self.image_url)
        .bind(self.channel_id)
        .bind(&self.channel_name)
        .bind(&self.iptv_source_id)
        .bind(self.start_at)
        .bind(self.end_at)
        .bind(self.record_any_time)
        .bind(self.record_any_channel)
        .bind(self.record_new_only)
        .bind(self.skip_episodes_in_library)
        .bind(self.keep_up_to)
        .bind(self.pre_padding_secs)
        .bind(self.post_padding_secs)
        .bind(self.created_at)
        .execute(db)
        .await?;
        Ok(())
    }

    pub async fn all(db: &SqlitePool) -> Result<Vec<Self>> {
        Ok(sqlx::query_as::<_, Self>(
            "SELECT * FROM recording_series_timers ORDER BY title COLLATE NOCASE",
        )
        .fetch_all(db)
        .await?)
    }

    pub async fn get_by_id(db: &SqlitePool, id: Uuid) -> Result<Option<Self>> {
        Ok(sqlx::query_as::<_, Self>(
            "SELECT * FROM recording_series_timers WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(db)
        .await?)
    }

    pub async fn delete(db: &SqlitePool, id: Uuid) -> Result<bool> {
        let result = sqlx::query("DELETE FROM recording_series_timers WHERE id = ?")
            .bind(id)
            .execute(db)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// The channel it is for, also after its source was imported again under
    /// other ids.
    async fn current_channel(&self, db: &SqlitePool) -> Result<Option<Uuid>> {
        let probe = RecordingTimer {
            channel_id: self.channel_id,
            channel_name: self
                .channel_name
                .clone(),
            iptv_source_id: self
                .iptv_source_id
                .clone(),
            ..Default::default()
        };
        Ok(probe
            .channel(db)
            .await?
            .map(|c| c.id))
    }

    /// Brings the planned recordings of every series timer in line with the
    /// guide. Returns whether any changed.
    pub async fn plan_all(db: &SqlitePool) -> Result<bool> {
        let mut changed = false;
        for series in Self::all(db).await? {
            changed |= series
                .plan(db)
                .await?;
        }
        Ok(changed)
    }

    /// Plans the showings the guide has, drops planned ones it no longer wants,
    /// and gives the rest its padding. A showing the user cancelled stays so.
    pub async fn plan(&self, db: &SqlitePool) -> Result<bool> {
        let wanted = self
            .wanted_showings(db)
            .await?;
        let mut existing: HashMap<Uuid, RecordingTimer> =
            sqlx::query_as::<_, RecordingTimer>(
                "SELECT * FROM recording_timers WHERE program_id IS NOT NULL \
             AND (series_timer_id = ? OR status IN ('new', 'in_progress'))",
            )
            .bind(self.id)
            .fetch_all(db)
            .await?
            .into_iter()
            .filter_map(|t| Some((t.program_id?, t)))
            .collect();

        let mut changed = false;
        for (program, channel) in &wanted {
            match existing.remove(&program.id) {
                Some(timer) => {
                    if timer.status != RecordingStatus::New {
                        continue;
                    }
                    // Only what differs, and only if it hasn't started since.
                    let result = if timer.series_timer_id == Some(self.id) {
                        if timer.pre_padding_secs == self.pre_padding_secs
                            && timer.post_padding_secs == self.post_padding_secs
                        {
                            continue;
                        }
                        sqlx::query(
                            "UPDATE recording_timers \
                             SET pre_padding_secs = ?, post_padding_secs = ? \
                             WHERE id = ? AND status = 'new'",
                        )
                        .bind(self.pre_padding_secs)
                        .bind(self.post_padding_secs)
                        .bind(timer.id)
                        .execute(db)
                        .await?
                    } else {
                        // One the user planned by hand becomes part of the series.
                        sqlx::query(
                            "UPDATE recording_timers SET series_timer_id = ? \
                             WHERE id = ? AND status = 'new' \
                             AND series_timer_id IS NULL",
                        )
                        .bind(self.id)
                        .bind(timer.id)
                        .execute(db)
                        .await?
                    };
                    changed |= result.rows_affected() > 0;
                }
                None => {
                    let mut timer = RecordingTimer {
                        user_id: self.user_id,
                        series_timer_id: Some(self.id),
                        channel_id: channel.id,
                        channel_name: channel
                            .title
                            .clone(),
                        iptv_source_id: channel
                            .external_ids
                            .iptv_source_id
                            .clone(),
                        pre_padding_secs: self.pre_padding_secs,
                        post_padding_secs: self.post_padding_secs,
                        ..Default::default()
                    };
                    timer.copy_program(program);
                    changed |= timer
                        .insert(db)
                        .await?;
                }
            }
        }

        // What is left was planned before and is not wanted now.
        for timer in existing.into_values() {
            if timer.series_timer_id != Some(self.id)
                || timer.status != RecordingStatus::New
                || !Self::guide_covers(db, &timer).await?
            {
                continue;
            }
            changed |= RecordingTimer::delete_planned(db, timer.id).await?;
        }
        Ok(changed)
    }

    /// Whether the guide says what is on when `timer` starts. If it doesn't,
    /// the guide is what is missing, not the showing.
    async fn guide_covers(db: &SqlitePool, timer: &RecordingTimer) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM media WHERE kind = 'tv_program' \
             AND parent_id = ? AND live_start <= ? AND live_end > ?)",
        )
        .bind(timer.channel_id)
        .bind(timer.start_at)
        .bind(timer.start_at)
        .fetch_one(db)
        .await?)
    }

    /// The showings in the guide to record, soonest first, each with its
    /// channel.
    async fn wanted_showings(&self, db: &SqlitePool) -> Result<Vec<(Media, Media)>> {
        let channel_id = self
            .current_channel(db)
            .await?;
        if channel_id.is_none() && !self.record_any_channel {
            return Ok(Vec::new());
        }
        let mut qb = sqlx::QueryBuilder::new(
            "SELECT * FROM media WHERE kind = 'tv_program' AND title = ",
        );
        qb.push_bind(&self.title);
        qb.push(" AND live_end > ");
        qb.push_bind(Utc::now().naive_utc());
        if self.record_any_channel {
            qb.push(
                " AND parent_id IN (SELECT id FROM media \
                 WHERE kind = 'tv_channel' AND enabled = TRUE)",
            );
        } else {
            qb.push(" AND parent_id = ");
            qb.push_bind(channel_id);
        }
        if self.record_new_only {
            qb.push(
                " AND NOT EXISTS (SELECT 1 FROM media_tags t \
                 WHERE t.media_id = media.id AND t.tag = 'Repeat')",
            );
        }
        qb.push(" ORDER BY live_start");
        let mut programs: Vec<Media> = qb
            .build_query_as()
            .fetch_all(db)
            .await?;
        if !self.record_any_time {
            let time = local_time(self.start_at);
            programs.retain(|p| {
                p.live_start
                    .is_some_and(|at| same_time_of_day(local_time(at), time))
            });
        }
        let channels = self
            .visible_channels(db, &programs)
            .await?;
        programs.retain(|p| {
            p.parent_id
                .is_some_and(|id| channels.contains_key(&id))
        });
        if self.skip_episodes_in_library {
            let mut seen = self
                .recorded_episodes(db)
                .await?;
            // Also of two showings of an episode, only the first.
            programs.retain(|p| match (p.parent_idx, p.idx) {
                (Some(season), Some(episode)) => seen.insert((season, episode)),
                _ => true,
            });
        }
        let mut wanted = Vec::with_capacity(programs.len());
        for program in programs {
            let channel = program
                .parent_id
                .and_then(|id| channels.get(&id))
                .cloned();
            // Again by id, which also loads its images.
            if let (Some(program), Some(channel)) =
                (Media::get_by_id(db, &program.id).await?, channel)
            {
                wanted.push((program, channel));
            }
        }
        Ok(wanted)
    }

    /// The channels of `programs` the user who made this may see.
    async fn visible_channels(
        &self,
        db: &SqlitePool,
        programs: &[Media],
    ) -> Result<HashMap<Uuid, Media>> {
        let ids: HashSet<Uuid> = programs
            .iter()
            .filter_map(|p| p.parent_id)
            .collect();
        let mut channels = Vec::with_capacity(ids.len());
        for id in ids {
            channels.extend(
                Media::get_by_id(db, &id)
                    .await?
                    .filter(|c| c.kind == MediaKind::TvChannel),
            );
        }
        if let Some(user_id) = self.user_id
            && let Some(user) = User::get_by_id(db, &user_id).await?
        {
            let hidden = Media::hidden_by_policy(db, &user, &channels).await?;
            channels.retain(|c| !hidden.contains(&c.id));
        }
        Ok(channels
            .into_iter()
            .map(|c| (c.id, c))
            .collect())
    }

    /// The episodes of this programme that were recorded and are still there.
    async fn recorded_episodes(&self, db: &SqlitePool) -> Result<HashSet<(i64, i64)>> {
        Ok(sqlx::query_as::<_, (i64, i64)>(
            "SELECT season, episode FROM recording_timers t \
             WHERE title = ? AND status = 'completed' \
             AND season IS NOT NULL AND episode IS NOT NULL \
             AND EXISTS (SELECT 1 FROM media WHERE id = t.id)",
        )
        .bind(&self.title)
        .fetch_all(db)
        .await?
        .into_iter()
        .collect())
    }

    /// The finished recordings past the number to keep, oldest first.
    pub async fn surplus(&self, db: &SqlitePool) -> Result<Vec<Uuid>> {
        if self.keep_up_to <= 0 {
            return Ok(Vec::new());
        }
        let mut ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM recording_timers t \
             WHERE series_timer_id = ? AND status = 'completed' \
             AND EXISTS (SELECT 1 FROM media WHERE id = t.id) \
             ORDER BY end_at DESC LIMIT -1 OFFSET ?",
        )
        .bind(self.id)
        .bind(self.keep_up_to)
        .fetch_all(db)
        .await?;
        ids.reverse();
        Ok(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Guide {
        db: SqlitePool,
        channel: Media,
        now: NaiveDateTime,
        _guard: crate::integration_test::TestGuard,
    }

    impl Guide {
        async fn new() -> Self {
            let (_s, guard) = crate::integration_test::new_test_server()
                .await
                .unwrap();
            let db = guard
                .0
                .db
                .clone();
            let channel = Self::channel(&db, "One").await;
            Self {
                db,
                channel,
                now: chrono::DateTime::from_timestamp(Utc::now().timestamp(), 0)
                    .unwrap()
                    .naive_utc(),
                _guard: guard,
            }
        }

        async fn channel(db: &SqlitePool, title: &str) -> Media {
            let mut channel = Media {
                title: title.into(),
                kind: MediaKind::TvChannel,
                ..Default::default()
            };
            channel
                .save(db)
                .await
                .unwrap();
            channel
        }

        /// "News" on `channel`, starting `hours` from now.
        async fn news(
            &self,
            channel: &Media,
            hours: i64,
            episode: Option<(i64, i64)>,
        ) -> Media {
            let start = self.now + Duration::hours(hours);
            let mut program = Media {
                title: "News".into(),
                kind: MediaKind::TvProgram,
                parent_id: Some(channel.id),
                live_start: Some(start),
                live_end: Some(start + Duration::minutes(30)),
                parent_idx: episode.map(|(s, _)| s),
                idx: episode.map(|(_, e)| e),
                ..Default::default()
            };
            program
                .save(&self.db)
                .await
                .unwrap();
            program
        }

        fn series(&self) -> RecordingSeriesTimer {
            RecordingSeriesTimer {
                title: "News".into(),
                channel_id: self
                    .channel
                    .id,
                channel_name: "One".into(),
                start_at: self.now + Duration::hours(1),
                ..Default::default()
            }
        }

        async fn planned(&self) -> Vec<Uuid> {
            RecordingTimer::active(&self.db)
                .await
                .unwrap()
                .into_iter()
                .filter_map(|t| t.program_id)
                .collect()
        }
    }

    #[test]
    fn the_same_time_also_counts_around_midnight() {
        let at = |h, m| NaiveTime::from_hms_opt(h, m, 0).unwrap();
        assert!(same_time_of_day(at(20, 0), at(20, 9)));
        assert!(!same_time_of_day(at(20, 0), at(20, 10)));
        assert!(same_time_of_day(at(23, 58), at(0, 3)));
    }

    #[tokio::test]
    async fn every_new_showing_on_its_channel_is_planned_once() {
        let guide = Guide::new().await;
        let other = Guide::channel(&guide.db, "Two").await;
        let first = guide
            .news(&guide.channel, 1, None)
            .await;
        let second = guide
            .news(&guide.channel, 25, None)
            .await;
        let repeat = guide
            .news(&guide.channel, 5, None)
            .await;
        sqlx::query("INSERT INTO media_tags (media_id, tag) VALUES (?, 'Repeat')")
            .bind(repeat.id)
            .execute(&guide.db)
            .await
            .unwrap();
        let elsewhere = guide
            .news(&other, 2, None)
            .await;
        // Over already.
        guide
            .news(&guide.channel, -3, None)
            .await;

        let mut series = guide.series();
        assert!(
            series
                .plan(&guide.db)
                .await
                .unwrap()
        );
        assert_eq!(
            guide
                .planned()
                .await,
            [first.id, second.id]
        );
        assert!(
            !series
                .plan(&guide.db)
                .await
                .unwrap(),
            "planning again changes nothing"
        );

        series.record_any_channel = true;
        series.record_new_only = false;
        series
            .plan(&guide.db)
            .await
            .unwrap();
        assert_eq!(
            guide
                .planned()
                .await,
            [first.id, elsewhere.id, repeat.id, second.id]
        );

        // Back to the narrower choice: the extra ones go.
        series.record_any_channel = false;
        series.record_new_only = true;
        series
            .plan(&guide.db)
            .await
            .unwrap();
        assert_eq!(
            guide
                .planned()
                .await,
            [first.id, second.id]
        );

        series.record_any_time = false;
        guide
            .news(&guide.channel, 8, None)
            .await;
        series
            .plan(&guide.db)
            .await
            .unwrap();
        assert_eq!(
            guide
                .planned()
                .await,
            [first.id, second.id]
        );
    }

    #[tokio::test]
    async fn a_showing_the_user_cancelled_is_not_planned_again() {
        let guide = Guide::new().await;
        guide
            .news(&guide.channel, 1, None)
            .await;
        let series = guide.series();
        series
            .plan(&guide.db)
            .await
            .unwrap();
        let timer = RecordingTimer::active(&guide.db)
            .await
            .unwrap()
            .remove(0);
        assert!(
            timer
                .cancel(&guide.db)
                .await
                .unwrap()
        );
        assert!(
            !series
                .plan(&guide.db)
                .await
                .unwrap()
        );
        assert!(
            guide
                .planned()
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn an_empty_guide_does_not_drop_what_was_planned() {
        let guide = Guide::new().await;
        let program = guide
            .news(&guide.channel, 1, None)
            .await;
        let series = guide.series();
        series
            .plan(&guide.db)
            .await
            .unwrap();
        sqlx::query("DELETE FROM media WHERE kind = 'tv_program'")
            .execute(&guide.db)
            .await
            .unwrap();
        series
            .plan(&guide.db)
            .await
            .unwrap();
        assert_eq!(
            guide
                .planned()
                .await,
            [program.id]
        );

        // Something else is on instead.
        let mut film = Media {
            title: "Film".into(),
            kind: MediaKind::TvProgram,
            parent_id: Some(
                guide
                    .channel
                    .id,
            ),
            live_start: Some(guide.now),
            live_end: Some(guide.now + Duration::hours(3)),
            ..Default::default()
        };
        film.save(&guide.db)
            .await
            .unwrap();
        series
            .plan(&guide.db)
            .await
            .unwrap();
        assert!(
            guide
                .planned()
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn an_episode_is_recorded_once_when_asked() {
        let guide = Guide::new().await;
        guide
            .news(&guide.channel, 1, Some((1, 1)))
            .await;
        let second = guide
            .news(&guide.channel, 2, Some((1, 2)))
            .await;
        guide
            .news(&guide.channel, 3, Some((1, 2)))
            .await;
        // Episode 1 is there already.
        let done = RecordingTimer {
            title: "News".into(),
            season: Some(1),
            episode: Some(1),
            status: RecordingStatus::Completed,
            ..Default::default()
        };
        done.insert(&guide.db)
            .await
            .unwrap();
        let mut item = Media {
            id: done.id,
            title: "News".into(),
            kind: MediaKind::Recording,
            ..Default::default()
        };
        item.save(&guide.db)
            .await
            .unwrap();
        RecordingSeriesTimer {
            skip_episodes_in_library: true,
            ..guide.series()
        }
        .plan(&guide.db)
        .await
        .unwrap();
        assert_eq!(
            guide
                .planned()
                .await,
            [second.id]
        );
    }

    #[tokio::test]
    async fn only_the_oldest_past_the_limit_are_surplus() {
        let guide = Guide::new().await;
        let mut series = guide.series();
        let mut ids = Vec::new();
        for day in 1..=4 {
            let timer = RecordingTimer {
                series_timer_id: Some(series.id),
                end_at: guide.now - Duration::days(day),
                status: RecordingStatus::Completed,
                ..Default::default()
            };
            timer
                .insert(&guide.db)
                .await
                .unwrap();
            Media {
                id: timer.id,
                kind: MediaKind::Recording,
                title: "News".into(),
                ..Default::default()
            }
            .save(&guide.db)
            .await
            .unwrap();
            ids.push(timer.id);
        }
        assert!(
            series
                .surplus(&guide.db)
                .await
                .unwrap()
                .is_empty()
        );
        series.keep_up_to = 2;
        assert_eq!(
            series
                .surplus(&guide.db)
                .await
                .unwrap(),
            [ids[3], ids[2]]
        );
    }
}
