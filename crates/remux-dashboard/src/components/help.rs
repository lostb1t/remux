use crate::components::Modal;
use dioxus::prelude::*;
use dioxus_icons::lucide::Info;

/// A small button beside a label that opens its explanation, so that the text
/// doesn't take up room in the form. An empty line in `text` starts a new
/// paragraph.
#[component]
pub fn HelpButton(title: String, text: String) -> Element {
    let mut open = use_signal(|| false);
    rsx! {
        button {
            r#type: "button",
            class: "help-button",
            aria_label: "About {title}",
            title: "About {title}",
            onclick: move |_| open.set(true),
            Info { size: "14px", "aria-hidden": "true" }
        }
        if *open.read() {
            Modal { on_close: move |_| open.set(false),
                div { class: "modal-header", span { class: "modal-title", "{title}" } }
                div { class: "modal-body",
                    for (i , paragraph) in text.split("\n\n").enumerate() {
                        p { key: "{i}", class: "help-text",
                            for word in paragraph.split_whitespace() {
                                if word.starts_with("https://") || word.starts_with("http://") {
                                    {
                                        let url = word.trim_end_matches([',', '.']);
                                        let rest = &word[url.len()..];
                                        rsx! {
                                            a { href: "{url}", target: "_blank", rel: "noopener noreferrer", "{url}" }
                                            "{rest} "
                                        }
                                    }
                                } else {
                                    "{word} "
                                }
                            }
                        }
                    }
                }
                div { class: "modal-footer",
                    button {
                        r#type: "button",
                        class: "btn btn-primary",
                        onclick: move |_| open.set(false),
                        "Close"
                    }
                }
            }
        }
    }
}

/// A form label with a [`HelpButton`] when there is something to explain.
#[component]
pub fn HelpLabel(label: String, #[props(default)] help: Option<String>) -> Element {
    rsx! {
        div { class: "help-label",
            label { class: "form-label", "{label}" }
            if let Some(text) = help.filter(|t| !t.is_empty()) {
                HelpButton { title: label.clone(), text }
            }
        }
    }
}
