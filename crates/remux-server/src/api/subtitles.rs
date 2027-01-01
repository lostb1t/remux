use anyhow::anyhow;
use axum::{
    body::Body,
    extract::{Path, State},
    response::IntoResponse,
};
use axum_anyhow::ApiResult as Result;
use axum_extra::extract::Query;
use futures::future::{BoxFuture, FutureExt, Shared};
use http::{Response, StatusCode};
use remux_macros::get;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::{
    AppState, OptionExt, api, common::HideConsole, db, db::auth,
    playback::engine::ffmpeg_http_input_args,
};

/// The cache storage codec for a requested text subtitle format: ASS/SSA requests
/// get a native ASS cache (styled dialogue preserved), everything else the SRT
/// cache that VTT/JSON conversions are built on.
fn subtitle_cache_codec(output_format: &str) -> api::SubtitleCodec {
    if matches!(
        output_format.parse::<api::SubtitleCodec>(),
        Ok(api::SubtitleCodec::Ass)
    ) {
        api::SubtitleCodec::Ass
    } else {
        api::SubtitleCodec::Srt
    }
}

/// ffmpeg `-c:s` for the cache: stream-copy native ASS/SSA when the cache wants
/// ASS, otherwise re-encode to the cache codec.
fn subtitle_cache_ffmpeg_codec(
    cache_codec: &api::SubtitleCodec,
    source_codec: Option<&str>,
) -> String {
    if *cache_codec == api::SubtitleCodec::Ass
        && matches!(
            source_codec.and_then(|c| c
                .parse::<api::SubtitleCodec>()
                .ok()),
            Some(api::SubtitleCodec::Ass)
        )
    {
        "copy".to_string()
    } else {
        cache_codec.to_string()
    }
}

/// Cache key includes `media_source_id`, not just `item_id`: an item can
/// have multiple media sources (different releases/qualities), each
/// potentially numbering its embedded subtitle streams differently. Keying
/// on `item_id` alone let switching sources serve a *different* source's
/// cached subtitle at the same stream index — wrong language, wrong sync,
/// silently.
fn subtitle_cache_path(
    data_dir: &std::path::Path,
    item_id: Uuid,
    media_source_id: Uuid,
    stream_index: i64,
    cache_codec: &api::SubtitleCodec,
) -> std::path::PathBuf {
    data_dir
        .join("subtitle-cache")
        .join(format!(
            "{item_id}_{media_source_id}_{stream_index}.{}",
            cache_codec.to_string()
        ))
}

/// One subtitle output to pull out of a batch extraction — everything
/// `extract_subtitles_to_cache` needs to place it at its own cache path.
/// A single stream can produce more than one of these (see
/// `extractable_subtitles`: a native-ASS stream gets both an ASS and an SRT
/// output), so `stream_index`/`map_spec` are not unique across the list.
#[derive(Debug)]
struct ExtractableSubtitle {
    stream_index: i64,
    map_spec: String,
    cache_codec: api::SubtitleCodec,
    ffmpeg_codec: String,
    /// Whether ffmpeg is known to convert this stream's codec. An unknown
    /// one aborts a whole batch, so it's only ever extracted on its own.
    known_codec: bool,
    /// ffmpeg's `s:N` ordinal of this stream among all embedded subtitle streams.
    ordinal: usize,
    /// Video size to give the decoder, set only for `mov_text` (TX3G). Its font
    /// sizes are in video pixels, but without a size ffmpeg writes the ASS
    /// header as 384x288, so players draw the text several times too large.
    /// No other subtitle decoder accepts these options — ffmpeg aborts the
    /// whole run if they are passed for one.
    canvas: Option<(i64, i64)>,
}

/// How long an extraction may run before it's killed and its partial output
/// discarded. Only local files are ever extracted, so this is generous.
const SUBTITLE_EXTRACTION_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(600);

/// A batch extraction's outcome, shared across every caller waiting on the
/// same in-flight run. `anyhow::Error` isn't `Clone` (required for `Shared`,
/// since every waiter gets a copy of the final output), hence `String`.
type ExtractionOutcome = std::result::Result<(), String>;

/// Process-wide single-flight registry, keyed by (item_id, media_source_id).
/// A source is only ever read once concurrently — every subtitle stream on
/// it is extracted together in one ffmpeg pass (see
/// `extract_subtitles_to_cache`), so this only needs to be per-source, not
/// per-stream.
///
/// Holds the in-flight extraction's `Shared` future rather than a plain
/// mutex: the actual work runs in its own `tokio::spawn`'d task (see
/// `ensure_subtitle_cached`), independent of whichever HTTP request
/// triggered it. If that request's connection drops mid-extraction, only
/// its own `.await` on the shared future is dropped — the spawned task
/// keeps polling ffmpeg to completion regardless, so a client that gives up
/// and retries doesn't restart a 30-minute remote extraction from zero
/// every time (previously `cmd.kill_on_drop(true)` killed ffmpeg the moment
/// the triggering request's future was dropped, since everything ran
/// inline in that request's own task).
///
/// Entries remove themselves once the extraction completes (success or
/// failure), so a later request retries fresh rather than replaying a
/// stale error forever.
///
/// The token lets a playback stop end the run early (see
/// `cancel_subtitle_extractions`): once nobody is playing the item, nobody
/// is waiting for its subtitles, and a remote source shouldn't keep being
/// read until the timeout.
static SUBTITLE_EXTRACTION_INFLIGHT: std::sync::LazyLock<
    tokio::sync::Mutex<
        std::collections::HashMap<
            (Uuid, Uuid, Option<i64>),
            (
                Shared<BoxFuture<'static, ExtractionOutcome>>,
                tokio_util::sync::CancellationToken,
            ),
        >,
    >,
> = std::sync::LazyLock::new(|| {
    tokio::sync::Mutex::new(std::collections::HashMap::new())
});

/// Stops every running subtitle extraction for `item_id`, killing its ffmpeg
/// and discarding partial output like a timeout does.
pub(crate) async fn cancel_subtitle_extractions(item_id: Uuid) {
    for ((id, _, _), (_, cancel)) in SUBTITLE_EXTRACTION_INFLIGHT
        .lock()
        .await
        .iter()
    {
        if *id == item_id {
            cancel.cancel();
        }
    }
}

/// Cancels an item's subtitle extractions when its last playback stops.
/// Listens to `PlaybackStopped`, which both stop paths emit: with a play
/// session and without one (a client that never reported a start).
pub struct SubtitleExtractionSubscriber {
    pub ctx: crate::AppContext,
}

#[async_trait::async_trait]
impl crate::signals::Subscriber for SubtitleExtractionSubscriber {
    fn key(&self) -> &'static str {
        "subtitle_extraction"
    }

    fn events(&self) -> &[crate::signals::EventType] {
        &[crate::signals::EventType::PlaybackStopped]
    }

    async fn handle(&self, event: crate::signals::Event) -> anyhow::Result<()> {
        if let crate::signals::Event::PlaybackStopped(p) = event
            && !self
                .ctx
                .sessions
                .get_all()
                .iter()
                .any(|s| s.item_id == p.media_id)
        {
            cancel_subtitle_extractions(p.media_id).await;
        }
        Ok(())
    }
}

/// Starts extracting `stream_index` (and every other extractable track on the
/// source, in the same pass) in the background, so the subtitle request that
/// follows PlaybackInfo finds the cache written or joins the running pass.
pub(crate) fn prefetch_embedded_subtitles(
    data_dir: std::path::PathBuf,
    input_url: String,
    probe: api::MediaSourceInfo,
    item_id: Uuid,
    media_source_id: Uuid,
    stream_index: i64,
    delivery_format: &str,
) {
    let cache_codec = subtitle_cache_codec(delivery_format);
    tokio::spawn(async move {
        if let Err(e) = ensure_subtitle_cached(
            &data_dir,
            &input_url,
            &probe,
            item_id,
            media_source_id,
            stream_index,
            cache_codec,
        )
        .await
        {
            debug!(%item_id, stream_index, "subtitle prefetch failed: {e}");
        }
    });
}

/// Builds the list of every extractable (embedded, non-external, text)
/// subtitle stream on `probe`, in container order, with the ffmpeg `-map`
/// spec and cache codec(s) each one needs. Image/bitmap subtitles (PGS,
/// DVD/DVB sub) are never included — ffmpeg can't convert them to a text
/// codec, and one such stream in the same batch as text streams would fail
/// the whole ffmpeg invocation (they're served on-the-fly instead, see the
/// `is_binary` branch in `subtitles_stream_inner`).
///
/// Mirrors Jellyfin's own rule: a native ASS/SSA stream stays ASS
/// (stream-copied) — decided per stream from its *own* codec, not whatever
/// format a client happens to be asking for right now, since this batch also
/// caches every other subtitle track on the source for later requests. A
/// native-ASS stream additionally gets a plain SRT cache alongside its ASS
/// one: VTT/SRT/JSON requests are always served from the SRT cache (see
/// `subtitle_cache_codec`), and without it those requests would 404 against
/// a stream that only ever produced a `.ass` file.
///
/// `requested` adds one extra output for a stream when the plan above doesn't
/// already cover it — an `.ass` request for an SRT track is converted, like
/// Jellyfin does, rather than left with no file to serve.
fn extractable_subtitles(
    probe: &api::MediaSourceInfo,
    requested: Option<(i64, &api::SubtitleCodec)>,
) -> Vec<ExtractableSubtitle> {
    // ffmpeg's `0:s:N` stream specifier counts every embedded subtitle
    // stream in the container, image ones included — so the ordinal has to
    // be computed over *all* of them, in container order, not just the text
    // ones we can actually extract. Skipping image streams from this list
    // entirely would shift every later text stream's ordinal left, mapping
    // it onto the wrong track whenever an image subtitle precedes it.
    let mut embedded: Vec<&api::MediaStream> = probe
        .media_streams
        .iter()
        .filter(|s| matches!(s.type_, api::MediaStreamType::Subtitle) && !s.is_external)
        .collect();
    embedded.sort_by_key(|s| s.index);
    let video_size = probe
        .media_streams
        .iter()
        .find(|s| matches!(s.type_, api::MediaStreamType::Video))
        .and_then(|s| match (s.width, s.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
            _ => None,
        });
    embedded
        .into_iter()
        .enumerate()
        // Image subtitle: not extractable to text (see the module doc
        // comment), but its ordinal slot is still accounted for above.
        .filter(|(_, stream)| stream.is_text_subtitle_stream())
        .flat_map(|(ordinal, stream)| {
            let source_codec = stream
                .codec
                .as_deref();
            let known_codec = is_known_text_codec(stream);
            let output = |cache_codec: api::SubtitleCodec| ExtractableSubtitle {
                stream_index: stream.index,
                map_spec: format!("0:s:{ordinal}"),
                ffmpeg_codec: subtitle_cache_ffmpeg_codec(&cache_codec, source_codec),
                cache_codec,
                known_codec,
                ordinal,
                canvas: video_size.filter(|_| {
                    source_codec.is_some_and(|c| c.eq_ignore_ascii_case("mov_text"))
                }),
            };
            let cache_codec = subtitle_cache_codec(source_codec.unwrap_or(""));
            let mut outputs = vec![output(cache_codec.clone())];
            if cache_codec == api::SubtitleCodec::Ass {
                outputs.push(output(api::SubtitleCodec::Srt));
            }
            if let Some((index, codec)) = requested
                && index == stream.index
                && !outputs
                    .iter()
                    .any(|o| &o.cache_codec == codec)
            {
                outputs.push(output(codec.clone()));
            }
            outputs
        })
        .collect()
}

/// Whether `stream` has a recognized text subtitle codec.
/// `is_text_subtitle_stream` also counts unknown/missing codecs as text,
/// which ffmpeg may not be able to convert.
fn is_known_text_codec(stream: &api::MediaStream) -> bool {
    stream
        .subtitle_codec()
        .is_some_and(|c| c.is_text() && !matches!(c, api::SubtitleCodec::Other(_)))
}

/// A subtitle cache file counts as a hit only when it holds actual text.
fn is_cached(path: &std::path::Path) -> bool {
    std::fs::read(path).is_ok_and(|b| {
        !String::from_utf8_lossy(&b)
            .trim()
            .is_empty()
    })
}

/// Cache path for a PGS stream, stream-copied into a raw `.sup` file. Next to
/// the text caches, scoped per media source like `subtitle_cache_path`.
fn pgs_cache_path(
    data_dir: &std::path::Path,
    item_id: Uuid,
    media_source_id: Uuid,
    stream_index: i64,
) -> std::path::PathBuf {
    data_dir
        .join("subtitle-cache")
        .join(format!("{item_id}_{media_source_id}_{stream_index}.sup"))
}

/// Single-flight registry for PGS extractions, keyed by (item_id,
/// media_source_id, stream_index). Same idea as
/// `SUBTITLE_EXTRACTION_INFLIGHT`: the ffmpeg run lives in its own task, and
/// a second request for the same track (jellyfin-web's PGS renderer fetches
/// the `.sup` twice) joins it instead of reading the whole file again.
static PGS_EXTRACTION_INFLIGHT: std::sync::LazyLock<
    tokio::sync::Mutex<
        std::collections::HashMap<
            (Uuid, Uuid, i64),
            Shared<BoxFuture<'static, ExtractionOutcome>>,
        >,
    >,
> = std::sync::LazyLock::new(|| {
    tokio::sync::Mutex::new(std::collections::HashMap::new())
});

/// Stream-copies one PGS track into `final_path` (via a temp file, renamed
/// only once ffmpeg has finished, so a reader never sees a partial file).
async fn extract_pgs_to_cache(
    input_url: &str,
    map_spec: &str,
    final_path: &std::path::Path,
) -> anyhow::Result<()> {
    if let Some(dir) = final_path.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| anyhow!("failed to create subtitle cache dir: {e}"))?;
    }
    let tmp = subtitle_cache_tmp_path(final_path);
    let mut cmd = tokio::process::Command::new(crate::tools::ffmpeg());
    cmd.hide_console();
    cmd.kill_on_drop(true);
    cmd.args(["-y", "-nostdin", "-copyts"]);
    cmd.args(ffmpeg_http_input_args(input_url));
    cmd.args(["-i", input_url]);
    cmd.args(["-map", map_spec, "-an", "-vn", "-c:s", "copy", "-f", "sup"]);
    cmd.arg(&tmp);
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::null());
    cmd.stderr(std::process::Stdio::piped());

    let output =
        match tokio::time::timeout(SUBTITLE_EXTRACTION_TIMEOUT, cmd.output()).await {
            Err(_) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                anyhow::bail!("subtitle extraction timed out");
            }
            Ok(Err(e)) => anyhow::bail!("failed to run ffmpeg: {e}"),
            Ok(Ok(output)) => output,
        };
    if !output
        .status
        .success()
    {
        let _ = tokio::fs::remove_file(&tmp).await;
        let stderr = crate::playback::probe::redact_urls_in(&String::from_utf8_lossy(
            &output.stderr,
        ));
        anyhow::bail!("ffmpeg PGS extraction failed: {stderr}");
    }
    if !std::fs::metadata(&tmp).is_ok_and(|m| m.len() > 0) {
        let _ = tokio::fs::remove_file(&tmp).await;
        anyhow::bail!("ffmpeg produced an empty PGS track");
    }
    tokio::fs::rename(&tmp, final_path)
        .await
        .map_err(|e| {
            anyhow!("failed to move extracted PGS subtitle into cache: {e}")
        })?;
    Ok(())
}

/// Ensures the PGS track is cached as `.sup`, extracting it at most once per
/// source and track. Previously every request re-read the whole (possibly
/// remote) file.
async fn ensure_pgs_cached(
    data_dir: &std::path::Path,
    input_url: &str,
    item_id: Uuid,
    media_source_id: Uuid,
    stream_index: i64,
    map_spec: &str,
) -> anyhow::Result<std::path::PathBuf> {
    let path = pgs_cache_path(data_dir, item_id, media_source_id, stream_index);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 0) {
        debug!(%item_id, stream_index, "PGS subtitle cache hit");
        return Ok(path);
    }
    info!(%item_id, stream_index, "PGS subtitle cache miss — extracting on-demand");
    let key = (item_id, media_source_id, stream_index);
    let shared = {
        let mut inflight = PGS_EXTRACTION_INFLIGHT
            .lock()
            .await;
        if let Some(existing) = inflight.get(&key) {
            existing.clone()
        } else {
            let input_url = input_url.to_string();
            let map_spec = map_spec.to_string();
            let final_path = path.clone();
            let future: BoxFuture<'static, ExtractionOutcome> = Box::pin(async move {
                let result = extract_pgs_to_cache(&input_url, &map_spec, &final_path)
                    .await
                    .map_err(|e| e.to_string());
                PGS_EXTRACTION_INFLIGHT
                    .lock()
                    .await
                    .remove(&key);
                result
            });
            let shared = future.shared();
            // Runs to completion even if the requesting client disconnects.
            tokio::spawn(shared.clone());
            inflight.insert(key, shared.clone());
            shared
        }
    };
    shared
        .await
        .map_err(|e| anyhow!(e))?;
    Ok(path)
}

/// The path ffmpeg actually writes to for a given final cache path — never
/// the final path itself. `extract_subtitles_to_cache` only renames a temp
/// file into place after ffmpeg has fully closed it, so a reader can never
/// observe a partially-written file at the path it checks for a cache hit
/// (see `ensure_subtitle_cached`'s pre-lock fast path).
fn subtitle_cache_tmp_path(final_path: &std::path::Path) -> std::path::PathBuf {
    let mut name = final_path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".tmp");
    final_path.with_file_name(name)
}

/// Builds the ffmpeg argument list (minus the binary name) for extracting
/// every stream in `streams` from `input_url` in one pass, plus the
/// (tmp_path, final_path) pair each one is written to. ffmpeg writes to
/// `tmp_path`; the caller renames to `final_path` only once extraction has
/// fully succeeded. Pure and side-effect free so it's unit-testable without
/// actually running ffmpeg — mirrors how `build_hls_args` in
/// `playback::engine` is tested.
fn build_subtitle_extraction_args(
    data_dir: &std::path::Path,
    input_url: &str,
    item_id: Uuid,
    media_source_id: Uuid,
    streams: &[ExtractableSubtitle],
) -> anyhow::Result<(Vec<String>, Vec<(std::path::PathBuf, std::path::PathBuf)>)> {
    let mut args = vec![
        "-y".to_string(),
        "-nostdin".to_string(),
        "-copyts".to_string(),
    ];
    args.extend(
        ffmpeg_http_input_args(input_url)
            .iter()
            .map(|s| s.to_string()),
    );
    // One stream can have several outputs (e.g. SRT and ASS); size it once.
    let mut sized: Vec<usize> = Vec::new();
    for s in streams {
        if let Some((width, height)) = s.canvas
            && !sized.contains(&s.ordinal)
        {
            sized.push(s.ordinal);
            args.extend([
                format!("-width:s:{}", s.ordinal),
                width.to_string(),
                format!("-height:s:{}", s.ordinal),
                height.to_string(),
            ]);
        }
    }
    args.push("-i".to_string());
    args.push(input_url.to_string());
    let mut cache_paths = Vec::with_capacity(streams.len());
    for s in streams {
        let final_path = subtitle_cache_path(
            data_dir,
            item_id,
            media_source_id,
            s.stream_index,
            &s.cache_codec,
        );
        let tmp_path = subtitle_cache_tmp_path(&final_path);
        args.extend([
            "-map".to_string(),
            s.map_spec
                .clone(),
            "-an".to_string(),
            "-vn".to_string(),
            "-c:s".to_string(),
            s.ffmpeg_codec
                .clone(),
            "-f".to_string(),
            s.cache_codec
                .to_string(),
        ]);
        args.push(
            tmp_path
                .to_str()
                .ok_or_else(|| anyhow!("invalid cache path"))?
                .to_string(),
        );
        cache_paths.push((tmp_path, final_path));
    }
    Ok((args, cache_paths))
}

/// Extracts every subtitle in `streams` from `input_url` in a single ffmpeg
/// pass — one `-i`, one `-map`/`-c:s` output per stream — so a remote
/// source is read once for its subtitles no matter how many tracks it has,
/// not once per requested track. On timeout or failure every output in this
/// batch is deleted, matching Jellyfin's own behavior (confirmed against
/// its `SubtitleEncoder.cs`: it doesn't keep partial output either).
///
/// ffmpeg writes to a `.tmp` path and each output is only renamed into its
/// real cache path after the whole batch succeeds — a concurrent reader
/// checking the real path (outside the extraction lock, see
/// `ensure_subtitle_cached`) can therefore never observe a partially-written
/// file.
async fn extract_subtitles_to_cache(
    data_dir: &std::path::Path,
    input_url: &str,
    item_id: Uuid,
    media_source_id: Uuid,
    streams: &[ExtractableSubtitle],
    cancel: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    if streams.is_empty() {
        return Ok(());
    }
    let cache_dir = data_dir.join("subtitle-cache");
    tokio::fs::create_dir_all(&cache_dir)
        .await
        .map_err(|e| anyhow!("failed to create subtitle cache dir: {e}"))?;

    let (args, cache_paths) = build_subtitle_extraction_args(
        data_dir,
        input_url,
        item_id,
        media_source_id,
        streams,
    )?;
    let mut cmd = tokio::process::Command::new(crate::tools::ffmpeg());
    cmd.hide_console();
    cmd.kill_on_drop(true);
    cmd.args(&args);
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::null());
    cmd.stderr(std::process::Stdio::piped());

    let delete_tmp_outputs = |paths: Vec<(std::path::PathBuf, std::path::PathBuf)>| {
        tokio::spawn(async move {
            for (tmp, _final) in paths {
                let _ = tokio::fs::remove_file(tmp).await;
            }
        });
    };

    // Dropping `cmd.output()` on timeout or cancellation kills ffmpeg
    // (`kill_on_drop`).
    let output = tokio::select! {
        result = tokio::time::timeout(SUBTITLE_EXTRACTION_TIMEOUT, cmd.output()) => match result {
            Err(_) => {
                delete_tmp_outputs(cache_paths);
                anyhow::bail!("subtitle extraction timed out");
            }
            Ok(Err(e)) => anyhow::bail!("failed to run ffmpeg: {e}"),
            Ok(Ok(output)) => output,
        },
        _ = cancel.cancelled() => {
            delete_tmp_outputs(cache_paths);
            anyhow::bail!("subtitle extraction cancelled: playback stopped");
        }
    };

    if !output
        .status
        .success()
    {
        let stderr = crate::playback::probe::redact_urls_in(&String::from_utf8_lossy(
            &output.stderr,
        ));
        delete_tmp_outputs(cache_paths);
        anyhow::bail!("ffmpeg subtitle extraction failed: {stderr}");
    }

    // A stream ffmpeg couldn't actually produce (e.g. an empty track) leaves
    // an empty or missing tmp file — drop just that one rather than failing
    // the whole batch, so the other tracks it successfully extracted still
    // cache. Everything else is only now moved into its real cache path.
    for (tmp, final_path) in &cache_paths {
        let empty = tokio::fs::read(tmp)
            .await
            .map(|b| {
                b.iter()
                    .all(|b| b.is_ascii_whitespace())
            })
            .unwrap_or(true);
        if empty {
            let _ = tokio::fs::remove_file(tmp).await;
        } else if let Err(e) = tokio::fs::rename(tmp, final_path).await {
            warn!(error = %e, tmp = %tmp.display(), "failed to move extracted subtitle into cache");
            let _ = tokio::fs::remove_file(tmp).await;
        }
    }

    Ok(())
}

/// Ensures `stream_index`'s subtitle is cached, batch-extracting every
/// not-yet-cached extractable stream on the source in one pass if needed
/// (see `extract_subtitles_to_cache`). Single-flight per source: concurrent
/// or player-retried requests for different tracks on the same source await
/// the one running extraction instead of each starting their own full read
/// of a possibly-remote file — and that extraction runs in its own detached
/// task (see `SUBTITLE_EXTRACTION_INFLIGHT`), so a caller giving up and
/// disconnecting doesn't kill it for everyone else waiting on it too.
async fn ensure_subtitle_cached(
    data_dir: &std::path::Path,
    input_url: &str,
    probe: &api::MediaSourceInfo,
    item_id: Uuid,
    media_source_id: Uuid,
    stream_index: i64,
    requested_cache_codec: api::SubtitleCodec,
) -> anyhow::Result<std::path::PathBuf> {
    let requested_path = subtitle_cache_path(
        data_dir,
        item_id,
        media_source_id,
        stream_index,
        &requested_cache_codec,
    );
    if is_cached(&requested_path) {
        debug!(%item_id, stream_index, "subtitle cache hit");
        return Ok(requested_path);
    }
    info!(%item_id, stream_index, "subtitle cache miss — extracting on-demand");
    // Another request's batch may already be running without the output this
    // one needs (e.g. an `.ass` request joining an SRT-only batch). That run
    // is gone by the time we wake, so go again once, now as the starter.
    let mut attempt = 0;
    loop {
        let mut joined = false;

        // A codec ffmpeg may not be able to convert (unknown or missing) aborts
        // the whole batch, losing every good track with it. Batch only known
        // text codecs; an unknown-codec track is extracted on its own, and only
        // when it's the one requested.
        let solo = (!probe
            .media_streams
            .iter()
            .any(|s| {
                s.index == stream_index && !s.is_external && is_known_text_codec(s)
            }))
        .then_some(stream_index);
        let key = (item_id, media_source_id, solo);
        let shared = {
            let mut inflight = SUBTITLE_EXTRACTION_INFLIGHT
                .lock()
                .await;
            if let Some((existing, _)) = inflight.get(&key) {
                joined = true;
                existing.clone()
            } else {
                let missing: Vec<ExtractableSubtitle> = extractable_subtitles(
                    probe,
                    Some((stream_index, &requested_cache_codec)),
                )
                .into_iter()
                .filter(|s| match solo {
                    Some(index) => s.stream_index == index,
                    None => s.known_codec,
                })
                .filter(|s| {
                    !is_cached(&subtitle_cache_path(
                        data_dir,
                        item_id,
                        media_source_id,
                        s.stream_index,
                        &s.cache_codec,
                    ))
                })
                .collect();
                let data_dir = data_dir.to_path_buf();
                let input_url = input_url.to_string();
                let cancel = tokio_util::sync::CancellationToken::new();
                let run_cancel = cancel.clone();
                let future: BoxFuture<'static, ExtractionOutcome> =
                    Box::pin(async move {
                        let result = extract_subtitles_to_cache(
                            &data_dir,
                            &input_url,
                            item_id,
                            media_source_id,
                            &missing,
                            run_cancel,
                        )
                        .await
                        .map_err(|e| e.to_string());
                        // Remove ourselves once done (success or failure) so a
                        // later request retries fresh instead of replaying a stale
                        // error, or needlessly re-joining a completed run, forever.
                        SUBTITLE_EXTRACTION_INFLIGHT
                            .lock()
                            .await
                            .remove(&key);
                        result
                    });
                let shared = future.shared();
                // Drives `shared` to completion on the runtime directly, so it
                // keeps running even if every caller currently awaiting a clone
                // of it (including the one about to be spawned below) stops
                // polling — e.g. because the HTTP request that triggered it
                // disconnected.
                tokio::spawn(shared.clone());
                inflight.insert(key, (shared.clone(), cancel));
                shared
            }
        };

        shared
            .await
            .map_err(|e| anyhow!("{e}"))?;

        if !is_cached(&requested_path) {
            if joined && attempt == 0 {
                attempt += 1;
                continue;
            }
            anyhow::bail!(
                "subtitle extraction produced no output for stream {stream_index}"
            );
        }
        return Ok(requested_path);
    }
}

#[remux_macros::query]
#[derive(::schemars::JsonSchema, Debug, Default)]
pub struct SubtitleStreamQuery {
    /// Set by us in the URL of a downloaded subtitle.
    pub downloaded_subtitle_id: Option<Uuid>,
}

/// Subtitle extraction endpoint - extracts a subtitle stream from a media source
/// and optionally converts it to the requested format (vtt, srt, ass).
// Jellyfin clients include a start-position-ticks segment in the path.
#[get(
    "/videos/{item_id}/{media_source_id}/subtitles/{stream_index}/{start_ticks}/stream.{format}"
)]
pub async fn subtitles_stream(
    State(state): State<AppState>,
    session: std::result::Result<auth::AuthSession, axum_anyhow::ApiError>,
    Path((item_id, media_source_id, stream_index, _start_ticks, format)): Path<(
        Uuid,
        Uuid,
        i64,
        String,
        String,
    )>,
    Query(query): Query<SubtitleStreamQuery>,
) -> Result<impl IntoResponse> {
    subtitles_stream_inner(
        state,
        session,
        item_id,
        media_source_id,
        stream_index,
        format,
        query,
    )
    .await
}

/// Jellyfin also accepts the tickless subtitle route (defaults the start-position
/// ticks segment to 0) — Moonfin for webOS uses it.
/// https://github.com/jellyfin/jellyfin/blob/master/Jellyfin.Api/Controllers/SubtitleController.cs
#[get("/videos/{item_id}/{media_source_id}/subtitles/{stream_index}/stream.{format}")]
pub async fn subtitles_stream_tickless(
    State(state): State<AppState>,
    session: std::result::Result<auth::AuthSession, axum_anyhow::ApiError>,
    Path((item_id, media_source_id, stream_index, format)): Path<(
        Uuid,
        Uuid,
        i64,
        String,
    )>,
    Query(query): Query<SubtitleStreamQuery>,
) -> Result<impl IntoResponse> {
    subtitles_stream_inner(
        state,
        session,
        item_id,
        media_source_id,
        stream_index,
        format,
        query,
    )
    .await
}

/// Cache path for one container attachment (e.g. an MKV font), next to the
/// subtitle caches and scoped per media source like them.
fn attachment_cache_path(
    data_dir: &std::path::Path,
    item_id: Uuid,
    media_source_id: Uuid,
    index: i64,
) -> std::path::PathBuf {
    data_dir
        .join("subtitle-cache")
        .join(format!("{item_id}_{media_source_id}_attachment_{index}"))
}

/// Single-flight registry for attachment dumps, keyed by (item_id,
/// media_source_id). jellyfin-web requests all fonts of a source at once;
/// one ffmpeg run dumps every attachment, the other requests join it.
static ATTACHMENT_EXTRACTION_INFLIGHT: std::sync::LazyLock<
    tokio::sync::Mutex<
        std::collections::HashMap<
            (Uuid, Uuid),
            Shared<BoxFuture<'static, ExtractionOutcome>>,
        >,
    >,
> = std::sync::LazyLock::new(|| {
    tokio::sync::Mutex::new(std::collections::HashMap::new())
});

/// ffmpeg arguments that dump every attachment in `indexes` to its temp path.
/// Attachments live in the container header, so ffmpeg reads the start of the
/// file (plus a seek if the muxer put them at the end), not the whole file;
/// `-t 0 -f null -` gives it an output so it exits right after opening.
fn build_attachment_dump_args(
    input_url: &str,
    targets: &[(i64, std::path::PathBuf)],
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec!["-y".into(), "-nostdin".into()];
    for (index, tmp) in targets {
        args.push(format!("-dump_attachment:{index}").into());
        args.push(
            tmp.clone()
                .into_os_string(),
        );
    }
    args.extend(
        ffmpeg_http_input_args(input_url)
            .iter()
            .map(|a| std::ffi::OsString::from(*a)),
    );
    args.extend(["-i".into(), input_url.into(), "-t".into(), "0".into()]);
    args.extend(["-f".into(), "null".into(), "-".into()]);
    args
}

async fn dump_attachments_to_cache(
    input_url: &str,
    targets: &[(i64, std::path::PathBuf)],
) -> anyhow::Result<()> {
    let Some(dir) = targets
        .first()
        .and_then(|(_, p)| p.parent())
    else {
        return Ok(());
    };
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| anyhow!("failed to create subtitle cache dir: {e}"))?;
    let tmp_targets: Vec<(i64, std::path::PathBuf)> = targets
        .iter()
        .map(|(i, p)| (*i, subtitle_cache_tmp_path(p)))
        .collect();
    let mut cmd = tokio::process::Command::new(crate::tools::ffmpeg());
    cmd.hide_console();
    cmd.kill_on_drop(true);
    cmd.args(build_attachment_dump_args(input_url, &tmp_targets));
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::null());
    cmd.stderr(std::process::Stdio::piped());
    let output = tokio::time::timeout(SUBTITLE_EXTRACTION_TIMEOUT, cmd.output())
        .await
        .map_err(|_| anyhow!("attachment extraction timed out"))?
        .map_err(|e| anyhow!("failed to run ffmpeg: {e}"))?;
    // Move whatever ffmpeg wrote, even if it exited non-zero: a single
    // unreadable attachment shouldn't cost the others.
    let mut moved = 0;
    for ((_, tmp), (_, final_path)) in tmp_targets
        .iter()
        .zip(targets)
    {
        if std::fs::metadata(tmp).is_ok_and(|m| m.len() > 0)
            && tokio::fs::rename(tmp, final_path)
                .await
                .is_ok()
        {
            moved += 1;
        } else {
            let _ = tokio::fs::remove_file(tmp).await;
        }
    }
    if moved == 0 {
        let stderr = crate::playback::probe::redact_urls_in(&String::from_utf8_lossy(
            &output.stderr,
        ));
        anyhow::bail!("ffmpeg attachment extraction produced nothing: {stderr}");
    }
    Ok(())
}

/// Ensures attachment `index` is cached, dumping every not-yet-cached
/// attachment of the source in one ffmpeg run if needed.
async fn ensure_attachment_cached(
    data_dir: &std::path::Path,
    input_url: &str,
    item_id: Uuid,
    media_source_id: Uuid,
    attachments: &[api::MediaAttachment],
    index: i64,
) -> anyhow::Result<std::path::PathBuf> {
    let path = attachment_cache_path(data_dir, item_id, media_source_id, index);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 0) {
        return Ok(path);
    }
    let key = (item_id, media_source_id);
    let shared = {
        let mut inflight = ATTACHMENT_EXTRACTION_INFLIGHT
            .lock()
            .await;
        if let Some(existing) = inflight.get(&key) {
            existing.clone()
        } else {
            let targets: Vec<(i64, std::path::PathBuf)> = attachments
                .iter()
                .map(|a| {
                    (
                        a.index,
                        attachment_cache_path(
                            data_dir,
                            item_id,
                            media_source_id,
                            a.index,
                        ),
                    )
                })
                .filter(|(_, p)| !std::fs::metadata(p).is_ok_and(|m| m.len() > 0))
                .collect();
            info!(%item_id, count = targets.len(), "attachment cache miss — extracting on-demand");
            let input_url = input_url.to_string();
            let future: BoxFuture<'static, ExtractionOutcome> = Box::pin(async move {
                let result = dump_attachments_to_cache(&input_url, &targets)
                    .await
                    .map_err(|e| e.to_string());
                ATTACHMENT_EXTRACTION_INFLIGHT
                    .lock()
                    .await
                    .remove(&key);
                result
            });
            let shared = future.shared();
            tokio::spawn(shared.clone());
            inflight.insert(key, shared.clone());
            shared
        }
    };
    shared
        .await
        .map_err(|e| anyhow!(e))?;
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 0) {
        Ok(path)
    } else {
        Err(anyhow!("attachment {index} could not be extracted"))
    }
}

/// The `Content-Type` to serve an attachment as. Its `mimetype` tag comes from
/// the file, so only a font type is passed on: anything else (a crafted
/// `text/html` attachment) would otherwise run on this origin when opened.
fn attachment_content_type(mime_type: Option<&str>) -> &str {
    match mime_type.map(str::trim) {
        Some(mime)
            if mime.starts_with("font/")
                || mime.starts_with("application/x-font-")
                || mime.starts_with("application/font-")
                || mime == "application/vnd.ms-opentype" =>
        {
            mime
        }
        _ => "application/octet-stream",
    }
}

/// A container attachment (Jellyfin `GET /Videos/{id}/{mediaSourceId}/Attachments/{index}`),
/// e.g. a font an ASS/SSA subtitle needs. Advertised in PlaybackInfo's
/// `MediaAttachments` (see `apply_subtitle_delivery`).
#[get("/videos/{item_id}/{media_source_id}/attachments/{index}")]
pub async fn attachment_stream(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path((item_id, media_source_id, index)): Path<(Uuid, Uuid, i64)>,
) -> Result<impl IntoResponse> {
    let selected_id = crate::services::StreamService::device_selected_stream_for(
        &state.ctx,
        &session
            .device
            .id,
        item_id,
        media_source_id,
    )
    .unwrap_or(media_source_id);
    let Ok(media) = crate::services::StreamService::lookup(
        &state.ctx,
        item_id,
        Some(selected_id),
        None,
        Some(
            session
                .user
                .id,
        ),
    )
    .await
    else {
        return Ok((StatusCode::NOT_FOUND, "stream not found").into_response());
    };
    let attachments = media
        .probe_data
        .as_ref()
        .and_then(|p| {
            p.media_attachments
                .clone()
        })
        .unwrap_or_default();
    let Some(attachment) = attachments
        .iter()
        .find(|a| a.index == index)
    else {
        return Ok((StatusCode::NOT_FOUND, "attachment not found").into_response());
    };
    // Same gate as embedded subtitles: never read a source we may not read.
    if !media
        .allows_subtitle_extraction(
            &state
                .ctx
                .db,
        )
        .await
    {
        return Ok((
            StatusCode::NOT_FOUND,
            "subtitle extraction is disabled for this source",
        )
            .into_response());
    }
    let url = media
        .stream_info
        .as_ref()
        .map(|si| {
            si.descriptor
                .server_input(
                    media.id,
                    state
                        .ctx
                        .config
                        .port,
                )
        })
        .context_not_found("media source has no URL")?;
    let path = match ensure_attachment_cached(
        &state
            .ctx
            .config
            .data_dir,
        &url,
        item_id,
        media_source_id,
        &attachments,
        index,
    )
    .await
    {
        Ok(p) => p,
        Err(e) => {
            warn!(%item_id, index, "attachment extraction failed: {e}");
            return Ok(
                (StatusCode::NOT_FOUND, "attachment not available").into_response()
            );
        }
    };
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|e| anyhow!("failed to read cached attachment: {e}"))?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(
            "Content-Type",
            attachment_content_type(
                attachment
                    .mime_type
                    .as_deref(),
            ),
        )
        .header("X-Content-Type-Options", "nosniff")
        .header("Cache-Control", "public, max-age=86400")
        .header("Access-Control-Allow-Origin", "*")
        .body(Body::from(bytes))
        .unwrap())
}

/// How long to wait before asking a provider that answered 429 once more.
const SUBTITLE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

/// Cache path for a subtitle a provider serves at `url`, next to the extracted
/// ones, so "Clean Cache Directory" removes it after 30 days too.
fn external_subtitle_cache_path(
    data_dir: &std::path::Path,
    url: &str,
) -> std::path::PathBuf {
    data_dir
        .join("subtitle-cache")
        .join(format!(
            "external_{}",
            Uuid::new_v5(&Uuid::NAMESPACE_URL, url.as_bytes())
        ))
}

/// Whether a provider's answer may be kept. Some report a failure as a valid
/// subtitle with a single line ("error getting sub"), or as a web page; a real
/// subtitle has more than one line.
pub(crate) fn is_cacheable_subtitle(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .filter(|line| line.contains("-->") || line.starts_with("Dialogue:"))
        .nth(1)
        .is_some()
}

/// The bytes of an external subtitle. One from a provider is kept on disk:
/// clients ask for every listed track on each play, and providers limit how
/// often they answer.
pub(crate) async fn fetch_external_subtitle_bytes(
    state: &AppState,
    descriptor: &crate::stream::StreamDescriptor,
) -> anyhow::Result<axum::body::Bytes> {
    let crate::stream::StreamDescriptor::Http { url, .. } = descriptor else {
        return request_external_subtitle(state, descriptor)
            .await?
            .map_err(|status| anyhow!("upstream subtitle status {status}"));
    };
    let path = external_subtitle_cache_path(
        &state
            .ctx
            .config
            .data_dir,
        url,
    );
    if let Ok(bytes) = tokio::fs::read(&path).await {
        return Ok(bytes.into());
    }
    let mut answer = request_external_subtitle(state, descriptor).await?;
    if matches!(answer, Err(StatusCode::TOO_MANY_REQUESTS)) {
        tokio::time::sleep(SUBTITLE_RETRY_DELAY).await;
        answer = request_external_subtitle(state, descriptor).await?;
    }
    let bytes =
        answer.map_err(|status| anyhow!("upstream subtitle status {status}"))?;
    if is_cacheable_subtitle(&bytes)
        && let Err(error) = write_subtitle_cache(&path, &bytes).await
    {
        warn!(%error, "failed to cache external subtitle");
    }
    Ok(bytes)
}

/// Writes through a temp file, so a reader never sees half a subtitle.
async fn write_subtitle_cache(
    path: &std::path::Path,
    bytes: &[u8],
) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    // Its own temp file: two requests may fetch the same subtitle at once.
    let tmp = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, path).await
}

/// Fetch the raw bytes of an external subtitle URL through our stream proxy,
/// or the status it was refused with. A refused/corrupt upstream response
/// (flaky subtitle CDN) is treated as "subtitle unavailable", not a server
/// error: the caller logs it and answers 404 to the client instead of aborting
/// the request with a 500.
async fn request_external_subtitle(
    state: &AppState,
    descriptor: &crate::stream::StreamDescriptor,
) -> anyhow::Result<std::result::Result<axum::body::Bytes, StatusCode>> {
    let resp = match descriptor {
        crate::stream::StreamDescriptor::Opendal { addon_id, .. } => {
            let addon = state
                .ctx
                .addons
                .get(*addon_id)
                .ok_or_else(|| anyhow!("addon not found for subtitle"))?;
            let stream_cap = addon
                .stream
                .as_ref()
                .ok_or_else(|| anyhow!("addon has no stream capability"))?;
            stream_cap
                .serve_stream(descriptor, &axum::http::HeaderMap::new())
                .await
                .map_err(|e| anyhow!("upstream serve failed: {e:?}"))?
        }
        _ => descriptor
            .clone()
            .into_source()
            .serve(state, &axum::http::HeaderMap::new())
            .await
            .map_err(|e| anyhow!("upstream serve failed: {e:?}"))?,
    };
    if !resp
        .status()
        .is_success()
    {
        return Ok(Err(resp.status()));
    }
    axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .map(Ok)
        .map_err(|e| anyhow!("read subtitle bytes: {e}"))
}

fn external_subtitle_response(
    bytes: axum::body::Bytes,
    output_format: &str,
) -> Response<Body> {
    let mut body = String::from_utf8_lossy(&bytes).into_owned();
    if !matches!(output_format, "ass" | "ssa") {
        if let Some(srt) = crate::conversions::ass_to_srt(&body) {
            body = srt;
        }
    }
    let (converted, content_type) = match output_format {
        "vtt" | "webvtt" => (
            crate::conversions::srt_to_vtt(&body),
            "text/vtt; charset=utf-8",
        ),
        "js" | "json" => (
            crate::conversions::srt_to_jellyfin_json(&body),
            "application/json; charset=utf-8",
        ),
        "srt" | "subrip" => (
            crate::conversions::to_srt(body),
            "text/plain; charset=utf-8",
        ),
        _ => (body, "text/plain; charset=utf-8"),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", content_type)
        .header("Cache-Control", "public, max-age=3600")
        .header("Access-Control-Allow-Origin", "*")
        .body(Body::from(converted))
        .unwrap()
}

#[derive(Clone)]
pub(crate) struct SidecarSubtitleRoute {
    index: i64,
    subtitle: crate::addons::SubtitleInfo,
}

fn sidecar_subtitle_routes_key(
    device_id: &str,
    item_id: Uuid,
    media_source_id: Uuid,
) -> String {
    format!("sidecar-subtitle-routes:{device_id}:{item_id}:{media_source_id}")
}

fn next_external_subtitle_index(
    source_indices: impl IntoIterator<Item = i64>,
    sidecar_indices: impl IntoIterator<Item = i64>,
) -> i64 {
    source_indices
        .into_iter()
        .chain(sidecar_indices)
        .max()
        .map_or(0, |index| index + 1)
}

/// The subtitle files next to this source's video (see
/// `is_local_sidecar`), in a fixed order. They are listed on the item and in
/// PlaybackInfo as one block right after the source's own streams, at the
/// same indexes in both: a client that never calls PlaybackInfo (Android TV
/// handing an item to an external player) still gets them, and the download
/// endpoint resolves them without the add-on list. Not capped per language
/// nor deduplicated against embedded tracks: someone put each one there.
pub(crate) fn local_sidecars(
    subs: &[crate::addons::SubtitleInfo],
    source_filename: Option<&str>,
) -> Vec<crate::addons::SubtitleInfo> {
    let mut sidecars: Vec<_> = subs
        .iter()
        .filter(|sub| crate::subtitle_selection::is_local_sidecar(sub, source_filename))
        .cloned()
        .collect();
    sidecars.sort_by(|a, b| subtitle_path_hint(a).cmp(subtitle_path_hint(b)));
    sidecars
}

/// `subs` without the ones in the sidecar block, which are numbered there.
pub(crate) fn without_sidecars(
    subs: &[crate::addons::SubtitleInfo],
    sidecars: &[crate::addons::SubtitleInfo],
) -> Vec<crate::addons::SubtitleInfo> {
    subs.iter()
        .filter(|sub| {
            !sidecars
                .iter()
                .any(|s| {
                    s.id == sub.id && subtitle_path_hint(s) == subtitle_path_hint(sub)
                })
        })
        .cloned()
        .collect()
}

/// Where the sidecar block starts: after every stream the source's probe
/// found, before any is dropped for the device, so the item, PlaybackInfo and
/// the download endpoint agree. `None` without real probe data, whose
/// streams may still change.
pub(crate) fn sidecar_block_start(source: &api::MediaSourceInfo) -> Option<i64> {
    has_real_probe_data(source).then(|| {
        source
            .media_streams
            .iter()
            .map(|s| s.index)
            .max()
            .map_or(0, |index| index + 1)
    })
}

/// Adds the sidecar block to `source` from `start`.
pub(crate) fn push_local_sidecars(
    source: &mut api::MediaSourceInfo,
    start: i64,
    sidecars: &[crate::addons::SubtitleInfo],
    item_id: Uuid,
    api_key: &str,
) {
    for (offset, sub) in sidecars
        .iter()
        .enumerate()
    {
        let index = start + offset as i64;
        let mut stream = crate::conversions::subtitle_to_media_stream(sub);
        stream.index = index;
        // Only a file next to the video belongs to it; subtitles an addon
        // attached to the stream rank after the file's own tracks.
        stream.from_addon = !matches!(
            sub.url,
            Some(
                crate::stream::StreamDescriptor::Local(_)
                    | crate::stream::StreamDescriptor::Opendal { .. }
            )
        );
        // Like appended addon subtitles: one named for another episode stays
        // listed but is never picked automatically.
        stream.skip_default_selection = stream.from_addon
            && crate::subtitle_selection::release_fit(sub, provider_filename(source))
                == crate::subtitle_selection::ReleaseFit::OtherEpisode;
        // Clients without PlaybackInfo's DeliveryUrl tell the format by it.
        stream.path = sub
            .filename
            .clone();
        stream.delivery_url = Some(format!(
            "/Videos/{item_id}/{source_id}/Subtitles/{index}/0/Stream.vtt?ApiKey={api_key}",
            source_id = source.id,
        ));
        source
            .media_streams
            .push(stream);
    }
}

/// Adds the subtitles picked in subtitle search to `source` from `start`,
/// right after its sidecar block.
pub(crate) fn push_downloaded_subtitles(
    source: &mut api::MediaSourceInfo,
    start: i64,
    downloaded: &[crate::downloaded_subtitles::DownloadedSubtitle],
    item_id: Uuid,
    api_key: &str,
) {
    let infos: Vec<_> = downloaded
        .iter()
        .map(|d| {
            d.info
                .clone()
        })
        .collect();
    let first = source
        .media_streams
        .len();
    push_local_sidecars(source, start, &infos, item_id, api_key);
    for (stream, d) in source.media_streams[first..]
        .iter_mut()
        .zip(downloaded)
    {
        stream.skip_default_selection = d.other_release;
        // By id: its index changes as others are added or deleted.
        if let Some(url) = &mut stream.delivery_url {
            url.push_str(&format!("&downloadedSubtitleId={}", d.id));
        }
    }
}

/// The files of a source's sidecar block: those next to the video, then the
/// downloaded ones. For a device (`shown_to`) those its PlaybackInfo listed, so
/// one added or deleted since doesn't move the tracks after them.
async fn sidecar_block(
    state: &AppState,
    local: &[crate::addons::SubtitleInfo],
    source: &db::Media,
    item_id: Uuid,
    shown_to: Option<(&str, Uuid)>,
) -> Vec<crate::addons::SubtitleInfo> {
    let source_filename = source
        .stream_info
        .as_ref()
        .and_then(|info| {
            info.filename
                .as_deref()
        });
    let mut files = local_sidecars(local, source_filename);
    let mut downloaded = crate::downloaded_subtitles::list(
        &state
            .ctx
            .config
            .data_dir,
        item_id,
        source_filename,
    )
    .await;
    let advertised = shown_to.and_then(|(device_id, source_id)| {
        state
            .ctx
            .store
            .get::<Vec<Uuid>>(crate::store_keys::advertised_downloads(
                device_id, item_id, source_id,
            ))
    });
    match advertised {
        Some(ids) => files.extend(
            ids.iter()
                .map(|id| {
                    match downloaded
                        .iter()
                        .position(|d| d.id == *id)
                    {
                        Some(i) => {
                            downloaded
                                .swap_remove(i)
                                .info
                        }
                        // Deleted since: keeps its place, with nothing to serve.
                        None => crate::addons::SubtitleInfo {
                            id: id.to_string(),
                            url: None,
                            lang: None,
                            is_forced: false,
                            is_hi: false,
                            filename: None,
                            from_trusted: None,
                            ai_translated: None,
                        },
                    }
                }),
        ),
        None => files.extend(
            downloaded
                .into_iter()
                .map(|d| d.info),
        ),
    }
    files
}

/// Serves a downloaded subtitle by the id in its URL.
async fn downloaded_subtitle_response(
    state: &AppState,
    item_id: Uuid,
    id: Uuid,
    stream_index: i64,
    format: &str,
) -> Option<Response<Body>> {
    let found = crate::downloaded_subtitles::list(
        &state
            .ctx
            .config
            .data_dir,
        item_id,
        None,
    )
    .await
    .into_iter()
    .find(|d| d.id == id)?;
    let descriptor = found
        .info
        .url
        .as_ref()?;
    Some(sidecar_file_response(state, descriptor, item_id, stream_index, format).await)
}

/// Serves `stream_index` when it falls in the source's sidecar block. Needs
/// no session: Jellyfin serves subtitles without one, and an external player
/// handed the URL has none.
async fn local_sidecar_response(
    state: &AppState,
    item_id: Uuid,
    selected_id: Uuid,
    stream_index: i64,
    format: &str,
    user_id: Option<Uuid>,
    shown_to: Option<(&str, Uuid)>,
) -> Option<Response<Body>> {
    if let Some(offset) = crate::downloaded_subtitles::unprobed_offset(stream_index) {
        let downloaded = crate::downloaded_subtitles::list(
            &state
                .ctx
                .config
                .data_dir,
            item_id,
            None,
        )
        .await;
        let descriptor = downloaded
            .get(offset)?
            .info
            .url
            .as_ref()?;
        return Some(
            sidecar_file_response(state, descriptor, item_id, stream_index, format)
                .await,
        );
    }
    let source = crate::services::StreamService::lookup(
        &state.ctx,
        item_id,
        Some(selected_id),
        None,
        user_id,
    )
    .await
    .ok()?;
    let start = sidecar_block_start(
        source
            .probe_data
            .as_ref()?,
    )?;
    let offset = usize::try_from(stream_index - start).ok()?;
    let mut item = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &item_id,
    )
    .await
    .ok()
    .flatten()?;
    let subs = state
        .ctx
        .addons
        .fetch_local_subtitles(&mut item, &state.ctx, user_id)
        .await;
    let sidecars = sidecar_block(state, &subs, &source, item_id, shown_to).await;
    let descriptor = sidecars
        .get(offset)?
        .url
        .as_ref()?;
    Some(sidecar_file_response(state, descriptor, item_id, stream_index, format).await)
}

async fn sidecar_file_response(
    state: &AppState,
    descriptor: &crate::stream::StreamDescriptor,
    item_id: Uuid,
    stream_index: i64,
    format: &str,
) -> Response<Body> {
    match fetch_external_subtitle_bytes(state, descriptor).await {
        Ok(bytes) => external_subtitle_response(bytes, &format.to_ascii_lowercase()),
        Err(error) => {
            warn!(%error, %item_id, stream_index, "sidecar subtitle unavailable");
            (StatusCode::NOT_FOUND, "subtitle unavailable").into_response()
        }
    }
}

pub(crate) fn inject_sidecar_subtitles(
    source: &mut api::MediaSourceInfo,
    subtitles: Vec<crate::addons::SubtitleInfo>,
) -> Vec<SidecarSubtitleRoute> {
    let next_idx = source
        .media_streams
        .iter()
        .map(|stream| stream.index)
        .max()
        .map_or(0, |index| index + 1);

    subtitles
        .into_iter()
        .enumerate()
        .map(|(offset, subtitle)| {
            let index = next_idx + offset as i64;
            let mut stream = crate::conversions::subtitle_to_media_stream(&subtitle);
            stream.index = index;
            source
                .media_streams
                .push(stream);
            SidecarSubtitleRoute { index, subtitle }
        })
        .collect()
}

pub(crate) fn save_sidecar_subtitle_routes(
    ctx: &crate::AppContext,
    device_id: &str,
    item_id: Uuid,
    media_source_id: Uuid,
    routes: Vec<SidecarSubtitleRoute>,
) {
    if routes.is_empty() {
        return;
    }
    ctx.store
        .save(
            sidecar_subtitle_routes_key(device_id, item_id, media_source_id),
            routes,
            std::time::Duration::from_secs(6 * 60 * 60),
        );
}

fn load_sidecar_subtitle_routes(
    ctx: &crate::AppContext,
    device_id: &str,
    item_id: Uuid,
    media_source_id: Uuid,
) -> Option<std::sync::Arc<Vec<SidecarSubtitleRoute>>> {
    ctx.store
        .get::<Vec<SidecarSubtitleRoute>>(&sidecar_subtitle_routes_key(
            device_id,
            item_id,
            media_source_id,
        ))
}

async fn sidecar_subtitle_response(
    state: &AppState,
    routes: Option<&[SidecarSubtitleRoute]>,
    item_id: Uuid,
    media_source_id: Uuid,
    stream_index: i64,
    format: &str,
) -> Option<Response<Body>> {
    let route = routes?
        .iter()
        .find(|route| route.index == stream_index)?;
    let descriptor = route
        .subtitle
        .url
        .as_ref()?;

    Some(
        match fetch_external_subtitle_bytes(state, descriptor).await {
            Ok(bytes) => {
                external_subtitle_response(bytes, &format.to_ascii_lowercase())
            }
            Err(error) => {
                warn!(%error, %item_id, %media_source_id, stream_index,
                "sidecar subtitle unavailable");
                (StatusCode::NOT_FOUND, "subtitle unavailable").into_response()
            }
        },
    )
}

async fn subtitles_stream_inner(
    state: AppState,
    session: std::result::Result<auth::AuthSession, axum_anyhow::ApiError>,
    item_id: Uuid,
    media_source_id: Uuid,
    stream_index: i64,
    format: String,
    query: SubtitleStreamQuery,
) -> Result<Response<Body>> {
    if let Some(id) = query.downloaded_subtitle_id {
        return downloaded_subtitle_response(
            &state,
            item_id,
            id,
            stream_index,
            &format,
        )
        .await
        .context_not_found("subtitle not found");
    }
    let session = match session {
        Ok(session) => session,
        Err(e) => {
            return match local_sidecar_response(
                &state,
                item_id,
                media_source_id,
                stream_index,
                &format,
                None,
                None,
            )
            .await
            {
                Some(response) => Ok(response),
                None => Err(e),
            };
        }
    };
    // The URL carries no PlaySessionId: use the stream this device's last
    // PlaybackInfo selected for the source id. After a probe fallback, or with
    // an auto-play id, resolving the id directly picks another release.
    let selected_id = crate::services::StreamService::device_selected_stream_for(
        &state.ctx,
        &session
            .device
            .id,
        item_id,
        media_source_id,
    )
    .unwrap_or(media_source_id);
    let shown_to = Some((
        session
            .device
            .id
            .as_str(),
        media_source_id,
    ));
    let sidecar_routes = load_sidecar_subtitle_routes(
        &state.ctx,
        &session
            .device
            .id,
        item_id,
        media_source_id,
    );
    if let Some(response) = sidecar_subtitle_response(
        &state,
        sidecar_routes
            .as_ref()
            .map(|routes| routes.as_slice()),
        item_id,
        media_source_id,
        stream_index,
        &format,
    )
    .await
    {
        return Ok(response);
    }
    if let Some(response) = local_sidecar_response(
        &state,
        item_id,
        selected_id,
        stream_index,
        &format,
        Some(
            session
                .user
                .id,
        ),
        shown_to,
    )
    .await
    {
        return Ok(response);
    }

    // Try to resolve as an external subtitle injected during PlaybackInfo.
    // fetch_subtitles is cached (24h Stremio / SQLite Opendal) so this is cheap.
    if let Some(mut item_media) = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &item_id,
    )
    .await
    .ok()
    .flatten()
    {
        let source_media = crate::services::StreamService::lookup(
            &state.ctx,
            item_id,
            Some(selected_id),
            None,
            Some(
                session
                    .user
                    .id,
            ),
        )
        .await
        .ok();
        if let Some(ref source) = source_media {
            // The sidecar block sits before the add-on subtitles, as in
            // PlaybackInfo, and was answered above.
            let sidecars = match source
                .probe_data
                .as_ref()
                .and_then(sidecar_block_start)
            {
                Some(start) => {
                    let local = state
                        .ctx
                        .addons
                        .fetch_local_subtitles(
                            &mut item_media,
                            &state.ctx,
                            Some(
                                session
                                    .user
                                    .id,
                            ),
                        )
                        .await;
                    let sidecars =
                        sidecar_block(&state, &local, source, item_id, shown_to).await;
                    (start..start + sidecars.len() as i64)
                        .zip(sidecars)
                        .collect::<Vec<_>>()
                }
                None => Vec::new(),
            };
            let device_profile = crate::jellyfin_client::merge_device_profile_subtitles(
                &session.device,
                session
                    .device
                    .parsed_device_profile(),
            );
            let encoding_cfg = db::Settings::get_encoding_config(
                &state
                    .ctx
                    .db,
            )
            .await
            .unwrap_or_default();
            let subtitle_mode = encoding_cfg
                .subtitle_mode
                .unwrap_or_default();
            let allow_subtitle_extraction = source
                .allows_subtitle_extraction(
                    &state
                        .ctx
                        .db,
                )
                .await;
            let server_cfg = db::Settings::get_config_or_default(
                &state
                    .ctx
                    .db,
            )
            .await;
            let sub_langs = server_cfg
                .subtitle_languages
                .clone()
                .unwrap_or_default();
            let dedup = SubtitleDedupSettings::from_config(&server_cfg);
            // Add-on externals are numbered after every probed stream, kept for
            // the device or not, as PlaybackInfo numbers them.
            let embedded_indices: std::collections::HashSet<i64> = source
                .probe_data
                .as_ref()
                .map(|probe| {
                    probe
                        .media_streams
                        .iter()
                        .map(|s| s.index)
                        .collect()
                })
                .unwrap_or_default();
            // Sidecars are inserted before add-on subtitles in PlaybackInfo,
            // but are not present in the source's probe data. Include their
            // advertised indexes so the requested add-on matches the selected
            // menu entry.
            let next_idx = next_external_subtitle_index(
                embedded_indices
                    .iter()
                    .copied(),
                sidecar_routes
                    .as_deref()
                    .into_iter()
                    .flatten()
                    .map(|entry| entry.index)
                    .chain(
                        sidecars
                            .iter()
                            .map(|(index, _)| *index),
                    ),
            );
            let i = stream_index - next_idx;
            // Only attempt external resolution if the index is not an embedded stream.
            if i >= 0 && !embedded_indices.contains(&stream_index) {
                let subs = crate::services::StreamService::subtitles_for_stream(
                    &state.ctx,
                    &mut item_media,
                    source,
                    true,
                    Some(
                        session
                            .user
                            .id,
                    ),
                )
                .await;
                // Match append_external_subtitles' filtering exactly, or the
                // index a client requests (from the menu it was shown) won't
                // line up with this reconstructed list. That means resolving
                // delivery_method the same way PlaybackInfo did first: raw
                // probe data leaves text subtitles' delivery_method unset
                // (None), which would bypass has_supported_embedded_subtitle's
                // Embed-only guard and let a stale/best-effort profile
                // reach its codec fallback instead of agreeing with what was
                // actually advertised.
                let resolved_probe = source
                    .probe_data
                    .clone()
                    .map(|mut probe| {
                        for stream in &mut probe.media_streams {
                            if matches!(stream.type_, api::MediaStreamType::Subtitle) {
                                stream.is_text_subtitle_stream =
                                    stream.is_text_subtitle_stream();
                            }
                        }
                        crate::playback::decision::apply_subtitle_delivery(
                            &mut probe,
                            item_id,
                            session
                                .device
                                .access_token
                                .expose(),
                            &device_profile,
                            subtitle_mode,
                            allow_subtitle_extraction,
                        );
                        probe
                    });
                let sidecar_subs: Vec<_> = sidecars
                    .into_iter()
                    .map(|(_, sub)| sub)
                    .collect();
                let subs = without_sidecars(&subs, &sidecar_subs);
                let probe_for_filter = resolved_probe.unwrap_or_default();
                let source_filename = source
                    .stream_info
                    .as_ref()
                    .and_then(|info| {
                        info.filename
                            .as_deref()
                    });
                let scored = filter_external_subtitles_for_source(
                    &probe_for_filter,
                    source_filename,
                    &subs,
                    &sub_langs,
                    device_profile.as_ref(),
                    dedup,
                );
                if let Some(sub) = scored.get(i as usize) {
                    if let Some(ref descriptor) = sub.url {
                        let output_format = format.to_ascii_lowercase();
                        match fetch_external_subtitle_bytes(&state, descriptor).await {
                            Ok(bytes) => {
                                return Ok(external_subtitle_response(
                                    bytes,
                                    &output_format,
                                ));
                            }
                            Err(e) => {
                                if dedup.enabled
                                    && matches!(
                                        descriptor,
                                        crate::stream::StreamDescriptor::Http { .. }
                                    )
                                {
                                    for alt_desc in fallback_external_subtitles(
                                        &probe_for_filter,
                                        source_filename,
                                        &subs,
                                        &sub_langs,
                                        device_profile.as_ref(),
                                        sub,
                                        descriptor,
                                    ) {
                                        match fetch_external_subtitle_bytes(
                                            &state, alt_desc,
                                        )
                                        .await
                                        {
                                            Ok(bytes) => {
                                                return Ok(external_subtitle_response(
                                                    bytes,
                                                    &output_format,
                                                ));
                                            }
                                            Err(alt_err) => {
                                                warn!(
                                                    error = %alt_err,
                                                    item_id = %item_id,
                                                    stream_index,
                                                    "fallback external subtitle unavailable"
                                                );
                                            }
                                        }
                                    }
                                }
                                warn!(error = %e, item_id = %item_id, stream_index,
                                    "external subtitle unavailable");
                                return Ok((
                                    StatusCode::NOT_FOUND,
                                    "subtitle unavailable",
                                )
                                    .into_response());
                            }
                        }
                    }
                }
            }
        }
    }

    let Ok(media) = crate::services::StreamService::lookup(
        &state.ctx,
        item_id,
        Some(selected_id),
        None,
        Some(
            session
                .user
                .id,
        ),
    )
    .await
    else {
        return Ok((StatusCode::NOT_FOUND, "stream not found").into_response());
    };

    let url = media
        .stream_info
        .as_ref()
        .map(|si| {
            si.descriptor
                .server_input(
                    media.id,
                    state
                        .ctx
                        .config
                        .port,
                )
        })
        .context_not_found("media source has no URL")?;

    // Defense in depth: a client can hit this endpoint directly with any
    // stream_index, regardless of what delivery_method PlaybackInfo actually
    // advertised (`apply_subtitle_delivery`'s upstream feasibility check).
    // Never start an extraction — reading the whole remote file — for a
    // remote source.
    if !media
        .allows_subtitle_extraction(
            &state
                .ctx
                .db,
        )
        .await
    {
        return Ok((
            StatusCode::NOT_FOUND,
            "subtitle extraction is disabled for this source",
        )
            .into_response());
    }

    let output_format = format.to_ascii_lowercase();
    let is_json = matches!(output_format.as_str(), "js" | "json");
    let (ffmpeg_format, content_type) = match output_format.as_str() {
        "vtt" | "webvtt" => ("webvtt", "text/vtt; charset=utf-8"),
        "srt" | "subrip" => ("srt", "text/plain; charset=utf-8"),
        "ass" | "ssa" => ("ass", "text/plain; charset=utf-8"),
        "pgssub" | "sup" => ("sup", "application/octet-stream"),
        "js" | "json" => ("srt", "application/json; charset=utf-8"),
        _ => ("srt", "text/plain; charset=utf-8"),
    };

    let map_spec = media
        .probe_data
        .as_ref()
        .and_then(|probe| {
            let mut sub_indexes: Vec<i64> = probe
                .media_streams
                .iter()
                .filter(|s| matches!(s.type_, api::MediaStreamType::Subtitle))
                .map(|s| s.index)
                .collect();
            sub_indexes.sort_unstable();
            sub_indexes
                .iter()
                .position(|idx| *idx == stream_index)
                .map(|ordinal| format!("0:s:{}", ordinal))
        })
        .context_not_found("subtitle stream not found")?;

    let is_binary = matches!(output_format.as_str(), "sup" | "pgssub");

    // Binary formats (PGS/SUP): stream-copied once into the cache, then served
    // from there like the text formats.
    if is_binary {
        let cache_path = match ensure_pgs_cached(
            &state
                .ctx
                .config
                .data_dir,
            &url,
            item_id,
            media_source_id,
            stream_index,
            &map_spec,
        )
        .await
        {
            Ok(p) => p,
            Err(e) => {
                error!(%item_id, stream_index, %map_spec, "PGS subtitle extraction failed: {e}");
                return Ok(Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Body::from("subtitle extraction failed"))
                    .unwrap());
            }
        };
        let bytes = tokio::fs::read(&cache_path)
            .await
            .map_err(|e| anyhow!("failed to read cached subtitle: {e}"))?;
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", content_type)
            .header("Cache-Control", "public, max-age=3600")
            .header("Access-Control-Allow-Origin", "*")
            .body(Body::from(bytes))
            .unwrap());
    }

    // VTT/SRT/JSON requests use the SRT cache populated at PlaybackInfo time.
    // ASS/SSA requests use a separate native ASS cache so styled subtitle data is
    // never replaced by SRT bytes under an .ass URL.
    let cache_codec = subtitle_cache_codec(&output_format);
    let probe = media
        .probe_data
        .clone()
        .unwrap_or_default();
    let cache_path = match ensure_subtitle_cached(
        &state
            .ctx
            .config
            .data_dir,
        &url,
        &probe,
        item_id,
        media_source_id,
        stream_index,
        cache_codec,
    )
    .await
    {
        Ok(p) => p,
        Err(e) => {
            error!(%item_id, stream_index, %map_spec, "subtitle extraction failed: {e}");
            return Ok(Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::from("subtitle extraction failed"))
                .unwrap());
        }
    };

    let cached = String::from_utf8_lossy(
        &tokio::fs::read(&cache_path)
            .await
            .map_err(|e| anyhow!("failed to read cached subtitle: {e}"))?,
    )
    .into_owned();

    let body = if is_json {
        crate::conversions::srt_to_jellyfin_json(&cached)
    } else if ffmpeg_format == "webvtt" {
        crate::conversions::srt_to_vtt(&cached)
    } else {
        cached
    };

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", content_type)
        .header("Cache-Control", "public, max-age=3600")
        .header("Access-Control-Allow-Origin", "*")
        .body(Body::from(body))
        .unwrap())
}

pub(crate) fn subtitle_path_hint(sub: &crate::addons::SubtitleInfo) -> &str {
    match &sub.url {
        Some(crate::stream::StreamDescriptor::Http { url, .. }) => url.as_str(),
        Some(crate::stream::StreamDescriptor::Local(path)) => path
            .to_str()
            .unwrap_or(""),
        Some(crate::stream::StreamDescriptor::Opendal { path, .. }) => path.as_str(),
        _ => "",
    }
}

/// `ServerConfiguration.deduplicate_subtitle_tracks` /
/// `max_external_subtitles_per_language`, resolved once per request so
/// `append_external_subtitles` and the download endpoint's index
/// reconstruction always agree on what was advertised.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SubtitleDedupSettings {
    /// When true: at most one subtitle per language, and a language already
    /// covered by a supported embedded track gets no external entry at all.
    /// When false: up to `max_external_per_language_when_disabled` external
    /// candidates per language, regardless of embedded coverage.
    pub enabled: bool,
    pub max_external_per_language_when_disabled: i64,
}

impl SubtitleDedupSettings {
    pub(crate) fn from_config(cfg: &api::ServerConfiguration) -> Self {
        Self {
            enabled: cfg
                .deduplicate_subtitle_tracks
                .unwrap_or(true),
            max_external_per_language_when_disabled: cfg
                .max_external_subtitles_per_language
                .unwrap_or(1),
        }
    }

    fn max_external_per_language(&self) -> usize {
        if self.enabled {
            1
        } else {
            self.max_external_per_language_when_disabled
                .max(0) as usize
        }
    }
}

/// Selects which of `subs` should actually be offered for `source`: ranked
/// and capped per language (`select_external_subtitles`), then — with dedup
/// on — anything a supported embedded track already covers is dropped
/// entirely rather than offered as a redundant duplicate. With dedup off,
/// every external candidate up to the configured cap is kept regardless of
/// embedded coverage — the user asked to see everything.
///
/// Shared by `append_external_subtitles` (the item-level provider-addon
/// list) and the per-source addon-attached list (Stremio's
/// `Stream.subtitles[]`, folded into the sidecar mechanism in
/// `api/playback.rs`) — both are "a list of candidate external subtitles
/// for this specific source" and need the same language-cap/dedup
/// treatment. Before this was shared, the per-source list bypassed both:
/// an addon attaching dozens of languages put all of them in the menu.
/// The release filename PlaybackInfo's probed source carries from its
/// provider (used to prefer subtitles that match the release).
pub(crate) fn provider_filename(source: &api::MediaSourceInfo) -> Option<&str> {
    source
        .remux
        .as_ref()
        .and_then(|remux| {
            remux
                .provider_info
                .as_ref()
        })
        .and_then(|info| info.get("filename"))
        .and_then(serde_json::Value::as_str)
}

pub(crate) fn filter_external_subtitles_for_source<'a>(
    source: &api::MediaSourceInfo,
    source_filename: Option<&str>,
    subs: &'a [crate::addons::SubtitleInfo],
    sub_langs: &[String],
    device_profile: Option<&api::DeviceProfile>,
    dedup: SubtitleDedupSettings,
) -> Vec<&'a crate::addons::SubtitleInfo> {
    crate::subtitle_selection::select_external_subtitles(
        subs,
        sub_langs,
        source_filename,
        dedup.max_external_per_language(),
    )
    .into_iter()
    .filter(|sub| {
        !dedup.enabled || !has_supported_embedded_subtitle(source, sub, device_profile)
    })
    .collect()
}

/// When deduplication hides backup subtitles of the same language and the
/// top-ranked HTTP subtitle URL returns an error, pick up to 3 next-ranked
/// distinct HTTP candidates in the same normalized language (same forced/HI
/// variant first).
fn fallback_external_subtitles<'a>(
    source: &api::MediaSourceInfo,
    source_filename: Option<&str>,
    subs: &'a [crate::addons::SubtitleInfo],
    sub_langs: &[String],
    device_profile: Option<&api::DeviceProfile>,
    failed: &crate::addons::SubtitleInfo,
    failed_descriptor: &crate::stream::StreamDescriptor,
) -> Vec<&'a crate::stream::StreamDescriptor> {
    let crate::stream::StreamDescriptor::Http {
        url: failed_url, ..
    } = failed_descriptor
    else {
        return Vec::new();
    };
    let target_lang = crate::subtitle_selection::normalized_language(
        failed
            .lang
            .as_deref(),
    );
    let mut same_variant = Vec::new();
    let mut same_lang = Vec::new();
    for alt in crate::subtitle_selection::select_external_subtitles(
        subs,
        sub_langs,
        source_filename,
        usize::MAX,
    ) {
        if has_supported_embedded_subtitle(source, alt, device_profile) {
            continue;
        }
        let Some(
            ref desc @ crate::stream::StreamDescriptor::Http {
                url: ref alt_url, ..
            },
        ) = alt.url
        else {
            continue;
        };
        if alt_url.as_str() == failed_url.as_str() {
            continue;
        }
        if crate::subtitle_selection::normalized_language(
            alt.lang
                .as_deref(),
        ) != target_lang
        {
            continue;
        }
        if alt.is_forced == failed.is_forced && alt.is_hi == failed.is_hi {
            same_variant.push((desc, alt_url.as_str()));
        } else {
            same_lang.push((desc, alt_url.as_str()));
        }
    }
    let mut seen = std::collections::HashSet::from([failed_url.as_str()]);
    let mut picked: Vec<&'a crate::stream::StreamDescriptor> = Vec::new();
    for (desc, url) in same_variant
        .into_iter()
        .chain(same_lang)
    {
        if !seen.insert(url) {
            continue;
        }
        picked.push(desc);
        if picked.len() >= 3 {
            break;
        }
    }
    picked
}

/// The first stream index after every stream `source` lists.
pub(crate) fn first_free_index(source: &api::MediaSourceInfo) -> i64 {
    source
        .media_streams
        .iter()
        .map(|s| s.index)
        .max()
        .map_or(0, |index| index + 1)
}

/// Add prefetched subtitles to real-probed sources. Only called from
/// PlaybackInfo — Items detail shows only the sidecar block (see
/// `local_sidecars`), which comes before these, so their index alignment
/// only has to hold within a single PlaybackInfo response and the download
/// endpoint that follows it.
///
/// `first_free` is the first index after every stream the probe found,
/// taken before any was dropped for the device (see `first_free_index`), so
/// an addon subtitle never takes the number of an embedded stream the device
/// was not offered; `None` numbers after the streams listed now.
pub(crate) fn append_external_subtitles(
    media_sources: &mut [api::MediaSourceInfo],
    first_free: Option<i64>,
    subs: &[crate::addons::SubtitleInfo],
    sub_langs: &[String],
    device_profile: Option<&api::DeviceProfile>,
    item_id: Uuid,
    api_key: &str,
    dedup: SubtitleDedupSettings,
) {
    for source in media_sources.iter_mut() {
        if !has_real_probe_data(source) {
            continue;
        }
        let next_idx = first_free_index(source).max(first_free.unwrap_or(0));

        let scored = filter_external_subtitles_for_source(
            source,
            provider_filename(source),
            subs,
            sub_langs,
            device_profile,
            dedup,
        );
        let source_filename = provider_filename(source).map(str::to_owned);
        for (i, sub) in scored
            .into_iter()
            .enumerate()
        {
            let mut stream = crate::conversions::subtitle_to_media_stream(sub);
            let idx = next_idx + i as i64;
            stream.index = idx;
            let format = crate::device_profile::text_subtitle_format(
                stream
                    .codec
                    .as_deref()
                    .unwrap_or_default(),
                device_profile,
            );
            stream.delivery_url = Some(format!(
                "/Videos/{item_id}/{source_id}/Subtitles/{idx}/0/Stream.{format}?ApiKey={api_key}",
                source_id = source.id,
            ));
            // No default is chosen here: the list is ranked (release match,
            // then the addon's own order), and the user's subtitle mode picks
            // from it in `resolve_default_streams_remembering`. A subtitle
            // named for another episode stays listed but is never picked.
            // A sidecar belongs to the file like its own tracks; everything
            // else an addon offers ranks after the file's own subtitles.
            stream.from_addon = !crate::subtitle_selection::is_local_sidecar(
                sub,
                source_filename.as_deref(),
            );
            stream.skip_default_selection =
                crate::subtitle_selection::release_fit(sub, source_filename.as_deref())
                    == crate::subtitle_selection::ReleaseFit::OtherEpisode;
            source
                .media_streams
                .push(stream);
        }
    }
}

fn has_real_probe_data(source: &api::MediaSourceInfo) -> bool {
    matches!(
        source
            .remux
            .as_ref()
            .and_then(|remux| remux.source),
        Some(api::ProbeOrigin::Ffprobe | api::ProbeOrigin::RemuxDb)
    ) && !source
        .media_streams
        .is_empty()
}

fn has_supported_embedded_subtitle(
    source: &api::MediaSourceInfo,
    external: &crate::addons::SubtitleInfo,
    device_profile: Option<&api::DeviceProfile>,
) -> bool {
    let Some(profile) = device_profile else {
        return false;
    };
    let external_language = crate::subtitle_selection::normalized_language(
        external
            .lang
            .as_deref(),
    );
    if external_language == "und" || external_language.is_empty() {
        return false;
    }

    source
        .media_streams
        .iter()
        .any(|stream| {
            if stream.type_ != api::MediaStreamType::Subtitle
                || stream.is_external
                || stream
                    .delivery_method
                    .as_ref()
                    .is_some_and(|method| method != &api::SubtitleDeliveryMethod::Embed)
                || stream.is_forced != external.is_forced
                || stream.is_hearing_impaired != external.is_hi
                || crate::subtitle_selection::normalized_language(
                    stream
                        .language
                        .as_deref(),
                ) != external_language
            {
                return false;
            }
            let Some(codec) = stream
                .codec
                .as_deref()
            else {
                return false;
            };
            profile
                .subtitle_profiles
                .iter()
                .any(|supported| {
                    supported.method == Some(api::SubtitleDeliveryMethod::Embed)
                        && supported
                            .format
                            .as_deref()
                            .is_some_and(|format| {
                                crate::device_profile::subtitle_codec_matches_profile(
                                    codec, format,
                                )
                            })
                })
        })
}

/// Drops embedded subtitle streams the device can't play embedded when a
/// matching addon external subtitle already covers them (same language,
/// forced flag, and hearing-impaired flag — the same "is this actually the
/// same track" bar `has_supported_embedded_subtitle` already uses in the
/// opposite direction).
///
/// Extracting an unsupported embedded subtitle on demand is a slow HTTP
/// round trip against the source file (the download endpoint has to seek
/// into it with ffmpeg) — there's no reason to offer that when a fast,
/// already-fetched external copy exists.
///
/// Must run before `resolve_default_streams`/`compute_transcode_reasons` in
/// playback.rs's per-source loop — those, not `apply_subtitle_delivery`, are
/// what actually pick the default subtitle and decide whether a burn-in
/// transcode is needed. Removing the stream from `media_streams` here is
/// what keeps them from ever considering it; this function doesn't (and
/// shouldn't need to) touch their logic.
pub(crate) fn drop_unsupported_embedded_subtitles_with_external_match(
    source: &mut api::MediaSourceInfo,
    external_subtitles: &[crate::addons::SubtitleInfo],
    device_profile: Option<&api::DeviceProfile>,
) {
    let keep = |stream: &api::MediaStream| {
        if stream.type_ != api::MediaStreamType::Subtitle || stream.is_external {
            return true;
        }
        let Some(codec) = stream
            .codec
            .as_deref()
            .and_then(|c| {
                c.parse::<crate::device_profile::SubtitleCodec>()
                    .ok()
            })
        else {
            return true;
        };
        if crate::device_profile::profile_embeds_subtitle_codec(device_profile, &codec)
        {
            // Would be Embed delivery anyway — free, keep it.
            return true;
        }
        let stream_language = crate::subtitle_selection::normalized_language(
            stream
                .language
                .as_deref(),
        );
        let has_replacement = external_subtitles
            .iter()
            .any(|ext| {
                ext.is_forced == stream.is_forced
                    && ext.is_hi == stream.is_hearing_impaired
                    && crate::subtitle_selection::normalized_language(
                        ext.lang
                            .as_deref(),
                    ) == stream_language
            });
        !has_replacement
    };
    // Hidden, not removed, so `Index` stays equal to the position.
    for stream in &mut source.media_streams {
        if !keep(stream) {
            crate::device_profile::hide_subtitle(stream);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::HeaderValue;

    use crate::integration_test::{auth_header_with_token, authenticated_server};

    const DEDUP_ON: SubtitleDedupSettings = SubtitleDedupSettings {
        enabled: true,
        max_external_per_language_when_disabled: 1,
    };

    /// Jellyfin's tickless subtitle route (`.../Subtitles/{index}/Stream.{format}`,
    /// no start-position-ticks segment) must dispatch to the same handler as the
    /// canonical route. With a non-existent item both produce the identical
    /// handler response — an unregistered route would yield axum's bare 404.
    #[tokio::test]
    async fn tickless_subtitle_route_dispatches_to_handler() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let bogus = "00000000-0000-0000-0000-000000000000";
        let _ = &guard;

        let canonical = server
            .get(&format!("/videos/{bogus}/{bogus}/subtitles/2/0/stream.ass"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .expect_failure()
            .await;
        let tickless = server
            .get(&format!("/videos/{bogus}/{bogus}/subtitles/2/stream.ass"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .expect_failure()
            .await;

        assert_eq!(
            canonical.status_code(),
            tickless.status_code(),
            "both subtitle route forms must reach the same handler"
        );
        assert!(
            !tickless
                .text()
                .is_empty(),
            "tickless route must dispatch to the subtitle handler, not a bare route-miss 404"
        );
    }

    #[test]
    fn ass_requests_use_a_native_cache_separate_from_srt() {
        let data_dir = std::path::Path::new("/data");
        let item_id = Uuid::nil();
        let media_source_id = Uuid::nil();

        let srt = subtitle_cache_path(
            data_dir,
            item_id,
            media_source_id,
            2,
            &api::SubtitleCodec::Srt,
        );
        let ass = subtitle_cache_path(
            data_dir,
            item_id,
            media_source_id,
            2,
            &api::SubtitleCodec::Ass,
        );

        assert_eq!(
            srt,
            data_dir
                .join("subtitle-cache")
                .join(format!("{item_id}_{media_source_id}_2.srt"))
        );
        assert_eq!(
            ass,
            data_dir
                .join("subtitle-cache")
                .join(format!("{item_id}_{media_source_id}_2.ass"))
        );
        assert_ne!(srt, ass);
    }

    #[test]
    fn pgs_cache_path_is_scoped_per_source_and_track() {
        let data_dir = std::path::Path::new("/data");
        let item = Uuid::nil();
        let a = pgs_cache_path(data_dir, item, Uuid::from_u128(1), 3);
        let b = pgs_cache_path(data_dir, item, Uuid::from_u128(2), 3);
        let c = pgs_cache_path(data_dir, item, Uuid::from_u128(1), 4);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_eq!(
            a.extension()
                .and_then(|e| e.to_str()),
            Some("sup")
        );
        assert_eq!(
            a.parent(),
            Some(
                data_dir
                    .join("subtitle-cache")
                    .as_path()
            )
        );
    }

    #[tokio::test]
    async fn cached_pgs_track_is_served_without_running_ffmpeg() {
        let dir = tempfile::tempdir().unwrap();
        let item = Uuid::from_u128(7);
        let source = Uuid::from_u128(8);
        let path = pgs_cache_path(dir.path(), item, source, 2);
        std::fs::create_dir_all(
            path.parent()
                .unwrap(),
        )
        .unwrap();
        std::fs::write(&path, b"PG\x00\x01fake").unwrap();

        // An unreachable input: any ffmpeg run would fail, so Ok proves the
        // cache was used.
        let got = ensure_pgs_cached(
            dir.path(),
            "http://127.0.0.1:9/never",
            item,
            source,
            2,
            "0:s:0",
        )
        .await
        .unwrap();
        assert_eq!(got, path);
    }

    #[tokio::test]
    async fn failed_pgs_extraction_leaves_no_cache_file() {
        let dir = tempfile::tempdir().unwrap();
        let item = Uuid::from_u128(9);
        let source = Uuid::from_u128(10);
        let result = ensure_pgs_cached(
            dir.path(),
            "http://127.0.0.1:9/never",
            item,
            source,
            2,
            "0:s:0",
        )
        .await;
        assert!(result.is_err());
        let path = pgs_cache_path(dir.path(), item, source, 2);
        assert!(!path.exists());
        assert!(!subtitle_cache_tmp_path(&path).exists());
    }

    #[test]
    fn subtitle_cache_path_is_scoped_per_media_source() {
        // Regression test: two sources of the same item (different
        // releases/qualities) must never collide on the same cache file,
        // even if they happen to number a subtitle stream the same way.
        let data_dir = std::path::Path::new("/data");
        let item_id = Uuid::nil();
        let source_a = Uuid::from_u128(1);
        let source_b = Uuid::from_u128(2);

        let a = subtitle_cache_path(
            data_dir,
            item_id,
            source_a,
            2,
            &api::SubtitleCodec::Srt,
        );
        let b = subtitle_cache_path(
            data_dir,
            item_id,
            source_b,
            2,
            &api::SubtitleCodec::Srt,
        );

        assert_ne!(
            a, b,
            "the same item_id/stream_index from two different media sources must not share a cache file"
        );
    }

    #[test]
    fn native_ass_extraction_preserves_the_original_stream() {
        let cache = subtitle_cache_codec("ass");

        assert_eq!(cache, api::SubtitleCodec::Ass);
        assert_eq!(subtitle_cache_ffmpeg_codec(&cache, Some("ass")), "copy");
        assert_eq!(subtitle_cache_ffmpeg_codec(&cache, Some("SSA")), "copy");
        assert_eq!(cache.to_string(), "ass");
    }

    #[test]
    fn non_ass_source_is_converted_when_ass_is_requested() {
        let cache = subtitle_cache_codec("ssa");

        assert_eq!(cache, api::SubtitleCodec::Ass);
        assert_eq!(subtitle_cache_ffmpeg_codec(&cache, Some("subrip")), "ass");
    }

    #[test]
    fn sidecars_follow_existing_stream_indexes() {
        let mut source = api::MediaSourceInfo {
            media_streams: vec![
                api::MediaStream {
                    index: 0,
                    type_: api::MediaStreamType::Video,
                    ..Default::default()
                },
                api::MediaStream {
                    index: 2,
                    type_: api::MediaStreamType::Audio,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let subtitles = vec![crate::addons::SubtitleInfo {
            id: "sidecar-4".to_string(),
            url: Some(crate::stream::StreamDescriptor::http(
                "https://example.com/Movie.en.srt",
            )),
            lang: Some("en".to_string()),
            is_forced: false,
            is_hi: false,
            filename: None,
            from_trusted: None,
            ai_translated: None,
        }];

        let routes = inject_sidecar_subtitles(&mut source, subtitles);

        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].index, 3);
        assert_eq!(source.media_streams[2].index, 3);
        assert_eq!(
            source.media_streams[2]
                .codec
                .as_deref(),
            Some("subrip")
        );
    }

    #[test]
    fn external_subtitles_follow_sidecars() {
        assert_eq!(next_external_subtitle_index([0, 1], [2]), 3);
    }

    /// An embedded subtitle dropped for the device keeps its number: an addon
    /// subtitle after it must not take it, or a transcode asked for the addon
    /// one would map the embedded stream (#938).
    #[test]
    fn addon_subtitles_are_numbered_after_streams_dropped_for_the_device() {
        let mut source = api::MediaSourceInfo {
            id: Uuid::new_v4(),
            media_streams: vec![
                api::MediaStream {
                    index: 0,
                    type_: api::MediaStreamType::Video,
                    ..Default::default()
                },
                api::MediaStream {
                    index: 1,
                    type_: api::MediaStreamType::Audio,
                    ..Default::default()
                },
            ],
            remux: Some(api::MediaSourceRemuxInfo {
                source: Some(api::ProbeOrigin::Ffprobe),
                provider_info: Some(serde_json::json!({"filename": "Movie.mkv"})),
            }),
            ..Default::default()
        };
        // The probe also found PGS tracks 2..=4, dropped for this device.
        let first_free = 5;
        let addon = crate::addons::SubtitleInfo {
            id: "addon-en".into(),
            url: Some(crate::stream::StreamDescriptor::Http {
                url: "https://subs.example/en.srt".into(),
                request_headers: Default::default(),
                response_headers: Default::default(),
            }),
            lang: Some("eng".into()),
            is_forced: false,
            is_hi: false,
            filename: Some("en.srt".into()),
            from_trusted: None,
            ai_translated: None,
        };

        append_external_subtitles(
            std::slice::from_mut(&mut source),
            Some(first_free),
            &[addon],
            &["en".into()],
            None,
            Uuid::new_v4(),
            "key",
            DEDUP_ON,
        );

        let external: Vec<i64> = source
            .media_streams
            .iter()
            .filter(|s| s.is_external)
            .map(|s| s.index)
            .collect();
        assert_eq!(external, [5]);
    }

    #[tokio::test]
    async fn an_srt_link_never_serves_webvtt() {
        let srt = "1\n00:00:01,000 --> 00:00:02,500\nHello.\n\n";
        let served = async |body: &'static str| {
            let response =
                external_subtitle_response(axum::body::Bytes::from(body), "srt");
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            String::from_utf8(bytes.to_vec()).unwrap()
        };
        assert_eq!(served(srt).await, srt, "SRT is passed on as it is");
        assert_eq!(
            served(
                "\u{FEFF}WEBVTT\r\n\r\nNOTE made up\r\n\r\nintro\r\n00:01.000 --> 00:02.500 align:start\r\nHello.\r\n\r\n01:00:03.000 --> 01:00:04.000\r\nTwo\r\nlines...\r\n"
            )
            .await,
            format!("{srt}2\n01:00:03,000 --> 01:00:04,000\nTwo\nlines...\n\n")
        );
    }

    /// The link has to serve the format `Codec` names when the device takes it
    /// (#1030), and WebVTT when it doesn't.
    #[test]
    fn external_subtitle_links_match_the_codec_the_device_takes() {
        let sub = |ext: &str| crate::addons::SubtitleInfo {
            id: ext.into(),
            url: Some(crate::stream::StreamDescriptor::Local(
                format!("/library/Movie.en.{ext}").into(),
            )),
            lang: Some("eng".into()),
            is_forced: false,
            is_hi: false,
            filename: Some(format!("Movie.en.{ext}")),
            from_trusted: None,
            ai_translated: None,
        };
        let formats = |declared: &[&str]| {
            let profile = api::DeviceProfile {
                subtitle_profiles: declared
                    .iter()
                    .map(|format| api::SubtitleProfile {
                        format: Some(format.to_string()),
                        method: Some(api::SubtitleDeliveryMethod::External),
                    })
                    .collect(),
                ..Default::default()
            };
            ["srt", "ass", "vtt"].map(|ext| {
                let mut appended = vec![api::MediaSourceInfo {
                    id: Uuid::new_v4(),
                    media_streams: vec![api::MediaStream {
                        type_: api::MediaStreamType::Video,
                        ..Default::default()
                    }],
                    remux: Some(api::MediaSourceRemuxInfo {
                        source: Some(api::ProbeOrigin::Ffprobe),
                        provider_info: None,
                    }),
                    ..Default::default()
                }];
                let mut sidecar = appended[0].clone();
                append_external_subtitles(
                    &mut appended,
                    None,
                    &[sub(ext)],
                    &[],
                    Some(&profile),
                    Uuid::new_v4(),
                    "key",
                    DEDUP_ON,
                );
                push_local_sidecars(
                    &mut sidecar,
                    1,
                    &[sub(ext)],
                    Uuid::new_v4(),
                    "key",
                );
                crate::playback::decision::apply_subtitle_delivery(
                    &mut sidecar,
                    Uuid::new_v4(),
                    "key",
                    &Some(profile.clone()),
                    api::EmbeddedSubtitleHandling::Burn,
                    false,
                );
                let [a, b] = [&appended[0], &sidecar].map(|source| {
                    let url = source.media_streams[1]
                        .delivery_url
                        .clone()
                        .unwrap();
                    let (path, _) = url
                        .split_once('?')
                        .unwrap();
                    path.rsplit_once('.')
                        .unwrap()
                        .1
                        .to_string()
                });
                assert_eq!(a, b, "both lists agree on .{ext}");
                a
            })
        };
        assert_eq!(formats(&["srt", "subrip", "vtt"]), ["srt", "vtt", "vtt"]);
        assert_eq!(formats(&["vtt", "ass"]), ["vtt", "ass", "vtt"]);
        assert_eq!(formats(&[]), ["vtt", "vtt", "vtt"]);
    }

    /// A local sidecar outside the preferred languages is listed, but it must
    /// not become the default subtitle.
    #[test]
    fn local_sidecar_in_another_language_is_not_made_the_default() {
        let local = |name: &str, lang: &str| crate::addons::SubtitleInfo {
            id: name.into(),
            url: Some(crate::stream::StreamDescriptor::Local(
                format!("/library/{name}").into(),
            )),
            lang: Some(lang.into()),
            is_forced: false,
            is_hi: false,
            filename: Some(name.into()),
            from_trusted: None,
            ai_translated: None,
        };
        let source = || api::MediaSourceInfo {
            id: Uuid::new_v4(),
            media_streams: vec![api::MediaStream {
                index: 0,
                type_: api::MediaStreamType::Video,
                ..Default::default()
            }],
            remux: Some(api::MediaSourceRemuxInfo {
                source: Some(api::ProbeOrigin::Ffprobe),
                provider_info: Some(serde_json::json!({"filename": "Movie.mkv"})),
            }),
            ..Default::default()
        };

        let mut sources = vec![source()];
        append_external_subtitles(
            &mut sources,
            None,
            &[local("Movie.fr.srt", "fre")],
            &["en".into()],
            None,
            Uuid::new_v4(),
            "key",
            DEDUP_ON,
        );
        assert_eq!(
            sources[0]
                .media_streams
                .len(),
            2,
            "still listed"
        );
        assert_eq!(sources[0].default_subtitle_stream_index, None);

        let mut sources = vec![source()];
        append_external_subtitles(
            &mut sources,
            None,
            &[local("Movie.fr.srt", "fre"), local("Movie.en.srt", "eng")],
            &["en".into()],
            None,
            Uuid::new_v4(),
            "key",
            DEDUP_ON,
        );
        // Appending only lists and ranks; the user's subtitle mode picks the
        // default later, in `resolve_default_streams_remembering`.
        assert_eq!(sources[0].default_subtitle_stream_index, None);
        assert!(
            sources[0]
                .media_streams
                .iter()
                .all(|s| !s.is_default)
        );
    }

    #[test]
    fn external_subtitles_only_follow_real_probe_streams() {
        let item_id = Uuid::new_v4();
        let existing = vec![
            api::MediaStream {
                index: 0,
                type_: api::MediaStreamType::Video,
                ..Default::default()
            },
            api::MediaStream {
                index: 2,
                type_: api::MediaStreamType::Subtitle,
                codec: Some("subrip".into()),
                ..Default::default()
            },
        ];
        let mut sources = vec![
            api::MediaSourceInfo {
                id: Uuid::new_v4(),
                media_streams: existing.clone(),
                remux: Some(api::MediaSourceRemuxInfo {
                    source: Some(api::ProbeOrigin::Ffprobe),
                    provider_info: Some(
                        serde_json::json!({"filename": "Movie.2026.mkv"}),
                    ),
                }),
                ..Default::default()
            },
            api::MediaSourceInfo {
                id: Uuid::new_v4(),
                media_streams: existing.clone(),
                remux: Some(api::MediaSourceRemuxInfo {
                    source: Some(api::ProbeOrigin::FilenameGuess),
                    ..Default::default()
                }),
                ..Default::default()
            },
            api::MediaSourceInfo {
                id: Uuid::new_v4(),
                ..Default::default()
            },
            api::MediaSourceInfo {
                id: Uuid::new_v4(),
                media_streams: existing,
                ..Default::default()
            },
        ];
        let subs = vec![crate::addons::SubtitleInfo {
            id: "external".into(),
            url: Some(crate::stream::StreamDescriptor::http(
                "https://example.com/Movie.2026.srt",
            )),
            lang: Some("eng".into()),
            is_forced: false,
            is_hi: false,
            filename: Some("Movie.2026.srt".into()),
            from_trusted: None,
            ai_translated: None,
        }];

        append_external_subtitles(
            &mut sources,
            None,
            &subs,
            &[],
            None,
            item_id,
            "test-key",
            DEDUP_ON,
        );

        assert_eq!(
            sources[0]
                .media_streams
                .len(),
            3
        );
        assert_eq!(sources[0].media_streams[2].index, 3);
        assert_eq!(sources[0].media_streams[2].is_external, true);
        assert_eq!(
            sources[1]
                .media_streams
                .len(),
            2
        );
        assert!(
            sources[2]
                .media_streams
                .is_empty()
        );
        assert_eq!(
            sources[3]
                .media_streams
                .len(),
            2
        );
    }

    #[test]
    fn supported_embedded_subtitle_replaces_only_the_matching_external_variant() {
        let item_id = Uuid::new_v4();
        let source = api::MediaSourceInfo {
            id: Uuid::new_v4(),
            media_streams: vec![api::MediaStream {
                index: 2,
                type_: api::MediaStreamType::Subtitle,
                codec: Some("pgssub".into()),
                language: Some("eng".into()),
                ..Default::default()
            }],
            remux: Some(api::MediaSourceRemuxInfo {
                source: Some(api::ProbeOrigin::Ffprobe),
                ..Default::default()
            }),
            ..Default::default()
        };
        let external = crate::addons::SubtitleInfo {
            id: "regular".into(),
            url: None,
            lang: Some("en".into()),
            is_forced: false,
            is_hi: false,
            filename: None,
            from_trusted: None,
            ai_translated: None,
        };
        let embed_profile = api::DeviceProfile {
            subtitle_profiles: vec![api::SubtitleProfile {
                format: Some("pgs".into()),
                method: Some(api::SubtitleDeliveryMethod::Embed),
            }],
            ..Default::default()
        };
        let external_profile = api::DeviceProfile {
            subtitle_profiles: vec![api::SubtitleProfile {
                format: Some("pgs".into()),
                method: Some(api::SubtitleDeliveryMethod::External),
            }],
            ..Default::default()
        };

        let mut sources = vec![source.clone()];
        append_external_subtitles(
            &mut sources,
            None,
            &[external.clone()],
            &[],
            Some(&embed_profile),
            item_id,
            "test-key",
            DEDUP_ON,
        );
        assert_eq!(
            sources[0]
                .media_streams
                .len(),
            1
        );

        for profile in [None, Some(&external_profile)] {
            let mut sources = vec![source.clone()];
            append_external_subtitles(
                &mut sources,
                None,
                &[external.clone()],
                &[],
                profile,
                item_id,
                "test-key",
                DEDUP_ON,
            );
            assert_eq!(
                sources[0]
                    .media_streams
                    .len(),
                2
            );
        }

        let mut forced = external.clone();
        forced.is_forced = true;
        let mut sources = vec![source.clone()];
        append_external_subtitles(
            &mut sources,
            None,
            &[forced],
            &[],
            Some(&embed_profile),
            item_id,
            "test-key",
            DEDUP_ON,
        );
        assert_eq!(
            sources[0]
                .media_streams
                .len(),
            2
        );

        let mut external_source = source;
        external_source.media_streams[0].delivery_method =
            Some(api::SubtitleDeliveryMethod::External);
        let mut sources = vec![external_source];
        append_external_subtitles(
            &mut sources,
            None,
            &[external],
            &[],
            Some(&embed_profile),
            item_id,
            "test-key",
            DEDUP_ON,
        );
        assert_eq!(
            sources[0]
                .media_streams
                .len(),
            2
        );
    }

    #[test]
    fn dutch_bibliographic_code_does_not_duplicate_embedded_subtitle() {
        let source = api::MediaSourceInfo {
            id: Uuid::new_v4(),
            media_streams: vec![api::MediaStream {
                index: 2,
                type_: api::MediaStreamType::Subtitle,
                codec: Some("PGSSUB".into()),
                language: Some("nld".into()),
                ..Default::default()
            }],
            remux: Some(api::MediaSourceRemuxInfo {
                source: Some(api::ProbeOrigin::RemuxDb),
                ..Default::default()
            }),
            ..Default::default()
        };
        let external = crate::addons::SubtitleInfo {
            id: "dutch".into(),
            url: None,
            lang: Some("dut".into()),
            is_forced: false,
            is_hi: false,
            filename: None,
            from_trusted: None,
            ai_translated: None,
        };
        let profile = api::DeviceProfile {
            subtitle_profiles: vec![api::SubtitleProfile {
                format: Some("pgs".into()),
                method: Some(api::SubtitleDeliveryMethod::Embed),
            }],
            ..Default::default()
        };

        let mut sources = vec![source];
        append_external_subtitles(
            &mut sources,
            None,
            &[external],
            &[],
            Some(&profile),
            Uuid::new_v4(),
            "test-key",
            DEDUP_ON,
        );
        assert_eq!(
            sources[0]
                .media_streams
                .len(),
            1
        );
    }

    #[test]
    fn dedup_disabled_keeps_multiple_external_candidates_up_to_the_cap() {
        let source = api::MediaSourceInfo {
            id: Uuid::new_v4(),
            media_streams: vec![api::MediaStream {
                index: 2,
                type_: api::MediaStreamType::Subtitle,
                codec: Some("pgssub".into()),
                language: Some("eng".into()),
                ..Default::default()
            }],
            remux: Some(api::MediaSourceRemuxInfo {
                source: Some(api::ProbeOrigin::Ffprobe),
                ..Default::default()
            }),
            ..Default::default()
        };
        let embed_profile = api::DeviceProfile {
            subtitle_profiles: vec![api::SubtitleProfile {
                format: Some("pgs".into()),
                method: Some(api::SubtitleDeliveryMethod::Embed),
            }],
            ..Default::default()
        };
        let regular = crate::addons::SubtitleInfo {
            id: "regular".into(),
            url: None,
            lang: Some("en".into()),
            is_forced: false,
            is_hi: false,
            filename: None,
            from_trusted: None,
            ai_translated: None,
        };
        let mut forced = regular.clone();
        forced.id = "forced".into();
        forced.is_forced = true;

        // Dedup on: the embedded English track (Embed-supported) suppresses
        // both external candidates for English.
        let mut sources = vec![source.clone()];
        append_external_subtitles(
            &mut sources,
            None,
            &[regular.clone(), forced.clone()],
            &[],
            Some(&embed_profile),
            Uuid::new_v4(),
            "test-key",
            DEDUP_ON,
        );
        assert_eq!(
            sources[0]
                .media_streams
                .len(),
            1,
            "dedup on: embedded already covers English, no external added"
        );

        // Dedup off with a cap of 2: both externals show up alongside the
        // embedded track, even though the embedded one would otherwise
        // suppress a same-flavor external.
        let mut sources = vec![source];
        append_external_subtitles(
            &mut sources,
            None,
            &[regular, forced],
            &[],
            Some(&embed_profile),
            Uuid::new_v4(),
            "test-key",
            SubtitleDedupSettings {
                enabled: false,
                max_external_per_language_when_disabled: 2,
            },
        );
        assert_eq!(
            sources[0]
                .media_streams
                .len(),
            3,
            "dedup off: embedded track plus both external candidates, up to the cap"
        );
    }

    fn dutch_pgs_source() -> api::MediaSourceInfo {
        api::MediaSourceInfo {
            id: Uuid::new_v4(),
            media_streams: vec![api::MediaStream {
                index: 2,
                type_: api::MediaStreamType::Subtitle,
                codec: Some("pgssub".into()),
                language: Some("dut".into()),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn no_embed_profile() -> api::DeviceProfile {
        // Supports the codec for some non-Embed method (or not at all) —
        // either way, profile_embeds_subtitle_codec must say no.
        api::DeviceProfile::default()
    }

    #[test]
    fn drops_unsupported_embedded_subtitle_with_a_matching_external() {
        let mut source = dutch_pgs_source();
        let external = crate::addons::SubtitleInfo {
            id: "dutch".into(),
            url: None,
            lang: Some("dut".into()),
            is_forced: false,
            is_hi: false,
            filename: None,
            from_trusted: None,
            ai_translated: None,
        };
        drop_unsupported_embedded_subtitles_with_external_match(
            &mut source,
            &[external],
            Some(&no_embed_profile()),
        );
        assert_eq!(
            source
                .media_streams
                .len(),
            1,
            "the hidden subtitle keeps its place in the list"
        );
        assert_eq!(
            source.media_streams[0].type_,
            api::MediaStreamType::Data,
            "unsupported embedded subtitle with a matching external must be hidden"
        );
    }

    /// #1036: clients look streams up by position, so hiding a subtitle must
    /// keep every stream's `Index` equal to its position.
    #[test]
    fn hidden_subtitle_keeps_index_equal_to_position() {
        let mut source = api::MediaSourceInfo {
            id: Uuid::new_v4(),
            media_streams: vec![
                api::MediaStream {
                    index: 0,
                    type_: api::MediaStreamType::Video,
                    ..Default::default()
                },
                api::MediaStream {
                    index: 1,
                    type_: api::MediaStreamType::Audio,
                    ..Default::default()
                },
                api::MediaStream {
                    index: 2,
                    type_: api::MediaStreamType::Subtitle,
                    codec: Some("pgssub".into()),
                    language: Some("dut".into()),
                    ..Default::default()
                },
                api::MediaStream {
                    index: 3,
                    type_: api::MediaStreamType::Subtitle,
                    codec: Some("pgssub".into()),
                    language: Some("eng".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let external = crate::addons::SubtitleInfo {
            id: "dutch".into(),
            url: None,
            lang: Some("dut".into()),
            is_forced: false,
            is_hi: false,
            filename: None,
            from_trusted: None,
            ai_translated: None,
        };
        drop_unsupported_embedded_subtitles_with_external_match(
            &mut source,
            &[external],
            Some(&no_embed_profile()),
        );
        for (position, stream) in source
            .media_streams
            .iter()
            .enumerate()
        {
            assert_eq!(stream.index, position as i64);
        }
        assert_eq!(source.media_streams[2].type_, api::MediaStreamType::Data);
        assert_eq!(
            source.media_streams[3].type_,
            api::MediaStreamType::Subtitle
        );
    }

    #[test]
    fn keeps_unsupported_embedded_subtitle_without_a_language_match() {
        let mut source = dutch_pgs_source();
        // Different language — not a replacement for the Dutch track.
        let external = crate::addons::SubtitleInfo {
            id: "english".into(),
            url: None,
            lang: Some("eng".into()),
            is_forced: false,
            is_hi: false,
            filename: None,
            from_trusted: None,
            ai_translated: None,
        };
        drop_unsupported_embedded_subtitles_with_external_match(
            &mut source,
            &[external],
            Some(&no_embed_profile()),
        );
        assert_eq!(
            source.media_streams[0].type_,
            api::MediaStreamType::Subtitle,
            "a different-language external must not hide the embedded track"
        );
    }

    #[test]
    fn keeps_embed_supported_subtitle_even_with_a_matching_external() {
        let mut source = dutch_pgs_source();
        let external = crate::addons::SubtitleInfo {
            id: "dutch".into(),
            url: None,
            lang: Some("dut".into()),
            is_forced: false,
            is_hi: false,
            filename: None,
            from_trusted: None,
            ai_translated: None,
        };
        let profile = api::DeviceProfile {
            subtitle_profiles: vec![api::SubtitleProfile {
                format: Some("pgs".into()),
                method: Some(api::SubtitleDeliveryMethod::Embed),
            }],
            ..Default::default()
        };
        drop_unsupported_embedded_subtitles_with_external_match(
            &mut source,
            &[external],
            Some(&profile),
        );
        assert_eq!(
            source.media_streams[0].type_,
            api::MediaStreamType::Subtitle,
            "an embed-supported subtitle is free to deliver — never drop it in favor of external"
        );
    }

    fn source_with_subtitles(streams: Vec<api::MediaStream>) -> api::MediaSourceInfo {
        api::MediaSourceInfo {
            id: Uuid::new_v4(),
            media_streams: streams,
            ..Default::default()
        }
    }

    #[test]
    fn requested_ass_output_is_planned_for_an_srt_track() {
        let source = source_with_subtitles(vec![api::MediaStream {
            index: 2,
            type_: api::MediaStreamType::Subtitle,
            codec: Some("subrip".into()),
            is_external: false,
            ..Default::default()
        }]);

        let plain = extractable_subtitles(&source, None);
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].cache_codec, api::SubtitleCodec::Srt);

        let planned =
            extractable_subtitles(&source, Some((2, &api::SubtitleCodec::Ass)));
        let ass = planned
            .iter()
            .find(|s| s.cache_codec == api::SubtitleCodec::Ass)
            .expect("the requested ASS output must be planned");
        assert_eq!(ass.stream_index, 2);
        assert_eq!(ass.ffmpeg_codec, "ass");
        assert_eq!(planned.len(), 2);

        let other = extractable_subtitles(&source, Some((9, &api::SubtitleCodec::Ass)));
        assert_eq!(other.len(), 1);
    }

    #[test]
    fn extractable_subtitles_skips_external_and_image_streams_and_orders_by_index() {
        let source = source_with_subtitles(vec![
            api::MediaStream {
                index: 5,
                type_: api::MediaStreamType::Subtitle,
                codec: Some("subrip".into()),
                is_external: false,
                ..Default::default()
            },
            api::MediaStream {
                index: 1,
                type_: api::MediaStreamType::Subtitle,
                codec: Some("mov_text".into()),
                is_external: false,
                ..Default::default()
            },
            api::MediaStream {
                index: 3,
                type_: api::MediaStreamType::Subtitle,
                codec: Some("subrip".into()),
                is_external: true,
                ..Default::default()
            },
            api::MediaStream {
                index: 2,
                type_: api::MediaStreamType::Subtitle,
                codec: Some("hdmv_pgs_subtitle".into()),
                is_external: false,
                ..Default::default()
            },
            api::MediaStream {
                index: 0,
                type_: api::MediaStreamType::Audio,
                codec: Some("aac".into()),
                ..Default::default()
            },
        ]);

        let extractable = extractable_subtitles(&source, None);
        let indexes: Vec<i64> = extractable
            .iter()
            .map(|s| s.stream_index)
            .collect();
        assert_eq!(
            indexes,
            vec![1, 5],
            "external, non-subtitle, and image/bitmap subtitle streams must be \
             excluded (ffmpeg can't convert PGS/VobSub to a text codec — one in \
             the batch would fail the whole ffmpeg invocation), remaining ones \
             sorted by index"
        );
        // map_spec is the ordinal among *all* embedded subtitle streams
        // (image included, per ffmpeg's own 0:s:N numbering) — index 2 (the
        // PGS stream) consumes ordinal 1, so stream 5 lands on "0:s:2", not
        // "0:s:1". Getting this wrong maps the wrong track in the batch
        // extraction ffmpeg command.
        assert_eq!(extractable[0].map_spec, "0:s:0");
        assert_eq!(extractable[1].map_spec, "0:s:2");
        assert_eq!(extractable[0].cache_codec, api::SubtitleCodec::Srt);
        assert_eq!(extractable[1].cache_codec, api::SubtitleCodec::Srt);
    }

    #[test]
    fn is_known_text_codec_rejects_unknown_and_missing_codecs() {
        let sub = |index: i64, codec: Option<&str>| api::MediaStream {
            index,
            type_: api::MediaStreamType::Subtitle,
            codec: codec.map(Into::into),
            ..Default::default()
        };
        let source = source_with_subtitles(vec![
            sub(0, Some("subrip")),
            sub(1, Some("xsub")),
            sub(2, None),
            sub(3, Some("hdmv_pgs_subtitle")),
        ]);
        let known: Vec<bool> = source
            .media_streams
            .iter()
            .map(is_known_text_codec)
            .collect();
        assert_eq!(known, [true, false, false, false]);
    }

    #[test]
    fn extractable_subtitles_gives_native_ass_a_second_srt_output() {
        // A VTT/SRT/JSON request is always served from the SRT cache. Without
        // this second output, a stream whose native codec is ASS would only
        // ever get a .ass file, and such a request would 404 forever.
        let source = source_with_subtitles(vec![api::MediaStream {
            index: 0,
            type_: api::MediaStreamType::Subtitle,
            codec: Some("ass".into()),
            ..Default::default()
        }]);

        let extractable = extractable_subtitles(&source, None);
        assert_eq!(
            extractable.len(),
            2,
            "a native ASS stream must produce both an .ass and an .srt output"
        );
        assert!(
            extractable
                .iter()
                .all(|s| s.stream_index == 0 && s.map_spec == "0:s:0"),
            "both outputs come from the same mapped input stream: {extractable:?}"
        );
        assert!(
            extractable
                .iter()
                .any(|s| s.cache_codec == api::SubtitleCodec::Ass)
                && extractable
                    .iter()
                    .any(|s| s.cache_codec == api::SubtitleCodec::Srt),
            "expected one native-ASS (copy) output and one SRT-converted output: {extractable:?}"
        );
        let ass_output = extractable
            .iter()
            .find(|s| s.cache_codec == api::SubtitleCodec::Ass)
            .unwrap();
        assert_eq!(
            ass_output.ffmpeg_codec, "copy",
            "native ASS should be stream-copied, not re-encoded"
        );
        let srt_output = extractable
            .iter()
            .find(|s| s.cache_codec == api::SubtitleCodec::Srt)
            .unwrap();
        assert_eq!(srt_output.ffmpeg_codec, "srt");
    }

    #[test]
    fn build_subtitle_extraction_args_has_one_input_and_one_map_pair_per_output() {
        let data_dir = std::path::Path::new("/tmp/remux-subtitle-test");
        let item_id = Uuid::new_v4();
        // subrip -> 1 SRT output. ass -> 2 outputs (ass copy + srt convert),
        // both mapped from the same input stream. PGS is excluded entirely.
        let source = source_with_subtitles(vec![
            api::MediaStream {
                index: 0,
                type_: api::MediaStreamType::Subtitle,
                codec: Some("subrip".into()),
                ..Default::default()
            },
            api::MediaStream {
                index: 1,
                type_: api::MediaStreamType::Subtitle,
                codec: Some("ass".into()),
                ..Default::default()
            },
            api::MediaStream {
                index: 2,
                type_: api::MediaStreamType::Subtitle,
                codec: Some("hdmv_pgs_subtitle".into()),
                ..Default::default()
            },
        ]);
        let streams = extractable_subtitles(&source, None);
        assert_eq!(streams.len(), 3, "1 (subrip) + 2 (ass) + 0 (pgs, excluded)");

        let (args, cache_paths) = build_subtitle_extraction_args(
            data_dir,
            "http://example.com/stream.mkv",
            item_id,
            Uuid::new_v4(),
            &streams,
        )
        .expect("arg construction should not fail for a valid path");

        // Exactly one -i (single ffmpeg process reads the file once), and it
        // comes before every -map (single input feeding every output).
        let input_positions: Vec<usize> = args
            .iter()
            .enumerate()
            .filter(|(_, a)| a.as_str() == "-i")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            input_positions.len(),
            1,
            "expected exactly one -i: {args:?}"
        );
        let input_pos = input_positions[0];
        assert_eq!(args[input_pos + 1], "http://example.com/stream.mkv");
        let first_map_pos = args
            .iter()
            .position(|a| a == "-map")
            .expect("expected at least one -map");
        assert!(
            input_pos < first_map_pos,
            "-i must precede every -map: {args:?}"
        );

        // http source should get reconnect args.
        assert!(
            args.contains(&"-reconnect".to_string()),
            "http input should carry reconnect args: {args:?}"
        );

        // One -map/-c:s pair per output, and one (tmp, final) path pair per output.
        let map_count = args
            .iter()
            .filter(|a| a.as_str() == "-map")
            .count();
        let codec_count = args
            .iter()
            .filter(|a| a.as_str() == "-c:s")
            .count();
        assert_eq!(map_count, 3, "expected one -map per output: {args:?}");
        assert_eq!(codec_count, 3, "expected one -c:s per output: {args:?}");
        assert_eq!(cache_paths.len(), 3);

        // subrip (ordinal 0) maps once; ass (ordinal 1) maps twice — once for
        // each of its two outputs — from the same input stream.
        let map_specs: Vec<&String> = args
            .windows(2)
            .filter(|w| w[0] == "-map")
            .map(|w| &w[1])
            .collect();
        assert_eq!(map_specs, vec!["0:s:0", "0:s:1", "0:s:1"]);

        // ffmpeg is only ever pointed at .tmp output paths — the final cache
        // path is populated by an atomic rename after success, never written
        // to directly, so a concurrent reader can never see a partial file.
        for (tmp, final_path) in &cache_paths {
            assert!(
                tmp.to_str()
                    .unwrap()
                    .ends_with(".tmp"),
                "ffmpeg output path should be a .tmp path: {tmp:?}"
            );
            assert_ne!(tmp, final_path);
            assert!(
                args.contains(
                    &tmp.to_str()
                        .unwrap()
                        .to_string()
                ),
                "the .tmp path must be what's actually passed to ffmpeg: {args:?}"
            );
            assert!(
                !args.contains(
                    &final_path
                        .to_str()
                        .unwrap()
                        .to_string()
                ),
                "the final cache path must never be passed to ffmpeg directly: {args:?}"
            );
        }
    }

    fn sub_stream(index: i64, codec: &str) -> api::MediaStream {
        api::MediaStream {
            index,
            type_: api::MediaStreamType::Subtitle,
            codec: Some(codec.into()),
            ..Default::default()
        }
    }

    fn video_stream(width: Option<i64>, height: Option<i64>) -> api::MediaStream {
        api::MediaStream {
            index: 0,
            type_: api::MediaStreamType::Video,
            codec: Some("h264".into()),
            width,
            height,
            ..Default::default()
        }
    }

    fn extraction_args(
        source: &api::MediaSourceInfo,
        requested: Option<(i64, &api::SubtitleCodec)>,
    ) -> Vec<String> {
        let streams = extractable_subtitles(source, requested);
        build_subtitle_extraction_args(
            std::path::Path::new("/tmp/remux-subtitle-test"),
            "/mnt/media/movie.mp4",
            Uuid::new_v4(),
            Uuid::new_v4(),
            &streams,
        )
        .expect("arg construction should not fail for a valid path")
        .0
    }

    #[test]
    fn mov_text_gets_the_video_size_so_ass_matches_the_picture() {
        let source = source_with_subtitles(vec![
            video_stream(Some(1920), Some(1080)),
            sub_stream(1, "hdmv_pgs_subtitle"),
            sub_stream(2, "mov_text"),
        ]);
        let args = extraction_args(&source, None);

        // The PGS stream takes ordinal 0, so the mov_text stream is 0:s:1.
        let at = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
        };
        let width = at("-width:s:1").expect("expected a per-stream width");
        assert_eq!(args[width + 1], "1920");
        let height = at("-height:s:1").expect("expected a per-stream height");
        assert_eq!(args[height + 1], "1080");
        let input = at("-i").unwrap();
        assert!(
            width < input && height < input,
            "options must precede -i: {args:?}"
        );
    }

    #[test]
    fn only_mov_text_streams_get_the_video_size() {
        // Any other subtitle decoder rejects width/height and ffmpeg aborts the
        // whole run, so the flags must never leak onto them.
        let source = source_with_subtitles(vec![
            video_stream(Some(1920), Some(1080)),
            sub_stream(1, "subrip"),
            sub_stream(2, "ass"),
            sub_stream(3, "webvtt"),
        ]);
        let args = extraction_args(&source, None);
        assert!(
            !args
                .iter()
                .any(|a| a.starts_with("-width") || a.starts_with("-height")),
            "no size flags for non-mov_text streams: {args:?}"
        );

        let mixed = source_with_subtitles(vec![
            video_stream(Some(1280), Some(720)),
            sub_stream(1, "subrip"),
            sub_stream(2, "mov_text"),
        ]);
        let args = extraction_args(&mixed, None);
        let flags: Vec<&String> = args
            .iter()
            .filter(|a| a.starts_with("-width") || a.starts_with("-height"))
            .collect();
        assert_eq!(flags, ["-width:s:1", "-height:s:1"]);
    }

    #[test]
    fn mov_text_is_sized_once_even_with_several_outputs() {
        let source = source_with_subtitles(vec![
            video_stream(Some(1920), Some(1080)),
            sub_stream(1, "mov_text"),
        ]);
        let ass = api::SubtitleCodec::Ass;
        let args = extraction_args(&source, Some((1, &ass)));
        let maps = args
            .iter()
            .filter(|a| a.as_str() == "-map")
            .count();
        assert_eq!(maps, 2, "SRT and ASS outputs from one stream: {args:?}");
        assert_eq!(
            args.iter()
                .filter(|a| a.starts_with("-width"))
                .count(),
            1,
            "{args:?}"
        );
    }

    #[test]
    fn mov_text_without_a_known_video_size_gets_no_size_flags() {
        for video in [
            None,
            Some(video_stream(None, None)),
            Some(video_stream(Some(1920), None)),
            Some(video_stream(Some(0), Some(0))),
        ] {
            let mut streams: Vec<api::MediaStream> = video
                .into_iter()
                .collect();
            streams.push(sub_stream(1, "mov_text"));
            let args = extraction_args(&source_with_subtitles(streams), None);
            assert!(
                !args
                    .iter()
                    .any(|a| a.starts_with("-width") || a.starts_with("-height")),
                "{args:?}"
            );
        }
    }

    #[test]
    fn build_subtitle_extraction_args_skips_reconnect_for_local_files() {
        let data_dir = std::path::Path::new("/tmp/remux-subtitle-test");
        let source = source_with_subtitles(vec![api::MediaStream {
            index: 0,
            type_: api::MediaStreamType::Subtitle,
            codec: Some("subrip".into()),
            ..Default::default()
        }]);
        let streams = extractable_subtitles(&source, None);

        let (args, _) = build_subtitle_extraction_args(
            data_dir,
            "/mnt/media/movie.mkv",
            Uuid::new_v4(),
            Uuid::new_v4(),
            &streams,
        )
        .expect("arg construction should not fail for a valid path");

        assert!(
            !args.contains(&"-reconnect".to_string()),
            "a local path should not get http reconnect args: {args:?}"
        );
    }

    #[test]
    fn attachment_dump_args_name_each_index_and_exit_after_opening() {
        let targets = vec![
            (5, std::path::PathBuf::from("/c/a_5.tmp")),
            (9, std::path::PathBuf::from("/c/a_9.tmp")),
        ];
        let args: Vec<String> = build_attachment_dump_args("/media/x.mkv", &targets)
            .into_iter()
            .map(|a| {
                a.into_string()
                    .unwrap()
            })
            .collect();
        let pos = |needle: &str| {
            args.iter()
                .position(|a| a == needle)
                .unwrap()
        };
        assert_eq!(args[pos("-dump_attachment:5") + 1], "/c/a_5.tmp");
        assert_eq!(args[pos("-dump_attachment:9") + 1], "/c/a_9.tmp");
        // -dump_attachment is an input option: it must come before -i.
        assert!(pos("-dump_attachment:9") < pos("-i"));
        assert_eq!(args[pos("-i") + 1], "/media/x.mkv");
        assert_eq!(&args[args.len() - 5..], ["-t", "0", "-f", "null", "-"]);
    }

    #[test]
    fn only_font_attachments_keep_their_content_type() {
        for font in [
            "font/ttf",
            "font/otf",
            "application/x-font-ttf",
            "application/font-sfnt",
            "application/vnd.ms-opentype",
        ] {
            assert_eq!(attachment_content_type(Some(font)), font);
        }
        for other in [Some("text/html"), Some("image/svg+xml"), Some(""), None] {
            assert_eq!(
                attachment_content_type(other),
                "application/octet-stream",
                "{other:?}"
            );
        }
    }

    #[test]
    fn attachment_cache_path_is_scoped_per_source() {
        let data_dir = std::path::Path::new("/data");
        let a = attachment_cache_path(data_dir, Uuid::nil(), Uuid::from_u128(1), 5);
        let b = attachment_cache_path(data_dir, Uuid::nil(), Uuid::from_u128(2), 5);
        assert_ne!(a, b);
        assert_eq!(
            a.parent(),
            Some(
                data_dir
                    .join("subtitle-cache")
                    .as_path()
            )
        );
    }

    #[tokio::test]
    async fn attachments_are_dumped_from_a_real_mkv() {
        // Needs ffmpeg on PATH; skip quietly where it isn't (like CI images
        // without it).
        let ffmpeg = crate::tools::ffmpeg();
        if std::process::Command::new(&ffmpeg)
            .arg("-version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let font = dir
            .path()
            .join("font.ttf");
        std::fs::write(&font, b"not really a font, just bytes").unwrap();
        let mkv = dir
            .path()
            .join("in.mkv");
        let status = std::process::Command::new(&ffmpeg)
            .args([
                "-y", "-v", "error", "-f", "lavfi", "-i", "anullsrc", "-t", "1",
            ])
            .arg("-attach")
            .arg(&font)
            .args(["-metadata:s:t", "mimetype=font/ttf", "-c:a", "pcm_s16le"])
            .arg(&mkv)
            .status()
            .unwrap();
        assert!(status.success());

        let item = Uuid::from_u128(3);
        let source = Uuid::from_u128(4);
        let attachments = vec![api::MediaAttachment {
            index: 1,
            mime_type: Some("font/ttf".into()),
            ..Default::default()
        }];
        let path = ensure_attachment_cached(
            dir.path(),
            mkv.to_str()
                .unwrap(),
            item,
            source,
            &attachments,
            1,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(path).unwrap(),
            b"not really a font, just bytes"
        );
    }

    /// A remote source that takes ffmpeg's request and then sends nothing,
    /// like a large file it is still busy reading. Returns `None` without
    /// ffmpeg on PATH.
    async fn start_stuck_extraction(
        dir: &std::path::Path,
        item: Uuid,
    ) -> Option<(
        tokio::net::TcpStream,
        tokio::task::JoinHandle<anyhow::Result<std::path::PathBuf>>,
    )> {
        if std::process::Command::new(crate::tools::ffmpeg())
            .arg("-version")
            .output()
            .is_err()
        {
            return None;
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let url = format!(
            "http://{}/movie.mkv",
            listener
                .local_addr()
                .unwrap()
        );
        let probe = source_with_subtitles(vec![api::MediaStream {
            index: 2,
            type_: api::MediaStreamType::Subtitle,
            codec: Some("subrip".into()),
            ..Default::default()
        }]);
        let dir = dir.to_path_buf();
        let extraction = tokio::spawn(async move {
            ensure_subtitle_cached(
                &dir,
                &url,
                &probe,
                item,
                Uuid::from_u128(item.as_u128() + 1),
                2,
                api::SubtitleCodec::Srt,
            )
            .await
        });
        let (conn, _) =
            tokio::time::timeout(std::time::Duration::from_secs(10), listener.accept())
                .await
                .expect("ffmpeg connects to the source")
                .unwrap();
        Some((conn, extraction))
    }

    /// ffmpeg is gone (its connection closes), the waiter gets an error and
    /// the run is no longer in flight.
    async fn assert_extraction_stopped(
        mut conn: tokio::net::TcpStream,
        extraction: tokio::task::JoinHandle<anyhow::Result<std::path::PathBuf>>,
        item: Uuid,
    ) {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0; 4096];
        let closed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while matches!(conn.read(&mut buf).await, Ok(n) if n > 0) {}
        })
        .await;
        assert!(closed.is_ok(), "ffmpeg kept reading after the stop");
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(5), extraction)
                .await
                .expect("the waiting request returns")
                .unwrap();
        assert!(result.is_err());
        assert!(
            !SUBTITLE_EXTRACTION_INFLIGHT
                .lock()
                .await
                .keys()
                .any(|(id, _, _)| *id == item)
        );
    }

    #[tokio::test]
    async fn stopped_playback_kills_its_subtitle_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let item = Uuid::from_u128(21);
        let Some((conn, extraction)) = start_stuck_extraction(dir.path(), item).await
        else {
            return;
        };

        cancel_subtitle_extractions(item).await;

        assert_extraction_stopped(conn, extraction, item).await;
    }

    /// A client that never reported a start stops without a `PlaySessionId`;
    /// `PlaybackStopped` still ends the item's extraction.
    #[tokio::test]
    async fn stop_report_without_play_session_kills_the_extraction() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = crate::integration_test::seed_movie(&guard.0).await;
        let dir = tempfile::tempdir().unwrap();
        let Some((conn, extraction)) =
            start_stuck_extraction(dir.path(), media.id).await
        else {
            return;
        };

        server
            .post("/sessions/playing/stopped")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&serde_json::json!({
                "ItemId": media.id.simple().to_string(),
                "PositionTicks": 60 * 10_000_000i64,
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        assert_extraction_stopped(conn, extraction, media.id).await;
    }

    #[test]
    fn fallback_external_subtitles_only_fails_over_distinct_http_candidates() {
        let source = api::MediaSourceInfo::default();
        let failed_sub = crate::addons::SubtitleInfo {
            id: "primary".into(),
            url: Some(crate::stream::StreamDescriptor::http(
                "https://sub.test/1.srt",
            )),
            lang: Some("eng".into()),
            is_forced: false,
            is_hi: false,
            filename: Some("Film.srt".into()),
            from_trusted: None,
            ai_translated: None,
        };
        let subs = vec![
            failed_sub.clone(),
            crate::addons::SubtitleInfo {
                id: "local".into(),
                url: Some(crate::stream::StreamDescriptor::Local(
                    "/tmp/local.srt".into(),
                )),
                lang: Some("eng".into()),
                is_forced: false,
                is_hi: false,
                filename: Some("Film.local.srt".into()),
                from_trusted: None,
                ai_translated: None,
            },
            crate::addons::SubtitleInfo {
                id: "dup-failed".into(),
                url: Some(crate::stream::StreamDescriptor::http(
                    "https://sub.test/1.srt",
                )),
                lang: Some("eng".into()),
                is_forced: false,
                is_hi: false,
                filename: Some("Film.dup.srt".into()),
                from_trusted: None,
                ai_translated: None,
            },
            crate::addons::SubtitleInfo {
                id: "hi".into(),
                url: Some(crate::stream::StreamDescriptor::http(
                    "https://sub.test/hi.srt",
                )),
                lang: Some("eng".into()),
                is_forced: false,
                is_hi: true,
                filename: Some("Film.hi.srt".into()),
                from_trusted: None,
                ai_translated: None,
            },
            crate::addons::SubtitleInfo {
                id: "b1".into(),
                url: Some(crate::stream::StreamDescriptor::http(
                    "https://sub.test/b1.srt",
                )),
                lang: Some("eng".into()),
                is_forced: false,
                is_hi: false,
                filename: Some("Film.b1.srt".into()),
                from_trusted: None,
                ai_translated: None,
            },
            crate::addons::SubtitleInfo {
                id: "b1-dup".into(),
                url: Some(crate::stream::StreamDescriptor::http(
                    "https://sub.test/b1.srt",
                )),
                lang: Some("eng".into()),
                is_forced: false,
                is_hi: false,
                filename: Some("Film.b1dup.srt".into()),
                from_trusted: None,
                ai_translated: None,
            },
            crate::addons::SubtitleInfo {
                id: "b2".into(),
                url: Some(crate::stream::StreamDescriptor::http(
                    "https://sub.test/b2.srt",
                )),
                lang: Some("eng".into()),
                is_forced: false,
                is_hi: false,
                filename: Some("Film.b2.srt".into()),
                from_trusted: None,
                ai_translated: None,
            },
        ];

        assert!(
            super::fallback_external_subtitles(
                &source,
                None,
                &subs,
                &["eng".into()],
                None,
                &failed_sub,
                &crate::stream::StreamDescriptor::Local("/tmp/primary.srt".into()),
            )
            .is_empty()
        );

        let picked = super::fallback_external_subtitles(
            &source,
            None,
            &subs,
            &["eng".into()],
            None,
            &failed_sub,
            failed_sub
                .url
                .as_ref()
                .unwrap(),
        );
        let urls: Vec<&str> = picked
            .iter()
            .filter_map(|d| match d {
                crate::stream::StreamDescriptor::Http { url, .. } => Some(url.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            urls,
            vec![
                "https://sub.test/b1.srt",
                "https://sub.test/b2.srt",
                "https://sub.test/hi.srt",
            ]
        );
    }

    #[tokio::test]
    async fn external_subtitle_failover_serves_backup_when_primary_returns_404() {
        use crate::{
            addons::{AddonCapabilities, AddonRuntime, SubtitleAddon, SubtitleQuery},
            integration_test::{auth_header_with_token, authenticated_server},
        };

        let mock = httpmock::MockServer::start_async().await;
        mock.mock_async(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/sub-1.srt");
            then.status(404);
        })
        .await;
        mock.mock_async(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/sub-2.srt");
            then.status(200)
                .body("1\n00:00:01,000 --> 00:00:02,000\nBackup line\n");
        })
        .await;

        struct TwoEnglishSubsAddon {
            primary_url: String,
            backup_url: String,
        }

        #[async_trait::async_trait]
        impl SubtitleAddon for TwoEnglishSubsAddon {
            fn supports(&self, _media: &db::Media) -> bool {
                true
            }

            async fn subtitle_fetch(
                &self,
                _media: &db::Media,
                _query: &SubtitleQuery,
                _db: &sqlx::SqlitePool,
            ) -> anyhow::Result<Vec<crate::addons::SubtitleInfo>> {
                Ok(vec![
                    crate::addons::SubtitleInfo {
                        id: "sub-1".into(),
                        url: Some(crate::stream::StreamDescriptor::http(
                            &self.primary_url,
                        )),
                        lang: Some("eng".into()),
                        is_forced: false,
                        is_hi: false,
                        filename: Some("Film.1080p.WEB-DL.srt".into()),
                        from_trusted: Some(true),
                        ai_translated: None,
                    },
                    crate::addons::SubtitleInfo {
                        id: "sub-2".into(),
                        url: Some(crate::stream::StreamDescriptor::http(
                            &self.backup_url,
                        )),
                        lang: Some("eng".into()),
                        is_forced: false,
                        is_hi: false,
                        filename: Some("Film.1080p.WEB-DL.alt.srt".into()),
                        from_trusted: None,
                        ai_translated: None,
                    },
                ])
            }
        }

        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();

        let movie = crate::integration_test::seed_movie(ctx).await;
        let mut source = crate::integration_test::insert_test_source(ctx).await;
        source.parent_id = Some(movie.id);
        source.probe_data = Some(api::MediaSourceInfo {
            id: source.id,
            media_streams: vec![api::MediaStream {
                index: 0,
                type_: api::MediaStreamType::Video,
                ..Default::default()
            }],
            ..Default::default()
        });
        source
            .save(&ctx.db)
            .await
            .unwrap();

        let now = chrono::Utc::now().naive_utc();
        ctx.addons
            .replace_runtimes_for_test(vec![AddonRuntime {
                row: crate::addons::addon::Addon {
                    id: Uuid::new_v4(),
                    name: "SubFailoverTest".into(),
                    preset: crate::addons::AddonPresetRef {
                        kind: "scripted".into(),
                        config: serde_json::Value::Null.into(),
                    },
                    resources: vec![crate::sdks::stremio::ResourceType::Subtitles],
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
                    seek_previews: false,
                    service_filter: vec![],
                },
                caps: AddonCapabilities {
                    subtitle: Some(std::sync::Arc::new(TwoEnglishSubsAddon {
                        primary_url: mock.url("/sub-1.srt"),
                        backup_url: mock.url("/sub-2.srt"),
                    })),
                    ..Default::default()
                },
            }]);

        let resp = server
            .get(&format!(
                "/videos/{}/{}/subtitles/1/stream.srt",
                movie.id, source.id
            ))
            .add_header(http::header::AUTHORIZATION, auth)
            .await;
        resp.assert_status_ok();
        assert!(
            resp.text()
                .contains("Backup line"),
            "expected backup English subtitle when #1 returned 404, got: {}",
            resp.text()
        );
    }

    #[test]
    fn only_a_subtitle_with_several_lines_is_kept() {
        let cacheable = super::is_cacheable_subtitle;
        assert!(cacheable(
            b"1\n00:00:01,000 --> 00:00:02,000\nA\n\n2\n00:00:03,000 --> 00:00:04,000\nB\n"
        ));
        assert!(cacheable(
            b"[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,A\nDialogue: 0,0:00:03.00,0:00:04.00,B\n"
        ));
        assert!(!cacheable(
            b"WEBVTT\n\n00:00:01.000 --> 02:00:00.000\nerror getting sub, Sub ID:1\n"
        ));
        assert!(!cacheable(b"<html>Too many requests</html>"));
        assert!(!cacheable(b""));
    }

    #[tokio::test]
    async fn a_provider_is_asked_once_for_a_subtitle_and_again_after_a_429() {
        use crate::integration_test::authenticated_server;
        use std::sync::atomic::{AtomicUsize, Ordering};

        const LINES: &str = "1\n00:00:01,000 --> 00:00:02,000\nA\n\n2\n00:00:03,000 --> 00:00:04,000\nB\n";
        const ERROR: &str = "WEBVTT\n\n00:00:01.000 --> 02:00:00.000\nerror\n";
        let good = std::sync::Arc::new(AtomicUsize::new(0));
        let bad = std::sync::Arc::new(AtomicUsize::new(0));
        let (good_hits, bad_hits) = (good.clone(), bad.clone());
        let app = axum::Router::new()
            .route(
                "/good.srt",
                axum::routing::get(move || async move {
                    match good_hits.fetch_add(1, Ordering::SeqCst) {
                        0 => (StatusCode::TOO_MANY_REQUESTS, "Too Many Requests"),
                        _ => (StatusCode::OK, LINES),
                    }
                }),
            )
            .route(
                "/bad.srt",
                axum::routing::get(move || async move {
                    bad_hits.fetch_add(1, Ordering::SeqCst);
                    ERROR
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let base = format!(
            "http://{}",
            listener
                .local_addr()
                .unwrap()
        );
        tokio::spawn(async move { axum::serve(listener, app).await });

        let (_server, guard, _token) = authenticated_server().await;
        let ctx = guard
            .0
            .clone();
        let state = crate::AppState {
            tasks: crate::tasks::TaskService::new(ctx.clone())
                .await
                .unwrap(),
            ctx,
        };
        let fetch = async |file: &str| {
            super::fetch_external_subtitle_bytes(
                &state,
                &crate::stream::StreamDescriptor::http(format!("{base}/{file}")),
            )
            .await
            .unwrap()
        };
        for _ in 0..3 {
            assert_eq!(fetch("good.srt").await, LINES);
        }
        assert_eq!(
            good.load(Ordering::SeqCst),
            2,
            "a 429, then the subtitle once"
        );
        for _ in 0..2 {
            assert_eq!(fetch("bad.srt").await, ERROR);
        }
        assert_eq!(bad.load(Ordering::SeqCst), 2, "a failure is never kept");
    }
}
