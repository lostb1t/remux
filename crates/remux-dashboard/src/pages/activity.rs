use crate::{
    components::{
        Card, EmptyState, ErrorAlert, FormGroup, LoadingText, Modal, PaginationBar,
    },
    state::{fmt_datetime, AppState},
};
use dioxus::prelude::*;
use remux_sdks::remux::{ActivityLogEntry, GetActivityLog};

const PAGE_SIZE: i64 = 25;

/// The server's type of every playback entry contains this.
const PLAYBACK: &str = "Playback";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    All,
    Playback,
    Admin,
}

/// What a playback entry's overview says, one "Label: value" per line.
#[derive(Debug, Default, PartialEq, Eq)]
struct PlaybackDetails {
    client: Option<String>,
    ip: Option<String>,
    play_method: Option<String>,
    source: Option<String>,
    position: Option<String>,
}

impl PlaybackDetails {
    fn parse(overview: &str) -> Self {
        let mut details = Self::default();
        let mut in_source = false;
        for line in overview.lines() {
            let (label, value) = line
                .split_once(": ")
                .unwrap_or(("", line));
            let field = match label {
                "Client" => &mut details.client,
                "IP" => &mut details.ip,
                "Play method" => &mut details.play_method,
                "Source" => &mut details.source,
                "Position" => &mut details.position,
                // A source's name can have several lines.
                _ => {
                    if let Some(source) = details
                        .source
                        .as_mut()
                        .filter(|_| {
                            in_source
                                && !line
                                    .trim()
                                    .is_empty()
                        })
                    {
                        source.push_str(" · ");
                        source.push_str(line.trim());
                    }
                    continue;
                }
            };
            in_source = label == "Source";
            *field = Some(
                value
                    .trim()
                    .to_string(),
            );
        }
        details
    }
}

/// "DirectPlay" → "Direct Play".
fn play_method_label(method: &str) -> &str {
    match method {
        "DirectPlay" => "Direct Play",
        "DirectStream" => "Direct Stream",
        other => other,
    }
}

/// What happened, without the user, item and device that have a place of
/// their own in the row.
fn event_label(entry: &ActivityLogEntry) -> &str {
    match entry
        .type_
        .as_deref()
    {
        Some("VideoPlayback" | "AudioPlayback") => "Started playing",
        Some("VideoPlaybackStopped" | "AudioPlaybackStopped") => "Stopped playing",
        _ => entry
            .name
            .as_deref()
            .unwrap_or_default(),
    }
}

#[component]
pub fn ActivityPage(app_state: AppState) -> Element {
    let mut entries: Signal<Vec<ActivityLogEntry>> = use_signal(Vec::new);
    let mut total_count: Signal<i64> = use_signal(|| 0);
    let mut page: Signal<i64> = use_signal(|| 0);
    let mut loading = use_signal(|| true);
    let mut error = use_signal(|| Option::<String>::None);
    let mut search = use_signal(String::new);
    let mut kind = use_signal(|| Kind::All);
    let mut request_id = use_signal(|| 0_u64);
    let mut show_filters = use_signal(|| false);

    use_effect(move || {
        let kind = *kind.read();
        let request = GetActivityLog {
            start_index: Some(*page.read() * PAGE_SIZE),
            limit: Some(PAGE_SIZE),
            search_term: Some(
                search
                    .read()
                    .clone(),
            )
            .filter(|s| !s.is_empty()),
            type_: (kind == Kind::Playback).then(|| PLAYBACK.to_string()),
            exclude_type: (kind == Kind::Admin).then(|| PLAYBACK.to_string()),
        };
        // An answer to an earlier search can arrive after a later one.
        let id = *request_id.peek() + 1;
        request_id.set(id);
        let client = app_state.clone();
        spawn(async move {
            let result = client
                .execute(request)
                .await;
            if *request_id.peek() != id {
                return;
            }
            match result {
                Ok(result) => {
                    total_count.set(result.total_record_count);
                    entries.set(result.items);
                    error.set(None);
                }
                Err(e) => error.set(Some(format!("Failed to load activity log: {e}"))),
            }
            loading.set(false);
        });
    });

    let total = *total_count.read();
    let total_pages = (total + PAGE_SIZE - 1) / PAGE_SIZE;
    let is_filtered = !search
        .read()
        .is_empty()
        || *kind.read() != Kind::All;
    rsx! {
        Card {
            title: "Activity",
            tight: true,
            action: rsx! {
                div { class: "card-actions",
                    span { class: "card-count",
                        if is_filtered { "{total} found" } else { "{total} total" }
                    }
                    button {
                        class: if is_filtered { "btn btn-primary" } else { "btn btn-ghost" },
                        onclick: move |_| show_filters.set(true),
                        if is_filtered { "Filters ●" } else { "Filters" }
                    }
                }
            },
            if *loading.read() {
                LoadingText {}
            } else if let Some(err) = error.read().as_ref() {
                ErrorAlert { message: err.clone() }
            } else if entries.read().is_empty() {
                EmptyState { message: if is_filtered { "No activity matches your filters" } else { "No activity recorded yet" } }
            } else {
                div { class: "list-table-wrap",
                    table { class: "list-table",
                        thead {
                            tr {
                                for label in ["Date", "User", "Activity", "Title", "Source", "Play method", "Position", "Device", "App", "IP"] {
                                    th { key: "{label}", "{label}" }
                                }
                            }
                        }
                        tbody {
                            for entry in entries.read().iter() {
                                ActivityRow { key: "{entry.id.as_deref().unwrap_or_default()}", entry: entry.clone() }
                            }
                        }
                    }
                }
                PaginationBar { page, total_pages }
            }
        }

        if *show_filters.read() {
            Modal { on_close: move |_| show_filters.set(false),
                div { class: "modal-header", span { class: "modal-title", "Filters" } }
                div { class: "modal-body",
                    FormGroup { label: "Search",
                        input {
                            r#type: "text",
                            class: "form-input",
                            placeholder: "User, title, source, app, device or IP…",
                            value: "{search.read()}",
                            oninput: move |evt| {
                                search.set(evt.value());
                                page.set(0);
                            },
                            onkeydown: move |evt| {
                                if evt.key() == Key::Enter {
                                    show_filters.set(false);
                                }
                            },
                        }
                    }
                    FormGroup { label: "Activity",
                        select {
                            class: "form-input",
                            onchange: move |evt| {
                                kind.set(match evt.value().as_str() {
                                    "playback" => Kind::Playback,
                                    "admin" => Kind::Admin,
                                    _ => Kind::All,
                                });
                                page.set(0);
                            },
                            option { value: "all", selected: *kind.read() == Kind::All, "All" }
                            option { value: "playback", selected: *kind.read() == Kind::Playback, "Playback" }
                            option { value: "admin", selected: *kind.read() == Kind::Admin, "Admin" }
                        }
                    }
                }
                div { class: "modal-footer",
                    button {
                        class: "btn btn-ghost",
                        onclick: move |_| {
                            search.set(String::new());
                            kind.set(Kind::All);
                            page.set(0);
                        },
                        "Reset"
                    }
                    button {
                        class: "btn btn-primary",
                        onclick: move |_| show_filters.set(false),
                        "Done"
                    }
                }
            }
        }
    }
}

#[component]
fn ActivityRow(entry: ActivityLogEntry) -> Element {
    let remux = entry
        .remux
        .clone()
        .unwrap_or_default();
    let details = PlaybackDetails::parse(
        entry
            .overview
            .as_deref()
            .unwrap_or_default(),
    );
    let event = event_label(&entry);
    let user = remux
        .user_name
        .unwrap_or_default();
    let device = remux
        .device_name
        .unwrap_or_default();
    let is_revoke = entry
        .type_
        .as_deref()
        .is_some_and(|t| t.contains("revoked"));
    let title = remux
        .item_name
        .or(remux.target_user_name)
        .unwrap_or_default();
    let source = details
        .source
        .unwrap_or_default();
    let play_method = details
        .play_method
        .unwrap_or_default();
    let position = details
        .position
        .unwrap_or_default();
    let client = details
        .client
        .unwrap_or_default();
    let ip = details
        .ip
        .unwrap_or_default();
    rsx! {
        tr {
            td {
                if let Some(date) = entry.date { "{fmt_datetime(date)}" }
            }
            td { "{user}" }
            td { class: if is_revoke { "activity-revoke" } else { "" }, "{event}" }
            td { "{title}" }
            td { class: "list-table-long", "{source}" }
            td { "{play_method_label(&play_method)}" }
            td { "{position}" }
            td { "{device}" }
            td { "{client}" }
            td { "{ip}" }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_details_of_a_playback_entry() {
        let text = |v: &str| Some(v.to_string());
        assert_eq!(
            PlaybackDetails::parse(
                "Client: Wholphin\nIP: 10.0.0.7\nPlay method: DirectPlay\n\
                 Source: Dune: Part Two\n2160p\n\nWEB-DL\nPosition: 1:02:03"
            ),
            PlaybackDetails {
                client: text("Wholphin"),
                ip: text("10.0.0.7"),
                play_method: text("DirectPlay"),
                source: text("Dune: Part Two · 2160p · WEB-DL"),
                position: text("1:02:03"),
            }
        );
        // Entries from before the IP was logged, and admin entries.
        assert_eq!(
            PlaybackDetails::parse("Client: Finamp"),
            PlaybackDetails {
                client: text("Finamp"),
                ..Default::default()
            }
        );
        assert_eq!(PlaybackDetails::parse(""), PlaybackDetails::default());
    }
}
