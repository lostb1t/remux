//! Jellyfin's trickplay pictures (the previews over the seek bar). They are
//! made in the background when a film or episode is played, and announced to
//! clients beforehand, so they already work on the first play.
//!
//! Only for streams of an addon with `seek_previews` on, and never for
//! torrents: the file is read a second time from start to end. A stream's
//! sheets live in `cache/seek-previews/{stream id}/{n}.jpg`: its id follows
//! from its addon and file, so nothing has to be stored in the database.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use remux_sdks::remux::ResourceType;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::{
    AppContext,
    addons::Addon,
    api,
    common::HideConsole,
    db,
    errors::LogErr,
    services::StreamService,
    signals::{Event, EventType, PlaybackContext, Subscriber},
    stream::StreamDescriptor,
};

pub const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;
/// Pictures per row and column of a sheet. Smaller than Jellyfin's 10, so the
/// first sheets are there soon after the play starts.
const TILES: u32 = 5;
const INTERVAL_SECS: i64 = 10;
const TICKS_PER_SEC: i64 = 10_000_000;
/// Longest one file may take, so a hanging network mount can't block the queue.
const MAKE_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// How often to check that the title is still being played.
const STOP_CHECK: Duration = Duration::from_secs(5);
/// Marks a finished set; holds the [`Source::fingerprint`] it was made of.
const DONE: &str = "done";

pub type Manifest = HashMap<String, HashMap<String, api::TrickplayInfoDto>>;

pub fn root_dir(data_dir: &Path) -> PathBuf {
    data_dir
        .join("cache")
        .join("seek-previews")
}

/// Whether `stream` gets seek previews: its addon has them on, and it is a file
/// ffmpeg can read from start to end.
pub fn supports(ctx: &AppContext, stream: &db::Media) -> bool {
    let Some(info) = &stream.stream_info else {
        return false;
    };
    let readable = match &info.descriptor {
        StreamDescriptor::Local(_) | StreamDescriptor::Opendal { .. } => true,
        StreamDescriptor::Http { url, .. } => {
            !crate::playback::engine::is_hls_input_url(url) && !stream.probes_as_hls()
        }
        StreamDescriptor::Torrent { .. } | StreamDescriptor::Rtsp { .. } => false,
    };
    readable
        && info
            .addon_id
            .and_then(|id| {
                ctx.addons
                    .get(id)
            })
            .is_some_and(|addon| {
                addon
                    .row
                    .seek_previews
            })
}

/// Jellyfin's `Trickplay` entry of one source, or `None` without a length.
pub fn manifest_entry(
    run_time_ticks: Option<i64>,
) -> Option<HashMap<String, api::TrickplayInfoDto>> {
    let ticks = run_time_ticks.filter(|t| *t > 0)?;
    let interval = INTERVAL_SECS * TICKS_PER_SEC;
    let pictures = (ticks + interval - 1) / interval;
    Some(HashMap::from([(
        WIDTH.to_string(),
        api::TrickplayInfoDto {
            width: WIDTH as i32,
            height: HEIGHT as i32,
            tile_width: TILES as i32,
            tile_height: TILES as i32,
            thumbnail_count: pictures as i32,
            interval: (INTERVAL_SECS * 1000) as i32,
            // A sheet of about 150 kB for every 250 seconds.
            bandwidth: 5_000,
        },
    )]))
}

/// Fills Jellyfin's `Trickplay` field of the films and episodes in a list that
/// asks for it. Without its sources an item has one entry, for the one played
/// by default, which goes by the item's id.
pub async fn announce(
    db: &sqlx::SqlitePool,
    items: &mut [api::BaseItemDto],
    fields: Option<&[api::ItemFields]>,
) {
    if !fields.is_some_and(|f| f.contains(&api::ItemFields::Trickplay)) {
        return;
    }
    let ids = items
        .iter()
        .filter(|i| {
            i.trickplay
                .is_none()
                && matches!(i.type_, api::MediaType::Movie | api::MediaType::Episode)
        })
        .map(|i| i.id)
        .collect();
    let expected = expected_for(db, ids)
        .await
        .log_err("failed to look up seek previews")
        .unwrap_or_default();
    for item in items {
        if expected.contains(&item.id) {
            announce_as(item);
        }
    }
}

/// [`announce`] for the detail page of `title`, which may come back as one of
/// its versions (see `item_for_user`) and then goes by that version's id.
pub async fn announce_title(
    db: &sqlx::SqlitePool,
    title: Uuid,
    item: &mut api::BaseItemDto,
) {
    let expected = expected_for(db, vec![title])
        .await
        .log_err("failed to look up seek previews")
        .unwrap_or_default();
    if expected.contains(&title) {
        announce_as(item);
    }
}

fn announce_as(item: &mut api::BaseItemDto) {
    item.trickplay = manifest_entry(item.run_time_ticks).map(|entry| {
        HashMap::from([(
            item.id
                .simple()
                .to_string(),
            entry,
        )])
    });
}

/// The films and episodes among `ids` that can get seek previews. Jellyfin Web
/// plays an episode straight from a list, before its streams were ever asked
/// for. A folder's files are known from its scan; any other addon only tells
/// what it has once asked, so every title counts for it.
async fn expected_for(db: &sqlx::SqlitePool, ids: Vec<Uuid>) -> Result<HashSet<Uuid>> {
    let (folders, others): (Vec<Addon>, Vec<Addon>) = Addon::list(db)
        .await?
        .into_iter()
        .filter(|a| {
            a.seek_previews
                && a.enabled
                && a.resources
                    .contains(&ResourceType::Stream)
        })
        .partition(|a| {
            a.preset
                .kind
                .starts_with("opendal")
        });
    if !others.is_empty() {
        return Ok(ids
            .into_iter()
            .collect());
    }
    let mut found = HashSet::new();
    if folders.is_empty() {
        return Ok(found);
    }
    for chunk in ids.chunks(db::CHUNK_SIZE) {
        // A film is matched by its own ids, an episode by its series' and its
        // number, as `OpendalAddon::get_streams` does.
        let mut query = sqlx::QueryBuilder::new(
            "SELECT m.id FROM media m \
             JOIN media title ON title.id = \
                 CASE m.kind WHEN 'episode' THEN m.grandparent_id ELSE m.id END \
             WHERE m.id IN (",
        );
        let mut list = query.separated(", ");
        for id in chunk {
            list.push_bind(*id);
        }
        query.push(
            ") AND EXISTS (SELECT 1 FROM opendal_files f \
              WHERE (f.imdb_id = json_extract(title.external_ids, '$.imdb') \
                  OR f.local_key = json_extract(title.external_ids, '$.custom_stremio_id')) \
              AND f.media_kind = m.kind \
              AND (m.kind = 'movie' OR (f.season = m.parent_idx AND f.episode = m.idx)) \
              AND f.addon_id IN (",
        );
        let mut list = query.separated(", ");
        for addon in &folders {
            list.push_bind(addon.id);
        }
        query.push("))");
        found.extend(
            query
                .build_query_scalar::<Uuid>()
                .fetch_all(db)
                .await?,
        );
    }
    Ok(found)
}

/// What a request for a sheet gets.
#[derive(Debug, PartialEq, Eq)]
pub enum Sheet {
    Ready(Vec<u8>),
    /// Not made yet, or no longer kept.
    Pending,
    /// The finished set doesn't have it.
    Missing,
}

pub async fn sheet(root: &Path, stream_id: Uuid, number: u32) -> Sheet {
    let dir = root.join(stream_id.to_string());
    if let Ok(bytes) = tokio::fs::read(dir.join(format!("{number}.jpg"))).await {
        return Sheet::Ready(bytes);
    }
    if tokio::fs::try_exists(dir.join(DONE))
        .await
        .unwrap_or(false)
    {
        Sheet::Missing
    } else {
        Sheet::Pending
    }
}

/// Deletes the sets not made or played for `max_age`. Returns (sets, bytes).
pub fn clean_old_sets(root: &Path, now: SystemTime, max_age: Duration) -> (usize, u64) {
    let mut removed = (0, 0);
    for set in crate::tasks::iter_dir(root) {
        let files: Vec<std::fs::Metadata> = crate::tasks::iter_dir(set.path())
            .filter_map(|f| {
                f.metadata()
                    .ok()
            })
            .collect();
        let recent = files
            .iter()
            .chain(
                set.metadata()
                    .ok()
                    .as_ref(),
            )
            .filter_map(|m| {
                m.modified()
                    .ok()
            })
            .any(|at| {
                now.duration_since(at)
                    .map_or(true, |age| age <= max_age)
            });
        if recent {
            continue;
        }
        match std::fs::remove_dir_all(set.path()) {
            Ok(()) => {
                removed.0 += 1;
                removed.1 += files
                    .iter()
                    .map(|m| m.len())
                    .sum::<u64>();
            }
            Err(e) => {
                warn!(path = %set.path().display(), "failed to remove seek previews: {e}")
            }
        }
    }
    removed
}

/// Makes the previews of a stream when it starts playing, one at a time, for
/// as long as someone plays the title.
pub struct SeekPreviewSubscriber {
    ctx: AppContext,
    turn: Arc<tokio::sync::Mutex<()>>,
    /// Streams waiting or being made, so a second play doesn't queue again.
    queued: Arc<Mutex<HashSet<Uuid>>>,
}

impl SeekPreviewSubscriber {
    pub fn new(ctx: AppContext) -> Self {
        Self {
            ctx,
            turn: Default::default(),
            queued: Default::default(),
        }
    }
}

#[async_trait]
impl Subscriber for SeekPreviewSubscriber {
    fn key(&self) -> &'static str {
        "seek_previews"
    }

    fn events(&self) -> &[EventType] {
        &[EventType::PlaybackStarted]
    }

    async fn handle(&self, event: Event) -> Result<()> {
        let Event::PlaybackStarted(play) = event else {
            return Ok(());
        };
        let Some((stream_id, source)) = played_source(&self.ctx, &play).await? else {
            return Ok(());
        };
        if !self
            .queued
            .lock()
            .unwrap()
            .insert(stream_id)
        {
            return Ok(());
        }
        let ctx = self
            .ctx
            .clone();
        let turn = self
            .turn
            .clone();
        let queued = self
            .queued
            .clone();
        tokio::spawn(async move {
            let _turn = turn
                .lock()
                .await;
            let playing = || {
                ctx.sessions
                    .get_all()
                    .iter()
                    .any(|s| s.item_id == play.media_id)
            };
            // Someone who skipped on meanwhile doesn't need them any more.
            if playing() {
                let dir = root_dir(
                    &ctx.config
                        .data_dir,
                )
                .join(stream_id.to_string());
                let stopped = async {
                    while playing() {
                        tokio::time::sleep(STOP_CHECK).await;
                    }
                };
                tokio::select! {
                    made = make(&source, &dir) => if let Err(e) = made {
                        warn!(%stream_id, "failed to make seek previews: {e:#}");
                    },
                    // Dropping `make` ends its ffmpeg.
                    _ = stopped => debug!(%stream_id, "playback stopped, so did its seek previews"),
                }
            }
            queued
                .lock()
                .unwrap()
                .remove(&stream_id);
        });
        Ok(())
    }
}

/// The stream `play` plays, when that gets seek previews.
async fn played_source(
    ctx: &AppContext,
    play: &PlaybackContext,
) -> Result<Option<(Uuid, Source)>> {
    // Not every client reports the play session it was given; the version its
    // device was last given says it then. The source itself comes last: it can
    // be a stream group, which only those two turn into a stream.
    let source = play
        .media_source_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok());
    let stream_id = [Some(play.media_id), source]
        .into_iter()
        .flatten()
        .find_map(|id| StreamService::selected_stream_for(ctx, &play.session_id, id))
        .or_else(|| {
            StreamService::selected_stream_id(
                ctx,
                Some(&play.device_id),
                play.media_id,
                source,
                None,
            )
        })
        .or(source);
    let Some(stream_id) = stream_id else {
        return Ok(None);
    };
    let Some(item) = db::Media::get_by_id(&ctx.db, &play.media_id).await? else {
        return Ok(None);
    };
    if !matches!(item.kind, db::MediaKind::Movie | db::MediaKind::Episode) {
        return Ok(None);
    }
    let Some(stream) = db::Media::get_by_id(&ctx.db, &stream_id).await? else {
        return Ok(None);
    };
    // A client can report a source of the title it played before this one.
    if stream.parent_id != Some(item.id) || !supports(ctx, &stream) {
        return Ok(None);
    }
    Ok(stream
        .stream_info
        .map(|info| {
            let source = match info.descriptor {
                StreamDescriptor::Local(file) => Source::File(file),
                descriptor => Source::Link {
                    url: crate::stream::proxy_link(
                        stream_id,
                        ctx.config
                            .port,
                    ),
                    size: info
                        .size
                        .filter(|_| {
                            matches!(descriptor, StreamDescriptor::Opendal { .. })
                        }),
                },
            };
            (stream_id, source)
        }))
}

/// What ffmpeg reads.
enum Source {
    File(PathBuf),
    /// Our own stream proxy, which knows the headers and credentials.
    Link {
        url: String,
        /// Of a file in a remote folder, where another one can take its place.
        size: Option<i64>,
    },
}

impl Source {
    fn input(&self) -> &std::ffi::OsStr {
        match self {
            Self::File(file) => file.as_os_str(),
            Self::Link { url, .. } => url.as_ref(),
        }
    }

    /// Tells a file apart from another one put in its place. An addon's link
    /// needs nothing: another file is another stream there.
    async fn fingerprint(&self) -> Result<String> {
        let file = match self {
            Self::File(file) => file,
            Self::Link { size, .. } => {
                return Ok(format!("stream {}", size.unwrap_or_default()));
            }
        };
        let meta = tokio::fs::metadata(file).await?;
        let modified = meta
            .modified()?
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        Ok(format!("{} {}", meta.len(), modified.as_secs()))
    }
}

/// Makes `source`'s sheets in `dir`, unless they are already there. A set left
/// unfinished (a restart, a failure) is made again from the start.
async fn make(source: &Source, dir: &Path) -> Result<()> {
    let fingerprint = source
        .fingerprint()
        .await?;
    let done = dir.join(DONE);
    if tokio::fs::read_to_string(&done)
        .await
        .is_ok_and(|made_of| made_of == fingerprint)
    {
        // Written again so the daily clean-up sees it is still in use.
        tokio::fs::write(&done, fingerprint).await?;
        return Ok(());
    }
    if tokio::fs::try_exists(dir).await? {
        tokio::fs::remove_dir_all(dir).await?;
    }
    tokio::fs::create_dir_all(dir).await?;

    debug!(dir = %dir.display(), "making seek previews");
    let started = std::time::Instant::now();
    let mut cmd = tokio::process::Command::new(crate::tools::ffmpeg());
    cmd.hide_console();
    cmd.args(ffmpeg_args(source, dir))
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let child = cmd
        .spawn()
        .context("failed to start ffmpeg")?;
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: a plain system call on the process just started.
        unsafe { libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, 19) };
    }
    let output = tokio::time::timeout(MAKE_TIMEOUT, child.wait_with_output())
        .await
        .context("ffmpeg took too long")??;
    if !output
        .status
        .success()
    {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "ffmpeg failed: {}",
            stderr
                .lines()
                .last()
                .unwrap_or_default()
        );
    }
    tokio::fs::write(&done, fingerprint).await?;
    info!(dir = %dir.display(), elapsed = ?started.elapsed(), "made seek previews");
    Ok(())
}

/// One low-priority thread that decodes key frames only. `eof_action=pass`
/// keeps the picture of a last interval that isn't full, which
/// [`manifest_entry`] counts as well.
fn ffmpeg_args(source: &Source, dir: &Path) -> Vec<std::ffi::OsString> {
    let filter = format!(
        "fps=1/{INTERVAL_SECS}:start_time=0:eof_action=pass,\
         scale={WIDTH}:{HEIGHT}:force_original_aspect_ratio=decrease,\
         pad={WIDTH}:{HEIGHT}:(ow-iw)/2:(oh-ih)/2,setsar=1,\
         tile={TILES}x{TILES}"
    );
    // ffmpeg reads the whole path as a pattern, so a `%` in it is doubled.
    let output = Path::new(
        &dir.to_string_lossy()
            .replace('%', "%%"),
    )
    .join("%d.jpg");
    let mut args: Vec<std::ffi::OsString> = [
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
        "-skip_frame",
        "nokey",
    ]
    .map(Into::into)
    .to_vec();
    if let Source::Link { url, .. } = source {
        args.extend(
            crate::playback::engine::ffmpeg_http_input_args(url)
                .iter()
                .map(Into::into),
        );
    }
    args.push("-i".into());
    args.push(
        source
            .input()
            .into(),
    );
    args.extend(
        [
            "-map",
            "0:V:0",
            "-an",
            "-sn",
            "-dn",
            "-vf",
            &filter,
            "-q:v",
            "5",
            "-f",
            "image2",
            // Renamed into place, so a sheet on disk is always whole.
            "-atomic_writing",
            "1",
            "-start_number",
            "0",
        ]
        .map(Into::into),
    );
    args.push(output.into());
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        integration_test::{
            auth_header_with_token, authenticated_server, new_test_server,
            seed_episode, seed_movie,
        },
        stream::StreamInfo,
    };

    async fn addon(ctx: &AppContext, kind: &str, seek_previews: bool) -> Uuid {
        let now = chrono::Utc::now().naive_utc();
        let row = Addon {
            id: Uuid::new_v4(),
            name: "Local".into(),
            preset: crate::addons::AddonPresetRef {
                kind: kind.into(),
                config: serde_json::json!({ "paths": ["/tmp"], "media_kind": "movie" })
                    .into(),
            },
            resources: vec![remux_sdks::remux::ResourceType::Stream],
            types: None,
            enabled: true,
            priority: 0,
            created_at: now,
            updated_at: now,
            system: false,
            is_default: true,
            http_redirect_stream: false,
            subtitle_extraction: false,
            probe_on_scan: false,
            seek_previews,
            service_filter: vec![],
        };
        row.insert(&ctx.db)
            .await
            .unwrap();
        ctx.addons
            .reload(&ctx.db, &ctx.config)
            .await
            .unwrap();
        row.id
    }

    async fn scanned_file(
        ctx: &AppContext,
        addon_id: Uuid,
        kind: &str,
        path: &str,
        imdb: &str,
        number: Option<(i64, i64)>,
    ) {
        sqlx::query(
            "INSERT INTO opendal_files (id, addon_id, media_kind, path, name, imdb_id, season, episode, scanned_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, CURRENT_TIMESTAMP)",
        )
        .bind(Uuid::new_v4())
        .bind(addon_id)
        .bind(kind)
        .bind(path)
        .bind(path)
        .bind(imdb)
        .bind(number.map(|n| n.0))
        .bind(number.map(|n| n.1))
        .execute(&ctx.db)
        .await
        .unwrap();
    }

    #[test]
    fn a_partly_filled_interval_counts_as_a_picture() {
        let entry = |secs: i64| {
            manifest_entry(Some(secs * TICKS_PER_SEC))
                .map(|e| e[&WIDTH.to_string()].thumbnail_count)
        };
        assert_eq!(entry(60), Some(6));
        assert_eq!(entry(61), Some(7));
        assert_eq!(entry(0), None);
        assert!(manifest_entry(None).is_none());
    }

    /// Every kind of list a client starts playback from.
    #[tokio::test]
    async fn lists_announce_the_titles_an_addon_can_have() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let movie = seed_movie(ctx).await;
        let episode = seed_episode(ctx).await;
        // Lists leave out what has no release date.
        sqlx::query(
            "UPDATE media SET runtime = 3600, released_at = '2002-06-02 00:00:00', \
             digital_released_at = '2002-06-02 00:00:00'",
        )
        .execute(&ctx.db)
        .await
        .unwrap();
        let ids = [movie.id, episode.id];
        let expected = async || {
            expected_for(&ctx.db, ids.to_vec())
                .await
                .unwrap()
        };

        let off = addon(ctx, "opendal-local", false).await;
        scanned_file(ctx, off, "movie", "/m/Heat.mkv", "tt0113277", None).await;
        assert!(
            expected()
                .await
                .is_empty(),
            "the addon's switch is off"
        );
        let on = addon(ctx, "opendal-local", true).await;
        scanned_file(ctx, on, "episode", "/s/2.mkv", "tt0306414", Some((1, 2))).await;
        assert!(
            expected()
                .await
                .is_empty(),
            "another episode doesn't count"
        );
        scanned_file(ctx, on, "episode", "/s/1.mkv", "tt0306414", Some((1, 1))).await;
        assert_eq!(expected().await, HashSet::from([episode.id]));
        scanned_file(ctx, on, "movie", "/m/Heat.mkv", "tt0113277", None).await;
        assert_eq!(expected().await, HashSet::from(ids));

        let auth =
            http::HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let series = episode
            .grandparent_id
            .unwrap();
        for (path, item) in [
            (format!("/items?ids={}", movie.id), &movie),
            (
                "/items?recursive=true&includeItemTypes=Movie".into(),
                &movie,
            ),
            (format!("/shows/{series}/episodes?"), &episode),
            (format!("/shows/nextup?seriesId={series}"), &episode),
        ] {
            for (fields, announced) in [("&fields=Trickplay", true), ("", false)] {
                let answer: serde_json::Value = server
                    .get(&format!("{path}{fields}"))
                    .add_header(http::header::AUTHORIZATION, auth.clone())
                    .await
                    .json();
                let key = item
                    .id
                    .simple()
                    .to_string();
                assert_eq!(answer["Items"][0]["Id"], key, "{path}");
                assert_eq!(
                    answer["Items"][0]["Trickplay"][&key]["320"].is_object(),
                    announced,
                    "{path}{fields}"
                );
            }
        }

        // As the detail page of Jellyfin Web asks for it.
        let answer: serde_json::Value = server
            .get(&format!("/items/{}?RemuxSkipSources=true", movie.id))
            .add_header(http::header::AUTHORIZATION, auth)
            .await
            .json();
        assert!(answer["Trickplay"].is_object());

        // Only the addon itself knows what it has.
        sqlx::query("DELETE FROM opendal_files")
            .execute(&ctx.db)
            .await
            .unwrap();
        addon(ctx, "stremio", true).await;
        assert_eq!(expected().await, HashSet::from(ids));
    }

    #[tokio::test]
    async fn torrents_and_playlists_get_no_previews() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let on = addon(ctx, "opendal-local", true).await;
        let off = addon(ctx, "opendal-local", false).await;
        let supported_as =
            |addon_id, descriptor, container: Option<api::VideoContainer>| {
                supports(
                    ctx,
                    &db::Media {
                        stream_info: Some(StreamInfo {
                            descriptor,
                            addon_id: Some(addon_id),
                            ..Default::default()
                        }),
                        probe_data: container.map(|container| api::MediaSourceInfo {
                            container: Some(container),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )
            };
        let supported = |addon_id, descriptor| supported_as(addon_id, descriptor, None);
        let http = StreamDescriptor::http;
        assert!(supported(on, http("https://example.com/a.mkv")));
        assert!(supported(on, StreamDescriptor::Local("/a.mkv".into())));
        assert!(!supported(off, http("https://example.com/a.mkv")));
        assert!(!supported(on, http("https://example.com/a.m3u8")));
        // A relay's link that turned out to be a playlist.
        let hls = api::VideoContainer::Other("hls".into());
        assert!(!supported_as(on, http("https://example.com/a"), Some(hls)));
        assert!(!supported(
            on,
            StreamDescriptor::Torrent {
                info_hash: "a".repeat(40),
                file_hint: None,
                file_idx: None,
                trackers: vec![],
            }
        ));
    }

    /// The streams of two files of `movie` in a folder with seek previews.
    async fn two_streams(ctx: &AppContext, movie: &mut db::Media) -> [Uuid; 2] {
        let addon_id = addon(ctx, "opendal-local", true).await;
        for name in ["1080p", "2160p"] {
            let path = format!("/nowhere/{name}.mkv");
            scanned_file(ctx, addon_id, "movie", &path, "tt0113277", None).await;
        }
        ctx.addons
            .refresh_streams(movie, ctx, None)
            .await
            .unwrap();
        sqlx::query_scalar(
            "SELECT id FROM media WHERE kind = 'stream' AND parent_id = ?",
        )
        .bind(movie.id)
        .fetch_all(&ctx.db)
        .await
        .unwrap()
        .try_into()
        .unwrap()
    }

    /// A client looks previews up by the id of the source it plays, which for
    /// a picked version is the version's own.
    #[tokio::test]
    async fn a_picked_version_is_announced_by_its_own_id() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let mut movie = seed_movie(ctx).await;
        let [_, picked] = two_streams(ctx, &mut movie).await;
        for id in [movie.id, picked] {
            for skip_sources in ["false", "true"] {
                let item: serde_json::Value = server
                    .get(&format!("/items/{id}"))
                    .add_query_param("RemuxSkipSources", skip_sources)
                    .add_header(
                        http::header::AUTHORIZATION,
                        auth_header_with_token(&token),
                    )
                    .await
                    .json();
                assert_eq!(
                    item["Id"],
                    id.simple()
                        .to_string()
                );
                let first = item["MediaSources"][0]["Id"]
                    .as_str()
                    .filter(|_| skip_sources == "false")
                    .unwrap_or(
                        item["Id"]
                            .as_str()
                            .unwrap(),
                    );
                assert!(
                    item["Trickplay"][first]["320"].is_object(),
                    "skip_sources={skip_sources}: {item}"
                );
            }
        }
    }

    #[tokio::test]
    async fn the_played_stream_is_found_without_a_play_session() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let mut movie = seed_movie(ctx).await;
        let [first, second] = two_streams(ctx, &mut movie).await;
        let episode = seed_episode(ctx).await;
        let played = async |title: &db::Media, source: Uuid| {
            let play = PlaybackContext {
                media_id: title.id,
                media_source_id: Some(source.to_string()),
                device_id: "tv".into(),
                session_id: "unknown".into(),
                ..Default::default()
            };
            played_source(ctx, &play)
                .await
                .unwrap()
                .map(|(id, _)| id)
        };
        assert_eq!(played(&movie, first).await, Some(first));
        // A stream group, for which PlaybackInfo picked the second stream.
        let group = Uuid::new_v4();
        assert_eq!(played(&movie, group).await, None);
        StreamService::save_device_selection(ctx, "tv", movie.id, group, second);
        assert_eq!(played(&movie, group).await, Some(second));
        assert_eq!(
            played(&episode, first).await,
            None,
            "another title's stream"
        );
    }

    #[test]
    fn only_sets_nobody_played_lately_are_deleted() {
        let root = tempfile::tempdir().unwrap();
        let old = SystemTime::now() - Duration::from_secs(40 * 24 * 3600);
        for (set, done_at) in [("played", SystemTime::now()), ("forgotten", old)] {
            let dir = root
                .path()
                .join(set);
            std::fs::create_dir(&dir).unwrap();
            for (name, at) in [("0.jpg", old), (DONE, done_at)] {
                std::fs::write(dir.join(name), "x").unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(dir.join(name))
                    .unwrap()
                    .set_modified(at)
                    .unwrap();
            }
        }
        let month = Duration::from_secs(30 * 24 * 3600);
        // Making the files just touched both folders themselves.
        let later = SystemTime::now() + Duration::from_secs(60);
        assert_eq!(clean_old_sets(root.path(), later, month), (0, 0));
        #[cfg(unix)]
        {
            std::fs::File::open(
                root.path()
                    .join("forgotten"),
            )
            .unwrap()
            .set_modified(old)
            .unwrap();
            assert_eq!(clean_old_sets(root.path(), later, month), (1, 2));
        }
        assert!(
            root.path()
                .join("played")
                .exists()
        );
    }

    /// The whole way with the real ffmpeg: announced on the item, 503 until
    /// it is played, then the sheet, and 404 past the end.
    #[tokio::test]
    async fn a_played_local_file_gets_its_previews() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir
            .path()
            .join("100% Heat.mkv");
        let made = std::process::Command::new(crate::tools::ffmpeg())
            .args([
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=640x360:rate=5",
                "-t",
                "751",
                "-g",
                "10",
            ])
            .arg(&file)
            .status();
        if !made.is_ok_and(|s| s.success()) {
            eprintln!("no ffmpeg, skipping");
            return;
        }

        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth =
            http::HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let addon_id = addon(ctx, "opendal-local", true).await;
        let mut movie = seed_movie(ctx).await;
        let path = file
            .to_string_lossy()
            .into_owned();
        scanned_file(ctx, addon_id, "movie", &path, "tt0113277", None).await;
        ctx.addons
            .refresh_streams(&mut movie, ctx, None)
            .await
            .unwrap();

        let item: serde_json::Value = server
            .get(&format!("/items/{}", movie.id))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .json();
        let source = item["MediaSources"][0]["Id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(item["Trickplay"][&source]["320"]["TileWidth"], TILES);

        let sheet = |n: u32| {
            server
                .get(&format!("/Videos/{}/Trickplay/{WIDTH}/{n}.jpg", movie.id))
                .add_query_param("MediaSourceId", &source)
                .add_header(http::header::AUTHORIZATION, auth.clone())
        };
        let refused = async |n: u32| {
            sheet(n)
                .expect_failure()
                .await
                .status_code()
        };
        assert_eq!(refused(0).await, 503);

        for path in ["/items/{}/playbackinfo", "/sessions/playing"] {
            server
                .post(
                    &path.replace(
                        "{}",
                        &movie
                            .id
                            .to_string(),
                    ),
                )
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .json(&serde_json::json!({
                    "ItemId": movie.id,
                    "MediaSourceId": source,
                    "PlaySessionId": "play-1",
                }))
                .await
                .assert_status_success();
        }
        let sets = root_dir(
            &ctx.config
                .data_dir,
        );
        let finished = || {
            crate::tasks::iter_dir(&sets).any(|set| {
                set.path()
                    .join(DONE)
                    .exists()
            })
        };
        for _ in 0..300 {
            if finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(finished(), "the previews were never finished");
        // 751 seconds: three full sheets of 250 and one with the last second.
        for n in 0..4 {
            let answer = sheet(n).await;
            assert_eq!(answer.header("content-type"), "image/jpeg");
            assert!(
                answer
                    .as_bytes()
                    .starts_with(&[0xff, 0xd8])
            );
        }
        assert_eq!(refused(4).await, 404, "past the end");
    }

    #[tokio::test]
    async fn a_set_is_made_again_only_for_another_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir
            .path()
            .join("film.mkv");
        std::fs::write(&file, "not a video").unwrap();
        let source = Source::File(file.clone());
        let set = dir
            .path()
            .join("set");
        std::fs::create_dir(&set).unwrap();
        std::fs::write(set.join("0.jpg"), "sheet").unwrap();
        std::fs::write(
            set.join(DONE),
            source
                .fingerprint()
                .await
                .unwrap(),
        )
        .unwrap();
        make(&source, &set)
            .await
            .unwrap();
        assert!(
            set.join("0.jpg")
                .exists()
        );

        std::fs::write(&file, "another file, not a video either").unwrap();
        assert!(
            make(&source, &set)
                .await
                .is_err()
        );
        assert!(
            !set.join("0.jpg")
                .exists()
        );
        assert!(
            !set.join(DONE)
                .exists()
        );
    }
}
