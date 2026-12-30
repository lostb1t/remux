//! Live TV recording: starts planned recordings on time and writes them.
//!
//! ffmpeg copies the channel into HLS segments, not into one file, so a crash
//! or restart costs the last segment at most, and a stream that drops goes on
//! in the same recording. Once the programme is over the segments become one
//! Matroska file.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::Utc;
#[cfg(not(unix))]
use tokio::io::AsyncWriteExt;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::Notify,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::{
    AppContext, db,
    db::{RecordingStatus, RecordingTimer},
    playback::{
        engine::{add_hls_extension_compat_args, ffmpeg_http_input_args},
        probe::redact_urls_in,
    },
};

/// The built-in library that lists the recordings, for apps without a live TV
/// section. Added by a migration, like the watchlist.
pub const LIBRARY_ID: Uuid = Uuid::from_u128(0xa1b2c3d4_0000_4000_8000_000000000006);

const PLAYLIST: &str = "index.m3u8";
const SEGMENTS_FOLDER: &str = ".recording";
const SEGMENT_SECS: u32 = 6;
/// How long a player's request waits for a segment that is being recorded.
/// Less than the 20 seconds hls.js gives a request.
const SEGMENT_WAIT: Duration = Duration::from_secs(15);
/// How many segments past the last one are worth waiting for.
const SEGMENTS_AHEAD: usize = 3;
/// The longest the scheduler sleeps, so a changed system clock or a laptop
/// that was asleep delays a recording by no more than this.
const MAX_SLEEP: Duration = Duration::from_secs(60);
/// How often a running recording looks at its timer and its progress.
const TICK: Duration = Duration::from_secs(5);
/// A stream that writes no segment for this long is restarted.
const STALLED_AFTER: Duration = Duration::from_secs(30);
const FIRST_RETRY: Duration = Duration::from_secs(5);
const MAX_RETRY: Duration = Duration::from_secs(60);
/// How long the segments of a finished recording stay for a player that was
/// watching while it recorded, counted from its last request. Its playlist
/// names them, and a paused viewer asks for nothing.
const KEEP_FOR_VIEWER: Duration = Duration::from_secs(60 * 60);
/// How long ffmpeg gets to finish its last segment before it is killed.
/// Less than the ten seconds Docker gives the whole server.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

struct Running {
    stop: CancellationToken,
    task: JoinHandle<()>,
    /// The IPTV add-on it has a connection of. None while it waits for one.
    connection: Option<Uuid>,
}

#[derive(Default)]
struct Inner {
    /// Wakes the scheduler when a timer was added, changed or removed.
    changed: Notify,
    running: Mutex<HashMap<Uuid, Running>>,
    /// When a player last asked for a recording's segments.
    watched: Mutex<HashMap<Uuid, tokio::time::Instant>>,
    /// The server is going down: recordings pause and go on after a restart.
    shutdown: CancellationToken,
}

#[derive(Clone, Default)]
pub struct RecordingService {
    inner: Arc<Inner>,
}

/// Why a recording attempt ended.
#[derive(Debug)]
enum Ended {
    /// The programme is over, or its timer was cancelled.
    Done,
    Shutdown,
    Failed(String),
}

impl RecordingService {
    /// Runs the scheduler until [`Self::shutdown`].
    pub fn spawn(&self, ctx: AppContext) {
        let service = self.clone();
        tokio::spawn(async move {
            if let Err(error) = remove_leftover_segments(&ctx).await {
                warn!(error = %format!("{error:#}"), "failed to clean up recorded segments");
            }
            loop {
                let wait = match service
                    .start_due(&ctx)
                    .await
                {
                    Ok(wait) => wait,
                    Err(error) => {
                        warn!(%error, "failed to read the planned recordings");
                        MAX_SLEEP
                    }
                };
                tokio::select! {
                    _ = service.inner.shutdown.cancelled() => break,
                    _ = service.inner.changed.notified() => {}
                    _ = tokio::time::sleep(wait) => {}
                }
            }
        });
    }

    /// Call after adding, changing or removing a timer.
    pub fn timers_changed(&self) {
        self.inner
            .changed
            .notify_one();
    }

    /// Stops a running recording. What it has so far is kept, as in Jellyfin.
    pub fn stop(&self, timer_id: Uuid) {
        if let Some(running) = self
            .inner
            .running
            .lock()
            .expect("running recordings lock")
            .get(&timer_id)
        {
            running
                .stop
                .cancel();
        }
    }

    /// Stops a running recording and waits until its file is there.
    pub async fn stop_and_wait(&self, timer_id: Uuid) {
        self.stop(timer_id);
        while self
            .inner
            .running
            .lock()
            .expect("running recordings lock")
            .contains_key(&timer_id)
        {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Notes that a player is watching from the segments of `id`.
    pub fn touch(&self, id: Uuid) {
        self.inner
            .watched
            .lock()
            .expect("watched recordings lock")
            .insert(id, tokio::time::Instant::now());
    }

    /// Removes the segments of a finished recording once nobody plays them.
    fn release_segments(&self, id: Uuid, dir: PathBuf) {
        let service = self.clone();
        tokio::spawn(async move {
            loop {
                let last = service
                    .inner
                    .watched
                    .lock()
                    .expect("watched recordings lock")
                    .get(&id)
                    .copied();
                let left = last
                    .and_then(|at| KEEP_FOR_VIEWER.checked_sub(at.elapsed()))
                    .filter(|left| !left.is_zero());
                match left {
                    Some(left) => tokio::time::sleep(left).await,
                    None => break,
                }
            }
            service
                .inner
                .watched
                .lock()
                .expect("watched recordings lock")
                .remove(&id);
            if let Err(error) = tokio::fs::remove_dir_all(&dir).await
                && error.kind() != std::io::ErrorKind::NotFound
            {
                warn!(dir = %dir.display(), %error, "failed to remove recorded segments");
            }
        });
    }

    /// Gives running recording `timer_id` a connection of IPTV add-on
    /// `addon_id`, if recordings use fewer than `available`.
    pub fn claim_connection(
        &self,
        timer_id: Uuid,
        addon_id: Uuid,
        available: usize,
    ) -> bool {
        let mut running = self
            .inner
            .running
            .lock()
            .expect("running recordings lock");
        let used = running
            .iter()
            .filter(|(id, r)| **id != timer_id && r.connection == Some(addon_id))
            .count();
        match running.get_mut(&timer_id) {
            Some(recording) if used < available => {
                recording.connection = Some(addon_id);
                true
            }
            _ => false,
        }
    }

    fn release_connection(&self, timer_id: Uuid) {
        if let Some(recording) = self
            .inner
            .running
            .lock()
            .expect("running recordings lock")
            .get_mut(&timer_id)
        {
            recording.connection = None;
        }
    }

    /// How many recordings use a connection of IPTV add-on `addon_id`.
    pub fn connections(&self, addon_id: Uuid) -> usize {
        self.inner
            .running
            .lock()
            .expect("running recordings lock")
            .values()
            .filter(|r| r.connection == Some(addon_id))
            .count()
    }

    /// Lets every recording finish its last segment. Their timers stay in
    /// progress, so the next start goes on with them.
    pub async fn shutdown(&self) {
        self.inner
            .shutdown
            .cancel();
        let tasks: Vec<_> = self
            .inner
            .running
            .lock()
            .expect("running recordings lock")
            .drain()
            .map(|(_, r)| r.task)
            .collect();
        futures::future::join_all(tasks).await;
    }

    /// Starts what should be running by now, and returns how long until there
    /// is something to start again.
    async fn start_due(&self, ctx: &AppContext) -> Result<Duration> {
        let now = Utc::now().naive_utc();
        let mut wait = MAX_SLEEP;
        for timer in RecordingTimer::active(&ctx.db).await? {
            let start = timer.window_start();
            if start > now {
                wait = wait.min(
                    (start - now)
                        .to_std()
                        .unwrap_or_default(),
                );
                continue;
            }
            let mut running = self
                .inner
                .running
                .lock()
                .expect("running recordings lock");
            if running.contains_key(&timer.id)
                || self
                    .inner
                    .shutdown
                    .is_cancelled()
            {
                continue;
            }
            let stop = CancellationToken::new();
            let (service, ctx, id, token) =
                (self.clone(), ctx.clone(), timer.id, stop.clone());
            let window_end = timer.window_end();
            let task = tokio::spawn(async move {
                if let Err(error) = service
                    .record(&ctx, timer, token.clone())
                    .await
                {
                    let error = redact_urls_in(&format!("{error:#}"));
                    if !token.is_cancelled() && Utc::now().naive_utc() < window_end {
                        // A busy database or a folder that isn't mounted yet.
                        // The next round of the scheduler starts it again.
                        warn!(timer = %id, %error, "could not record, trying again");
                    } else {
                        error!(timer = %id, %error, "recording failed");
                        let _ = RecordingTimer::set_status(
                            &ctx.db,
                            id,
                            RecordingStatus::Error,
                            Some(&error),
                            None,
                        )
                        .await;
                    }
                }
                service
                    .inner
                    .running
                    .lock()
                    .expect("running recordings lock")
                    .remove(&id);
            });
            running.insert(
                id,
                Running {
                    stop,
                    task,
                    connection: None,
                },
            );
        }
        Ok(wait)
    }

    /// Records one timer from now to the end of its window.
    async fn record(
        &self,
        ctx: &AppContext,
        timer: RecordingTimer,
        stop: CancellationToken,
    ) -> Result<()> {
        let base = base_dir(ctx, &timer).await?;
        if !RecordingTimer::start(&ctx.db, timer.id, &base.to_string_lossy()).await? {
            return Ok(());
        }
        let dir = segments_dir(&base, timer.id);
        tokio::fs::create_dir_all(&dir)
            .await
            .with_context(|| format!("can't write to {}", base.display()))?;
        info!(timer = %timer.id, title = %timer.title, channel = %timer.channel_name, "recording started");

        let mut retry = FIRST_RETRY;
        let mut last_error = None;
        let mut failed = 0;
        loop {
            let segments = segment_count(&dir).await;
            let ended = self
                .attempt(ctx, timer.id, &dir, &stop, failed)
                .await;
            self.release_connection(timer.id);
            match ended {
                Ended::Done => break,
                Ended::Shutdown => {
                    info!(timer = %timer.id, "recording paused, the server is stopping");
                    return Ok(());
                }
                Ended::Failed(error) => {
                    let error = redact_urls_in(&error);
                    warn!(timer = %timer.id, %error, "recording interrupted, trying again");
                    last_error = Some(error);
                }
            }
            failed += 1;
            // It recorded for a while, so this is a new problem.
            if segment_count(&dir).await > segments {
                retry = FIRST_RETRY;
                failed = 1;
            }
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = self.inner.shutdown.cancelled() => return Ok(()),
                _ = tokio::time::sleep(retry) => {}
            }
            retry = (retry * 2).min(MAX_RETRY);
        }

        if segment_count(&dir).await == 0 {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            if stop.is_cancelled() {
                // Left in progress it would be started again.
                return RecordingTimer::set_status(
                    &ctx.db,
                    timer.id,
                    RecordingStatus::Cancelled,
                    None,
                    None,
                )
                .await;
            }
            bail!(
                "nothing was recorded: {}",
                last_error
                    .as_deref()
                    .unwrap_or("the server was not running at the time")
            );
        }
        // The guide can have moved it since it started.
        let timer = RecordingTimer::get_by_id(&ctx.db, timer.id)
            .await?
            .unwrap_or(timer);
        let Some(path) = finish(
            &base,
            &dir,
            &timer,
            &self
                .inner
                .shutdown,
        )
        .await?
        else {
            info!(timer = %timer.id, "the server is stopping, joining the recording later");
            return Ok(());
        };
        add_finished(ctx, &timer, &path).await?;
        if !path.starts_with(&dir) {
            self.release_segments(timer.id, dir);
        }
        RecordingTimer::set_status(
            &ctx.db,
            timer.id,
            RecordingStatus::Completed,
            None,
            Some(&path.to_string_lossy()),
        )
        .await?;
        // After, so a recording that fails never costs an older one.
        if let Some(series_id) = timer.series_timer_id
            && let Err(error) = delete_surplus(ctx, series_id).await
        {
            warn!(error = %format!("{error:#}"), "failed to delete old recordings of a series");
        }
        info!(timer = %timer.id, path = %path.display(), "recording completed");
        Ok(())
    }

    /// Runs ffmpeg once: until the window ends, the recording is stopped, or
    /// the stream breaks.
    async fn attempt(
        &self,
        ctx: &AppContext,
        timer_id: Uuid,
        dir: &Path,
        stop: &CancellationToken,
        failed: usize,
    ) -> Ended {
        let timer = match RecordingTimer::get_by_id(&ctx.db, timer_id).await {
            Ok(Some(timer)) if timer.is_active() => timer,
            Ok(_) => return Ended::Done,
            Err(error) => return Ended::Failed(format!("{error:#}")),
        };
        // Closed: it was stopped, and the server went down while joining it.
        if Utc::now().naive_utc() >= timer.window_end() || is_closed(dir).await {
            return Ended::Done;
        }
        let (input, headers) = match channel_input(ctx, &timer, failed).await {
            Ok(input) => input,
            Err(error) => return Ended::Failed(format!("{error:#}")),
        };
        // Someone can have removed it since the last attempt.
        if let Err(error) = tokio::fs::create_dir_all(dir).await {
            return Ended::Failed(format!("can't write to {}: {error}", dir.display()));
        }
        let mut child = match Command::new(crate::tools::ffmpeg())
            .args(ffmpeg_args(
                &input,
                headers.as_deref(),
                dir,
                recorded_secs(dir).await,
            ))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(error) => return Ended::Failed(format!("ffmpeg: {error}")),
        };
        let last_line = Arc::new(Mutex::new(String::new()));
        if let Some(stderr) = child
            .stderr
            .take()
        {
            let last_line = last_line.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines
                    .next_line()
                    .await
                {
                    *last_line
                        .lock()
                        .expect("ffmpeg output lock") = line;
                }
            });
        }

        let mut segments = segment_count(dir).await;
        let mut listed = false;
        let mut progress_at = tokio::time::Instant::now();
        loop {
            tokio::select! {
                _ = stop.cancelled() => {
                    stop_ffmpeg(child).await;
                    return Ended::Done;
                }
                _ = self.inner.shutdown.cancelled() => {
                    stop_ffmpeg(child).await;
                    return Ended::Shutdown;
                }
                status = child.wait() => {
                    let line = last_line.lock().expect("ffmpeg output lock").clone();
                    return Ended::Failed(match status {
                        Ok(status) if status.success() => "the stream ended".into(),
                        Ok(status) => format!("ffmpeg stopped ({status}): {line}"),
                        Err(error) => format!("ffmpeg: {error}"),
                    });
                }
                _ = tokio::time::sleep(TICK) => {}
            }
            // Read again each time: the guide or a user can move the end.
            match RecordingTimer::get_by_id(&ctx.db, timer_id).await {
                Ok(Some(timer))
                    if timer.is_active()
                        && Utc::now().naive_utc() < timer.window_end() => {}
                Ok(_) => {
                    stop_ffmpeg(child).await;
                    return Ended::Done;
                }
                // A busy database is no reason to stop.
                Err(error) => debug!(%error, "could not read the timer"),
            }
            let now = segment_count(dir).await;
            if now > 0 && !listed {
                match add_in_progress(ctx, &timer, dir).await {
                    Ok(()) => listed = true,
                    Err(error) => {
                        warn!(error = %format!("{error:#}"), "failed to list a running recording")
                    }
                }
            }
            if now > segments {
                segments = now;
                progress_at = tokio::time::Instant::now();
            } else if progress_at.elapsed() > STALLED_AFTER {
                stop_ffmpeg(child).await;
                return Ended::Failed("the stream sent nothing".into());
            }
        }
    }
}

/// The item clients list and play, under the timer's id. It has no parent:
/// channels and programmes get deleted, recordings don't.
fn library_item(
    timer: &RecordingTimer,
    runtime: Option<i64>,
    stream: crate::stream::StreamInfo,
) -> db::Media {
    let mut recording = db::Media {
        id: timer.id,
        title: timer.full_title(),
        kind: db::MediaKind::Recording,
        description: timer
            .description
            .clone()
            .and_then(|d| db::NonEmptyString::try_new(d).ok()),
        parent_idx: timer.season,
        idx: timer.episode,
        program_kind: timer
            .program_kind
            .clone(),
        released_at: Some(timer.start_at),
        live_start: Some(timer.start_at),
        live_end: Some(timer.end_at),
        runtime,
        stream_info: Some(stream),
        ..Default::default()
    };
    if let Some(url) = &timer.image_url {
        recording.set_image(db::ImageKind::Primary, url.clone());
    }
    recording
}

async fn save_item(ctx: &AppContext, mut recording: db::Media) -> Result<()> {
    recording
        .save(&ctx.db)
        .await?;
    // Saving keeps an older probe, which is of less than there is now.
    db::Media::clear_probe_data(&ctx.db, &recording.id).await?;
    ctx.signals
        .emit(crate::signals::Event::LibraryChanged);
    Ok(())
}

/// Lists a recording that still runs, as long as it is going to be. It plays
/// through our own playlist ([`playable_playlist`]), for ffmpeg and ffprobe too.
async fn add_in_progress(
    ctx: &AppContext,
    timer: &RecordingTimer,
    dir: &Path,
) -> Result<()> {
    let runtime = recorded_secs(dir).await + secs_left(timer);
    let url = format!(
        "http://127.0.0.1:{}{}",
        ctx.config
            .port,
        playlist_path(timer.id)
    );
    let stream = crate::stream::StreamInfo {
        descriptor: crate::stream::StreamDescriptor::http(url),
        ..Default::default()
    };
    save_item(
        ctx,
        library_item(timer, Some(runtime.round() as i64), stream),
    )
    .await
}

async fn add_finished(
    ctx: &AppContext,
    timer: &RecordingTimer,
    path: &Path,
) -> Result<()> {
    let runtime = duration(path)
        .await
        .ok()
        .map(|secs| secs.round() as i64);
    let stream = crate::stream::StreamInfo {
        descriptor: crate::stream::StreamDescriptor::Local(path.to_path_buf()),
        filename: path
            .file_name()
            .map(|n| {
                n.to_string_lossy()
                    .into_owned()
            }),
        size: tokio::fs::metadata(path)
            .await
            .ok()
            .and_then(|m| i64::try_from(m.len()).ok()),
        ..Default::default()
    };
    save_item(ctx, library_item(timer, runtime, stream)).await
}

/// Deletes the oldest recordings of a series timer past the number it keeps.
async fn delete_surplus(ctx: &AppContext, series_id: Uuid) -> Result<()> {
    let Some(series) = db::RecordingSeriesTimer::get_by_id(&ctx.db, series_id).await?
    else {
        return Ok(());
    };
    for id in series
        .surplus(&ctx.db)
        .await?
    {
        info!(recording = %id, series = %series.title, "deleting an old recording of a series");
        delete_recording(ctx, id).await?;
    }
    Ok(())
}

/// Where a running recording plays from.
pub fn playlist_path(id: Uuid) -> String {
    format!(
        "/videos/{}/recording/playlist.m3u8?token={}",
        id.simple(),
        playback_token(id)
    )
}

/// What the playlist and segment routes of a recording ask for. Players and
/// ffmpeg follow the links in a playlist without credentials.
fn playback_token(id: Uuid) -> String {
    crate::stream::stream_link_token(token_subject(id))
}

pub fn is_playback_token(id: Uuid, token: &str) -> bool {
    crate::stream::is_stream_link_token(token_subject(id), token)
}

/// Not the recording's own id: that token would open `/stream/{id}` as well.
fn token_subject(id: Uuid) -> Uuid {
    Uuid::new_v5(&id, b"recording")
}

fn secs_left(timer: &RecordingTimer) -> f64 {
    if !timer.is_active() {
        return 0.0;
    }
    (timer.window_end() - Utc::now().naive_utc())
        .num_seconds()
        .max(0) as f64
}

/// The playlist of recording `id` for a player, or `None` once its segments are
/// gone.
pub async fn playlist_for_player(ctx: &AppContext, id: Uuid) -> Result<Option<String>> {
    let Some(timer) = RecordingTimer::get_by_id(&ctx.db, id).await? else {
        return Ok(None);
    };
    let dir = segments_dir(&base_dir(ctx, &timer).await?, id);
    let Ok(playlist) = tokio::fs::read_to_string(dir.join(PLAYLIST)).await else {
        return Ok(None);
    };
    Ok(Some(playable_playlist(
        &playlist,
        secs_left(&timer),
        &playback_token(id),
    )))
}

/// The recorded segments followed by those still to come for the `left` seconds
/// the recording has to go, as an ordinary finished video. Served as the live
/// playlist it is, players start at its end and show no length. A request for a
/// segment that isn't there yet waits for it ([`segment_for_player`]).
fn playable_playlist(playlist: &str, left: f64, token: &str) -> String {
    let lengths: Vec<f64> = segment_lengths(playlist).collect();
    let count = lengths.len();
    let average = if count > 0 {
        (lengths
            .iter()
            .sum::<f64>()
            / count as f64)
            .max(1.0)
    } else {
        f64::from(SEGMENT_SECS)
    };
    let to_come = (left / average).ceil() as usize;
    let longest = lengths
        .iter()
        .copied()
        .fold(average, f64::max)
        .ceil();
    let mut out = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{longest}\n\
         #EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n"
    );
    for (i, length) in lengths
        .into_iter()
        .chain(std::iter::repeat_n(average, to_come))
        .enumerate()
    {
        out.push_str(&format!("#EXTINF:{length:.3},\n{i}.ts?token={token}\n"));
    }
    out.push_str("#EXT-X-ENDLIST\n");
    out
}

/// Segment `index` of recording `id`. If it is about to be recorded this waits
/// for it. `None` if it isn't coming, or not any time soon.
pub async fn segment_for_player(
    ctx: &AppContext,
    id: Uuid,
    index: usize,
) -> Result<Option<PathBuf>> {
    ctx.recordings
        .touch(id);
    let Some(timer) = RecordingTimer::get_by_id(&ctx.db, id).await? else {
        return Ok(None);
    };
    let dir = segments_dir(&base_dir(ctx, &timer).await?, id);
    let deadline = tokio::time::Instant::now() + SEGMENT_WAIT;
    loop {
        let playlist = tokio::fs::read_to_string(dir.join(PLAYLIST))
            .await
            .unwrap_or_default();
        let mut names = playlist
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'));
        if let Some(name) = names.nth(index) {
            return Ok(Some(dir.join(name)));
        }
        let recorded = segment_lengths(&playlist).count();
        let running = playlist.contains("#EXTINF")
            && !playlist.contains("#EXT-X-ENDLIST")
            && RecordingTimer::get_by_id(&ctx.db, id)
                .await?
                .is_some_and(|t| t.is_active());
        if !running
            || index > recorded + SEGMENTS_AHEAD
            || tokio::time::Instant::now() >= deadline
        {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Removes the segment folders of finished recordings: the server stopped before
/// it could. A folder this database knows nothing of stays. It can be another
/// server's that shares the folder, and what it holds can't be recorded again.
async fn remove_leftover_segments(ctx: &AppContext) -> Result<()> {
    let mut folders: HashSet<PathBuf> = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT folder FROM recording_timers WHERE folder IS NOT NULL",
    )
    .fetch_all(&ctx.db)
    .await?
    .into_iter()
    .map(PathBuf::from)
    .collect();
    folders.insert(recordings_dir(ctx).await?);
    for folder in folders {
        remove_leftover_segments_in(ctx, &folder.join(SEGMENTS_FOLDER)).await?;
    }
    Ok(())
}

async fn remove_leftover_segments_in(ctx: &AppContext, parent: &Path) -> Result<()> {
    let Ok(mut entries) = tokio::fs::read_dir(parent).await else {
        return Ok(());
    };
    while let Some(entry) = entries
        .next_entry()
        .await?
    {
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| Uuid::parse_str(name).ok())
        else {
            continue;
        };
        let finished = RecordingTimer::get_by_id(&ctx.db, id)
            .await?
            .is_some_and(|t| t.status == RecordingStatus::Completed);
        // Segments that could not be joined are the recording itself.
        let is_recording = db::Media::get_by_id(&ctx.db, &id)
            .await?
            .and_then(|m| m.stream_info)
            .is_some_and(|si| {
                matches!(
                    si.descriptor,
                    crate::stream::StreamDescriptor::Local(path)
                        if path.starts_with(entry.path())
                )
            });
        if finished && !is_recording {
            tokio::fs::remove_dir_all(entry.path()).await?;
        }
    }
    Ok(())
}

/// Deletes recording `id` with its file, stopping it if it still runs. `false` if there is no such recording.
pub async fn delete_recording(ctx: &AppContext, id: Uuid) -> Result<bool> {
    let Some(recording) = db::Media::get_by_id(&ctx.db, &id)
        .await?
        .filter(|m| m.kind == db::MediaKind::Recording)
    else {
        return Ok(false);
    };
    let recording = match &recording
        .stream_info
        .as_ref()
        .map(|si| &si.descriptor)
    {
        Some(crate::stream::StreamDescriptor::Http { .. }) => {
            ctx.recordings
                .stop_and_wait(id)
                .await;
            // Now with the file it became.
            db::Media::get_by_id(&ctx.db, &id)
                .await?
                .unwrap_or(recording)
        }
        _ => recording,
    };
    if let Some(crate::stream::StreamDescriptor::Local(path)) = recording
        .stream_info
        .as_ref()
        .map(|si| &si.descriptor)
    {
        // Segments that could not be joined are a folder of their own.
        let removed = match path.parent() {
            Some(dir)
                if path.ends_with(PLAYLIST)
                    && dir.ends_with(
                        id.simple()
                            .to_string(),
                    ) =>
            {
                tokio::fs::remove_dir_all(dir).await
            }
            _ => tokio::fs::remove_file(path).await,
        };
        match removed {
            Ok(()) => {}
            // Someone already removed it by hand.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("can't delete {}", path.display()));
            }
        }
    }
    let base = match RecordingTimer::get_by_id(&ctx.db, id).await? {
        Some(timer) => base_dir(ctx, &timer).await?,
        None => recordings_dir(ctx).await?,
    };
    db::Media::delete(&ctx.db, &id).await?;
    RecordingTimer::delete(&ctx.db, id).await?;
    let segments = segments_dir(&base, id);
    let _ = tokio::fs::remove_dir_all(segments).await;
    ctx.signals
        .emit(crate::signals::Event::LibraryChanged);
    Ok(true)
}

/// The recordings folder: the configured one, else `recordings` in the data
/// folder.
pub async fn recordings_dir(ctx: &AppContext) -> Result<PathBuf> {
    let configured = db::Settings::get_live_tv_config(&ctx.db)
        .await?
        .recording_path
        .filter(|p| {
            !p.trim()
                .is_empty()
        });
    Ok(match configured {
        Some(path) => PathBuf::from(path),
        None => ctx
            .config
            .data_dir
            .join("recordings"),
    })
}

/// The recordings folder `timer` was started in, else the one of now.
async fn base_dir(ctx: &AppContext, timer: &RecordingTimer) -> Result<PathBuf> {
    match &timer.folder {
        Some(folder) => Ok(PathBuf::from(folder)),
        None => recordings_dir(ctx).await,
    }
}

/// Whether a recording is still segments: it runs, or they could not be joined.
pub fn is_segmented(descriptor: &crate::stream::StreamDescriptor) -> bool {
    match descriptor {
        crate::stream::StreamDescriptor::Http { .. } => true,
        crate::stream::StreamDescriptor::Local(path) => path.ends_with(PLAYLIST),
        _ => false,
    }
}

/// Where a recording's segments are until it is finished.
pub fn segments_dir(base: &Path, timer_id: Uuid) -> PathBuf {
    base.join(SEGMENTS_FOLDER)
        .join(
            timer_id
                .simple()
                .to_string(),
        )
}

/// What ffmpeg opens for the timer's channel, and the request headers it needs.
/// `failed` counts the attempts that failed since it last recorded something.
async fn channel_input(
    ctx: &AppContext,
    timer: &RecordingTimer,
    failed: usize,
) -> Result<(String, Option<String>)> {
    let mut channel = timer
        .channel(&ctx.db)
        .await?
        .ok_or_else(|| anyhow!("channel {} no longer exists", timer.channel_name))?;
    if !crate::addons::claim_live_connection(ctx, &channel, timer.id).await {
        bail!("all connections of the IPTV account are in use");
    }
    let source = if channel
        .stream_info
        .is_some()
    {
        channel
    } else {
        // An add-on's channel gets its streams when it is played. Their links
        // expire, so a failed one is not tried again without asking anew, and
        // the next attempt takes the next stream.
        if failed > 0 {
            db::Media::invalidate_streams(&ctx.db, channel.id).await?;
        }
        ctx.addons
            .refresh_streams(&mut channel, ctx, timer.user_id)
            .await?;
        let mut streams = channel
            .streams(&ctx.db)
            .await?;
        streams.retain(|s| {
            s.stream_info
                .is_some()
        });
        if streams.is_empty() {
            bail!("no streams found for channel {}", channel.title);
        }
        let pick = failed % streams.len();
        streams.swap_remove(pick)
    };
    let info = source
        .stream_info
        .as_ref()
        .ok_or_else(|| anyhow!("{} has no stream", source.title))?;
    Ok((
        info.descriptor
            .server_input(
                source.id,
                ctx.config
                    .port,
            ),
        info.descriptor
            .request_headers_string(),
    ))
}

/// `recorded` is what earlier attempts got, in seconds.
fn ffmpeg_args(
    input: &str,
    headers: Option<&str>,
    dir: &Path,
    recorded: f64,
) -> Vec<String> {
    let mut args: Vec<String> = [
        "-hide_banner",
        "-nostats",
        "-v",
        "error",
        // Live streams start between keyframes.
        "-analyzeduration",
        "10000000",
        "-probesize",
        "20000000",
        "-fflags",
        "+genpts",
    ]
    .map(String::from)
    .into();
    add_hls_extension_compat_args(&mut args, input, false);
    args.extend(
        ffmpeg_http_input_args(input)
            .iter()
            .map(|a| a.to_string()),
    );
    if let Some(headers) = headers {
        args.extend(["-headers".into(), headers.into()]);
    }
    args.extend(["-i".into(), input.into()]);
    args.extend(
        [
            "-map",
            "0:v:0?",
            "-map",
            "0:a?",
            "-c",
            "copy",
            // Broadcasts start most groups of pictures without the parameter
            // sets, and a segment cut there can't be played on its own.
            "-bsf:v",
            "dump_extra=freq=keyframe",
            "-f",
            "hls",
            "-hls_playlist_type",
            "event",
            "-hls_time",
        ]
        .map(String::from),
    );
    args.push(SEGMENT_SECS.to_string());
    // Timestamps go on where the last attempt stopped: a player that watches
    // while it records has a playlist that can't tell it of a later break.
    if recorded > 0.0 {
        args.extend(["-output_ts_offset".into(), format!("{recorded:.3}")]);
    }
    // `append_list` goes on after what an earlier attempt wrote, and
    // `omit_endlist` keeps the playlist open until the recording is over.
    args.extend([
        "-hls_flags".into(),
        "append_list+omit_endlist".into(),
        "-hls_segment_filename".into(),
        dir.join("segment_%06d.ts")
            .to_string_lossy()
            .into_owned(),
        dir.join(PLAYLIST)
            .to_string_lossy()
            .into_owned(),
    ]);
    args
}

/// Asks ffmpeg to finish its segment and exit, and kills it if it doesn't.
async fn stop_ffmpeg(mut child: Child) {
    // ffmpeg reads `q` only once it is recording. A signal also stops it while
    // it is still opening the stream, which can take ten seconds.
    #[cfg(unix)]
    if let Some(pid) = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
    {
        // SAFETY: the child has not been waited for, so the pid is still its own.
        unsafe { libc::kill(pid, libc::SIGINT) };
    }
    #[cfg(not(unix))]
    if let Some(mut stdin) = child
        .stdin
        .take()
    {
        let _ = stdin
            .write_all(b"q\n")
            .await;
    }
    if tokio::time::timeout(STOP_TIMEOUT, child.wait())
        .await
        .is_err()
    {
        let _ = child
            .kill()
            .await;
    }
}

/// How many finished segments the recording has.
async fn segment_count(dir: &Path) -> usize {
    let playlist = tokio::fs::read_to_string(dir.join(PLAYLIST))
        .await
        .unwrap_or_default();
    segment_lengths(&playlist).count()
}

async fn recorded_secs(dir: &Path) -> f64 {
    let playlist = tokio::fs::read_to_string(dir.join(PLAYLIST))
        .await
        .unwrap_or_default();
    segment_lengths(&playlist).sum()
}

fn segment_lengths(playlist: &str) -> impl Iterator<Item = f64> {
    playlist
        .lines()
        .filter_map(|line| {
            line.strip_prefix("#EXTINF:")?
                .split(',')
                .next()?
                .trim()
                .parse()
                .ok()
        })
}

/// Whether the recording in `dir` is over, and only has to be joined.
async fn is_closed(dir: &Path) -> bool {
    tokio::fs::read_to_string(dir.join(PLAYLIST))
        .await
        .is_ok_and(|playlist| playlist.contains("#EXT-X-ENDLIST"))
}

/// Turns the segments into one Matroska file. If that fails the segments are
/// the recording. `None` if the server stops first: a long recording takes
/// longer to join than a server gets to stop.
async fn finish(
    base: &Path,
    dir: &Path,
    timer: &RecordingTimer,
    shutdown: &CancellationToken,
) -> Result<Option<PathBuf>> {
    let playlist_path = dir.join(PLAYLIST);
    let playlist = tokio::fs::read_to_string(&playlist_path).await?;
    let recorded: f64 = segment_lengths(&playlist).sum();
    // An open playlist is a live one to ffmpeg, which would wait for more.
    if !playlist.contains("#EXT-X-ENDLIST") {
        tokio::fs::write(&playlist_path, format!("{playlist}#EXT-X-ENDLIST\n")).await?;
    }
    let partial = dir.join("recording.mkv.part");
    let mut joined = tokio::select! {
        joined = remux(dir, &playlist, &partial, recorded) => joined,
        _ = shutdown.cancelled() => return Ok(None),
    };
    let mut target = PathBuf::new();
    if joined.is_ok() {
        match move_to_free_path(&partial, base, &file_stem(timer)).await {
            Ok(path) => target = path,
            Err(error) => joined = Err(error),
        }
    }
    match joined {
        Ok(()) => Ok(Some(target)),
        Err(error) => {
            warn!(timer = %timer.id, error = %format!("{error:#}"), "could not join the recorded segments, keeping them");
            let _ = tokio::fs::remove_file(&partial).await;
            Ok(Some(playlist_path))
        }
    }
}

/// The playlist cut where the stream broke off, each part a playlist of its
/// own.
fn unbroken_parts(playlist: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    for line in playlist.lines() {
        if line == "#EXT-X-DISCONTINUITY" {
            parts.push(String::new());
        } else if let Some(part) = parts.last_mut()
            && (line.starts_with("#EXTINF:")
                || !(line.is_empty() || line.starts_with('#')))
        {
            part.push_str(line);
            part.push('\n');
        }
    }
    parts.retain(|part| !part.is_empty());
    parts
        .into_iter()
        .map(|part| {
            format!(
                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{SEGMENT_SECS}\n\
                 {part}#EXT-X-ENDLIST\n"
            )
        })
        .collect()
}

/// Joins the segments in `dir` into `partial`. Each unbroken part is an input of
/// its own: a break cuts off an audio frame, and read as one stream ffmpeg
/// glues that to the next part and gives up on the damaged result.
async fn remux(
    dir: &Path,
    playlist: &str,
    partial: &Path,
    recorded: f64,
) -> Result<()> {
    async {
        let mut list = String::from("ffconcat version 1.0\n");
        for (i, part) in unbroken_parts(playlist)
            .iter()
            .enumerate()
        {
            let name = format!("part_{i}.m3u8");
            tokio::fs::write(dir.join(&name), part).await?;
            list.push_str(&format!("file '{name}'\n"));
        }
        let list_path = dir.join("parts.txt");
        tokio::fs::write(&list_path, list).await?;
        let output = Command::new(crate::tools::ffmpeg())
            .args(["-hide_banner", "-nostats", "-v", "error", "-nostdin", "-y"])
            // A segment that starts with damaged packets must not end the file.
            .args(["-fflags", "+genpts+discardcorrupt"])
            .args(["-f", "concat", "-safe", "0", "-i"])
            .arg(&list_path)
            .args(["-map", "0", "-c", "copy", "-f", "matroska"])
            .arg(partial)
            .kill_on_drop(true)
            .output()
            .await?;
        ensure!(
            output
                .status
                .success(),
            "ffmpeg: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let written = duration(partial).await?;
        ensure!(
            covers(written, recorded),
            "the file has {written:.0} of {recorded:.0} seconds"
        );
        Ok(())
    }
    .await
}

/// Whether a file of `written` seconds holds all of a `recorded` seconds long
/// recording. Segment lengths are rounded, and a break in the stream can take
/// a few seconds from the total.
fn covers(written: f64, recorded: f64) -> bool {
    written >= recorded * 0.95 - 5.0
}

async fn duration(path: &Path) -> Result<f64> {
    let output = Command::new(crate::tools::ffprobe())
        .args(["-v", "error", "-show_entries", "format=duration"])
        .args(["-of", "csv=p=0"])
        .arg(path)
        .kill_on_drop(true)
        .output()
        .await?;
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .context("ffprobe found no duration")
}

/// `Title - Episode S01E02 2026-12-22 20-30`, safe as a file name everywhere.
fn file_stem(timer: &RecordingTimer) -> String {
    let clean = |text: &str| {
        text.chars()
            .map(|c| match c {
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => ' ',
                c if c.is_control() => ' ',
                c => c,
            })
            .take(50)
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut title = clean(&timer.title);
    let episode = clean(
        timer
            .episode_title
            .as_deref()
            .unwrap_or_default(),
    );
    // File systems stop at 255 bytes, and a character takes up to four.
    if !episode.is_empty() && title.len() + episode.len() <= 210 {
        title = format!("{title} - {episode}");
    }
    let title = title.trim_matches(['.', ' ']);
    let title = if title.is_empty() { "Recording" } else { title };
    let number = match (timer.season, timer.episode) {
        (Some(season), Some(episode)) => format!(" S{season:02}E{episode:02}"),
        _ => String::new(),
    };
    let start = timer
        .start_at
        .and_utc()
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H-%M");
    format!("{title}{number} {start}")
}

/// Moves `file` to [`free_path`]. One at a time: two recordings with the same
/// title and start would both find the same name free.
async fn move_to_free_path(file: &Path, base: &Path, stem: &str) -> Result<PathBuf> {
    static NAMING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one_at_a_time = NAMING
        .lock()
        .await;
    let target = free_path(base, stem).await;
    tokio::fs::rename(file, &target).await?;
    Ok(target)
}

/// `<stem>.mkv` in `base`, numbered if that exists.
async fn free_path(base: &Path, stem: &str) -> PathBuf {
    let mut path = base.join(format!("{stem}.mkv"));
    let mut n = 2;
    while tokio::fs::try_exists(&path)
        .await
        .unwrap_or(false)
    {
        path = base.join(format!("{stem} ({n}).mkv"));
        n += 1;
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_lengths_come_from_the_playlist() {
        let playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:7\n#EXTINF:6.006000,\n\
                        segment_000000.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:3.5,\n\
                        segment_000001.ts\n";
        assert_eq!(segment_lengths(playlist).collect::<Vec<_>>(), [6.006, 3.5]);
        assert_eq!(segment_lengths("").count(), 0);
    }

    /// 12 seconds recorded in two segments and 20 to go: the player sees a
    /// finished video of 32 seconds or a little more.
    #[test]
    fn a_running_recording_looks_as_long_as_it_will_be() {
        let recorded = "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-DISCONTINUITY\n\
                        #EXTINF:5.0,\nsegment_000000.ts\n#EXTINF:7.0,\nsegment_000001.ts\n";
        let playlist = playable_playlist(recorded, 20.0, "t");
        assert!(playlist.contains("#EXT-X-PLAYLIST-TYPE:VOD\n"));
        assert!(
            playlist.ends_with("5.ts?token=t\n#EXT-X-ENDLIST\n"),
            "{playlist}"
        );
        assert!(playlist.contains("#EXT-X-TARGETDURATION:7\n"));
        assert_eq!(segment_lengths(&playlist).sum::<f64>(), 36.0);
        // Over: only what is there.
        let done = playable_playlist(recorded, 0.0, "t");
        assert_eq!(segment_lengths(&done).sum::<f64>(), 12.0);
    }

    #[tokio::test]
    async fn cleaning_up_only_removes_segments_of_finished_recordings() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let folder = tempfile::tempdir().unwrap();
        db::Settings::set_live_tv_config(
            &ctx.db,
            &crate::api::LiveTvOptions {
                recording_path: Some(
                    folder
                        .path()
                        .to_string_lossy()
                        .into_owned(),
                ),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let segments = |id| {
            let dir = segments_dir(folder.path(), id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("segment_000000.ts"), "x").unwrap();
            dir
        };
        let tomorrow = Utc::now().naive_utc() + chrono::Duration::days(1);
        let mut dirs = HashMap::new();
        for status in [
            RecordingStatus::Completed,
            RecordingStatus::InProgress,
            RecordingStatus::Error,
        ] {
            let timer = RecordingTimer {
                status,
                // Ahead, so the server's own scheduler leaves it alone.
                start_at: tomorrow,
                end_at: tomorrow + chrono::Duration::hours(1),
                ..Default::default()
            };
            timer
                .insert(&ctx.db)
                .await
                .unwrap();
            dirs.insert(status.to_string(), segments(timer.id));
        }
        // Of a server with another database.
        let unknown = segments(Uuid::new_v4());

        remove_leftover_segments(ctx)
            .await
            .unwrap();

        assert!(!dirs["completed"].exists());
        assert!(dirs["in_progress"].exists());
        assert!(dirs["error"].exists());
        assert!(unknown.exists());
    }

    /// Two recordings on an account with one connection: the one that waits
    /// doesn't keep the other from starting.
    #[tokio::test]
    async fn a_recording_that_waits_uses_no_connection() {
        let service = RecordingService::default();
        let (addon, first, second) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for id in [first, second] {
            service
                .inner
                .running
                .lock()
                .unwrap()
                .insert(
                    id,
                    Running {
                        stop: CancellationToken::new(),
                        task: tokio::spawn(async {}),
                        connection: None,
                    },
                );
        }
        assert_eq!(service.connections(addon), 0);
        assert!(service.claim_connection(first, addon, 1));
        assert!(!service.claim_connection(second, addon, 1));
        assert_eq!(service.connections(addon), 1);
        service.release_connection(first);
        assert!(service.claim_connection(second, addon, 1));
        // Someone watches on the only one.
        assert!(!service.claim_connection(first, addon, 0));
    }

    #[tokio::test]
    async fn two_recordings_with_the_same_name_get_their_own_file() {
        let folder = tempfile::tempdir().unwrap();
        let base = folder.path();
        let moves = (0..5).map(|i| {
            let file = base.join(format!("{i}.part"));
            std::fs::write(&file, i.to_string()).unwrap();
            async move { move_to_free_path(&file, base, "News").await }
        });
        let paths: HashSet<PathBuf> = futures::future::join_all(moves)
            .await
            .into_iter()
            .map(|path| path.unwrap())
            .collect();
        assert_eq!(paths.len(), 5);
        assert!(
            paths
                .iter()
                .all(|p| p.exists())
        );
    }

    /// Stopped before its first segment it is over, and doesn't start again.
    #[tokio::test]
    async fn a_recording_stopped_before_it_has_anything_is_cancelled() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let folder = tempfile::tempdir().unwrap();
        let now = Utc::now().naive_utc();
        let timer = RecordingTimer {
            // Planned for later, so the app's own scheduler leaves it alone.
            start_at: now + chrono::Duration::hours(1),
            end_at: now + chrono::Duration::hours(2),
            folder: Some(
                folder
                    .path()
                    .to_string_lossy()
                    .into_owned(),
            ),
            ..Default::default()
        };
        timer
            .insert(&ctx.db)
            .await
            .unwrap();
        let stop = CancellationToken::new();
        stop.cancel();
        RecordingService::default()
            .record(ctx, timer.clone(), stop)
            .await
            .unwrap();
        let timer = RecordingTimer::get_by_id(&ctx.db, timer.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(timer.status, RecordingStatus::Cancelled);
    }

    /// The recordings folder can't be written to, as when a disk isn't mounted
    /// yet: the programme is still on, so it is tried again.
    #[tokio::test]
    async fn a_recording_that_cannot_start_yet_is_not_given_up() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        ctx.recordings
            .shutdown()
            .await;
        let file = tempfile::NamedTempFile::new().unwrap();
        let now = Utc::now().naive_utc();
        let mut ids = Vec::new();
        for end_at in [
            now + chrono::Duration::hours(1),
            now - chrono::Duration::minutes(1),
        ] {
            let timer = RecordingTimer {
                start_at: now - chrono::Duration::minutes(5),
                end_at,
                folder: Some(
                    file.path()
                        .to_string_lossy()
                        .into_owned(),
                ),
                ..Default::default()
            };
            timer
                .insert(&ctx.db)
                .await
                .unwrap();
            ids.push(timer.id);
        }
        let service = RecordingService::default();
        service
            .start_due(ctx)
            .await
            .unwrap();
        service
            .shutdown()
            .await;
        let mut statuses = Vec::new();
        for id in ids {
            statuses.push(
                RecordingTimer::get_by_id(&ctx.db, id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
            );
        }
        assert_eq!(
            statuses,
            [RecordingStatus::InProgress, RecordingStatus::Error]
        );
    }

    /// Someone stopped it and the server went down while joining it: it is
    /// finished after the restart, not recorded further.
    #[tokio::test]
    async fn a_stopped_recording_does_not_go_on_after_a_restart() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        ctx.recordings
            .shutdown()
            .await;
        let folder = tempfile::tempdir().unwrap();
        let now = Utc::now().naive_utc();
        let timer = RecordingTimer {
            start_at: now - chrono::Duration::minutes(5),
            end_at: now + chrono::Duration::hours(1),
            status: RecordingStatus::InProgress,
            folder: Some(
                folder
                    .path()
                    .to_string_lossy()
                    .into_owned(),
            ),
            ..Default::default()
        };
        timer
            .insert(&ctx.db)
            .await
            .unwrap();
        let dir = segments_dir(folder.path(), timer.id);
        std::fs::create_dir_all(&dir).unwrap();
        // The segment is missing, so joining fails and the segments are kept.
        let playlist = "#EXTM3U\n#EXTINF:6.0,\nsegment_000000.ts\n#EXT-X-ENDLIST\n";
        std::fs::write(dir.join(PLAYLIST), playlist).unwrap();

        let finished = tokio::time::timeout(
            Duration::from_secs(30),
            RecordingService::default().record(
                ctx,
                timer.clone(),
                CancellationToken::new(),
            ),
        )
        .await
        .expect("it does not record any further");
        finished.unwrap();
        let timer = RecordingTimer::get_by_id(&ctx.db, timer.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(timer.status, RecordingStatus::Completed);
    }

    /// An add-on's channel has no stream of its own, only those fetched for it.
    #[tokio::test]
    async fn an_addon_channel_records_one_of_its_streams() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let mut channel = db::Media {
            title: "One".into(),
            kind: db::MediaKind::TvChannel,
            streams_refreshed_at: Some(Utc::now().naive_utc()),
            ..Default::default()
        };
        channel
            .save(&ctx.db)
            .await
            .unwrap();
        let timer = RecordingTimer {
            channel_id: channel.id,
            ..Default::default()
        };
        assert!(
            channel_input(ctx, &timer, 0)
                .await
                .unwrap_err()
                .to_string()
                .starts_with("no streams found")
        );
        let mut stream = db::Media {
            title: "FHD".into(),
            kind: db::MediaKind::Stream,
            parent_id: Some(channel.id),
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::http(
                    "http://tv.example/1.ts",
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        stream
            .save(&ctx.db)
            .await
            .unwrap();
        let (input, _) = channel_input(ctx, &timer, 0)
            .await
            .unwrap();
        assert_eq!(input, "http://tv.example/1.ts");
    }

    #[test]
    fn a_playback_token_only_opens_its_recording() {
        let id = Uuid::new_v4();
        assert!(is_playback_token(id, &playback_token(id)));
        assert!(!is_playback_token(Uuid::new_v4(), &playback_token(id)));
        assert!(!crate::stream::is_stream_link_token(
            id,
            &playback_token(id)
        ));
    }

    #[test]
    fn a_playlist_is_cut_where_the_stream_broke() {
        // ffmpeg starts every attempt with a discontinuity, the first too.
        let playlist = "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-DISCONTINUITY\n\
                        #EXTINF:2.8,\na.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:6,\nb.ts\n\
                        #EXTINF:1.5,\nc.ts\n#EXT-X-ENDLIST\n";
        let parts = unbroken_parts(playlist);
        assert_eq!(parts.len(), 2);
        assert!(parts[0].ends_with("#EXTINF:2.8,\na.ts\n#EXT-X-ENDLIST\n"));
        assert!(
            parts[1]
                .ends_with("#EXTINF:6,\nb.ts\n#EXTINF:1.5,\nc.ts\n#EXT-X-ENDLIST\n")
        );
    }

    #[test]
    fn a_file_that_misses_part_of_the_recording_is_not_accepted() {
        assert!(covers(3600.0, 3600.0));
        assert!(covers(3590.0, 3600.0));
        assert!(!covers(1800.0, 3600.0));
        // A few seconds is all there is to a very short one.
        assert!(covers(2.0, 6.0));
    }

    #[test]
    fn a_file_name_has_no_characters_a_file_system_refuses() {
        let timer = RecordingTimer {
            title: "../AC/DC: Live?  \u{7}".into(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        };
        let stem = file_stem(&timer);
        assert!(stem.starts_with("AC DC Live S01E02 "), "{stem}");
        let blank = RecordingTimer {
            title: "???".into(),
            ..Default::default()
        };
        assert!(file_stem(&blank).starts_with("Recording "));
        let long = "\u{1f3c8}".repeat(60);
        for (episode, start) in [
            ("Everton / Arsenal", "Cup - Everton Arsenal 2"),
            (long.as_str(), "Cup - \u{1f3c8}"),
        ] {
            let mut timer = RecordingTimer {
                title: "Cup".into(),
                episode_title: Some(episode.into()),
                ..Default::default()
            };
            assert!(file_stem(&timer).starts_with(start));
            timer.title = long.clone();
            assert!(file_stem(&timer).len() < 240);
        }
    }

    #[test]
    fn ffmpeg_goes_on_in_the_same_playlist() {
        let args = ffmpeg_args(
            "http://tv.example/live/1.ts",
            Some("User-Agent: x\r\n"),
            Path::new("/r"),
            0.0,
        );
        let value = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .map(|i| args[i + 1].as_str())
        };
        assert_eq!(value("-hls_flags"), Some("append_list+omit_endlist"));
        assert_eq!(value("-headers"), Some("User-Agent: x\r\n"));
        assert_eq!(value("-bsf:v"), Some("dump_extra=freq=keyframe"));
        assert_eq!(value("-i"), Some("http://tv.example/live/1.ts"));
        assert_eq!(
            args.last()
                .map(String::as_str),
            Some("/r/index.m3u8")
        );
        // Options only ffmpeg's HLS reader knows.
        assert_eq!(value("-extension_picky"), None);
        let hls =
            ffmpeg_args("http://tv.example/live.m3u8", None, Path::new("/r"), 12.5);
        assert!(hls.contains(&"-extension_picky".to_string()));
        // A later attempt goes on in time as well.
        assert_eq!(value("-output_ts_offset"), None);
        assert!(hls.contains(&"12.500".to_string()));
    }

    /// A live channel whose stream breaks off every `secs` seconds.
    async fn breaking_channel(secs: u32) -> String {
        use axum::{body::Body, response::IntoResponse, routing::get};
        let app = axum::Router::new().route(
            "/live.ts",
            get(move || async move {
                let mut child = Command::new(crate::tools::ffmpeg())
                    .args(["-v", "error", "-re", "-f", "lavfi", "-i"])
                    .arg("testsrc=size=320x180:rate=25")
                    .args(["-re", "-f", "lavfi", "-i", "sine=440"])
                    .args(["-t", &secs.to_string()])
                    .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "25"])
                    .args(["-pix_fmt", "yuv420p", "-c:a", "aac"])
                    .args(["-f", "mpegts", "pipe:1"])
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                let out = child
                    .stdout
                    .take()
                    .unwrap();
                tokio::spawn(async move {
                    child
                        .wait()
                        .await
                });
                Body::from_stream(tokio_util::io::ReaderStream::new(out))
                    .into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let url = format!(
            "http://{}/live.ts",
            listener
                .local_addr()
                .unwrap()
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        url
    }

    /// The whole thing with a real ffmpeg: the stream breaks, the server
    /// restarts halfway, and it still ends as one playable file.
    #[tokio::test]
    #[ignore = "needs ffmpeg and takes a minute"]
    async fn a_recording_survives_a_broken_stream_and_a_restart() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = guard
            .0
            .clone();
        // The app's own recorder would record the timer too.
        ctx.recordings
            .shutdown()
            .await;
        let folder = tempfile::tempdir().unwrap();
        db::Settings::set_live_tv_config(
            &ctx.db,
            &crate::api::LiveTvOptions {
                recording_path: Some(
                    folder
                        .path()
                        .to_string_lossy()
                        .into_owned(),
                ),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut channel = db::Media {
            title: "One".into(),
            kind: db::MediaKind::TvChannel,
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::http(
                    breaking_channel(14).await,
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        channel
            .save(&ctx.db)
            .await
            .unwrap();
        let now = Utc::now().naive_utc();
        let timer = RecordingTimer {
            channel_id: channel.id,
            title: "Broken".into(),
            start_at: now,
            end_at: now + chrono::Duration::seconds(60),
            ..Default::default()
        };
        timer
            .insert(&ctx.db)
            .await
            .unwrap();

        let before = RecordingService::default();
        before.spawn(ctx.clone());
        tokio::time::sleep(Duration::from_secs(28)).await;
        before
            .shutdown()
            .await;
        let paused = RecordingTimer::get_by_id(&ctx.db, timer.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(paused.status, RecordingStatus::InProgress);
        let so_far = segment_count(&segments_dir(folder.path(), timer.id)).await;
        assert!(so_far > 0);

        let after = RecordingService::default();
        after.spawn(ctx.clone());
        let mut done = paused;
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            done = RecordingTimer::get_by_id(&ctx.db, timer.id)
                .await
                .unwrap()
                .unwrap();
            if !done.is_active() {
                break;
            }
        }
        assert_eq!(done.status, RecordingStatus::Completed, "{done:?}");
        let path = PathBuf::from(
            done.path
                .unwrap(),
        );
        assert_eq!(
            path.extension()
                .unwrap(),
            "mkv"
        );
        let length = duration(&path)
            .await
            .unwrap();
        assert!((30.0..62.0).contains(&length), "{length}");
        assert!(!segments_dir(folder.path(), timer.id).exists());

        let recording = db::Media::get_by_id(&ctx.db, &timer.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recording.kind, db::MediaKind::Recording);
        assert_eq!(recording.title, "Broken");
        assert!(
            recording
                .runtime
                .is_some_and(|secs| secs >= 30)
        );
        assert!(
            delete_recording(&ctx, timer.id)
                .await
                .unwrap()
        );
        assert!(!path.exists());
    }
}
