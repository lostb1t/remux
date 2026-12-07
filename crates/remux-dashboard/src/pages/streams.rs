use crate::{
    components::{
        DragAndDropList, EmptyState, FormGroup, LoadingText, Switch, ToggleRow,
    },
    state::AppState,
};
use dioxus::prelude::*;
use remux_sdks::remux::{
    common_audio_languages, format_bitrate_rule, format_size_rule, language_label,
    AddonDto, CreateStreamGroup, CreateStreamGroupRequest, DeleteStreamGroup,
    FilterMatchMode, GetStreamGroupPreview, GetSystemConfiguration, ListAddons,
    ListStreamGroups, NumericOp, ServerConfiguration, SetOp, StreamCodec, StreamFilter,
    StreamGroupDto, StreamGroupPreviewDto, StreamQuality, StreamResolution, StreamRule,
    UpdateStreamGroup, UpdateStreamGroupRequest, UpdateSystemConfiguration,
};
use uuid::Uuid;

#[component]
pub(crate) fn StreamRuleRow(
    idx: usize,
    rule: StreamRule,
    rules: Signal<Vec<StreamRule>>,
    addons: Signal<Vec<AddonDto>>,
) -> Element {
    let field_val = match &rule {
        StreamRule::Resolution { .. } => "resolution",
        StreamRule::Quality { .. } => "quality",
        StreamRule::Codec { .. } => "codec",
        StreamRule::Size { .. } => "size",
        StreamRule::AudioLanguage { .. } => "audio_language",
        StreamRule::Addon { .. } => "addon",
        StreamRule::SubtitleLanguage { .. } => "subtitle_language",
        StreamRule::Bitrate { .. } => "bitrate",
        StreamRule::Cached { .. } => "cached",
    };
    let is_size = field_val == "size";
    let is_numeric = is_size || field_val == "bitrate";
    let is_cached = field_val == "cached";
    let op_not_in = match &rule {
        StreamRule::Resolution { op, .. }
        | StreamRule::Quality { op, .. }
        | StreamRule::Codec { op, .. }
        | StreamRule::AudioLanguage { op, .. }
        | StreamRule::SubtitleLanguage { op, .. }
        | StreamRule::Addon { op, .. } => matches!(op, SetOp::NotIn),
        StreamRule::Size { .. }
        | StreamRule::Bitrate { .. }
        | StreamRule::Cached { .. } => false,
    };
    let size_op = match &rule {
        StreamRule::Size { op, .. } | StreamRule::Bitrate { op, .. } => Some(*op),
        _ => None,
    };
    let cached_value = matches!(&rule, StreamRule::Cached { value: true });

    rsx! {
        div { style: "display:flex;align-items:flex-start;gap:6px",
            // Field selector
            select {
                class: "select-input",
                style: "flex:1.2",
                value: "{field_val}",
                onchange: move |e| {
                    if let Some(r) = rules.write().get_mut(idx) {
                        *r = match e.value().as_str() {
                            "quality" => StreamRule::Quality { op: SetOp::In, values: vec![] },
                            "codec"  => StreamRule::Codec  { op: SetOp::In, values: vec![] },
                            "audio_language" => {
                                StreamRule::AudioLanguage { op: SetOp::In, values: vec![] }
                            }
                            "addon" => StreamRule::Addon { op: SetOp::In, values: vec![] },
                            "subtitle_language" => {
                                StreamRule::SubtitleLanguage { op: SetOp::In, values: vec![] }
                            }
                            "bitrate" => StreamRule::Bitrate { op: NumericOp::Gt, value: 0 },
                            "cached" => StreamRule::Cached { value: true },
                            "size"   => StreamRule::Size { op: NumericOp::Gt, value: 0 },
                            _        => StreamRule::Resolution { op: SetOp::In, values: vec![] },
                        };
                    }
                },
                option { value: "resolution", selected: field_val == "resolution", "Resolution" }
                option { value: "quality",     selected: field_val == "quality",     "Quality" }
                option { value: "codec",      selected: field_val == "codec",      "Codec" }
                option { value: "size",       selected: is_size,                   "Size" }
                option { value: "bitrate",    selected: field_val == "bitrate",    "Bitrate" }
                option { value: "audio_language", selected: field_val == "audio_language", "Audio Language" }
                option { value: "subtitle_language", selected: field_val == "subtitle_language", "Subtitle Language" }
                option { value: "cached",     selected: is_cached,                "Cached" }
                option { value: "addon", selected: field_val == "addon", "Addon" }
            }
            // Operator selector
            select {
                class: "select-input",
                style: "flex:1",
                onchange: move |e| {
                    if let Some(r) = rules.write().get_mut(idx) {
                        if is_numeric {
                            let new_op = match e.value().as_str() {
                                "lt"     => NumericOp::Lt,
                                "eq"     => NumericOp::Eq,
                                "not_eq" => NumericOp::NotEq,
                                _        => NumericOp::Gt,
                            };
                            match r.clone() {
                                StreamRule::Size { value, .. } => {
                                    *r = StreamRule::Size { op: new_op, value };
                                }
                                StreamRule::Bitrate { value, .. } => {
                                    *r = StreamRule::Bitrate { op: new_op, value };
                                }
                                _ => {}
                            }
                        } else if is_cached {
                            *r = StreamRule::Cached { value: e.value() == "true" };
                        } else {
                            let new_op = if e.value() == "not_in" { SetOp::NotIn } else { SetOp::In };
                            *r = match r.clone() {
                                StreamRule::Resolution { values, .. } => StreamRule::Resolution { op: new_op, values },
                                StreamRule::Quality { values, .. }     => StreamRule::Quality { op: new_op, values },
                                StreamRule::Codec { values, .. }      => StreamRule::Codec  { op: new_op, values },
                                StreamRule::AudioLanguage { values, .. } => StreamRule::AudioLanguage { op: new_op, values },
                                StreamRule::SubtitleLanguage { values, .. } => StreamRule::SubtitleLanguage { op: new_op, values },
                                StreamRule::Addon { values, .. } => StreamRule::Addon { op: new_op, values },
                                other @ (StreamRule::Size { .. }
                                | StreamRule::Bitrate { .. }
                                | StreamRule::Cached { .. }) => other,
                            };
                        }
                    }
                },
                if is_numeric {
                    option { value: "gt",     selected: size_op == Some(NumericOp::Gt),    ">" }
                    option { value: "lt",     selected: size_op == Some(NumericOp::Lt),    "<" }
                    option { value: "eq",     selected: size_op == Some(NumericOp::Eq),    "=" }
                    option { value: "not_eq", selected: size_op == Some(NumericOp::NotEq), "≠" }
                } else if is_cached {
                    option { value: "true",  selected: cached_value,  "Cached" }
                    option { value: "false", selected: !cached_value, "Not cached" }
                } else {
                    option { value: "in",     selected: !op_not_in, "In" }
                    option { value: "not_in", selected:  op_not_in, "Not in" }
                }
            }
            // Value checkboxes
            div { style: "flex:2;display:flex;flex-wrap:wrap;gap:6px;padding-top:2px",
                if is_size {
                    {
                        // Stored as bytes; the field shows GiB and converts on edit.
                        let gib = match &rule {
                            StreamRule::Size { value, .. } => *value as f64 / (1024.0 * 1024.0 * 1024.0),
                            _ => 0.0,
                        };
                        let gib_str = format!("{gib:.2}");
                        rsx! {
                            label { style: "display:flex;align-items:center;gap:4px;font-size:.82rem",
                                input {
                                    r#type: "number",
                                    class: "select-input",
                                    style: "width:90px",
                                    step: "0.01",
                                    min: "0",
                                    value: "{gib_str}",
                                    onchange: move |e| {
                                        let bytes = (e.value().parse::<f64>().unwrap_or(0.0)
                                            * 1024.0 * 1024.0 * 1024.0)
                                            .round() as i64;
                                        if let Some(r) = rules.write().get_mut(idx) {
                                            if let StreamRule::Size { op, .. } = r.clone() {
                                                *r = StreamRule::Size { op, value: bytes };
                                            }
                                        }
                                    },
                                }
                                "GiB"
                            }
                        }
                    }
                } else if field_val == "bitrate" {
                    {
                        // Stored as bits per second; the field shows Mbps.
                        let mbps = match &rule {
                            StreamRule::Bitrate { value, .. } => *value as f64 / 1_000_000.0,
                            _ => 0.0,
                        };
                        let mbps_str = format!("{mbps:.2}");
                        rsx! {
                            label { style: "display:flex;align-items:center;gap:4px;font-size:.82rem",
                                input {
                                    r#type: "number",
                                    class: "select-input",
                                    style: "width:90px",
                                    step: "0.1",
                                    min: "0",
                                    value: "{mbps_str}",
                                    onchange: move |e| {
                                        let bps = (e.value().parse::<f64>().unwrap_or(0.0)
                                            * 1_000_000.0)
                                            .round() as i64;
                                        if let Some(r) = rules.write().get_mut(idx) {
                                            if let StreamRule::Bitrate { op, .. } = r.clone() {
                                                *r = StreamRule::Bitrate { op, value: bps };
                                            }
                                        }
                                    },
                                }
                                "Mbps"
                            }
                        }
                    }
                } else if is_cached {
                    span { style: "font-size:.78rem;color:var(--text-muted)",
                        "Streams whose cache state is unknown are left out of the group."
                    }
                } else if field_val == "subtitle_language" {
                    div { style: "display:grid;grid-template-columns:1fr 1fr;gap:6px;width:100%",
                        for (code, name) in common_audio_languages() {
                            {
                                let code = code.to_string();
                                let checked = match &rule {
                                    StreamRule::SubtitleLanguage { values, .. } => values.contains(&code),
                                    _ => false,
                                };
                                rsx! {
                                    label { style: "display:flex;align-items:center;gap:3px;font-size:.82rem;cursor:pointer",
                                        Switch {
                                            checked,
                                            on_change: move |v| {
                                                if let Some(StreamRule::SubtitleLanguage { values, .. }) = rules.write().get_mut(idx) {
                                                    if v { if !values.contains(&code) { values.push(code.clone()); } }
                                                    else { values.retain(|c| c != &code); }
                                                }
                                            },
                                        }
                                        "{name}"
                                    }
                                }
                            }
                        }
                    }
                } else if field_val == "resolution" {
                    for res in StreamResolution::all() {
                        {
                            let res = res.clone();
                            let res_label = res.label().to_string();
                            let checked = match &rule { StreamRule::Resolution { values, .. } => values.contains(&res), _ => false };
                            rsx! {
                                label { style: "display:flex;align-items:center;gap:3px;font-size:.82rem;cursor:pointer",
                                    Switch {
                                        checked,
                                        on_change: move |v| {
                                            if let Some(StreamRule::Resolution { values, .. }) = rules.write().get_mut(idx) {
                                                if v { if !values.contains(&res) { values.push(res.clone()); } }
                                                else { values.retain(|r| r != &res); }
                                            }
                                        },
                                    }
                                    "{res_label}"
                                }
                            }
                        }
                    }
                } else if field_val == "quality" {
                    for src in StreamQuality::all() {
                        {
                            let src = src.clone();
                            let src_label = src.label().to_string();
                            let checked = match &rule { StreamRule::Quality { values, .. } => values.contains(&src), _ => false };
                            rsx! {
                                label { style: "display:flex;align-items:center;gap:3px;font-size:.82rem;cursor:pointer",
                                    Switch {
                                        checked,
                                        on_change: move |v| {
                                            if let Some(StreamRule::Quality { values, .. }) = rules.write().get_mut(idx) {
                                                if v { if !values.contains(&src) { values.push(src.clone()); } }
                                                else { values.retain(|s| s != &src); }
                                            }
                                        },
                                    }
                                    "{src_label}"
                                }
                            }
                        }
                    }
                } else if field_val == "audio_language" {
                    div { style: "display:grid;grid-template-columns:1fr 1fr;gap:6px;width:100%",
                        for (code, name) in common_audio_languages() {
                            {
                                let code = code.to_string();
                                let checked = match &rule {
                                    StreamRule::AudioLanguage { values, .. } => values.contains(&code),
                                    _ => false,
                                };
                                rsx! {
                                    label { style: "display:flex;align-items:center;gap:3px;font-size:.82rem;cursor:pointer",
                                        Switch {
                                            checked,
                                            on_change: move |v| {
                                                if let Some(StreamRule::AudioLanguage { values, .. }) = rules.write().get_mut(idx) {
                                                    if v { if !values.contains(&code) { values.push(code.clone()); } }
                                                    else { values.retain(|c| c != &code); }
                                                }
                                            },
                                        }
                                        "{name}"
                                    }
                                }
                            }
                        }
                    }
                } else if field_val == "addon" {
                    for addon in addons.read().iter() {
                        {
                            let addon_id = addon.id;
                            let addon_name = addon.name.clone();
                            let checked = match &rule { StreamRule::Addon { values, .. } => values.contains(&addon_id), _ => false };
                            rsx! {
                                label { style: "display:flex;align-items:center;gap:3px;font-size:.82rem;cursor:pointer",
                                    Switch {
                                        checked,
                                        on_change: move |v| {
                                            if let Some(StreamRule::Addon { values, .. }) = rules.write().get_mut(idx) {
                                                if v { if !values.contains(&addon_id) { values.push(addon_id); } }
                                                else { values.retain(|a| a != &addon_id); }
                                            }
                                        },
                                    }
                                    "{addon_name}"
                                }
                            }
                        }
                    }
                } else {
                    for codec in StreamCodec::all() {
                        {
                            let codec = codec.clone();
                            let codec_label = codec.label().to_string();
                            let checked = match &rule { StreamRule::Codec { values, .. } => values.contains(&codec), _ => false };
                            rsx! {
                                label { style: "display:flex;align-items:center;gap:3px;font-size:.82rem;cursor:pointer",
                                    Switch {
                                        checked,
                                        on_change: move |v| {
                                            if let Some(StreamRule::Codec { values, .. }) = rules.write().get_mut(idx) {
                                                if v { if !values.contains(&codec) { values.push(codec.clone()); } }
                                                else { values.retain(|c| c != &codec); }
                                            }
                                        },
                                    }
                                    "{codec_label}"
                                }
                            }
                        }
                    }
                }
            }
            // Remove button
            button {
                r#type: "button",
                class: "btn btn-ghost",
                style: "padding:4px 8px;color:var(--text-muted)",
                onclick: move |_| {
                    let mut r = rules.write();
                    if idx < r.len() { r.remove(idx); }
                },
                "✕"
            }
        }
    }
}

#[component]
pub(crate) fn StreamFilterEditor(
    match_mode: Signal<FilterMatchMode>,
    rules: Signal<Vec<StreamRule>>,
    addons: Signal<Vec<AddonDto>>,
) -> Element {
    let rule_count = rules
        .read()
        .len();
    rsx! {
        div {
            style: "background:var(--bg);border:1px solid var(--border);border-left:3px solid var(--warning);border-radius:8px;padding:12px 14px",
            div { style: "display:flex;align-items:center;justify-content:space-between;margin-bottom:8px",
                label { class: "field-label", style: "margin:0", "Stream Filters" }
                if rule_count > 1 {
                    div { style: "display:flex;align-items:center;gap:6px",
                        span { style: "font-size:.78rem;color:var(--text-muted)", "Match:" }
                        button {
                            style: "font-size:.72rem;height:26px;padding:0 10px",
                            class: if *match_mode.read() == FilterMatchMode::All { "btn btn-primary" } else { "btn btn-ghost" },
                            onclick: move |_| match_mode.set(FilterMatchMode::All),
                            "All (AND)"
                        }
                        button {
                            style: "font-size:.72rem;height:26px;padding:0 10px",
                            class: if *match_mode.read() == FilterMatchMode::Any { "btn btn-primary" } else { "btn btn-ghost" },
                            onclick: move |_| match_mode.set(FilterMatchMode::Any),
                            "Any (OR)"
                        }
                    }
                }
            }
            for (idx, rule) in rules.read().iter().enumerate() {
                StreamRuleRow { key: "{idx}", idx, rule: rule.clone(), rules, addons }
            }
            button {
                class: "btn btn-ghost",
                style: "margin-top:6px;font-size:.75rem;height:28px",
                onclick: move |_| {
                    rules.write().push(StreamRule::Resolution { op: SetOp::In, values: vec![] });
                },
                "+ Add Filter"
            }
        }
    }
}

#[component]
pub fn StreamGroupsCard(app_state: AppState) -> Element {
    let mut groups: Signal<Vec<StreamGroupDto>> = use_signal(Vec::new);
    let addons: Signal<Vec<AddonDto>> = use_signal(Vec::new);
    let mut groups_enabled = use_signal(|| true);
    let mut show_ungrouped = use_signal(|| true);
    let mut list_grouped = use_signal(|| false);
    let mut name_streams = use_signal(|| false);
    let mut entries_per_group = use_signal(|| 1u32);
    let mut auto_sort_groups = use_signal(|| false);
    let mut base_cfg: Signal<Option<ServerConfiguration>> = use_signal(|| None);
    let mut loading = use_signal(|| true);
    let mut error: Signal<Option<String>> = use_signal(|| None);
    let mut page_refresh = use_signal(|| 0_u32);

    // Create modal state
    let mut show_create = use_signal(|| false);
    let mut create_name = use_signal(String::new);
    let mut create_match: Signal<FilterMatchMode> = use_signal(|| FilterMatchMode::All);
    let mut create_rules: Signal<Vec<StreamRule>> = use_signal(Vec::new);
    let mut creating = use_signal(|| false);

    // Edit modal state
    let mut id_to_edit: Signal<Option<Uuid>> = use_signal(|| None);
    let mut edit_name = use_signal(String::new);
    let mut edit_match: Signal<FilterMatchMode> = use_signal(|| FilterMatchMode::All);
    let mut edit_rules: Signal<Vec<StreamRule>> = use_signal(Vec::new);
    let mut edit_priority = use_signal(|| 0_i64);
    let mut edit_enabled = use_signal(|| true);
    let mut edit_hidden = use_signal(|| false);
    let mut editing = use_signal(|| false);

    // Delete modal state
    let mut id_to_delete: Signal<Option<Uuid>> = use_signal(|| None);
    let mut deleting = use_signal(|| false);

    let mut saving_setting = use_signal(|| false);

    // Preview state
    let mut preview_imdb = use_signal(|| "tt0133093".to_string());
    let mut preview_data: Signal<Option<StreamGroupPreviewDto>> = use_signal(|| None);
    let mut preview_loading = use_signal(|| false);
    let mut preview_error: Signal<Option<String>> = use_signal(|| None);
    let mut preview_refresh = use_signal(|| 0_u32);

    let app_state_preview = app_state.clone();
    use_effect(move || {
        let imdb = preview_imdb
            .read()
            .clone();
        // depend on the following two signals; will re-trigger effect
        let _page_refresh = *page_refresh.read();
        let _preview_refresh = *preview_refresh.read();
        if imdb.is_empty() {
            return;
        }
        preview_loading.set(true);
        preview_data.set(None);
        preview_error.set(None);
        let client = app_state_preview.clone();
        spawn(async move {
            match client
                .execute(GetStreamGroupPreview { imdb_id: imdb })
                .await
            {
                Ok(data) => {
                    preview_data.set(Some(data));
                }
                Err(e) => {
                    preview_error.set(Some(format!("{e}")));
                }
            }
            preview_loading.set(false);
        });
    });

    let app_state_effect = app_state.clone();
    let mut addons_effect = addons;
    use_effect(move || {
        let _r = *page_refresh.read();
        loading.set(true);
        let client = app_state_effect.clone();
        spawn(async move {
            let groups_res = client
                .execute(ListStreamGroups)
                .await;
            let cfg_res = client
                .execute(GetSystemConfiguration)
                .await;
            if let Ok(a) = client
                .execute(ListAddons)
                .await
            {
                addons_effect.set(a);
            }
            match (groups_res, cfg_res) {
                (Ok(g), Ok(cfg)) => {
                    groups_enabled.set(
                        cfg.stream_groups_enabled
                            .unwrap_or(true),
                    );
                    show_ungrouped.set(
                        cfg.stream_groups_show_ungrouped
                            .unwrap_or(true),
                    );
                    list_grouped.set(
                        cfg.stream_groups_list_grouped
                            .unwrap_or(false),
                    );
                    name_streams.set(
                        cfg.stream_groups_name_streams
                            .unwrap_or(false),
                    );
                    entries_per_group.set(
                        cfg.stream_groups_entries_per_group
                            .unwrap_or(1),
                    );
                    auto_sort_groups.set(
                        cfg.stream_groups_auto_sort
                            .unwrap_or(false),
                    );
                    base_cfg.set(Some(cfg));
                    groups.set(g);
                    error.set(None);
                }
                (Err(e), _) | (_, Err(e)) => {
                    error.set(Some(format!("Failed to load: {e}")));
                }
            }
            loading.set(false);
        });
    });

    rsx! {
        // Settings card
        div { class: "card", style: "margin-bottom:16px",
            div { class: "card-header",
                span { class: "card-title", "Settings" }
            }
            div { class: "card-body",
                ToggleRow {
                    label: "Enable groups",
                    checked: *groups_enabled.read(),
                    disabled: *saving_setting.read(),
                    on_change: {
                        let client = app_state.clone();
                        move |v| {
                            groups_enabled.set(v);
                            let Some(cfg) = base_cfg.peek().clone() else { return };
                            let updated = ServerConfiguration {
                                stream_groups_enabled: Some(v),
                                ..cfg
                            };
                            base_cfg.set(Some(updated.clone()));
                            saving_setting.set(true);
                            let c = client.clone();
                            spawn(async move {
                                let _ = c.execute(UpdateSystemConfiguration { config: updated }).await;
                                saving_setting.set(false);
                            });
                        }
                    }
                }
                ToggleRow {
                    label: "Show ungrouped streams",
                    description: "Show streams that don't match any group as individual entries.",
                    checked: *show_ungrouped.read(),
                    disabled: *saving_setting.read(),
                    on_change: {
                        let client = app_state.clone();
                        move |v| {
                            show_ungrouped.set(v);
                            let Some(cfg) = base_cfg.peek().clone() else { return };
                            let updated = ServerConfiguration {
                                stream_groups_show_ungrouped: Some(v),
                                ..cfg
                            };
                            // Keep the snapshot current: the next toggle builds on it, and
                            // the save replaces the whole configuration.
                            base_cfg.set(Some(updated.clone()));
                            saving_setting.set(true);
                            let c = client.clone();
                            spawn(async move {
                                let _ = c.execute(UpdateSystemConfiguration { config: updated }).await;
                                saving_setting.set(false);
                            });
                        }
                    }
                }
                ToggleRow {
                    label: "List grouped streams too",
                    description: "Also list the streams a group stands in for, below the groups, so the groups act as shortcuts above the full list.",
                    checked: *list_grouped.read(),
                    disabled: *saving_setting.read(),
                    on_change: {
                        let client = app_state.clone();
                        move |v| {
                            list_grouped.set(v);
                            let Some(cfg) = base_cfg.peek().clone() else { return };
                            let updated = ServerConfiguration {
                                stream_groups_list_grouped: Some(v),
                                ..cfg
                            };
                            // Keep the snapshot current: the next toggle builds on it, and
                            // the save replaces the whole configuration.
                            base_cfg.set(Some(updated.clone()));
                            saving_setting.set(true);
                            let c = client.clone();
                            spawn(async move {
                                let _ = c.execute(UpdateSystemConfiguration { config: updated }).await;
                                saving_setting.set(false);
                            });
                        }
                    }
                }
                ToggleRow {
                    label: "Name group entries after their stream",
                    description: "Show the stream a group entry plays after the group's name, so the entry keeps the release details.",
                    checked: *name_streams.read(),
                    disabled: *saving_setting.read(),
                    on_change: {
                        let client = app_state.clone();
                        move |v| {
                            name_streams.set(v);
                            let Some(cfg) = base_cfg.peek().clone() else { return };
                            let updated = ServerConfiguration {
                                stream_groups_name_streams: Some(v),
                                ..cfg
                            };
                            // Keep the snapshot current: the next toggle builds on it, and
                            // the save replaces the whole configuration.
                            base_cfg.set(Some(updated.clone()));
                            saving_setting.set(true);
                            let c = client.clone();
                            spawn(async move {
                                let _ = c.execute(UpdateSystemConfiguration { config: updated }).await;
                                saving_setting.set(false);
                            });
                        }
                    }
                }
                div { class: "toggle-row",
                    div { class: "toggle-row-text",
                        span { class: "toggle-label", "Entries per group" }
                        span { class: "toggle-description",
                            "How many streams each group lists at the top: its first match, then the next ones, named like the group's entry."
                        }
                    }
                    input {
                        r#type: "number",
                        class: "select-input",
                        style: "width:70px",
                        min: "1",
                        step: "1",
                        value: "{entries_per_group}",
                        disabled: *saving_setting.read(),
                        onchange: {
                            let client = app_state.clone();
                            move |e: Event<FormData>| {
                                let v = e.value().parse::<u32>().unwrap_or(1).max(1);
                                entries_per_group.set(v);
                                let Some(cfg) = base_cfg.peek().clone() else { return };
                                let updated = ServerConfiguration {
                                    stream_groups_entries_per_group: Some(v),
                                    ..cfg
                                };
                                base_cfg.set(Some(updated.clone()));
                                saving_setting.set(true);
                                let c = client.clone();
                                spawn(async move {
                                    let _ = c.execute(UpdateSystemConfiguration { config: updated }).await;
                                    saving_setting.set(false);
                                });
                            }
                        },
                    }
                }
                ToggleRow {
                    label: "Sort groups automatically",
                    description: "Order the groups by their best stream for the viewing device, using the media source sort mode. Off keeps the order below.",
                    checked: *auto_sort_groups.read(),
                    disabled: *saving_setting.read(),
                    on_change: {
                        let client = app_state.clone();
                        move |v| {
                            auto_sort_groups.set(v);
                            let Some(cfg) = base_cfg.peek().clone() else { return };
                            let updated = ServerConfiguration {
                                stream_groups_auto_sort: Some(v),
                                ..cfg
                            };
                            // Keep the snapshot current: the next toggle builds on it, and
                            // the save replaces the whole configuration.
                            base_cfg.set(Some(updated.clone()));
                            saving_setting.set(true);
                            let c = client.clone();
                            spawn(async move {
                                let _ = c.execute(UpdateSystemConfiguration { config: updated }).await;
                                saving_setting.set(false);
                            });
                        }
                    }
                }
            }
        }

        // Groups card
        div { class: "card",
            div { class: "card-header",
                span { class: "card-title", "Stream Groups" }
                button {
                    class: "btn btn-primary",
                    style: "height:32px;font-size:.68rem",
                    onclick: move |_| {
                        create_name.set(String::new());
                        create_match.set(FilterMatchMode::All);
                        create_rules.set(vec![]);
                        show_create.set(true);
                    },
                    "+ New Group"
                }
            }
            div { class: "card-body tight",

                if *loading.read() {
                    LoadingText {}
                } else if let Some(err) = error.read().as_ref() {
                    span { class: "loading-text", style: "color:var(--error)", "{err}" }
                } else if groups.read().is_empty() {
                    EmptyState { message: "No stream groups — create one to consolidate similar streams." }
                } else {
                    {
                        let group_items = groups.read().clone();
                        let list_key = group_items
                            .iter()
                            .map(|group| group.id.to_string())
                            .collect::<Vec<_>>()
                            .join(":");
                        let items: Vec<Element> = group_items
                            .into_iter()
                            .map(|group| {
                                let gid = group.id;
                                let gid_del = group.id;
                                rsx! {
                                    div {
                                        class: "flex min-h-20 items-center",
                                        key: "{group.id}",
                                        div { class: "h-full flex-1 min-w-0 px-3 py-[10px]",
                                            div { style: "font-weight:500;font-size:.85rem", "{group.name}" }
                                            div { style: "font-size:.72rem;color:var(--text-muted);margin-top:3px;display:flex;flex-wrap:wrap;gap:4px",
                                                for rule in group.filter.rules.iter() {
                                                    {
                                                        let (label, is_excl, color_style) = match rule {
                                                            StreamRule::Resolution { op, values } => {
                                                                let lbl = values.iter().map(|v| v.label()).collect::<Vec<_>>().join("/");
                                                                (lbl, matches!(op, SetOp::NotIn), "background:var(--accent-subtle,rgba(99,102,241,.12));color:var(--accent,#6366f1);padding:1px 6px;border-radius:4px")
                                                            }
                                                            StreamRule::Quality { op, values } => {
                                                                let lbl = values.iter().map(|v| v.label()).collect::<Vec<_>>().join("/");
                                                                (lbl, matches!(op, SetOp::NotIn), "background:rgba(0,0,0,0.06);padding:1px 6px;border-radius:4px")
                                                            }
                                                            StreamRule::Codec { op, values } => {
                                                                let lbl = values.iter().map(|v| v.label()).collect::<Vec<_>>().join("/");
                                                                (lbl, matches!(op, SetOp::NotIn), "background:rgba(16,185,129,.12);color:rgb(5,150,105);padding:1px 6px;border-radius:4px")
                                                            }
                                                            StreamRule::AudioLanguage { op, values } => {
                                                                let lbl = values.iter().map(|c| language_label(c)).collect::<Vec<_>>().join("/");
                                                                (lbl, matches!(op, SetOp::NotIn), "background:rgba(245,158,11,.12);color:rgb(217,119,6);padding:1px 6px;border-radius:4px")
                                                            }
                                                            StreamRule::Size { op, value } => {
                                                                (format_size_rule(*op, *value), false, "background:rgba(245,158,11,.12);color:rgb(217,119,6);padding:1px 6px;border-radius:4px")
                                                            }
                                                            StreamRule::SubtitleLanguage { op, values } => {
                                                                let lbl = values.iter().map(|c| format!("{} subs", language_label(c))).collect::<Vec<_>>().join("/");
                                                                (lbl, matches!(op, SetOp::NotIn), "background:rgba(245,158,11,.12);color:rgb(217,119,6);padding:1px 6px;border-radius:4px")
                                                            }
                                                            StreamRule::Bitrate { op, value } => {
                                                                (format_bitrate_rule(*op, *value), false, "background:rgba(245,158,11,.12);color:rgb(217,119,6);padding:1px 6px;border-radius:4px")
                                                            }
                                                            StreamRule::Cached { value } => {
                                                                ((if *value { "Cached" } else { "Not cached" }).to_string(), false, "background:rgba(16,185,129,.12);color:rgb(5,150,105);padding:1px 6px;border-radius:4px")
                                                            }
                                                            StreamRule::Addon { op, values } => {
                                                                let known = addons.read();
                                                                let lbl = values
                                                                    .iter()
                                                                    .map(|id| known.iter().find(|a| a.id == *id).map(|a| a.name.clone()).unwrap_or_else(|| "Unknown".to_string()))
                                                                    .collect::<Vec<_>>()
                                                                    .join("/");
                                                                (lbl, matches!(op, SetOp::NotIn), "background:rgba(59,130,246,.12);color:rgb(37,99,235);padding:1px 6px;border-radius:4px")
                                                            }
                                                        };
                                                        let prefix = if is_excl { "NOT " } else { "" };
                                                        rsx! { span { style: "{color_style}", "{prefix}{label}" } }
                                                    }
                                                }
                                                if group.filter.rules.len() > 1 {
                                                    span { style: "color:var(--text-muted);font-style:italic",
                                                        {if group.filter.match_mode == FilterMatchMode::All { "AND" } else { "OR" }}
                                                    }
                                                }
                                                if !group.enabled {
                                                    span { style: "color:var(--error)", "disabled" }
                                                }
                                            }
                                        }
                                        div { class: "shrink-0 px-3 py-[10px] flex items-center gap-2",
                                            button {
                                                r#type: "button",
                                                draggable: "false",
                                                class: "btn btn-ghost",
                                                style: "height:30px;font-size:.68rem;padding:0 10px",
                                                onpointerdown: move |e| e.stop_propagation(),
                                                onmousedown: move |e| e.stop_propagation(),
                                                onmouseup: move |e| e.stop_propagation(),
                                                ondragstart: move |e| {
                                                    e.prevent_default();
                                                    e.stop_propagation();
                                                },
                                                onclick: move |e| {
                                                    e.stop_propagation();
                                                    edit_name.set(group.name.clone());
                                                    edit_match.set(group.filter.match_mode.clone());
                                                    edit_rules.set(group.filter.rules.clone());
                                                    edit_priority.set(group.priority);
                                                    edit_enabled.set(group.enabled);
                                                    edit_hidden.set(group.hidden);
                                                    id_to_edit.set(Some(gid));
                                                },
                                                "Edit"
                                            }
                                            button {
                                                r#type: "button",
                                                draggable: "false",
                                                class: "btn btn-ghost",
                                                style: "height:30px;font-size:.68rem;padding:0 10px;color:var(--error);border-color:var(--error)",
                                                onpointerdown: move |e| e.stop_propagation(),
                                                onmousedown: move |e| e.stop_propagation(),
                                                onmouseup: move |e| e.stop_propagation(),
                                                ondragstart: move |e| {
                                                    e.prevent_default();
                                                    e.stop_propagation();
                                                },
                                                onclick: move |e| {
                                                    e.stop_propagation();
                                                    id_to_delete.set(Some(gid_del));
                                                },
                                                "Delete"
                                            }
                                        }
                                    }
                                }
                            })
                            .collect();
                        let client = app_state.clone();

                        rsx! {
                            DragAndDropList {
                                key: "{list_key}",
                                items,
                                aria_label: "Stream groups",
                                on_reorder: move |new_order: Vec<String>| {
                                    let mut reordered_groups = groups.peek().clone();
                                    reordered_groups.sort_by_key(|group| {
                                        new_order.iter().position(|id| *id == group.id.to_string())
                                    });
                                    for (index, group) in reordered_groups.iter_mut().enumerate() {
                                        group.priority = index as i64 * 10;
                                    }
                                    let reorder_updates: Vec<(Uuid, UpdateStreamGroupRequest)> =
                                        reordered_groups
                                            .iter()
                                            .map(|group| {
                                                (
                                                    group.id,
                                                    UpdateStreamGroupRequest {
                                                        name: group.name.clone(),
                                                        filter: group.filter.clone(),
                                                        priority: group.priority,
                                                        enabled: group.enabled,
                                                        hidden: group.hidden,
                                                    },
                                                )
                                            })
                                            .collect();

                                    groups.set(reordered_groups);
                                    let client = client.clone();
                                    spawn(async move {
                                        for (id, payload) in reorder_updates {
                                            if let Err(e) = client
                                                .execute(UpdateStreamGroup { id, payload })
                                                .await
                                            {
                                                error.set(Some(format!(
                                                    "Failed to update stream group order: {e}"
                                                )));
                                                return;
                                            }
                                        }
                                        let value = *preview_refresh.peek() + 1;
                                        preview_refresh.set(value);
                                    });
                                },
                            }
                        }
                    }
                }
            }
        }

        // Preview card — only shown when at least one group is configured
        if !groups.read().is_empty() {
            div { class: "card", style: "margin-top:16px",
                div { class: "card-header",
                    span { class: "card-title", "Example output" }
                }
                div { class: "card-body",
                    div { class: "form-group", style: "margin-bottom:12px",
                        label { style: "font-size:.75rem;font-weight:500;display:block;margin-bottom:4px",
                            "IMDB ID"
                        }
                        input {
                            r#type: "text",
                            class: "input",
                            style: "width:180px",
                            value: "{preview_imdb}",
                            oninput: move |e| preview_imdb.set(e.value()),
                        }
                    }
                    if *preview_loading.read() {
                        div { style: "font-size:.8rem;color:var(--text-muted)", "Loading…" }
                    } else if let Some(ref err) = *preview_error.read() {
                        div { style: "font-size:.8rem;color:var(--error)", "{err}" }
                    } else if let Some(ref data) = *preview_data.read() {
                        div { style: "font-family:monospace;font-size:.78rem;line-height:1.6",
                            if data.groups.is_empty() && data.ungrouped.is_empty() {
                                div { style: "color:var(--text-muted)", "No streams returned for this IMDB ID." }
                            }
                            for group in &data.groups {
                                div { style: "margin-bottom:6px",
                                    div { style: "font-weight:600;display:flex;align-items:center;gap:6px",
                                        "▼ {group.name}"
                                        if group.hidden {
                                            span {
                                                style: "font-size:.68rem;padding:1px 5px;border-radius:3px;background:var(--bg-subtle,#333);color:var(--text-muted);font-family:sans-serif",
                                                "hidden"
                                            }
                                        }
                                    }
                                    for stream in &group.streams {
                                        div { style: "padding-left:16px;color:var(--text-muted)",
                                            "└ {stream}"
                                        }
                                    }
                                }
                            }
                            if !data.ungrouped.is_empty() {
                                div { style: "margin-top:4px",
                                    div { style: "font-weight:600", "─ Ungrouped" }
                                    for stream in &data.ungrouped {
                                        div { style: "padding-left:16px;color:var(--text-muted)",
                                            "└ {stream}"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Create modal
        if *show_create.read() {
            div { class: "modal-backdrop",
                div { class: "modal",
                    div { class: "modal-header",
                        span { class: "modal-title", "New Stream Group" }
                    }
                    div { class: "modal-body",
                        FormGroup { label: "Name",
                            input {
                                class: "form-input",
                                r#type: "text",
                                placeholder: "Auto-generated from filter",
                                value: "{create_name}",
                                oninput: move |e| create_name.set(e.value()),
                            }
                        }
                        FormGroup { label: "Filter rules",
                            StreamFilterEditor { match_mode: create_match, rules: create_rules, addons }
                        }
                    }
                    div { class: "modal-footer",
                        button {
                            class: "btn btn-ghost",
                            onclick: move |_| show_create.set(false),
                            "Cancel"
                        }
                        button {
                            class: "btn btn-primary",
                            disabled: *creating.read(),
                            onclick: {
                                let client = app_state.clone();
                                move |_| {
                                    let name = create_name.read().trim().to_string();
                                    creating.set(true);
                                    let c = client.clone();
                                    let filter = StreamFilter {
                                        match_mode: create_match.peek().clone(),
                                        rules: create_rules.peek().clone(),
                                    };
                                    // New groups go to the top of the list.
                                    let new_prio = groups
                                        .peek()
                                        .iter()
                                        .map(|group| group.priority)
                                        .min()
                                        .map_or(0, |priority| priority.saturating_sub(10));
                                    spawn(async move {
                                        match c.execute(CreateStreamGroup {
                                            payload: CreateStreamGroupRequest {
                                                name,
                                                filter,
                                                priority: new_prio,
                                            },
                                        }).await {
                                            Ok(_) => {
                                                show_create.set(false);
                                                let v = *page_refresh.peek() + 1;
                                                page_refresh.set(v);
                                            }
                                            Err(e) => {
                                                error.set(Some(format!("Failed to create: {e}")));
                                                show_create.set(false);
                                            }
                                        }
                                        creating.set(false);
                                    });
                                }
                            },
                            if *creating.read() { "Creating…" } else { "Create" }
                        }
                    }
                }
            }
        }

        // Edit modal
        if id_to_edit.read().is_some() {
            div { class: "modal-backdrop",
                div { class: "modal",
                    div { class: "modal-header",
                        span { class: "modal-title", "Edit Stream Group" }
                    }
                    div { class: "modal-body",
                        FormGroup { label: "Name",
                            input {
                                class: "form-input",
                                r#type: "text",
                                value: "{edit_name}",
                                oninput: move |e| edit_name.set(e.value()),
                            }
                        }
                        FormGroup { label: "Filter rules",
                            StreamFilterEditor { match_mode: edit_match, rules: edit_rules, addons }
                        }
                        div { class: "form-group",
                            ToggleRow {
                                label: "Enabled",
                                checked: *edit_enabled.read(),
                                on_change: move |v| edit_enabled.set(v),
                            }
                        }
                        div { class: "form-group",
                            ToggleRow {
                                label: "Hide group",
                                checked: *edit_hidden.read(),
                                on_change: move |v| edit_hidden.set(v),
                            }
                        }
                    }
                    div { class: "modal-footer",
                        button {
                            class: "btn btn-ghost",
                            onclick: move |_| id_to_edit.set(None),
                            "Cancel"
                        }
                        button {
                            class: "btn btn-primary",
                            disabled: *editing.read(),
                            onclick: {
                                let client = app_state.clone();
                                move |_| {
                                    let Some(id) = *id_to_edit.peek() else { return };
                                    let name = edit_name.read().trim().to_string();
                                    editing.set(true);
                                    let c = client.clone();
                                    let filter = StreamFilter {
                                        match_mode: edit_match.peek().clone(),
                                        rules: edit_rules.peek().clone(),
                                    };
                                    let prio = *edit_priority.peek();
                                    let enabled = *edit_enabled.peek();
                                    let hidden = *edit_hidden.peek();
                                    spawn(async move {
                                        match c.execute(UpdateStreamGroup {
                                            id,
                                            payload: UpdateStreamGroupRequest {
                                                name,
                                                filter,
                                                priority: prio,
                                                enabled,
                                                hidden,
                                            },
                                        }).await {
                                            Ok(_) => {
                                                id_to_edit.set(None);
                                                let v = *page_refresh.peek() + 1;
                                                page_refresh.set(v);
                                            }
                                            Err(e) => {
                                                error.set(Some(format!("Failed to update: {e}")));
                                                id_to_edit.set(None);
                                            }
                                        }
                                        editing.set(false);
                                    });
                                }
                            },
                            if *editing.read() { "Saving…" } else { "Save" }
                        }
                    }
                }
            }
        }

        // Delete confirm modal
        if id_to_delete.read().is_some() {
            div { class: "modal-backdrop",
                div { class: "modal",
                    div { class: "modal-header",
                        span { class: "modal-title", "Delete Stream Group" }
                    }
                    div { class: "modal-body",
                        p { style: "font-size:.85rem",
                            "Are you sure you want to delete this stream group? This cannot be undone."
                        }
                    }
                    div { class: "modal-footer",
                        button {
                            class: "btn btn-ghost",
                            disabled: *deleting.read(),
                            onclick: move |_| id_to_delete.set(None),
                            "Cancel"
                        }
                        button {
                            class: "btn btn-primary",
                            style: "background:var(--error);border-color:var(--error)",
                            disabled: *deleting.read(),
                            onclick: {
                                let client = app_state.clone();
                                move |_| {
                                    let Some(id) = *id_to_delete.peek() else { return };
                                    deleting.set(true);
                                    let c = client.clone();
                                    spawn(async move {
                                        match c.execute(DeleteStreamGroup { id }).await {
                                            Ok(_) => {
                                                id_to_delete.set(None);
                                                let v = *page_refresh.peek() + 1;
                                                page_refresh.set(v);
                                            }
                                            Err(e) => {
                                                error.set(Some(format!("Failed to delete: {e}")));
                                                id_to_delete.set(None);
                                            }
                                        }
                                        deleting.set(false);
                                    });
                                }
                            },
                            if *deleting.read() { "Deleting…" } else { "Delete" }
                        }
                    }
                }
            }
        }
    }
}
