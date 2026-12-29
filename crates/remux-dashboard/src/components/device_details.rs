use crate::{
    components::{ErrorAlert, FormGroup, KvRow, Modal},
    state::{fmt_datetime, AppState},
};
use dioxus::prelude::*;
use remux_sdks::remux::{DeviceInfo, FourKSupport, PatchDevice, PatchDeviceRequest};

pub fn four_k_label(support: FourKSupport) -> &'static str {
    match support {
        FourKSupport::Auto => "Auto",
        FourKSupport::Supported => "Supports 4K",
        FourKSupport::Unsupported => "Does not support 4K",
    }
}

/// A device's details, with its 4K support to change.
#[component]
pub fn DeviceDetailsModal(
    app_state: AppState,
    device: DeviceInfo,
    on_close: EventHandler,
    on_saved: EventHandler<FourKSupport>,
) -> Element {
    let remux = device
        .remux
        .clone()
        .unwrap_or_default();
    let owner_id = remux.user_id;
    let mut four_k = use_signal(|| {
        remux
            .four_k
            .unwrap_or_default()
    });
    let mut error = use_signal(|| Option::<String>::None);
    let mut saving = use_signal(|| false);

    let device_id = device
        .id
        .clone()
        .unwrap_or_default();
    let app = [
        device
            .app_name
            .as_deref(),
        device
            .app_version
            .as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ");

    let id = device_id.clone();
    let save = move |_: Event<MouseData>| {
        let Some(user_id) = owner_id else {
            return;
        };
        let client = app_state.clone();
        let choice = *four_k.peek();
        let request = PatchDevice {
            id: id.clone(),
            user_id,
            patch: PatchDeviceRequest { four_k: choice },
        };
        saving.set(true);
        spawn(async move {
            let result = client
                .execute(request)
                .await;
            saving.set(false);
            match result {
                Ok(_) => on_saved.call(choice),
                Err(e) => error.set(Some(format!("Failed to save: {e}"))),
            }
        });
    };

    rsx! {
        Modal { on_close,
            div { class: "modal-header", span { class: "modal-title", "Device details" } }
            div { class: "modal-body device-details",
                div {
                    KvRow { label: "Name", value: device.name.clone().unwrap_or_default() }
                    KvRow { label: "App", value: app }
                    KvRow { label: "User", value: device.last_user_name.clone().unwrap_or_default() }
                    KvRow { label: "IP", value: remux.remote_end_point.clone().unwrap_or_default() }
                    KvRow { label: "First seen", value: device.date_created.map(fmt_datetime).unwrap_or_default() }
                    KvRow { label: "Last seen", value: device.date_last_activity.map(fmt_datetime).unwrap_or_default() }
                    KvRow { label: "Id", value: device_id }
                }
                FormGroup { label: "4K",
                    select {
                        class: "select-input",
                        value: "{four_k.read()}",
                        onchange: move |event: Event<FormData>| {
                            if let Ok(choice) = event.value().parse::<FourKSupport>() {
                                four_k.set(choice);
                            }
                        },
                        for choice in [FourKSupport::Auto, FourKSupport::Supported, FourKSupport::Unsupported] {
                            option { value: "{choice}", selected: *four_k.read() == choice, "{four_k_label(choice)}" }
                        }
                    }
                    match *four_k.read() {
                        FourKSupport::Supported => rsx! {
                            p { class: "field-hint device-4k-on", "4K versions can come first on this device." }
                        },
                        FourKSupport::Unsupported => rsx! {
                            p { class: "field-hint", "Smaller versions come first on this device, and 4K playback won't change that." }
                        },
                        FourKSupport::Auto => rsx! {
                            p { class: "field-hint",
                                "Smaller versions come first until Remux knows this device can play 4K. It learns that after 10 minutes of actual 4K playback without video transcoding; paused time and skips do not count."
                            }
                        },
                    }
                    p { class: "field-hint", "If the app itself reports whether it can play 4K, that decides." }
                }
                if let Some(err) = error.read().as_ref() {
                    ErrorAlert { message: err.clone() }
                }
            }
            div { class: "modal-footer",
                button { class: "btn btn-ghost", onclick: move |_| on_close.call(()), "Cancel" }
                button {
                    class: "btn btn-primary",
                    disabled: *saving.read() || owner_id.is_none(),
                    onclick: save,
                    if *saving.read() { "Saving…" } else { "Save" }
                }
            }
        }
    }
}
