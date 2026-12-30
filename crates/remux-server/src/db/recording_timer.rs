use anyhow::Result;
use chrono::{Duration, NaiveDateTime, Utc};
use sqlx::SqlitePool;
use std::collections::HashMap;
use uuid::Uuid;

use super::{Media, MediaKind, ProgramKind};
use crate::common::get_uuid;

/// How far a guide refresh may move a programme and still be the one a timer
/// was made for.
const MOVED_PROGRAMME_WINDOW: Duration = Duration::hours(2);

#[derive(
    Default,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    sqlx::Type,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[strum(serialize_all = "snake_case")]
#[sqlx(type_name = "TEXT", rename_all = "snake_case")]
pub enum RecordingStatus {
    #[default]
    New,
    InProgress,
    Completed,
    Cancelled,
    Error,
}

/// A live TV recording: planned, running or done. It holds a copy of the
/// programme it records, because the guide row can be gone by the time it
/// starts.
#[derive(Debug, Clone, default2::Default, sqlx::FromRow)]
pub struct RecordingTimer {
    #[default(get_uuid())]
    pub id: Uuid,
    /// Who made it.
    pub user_id: Option<Uuid>,
    /// The series timer it is a showing of.
    pub series_timer_id: Option<Uuid>,
    pub channel_id: Uuid,
    pub channel_name: String,
    pub iptv_source_id: Option<String>,
    pub program_id: Option<Uuid>,
    pub title: String,
    /// The guide's second line, e.g. the teams of a match.
    pub episode_title: Option<String>,
    pub description: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub program_kind: Option<ProgramKind>,
    pub image_url: Option<String>,
    /// UTC, without the padding.
    #[default(Utc::now().naive_utc())]
    pub start_at: NaiveDateTime,
    #[default(Utc::now().naive_utc())]
    pub end_at: NaiveDateTime,
    pub pre_padding_secs: i64,
    pub post_padding_secs: i64,
    pub status: RecordingStatus,
    pub error: Option<String>,
    pub path: Option<String>,
    /// The recordings folder it was started in. The setting can change while
    /// it runs or is played.
    pub folder: Option<String>,
    #[default(Utc::now().naive_utc())]
    pub created_at: NaiveDateTime,
}

impl RecordingTimer {
    /// When recording starts, padding included.
    pub fn window_start(&self) -> NaiveDateTime {
        self.start_at - Duration::seconds(self.pre_padding_secs)
    }

    /// When recording stops, padding included.
    pub fn window_end(&self) -> NaiveDateTime {
        self.end_at + Duration::seconds(self.post_padding_secs)
    }

    /// Planned or running, as opposed to over.
    pub fn is_active(&self) -> bool {
        matches!(
            self.status,
            RecordingStatus::New | RecordingStatus::InProgress
        )
    }

    /// The title with the guide's second line, which tells two matches of
    /// "Premier League" apart.
    pub fn full_title(&self) -> String {
        match &self.episode_title {
            Some(episode) => format!("{} - {episode}", self.title),
            None => self
                .title
                .clone(),
        }
    }

    /// Takes over what the guide says about `program`.
    pub fn copy_program(&mut self, program: &Media) {
        self.program_id = Some(program.id);
        self.title = program
            .title
            .clone();
        self.episode_title = crate::iptv::sub_title(program).map(str::to_string);
        self.description = program
            .description
            .as_ref()
            .map(|d| d.to_string());
        self.season = program.parent_idx;
        self.episode = program.idx;
        self.program_kind = program
            .program_kind
            .clone();
        self.image_url = program
            .get_image(super::ImageKind::Primary)
            .map(str::to_string);
        if let Some(start) = program.live_start {
            self.start_at = start;
        }
        if let Some(end) = program.live_end {
            self.end_at = end;
        }
    }

    /// Adds it, unless its programme is planned or being recorded already.
    /// Returns whether it was added.
    pub async fn insert(&self, db: &SqlitePool) -> Result<bool> {
        let result = sqlx::query(
            r#"
            INSERT INTO recording_timers (
                id, user_id, channel_id, channel_name, iptv_source_id, program_id,
                title, description, season, episode, program_kind, image_url,
                start_at, end_at, pre_padding_secs, post_padding_secs,
                status, error, path, created_at, series_timer_id, folder,
                episode_title
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14,
                    $15, $16, $17, $18, $19, $20, $21, $22, $23)
            ON CONFLICT DO NOTHING
            "#,
        )
        .bind(self.id)
        .bind(self.user_id)
        .bind(self.channel_id)
        .bind(&self.channel_name)
        .bind(&self.iptv_source_id)
        .bind(self.program_id)
        .bind(&self.title)
        .bind(&self.description)
        .bind(self.season)
        .bind(self.episode)
        .bind(&self.program_kind)
        .bind(&self.image_url)
        .bind(self.start_at)
        .bind(self.end_at)
        .bind(self.pre_padding_secs)
        .bind(self.post_padding_secs)
        .bind(self.status)
        .bind(&self.error)
        .bind(&self.path)
        .bind(self.created_at)
        .bind(self.series_timer_id)
        .bind(&self.folder)
        .bind(&self.episode_title)
        .execute(db)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Marks it as being recorded into `folder`, or into the one it began in.
    /// `false` if it was cancelled meanwhile.
    pub async fn start(db: &SqlitePool, id: Uuid, folder: &str) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE recording_timers \
             SET status = 'in_progress', error = NULL, folder = COALESCE(folder, ?) \
             WHERE id = ? AND status IN ('new', 'in_progress')",
        )
        .bind(folder)
        .bind(id)
        .execute(db)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Cancels it if it isn't being recorded. `false` if it is, or is over.
    pub async fn cancel(&self, db: &SqlitePool) -> Result<bool> {
        // Deleted, a showing of a series would be planned again.
        let sql = if self
            .series_timer_id
            .is_some()
        {
            "UPDATE recording_timers SET status = 'cancelled' \
             WHERE id = ? AND status IN ('new', 'error')"
        } else {
            "DELETE FROM recording_timers WHERE id = ? AND status IN ('new', 'error')"
        };
        let result = sqlx::query(sql)
            .bind(self.id)
            .execute(db)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Deletes it if it is still only planned.
    pub async fn delete_planned(db: &SqlitePool, id: Uuid) -> Result<bool> {
        let result =
            sqlx::query("DELETE FROM recording_timers WHERE id = ? AND status = 'new'")
                .bind(id)
                .execute(db)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Sets how a recording went, without touching the times or padding a user
    /// may be editing meanwhile. A cancelled timer stays cancelled.
    pub async fn set_status(
        db: &SqlitePool,
        id: Uuid,
        status: RecordingStatus,
        error: Option<&str>,
        path: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE recording_timers \
             SET status = ?, error = ?, path = COALESCE(?, path) \
             WHERE id = ? AND status != 'cancelled'",
        )
        .bind(status)
        .bind(error)
        .bind(path)
        .bind(id)
        .execute(db)
        .await?;
        Ok(())
    }

    pub async fn get_by_id(db: &SqlitePool, id: Uuid) -> Result<Option<Self>> {
        Ok(
            sqlx::query_as::<_, Self>("SELECT * FROM recording_timers WHERE id = ?")
                .bind(id)
                .fetch_optional(db)
                .await?,
        )
    }

    /// The planned and running recordings, soonest first.
    pub async fn active(db: &SqlitePool) -> Result<Vec<Self>> {
        Ok(sqlx::query_as::<_, Self>(
            "SELECT * FROM recording_timers \
             WHERE status IN ('new', 'in_progress') ORDER BY start_at",
        )
        .fetch_all(db)
        .await?)
    }

    /// The channel, id and name, each of `ids` is of. As in [`Self::channel`],
    /// one that was imported again is found by its name.
    pub async fn channels(
        db: &SqlitePool,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, (Uuid, String)>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut qb = sqlx::QueryBuilder::new(
            "SELECT t.id, COALESCE( \
                 (SELECT c.id FROM media c WHERE c.id = t.channel_id), \
                 (SELECT c.id FROM media c WHERE c.kind = 'tv_channel' \
                  AND c.title = t.channel_name \
                  AND json_extract(c.external_ids, '$.iptv_source_id') \
                      IS t.iptv_source_id LIMIT 1), \
                 t.channel_id), t.channel_name \
             FROM recording_timers t WHERE t.id IN (",
        );
        let mut sep = qb.separated(", ");
        for id in ids {
            sep.push_bind(*id);
        }
        qb.push(")");
        Ok(qb
            .build_query_as::<(Uuid, Uuid, String)>()
            .fetch_all(db)
            .await?
            .into_iter()
            .map(|(id, channel_id, name)| (id, (channel_id, name)))
            .collect())
    }

    /// The recordings `user` may see: those of channels they may see.
    pub async fn visible_recordings(
        db: &SqlitePool,
        user: &super::User,
    ) -> Result<Vec<Media>> {
        let mut recordings = Media::get_by_filter(
            db,
            &super::MediaFilter {
                kind: Some(vec![MediaKind::Recording]),
                user_id: Some(user.id),
                ..Default::default()
            },
        )
        .await?
        .records;
        let hidden = Media::hidden_by_policy(db, user, &recordings).await?;
        recordings.retain(|r| !hidden.contains(&r.id));
        Ok(recordings)
    }

    /// The planned and running recordings of a series timer.
    pub async fn active_of_series(db: &SqlitePool, id: Uuid) -> Result<Vec<Self>> {
        let mut timers = Self::active(db).await?;
        timers.retain(|t| t.series_timer_id == Some(id));
        Ok(timers)
    }

    pub async fn delete(db: &SqlitePool, id: Uuid) -> Result<bool> {
        let result = sqlx::query("DELETE FROM recording_timers WHERE id = ?")
            .bind(id)
            .execute(db)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// The channel to record: the one the timer was made for or, when the
    /// source was imported again under other ids, the one with its name.
    pub async fn channel(&self, db: &SqlitePool) -> Result<Option<Media>> {
        if let Some(channel) = Media::get_by_id(db, &self.channel_id).await? {
            return Ok(Some(channel));
        }
        Ok(sqlx::query_as::<_, Media>(
            "SELECT * FROM media WHERE kind = 'tv_channel' AND title = ? \
             AND json_extract(external_ids, '$.iptv_source_id') IS ? LIMIT 1",
        )
        .bind(&self.channel_name)
        .bind(&self.iptv_source_id)
        .fetch_optional(db)
        .await?)
    }

    /// Points every planned and running recording at its programme in the guide
    /// as it is now. A programme that moved got a new id, so it is found by
    /// channel and title. One that is gone from the guide keeps the times it
    /// had. Returns whether any recording changed.
    pub async fn follow_guide(db: &SqlitePool) -> Result<bool> {
        let mut changed = false;
        // A cancelled showing of a series too: its programme under a new id
        // would look like one nobody cancelled.
        let timers = sqlx::query_as::<_, Self>(
            "SELECT * FROM recording_timers WHERE status = 'in_progress' \
             OR end_at > ? AND (status = 'new' \
                  OR status = 'cancelled' AND series_timer_id IS NOT NULL)",
        )
        .bind(Utc::now().naive_utc())
        .fetch_all(db)
        .await?;
        for mut timer in timers {
            // A recording by time and channel has no programme to follow.
            let Some(program_id) = timer.program_id else {
                continue;
            };
            let program = match Media::get_by_id(db, &program_id).await? {
                Some(program) => Some(program),
                None => Self::moved_program(db, &timer)
                    .await?
                    // One that starts after this one ends is the next showing.
                    .filter(|p| {
                        timer.status != RecordingStatus::InProgress
                            || p.live_start
                                .is_some_and(|start| start < timer.end_at)
                    }),
            };
            let Some(program) = program else {
                continue;
            };
            if program.id == program_id
                && program.live_end == Some(timer.end_at)
                && crate::iptv::sub_title(&program)
                    == timer
                        .episode_title
                        .as_deref()
            {
                continue;
            }
            timer.copy_program(&program);
            changed |= timer
                .save_program(db)
                .await?;
        }
        Ok(changed)
    }

    /// Stores what [`Self::copy_program`] took over and nothing else, and only
    /// if the timer still has the status it was read with: a user or the
    /// recorder can have changed it since.
    async fn save_program(&self, db: &SqlitePool) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE OR IGNORE recording_timers \
             SET program_id = ?, title = ?, description = ?, season = ?, \
                 episode = ?, program_kind = ?, image_url = ?, start_at = ?, \
                 end_at = ?, episode_title = ? \
             WHERE id = ? AND status = ?",
        )
        .bind(self.program_id)
        .bind(&self.title)
        .bind(&self.description)
        .bind(self.season)
        .bind(self.episode)
        .bind(&self.program_kind)
        .bind(&self.image_url)
        .bind(self.start_at)
        .bind(self.end_at)
        .bind(&self.episode_title)
        .bind(self.id)
        .bind(self.status)
        .execute(db)
        .await?;
        if result.rows_affected() > 0 {
            return Ok(true);
        }
        // Ignored because the programme has another timer, which makes a
        // planned one superfluous.
        let result = sqlx::query(
            "DELETE FROM recording_timers WHERE id = ? AND status = 'new' \
             AND EXISTS (SELECT 1 FROM recording_timers o \
                         WHERE o.program_id = ? AND o.id != recording_timers.id \
                         AND o.status IN ('new', 'in_progress'))",
        )
        .bind(self.id)
        .bind(self.program_id)
        .execute(db)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn moved_program(db: &SqlitePool, timer: &Self) -> Result<Option<Media>> {
        let programs: Vec<Media> = sqlx::query_as(
            "SELECT * FROM media WHERE kind = ? AND parent_id = ? AND title = ? \
             AND live_start BETWEEN ? AND ?",
        )
        .bind(MediaKind::TvProgram)
        .bind(timer.channel_id)
        .bind(&timer.title)
        .bind(timer.start_at - MOVED_PROGRAMME_WINDOW)
        .bind(timer.start_at + MOVED_PROGRAMME_WINDOW)
        .fetch_all(db)
        .await?;
        let closest = programs
            .into_iter()
            .filter(|p| p.parent_idx == timer.season && p.idx == timer.episode)
            .min_by_key(|p| {
                p.live_start
                    .map(|s| {
                        (s - timer.start_at)
                            .num_seconds()
                            .abs()
                    })
            });
        match closest {
            // Again by id, which also loads its images.
            Some(program) => Ok(Media::get_by_id(db, &program.id).await?),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn guide_program(
        db: &SqlitePool,
        channel: Uuid,
        title: &str,
        start: NaiveDateTime,
    ) -> Media {
        let mut program = Media {
            title: title.into(),
            kind: MediaKind::TvProgram,
            parent_id: Some(channel),
            live_start: Some(start),
            live_end: Some(start + Duration::minutes(30)),
            ..Default::default()
        };
        program
            .save(db)
            .await
            .unwrap();
        program
    }

    async fn channel(db: &SqlitePool) -> Media {
        let mut channel = Media {
            title: "One".into(),
            kind: MediaKind::TvChannel,
            ..Default::default()
        };
        channel
            .save(db)
            .await
            .unwrap();
        channel
    }

    fn timer_for(program: &Media, channel: &Media) -> RecordingTimer {
        let mut timer = RecordingTimer {
            channel_id: channel.id,
            channel_name: channel
                .title
                .clone(),
            ..Default::default()
        };
        timer.copy_program(program);
        timer
    }

    fn tomorrow() -> NaiveDateTime {
        chrono::DateTime::from_timestamp(Utc::now().timestamp() + 86_400, 0)
            .unwrap()
            .naive_utc()
    }

    #[test]
    fn the_window_includes_the_padding() {
        let start = tomorrow();
        let timer = RecordingTimer {
            start_at: start,
            end_at: start + Duration::minutes(30),
            pre_padding_secs: 60,
            post_padding_secs: 300,
            ..Default::default()
        };
        assert_eq!(timer.window_start(), start - Duration::minutes(1));
        assert_eq!(timer.window_end(), start + Duration::minutes(35));
    }

    /// The guide moves the programme by ten minutes: the old row is gone and
    /// the new one has another id.
    #[tokio::test]
    async fn a_timer_follows_a_programme_the_guide_moved() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let channel = channel(db).await;
        let start = tomorrow();
        let old = guide_program(db, channel.id, "News", start).await;
        let timer = timer_for(&old, &channel);
        timer
            .insert(db)
            .await
            .unwrap();
        assert!(
            !RecordingTimer::follow_guide(db)
                .await
                .unwrap(),
            "an unchanged guide changes nothing"
        );

        sqlx::query("DELETE FROM media WHERE id = ?")
            .bind(old.id)
            .execute(db)
            .await
            .unwrap();
        // Tomorrow's edition of the same programme is not the one that moved.
        guide_program(db, channel.id, "News", start + Duration::days(1)).await;
        let moved =
            guide_program(db, channel.id, "News", start + Duration::minutes(10)).await;

        assert!(
            RecordingTimer::follow_guide(db)
                .await
                .unwrap()
        );
        let timer = RecordingTimer::get_by_id(db, timer.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(timer.program_id, Some(moved.id));
        assert_eq!(timer.start_at, start + Duration::minutes(10));
        assert_eq!(timer.end_at, start + Duration::minutes(40));
    }

    /// Guides often name the teams of a match only on the day itself.
    #[tokio::test]
    async fn a_timer_takes_over_a_new_sub_title() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let channel = channel(db).await;
        let program = guide_program(db, channel.id, "Premier League", tomorrow()).await;
        let timer = timer_for(&program, &channel);
        timer
            .insert(db)
            .await
            .unwrap();
        assert_eq!(timer.full_title(), "Premier League");

        sqlx::query("INSERT INTO media_tags (media_id, tag) VALUES (?, ?)")
            .bind(program.id)
            .bind(format!("{}Everton - Arsenal", crate::iptv::SUB_TITLE_TAG))
            .execute(db)
            .await
            .unwrap();
        for changed in [true, false] {
            assert_eq!(
                RecordingTimer::follow_guide(db)
                    .await
                    .unwrap(),
                changed
            );
        }
        let timer = RecordingTimer::get_by_id(db, timer.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(timer.full_title(), "Premier League - Everton - Arsenal");
    }

    #[tokio::test]
    async fn a_timer_keeps_its_times_when_the_programme_is_gone() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let channel = channel(db).await;
        let start = tomorrow();
        let program = guide_program(db, channel.id, "Film", start).await;
        let timer = timer_for(&program, &channel);
        timer
            .insert(db)
            .await
            .unwrap();
        sqlx::query("DELETE FROM media WHERE id = ?")
            .bind(program.id)
            .execute(db)
            .await
            .unwrap();

        assert!(
            !RecordingTimer::follow_guide(db)
                .await
                .unwrap()
        );
        let kept = RecordingTimer::get_by_id(db, timer.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                kept.start_at,
                kept.title
                    .as_str()
            ),
            (start, "Film")
        );
    }

    #[tokio::test]
    async fn finishing_a_recording_does_not_undo_a_cancel() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let timer = RecordingTimer {
            status: RecordingStatus::Cancelled,
            ..Default::default()
        };
        timer
            .insert(db)
            .await
            .unwrap();
        RecordingTimer::set_status(
            db,
            timer.id,
            RecordingStatus::Completed,
            None,
            None,
        )
        .await
        .unwrap();
        let timer = RecordingTimer::get_by_id(db, timer.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(timer.status, RecordingStatus::Cancelled);
    }

    /// Who may see a recording depends on its channel, also after the channel
    /// was imported again under another id.
    #[tokio::test]
    async fn a_recording_finds_its_channel_after_a_new_import() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let old = channel(db).await;
        let timer = RecordingTimer {
            channel_id: old.id,
            channel_name: old
                .title
                .clone(),
            ..Default::default()
        };
        timer
            .insert(db)
            .await
            .unwrap();
        let found = || async {
            RecordingTimer::channels(db, &[timer.id])
                .await
                .unwrap()[&timer.id]
                .0
        };
        assert_eq!(found().await, old.id);
        sqlx::query("DELETE FROM media WHERE id = ?")
            .bind(old.id)
            .execute(db)
            .await
            .unwrap();
        assert_eq!(found().await, old.id);
        let new = channel(db).await;
        assert_ne!(new.id, old.id);
        assert_eq!(found().await, new.id);
    }

    #[tokio::test]
    async fn a_programme_has_one_active_timer() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let channel = channel(db).await;
        let program = guide_program(db, channel.id, "News", tomorrow()).await;
        let first = timer_for(&program, &channel);
        assert!(
            first
                .insert(db)
                .await
                .unwrap()
        );
        let second = timer_for(&program, &channel);
        assert!(
            !second
                .insert(db)
                .await
                .unwrap()
        );
        // Once the first is over it can be recorded again.
        RecordingTimer::set_status(
            db,
            first.id,
            RecordingStatus::Completed,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            second
                .insert(db)
                .await
                .unwrap()
        );
    }

    /// A match runs late: the guide gives it a later end while it is recorded.
    #[tokio::test]
    async fn a_running_recording_follows_a_later_end_but_not_the_next_showing() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let channel = channel(db).await;
        let start = tomorrow() - Duration::days(1) - Duration::minutes(10);
        let mut program = guide_program(db, channel.id, "Match", start).await;
        let mut timer = timer_for(&program, &channel);
        timer.status = RecordingStatus::InProgress;
        timer.post_padding_secs = 60;
        timer
            .insert(db)
            .await
            .unwrap();
        program.live_end = Some(start + Duration::minutes(50));
        program
            .save(db)
            .await
            .unwrap();
        RecordingTimer::follow_guide(db)
            .await
            .unwrap();
        let get = || async {
            RecordingTimer::get_by_id(db, timer.id)
                .await
                .unwrap()
                .unwrap()
        };
        let followed = get().await;
        assert_eq!(followed.end_at, start + Duration::minutes(50));
        assert_eq!(followed.status, RecordingStatus::InProgress);
        assert_eq!(followed.post_padding_secs, 60);

        sqlx::query("DELETE FROM media WHERE id = ?")
            .bind(program.id)
            .execute(db)
            .await
            .unwrap();
        guide_program(db, channel.id, "Match", start + Duration::minutes(60)).await;
        assert!(
            !RecordingTimer::follow_guide(db)
                .await
                .unwrap()
        );
        assert_eq!(
            get()
                .await
                .end_at,
            start + Duration::minutes(50)
        );
    }

    /// What was read before a cancel must not bring the timer back.
    #[tokio::test]
    async fn following_the_guide_does_not_undo_a_cancel() {
        let (_s, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let channel = channel(db).await;
        let program = guide_program(db, channel.id, "News", tomorrow()).await;
        let timer = timer_for(&program, &channel);
        timer
            .insert(db)
            .await
            .unwrap();
        assert!(
            timer
                .cancel(db)
                .await
                .unwrap()
        );
        assert!(
            !timer
                .save_program(db)
                .await
                .unwrap()
        );
        assert!(
            RecordingTimer::get_by_id(db, timer.id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !RecordingTimer::start(db, timer.id, "/r")
                .await
                .unwrap()
        );
    }
}
