use crate::{
    components::{Card, EmptyState, ErrorAlert, LoadingText, PaginationBar},
    state::{fmt_datetime, fmt_time, AppState},
};
use dioxus::prelude::*;
use remux_sdks::remux::{
    ActivityLogEntry, GetActivityLog, GetSessions, SessionInfoDto, TranscodeReason,
    TranscodingInfo,
};

const PAGE_SIZE: i64 = 25;
const TICKS_PER_SECOND: i64 = 10_000_000;

/// How a session's media reaches the client, in the server's own playback
/// labels (Direct Play / Direct Stream / Transcode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaybackMethod {
    DirectPlay,
    DirectStream,
    Transcode,
}

impl PlaybackMethod {
    /// Same decision as jellyfin-web's `getDisplayPlayMethod`: FFmpeg output
    /// whose video is copied (Jellyfin's "Remux" and "Direct Stream") is
    /// Direct Stream, otherwise the reported `PlayMethod` decides.
    fn of(session: &SessionInfoDto) -> Option<Self> {
        session
            .now_playing_item
            .as_ref()?;
        if let Some(t) = &session.transcoding_info {
            if t.is_video_direct
                || (t
                    .video_codec
                    .is_none()
                    && t.is_audio_direct)
            {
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
            Self::DirectStream => "Direct Stream",
            Self::Transcode => "Transcode",
        }
    }

    fn badge_class(self) -> &'static str {
        match self {
            Self::DirectPlay => "task-badge-completed",
            Self::DirectStream => "task-badge-idle",
            Self::Transcode => "task-badge-warning",
        }
    }
}

/// What FFmpeg changes for the client, e.g. "Audio → AAC · TS".
fn conversion_summary(t: &TranscodingInfo) -> String {
    let mut parts = Vec::new();
    if !t.is_video_direct {
        if let Some(codec) = &t.video_codec {
            parts.push(format!("Video → {}", codec.to_uppercase()));
        }
    }
    if !t.is_audio_direct {
        if let Some(codec) = &t.audio_codec {
            parts.push(format!("Audio → {}", codec.to_uppercase()));
        }
    }
    if let Some(container) = &t.container {
        parts.push(container.to_uppercase());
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

fn fmt_bitrate(bps: i64) -> String {
    if bps >= 1_000_000 {
        format!("{:.1} Mbps", bps as f64 / 1_000_000.0)
    } else {
        format!("{} kbps", bps / 1_000)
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

    use_effect(move || {
        loading.set(true);
        let client = app_state.clone();
        spawn(async move {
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
                        div { class: "row-list", style: "min-width:480px",
                            for session in sessions.read().iter() {
                                div {
                                    class: "flex items-center border-b border-[var(--border)] hover:bg-[var(--hover-overlay)]",
                                    key: "{session.id.as_deref().unwrap_or(\"\")}",
                                    div { class: "flex-1 min-w-0 px-3 py-[10px]",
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
                                                    .map(conversion_summary)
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
                                                        "{item.name.as_deref().unwrap_or(\"\")}"
                                                        if let Some(runtime) = runtime {
                                                            " · {fmt_ticks(position)} / {fmt_ticks(runtime)}"
                                                        }
                                                        if paused { " · Paused" }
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
                                                }
                                            }
                                        }
                                    }
                                    div { class: "shrink-0 px-3 py-[10px]",
                                        if let Some(user) = &session.user_name {
                                            div { class: "session-user", "{user}" }
                                        }
                                    }
                                    div { class: "shrink-0 px-3 py-[10px]",
                                        if let Some(client_name) = &session.client {
                                            div { class: "session-client-badge",
                                                "{client_name}"
                                                if let Some(v) = &session.application_version {
                                                    " {v}"
                                                }
                                            }
                                        }
                                    }
                                    div { class: "shrink-0 px-3 py-[10px] text-right font-mono text-[var(--text-dim)] text-xs",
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
                EmptyState { message: if search_input.read().is_empty() { "No admin actions recorded yet" } else { "No results match your filter" } }
            } else {
                div { class: "data-table-container",
                    div { style: "overflow-x:auto;-webkit-overflow-scrolling:touch",
                        div { class: "row-list", style: "min-width:520px;width:100%",
                            div { class: "activity-col-header",
                                span { class: "activity-col-date", "Date" }
                                span { class: "activity-col-admin", "Admin" }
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
        // Remuxed, or only the audio converted: the video is copied.
        let remux = ffmpeg(Some("hevc"), true, true);
        assert_eq!(
            PlaybackMethod::of(&session("Transcode", Some(remux))),
            Some(DirectStream)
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
            Some(DirectStream)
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

    #[test]
    fn conversion_summary_names_only_what_changes() {
        assert_eq!(conversion_summary(&ffmpeg(Some("hevc"), true, true)), "TS");
        assert_eq!(
            conversion_summary(&ffmpeg(Some("hevc"), true, false)),
            "Audio → AAC · TS"
        );
        assert_eq!(
            conversion_summary(&ffmpeg(Some("h264"), false, false)),
            "Video → H264 · Audio → AAC · TS · 8.0 Mbps"
        );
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
}
