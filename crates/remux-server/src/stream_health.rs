//! Live measurements of the stream bytes remux proxies, to tell an
//! administrator why a playback buffers.
//!
//! Every response that carries a source's bytes (direct play, and FFmpeg's
//! own reads of its transcode input through `/stream/{id}`) is wrapped in a
//! [`Metered`] stream. It splits wall time into waiting on the source
//! (`poll_next` pending) and waiting on the reader (time between handing a
//! chunk over and being polled again). A stream slower than its bitrate that
//! mostly waits on the source is limited upstream (debrid, addon, swarm);
//! one that mostly waits on the reader is limited by the client.
//!
//! Everything is in memory and short-lived: transfers are dropped two minutes
//! after they end.

use std::{
    collections::{HashSet, VecDeque},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use axum::{body::Body, response::Response};
use bytes::Bytes;
use dashmap::DashMap;
use futures::Stream;
use uuid::Uuid;

use crate::api::{StreamTransfer, StreamVerdict, TranscodeHealth, TransferPurpose};

/// A single read from the source taking this long counts as a stall.
pub const STALL_THRESHOLD: Duration = Duration::from_secs(2);
/// An open read waiting this long makes the stream [`StreamVerdict::Stalled`].
pub const STALLED_AFTER: Duration = Duration::from_secs(10);
/// Span of the "current" rate and of the wait shares.
const RATE_WINDOW_SECS: u64 = 10;
/// Span the peak rate is taken over.
const PEAK_WINDOW_SECS: u64 = 30;
/// How long an ended transfer is still reported.
pub const ENDED_RETENTION: Duration = Duration::from_secs(120);
/// Share of the window spent waiting on the source that makes a slow stream
/// upstream-limited.
const UPSTREAM_LIMITED_SHARE: f64 = 0.7;
/// Less waiting than this in the window says nothing about who is slow.
const MIN_WAIT_SAMPLE: Duration = Duration::from_millis(500);
/// An encoder slower than this many media seconds per second falls behind.
const MIN_TRANSCODE_SPEED: f64 = 0.95;
/// With less than this encoded ahead of the client, a slow encoder will
/// make it buffer.
const LOW_TRANSCODE_BUFFER_SECS: f64 = 30.0;
/// Span the encode speed is measured over.
const ENCODE_SPEED_WINDOW: Duration = Duration::from_secs(15);
/// Shortest span an encode speed is reported for.
const MIN_ENCODE_SPEED_SPAN: Duration = Duration::from_secs(4);

/// What one second of a transfer carried.
#[derive(Debug, Default, Clone, Copy)]
struct Bucket {
    /// Seconds since the transfer started.
    second: u64,
    bytes: u64,
    upstream: Duration,
    downstream: Duration,
}

#[derive(Debug, Default)]
struct State {
    bytes: u64,
    stalls: u32,
    ttfb: Option<Duration>,
    last_error: Option<String>,
    ended_at: Option<Instant>,
    /// Set while a read from the source is pending.
    waiting_since: Option<Instant>,
    last_chunk_at: Option<Instant>,
    buckets: VecDeque<Bucket>,
}

/// One response carrying a stream's bytes.
#[derive(Debug)]
pub struct Transfer {
    pub purpose: TransferPurpose,
    /// The source media row being read.
    pub media_id: Uuid,
    pub play_session_id: Option<String>,
    /// First byte requested, from the request's `Range`.
    pub range_start: Option<u64>,
    /// A marker for a client redirected to the source; it carries no bytes.
    pub redirected: bool,
    started_at: Instant,
    state: Mutex<State>,
}

impl Transfer {
    fn new(
        purpose: TransferPurpose,
        media_id: Uuid,
        play_session_id: Option<String>,
        range_start: Option<u64>,
        redirected: bool,
        now: Instant,
    ) -> Self {
        Self {
            purpose,
            media_id,
            play_session_id,
            range_start,
            redirected,
            started_at: now,
            state: Mutex::new(State {
                ended_at: redirected.then_some(now),
                ..Default::default()
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        // A panic while holding the lock leaves plain counters behind;
        // they are still worth reading.
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn second_of(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.started_at)
            .as_secs()
    }

    fn bucket(&self, state: &mut State, at: Instant) -> usize {
        let second = self.second_of(at);
        if state
            .buckets
            .back()
            .is_none_or(|b| b.second != second)
        {
            state
                .buckets
                .push_back(Bucket {
                    second,
                    ..Default::default()
                });
        }
        while state
            .buckets
            .front()
            .is_some_and(|b| b.second + PEAK_WINDOW_SECS < second)
        {
            state
                .buckets
                .pop_front();
        }
        state
            .buckets
            .len()
            - 1
    }

    /// A read from the source went pending at `since`.
    pub(crate) fn record_waiting(&self, since: Instant) {
        let mut state = self.state();
        state
            .waiting_since
            .get_or_insert(since);
    }

    /// A chunk of `len` bytes arrived at `at`, after waiting `upstream` on the
    /// source; before that read, the reader took `downstream` to ask for it.
    pub(crate) fn record_chunk(
        &self,
        at: Instant,
        len: usize,
        upstream: Duration,
        downstream: Duration,
    ) {
        let window = Duration::from_secs(RATE_WINDOW_SECS);
        let mut state = self.state();
        state.bytes += len as u64;
        state.waiting_since = None;
        state.last_chunk_at = Some(at);
        if state
            .ttfb
            .is_none()
        {
            state.ttfb = Some(at.saturating_duration_since(self.started_at));
        }
        if upstream >= STALL_THRESHOLD {
            state.stalls += 1;
        }
        let i = self.bucket(&mut state, at);
        let bucket = &mut state.buckets[i];
        bucket.bytes += len as u64;
        // One long wait lands in a single bucket; cap it so it can't
        // outweigh the window it sits in.
        bucket.upstream += upstream.min(window);
        bucket.downstream += downstream.min(window);
    }

    pub(crate) fn record_error(&self, error: impl Into<String>) {
        self.state()
            .last_error = Some(error.into());
    }

    /// The transfer ended at `at`; later calls keep the first time.
    pub(crate) fn finish(&self, at: Instant) {
        let mut state = self.state();
        state
            .ended_at
            .get_or_insert(at);
        state.waiting_since = None;
    }

    fn is_prunable(&self, now: Instant, live_sessions: &HashSet<String>) -> bool {
        let state = self.state();
        if self.redirected {
            // A redirected playback never comes back with bytes; keep its
            // marker for as long as its session plays.
            let live = self
                .play_session_id
                .as_ref()
                .is_some_and(|id| live_sessions.contains(id));
            return !live
                && now.saturating_duration_since(self.started_at) > ENDED_RETENTION;
        }
        state
            .ended_at
            .is_some_and(|end| now.saturating_duration_since(end) > ENDED_RETENTION)
    }

    pub fn snapshot(&self, now: Instant) -> TransferSnapshot {
        let state = self.state();
        let now_second = self.second_of(now);
        let in_window = |b: &&Bucket, secs: u64| b.second + secs > now_second;
        // The rate window starts on a bucket boundary, so it holds whole
        // seconds and its rate divides by exactly the time it spans.
        let window_first = now_second.saturating_sub(RATE_WINDOW_SECS);
        let window_start = self.started_at + Duration::from_secs(window_first);
        let window_buckets = || {
            state
                .buckets
                .iter()
                .filter(|b| b.second >= window_first)
        };
        let window_bytes: u64 = window_buckets()
            .map(|b| b.bytes)
            .sum();
        let mut upstream: Duration = window_buckets()
            .map(|b| b.upstream)
            .sum();
        let mut downstream: Duration = window_buckets()
            .map(|b| b.downstream)
            .sum();
        let active = state
            .ended_at
            .is_none();
        // Time spent in the wait still going on.
        if let Some(since) = state.waiting_since {
            upstream += now.saturating_duration_since(since.max(window_start));
        } else if active {
            let since = state
                .last_chunk_at
                .unwrap_or(self.started_at);
            downstream += now.saturating_duration_since(since.max(window_start));
        }
        let age = now.saturating_duration_since(self.started_at);
        let rate_span = now
            .saturating_duration_since(window_start)
            .max(Duration::from_secs(1));
        let lifetime = state
            .ended_at
            .unwrap_or(now)
            .saturating_duration_since(self.started_at)
            .max(Duration::from_secs(1));
        let peak_bytes = state
            .buckets
            .iter()
            .filter(|b| in_window(b, PEAK_WINDOW_SECS))
            .map(|b| b.bytes)
            .max()
            .unwrap_or(0);
        TransferSnapshot {
            purpose: self.purpose,
            redirected: self.redirected,
            active,
            bytes: state.bytes,
            age,
            ended_ago: state
                .ended_at
                .map(|end| now.saturating_duration_since(end)),
            window_bytes,
            current_bps: bits_per_second(window_bytes, rate_span),
            average_bps: bits_per_second(state.bytes, lifetime),
            peak_bps: (peak_bytes * 8) as i64,
            upstream_wait: upstream,
            downstream_wait: downstream,
            stalls: state.stalls,
            ttfb: state.ttfb,
            waiting_for: state
                .waiting_since
                .map(|since| now.saturating_duration_since(since)),
            error: state
                .last_error
                .clone(),
            range_start: self.range_start,
        }
    }
}

fn bits_per_second(bytes: u64, span: Duration) -> i64 {
    (bytes as f64 * 8.0 / span.as_secs_f64()) as i64
}

/// Share of `upstream + downstream` spent on `upstream`, when there was
/// enough waiting to tell.
fn wait_share(upstream: Duration, downstream: Duration) -> Option<f64> {
    let total = upstream + downstream;
    (total >= MIN_WAIT_SAMPLE).then(|| upstream.as_secs_f64() / total.as_secs_f64())
}

/// A transfer's measurements at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct TransferSnapshot {
    pub purpose: TransferPurpose,
    pub redirected: bool,
    pub active: bool,
    pub bytes: u64,
    pub age: Duration,
    pub ended_ago: Option<Duration>,
    /// Bytes in the last [`RATE_WINDOW_SECS`].
    pub window_bytes: u64,
    pub current_bps: i64,
    pub average_bps: i64,
    pub peak_bps: i64,
    /// Waiting on the source in the window.
    pub upstream_wait: Duration,
    /// Waiting on the reader in the window.
    pub downstream_wait: Duration,
    pub stalls: u32,
    pub ttfb: Option<Duration>,
    /// How long the open read from the source has waited.
    pub waiting_for: Option<Duration>,
    pub error: Option<String>,
    pub range_start: Option<u64>,
}

impl TransferSnapshot {
    pub fn to_dto(&self) -> StreamTransfer {
        StreamTransfer {
            purpose: self.purpose,
            active: self.active,
            bytes: self.bytes,
            current_bps: self.current_bps,
            age_secs: round1(
                self.age
                    .as_secs_f64(),
            ),
            range_start: self.range_start,
            upstream_wait_share: wait_share(self.upstream_wait, self.downstream_wait)
                .map(round2),
            stalls: self.stalls,
            error: self
                .error
                .clone(),
        }
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// The transfers of one playback taken together.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Aggregate {
    pub current_bps: i64,
    pub average_bps: i64,
    pub peak_bps: i64,
    pub upstream_wait_share: Option<f64>,
    pub stalls: u32,
    pub waiting_for: Option<Duration>,
    pub ttfb: Option<Duration>,
    pub bytes: u64,
    pub last_error: Option<String>,
    pub any_active: bool,
    pub window_bytes: u64,
}

/// Combine a playback's byte-carrying transfers; `None` when it has none.
pub fn aggregate(snapshots: &[TransferSnapshot]) -> Option<Aggregate> {
    let carrying: Vec<_> = snapshots
        .iter()
        .filter(|s| !s.redirected)
        .collect();
    let newest = carrying
        .iter()
        .min_by_key(|s| s.age)?;
    let oldest_age = carrying
        .iter()
        .map(|s| s.age)
        .max()
        .unwrap_or_default();
    let latest_end = if carrying
        .iter()
        .any(|s| s.active)
    {
        Duration::ZERO
    } else {
        carrying
            .iter()
            .filter_map(|s| s.ended_ago)
            .min()
            .unwrap_or_default()
    };
    let bytes = carrying
        .iter()
        .map(|s| s.bytes)
        .sum();
    let span = oldest_age
        .saturating_sub(latest_end)
        .max(Duration::from_secs(1));
    let upstream = carrying
        .iter()
        .map(|s| s.upstream_wait)
        .sum();
    let downstream = carrying
        .iter()
        .map(|s| s.downstream_wait)
        .sum();
    Some(Aggregate {
        current_bps: carrying
            .iter()
            .map(|s| s.current_bps)
            .sum(),
        average_bps: bits_per_second(bytes, span),
        peak_bps: carrying
            .iter()
            .map(|s| s.peak_bps)
            .max()
            .unwrap_or(0),
        upstream_wait_share: wait_share(upstream, downstream),
        stalls: carrying
            .iter()
            .map(|s| s.stalls)
            .sum(),
        waiting_for: carrying
            .iter()
            .filter_map(|s| s.waiting_for)
            .max(),
        ttfb: newest.ttfb,
        bytes,
        last_error: carrying
            .iter()
            .filter(|s| {
                s.error
                    .is_some()
            })
            .min_by_key(|s| s.age)
            .and_then(|s| {
                s.error
                    .clone()
            }),
        any_active: carrying
            .iter()
            .any(|s| s.active),
        window_bytes: carrying
            .iter()
            .map(|s| s.window_bytes)
            .sum(),
    })
}

/// What a verdict is judged from.
#[derive(Debug, Clone, Default)]
pub struct AssessInput<'a> {
    pub paused: bool,
    /// The client was redirected to the source.
    pub redirected: bool,
    pub metered: Option<&'a Aggregate>,
    /// The bitrate the media plays at, in bits per second.
    pub media_bitrate: Option<i64>,
    pub transcode: Option<&'a TranscodeHealth>,
}

/// What limits the stream right now.
pub fn assess(input: &AssessInput<'_>) -> StreamVerdict {
    if input.paused {
        return StreamVerdict::Idle;
    }
    let transcode_verdict = input
        .transcode
        .map(|t| {
            let slow = t
                .speed
                .is_some_and(|s| s < MIN_TRANSCODE_SPEED);
            let low = t
                .buffer_ahead_secs
                .is_none_or(|b| b < LOW_TRANSCODE_BUFFER_SECS);
            if !t.throttled && slow && low {
                StreamVerdict::TranscoderLimited
            } else {
                StreamVerdict::Healthy
            }
        });
    if let Some(m) = input.metered {
        if m.waiting_for
            .is_some_and(|w| w >= STALLED_AFTER)
        {
            return StreamVerdict::Stalled;
        }
        let upstream_bound = m
            .upstream_wait_share
            .is_some_and(|s| s >= UPSTREAM_LIMITED_SHARE);
        let below_bitrate = input
            .media_bitrate
            .filter(|b| *b > 0)
            .is_some_and(|b| m.current_bps < b);
        if below_bitrate && upstream_bound {
            return StreamVerdict::UpstreamLimited;
        }
        // An FFmpeg input reads only as fast as FFmpeg encodes (and not at
        // all while it is paused on a full buffer), so a slow reader there
        // says nothing about the client: the encoder decides.
        if let Some(verdict) = transcode_verdict {
            return verdict;
        }
        if m.window_bytes == 0 && !m.any_active {
            return StreamVerdict::Idle;
        }
        if below_bitrate {
            return StreamVerdict::ClientLimited;
        }
        return StreamVerdict::Healthy;
    }
    if let Some(verdict) = transcode_verdict {
        return verdict;
    }
    if input.redirected {
        return StreamVerdict::NotProxied;
    }
    StreamVerdict::NoData
}

/// Everything known about one playback's delivery, for `/sessions`.
pub struct SessionHealthInput<'a> {
    pub session: &'a crate::playback_session::PlaybackSession,
    /// The source row being played, whose id the transfers carry.
    pub source: Option<&'a crate::db::Media>,
    pub media_bitrate: Option<i64>,
    /// The session's HLS transcode, if it has one.
    pub hls: Option<&'a crate::playback::session::TranscodeSession>,
    pub torrent: Option<&'a crate::torrent::TorrentManager>,
}

/// The [`crate::api::StreamHealth`] of one playback.
pub fn session_health(
    registry: &TransferRegistry,
    input: SessionHealthInput<'_>,
) -> crate::api::StreamHealth {
    use crate::{playback_session::ServedPlayback, stream::StreamDescriptor};
    let now = Instant::now();
    let session = input.session;
    let stream_info = input
        .source
        .and_then(|m| {
            m.stream_info
                .as_ref()
        });
    let descriptor = stream_info.map(|si| &si.descriptor);
    let progressive = match session.served() {
        Some(ServedPlayback::Ffmpeg { progress, .. }) => Some(progress.as_deref()),
        _ => None,
    };
    let transcoding = input
        .hls
        .is_some()
        || progressive.is_some();

    let mut transfers = Vec::new();
    if let Some(source) = input.source {
        transfers.extend(registry.for_client(&session.play_session_id, source.id));
        if transcoding {
            transfers.extend(registry.for_ffmpeg_input(source.id));
        }
    }
    let mut snapshots: Vec<_> = transfers
        .iter()
        .map(|t| t.snapshot(now))
        .collect();
    snapshots.sort_by_key(|s| s.age);
    let redirected = snapshots
        .iter()
        .any(|s| s.redirected);
    let metered = aggregate(&snapshots);

    let position_ticks = session.position_ticks;
    let transcode = if let Some(ts) = input.hls {
        let progress = &ts.encode_progress;
        Some(TranscodeHealth {
            speed: progress
                .speed()
                .map(round2),
            // A live stream's segments do not map to its position.
            buffer_ahead_secs: progress
                .produced_until_secs()
                .filter(|_| !ts.is_live)
                .map(|until| round1((until - position_ticks as f64 / 1e7).max(0.0))),
            throttled: progress.throttled(),
        })
    } else {
        progressive.map(|p| TranscodeHealth {
            speed: p
                .and_then(|p| p.speed())
                .map(round2),
            buffer_ahead_secs: p
                .and_then(|p| p.transcoded_ticks())
                .map(|t| round1(((t - position_ticks) as f64 / 1e7).max(0.0))),
            throttled: false,
        })
    };

    let unmetered = if metered.is_some() {
        None
    } else if redirected {
        Some(crate::api::UnmeteredReason::Redirected)
    } else if transcoding
        && matches!(
            descriptor,
            Some(
                StreamDescriptor::Http { .. }
                    | StreamDescriptor::Rtsp { .. }
                    | StreamDescriptor::Local(_)
            )
        )
    {
        // `StreamDescriptor::server_input` hands these to FFmpeg as they are.
        Some(crate::api::UnmeteredReason::FfmpegReadsSource)
    } else {
        None
    };

    let source = stream_info.and_then(|si| {
        let mut parts: Vec<&str> = Vec::new();
        for part in [
            si.source
                .as_deref(),
            si.stream_addon
                .as_deref(),
            si.service_id
                .as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        {
            if !part.is_empty() && !parts.contains(&part) {
                parts.push(part);
            }
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    });
    let host = descriptor
        .and_then(|d| d.as_http_url())
        .and_then(|url| reqwest::Url::parse(url).ok())
        .and_then(|url| {
            url.host_str()
                .map(str::to_string)
        });
    let torrent = match (descriptor, input.torrent) {
        (Some(StreamDescriptor::Torrent { info_hash, .. }), Some(manager)) => {
            manager.live_stats(info_hash)
        }
        _ => None,
    };

    let verdict = assess(&AssessInput {
        paused: session.is_paused,
        redirected,
        metered: metered.as_ref(),
        media_bitrate: input.media_bitrate,
        transcode: transcode.as_ref(),
    });
    let m = metered.as_ref();
    crate::api::StreamHealth {
        verdict,
        source,
        host,
        unmetered,
        current_bps: m.map(|m| m.current_bps),
        average_bps: m.map(|m| m.average_bps),
        peak_bps: m.map(|m| m.peak_bps),
        media_bitrate: input.media_bitrate,
        upstream_wait_share: m
            .and_then(|m| m.upstream_wait_share)
            .map(round2),
        stalls: m.map_or(0, |m| m.stalls),
        waiting_secs: m
            .and_then(|m| m.waiting_for)
            .map(|w| round1(w.as_secs_f64())),
        ttfb_ms: m
            .and_then(|m| m.ttfb)
            .map(|t| t.as_millis() as u64),
        bytes_total: m.map_or(0, |m| m.bytes),
        last_error: m.and_then(|m| {
            m.last_error
                .clone()
        }),
        torrent,
        transcode,
        transfers: snapshots
            .iter()
            .filter(|s| !s.redirected)
            .take(10)
            .map(TransferSnapshot::to_dto)
            .collect(),
    }
}

/// Media time an encoder has produced, sampled over wall time.
#[derive(Debug, Default)]
pub struct EncodeProgress {
    state: Mutex<EncodeState>,
}

#[derive(Debug, Default)]
struct EncodeState {
    produced_until_secs: Option<f64>,
    throttled: bool,
    /// `(when, produced_until_secs)` while the encoder ran freely.
    samples: VecDeque<(Instant, f64)>,
}

impl EncodeProgress {
    fn state(&self) -> std::sync::MutexGuard<'_, EncodeState> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// At `at` the encoder had produced media up to `produced_until_secs`
    /// (absolute media time), and was `throttled` (paused on a full buffer)
    /// or not.
    pub fn record(
        &self,
        at: Instant,
        produced_until_secs: Option<f64>,
        throttled: bool,
    ) {
        let mut state = self.state();
        state.produced_until_secs = produced_until_secs;
        state.throttled = throttled;
        let Some(produced) = produced_until_secs.filter(|_| !throttled) else {
            // A paused encoder's rate is the pause, not its speed.
            state
                .samples
                .clear();
            return;
        };
        if state
            .samples
            .back()
            .is_some_and(|(_, last)| *last > produced)
        {
            // Restarted earlier in the media (a seek): start over.
            state
                .samples
                .clear();
        }
        state
            .samples
            .push_back((at, produced));
        while state
            .samples
            .front()
            .is_some_and(|(t, _)| {
                at.saturating_duration_since(*t) > ENCODE_SPEED_WINDOW
            })
        {
            state
                .samples
                .pop_front();
        }
    }

    /// Forget the previous run, e.g. when FFmpeg restarts after a seek.
    pub fn reset(&self) {
        *self.state() = EncodeState::default();
    }

    /// Speed (media seconds per second) over the recent free-running span.
    pub fn speed(&self) -> Option<f64> {
        let state = self.state();
        let (t0, p0) = *state
            .samples
            .front()?;
        let (t1, p1) = *state
            .samples
            .back()?;
        let span = t1.saturating_duration_since(t0);
        (span >= MIN_ENCODE_SPEED_SPAN).then(|| (p1 - p0) / span.as_secs_f64())
    }

    pub fn produced_until_secs(&self) -> Option<f64> {
        self.state()
            .produced_until_secs
    }

    pub fn throttled(&self) -> bool {
        self.state()
            .throttled
    }
}

/// Wraps a response body to account its bytes and waits to a [`Transfer`].
pub struct Metered<S> {
    inner: Pin<Box<S>>,
    transfer: Arc<Transfer>,
    last_yield: Instant,
    poll_started: Option<Instant>,
    reported_waiting: bool,
}

impl<S> Metered<S> {
    pub fn new(inner: S, transfer: Arc<Transfer>) -> Self {
        Self {
            inner: Box::pin(inner),
            transfer,
            last_yield: Instant::now(),
            poll_started: None,
            reported_waiting: false,
        }
    }
}

impl<S, E> Stream for Metered<S>
where
    S: Stream<Item = Result<Bytes, E>>,
    E: std::fmt::Display,
{
    type Item = Result<Bytes, E>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let started = *this
            .poll_started
            .get_or_insert_with(Instant::now);
        match this
            .inner
            .as_mut()
            .poll_next(cx)
        {
            Poll::Pending => {
                if !this.reported_waiting {
                    this.transfer
                        .record_waiting(started);
                    this.reported_waiting = true;
                }
                Poll::Pending
            }
            Poll::Ready(item) => {
                let now = Instant::now();
                this.poll_started = None;
                this.reported_waiting = false;
                let upstream = now.saturating_duration_since(started);
                let downstream = started.saturating_duration_since(this.last_yield);
                this.last_yield = now;
                match &item {
                    Some(Ok(bytes)) => this
                        .transfer
                        .record_chunk(now, bytes.len(), upstream, downstream),
                    Some(Err(e)) => this
                        .transfer
                        .record_error(e.to_string()),
                    None => this
                        .transfer
                        .finish(now),
                }
                Poll::Ready(item)
            }
        }
    }
}

impl<S> Drop for Metered<S> {
    fn drop(&mut self) {
        // The reader went away (seek, stop) or the body ended.
        self.transfer
            .finish(Instant::now());
    }
}

/// Re-wrap `resp`'s body so its bytes are accounted to `transfer`.
pub fn meter_response(resp: Response, transfer: Arc<Transfer>) -> Response {
    let (parts, body) = resp.into_parts();
    Response::from_parts(
        parts,
        Body::from_stream(Metered::new(body.into_data_stream(), transfer)),
    )
}

/// Account the outcome of serving a source to `transfer`: meter the body of
/// a response, or note why serving failed.
pub fn account(
    served: axum_anyhow::ApiResult<Response>,
    transfer: Arc<Transfer>,
) -> axum_anyhow::ApiResult<Response> {
    match served {
        Ok(resp) => {
            let status = resp.status();
            // A mirrored upstream error, e.g. an expired debrid link. A 416 is
            // remux's own answer to a range past the end, not the source's.
            if !status.is_success() && status != http::StatusCode::RANGE_NOT_SATISFIABLE
            {
                transfer.record_error(format!("source answered {status}"));
            }
            Ok(meter_response(resp, transfer))
        }
        Err(e) => {
            transfer.record_error(format!(
                "{} {}",
                e.status()
                    .as_u16(),
                e.detail()
            ));
            transfer.finish(Instant::now());
            Err(e)
        }
    }
}

/// The first byte a `Range: bytes=N-…` header asks for.
pub fn range_start(headers: &http::HeaderMap) -> Option<u64> {
    headers
        .get(http::header::RANGE)?
        .to_str()
        .ok()?
        .strip_prefix("bytes=")?
        .split_once('-')?
        .0
        .trim()
        .parse()
        .ok()
}

/// Every stream transfer of the last two minutes.
#[derive(Clone, Default)]
pub struct TransferRegistry {
    transfers: Arc<DashMap<u64, Arc<Transfer>>>,
    next_id: Arc<AtomicU64>,
}

impl TransferRegistry {
    fn insert(&self, transfer: Transfer) -> Arc<Transfer> {
        let transfer = Arc::new(transfer);
        let id = self
            .next_id
            .fetch_add(1, Ordering::Relaxed);
        self.transfers
            .insert(id, transfer.clone());
        transfer
    }

    /// Account a new response of `media_id` read for `purpose`.
    pub fn start(
        &self,
        purpose: TransferPurpose,
        media_id: Uuid,
        play_session_id: Option<String>,
        range_start: Option<u64>,
    ) -> Arc<Transfer> {
        self.insert(Transfer::new(
            purpose,
            media_id,
            play_session_id,
            range_start,
            false,
            Instant::now(),
        ))
    }

    /// Note that a playback's client was redirected to the source.
    pub fn mark_redirected(&self, media_id: Uuid, play_session_id: Option<String>) {
        // One marker per playback is enough; clients ask again on every seek.
        self.transfers
            .retain(|_, t| !(t.redirected && t.play_session_id == play_session_id));
        self.insert(Transfer::new(
            TransferPurpose::Client,
            media_id,
            play_session_id,
            None,
            true,
            Instant::now(),
        ));
    }

    fn matching(&self, f: impl Fn(&Transfer) -> bool) -> Vec<Arc<Transfer>> {
        self.transfers
            .iter()
            .filter(|e| f(e.value()))
            .map(|e| {
                e.value()
                    .clone()
            })
            .collect()
    }

    /// The client transfers of a playback: those tagged with its play session,
    /// else, for clients that send none, the untagged ones of its source.
    pub fn for_client(
        &self,
        play_session_id: &str,
        media_id: Uuid,
    ) -> Vec<Arc<Transfer>> {
        let tagged = self.matching(|t| {
            t.purpose == TransferPurpose::Client
                && t.play_session_id
                    .as_deref()
                    == Some(play_session_id)
        });
        if !tagged.is_empty() {
            return tagged;
        }
        self.matching(|t| {
            t.purpose == TransferPurpose::Client
                && t.play_session_id
                    .is_none()
                && t.media_id == media_id
        })
    }

    /// FFmpeg's reads of `media_id`. FFmpeg's requests carry no play session,
    /// so two transcodes of the same source share these.
    pub fn for_ffmpeg_input(&self, media_id: Uuid) -> Vec<Arc<Transfer>> {
        self.matching(|t| {
            t.purpose == TransferPurpose::FfmpegInput && t.media_id == media_id
        })
    }

    /// Drop what ended over two minutes ago at `now`.
    pub fn prune(&self, now: Instant, live_sessions: &HashSet<String>) {
        self.transfers
            .retain(|_, t| !t.is_prunable(now, live_sessions));
    }

    pub fn len(&self) -> usize {
        self.transfers
            .len()
    }

    /// Prune every 30 seconds, for the life of the process.
    pub fn spawn_prune_task(
        self,
        sessions: crate::playback_session::PlaybackSessionManager,
    ) {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            loop {
                interval
                    .tick()
                    .await;
                let live = sessions
                    .active_session_ids()
                    .into_iter()
                    .collect();
                self.prune(Instant::now(), &live);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    fn secs(s: f64) -> Duration {
        Duration::from_secs_f64(s)
    }

    fn transfer(now: Instant) -> Transfer {
        Transfer::new(
            TransferPurpose::Client,
            Uuid::nil(),
            Some("ps".into()),
            None,
            false,
            now,
        )
    }

    #[test]
    fn rates_follow_the_last_ten_seconds() {
        let t0 = Instant::now();
        let t = transfer(t0);
        // 1 MB/s for 20 s, waiting on the reader each time.
        for s in 0..20 {
            t.record_chunk(
                t0 + secs(s as f64 + 0.5),
                1_000_000,
                Duration::ZERO,
                secs(0.5),
            );
        }
        let snap = t.snapshot(t0 + secs(20.0));
        assert_eq!(snap.bytes, 20_000_000);
        assert_eq!(snap.window_bytes, 10_000_000);
        assert_eq!(snap.current_bps, 8_000_000);
        assert_eq!(snap.average_bps, 8_000_000);
        assert_eq!(snap.peak_bps, 8_000_000);
        assert_eq!(snap.ttfb, Some(secs(0.5)));
        assert_eq!(
            wait_share(snap.upstream_wait, snap.downstream_wait),
            Some(0.0)
        );
    }

    #[test]
    fn peak_is_the_busiest_second_of_the_last_thirty() {
        let t0 = Instant::now();
        let t = transfer(t0);
        t.record_chunk(t0 + secs(1.0), 5_000_000, Duration::ZERO, Duration::ZERO);
        t.record_chunk(t0 + secs(15.0), 100_000, Duration::ZERO, Duration::ZERO);
        assert_eq!(
            t.snapshot(t0 + secs(20.0))
                .peak_bps,
            40_000_000
        );
        // Out of the peak window: only the later, smaller second is left.
        assert_eq!(
            t.snapshot(t0 + secs(40.0))
                .peak_bps,
            800_000
        );
    }

    #[test]
    fn slow_reads_count_as_stalls_and_upstream_wait() {
        let t0 = Instant::now();
        let t = transfer(t0);
        t.record_chunk(t0 + secs(3.0), 64_000, secs(3.0), Duration::ZERO);
        t.record_chunk(t0 + secs(4.0), 64_000, secs(0.9), secs(0.1));
        let snap = t.snapshot(t0 + secs(4.0));
        assert_eq!(snap.stalls, 1);
        let share = wait_share(snap.upstream_wait, snap.downstream_wait).unwrap();
        assert!(share > 0.9, "{share}");
    }

    #[test]
    fn an_open_read_counts_while_it_waits() {
        let t0 = Instant::now();
        let t = transfer(t0);
        t.record_chunk(t0 + secs(1.0), 1000, Duration::ZERO, Duration::ZERO);
        t.record_waiting(t0 + secs(1.0));
        let snap = t.snapshot(t0 + secs(13.0));
        assert_eq!(snap.waiting_for, Some(secs(12.0)));
        // The window holds 10 s, all of it spent waiting on the source.
        assert_eq!(snap.upstream_wait, secs(10.0));
        // The read completing clears it.
        t.record_chunk(t0 + secs(14.0), 1000, secs(13.0), Duration::ZERO);
        assert_eq!(
            t.snapshot(t0 + secs(14.0))
                .waiting_for,
            None
        );
    }

    #[test]
    fn ended_transfers_are_pruned_after_two_minutes() {
        let registry = TransferRegistry::default();
        let t = registry.start(TransferPurpose::Client, Uuid::nil(), None, None);
        let now = Instant::now();
        registry.prune(now + secs(500.0), &HashSet::new());
        assert_eq!(registry.len(), 1, "still open");
        t.finish(now);
        registry.prune(now + secs(60.0), &HashSet::new());
        assert_eq!(registry.len(), 1);
        registry.prune(now + secs(121.0), &HashSet::new());
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn redirect_markers_live_as_long_as_their_session() {
        let registry = TransferRegistry::default();
        registry.mark_redirected(Uuid::nil(), Some("ps".into()));
        registry.mark_redirected(Uuid::nil(), Some("ps".into()));
        assert_eq!(registry.len(), 1, "one marker per playback");
        let later = Instant::now() + secs(600.0);
        let live: HashSet<String> = ["ps".to_string()].into();
        registry.prune(later, &live);
        assert_eq!(registry.len(), 1);
        registry.prune(later, &HashSet::new());
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn client_transfers_fall_back_to_untagged_ones_of_the_source() {
        let registry = TransferRegistry::default();
        let media = Uuid::from_u128(7);
        registry.start(TransferPurpose::Client, media, None, None);
        registry.start(TransferPurpose::FfmpegInput, media, None, None);
        assert_eq!(
            registry
                .for_client("ps", media)
                .len(),
            1
        );
        registry.start(TransferPurpose::Client, media, Some("ps".into()), None);
        let tagged = registry.for_client("ps", media);
        assert_eq!(tagged.len(), 1);
        assert_eq!(
            tagged[0]
                .play_session_id
                .as_deref(),
            Some("ps")
        );
        assert_eq!(
            registry
                .for_ffmpeg_input(media)
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn metered_body_counts_bytes_and_ends_on_drop() {
        let registry = TransferRegistry::default();
        let t = registry.start(TransferPurpose::Client, Uuid::nil(), None, Some(10));
        let chunks = futures::stream::iter([
            Ok::<_, std::io::Error>(Bytes::from_static(b"hello")),
            Ok(Bytes::from_static(b" world")),
        ]);
        let mut metered = Metered::new(chunks, t.clone());
        assert_eq!(
            metered
                .next()
                .await
                .unwrap()
                .unwrap(),
            "hello"
        );
        let snap = t.snapshot(Instant::now());
        assert!(snap.active);
        assert_eq!(snap.bytes, 5);
        drop(metered);
        let snap = t.snapshot(Instant::now());
        assert!(!snap.active);
        assert_eq!(snap.range_start, Some(10));
    }

    #[tokio::test]
    async fn metered_body_records_errors() {
        let registry = TransferRegistry::default();
        let t = registry.start(TransferPurpose::Client, Uuid::nil(), None, None);
        let chunks = futures::stream::iter([Err::<Bytes, _>(std::io::Error::other(
            "connection reset",
        ))]);
        let mut metered = Metered::new(chunks, t.clone());
        assert!(
            metered
                .next()
                .await
                .unwrap()
                .is_err()
        );
        assert_eq!(
            t.snapshot(Instant::now())
                .error
                .as_deref(),
            Some("connection reset")
        );
    }

    #[test]
    fn range_start_reads_the_first_byte() {
        let mut headers = http::HeaderMap::new();
        assert_eq!(range_start(&headers), None);
        headers.insert(
            http::header::RANGE,
            "bytes=1024-"
                .parse()
                .unwrap(),
        );
        assert_eq!(range_start(&headers), Some(1024));
        headers.insert(
            http::header::RANGE,
            "bytes=5-10"
                .parse()
                .unwrap(),
        );
        assert_eq!(range_start(&headers), Some(5));
    }

    fn metered(current_bps: i64, share: Option<f64>) -> Aggregate {
        Aggregate {
            current_bps,
            upstream_wait_share: share,
            any_active: true,
            window_bytes: (current_bps / 8 * 10) as u64,
            ..Default::default()
        }
    }

    fn verdict(m: Option<&Aggregate>, t: Option<&TranscodeHealth>) -> StreamVerdict {
        assess(&AssessInput {
            metered: m,
            transcode: t,
            media_bitrate: Some(10_000_000),
            ..Default::default()
        })
    }

    #[test]
    fn verdicts_name_what_limits_the_stream() {
        use StreamVerdict::*;
        assert_eq!(
            verdict(Some(&metered(20_000_000, Some(0.1))), None),
            Healthy
        );
        assert_eq!(
            verdict(Some(&metered(5_000_000, Some(0.9))), None),
            UpstreamLimited
        );
        assert_eq!(
            verdict(Some(&metered(5_000_000, Some(0.7))), None),
            UpstreamLimited,
            "at the threshold"
        );
        assert_eq!(
            verdict(Some(&metered(5_000_000, Some(0.69))), None),
            ClientLimited
        );
        assert_eq!(
            verdict(Some(&metered(5_000_000, None)), None),
            ClientLimited
        );
        // Fast enough: whoever waits, nothing is limited.
        assert_eq!(
            verdict(Some(&metered(10_000_000, Some(0.95))), None),
            Healthy
        );

        let stalled = Aggregate {
            waiting_for: Some(STALLED_AFTER),
            ..metered(0, Some(1.0))
        };
        assert_eq!(verdict(Some(&stalled), None), Stalled);

        let idle = Aggregate {
            any_active: false,
            window_bytes: 0,
            ..metered(0, None)
        };
        assert_eq!(verdict(Some(&idle), None), Idle);

        let paused = AssessInput {
            paused: true,
            metered: Some(&stalled),
            ..Default::default()
        };
        assert_eq!(assess(&paused), Idle);

        let redirected = AssessInput {
            redirected: true,
            ..Default::default()
        };
        assert_eq!(assess(&redirected), NotProxied);
        assert_eq!(assess(&AssessInput::default()), NoData);
    }

    #[test]
    fn transcodes_are_judged_by_the_encoder() {
        use StreamVerdict::*;
        let slow = TranscodeHealth {
            speed: Some(0.8),
            buffer_ahead_secs: Some(10.0),
            throttled: false,
        };
        assert_eq!(verdict(None, Some(&slow)), TranscoderLimited);
        let ahead = TranscodeHealth {
            buffer_ahead_secs: Some(120.0),
            ..slow.clone()
        };
        assert_eq!(verdict(None, Some(&ahead)), Healthy);
        let throttled = TranscodeHealth {
            throttled: true,
            ..slow.clone()
        };
        assert_eq!(verdict(None, Some(&throttled)), Healthy);
        // FFmpeg reading slowly is not the client's fault...
        assert_eq!(
            verdict(Some(&metered(1_000_000, Some(0.1))), Some(&ahead)),
            Healthy
        );
        // ...but a slow source still is the source's.
        assert_eq!(
            verdict(Some(&metered(1_000_000, Some(0.9))), Some(&slow)),
            UpstreamLimited
        );
    }

    #[test]
    fn aggregate_sums_rates_and_keeps_the_newest_details() {
        let t0 = Instant::now();
        let old = transfer(t0);
        old.record_chunk(t0 + secs(1.0), 1_000_000, Duration::ZERO, Duration::ZERO);
        old.record_error("reset");
        old.finish(t0 + secs(2.0));
        let new = transfer(t0 + secs(3.0));
        new.record_chunk(t0 + secs(4.0), 1_000_000, Duration::ZERO, Duration::ZERO);
        let now = t0 + secs(5.0);
        let agg = aggregate(&[old.snapshot(now), new.snapshot(now)]).unwrap();
        assert_eq!(agg.bytes, 2_000_000);
        assert!(agg.any_active);
        assert_eq!(agg.ttfb, Some(secs(1.0)));
        assert_eq!(
            agg.last_error
                .as_deref(),
            Some("reset")
        );
        assert_eq!(
            agg.average_bps, 3_200_000,
            "2 MB over the 5 s since the first"
        );
        assert_eq!(aggregate(&[]), None);
    }

    #[test]
    fn encode_speed_ignores_throttled_spans_and_restarts() {
        let t0 = Instant::now();
        let p = EncodeProgress::default();
        p.record(t0, Some(100.0), false);
        assert_eq!(p.speed(), None, "too short to tell");
        p.record(t0 + secs(5.0), Some(110.0), false);
        assert_eq!(p.speed(), Some(2.0));
        p.record(t0 + secs(6.0), Some(110.0), true);
        assert!(p.throttled());
        assert_eq!(p.speed(), None);
        // A seek back restarts the measurement.
        p.record(t0 + secs(7.0), Some(500.0), false);
        p.record(t0 + secs(8.0), Some(20.0), false);
        p.record(t0 + secs(12.0), Some(22.0), false);
        assert_eq!(p.speed(), Some(0.5));
        assert_eq!(p.produced_until_secs(), Some(22.0));
    }
}
