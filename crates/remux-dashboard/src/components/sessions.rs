use crate::{
    components::{Card, EmptyState, ErrorAlert, LoadingText, PaginationBar},
    state::{fmt_datetime, fmt_time, AppState},
};
use dioxus::prelude::*;
use remux_sdks::remux::{
    ActivityLogEntry, BaseItemDto, GetActivityLog, GetSessions, MediaSourceInfo,
    MediaStream, MediaStreamType, SessionInfoDto, StreamHealth, StreamTransfer,
    StreamVerdict, TranscodeReason, TranscodingInfo, TransferPurpose, UnmeteredReason,
};
use std::collections::HashSet;
use uuid::Uuid;

const PAGE_SIZE: i64 = 25;
const TICKS_PER_SECOND: i64 = 10_000_000;
const SESSIONS_REFRESH: std::time::Duration = std::time::Duration::from_secs(5);

/// How a session's media reaches the client, in the four categories of the
/// Jellyfin dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaybackMethod {
    DirectPlay,
    /// Video and audio copied into a new container.
    Remux,
    /// Video copied, audio converted.
    DirectStream,
    Transcode,
}

impl PlaybackMethod {
    /// Same decision as jellyfin-web's `getDisplayPlayMethod`: FFmpeg output
    /// whose video is copied is Remux or Direct Stream, otherwise the
    /// reported `PlayMethod` decides.
    fn of(session: &SessionInfoDto) -> Option<Self> {
        session
            .now_playing_item
            .as_ref()?;
        if let Some(t) = &session.transcoding_info {
            let video_copied = t.is_video_direct
                || t.video_codec
                    .is_none();
            if video_copied && t.is_audio_direct {
                return Some(Self::Remux);
            }
            if t.is_video_direct {
                return Some(Self::DirectStream);
            }
        }
        match session
            .play_state
            .as_ref()?
            .play_method
            .as_deref()?
        {
            "Transcode" => Some(Self::Transcode),
            "DirectStream" | "DirectPlay" => Some(Self::DirectPlay),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::DirectPlay => "Direct Play",
            Self::Remux => "Remux",
            Self::DirectStream => "Direct Stream",
            Self::Transcode => "Transcode",
        }
    }

    fn badge_class(self) -> &'static str {
        match self {
            Self::DirectPlay => "task-badge-completed",
            Self::Remux | Self::DirectStream => "task-badge-neutral",
            Self::Transcode => "task-badge-warning",
        }
    }
}

/// What FFmpeg changes for the client, source → target where the source
/// track is known, e.g. "HEVC → H264 (QSV) · AC3 5.1 → AAC · 3.3 Mbps".
/// Empty for a remux: nothing is converted.
fn conversion_summary(
    t: &TranscodingInfo,
    source_video: Option<&MediaStream>,
    source_audio: Option<&MediaStream>,
) -> String {
    let mut parts = Vec::new();
    if !t.is_video_direct {
        if let Some(codec) = &t.video_codec {
            let mut part = format!(
                "{} → {}",
                track_label(source_video, "Video"),
                codec.to_uppercase()
            );
            // Only set when a hardware encoder does the work; an unset value
            // does not prove a software encode, so it's not shown as one.
            if let Some(hw) = t
                .hardware_acceleration_type
                .as_deref()
                .filter(|hw| !hw.is_empty())
            {
                part.push_str(&format!(" ({hw})"));
            }
            parts.push(part);
        }
    }
    if !t.is_audio_direct {
        if let Some(codec) = &t.audio_codec {
            parts.push(format!(
                "{} → {}",
                track_label(source_audio, "Audio"),
                codec.to_uppercase()
            ));
        }
    }
    if parts.is_empty() {
        return String::new();
    }
    // A copied video's bitrate is the source's, not something the server chose.
    if let Some(bitrate) = t
        .bitrate
        .filter(|b| *b > 0 && !t.is_video_direct)
    {
        parts.push(fmt_bitrate(bitrate));
    }
    parts.join(" · ")
}

/// "HEVC", "AC3 5.1"; `fallback` when the source track is unknown.
fn track_label(stream: Option<&MediaStream>, fallback: &str) -> String {
    let Some(codec) = stream.and_then(|s| {
        s.codec
            .as_deref()
    }) else {
        return fallback.to_string();
    };
    let codec = codec.to_uppercase();
    match stream.and_then(|s| s.channels) {
        Some(1) => format!("{codec} mono"),
        Some(2) => format!("{codec} stereo"),
        Some(n) if n > 2 => format!("{codec} {}.1", n - 1),
        _ => codec,
    }
}

/// The source being played: the reported one, else the item's first.
fn played_source(session: &SessionInfoDto) -> Option<&MediaSourceInfo> {
    let source_id = session
        .play_state
        .as_ref()
        .and_then(|p| {
            p.media_source_id
                .as_deref()
        })
        .and_then(|id| Uuid::parse_str(id).ok());
    let sources = session
        .now_playing_item
        .as_ref()?
        .media_sources
        .as_deref()?;
    sources
        .iter()
        .find(|s| Some(s.id) == source_id)
        .or(sources.first())
}

/// The played version's name as clients list it, on one line; none when it is
/// just the item's name.
fn version_name(session: &SessionInfoDto) -> Option<String> {
    let name = played_source(session)?
        .name
        .as_deref()?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let item_name = session
        .now_playing_item
        .as_ref()
        .and_then(|i| {
            i.name
                .as_deref()
        });
    (!name.is_empty() && Some(name.as_str()) != item_name).then_some(name)
}

/// The source's video track and the audio track being played: the reported
/// audio index, else the default audio track, else the first one.
fn source_tracks(
    session: &SessionInfoDto,
) -> (Option<&MediaStream>, Option<&MediaStream>) {
    let Some(item) = &session.now_playing_item else {
        return (None, None);
    };
    let play_state = session
        .play_state
        .as_ref();
    let streams: &[MediaStream] = played_source(session)
        .map(|s| {
            s.media_streams
                .as_slice()
        })
        .or(item
            .media_streams
            .as_deref())
        .unwrap_or_default();
    let video = streams
        .iter()
        .find(|s| s.type_ == MediaStreamType::Video);
    let audio_tracks = || {
        streams
            .iter()
            .filter(|s| s.type_ == MediaStreamType::Audio)
    };
    let audio_index = play_state.and_then(|p| p.audio_stream_index);
    let audio = audio_tracks()
        .find(|s| Some(s.index) == audio_index.map(i64::from))
        .or_else(|| audio_tracks().find(|s| s.is_default))
        .or_else(|| audio_tracks().next());
    (video, audio)
}

/// Like jellyfin-web's `getNowPlayingName`: "Series · S1:E2 · Episode",
/// "Artist · Track", "Movie · 2024".
fn now_playing_title(item: &BaseItemDto) -> String {
    let name = item
        .name
        .as_deref()
        .unwrap_or("");
    if let Some(artist) = item
        .artists
        .first()
    {
        return format!("{artist} · {name}");
    }
    if let Some(series) = &item.series_name {
        return match (item.parent_index_number, item.index_number) {
            (Some(season), Some(episode)) => {
                format!("{series} · S{season}:E{episode} · {name}")
            }
            (None, Some(episode)) => format!("{series} · E{episode} · {name}"),
            _ => format!("{series} · {name}"),
        };
    }
    if let Some(album) = &item.album {
        return format!("{album} · {name}");
    }
    match item.production_year {
        Some(year) => format!("{name} · {year}"),
        None => name.to_string(),
    }
}

fn fmt_bitrate(bps: i64) -> String {
    if bps >= 1_000_000 {
        format!("{:.1} Mbps", bps as f64 / 1_000_000.0)
    } else {
        format!("{} kbps", bps / 1_000)
    }
}

/// "1.5 KB", "3.2 GB": decimal units, like the rates.
fn fmt_bytes(bytes: u64) -> String {
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in ["KB", "MB", "GB", "TB"] {
        if value < 1000.0 {
            break;
        }
        value /= 1000.0;
        unit = next;
    }
    format!("{value:.1} {unit}")
}

fn verdict_label(verdict: StreamVerdict) -> &'static str {
    match verdict {
        StreamVerdict::Healthy => "Healthy",
        StreamVerdict::UpstreamLimited => "Source too slow",
        StreamVerdict::ClientLimited => "Client reading slowly",
        StreamVerdict::TranscoderLimited => "Transcoder too slow",
        StreamVerdict::Stalled => "Stalled",
        StreamVerdict::Idle => "Idle",
        StreamVerdict::NotProxied => "Not proxied",
        StreamVerdict::NoData => "No data",
    }
}

fn verdict_badge_class(verdict: StreamVerdict) -> &'static str {
    match verdict {
        StreamVerdict::Healthy => "task-badge-completed",
        StreamVerdict::UpstreamLimited
        | StreamVerdict::ClientLimited
        | StreamVerdict::TranscoderLimited => "task-badge-warning",
        StreamVerdict::Stalled => "task-badge-failed",
        StreamVerdict::Idle | StreamVerdict::NotProxied | StreamVerdict::NoData => {
            "task-badge-neutral"
        }
    }
}

/// What the verdict means for whoever is diagnosing the playback.
fn verdict_hint(health: &StreamHealth) -> Option<String> {
    Some(match health.verdict {
        StreamVerdict::UpstreamLimited => "Slower than the media plays, and remux spends \
            most of the time waiting on the source: the debrid service, addon, torrent \
            swarm or remote storage."
            .to_string(),
        StreamVerdict::ClientLimited => "Slower than the media plays while the source keeps \
            up: the client reads slowly. A slow client connection, or a client that has \
            buffered far ahead."
            .to_string(),
        StreamVerdict::TranscoderLimited => "FFmpeg encodes slower than real time and the \
            buffer is running low. Lower the client's quality or enable hardware encoding."
            .to_string(),
        StreamVerdict::Stalled => format!(
            "A read from the source has been waiting for {:.0} s.",
            health
                .waiting_secs
                .unwrap_or_default()
        ),
        StreamVerdict::NotProxied => "The client was redirected to the source, so remux \
            sees none of its bytes."
            .to_string(),
        StreamVerdict::Healthy
        | StreamVerdict::Idle
        | StreamVerdict::NoData => return None,
    })
}

/// One line for the session row: "▼ 24.3 Mbps · 2.1× bitrate · encode 1.4×".
fn health_summary(health: &StreamHealth) -> String {
    let mut parts = Vec::new();
    if let Some(bps) = health.current_bps {
        parts.push(format!("▼ {}", fmt_bitrate(bps)));
        if let Some(bitrate) = health
            .media_bitrate
            .filter(|b| *b > 0)
        {
            parts.push(format!("{:.1}× bitrate", bps as f64 / bitrate as f64));
        }
    } else if health.unmetered == Some(UnmeteredReason::FfmpegReadsSource) {
        parts.push("FFmpeg reads the source directly".to_string());
    }
    if let Some(t) = &health.transcode {
        if let Some(speed) = t.speed {
            parts.push(format!("encode {speed:.1}×"));
        }
        if let Some(ahead) = t.buffer_ahead_secs {
            parts.push(format!("{ahead:.0} s ahead"));
        }
    }
    if let Some(torrent) = &health.torrent {
        parts.push(format!("{} peers", torrent.peers_live));
    }
    parts.join(" · ")
}

/// "Client · active · 12.3 Mbps · 45.0 MB · from byte 1024 · 30 s".
fn transfer_line(t: &StreamTransfer) -> String {
    let mut parts = vec![
        match t.purpose {
            TransferPurpose::Client => "Client",
            TransferPurpose::FfmpegInput => "FFmpeg",
        }
        .to_string(),
        if t.active { "open" } else { "closed" }.to_string(),
        fmt_bitrate(t.current_bps),
        fmt_bytes(t.bytes),
    ];
    if let Some(start) = t
        .range_start
        .filter(|s| *s > 0)
    {
        parts.push(format!("from {}", fmt_bytes(start)));
    }
    if let Some(share) = t.upstream_wait_share {
        parts.push(format!("{:.0}% waiting on source", share * 100.0));
    }
    if t.stalls > 0 {
        parts.push(format!("{} stalls", t.stalls));
    }
    parts.push(format!("{:.0} s old", t.age_secs));
    parts.join(" · ")
}

#[component]
fn StreamHealthDetails(health: StreamHealth) -> Element {
    let rates = [
        health
            .current_bps
            .map(|b| format!("{} now", fmt_bitrate(b))),
        health
            .average_bps
            .map(|b| format!("{} average", fmt_bitrate(b))),
        health
            .peak_bps
            .map(|b| format!("{} peak", fmt_bitrate(b))),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    let unmetered = health
        .unmetered
        .map(|reason| match reason {
            UnmeteredReason::Redirected => "Client fetches the source itself",
            UnmeteredReason::FfmpegReadsSource => "FFmpeg reads the source itself",
        });
    let transcode = health
        .transcode
        .as_ref()
        .map(|t| {
            let mut parts = Vec::new();
            if let Some(speed) = t.speed {
                parts.push(format!("{speed:.2}× real time"));
            }
            if let Some(ahead) = t.buffer_ahead_secs {
                parts.push(format!("{ahead:.0} s ahead of the client"));
            }
            if t.throttled {
                parts.push("paused, buffer full".to_string());
            }
            if parts.is_empty() {
                "Starting…".to_string()
            } else {
                parts.join(" · ")
            }
        });
    let torrent = health
        .torrent
        .as_ref()
        .map(|t| {
            format!(
                "▼ {} · ▲ {} · {} peers ({} seeders) of {} seen",
                fmt_bitrate(t.download_bps),
                fmt_bitrate(t.upload_bps),
                t.peers_live,
                t.seeders,
                t.peers_seen
            )
        });
    rsx! {
        div { class: "mt-1 text-xs",
            if let Some(hint) = verdict_hint(&health) {
                div { class: "session-user mb-1", "{hint}" }
            }
            if let Some(source) = &health.source {
                div { class: "kv-row",
                    span { class: "kv-label", "Source" }
                    span { class: "kv-value", "{source}" }
                }
            }
            if let Some(host) = &health.host {
                div { class: "kv-row",
                    span { class: "kv-label", "Host" }
                    span { class: "kv-value", style: "overflow-wrap:anywhere", "{host}" }
                }
            }
            if let Some(unmetered) = unmetered {
                div { class: "kv-row",
                    span { class: "kv-label", "Throughput" }
                    span { class: "kv-value", "Not measured: {unmetered}" }
                }
            }
            if !rates.is_empty() {
                div { class: "kv-row",
                    span { class: "kv-label", "Speed" }
                    span { class: "kv-value", "{rates}" }
                }
            }
            if let Some(bitrate) = health.media_bitrate.filter(|b| *b > 0) {
                div { class: "kv-row",
                    span { class: "kv-label", "Media bitrate" }
                    span { class: "kv-value", "{fmt_bitrate(bitrate)}" }
                }
            }
            if let Some(share) = health.upstream_wait_share {
                div { class: "kv-row",
                    span { class: "kv-label", "Waiting on source" }
                    span { class: "kv-value", "{share * 100.0:.0}% of the last 10 s" }
                }
            }
            if health.current_bps.is_some() {
                div { class: "kv-row",
                    span { class: "kv-label", "Stalls (reads over 2 s)" }
                    span { class: "kv-value", "{health.stalls}" }
                }
            }
            if let Some(ttfb) = health.ttfb_ms {
                div { class: "kv-row",
                    span { class: "kv-label", "First byte" }
                    span { class: "kv-value", "{ttfb} ms" }
                }
            }
            if health.bytes_total > 0 {
                div { class: "kv-row",
                    span { class: "kv-label", "Transferred" }
                    span { class: "kv-value", "{fmt_bytes(health.bytes_total)}" }
                }
            }
            if let Some(torrent) = torrent {
                div { class: "kv-row",
                    span { class: "kv-label", "Torrent swarm" }
                    span { class: "kv-value", "{torrent}" }
                }
            }
            if let Some(transcode) = transcode {
                div { class: "kv-row",
                    span { class: "kv-label", "Transcoder" }
                    span { class: "kv-value", "{transcode}" }
                }
            }
            if let Some(error) = &health.last_error {
                div { class: "kv-row",
                    span { class: "kv-label", "Last error" }
                    span {
                        class: "kv-value",
                        style: "color:var(--error);overflow-wrap:anywhere",
                        "{error}"
                    }
                }
            }
            if !health.transfers.is_empty() {
                div { class: "kv-label mt-1", "Connections (last 2 min)" }
                for (i, t) in health.transfers.iter().enumerate() {
                    div {
                        key: "{i}",
                        class: "session-user font-mono",
                        style: "overflow-wrap:anywhere",
                        "{transfer_line(t)}"
                    }
                }
            }
        }
    }
}

/// "VideoCodecNotSupported" → "Video codec not supported".
fn reason_text(reason: &TranscodeReason) -> String {
    let mut out = String::new();
    for (i, c) in reason
        .name()
        .chars()
        .enumerate()
    {
        if i > 0 && c.is_ascii_uppercase() {
            out.push(' ');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Running time like jellyfin-web: "4:05", "1:02:03".
fn fmt_ticks(ticks: i64) -> String {
    let secs = ticks.max(0) / TICKS_PER_SECOND;
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[component]
pub fn SessionsCard(app_state: AppState) -> Element {
    let mut sessions: Signal<Vec<SessionInfoDto>> = use_signal(Vec::new);
    let mut loading = use_signal(|| true);
    let mut error = use_signal(|| Option::<String>::None);
    // Sessions whose stream health details are open; kept across refreshes.
    let mut expanded: Signal<HashSet<String>> = use_signal(HashSet::new);

    // Refreshed every few seconds so position, progress and pause state
    // follow playback.
    use_effect(move || {
        loading.set(true);
        let client = app_state.clone();
        spawn(async move {
            loop {
                match client
                    .execute(GetSessions {
                        active_within_seconds: Some(960),
                    })
                    .await
                {
                    Ok(s) => {
                        sessions.set(s);
                        error.set(None);
                    }
                    Err(e) => error.set(Some(format!("Failed to load sessions: {e}"))),
                }
                loading.set(false);
                gloo_timers::future::sleep(SESSIONS_REFRESH).await;
            }
        });
    });

    rsx! {
        Card { title: "Active Devices", tight: true,
            if *loading.read() {
                LoadingText {}
            } else if let Some(err) = error.read().as_ref() {
                ErrorAlert { message: err.clone() }
            } else if sessions.read().is_empty() {
                EmptyState { message: "No active devices in the last 16 minutes" }
            } else {
                div { class: "data-table-container",
                    div { style: "overflow-x:auto;-webkit-overflow-scrolling:touch",
                        div { class: "row-list session-list",
                            for session in sessions.read().iter() {
                                div {
                                    class: "session-item flex items-center border-b border-[var(--border)] hover:bg-[var(--hover-overlay)]",
                                    key: "{session.id.as_deref().unwrap_or(\"\")}",
                                    div { class: "session-col-main flex-1 min-w-0 px-3 py-[10px]",
                                        div { class: "session-name",
                                            "{session.device_name.as_deref().unwrap_or(\"Unknown device\")}"
                                        }
                                        if let Some(item) = &session.now_playing_item {
                                            {
                                                let paused = session
                                                    .play_state
                                                    .as_ref()
                                                    .is_some_and(|p| p.is_paused);
                                                let position = session
                                                    .play_state
                                                    .as_ref()
                                                    .and_then(|p| p.position_ticks)
                                                    .unwrap_or(0);
                                                let runtime = item.run_time_ticks.filter(|t| *t > 0);
                                                let method = PlaybackMethod::of(session);
                                                let conversion = session
                                                    .transcoding_info
                                                    .as_ref()
                                                    .filter(|_| method != Some(PlaybackMethod::DirectPlay))
                                                    .map(|t| {
                                                        let (video, audio) = source_tracks(session);
                                                        conversion_summary(t, video, audio)
                                                    })
                                                    .unwrap_or_default();
                                                let reasons = session
                                                    .transcoding_info
                                                    .as_ref()
                                                    .map(|t| {
                                                        t.transcode_reasons
                                                            .0
                                                            .iter()
                                                            .map(reason_text)
                                                            .collect::<Vec<_>>()
                                                            .join(", ")
                                                    })
                                                    .unwrap_or_default();
                                                rsx! {
                                                    div { class: "session-playing text-xs text-[var(--text-dim)] mt-0.5",
                                                        if paused { "⏸ " } else { "▶ " }
                                                        "{now_playing_title(item)}"
                                                        if let Some(runtime) = runtime {
                                                            " · "
                                                            span { class: "session-position",
                                                                "{fmt_ticks(position)} / {fmt_ticks(runtime)}"
                                                            }
                                                        }
                                                    }
                                                    if let Some(runtime) = runtime {
                                                        div { class: "task-progress-bar",
                                                            div {
                                                                class: "task-progress-fill",
                                                                style: "width:{(position as f64 / runtime as f64 * 100.0).clamp(0.0, 100.0):.1}%",
                                                            }
                                                        }
                                                    }
                                                    if let Some(method) = method {
                                                        div { class: "session-meta",
                                                            span { class: "task-badge {method.badge_class()}", "{method.label()}" }
                                                            if !conversion.is_empty() {
                                                                span { class: "session-user", "{conversion}" }
                                                            }
                                                        }
                                                    }
                                                    if !reasons.is_empty() {
                                                        div { class: "session-user mt-0.5", "{reasons}" }
                                                    }
                                                    if let Some(version) = version_name(session) {
                                                        div {
                                                            class: "session-user mt-0.5",
                                                            style: "overflow-wrap:anywhere",
                                                            "{version}"
                                                        }
                                                    }
                                                    if let Some(health) = session
                                                        .remux
                                                        .as_ref()
                                                        .and_then(|r| r.stream_health.clone())
                                                    {
                                                        {
                                                            let id = session.id.clone().unwrap_or_default();
                                                            let open = expanded.read().contains(&id);
                                                            let summary = health_summary(&health);
                                                            rsx! {
                                                                div { class: "session-meta mt-0.5",
                                                                    span {
                                                                        class: "task-badge {verdict_badge_class(health.verdict)}",
                                                                        "{verdict_label(health.verdict)}"
                                                                    }
                                                                    if !summary.is_empty() {
                                                                        span { class: "session-user", "{summary}" }
                                                                    }
                                                                    button {
                                                                        class: "btn btn-ghost",
                                                                        style: "height:22px;padding:0 6px;font-size:.7rem",
                                                                        onclick: move |_| {
                                                                            let mut set = expanded.write();
                                                                            if !set.remove(&id) {
                                                                                set.insert(id.clone());
                                                                            }
                                                                        },
                                                                        if open { "Hide details" } else { "Details" }
                                                                    }
                                                                }
                                                                if open {
                                                                    StreamHealthDetails { health: health.clone() }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    div { class: "session-col-user shrink-0 px-3 py-[10px]",
                                        if let Some(user) = &session.user_name {
                                            div { class: "session-user", "{user}" }
                                        }
                                    }
                                    div { class: "session-col-client shrink-0 px-3 py-[10px]",
                                        if let Some(client_name) = &session.client {
                                            div { class: "session-client-badge",
                                                "{client_name}"
                                                if let Some(v) = &session.application_version {
                                                    " {v}"
                                                }
                                            }
                                        }
                                    }
                                    div { class: "session-col-time shrink-0 px-3 py-[10px] text-right font-mono text-[var(--text-dim)] text-xs",
                                        "{fmt_time(session.last_activity_date)}"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
pub fn ActivityCard(app_state: AppState) -> Element {
    let mut activity_items: Signal<Vec<ActivityLogEntry>> = use_signal(Vec::new);
    let mut total_count: Signal<i64> = use_signal(|| 0);
    let mut page: Signal<i64> = use_signal(|| 0);
    let mut loading = use_signal(|| true);
    let mut error = use_signal(|| Option::<String>::None);
    let mut search_input: Signal<String> = use_signal(String::new);

    use_effect(move || {
        let page_v = *page.read();
        let offset = page_v * PAGE_SIZE;
        let search = search_input
            .read()
            .clone();
        loading.set(true);
        let client = app_state.clone();
        spawn(async move {
            let search_term = if search.is_empty() {
                None
            } else {
                Some(search)
            };
            match client
                .execute(GetActivityLog {
                    start_index: Some(offset),
                    limit: Some(PAGE_SIZE),
                    search_term,
                })
                .await
            {
                Ok(result) => {
                    total_count.set(result.total_record_count);
                    activity_items.set(result.items);
                    error.set(None);
                }
                Err(e) => error.set(Some(format!("Failed to load activity log: {e}"))),
            }
            loading.set(false);
        });
    });

    let total = *total_count.read();
    let total_pages = (total + PAGE_SIZE - 1) / PAGE_SIZE;
    rsx! {
        Card { title: "Admin Activity Log", tight: true,
            div { class: "device-search",
                input {
                    r#type: "text",
                    class: "input",
                    placeholder: "Filter by user, action, or device…",
                    value: "{search_input.read()}",
                    oninput: move |evt| {
                        search_input.set(evt.value());
                        page.set(0);
                    },
                }
                if !search_input.read().is_empty() {
                    button {
                        class: "btn btn-ghost",
                        style: "height:32px;padding:0 8px;font-size:.75rem",
                        onclick: move |_| {
                            search_input.set(String::new());
                            page.set(0);
                        },
                        "×"
                    }
                }
            }
            if *loading.read() {
                LoadingText {}
            } else if let Some(err) = error.read().as_ref() {
                ErrorAlert { message: err.clone() }
            } else if activity_items.read().is_empty() {
                EmptyState { message: if search_input.read().is_empty() { "No activity recorded yet" } else { "No results match your filter" } }
            } else {
                div { class: "data-table-container",
                    div { style: "overflow-x:auto;-webkit-overflow-scrolling:touch",
                        div { class: "row-list", style: "min-width:520px;width:100%",
                            div { class: "activity-col-header",
                                span { class: "activity-col-date", "Date" }
                                span { class: "activity-col-admin", "User" }
                                span { class: "activity-col-action", "Action" }
                                span { class: "activity-col-target", "Target" }
                            }
                            for entry in activity_items.read().iter() {
                                {
                                    let action = entry.name.as_deref().unwrap_or("");
                                    let action_color = if action.to_lowercase().contains("revoke") {
                                        "color:var(--error)"
                                    } else {
                                        ""
                                    };
                                    rsx! {
                                div {
                                    class: "activity-row flex items-center border-b border-[var(--border)] hover:bg-[var(--hover-overlay)]",
                                    key: "{entry.id.as_deref().unwrap_or(\"\")}",
                                    div { class: "activity-col-date font-mono text-xs text-[var(--text-dim)]",
                                        if let Some(ts) = entry.date {
                                            "{fmt_datetime(ts)}"
                                        }
                                    }
                                    div { class: "activity-col-admin font-mono text-xs text-[var(--text-dim)]",
                                        "{entry.remux.as_ref().and_then(|r| r.user_name.as_deref()).unwrap_or(\"\")}"
                                    }
                                    div {
                                        class: "activity-col-action text-xs font-semibold",
                                        style: "{action_color}",
                                        "{action}"
                                    }
                                    div { class: "activity-col-target flex items-center gap-2",
                                        if let Some(target) = entry.remux.as_ref().and_then(|r| r.target_user_name.as_deref()) {
                                            span { class: "session-user", "{target}" }
                                        }
                                        if let Some(dev) = entry.remux.as_ref().and_then(|r| r.device_name.as_deref()) {
                                            span { class: "session-client-badge", "{dev}" }
                                        }
                                    }
                                }
                                    }
                                }
                            }
                        }
                    }

                    PaginationBar { page, total_pages }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use remux_sdks::remux::{BaseItemDto, PlayerStateInfo, TranscodeReasons};

    fn session(
        play_method: &str,
        transcoding_info: Option<TranscodingInfo>,
    ) -> SessionInfoDto {
        SessionInfoDto {
            now_playing_item: Some(BaseItemDto::default()),
            play_state: Some(PlayerStateInfo {
                play_method: Some(play_method.to_string()),
                ..Default::default()
            }),
            transcoding_info,
            ..Default::default()
        }
    }

    fn ffmpeg(
        video: Option<&str>,
        video_copied: bool,
        audio_copied: bool,
    ) -> TranscodingInfo {
        TranscodingInfo {
            video_codec: video.map(str::to_string),
            audio_codec: Some("aac".to_string()),
            container: Some("ts".to_string()),
            is_video_direct: video_copied,
            is_audio_direct: audio_copied,
            bitrate: Some(8_000_000),
            ..Default::default()
        }
    }

    #[test]
    fn playback_method_follows_jellyfin_web() {
        use PlaybackMethod::*;
        assert_eq!(
            PlaybackMethod::of(&session("DirectPlay", None)),
            Some(DirectPlay)
        );
        assert_eq!(
            PlaybackMethod::of(&session("DirectStream", None)),
            Some(DirectPlay)
        );
        let remux = ffmpeg(Some("hevc"), true, true);
        assert_eq!(
            PlaybackMethod::of(&session("Transcode", Some(remux))),
            Some(Remux)
        );
        let audio_only = ffmpeg(Some("hevc"), true, false);
        assert_eq!(
            PlaybackMethod::of(&session("Transcode", Some(audio_only))),
            Some(DirectStream)
        );
        // Music: no video track, audio copied.
        let music = ffmpeg(None, true, true);
        assert_eq!(
            PlaybackMethod::of(&session("Transcode", Some(music))),
            Some(Remux)
        );
        let video = ffmpeg(Some("h264"), false, true);
        assert_eq!(
            PlaybackMethod::of(&session("Transcode", Some(video))),
            Some(Transcode)
        );

        let idle = SessionInfoDto {
            now_playing_item: None,
            ..session("DirectPlay", None)
        };
        assert_eq!(PlaybackMethod::of(&idle), None);
    }

    fn track(
        type_: MediaStreamType,
        index: i64,
        codec: &str,
        channels: Option<i64>,
    ) -> MediaStream {
        MediaStream {
            type_,
            index,
            codec: Some(codec.to_string()),
            channels,
            ..Default::default()
        }
    }

    #[test]
    fn conversion_summary_names_only_what_changes() {
        let hevc = track(MediaStreamType::Video, 0, "hevc", None);
        let ac3 = track(MediaStreamType::Audio, 1, "ac3", Some(6));
        let (v, a) = (Some(&hevc), Some(&ac3));
        assert_eq!(
            conversion_summary(&ffmpeg(Some("hevc"), true, true), v, a),
            ""
        );
        assert_eq!(
            conversion_summary(&ffmpeg(Some("hevc"), true, false), v, a),
            "AC3 5.1 → AAC"
        );
        let qsv = TranscodingInfo {
            hardware_acceleration_type: Some("QSV".to_string()),
            ..ffmpeg(Some("h264"), false, false)
        };
        assert_eq!(
            conversion_summary(&qsv, v, a),
            "HEVC → H264 (QSV) · AC3 5.1 → AAC · 8.0 Mbps"
        );
        // Source tracks unknown: name only the target.
        assert_eq!(
            conversion_summary(&ffmpeg(Some("h264"), false, false), None, None),
            "Video → H264 · Audio → AAC · 8.0 Mbps"
        );
    }

    #[test]
    fn source_audio_is_the_track_being_played() {
        let mut s = session("Transcode", None);
        let mut item = BaseItemDto::default();
        let mut default_track = track(MediaStreamType::Audio, 2, "eac3", Some(6));
        default_track.is_default = true;
        item.media_streams = Some(vec![
            track(MediaStreamType::Video, 0, "hevc", None),
            track(MediaStreamType::Audio, 1, "aac", Some(2)),
            default_track,
        ]);
        s.now_playing_item = Some(item);
        let codec = |s: &SessionInfoDto| {
            source_tracks(s)
                .1
                .and_then(|t| {
                    t.codec
                        .clone()
                })
        };
        assert_eq!(codec(&s).as_deref(), Some("eac3"));
        s.play_state
            .as_mut()
            .unwrap()
            .audio_stream_index = Some(1);
        assert_eq!(codec(&s).as_deref(), Some("aac"));
    }

    #[test]
    fn title_names_series_episode_or_year() {
        let episode = BaseItemDto {
            name: Some("Pilot".to_string()),
            series_name: Some("Breaking Bad".to_string()),
            parent_index_number: Some(1),
            index_number: Some(1),
            ..Default::default()
        };
        assert_eq!(now_playing_title(&episode), "Breaking Bad · S1:E1 · Pilot");
        let movie = BaseItemDto {
            name: Some("Dune: Part Two".to_string()),
            production_year: Some(2024),
            ..Default::default()
        };
        assert_eq!(now_playing_title(&movie), "Dune: Part Two · 2024");
    }

    #[test]
    fn reasons_and_times_read_like_jellyfin() {
        let reasons = TranscodeReasons::from_query_value(
            "VideoCodecNotSupported,ContainerBitrateExceedsLimit",
        );
        let texts: Vec<_> = reasons
            .0
            .iter()
            .map(reason_text)
            .collect();
        assert_eq!(
            texts,
            [
                "Video codec not supported",
                "Container bitrate exceeds limit"
            ]
        );

        assert_eq!(fmt_ticks(245 * TICKS_PER_SECOND), "4:05");
        assert_eq!(fmt_ticks(3723 * TICKS_PER_SECOND), "1:02:03");
        assert_eq!(fmt_bitrate(640_000), "640 kbps");
    }

    #[test]
    fn bytes_read_in_decimal_units() {
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(1_500), "1.5 KB");
        assert_eq!(fmt_bytes(45_000_000), "45.0 MB");
        assert_eq!(fmt_bytes(3_200_000_000), "3.2 GB");
    }

    #[test]
    fn health_summary_compares_the_rate_to_the_bitrate() {
        use remux_sdks::remux::{TorrentHealth, TranscodeHealth};
        let health = StreamHealth {
            current_bps: Some(24_300_000),
            media_bitrate: Some(12_000_000),
            torrent: Some(TorrentHealth {
                peers_live: 14,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            health_summary(&health),
            "▼ 24.3 Mbps · 2.0× bitrate · 14 peers"
        );
        let transcode = StreamHealth {
            unmetered: Some(UnmeteredReason::FfmpegReadsSource),
            transcode: Some(TranscodeHealth {
                speed: Some(1.42),
                buffer_ahead_secs: Some(95.0),
                throttled: false,
            }),
            ..Default::default()
        };
        assert_eq!(
            health_summary(&transcode),
            "FFmpeg reads the source directly · encode 1.4× · 95 s ahead"
        );
        assert_eq!(health_summary(&StreamHealth::default()), "");
    }

    #[test]
    fn verdicts_read_as_problems_or_not() {
        assert_eq!(
            verdict_badge_class(StreamVerdict::Healthy),
            "task-badge-completed"
        );
        assert_eq!(
            verdict_badge_class(StreamVerdict::UpstreamLimited),
            "task-badge-warning"
        );
        assert_eq!(
            verdict_badge_class(StreamVerdict::Stalled),
            "task-badge-failed"
        );
        let stalled = StreamHealth {
            verdict: StreamVerdict::Stalled,
            waiting_secs: Some(12.4),
            ..Default::default()
        };
        assert_eq!(
            verdict_hint(&stalled).as_deref(),
            Some("A read from the source has been waiting for 12 s.")
        );
        assert_eq!(verdict_hint(&StreamHealth::default()), None);
        assert!(verdict_hint(&StreamHealth {
            verdict: StreamVerdict::UpstreamLimited,
            ..Default::default()
        })
        .unwrap()
        .starts_with("Slower than the media plays, and remux spends most"));
    }

    #[test]
    fn transfer_lines_name_reader_and_range() {
        let t = StreamTransfer {
            purpose: TransferPurpose::FfmpegInput,
            active: true,
            bytes: 45_000_000,
            current_bps: 12_300_000,
            age_secs: 30.2,
            range_start: Some(1_000_000),
            upstream_wait_share: Some(0.85),
            stalls: 2,
            error: None,
        };
        assert_eq!(
            transfer_line(&t),
            "FFmpeg · open · 12.3 Mbps · 45.0 MB · from 1.0 MB · 85% waiting on source · 2 stalls · 30 s old"
        );
    }
}
