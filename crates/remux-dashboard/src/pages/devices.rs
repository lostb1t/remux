use crate::{
    components::{
        four_k_label, Card, ConfirmDialog, DeviceDetailsModal, EmptyState, ErrorAlert,
        FormGroup, LoadingText, Modal, PaginationBar,
    },
    state::{fmt_datetime, AppState},
};
use dioxus::prelude::*;
use remux_sdks::remux::{
    DeviceInfo, DeviceRef, FourKSupport, GetDevices, PatchDevices, PatchDevicesRequest,
    RevokeDevices, RevokeDevicesRequest,
};
use std::{cmp::Ordering, collections::HashSet, net::IpAddr};

const PAGE_SIZE: usize = 25;

const FOUR_K_CHOICES: [FourKSupport; 3] = [
    FourKSupport::Auto,
    FourKSupport::Supported,
    FourKSupport::Unsupported,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Column {
    Name,
    User,
    App,
    Version,
    Ip,
    FirstSeen,
    LastSeen,
    FourK,
}

impl Column {
    const ALL: [Self; 8] = [
        Self::Name,
        Self::User,
        Self::App,
        Self::Version,
        Self::Ip,
        Self::FirstSeen,
        Self::LastSeen,
        Self::FourK,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Name => "Device",
            Self::User => "User",
            Self::App => "App",
            Self::Version => "Version",
            Self::Ip => "IP",
            Self::FirstSeen => "First seen",
            Self::LastSeen => "Last seen",
            Self::FourK => "4K",
        }
    }

    /// Whether the device has nothing to show in this column.
    fn is_blank(self, device: &DeviceInfo) -> bool {
        let blank = |v: &Option<String>| {
            v.as_deref()
                .unwrap_or_default()
                .is_empty()
        };
        match self {
            Self::Name => blank(&device.name),
            Self::User => blank(&device.last_user_name),
            Self::App => blank(&device.app_name),
            Self::Version => blank(&device.app_version),
            Self::Ip => ip_of(device).is_empty(),
            Self::FirstSeen => device
                .date_created
                .is_none(),
            Self::LastSeen => device
                .date_last_activity
                .is_none(),
            Self::FourK => false,
        }
    }

    fn compare(self, a: &DeviceInfo, b: &DeviceInfo) -> Ordering {
        let text = |v: &Option<String>| {
            v.as_deref()
                .unwrap_or_default()
                .to_lowercase()
        };
        match self {
            Self::Name => text(&a.name).cmp(&text(&b.name)),
            Self::User => text(&a.last_user_name).cmp(&text(&b.last_user_name)),
            Self::App => text(&a.app_name).cmp(&text(&b.app_name)),
            Self::Version => text(&a.app_version).cmp(&text(&b.app_version)),
            Self::Ip => {
                let key = |d| {
                    let ip = ip_of(d);
                    (
                        ip.parse::<IpAddr>()
                            .ok(),
                        ip,
                    )
                };
                key(a).cmp(&key(b))
            }
            Self::FirstSeen => a
                .date_created
                .cmp(&b.date_created),
            Self::LastSeen => a
                .date_last_activity
                .cmp(&b.date_last_activity),
            Self::FourK => (four_k_of(a) as u8).cmp(&(four_k_of(b) as u8)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sort {
    column: Column,
    descending: bool,
}

impl Sort {
    /// Clicking the sorted column turns it around. Dates start with the newest.
    fn click(self, column: Column) -> Self {
        Self {
            column,
            descending: if self.column == column {
                !self.descending
            } else {
                matches!(column, Column::FirstSeen | Column::LastSeen)
            },
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Filter {
    search: String,
    user: Option<String>,
    app: Option<String>,
    four_k: Option<FourKSupport>,
}

impl Filter {
    fn matches(&self, device: &DeviceInfo) -> bool {
        let search = self
            .search
            .trim()
            .to_lowercase();
        let found = [
            device
                .name
                .as_deref(),
            device
                .last_user_name
                .as_deref(),
            device
                .app_name
                .as_deref(),
            Some(ip_of(device)),
        ]
        .into_iter()
        .flatten()
        .any(|field| {
            field
                .to_lowercase()
                .contains(&search)
        });
        found
            && (self
                .user
                .is_none()
                || self.user == device.last_user_name)
            && (self
                .app
                .is_none()
                || self.app == device.app_name)
            && self
                .four_k
                .is_none_or(|f| f == four_k_of(device))
    }
}

fn visible_devices(
    devices: &[DeviceInfo],
    filter: &Filter,
    sort: Sort,
) -> Vec<DeviceInfo> {
    let mut visible: Vec<_> = devices
        .iter()
        .filter(|d| filter.matches(d))
        .cloned()
        .collect();
    visible.sort_by(|a, b| {
        let order = sort
            .column
            .compare(a, b);
        // Devices without a value come last in either order.
        sort.column
            .is_blank(a)
            .cmp(
                &sort
                    .column
                    .is_blank(b),
            )
            .then(if sort.descending {
                order.reverse()
            } else {
                order
            })
    });
    visible
}

fn ip_of(device: &DeviceInfo) -> &str {
    device
        .remux
        .as_ref()
        .and_then(|r| {
            r.remote_end_point
                .as_deref()
        })
        .unwrap_or_default()
}

fn four_k_of(device: &DeviceInfo) -> FourKSupport {
    device
        .remux
        .as_ref()
        .and_then(|r| r.four_k)
        .unwrap_or_default()
}

fn is_own_session(device: &DeviceInfo) -> bool {
    device
        .remux
        .as_ref()
        .and_then(|r| r.is_current_session)
        .unwrap_or(false)
}

fn device_ref(device: &DeviceInfo) -> Option<DeviceRef> {
    Some(DeviceRef {
        id: device
            .id
            .clone()?,
        user_id: device
            .remux
            .as_ref()?
            .user_id?,
    })
}

/// The values a filter can take, each once and in order.
fn options(
    devices: &[DeviceInfo],
    field: fn(&DeviceInfo) -> &Option<String>,
) -> Vec<String> {
    let mut values: Vec<String> = devices
        .iter()
        .filter_map(|d| field(d).clone())
        .filter(|v| !v.is_empty())
        .collect();
    values.sort_by_key(|v| v.to_lowercase());
    values.dedup();
    values
}

fn revoke_message(devices: &[DeviceInfo]) -> String {
    match devices {
        [device] => format!(
            "Revoke {} of {}? It will be signed out immediately.",
            device
                .name
                .as_deref()
                .unwrap_or("this device"),
            device
                .last_user_name
                .as_deref()
                .unwrap_or("an unknown user"),
        ),
        _ => format!(
            "Revoke {} devices? They will be signed out immediately.",
            devices.len()
        ),
    }
}

#[component]
pub fn DevicesPage(app_state: AppState) -> Element {
    let mut devices: Signal<Vec<DeviceInfo>> = use_signal(Vec::new);
    let mut loading = use_signal(|| true);
    let mut error = use_signal(|| Option::<String>::None);
    let mut refresh = use_signal(|| 0_u32);
    let mut filter = use_signal(Filter::default);
    let mut sort = use_signal(|| Sort {
        column: Column::LastSeen,
        descending: true,
    });
    let mut page: Signal<i64> = use_signal(|| 0);
    let mut selected: Signal<HashSet<DeviceRef>> = use_signal(HashSet::new);
    let mut details: Signal<Option<DeviceInfo>> = use_signal(|| None);
    let mut revoking: Signal<Vec<DeviceInfo>> = use_signal(Vec::new);
    let mut busy = use_signal(|| false);
    let mut show_filters = use_signal(|| false);

    let client = app_state.clone();
    use_effect(move || {
        let _refresh = *refresh.read();
        let client = client.clone();
        spawn(async move {
            match client
                .execute(GetDevices::default())
                .await
            {
                Ok(result) => devices.set(result.items),
                Err(e) => error.set(Some(format!("Failed to load devices: {e}"))),
            }
            loading.set(false);
        });
    });

    let visible = use_memo(move || {
        visible_devices(&devices.read(), &filter.read(), *sort.read())
    });

    // What is selected is always in view of the filter, so an action never
    // reaches a device that isn't listed.
    let mut change_filter = move |change: &dyn Fn(&mut Filter)| {
        filter.with_mut(|f| change(f));
        selected
            .write()
            .clear();
        page.set(0);
    };

    let client = app_state.clone();
    let revoke = move |_| {
        let targets = revoking
            .peek()
            .iter()
            .filter_map(device_ref)
            .collect();
        revoking.set(Vec::new());
        let client = client.clone();
        busy.set(true);
        spawn(async move {
            match client
                .execute(RevokeDevices(RevokeDevicesRequest { devices: targets }))
                .await
            {
                Ok(_) => {
                    error.set(None);
                    selected
                        .write()
                        .clear();
                }
                Err(e) => error.set(Some(format!("Failed to revoke: {e}"))),
            }
            busy.set(false);
            refresh += 1;
        });
    };

    let client = app_state.clone();
    let mut set_four_k = move |four_k: FourKSupport| {
        let targets = selected
            .peek()
            .iter()
            .cloned()
            .collect();
        let client = client.clone();
        busy.set(true);
        spawn(async move {
            match client
                .execute(PatchDevices(PatchDevicesRequest {
                    devices: targets,
                    four_k,
                }))
                .await
            {
                Ok(_) => {
                    error.set(None);
                    selected
                        .write()
                        .clear();
                }
                Err(e) => error.set(Some(format!("Failed to set 4K: {e}"))),
            }
            busy.set(false);
            refresh += 1;
        });
    };

    let rows = visible.read();
    let total_pages = rows
        .len()
        .div_ceil(PAGE_SIZE) as i64;
    // The last page can disappear when its devices are revoked.
    let page_v = (*page.read()).min((total_pages - 1).max(0));
    if page_v != *page.peek() {
        page.set(page_v);
    }
    let page_rows: Vec<DeviceInfo> = rows
        .iter()
        .skip(page_v as usize * PAGE_SIZE)
        .take(PAGE_SIZE)
        .cloned()
        .collect();
    let selected_count = selected
        .read()
        .len();
    let revocable: Vec<DeviceInfo> = rows
        .iter()
        .filter(|d| {
            !is_own_session(d)
                && device_ref(d).is_some_and(|r| {
                    selected
                        .read()
                        .contains(&r)
                })
        })
        .cloned()
        .collect();
    let all_selected = selected_count > 0 && selected_count == rows.len();
    let current = filter
        .read()
        .clone();
    let is_filtered = current != Filter::default();
    let users = options(&devices.read(), |d| &d.last_user_name);
    let apps = options(&devices.read(), |d| &d.app_name);
    let total = devices
        .read()
        .len();
    let shown = rows.len();

    rsx! {
        Card {
            title: "Devices",
            tight: true,
            action: rsx! {
                div { class: "card-actions",
                    if selected_count > 0 {
                        span { class: "card-count", "{selected_count} selected" }
                        select {
                            class: "select-input card-actions-select",
                            aria_label: "Set 4K support of the selected devices",
                            disabled: *busy.read(),
                            onchange: move |evt| {
                                if let Ok(choice) = evt.value().parse::<FourKSupport>() {
                                    set_four_k(choice);
                                }
                            },
                            option { value: "", selected: true, "Set 4K…" }
                            for choice in FOUR_K_CHOICES {
                                option { value: "{choice}", "{four_k_label(choice)}" }
                            }
                        }
                        button {
                            class: "btn btn-danger",
                            disabled: *busy.read() || revocable.is_empty(),
                            onclick: move |_| revoking.set(revocable.clone()),
                            "Revoke"
                        }
                        button {
                            class: "btn btn-ghost",
                            onclick: move |_| selected.write().clear(),
                            "Cancel"
                        }
                    } else {
                        span { class: "card-count",
                            if is_filtered { "{shown} of {total}" } else { "{total} total" }
                        }
                        button {
                            class: if is_filtered { "btn btn-primary" } else { "btn btn-ghost" },
                            onclick: move |_| show_filters.set(true),
                            if is_filtered { "Filters ●" } else { "Filters" }
                        }
                    }
                }
            },
            if let Some(err) = error.read().as_ref() {
                ErrorAlert { message: err.clone() }
            }
            if *loading.read() {
                LoadingText {}
            } else if rows.is_empty() {
                EmptyState { message: if is_filtered { "No devices match your filters" } else { "No devices found" } }
            } else {
                div { class: "list-table-wrap",
                    table { class: "list-table",
                        thead {
                            tr {
                                th {
                                    input {
                                        r#type: "checkbox",
                                        aria_label: "Select all {shown} devices",
                                        title: "Select all {shown} devices",
                                        checked: all_selected,
                                        onchange: move |_| {
                                            let next = if all_selected {
                                                HashSet::new()
                                            } else {
                                                visible.peek().iter().filter_map(device_ref).collect()
                                            };
                                            selected.set(next);
                                        },
                                    }
                                }
                                for column in Column::ALL {
                                    {
                                        let Sort { column: sorted, descending } = *sort.read();
                                        let (aria, arrow) = match (sorted == column, descending) {
                                            (false, _) => ("none", ""),
                                            (true, true) => ("descending", "↓"),
                                            (true, false) => ("ascending", "↑"),
                                        };
                                        rsx! {
                                            th { key: "{column.label()}", aria_sort: aria,
                                                button {
                                                    class: "sort-button",
                                                    onclick: move |_| {
                                                        let next = sort.peek().click(column);
                                                        sort.set(next);
                                                        page.set(0);
                                                    },
                                                    "{column.label()}"
                                                    span { class: "sort-arrow", "{arrow}" }
                                                }
                                            }
                                        }
                                    }
                                }
                                th {}
                            }
                        }
                        tbody {
                            for device in page_rows {
                                DeviceRow {
                                    key: "{device.id.as_deref().unwrap_or_default()}-{device.last_user_id:?}",
                                    selected: device_ref(&device).is_some_and(|r| selected.read().contains(&r)),
                                    device: device.clone(),
                                    on_select: {
                                        let target = device_ref(&device);
                                        move |on: bool| {
                                            if let Some(target) = target.clone() {
                                                if on {
                                                    selected.write().insert(target);
                                                } else {
                                                    selected.write().remove(&target);
                                                }
                                            }
                                        }
                                    },
                                    on_details: {
                                        let device = device.clone();
                                        move |_| details.set(Some(device.clone()))
                                    },
                                    on_revoke: move |_| revoking.set(vec![device.clone()]),
                                }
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
                            placeholder: "Name, user, app or IP…",
                            value: "{current.search}",
                            oninput: move |evt| change_filter(&|f| f.search = evt.value()),
                            onkeydown: move |evt| {
                                if evt.key() == Key::Enter {
                                    show_filters.set(false);
                                }
                            },
                        }
                    }
                    FormGroup { label: "User",
                        select {
                            class: "form-input",
                            onchange: move |evt| {
                                let user = Some(evt.value()).filter(|v| !v.is_empty());
                                change_filter(&|f| f.user = user.clone());
                            },
                            option { value: "", selected: current.user.is_none(), "All users" }
                            for user in users {
                                option { key: "{user}", value: "{user}", selected: current.user.as_ref() == Some(&user), "{user}" }
                            }
                        }
                    }
                    FormGroup { label: "App",
                        select {
                            class: "form-input",
                            onchange: move |evt| {
                                let app = Some(evt.value()).filter(|v| !v.is_empty());
                                change_filter(&|f| f.app = app.clone());
                            },
                            option { value: "", selected: current.app.is_none(), "All apps" }
                            for app in apps {
                                option { key: "{app}", value: "{app}", selected: current.app.as_ref() == Some(&app), "{app}" }
                            }
                        }
                    }
                    FormGroup { label: "4K",
                        select {
                            class: "form-input",
                            onchange: move |evt| {
                                let four_k = evt.value().parse::<FourKSupport>().ok();
                                change_filter(&|f| f.four_k = four_k);
                            },
                            option { value: "", selected: current.four_k.is_none(), "All" }
                            for choice in FOUR_K_CHOICES {
                                option { value: "{choice}", selected: current.four_k == Some(choice), "{four_k_label(choice)}" }
                            }
                        }
                    }
                }
                div { class: "modal-footer",
                    button {
                        class: "btn btn-ghost",
                        onclick: move |_| change_filter(&|f| *f = Filter::default()),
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

        if let Some(device) = details.read().clone() {
            DeviceDetailsModal {
                app_state: app_state.clone(),
                device,
                on_close: move |_| details.set(None),
                on_saved: move |_| {
                    details.set(None);
                    refresh += 1;
                },
            }
        }

        if !revoking.read().is_empty() {
            ConfirmDialog {
                message: revoke_message(&revoking.read()),
                on_confirm: revoke,
                on_cancel: move |_| revoking.set(Vec::new()),
            }
        }
    }
}

#[component]
fn DeviceRow(
    device: DeviceInfo,
    selected: bool,
    on_select: EventHandler<bool>,
    on_details: EventHandler,
    on_revoke: EventHandler,
) -> Element {
    let name = device
        .name
        .clone()
        .unwrap_or_else(|| "Unknown device".to_string());
    let is_self = is_own_session(&device);
    let four_k = four_k_of(&device);
    rsx! {
        tr { class: if selected { "selected" } else { "" },
            td {
                input {
                    r#type: "checkbox",
                    aria_label: "Select {name}",
                    checked: selected,
                    onchange: move |evt| on_select.call(evt.checked()),
                }
            }
            td {
                span { class: "session-name", "{name}" }
                if is_self {
                    span { class: "user-badge user-badge-self", "This session" }
                }
            }
            td { "{device.last_user_name.as_deref().unwrap_or_default()}" }
            td { "{device.app_name.as_deref().unwrap_or_default()}" }
            td { "{device.app_version.as_deref().unwrap_or_default()}" }
            td { "{ip_of(&device)}" }
            td {
                if let Some(t) = device.date_created { "{fmt_datetime(t)}" }
            }
            td {
                if let Some(t) = device.date_last_activity { "{fmt_datetime(t)}" }
            }
            td {
                match four_k {
                    FourKSupport::Auto => "Auto",
                    FourKSupport::Supported => "Yes",
                    FourKSupport::Unsupported => "No",
                }
            }
            td { class: "list-table-actions",
                button {
                    class: "btn btn-ghost btn-device-details",
                    onclick: move |_| on_details.call(()),
                    "Details"
                }
                button {
                    class: "btn-device-revoke",
                    disabled: is_self,
                    onclick: move |_| on_revoke.call(()),
                    "Revoke"
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use remux_sdks::remux::DeviceInfoRemux;

    fn device(
        name: &str,
        user: &str,
        app: &str,
        ip: &str,
        last_seen: &str,
        four_k: FourKSupport,
    ) -> DeviceInfo {
        DeviceInfo {
            name: Some(name.into()),
            last_user_name: Some(user.into()),
            app_name: Some(app.into()),
            date_last_activity: last_seen
                .parse()
                .ok(),
            remux: Some(DeviceInfoRemux {
                remote_end_point: Some(ip.into()),
                four_k: Some(four_k),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn devices() -> Vec<DeviceInfo> {
        use FourKSupport::*;
        vec![
            device(
                "tv",
                "Bob",
                "Wholphin",
                "10.0.0.10",
                "2026-12-01T10:00:00Z",
                Supported,
            ),
            device(
                "Phone",
                "alice",
                "Swiftfin",
                "10.0.0.9",
                "2026-12-03T10:00:00Z",
                Auto,
            ),
            device(
                "Laptop",
                "Bob",
                "Jellyfin Web",
                "203.0.113.4",
                "2026-12-02T10:00:00Z",
                Unsupported,
            ),
        ]
    }

    fn names(filter: Filter, column: Column, descending: bool) -> Vec<String> {
        visible_devices(&devices(), &filter, Sort { column, descending })
            .into_iter()
            .filter_map(|d| d.name)
            .collect()
    }

    #[test]
    fn sorts_by_every_kind_of_column() {
        let all = Filter::default;
        assert_eq!(
            names(all(), Column::LastSeen, true),
            ["Phone", "Laptop", "tv"]
        );
        assert_eq!(names(all(), Column::Name, false), ["Laptop", "Phone", "tv"]);
        // By number, not by text: .9 comes before .10.
        assert_eq!(names(all(), Column::Ip, false), ["Phone", "tv", "Laptop"]);
        assert_eq!(
            names(all(), Column::FourK, false),
            ["Phone", "tv", "Laptop"]
        );
        // Equal users keep their order.
        assert_eq!(names(all(), Column::User, false), ["Phone", "tv", "Laptop"]);
    }

    #[test]
    fn devices_without_a_value_come_last() {
        let mut list = devices();
        list.insert(
            0,
            device("Old", "Bob", "Infuse", "", "", FourKSupport::Auto),
        );
        for column in [Column::Ip, Column::LastSeen] {
            for descending in [false, true] {
                let sorted = visible_devices(
                    &list,
                    &Filter::default(),
                    Sort { column, descending },
                );
                assert_eq!(
                    sorted[3]
                        .name
                        .as_deref(),
                    Some("Old"),
                    "{column:?} {descending}"
                );
            }
        }
    }

    #[test]
    fn filters_combine() {
        let by = |change: fn(&mut Filter)| {
            let mut filter = Filter::default();
            change(&mut filter);
            names(filter, Column::Name, false)
        };
        assert_eq!(by(|f| f.search = " 10.0.0 ".into()), ["Phone", "tv"]);
        assert_eq!(by(|f| f.search = "ALICE".into()), ["Phone"]);
        assert_eq!(by(|f| f.user = Some("Bob".into())), ["Laptop", "tv"]);
        assert_eq!(
            by(|f| {
                f.user = Some("Bob".into());
                f.four_k = Some(FourKSupport::Supported);
            }),
            ["tv"]
        );
        assert!(by(|f| {
            f.app = Some("Swiftfin".into());
            f.search = "tv".into();
        })
        .is_empty());
    }

    #[test]
    fn a_second_click_turns_the_order_around() {
        let sort = Sort {
            column: Column::Name,
            descending: false,
        };
        assert!(
            sort.click(Column::Name)
                .descending
        );
        assert!(
            sort.click(Column::LastSeen)
                .descending
        );
        assert!(
            !sort
                .click(Column::User)
                .descending
        );
    }

    #[test]
    fn filter_options_are_listed_once() {
        assert_eq!(options(&devices(), |d| &d.last_user_name), ["alice", "Bob"]);
    }
}
