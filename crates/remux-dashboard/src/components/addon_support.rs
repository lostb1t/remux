use crate::components::Modal;
use dioxus::prelude::*;

/// Name, whether it is supported, and what to know about it.
type Row = (&'static str, bool, &'static str);

const STREMIO_RESOURCES: &[Row] = &[
    (
        "catalog",
        true,
        "With skip, search and date (TV guide). Not genre.",
    ),
    ("meta", true, "Movies, series and their episodes."),
    ("stream", true, "See the stream fields below."),
    ("subtitles", true, "With videoHash, videoSize and filename."),
    ("player", true, "Off until switched on. Seeking isn't sent."),
    (
        "library",
        true,
        "Off until switched on. The library is the user's watchlist.",
    ),
    ("addon_catalog", false, ""),
];

const STREMIO_STREAM: &[Row] = &[
    ("url", true, ""),
    ("infoHash, fileIdx, sources", true, ""),
    (
        "ytId, externalUrl, nzbUrl",
        false,
        "A stream with only one of these is left out.",
    ),
    (
        "behaviorHints",
        true,
        "bingeGroup, filename, videoSize, videoHash, proxyHeaders and notWebReady.",
    ),
    ("behaviorHints.cached", true, "Not in Stremio's spec."),
    (
        "streamData",
        true,
        "From AIOStreams: service, cached, languages, indexer and size.",
    ),
];

const STREMIO_MANIFEST: &[Row] = &[
    (
        "types",
        true,
        "movie, series, tv, and an addon's own like anime.",
    ),
    ("idPrefixes", true, ""),
    (
        "behaviorHints.epgProvider",
        true,
        "For a TV guide. Not in Stremio's spec.",
    ),
    (
        "config, configurable",
        false,
        "Settings go in the addon's address.",
    ),
];

const ECLIPSE: &[Row] = &[
    ("search", true, "To find the song that is played."),
    ("stream", true, "url and quality."),
    ("isrc, resolve", false, ""),
    ("catalog, albums, artists, playlists", false, ""),
    ("settings, notifications", false, ""),
];

const ENDPOINTS_MANIFEST: &str = r#""remux": { "api": true }"#;
const ENDPOINTS_ADDRESS: &str =
    "/remux/addons/{manifest id}/{path}\n→ {addon address}/api/{path}";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Stremio,
    Eclipse,
    Endpoints,
}

impl Tab {
    const ALL: [Self; 3] = [Self::Stremio, Self::Eclipse, Self::Endpoints];

    fn label(self) -> &'static str {
        match self {
            Self::Stremio => "Stremio",
            Self::Eclipse => "Eclipse",
            Self::Endpoints => "Custom endpoints",
        }
    }
}

/// What Remux takes from the addon specs, for people who make or pick an addon.
#[component]
pub fn AddonSupportModal(on_close: EventHandler) -> Element {
    let mut tab = use_signal(|| Tab::Stremio);
    rsx! {
        Modal { on_close,
            div { class: "modal-header", span { class: "modal-title", "What's supported" } }
            div { class: "tab-group",
                for t in Tab::ALL {
                    button {
                        key: "{t.label()}",
                        r#type: "button",
                        class: if *tab.read() == t { "tab-btn active" } else { "tab-btn" },
                        onclick: move |_| tab.set(t),
                        "{t.label()}"
                    }
                }
            }
            div { class: "modal-body",
                match *tab.read() {
                    Tab::Stremio => rsx! {
                        SpecLink {
                            text: "Addons for movies, series and live TV.",
                            href: "https://github.com/Stremio/stremio-addon-sdk/blob/master/docs/protocol.md",
                        }
                        SupportList { title: "Resources", rows: STREMIO_RESOURCES }
                        SupportList { title: "Stream fields", rows: STREMIO_STREAM }
                        SupportList { title: "Manifest", rows: STREMIO_MANIFEST }
                    },
                    Tab::Eclipse => rsx! {
                        SpecLink {
                            text: "Addons for music.",
                            href: "https://eclipsemusic.app/docs",
                        }
                        SupportList { title: "Resources", rows: ECLIPSE }
                    },
                    Tab::Endpoints => rsx! {
                        p { class: "help-text",
                            "A Stremio or Eclipse addon can add its own endpoints to Remux. It says so in its manifest:"
                        }
                        pre { class: "code-block", "{ENDPOINTS_MANIFEST}" }
                        p { class: "help-text", "Remux then passes these requests on, once an admin has switched it on for the addon:" }
                        pre { class: "code-block", "{ENDPOINTS_ADDRESS}" }
                        p { class: "help-text",
                            b { "Signed in: " }
                            "the addon gets the user in userId and their sign-in in the Authorization header, which it can use to call Remux as that user."
                        }
                        p { class: "help-text",
                            b { "Not signed in: " }
                            "it gets neither. The addon decides what to do, for example answer 403."
                        }
                        p { class: "help-text",
                            b { "Keeping others out: " }
                            "anyone who can reach the addon directly can send any userId. Put a long, random part in its address, or make it reachable only for Remux."
                        }
                        p { class: "help-text",
                            b { "Limits: " }
                            "30 seconds and 10 MB. WebSockets aren't supported."
                        }
                    },
                }
            }
            div { class: "modal-footer",
                button {
                    r#type: "button",
                    class: "btn btn-primary",
                    onclick: move |_| on_close.call(()),
                    "Close"
                }
            }
        }
    }
}

#[component]
fn SpecLink(text: String, href: String) -> Element {
    rsx! {
        p { class: "help-text",
            "{text} "
            a { href: "{href}", target: "_blank", rel: "noopener noreferrer", "Read the spec" }
        }
    }
}

#[component]
fn SupportList(title: String, rows: &'static [Row]) -> Element {
    rsx! {
        div { class: "form-group",
            span { class: "form-label", "{title}" }
            for (name , supported , note) in rows.iter().copied() {
                div { key: "{name}", class: "support-row",
                    span {
                        class: if supported { "support-mark support-yes" } else { "support-mark" },
                        role: "img",
                        aria_label: if supported { "Supported" } else { "Not supported" },
                        if supported { "✓" } else { "✕" }
                    }
                    div {
                        code { "{name}" }
                        if !note.is_empty() {
                            div { class: "support-note", "{note}" }
                        }
                    }
                }
            }
        }
    }
}
