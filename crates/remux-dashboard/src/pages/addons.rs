use crate::{
    components::{
        discover_catalogs::{summary, window_label},
        DiscoverCatalogModal, DragAndDropList, EmptyState, ErrorAlert, FormGroup,
        HelpLabel, LoadingText, Switch, ToggleRow, WindowModal,
    },
    state::{resource_label, AppState},
};
use dioxus::prelude::*;
use dioxus_icons::lucide::Settings2;
use remux_sdks::{
    remux::{
        discover_catalogs_text, parse_discover_catalogs, AddonCatalogDto, AddonDto,
        AddonMetadata, AddonOption, AddonOptionType, AddonPresetRef, CreateAddon,
        CreateAddonRequest, DeleteAddon, DiscoverCatalog, GetAddonCatalogs,
        GetAddonSkippedFiles, ListAddonKinds, ListAddons, SkipReason, SkippedFile,
        UpdateAddon, UpdateAddonCatalogRequest, UpdateAddonCatalogs,
        UpdateAddonRequest, YearlyWindow, DISCOVER_CATALOGS_KEY, DISCOVER_ID_PREFIX,
    },
    stremio::ResourceType,
};
use url::Url;
use uuid::Uuid;

/// One catalog's settings as edited in the addon form's catalog table.
#[derive(Debug, Clone, Default, PartialEq)]
struct CatalogSettings {
    enabled: bool,
    max_items: String,
    tags: String,
    collection: bool,
    window: Option<YearlyWindow>,
}

#[component]
pub fn AddonsPage(app_state: AppState) -> Element {
    // Addons split by tab: `is_default` addons on Global, the rest on User.
    let mut global_addons: Signal<Vec<AddonDto>> = use_signal(Vec::new);
    let mut user_addons: Signal<Vec<AddonDto>> = use_signal(Vec::new);
    let find_addon = move |id: Uuid| -> Option<AddonDto> {
        global_addons
            .read()
            .iter()
            .chain(
                user_addons
                    .read()
                    .iter(),
            )
            .find(|addon| addon.id == id)
            .cloned()
    };
    let mut kinds: Signal<Vec<AddonMetadata>> = use_signal(Vec::new);
    let mut loading = use_signal(|| true);
    let mut error: Signal<Option<String>> = use_signal(|| None);
    let mut refresh = use_signal(|| 0_u32);
    let mut active_tab: Signal<&'static str> = use_signal(|| "global");

    // Add-addon modal state
    let mut show_create = use_signal(|| false);
    let mut create_step: Signal<u8> = use_signal(|| 0); // 0 = pick kind, 1 = configure
    let mut selected_kind: Signal<Option<String>> = use_signal(|| None);
    let mut name_input = use_signal(String::new);
    // Form values keyed by option id; stored as serde_json::Value to round-trip cleanly.
    let mut form_values: Signal<std::collections::HashMap<String, serde_json::Value>> =
        use_signal(std::collections::HashMap::new);
    let mut creating = use_signal(|| false);

    // Edit-addon modal state
    let mut id_to_edit: Signal<Option<Uuid>> = use_signal(|| None);
    let mut edit_name_input = use_signal(String::new);
    let mut edit_is_default = use_signal(|| true);
    let mut edit_enabled = use_signal(|| true);
    let mut create_is_default = use_signal(|| true);
    let mut edit_form_values: Signal<
        std::collections::HashMap<String, serde_json::Value>,
    > = use_signal(std::collections::HashMap::new);
    let mut editing = use_signal(|| false);
    // Resources checked state for edit form (set of enabled ResourceType display strings)
    let mut edit_resources: Signal<std::collections::HashSet<String>> =
        use_signal(std::collections::HashSet::new);
    // Types checked state for edit form (set of enabled MediaKind display strings)
    let mut edit_types: Signal<std::collections::HashSet<String>> =
        use_signal(std::collections::HashSet::new);
    // Catalogs loaded for the addon being edited
    let mut edit_catalogs: Signal<Vec<AddonCatalogDto>> = use_signal(Vec::new);
    let mut edit_catalogs_loading = use_signal(|| false);
    // Per-catalog settings, by catalog_id.
    let mut edit_catalog_settings: Signal<
        std::collections::HashMap<String, CatalogSettings>,
    > = use_signal(std::collections::HashMap::new);
    // The custom catalog dialog: `Some(None)` adds one, `Some(Some(id))`
    // edits the one with that id.
    let mut custom_dialog: Signal<Option<Option<String>>> = use_signal(|| None);
    // The catalog whose yearly window is being set.
    let mut window_dialog: Signal<Option<(String, String)>> = use_signal(|| None);

    let mut edit_http_redirect_stream = use_signal(|| false);
    let mut edit_subtitle_extraction = use_signal(|| false);
    let mut edit_probe_on_scan = use_signal(|| false);
    let mut edit_service_filter = use_signal(String::new);

    // The files the last scan of the named addon left out, while shown.
    let mut skipped_files: Signal<Option<(String, Vec<SkippedFile>)>> =
        use_signal(|| None);

    // Confirm-delete state
    let mut id_to_delete: Signal<Option<Uuid>> = use_signal(|| None);
    let mut deleting = use_signal(|| false);

    let app_state_effect = app_state.clone();
    use_effect(move || {
        let _r = *refresh.read();
        loading.set(true);
        let client = app_state_effect.clone();
        spawn(async move {
            let kinds_res = client
                .execute(ListAddonKinds)
                .await;
            let addons_res = client
                .execute(ListAddons)
                .await;
            match (kinds_res, addons_res) {
                (Ok(k), Ok(a)) => {
                    kinds.set(k);
                    let (global, user): (Vec<AddonDto>, Vec<AddonDto>) = a
                        .into_iter()
                        .partition(|addon| addon.is_default);
                    global_addons.set(global);
                    user_addons.set(user);
                    error.set(None);
                }
                (Err(e), _) | (_, Err(e)) => {
                    error.set(Some(format!("Failed to load addons: {e}")));
                }
            }
            loading.set(false);
        });
    });

    let selected_kind_meta = {
        let sel = selected_kind
            .read()
            .clone();
        sel.and_then(|id| {
            kinds
                .read()
                .iter()
                .find(|k| k.id == id)
                .cloned()
        })
    };

    rsx! {
        div { class: "card",
            div { class: "card-header",
                span { class: "card-title", "Addons" }
                button {
                    class: "btn btn-primary",
                    style: "height:32px;font-size:.68rem",
                    onclick: move |_| {
                        name_input.set(String::new());
                        form_values.set(std::collections::HashMap::new());
                        selected_kind.set(None);
                        create_step.set(0);
                        create_is_default.set(*active_tab.read() == "global");
                        show_create.set(true);
                    },
                    "+ New Addon"
                }
            }
            div { class: "card-body tight",
                if *loading.read() {
                    LoadingText {}
                } else if let Some(err) = error.read().as_ref() {
                    span { class: "loading-text", style: "color:var(--error)", "{err}" }
                } else {
                    div { class: "tab-group",
                        button {
                            class: if *active_tab.read() == "global" { "tab-btn active" } else { "tab-btn" },
                            onclick: move |_| active_tab.set("global"),
                            "Global"
                        }
                        button {
                            class: if *active_tab.read() == "user" { "tab-btn active" } else { "tab-btn" },
                            onclick: move |_| active_tab.set("user"),
                            "User"
                        }
                    }
                    {
                        let mut tab_addons = if *active_tab.read() == "global" { global_addons } else { user_addons };
                        let visible: Vec<AddonDto> = tab_addons.read().clone();
                        if visible.is_empty() {
                            rsx! { EmptyState { message: "No addons configured — add one to get started." } }
                        } else {
                            let list_key = visible
                                .iter()
                                .map(|addon| addon.id.to_string())
                                .collect::<Vec<_>>()
                                .join(":");
                            let items: Vec<Element> = visible
                                .into_iter()
                                .map(|addon| {
                                    let id = addon.id;
                                    let id_string = id.to_string();
                                    let is_user_tab = *active_tab.read() == "user";
                                    let res_list = if is_user_tab {
                                        addon.supported_resources_user
                                            .iter()
                                            .filter(|r| !r.shares_activity() || addon.resources.contains(r))
                                            .cloned()
                                            .collect()
                                    } else {
                                        addon.resources.clone()
                                    };
                                    let display_types = if is_user_tab {
                                        addon.supported_types_user.clone()
                                    } else {
                                        addon.types.clone().unwrap_or_else(|| addon.supported_types.clone())
                                    };

                                    rsx! {
                                        div {
                                            class: "addon-card",
                                            key: "{id_string}",
                                            "data-muted": "{!addon.enabled}",
                                            div { class: "addon-card-header",
                                                span { class: "addon-card-name", "{addon.name}" }
                                                span { class: "addon-card-kind", "{addon.kind}" }
                                            }
                                            if let Some(desc) = addon.description.as_deref().filter(|d| !d.is_empty()) {
                                                div { class: "addon-kind-card-desc", "{desc}" }
                                            }
                                            div { class: "addon-kind-card-badges",
                                                for res in res_list.iter() {
                                                    span { class: "addon-kind-badge", "{resource_label(res)}" }
                                                }
                                                for t in display_types.iter() {
                                                    span { class: "addon-kind-type", "{t}" }
                                                }
                                            }
                                            if addon.supported_resources.iter().any(|r| r.shares_activity() && !addon.resources.contains(r)) {
                                                span { class: "field-hint", "Can receive watch activity. Off until switched on under Edit." }
                                            }
                                            div { class: "addon-card-actions",
                                                button {
                                                    class: "btn btn-ghost",
                                                    style: "height:28px;font-size:.68rem;padding:0 10px",
                                                    draggable: "false",
                                                    onpointerdown: move |e| e.stop_propagation(),
                                                    onmousedown: move |e| e.stop_propagation(),
                                                    onmouseup: move |e| e.stop_propagation(),
                                                    onclick: {
                                                        let client = app_state.clone();
                                                        move |e| {
                                                            e.stop_propagation();
                                                            if let Some(a) = find_addon(id) {
                                                                edit_name_input.set(a.name.clone());
                                                                let mut config_map: std::collections::HashMap<String, serde_json::Value> = a.config.as_object()
                                                                    .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                                                                    .unwrap_or_default();
                                                                // Fill missing keys with option defaults so switches show the right state.
                                                                if let Some(meta) = kinds.read().iter().find(|m| m.id == a.kind).cloned() {
                                                                    for opt in &meta.options {
                                                                        if !config_map.contains_key(&opt.id) {
                                                                            if let Some(default) = &opt.default {
                                                                                config_map.insert(opt.id.clone(), default.clone());
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                                edit_form_values.set(config_map);
                                                                let res_set: std::collections::HashSet<String> = a.resources
                                                                    .iter()
                                                                    .map(|r| format!("{r}"))
                                                                    .collect();
                                                                edit_resources.set(res_set);
                                                                let type_set: std::collections::HashSet<String> = a.types
                                                                    .as_ref()
                                                                    .unwrap_or(&a.supported_types)
                                                                    .iter()
                                                                    .map(|t| format!("{t}"))
                                                                    .collect();
                                                                edit_types.set(type_set);
                                                                edit_is_default.set(a.is_default);
                                                                edit_enabled.set(a.enabled);
                                                                edit_http_redirect_stream.set(a.http_redirect_stream);
                                                                edit_subtitle_extraction.set(a.subtitle_extraction);
                                                                edit_probe_on_scan.set(a.probe_on_scan);
                                                                edit_service_filter.set(a.service_filter.join(", "));
                                                                let has_catalog = a.resources.contains(&ResourceType::Catalog);
                                                                edit_catalogs.set(Vec::new());
                                                                edit_catalog_settings.set(std::collections::HashMap::new());
                                                                id_to_edit.set(Some(id));
                                                                if has_catalog {
                                                                    edit_catalogs_loading.set(true);
                                                                    let c = client.clone();
                                                                    spawn(async move {
                                                                        match c.execute(GetAddonCatalogs { id }).await {
                                                                            Ok(cats) => {
                                                                                let settings: std::collections::HashMap<String, CatalogSettings> = cats
                                                                                    .iter()
                                                                                    .map(|cat| (
                                                                                        cat.catalog_id.clone(),
                                                                                        CatalogSettings {
                                                                                            enabled: cat.enabled,
                                                                                            max_items: cat.max_items.map(|n| n.to_string()).unwrap_or_default(),
                                                                                            tags: cat.tags.join(", "),
                                                                                            collection: cat.collection,
                                                                                            window: cat.window,
                                                                                        },
                                                                                    ))
                                                                                    .collect();
                                                                                edit_catalog_settings.set(settings);
                                                                                edit_catalogs.set(cats);
                                                                            }
                                                                            Err(e) => error.set(Some(format!("Failed to load catalogs: {e}"))),
                                                                        }
                                                                        edit_catalogs_loading.set(false);
                                                                    });
                                                                }
                                                            }
                                                        }
                                                    },
                                                    "Edit"
                                                }
                                                if addon.kind.starts_with("opendal") {
                                                    button {
                                                        class: "btn btn-ghost",
                                                        style: "height:28px;font-size:.68rem;padding:0 10px",
                                                        draggable: "false",
                                                        onpointerdown: move |e| e.stop_propagation(),
                                                        onmousedown: move |e| e.stop_propagation(),
                                                        onmouseup: move |e| e.stop_propagation(),
                                                        onclick: {
                                                            let client = app_state.clone();
                                                            let name = addon.name.clone();
                                                            move |e| {
                                                                e.stop_propagation();
                                                                let client = client.clone();
                                                                let name = name.clone();
                                                                spawn(async move {
                                                                    match client.execute(GetAddonSkippedFiles { id }).await {
                                                                        Ok(files) => skipped_files.set(Some((name, files))),
                                                                        Err(e) => error.set(Some(format!("Failed to load the files left out: {e}"))),
                                                                    }
                                                                });
                                                            }
                                                        },
                                                        "Left Out"
                                                    }
                                                }
                                                if !addon.system {
                                                    button {
                                                        class: "btn btn-ghost",
                                                        style: "height:28px;font-size:.68rem;padding:0 10px;color:var(--error);border-color:var(--error)",
                                                        draggable: "false",
                                                        onpointerdown: move |e| e.stop_propagation(),
                                                        onmousedown: move |e| e.stop_propagation(),
                                                        onmouseup: move |e| e.stop_propagation(),
                                                        onclick: move |e| {
                                                            e.stop_propagation();
                                                            id_to_delete.set(Some(id));
                                                        },
                                                        "Delete"
                                                    }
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
                                    aria_label: "Addons",
                                    on_reorder: move |new_order: Vec<String>| {
                                        let mut reordered_addons = tab_addons.peek().clone();
                                        reordered_addons.sort_by_key(|addon| {
                                            new_order.iter().position(|id| *id == addon.id.to_string())
                                        });
                                        for (index, addon) in reordered_addons.iter_mut().enumerate() {
                                            addon.priority = index as i64 * 10;
                                        }
                                        let reorder_updates: Vec<(Uuid, i64)> = reordered_addons
                                            .iter()
                                            .map(|addon| (addon.id, addon.priority))
                                            .collect();
                                        tab_addons.set(reordered_addons);
                                        let client = client.clone();
                                        let mut reorder_error = error;
                                        spawn(async move {
                                            for (id, priority) in reorder_updates {
                                                if let Err(e) = client
                                                    .execute(UpdateAddon {
                                                        id,
                                                        payload: UpdateAddonRequest {
                                                            priority: Some(priority),
                                                            ..Default::default()
                                                        },
                                                    })
                                                    .await
                                                {
                                                    reorder_error.set(Some(format!(
                                                        "Failed to update addon order: {e}"
                                                    )));
                                                    return;
                                                }
                                            }
                                        });
                                    },
                                }
                            }
                        }
                    }
                }
            }
        }

        if *show_create.read() {
            div { class: "modal-backdrop",
                div { class: "modal modal--wide",
                    div { class: "modal-header",
                        span { class: "modal-title",
                            if *create_step.read() == 0 { "Choose Type" } else { "Configure Addon" }
                        }
                    }
                    div { class: "modal-body",
                        if *create_step.read() == 0 {
                            if *active_tab.read() == "user" {
                                span { class: "field-hint", "User addons only provide per-user resources. Catalogs and metadata apply to the whole library, so add those addons on the Global tab." }
                            }
                            div { class: "addon-kind-list",
                                for k in kinds.read().clone().into_iter().filter(|k| {
                                    if *active_tab.read() == "user" { !k.supported_resources_user.is_empty() } else { true }
                                }) {
                                    {
                                        let k_id = k.id.clone();
                                        let k_id_cfg = k.id.clone();
                                        let k_name = k.display_name.clone();
                                        let is_selected = selected_kind.read().as_deref() == Some(&k.id);
                                        let is_user_tab = *active_tab.read() == "user";
                                        rsx! {
                                            div {
                                                class: if is_selected { "addon-kind-card addon-kind-card--selected" } else { "addon-kind-card" },
                                                onclick: move |_| {
                                                    selected_kind.set(Some(k_id.clone()));
                                                    form_values.set(std::collections::HashMap::new());
                                                },
                                                div { class: "addon-kind-card-name", "{k.display_name}" }
                                                div { class: "addon-kind-card-desc", "{k.description}" }
                                                div { class: "addon-kind-card-badges",
                                                    if is_user_tab {
                                                        for res in k.supported_resources_user.iter() {
                                                            span { class: "addon-kind-badge", "{resource_label(res)}" }
                                                        }
                                                        for t in k.supported_types_user.iter() {
                                                            span { class: "addon-kind-type", "{t}" }
                                                        }
                                                    } else {
                                                        for res in k.supported_resources.iter() {
                                                            span { class: "addon-kind-badge", "{resource_label(&res.name)}" }
                                                        }
                                                        for t in k.supported_types.iter() {
                                                            span { class: "addon-kind-type", "{t}" }
                                                        }
                                                    }
                                                }
                                                if is_selected {
                                                    button {
                                                        class: "btn btn-primary addon-kind-card-configure",
                                                        onclick: move |e| {
                                                            e.stop_propagation();
                                                            name_input.set(k_name.clone());
                                                            let defaults = kinds
                                                                .read()
                                                                .iter()
                                                                .find(|m| m.id == k_id_cfg)
                                                                .map(|meta| initial_option_values(&meta.options))
                                                                .unwrap_or_default();
                                                            form_values.set(defaults);
                                                            create_step.set(1);
                                                        },
                                                        "Configure →"
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        } else {
                            if let Some(meta) = &selected_kind_meta {
                                div { class: "field-hint", style: "margin-bottom:4px", "{meta.description}" }
                            }
                            FormGroup { label: "Name",
                                input {
                                    class: "form-input",
                                    r#type: "text",
                                    placeholder: "Display name",
                                    value: "{name_input}",
                                    oninput: move |e| name_input.set(e.value()),
                                }
                            }
                            if let Some(meta) = &selected_kind_meta {
                                for opt in meta.options.iter().filter(|o| !matches!(o.kind, AddonOptionType::DiscoverCatalogs)).cloned() {
                                    AddonOptionField {
                                        option: opt,
                                        values: form_values,
                                    }
                                }
                                if !meta.options.is_empty() {
                                    span { class: "field-hint", b { "Changing options might require a metadata refresh." } }
                                }
                            }
                        }
                    }
                    div { class: "modal-footer",
                        button {
                            class: "btn btn-ghost",
                            onclick: move |_| {
                                if *create_step.read() == 1 {
                                    create_step.set(0);
                                } else {
                                    show_create.set(false);
                                }
                            },
                            if *create_step.read() == 1 { "← Back" } else { "Cancel" }
                        }
                        if *create_step.read() == 1 {
                            button {
                                class: "btn btn-primary",
                                disabled: *creating.read() || name_input.read().trim().is_empty() || selected_kind.read().is_none(),
                                onclick: {
                                    let client = app_state.clone();
                                    move |_| {
                                        let name = name_input.read().trim().to_string();
                                        let Some(kind) = selected_kind.read().clone() else { return; };
                                        if name.is_empty() { return; }
                                        let config: serde_json::Value = serde_json::Value::Object(
                                            form_values.read().iter().map(|(k, v)| (k.clone(), v.clone())).collect()
                                        );
                                        creating.set(true);
                                        let is_default = *create_is_default.peek();
                                        // New addons go to the top of their tab.
                                        let target_addons = if is_default { global_addons } else { user_addons };
                                        let new_prio = target_addons
                                            .peek()
                                            .iter()
                                            .map(|addon| addon.priority)
                                            .min()
                                            .map_or(0, |priority| priority.saturating_sub(10));
                                        let c = client.clone();
                                        spawn(async move {
                                            let payload = CreateAddonRequest {
                                                preset: AddonPresetRef { kind, config: config.into() },
                                                name,
                                                resources: Vec::new(),
                                                types: Vec::new(),
                                                priority: new_prio,
                                                is_default,
                                            };
                                            match c.execute(CreateAddon { payload }).await {
                                                Ok(_) => {
                                                    show_create.set(false);
                                                    let v = *refresh.peek() + 1;
                                                    refresh.set(v);
                                                }
                                                Err(e) => {
                                                    error.set(Some(format!("Failed to create addon: {e}")));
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
        }

        if let Some(edit_id) = *id_to_edit.read() {
            {
                let edit_kind = find_addon(edit_id).map(|a| a.kind);
                let edit_kind_meta = edit_kind.as_ref().and_then(|k| kinds.read().iter().find(|m| m.id == *k).cloned());
                // Use supported_resources from the addon row (manifest-derived for Stremio,
                // kind-static for others) as the checkbox option list.
                let is_user_addon = !*edit_is_default.read();
                let resource_options: Vec<ResourceType> = find_addon(edit_id)
                    .map(|a| if is_user_addon { a.supported_resources_user } else { a.supported_resources })
                    .unwrap_or_default();
                rsx! {
                    div { class: "modal-backdrop",
                        div { class: "modal",
                            div { class: "modal-header",
                                span { class: "modal-title", "Edit Addon" }
                            }
                            div { class: "modal-body",
                                FormGroup { label: "Name",
                                    input {
                                        class: "form-input",
                                        r#type: "text",
                                        placeholder: "Display name",
                                        value: "{edit_name_input}",
                                        oninput: move |e| edit_name_input.set(e.value()),
                                    }
                                }
                                div { class: "form-group",
                                    ToggleRow {
                                        label: "Enabled",
                                        checked: *edit_enabled.read(),
                                        on_change: move |v| edit_enabled.set(v),
                                    }
                                }
                                if let Some(meta) = &edit_kind_meta {
                                    for opt in meta.options.iter().filter(|o| !matches!(o.kind, AddonOptionType::DiscoverCatalogs)).cloned() {
                                        AddonOptionField {
                                            option: opt,
                                            values: edit_form_values,
                                        }
                                    }
                                    if !meta.options.is_empty() {
                                        span { class: "field-hint", b { "Changing options might require a metadata refresh." } }
                                    }
                                }
                                // Resources section — options come from the addon row.
                                for (label , help , options) in resource_groups(resource_options.clone(), is_user_addon) {
                                    div { class: "form-group", key: "{label}",
                                        HelpLabel { label, help }
                                        div { class: "check-row-group",
                                            for res in options {
                                                {
                                                    let res_str = res.to_string();
                                                    let checked = edit_resources.read().contains(&res_str);
                                                    let is_system = find_addon(edit_id).is_some_and(|a| a.system);
                                                    rsx! {
                                                        div { class: "check-row",
                                                            Switch {
                                                                checked,
                                                                disabled: is_system,
                                                                on_change: move |v| {
                                                                    let mut set = edit_resources.write();
                                                                    if v {
                                                                        set.insert(res_str.clone());
                                                                    } else {
                                                                        set.remove(&res_str);
                                                                    }
                                                                },
                                                            }
                                                            "{resource_label(&res)}"
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                // Types section
                                {
                                    let type_options: Vec<remux_sdks::remux::MediaKind> = find_addon(edit_id)
                                        .map(|a| if is_user_addon { a.supported_types_user } else { a.supported_types })
                                        .unwrap_or_default();
                                    if !type_options.is_empty() {
                                        rsx! {
                                            div { class: "form-group",
                                                label { class: "form-label", "Content Types" }
                                                div { class: "check-row-group",
                                                    for t in type_options.into_iter() {
                                                        {
                                                            let t_str = format!("{t}");
                                                            let t_str_check = t_str.clone();
                                                            let checked = edit_types.read().contains(&t_str);
                                                            let is_system = find_addon(edit_id).is_some_and(|a| a.system);
                                                            rsx! {
                                                                div { class: "check-row",
                                                                    Switch {
                                                                        checked,
                                                                        disabled: is_system,
                                                                        on_change: move |v| {
                                                                            let mut set = edit_types.write();
                                                                            if v {
                                                                                set.insert(t_str_check.clone());
                                                                            } else {
                                                                                set.remove(&t_str_check);
                                                                            }
                                                                        },
                                                                    }
                                                                    "{t_str}"
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        rsx! {}
                                    }
                                }
                                // Stream options (only shown when stream resource is active)
                                if edit_resources.read().contains("stream") {
                                    div { class: "form-group",
                                        ToggleRow {
                                            label: "Bypass Remux proxy",
                                            help: "Send compatible HTTP sources directly to the client instead of proxying them through Remux, when the source is played unchanged.\n\nStreams that FFmpeg processes, whether remuxed into a new container or re-encoded, always run through Remux.",
                                            checked: *edit_http_redirect_stream.read(),
                                            on_change: move |v| edit_http_redirect_stream.set(v),
                                        }
                                    }
                                    div { class: "form-group",
                                        HelpLabel { label: "Bypass proxy service filter", help: "Comma-separated list of service IDs (from streamData.service.id) or addon names (from streamData.addon) to bypass Remux's proxy. Leave empty to apply to all." }
                                        input {
                                            class: "form-input",
                                            placeholder: "real-debrid, alldebrid",
                                            value: "{edit_service_filter}",
                                            oninput: move |e| edit_service_filter.set(e.value()),
                                        }
                                    }
                                }
                                if edit_kind.as_deref().is_some_and(|k| k.starts_with("opendal")) && edit_resources.read().contains("stream") {
                                    div { class: "form-group",
                                        ToggleRow {
                                            label: "Enable subtitle extraction",
                                            help: "Extract embedded subtitles from files on this source so clients can show them as external subtitles.\n\nExtraction reads the entire file over the network the first time a subtitle is requested, so it can be slow and use a lot of bandwidth on remote sources.",
                                            checked: *edit_subtitle_extraction.read(),
                                            on_change: move |v| edit_subtitle_extraction.set(v),
                                        }
                                    }
                                    if edit_form_values.read().get("media_kind").and_then(|v| v.as_str()) != Some("track") {
                                    div { class: "form-group",
                                        ToggleRow {
                                            label: "Probe files during scan",
                                            help: "Read stream details (codecs, resolution, audio and subtitle tracks) for new and changed files when the library is scanned, so playback doesn't have to probe them first.\n\nProbing reads the start of each new or changed file, so the first scan of a large remote library takes longer.",
                                            checked: *edit_probe_on_scan.read(),
                                            on_change: move |v| edit_probe_on_scan.set(v),
                                        }
                                    }
                                    }
                                }
                                // Catalogs section (only shown for global addons with catalog resource active)
                                if *edit_is_default.read() && edit_resources.read().contains("catalog") {
                                    {
                                        let has_custom = edit_kind_meta
                                            .as_ref()
                                            .is_some_and(|m| m.options.iter().any(|o| matches!(o.kind, AddonOptionType::DiscoverCatalogs)));
                                        let custom = parse_discover_catalogs(edit_form_values.read().get(DISCOVER_CATALOGS_KEY));
                                        let custom_error = custom.as_ref().err().cloned();
                                        let custom = custom.unwrap_or_default();
                                        let prefix = format!("addon:{edit_id}:{DISCOVER_ID_PREFIX}");
                                        // Built-in catalogs as the server lists them; custom ones as
                                        // defined here, including those not saved yet.
                                        let mut rows: Vec<(String, String, Option<DiscoverCatalog>)> = edit_catalogs
                                            .read()
                                            .iter()
                                            .filter_map(|cat| match cat.catalog_id.strip_prefix(&prefix) {
                                                Some(def_id) => custom
                                                    .iter()
                                                    .find(|d| d.id == def_id)
                                                    .map(|d| (cat.catalog_id.clone(), d.name.clone(), Some(d.clone()))),
                                                None => Some((cat.catalog_id.clone(), cat.name.clone(), None)),
                                            })
                                            .collect();
                                        for d in &custom {
                                            let cid = format!("{prefix}{}", d.id);
                                            if !rows.iter().any(|(id, ..)| *id == cid) {
                                                rows.push((cid, d.name.clone(), Some(d.clone())));
                                            }
                                        }
                                        let dialog_custom = custom.clone();
                                        let dialog_prefix = prefix.clone();
                                        rsx! {
                                            div { class: "form-group",
                                                label { class: "form-label", "Catalogs" }
                                                if let Some(e) = custom_error.clone() {
                                                    ErrorAlert { message: format!("The custom catalogs could not be read: {e}") }
                                                }
                                                if *edit_catalogs_loading.read() {
                                                    span { class: "field-hint", "Loading catalogs…" }
                                                } else if rows.is_empty() {
                                                    span { class: "field-hint", "No catalogs found." }
                                                } else {
                                                    div { class: "catalog-table-wrap",
                                                        table { class: "catalog-table",
                                                            thead {
                                                                tr {
                                                                    th { "Catalog" }
                                                                    th { "Enabled" }
                                                                    th { "Max items" }
                                                                    th { "Tags" }
                                                                    th { title: "Keep a manual collection with this catalog's items, in catalog order", "Collection" }
                                                                    th { title: "Days of the year the catalog is imported; outside them its collections are empty and hidden", "In season" }
                                                                }
                                                            }
                                                            tbody {
                                                                for (cid , name , def) in rows {
                                                                    {
                                                                        let settings = edit_catalog_settings.read().get(&cid).cloned().unwrap_or_default();
                                                                        let cid_toggle = cid.clone();
                                                                        let cid_max = cid.clone();
                                                                        let cid_tags = cid.clone();
                                                                        let cid_collection = cid.clone();
                                                                        let cid_window = cid.clone();
                                                                        let cid_delete = cid.clone();
                                                                        let window_name = name.clone();
                                                                        rsx! {
                                                                            tr { key: "{cid}",
                                                                                td { class: "catalog-name",
                                                                                    "{name}"
                                                                                    if let Some(d) = def.clone() {
                                                                                        {
                                                                                            let edit_def_id = d.id.clone();
                                                                                            let delete_def_id = d.id.clone();
                                                                                            rsx! {
                                                                                                div { class: "field-hint", "{summary(&d)}" }
                                                                                                div { style: "display:flex;gap:4px;margin-top:4px",
                                                                                                    button {
                                                                                                        r#type: "button",
                                                                                                        class: "btn btn-ghost btn-sm",
                                                                                                        onclick: move |_| custom_dialog.set(Some(Some(edit_def_id.clone()))),
                                                                                                        "Edit"
                                                                                                    }
                                                                                                    button {
                                                                                                        r#type: "button",
                                                                                                        class: "btn btn-ghost btn-sm",
                                                                                                        onclick: move |_| {
                                                                                                            let mut list = parse_discover_catalogs(edit_form_values.peek().get(DISCOVER_CATALOGS_KEY)).unwrap_or_default();
                                                                                                            list.retain(|c| c.id != delete_def_id);
                                                                                                            edit_form_values.write().insert(
                                                                                                                DISCOVER_CATALOGS_KEY.to_string(),
                                                                                                                serde_json::Value::String(discover_catalogs_text(&list)),
                                                                                                            );
                                                                                                            edit_catalog_settings.write().remove(&cid_delete);
                                                                                                        },
                                                                                                        "Delete"
                                                                                                    }
                                                                                                }
                                                                                            }
                                                                                        }
                                                                                    }
                                                                                }
                                                                                td {
                                                                                    Switch {
                                                                                        checked: settings.enabled,
                                                                                        on_change: move |v| {
                                                                                            edit_catalog_settings.write().entry(cid_toggle.clone()).or_default().enabled = v;
                                                                                        },
                                                                                    }
                                                                                }
                                                                                td {
                                                                                    input {
                                                                                        r#type: "number",
                                                                                        placeholder: "Max items",
                                                                                        value: "{settings.max_items}",
                                                                                        min: "1",
                                                                                        oninput: move |e| {
                                                                                            edit_catalog_settings.write().entry(cid_max.clone()).or_default().max_items = e.value();
                                                                                        },
                                                                                    }
                                                                                }
                                                                                td {
                                                                                    input {
                                                                                        class: "form-input",
                                                                                        placeholder: "tag1, tag2",
                                                                                        value: "{settings.tags}",
                                                                                        oninput: move |e| {
                                                                                            edit_catalog_settings.write().entry(cid_tags.clone()).or_default().tags = e.value();
                                                                                        },
                                                                                    }
                                                                                }
                                                                                td {
                                                                                    Switch {
                                                                                        checked: settings.collection,
                                                                                        disabled: !settings.enabled,
                                                                                        on_change: move |v| {
                                                                                            edit_catalog_settings.write().entry(cid_collection.clone()).or_default().collection = v;
                                                                                        },
                                                                                    }
                                                                                }
                                                                                td {
                                                                                    button {
                                                                                        r#type: "button",
                                                                                        class: "btn btn-ghost btn-sm",
                                                                                        style: "white-space:nowrap",
                                                                                        onclick: move |_| window_dialog.set(Some((cid_window.clone(), window_name.clone()))),
                                                                                        "{window_label(settings.window.as_ref())}"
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
                                                if has_custom && custom_error.is_none() {
                                                    div { style: "margin-top:8px",
                                                        button {
                                                            r#type: "button",
                                                            class: "btn btn-secondary btn-sm",
                                                            onclick: move |_| custom_dialog.set(Some(None)),
                                                            "+ Add catalog"
                                                        }
                                                    }
                                                }
                                            }
                                            if let Some(editing) = custom_dialog.read().clone() {
                                                {
                                                    let initial = editing
                                                        .as_ref()
                                                        .and_then(|id| dialog_custom.iter().find(|d| d.id == *id).cloned());
                                                    let taken_ids: Vec<String> = dialog_custom
                                                        .iter()
                                                        .filter(|d| Some(&d.id) != editing.as_ref())
                                                        .map(|d| d.id.clone())
                                                        .collect();
                                                    let prefix = dialog_prefix.clone();
                                                    rsx! {
                                                        DiscoverCatalogModal {
                                                            initial,
                                                            taken_ids,
                                                            on_done: move |d: DiscoverCatalog| {
                                                                let mut list = parse_discover_catalogs(edit_form_values.peek().get(DISCOVER_CATALOGS_KEY)).unwrap_or_default();
                                                                match editing.as_ref().and_then(|id| list.iter().position(|c| c.id == *id)) {
                                                                    Some(i) => list[i] = d.clone(),
                                                                    None => list.push(d.clone()),
                                                                }
                                                                edit_form_values.write().insert(
                                                                    DISCOVER_CATALOGS_KEY.to_string(),
                                                                    serde_json::Value::String(discover_catalogs_text(&list)),
                                                                );
                                                                // A new catalog, or one whose id changed, is a new row:
                                                                // on, with the settings it had under its old id.
                                                                let new_cid = format!("{prefix}{}", d.id);
                                                                let mut settings = edit_catalog_settings.write();
                                                                let carried = editing
                                                                    .as_ref()
                                                                    .filter(|old| **old != d.id)
                                                                    .and_then(|old| settings.remove(&format!("{prefix}{old}")));
                                                                if let Some(carried) = carried {
                                                                    settings.insert(new_cid, carried);
                                                                } else {
                                                                    settings.entry(new_cid).or_insert(CatalogSettings {
                                                                        enabled: true,
                                                                        ..Default::default()
                                                                    });
                                                                }
                                                                custom_dialog.set(None);
                                                            },
                                                            on_cancel: move |_| custom_dialog.set(None),
                                                        }
                                                    }
                                                }
                                            }
                                            if let Some((cid, name)) = window_dialog.read().clone() {
                                                {
                                                    let initial = edit_catalog_settings.read().get(&cid).and_then(|c| c.window);
                                                    rsx! {
                                                        WindowModal {
                                                            name,
                                                            initial,
                                                            on_done: move |w: Option<YearlyWindow>| {
                                                                edit_catalog_settings.write().entry(cid.clone()).or_default().window = w;
                                                                window_dialog.set(None);
                                                            },
                                                            on_cancel: move |_| window_dialog.set(None),
                                                        }
                                                    }
                                                }
                                            }
                                        }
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
                                    disabled: *editing.read() || edit_name_input.read().trim().is_empty(),
                                    onclick: {
                                        let client = app_state.clone();
                                        move |_| {
                                            let name = edit_name_input.read().trim().to_string();
                                            if name.is_empty() { return; }
                                            let config: serde_json::Value = serde_json::Value::Object(
                                                edit_form_values.read().iter().map(|(k, v)| (k.clone(), v.clone())).collect()
                                            );
                                            // Build resources list from checkboxes.
                                            let resources: Vec<ResourceType> = edit_resources
                                                .read()
                                                .iter()
                                                .filter_map(|s| s.parse::<ResourceType>().ok())
                                                .collect();
                                            let types: Vec<remux_sdks::remux::MediaKind> = edit_types
                                                .read()
                                                .iter()
                                                .filter_map(|s| s.parse::<remux_sdks::remux::MediaKind>().ok())
                                                .collect();
                                            // Build catalog update payload.
                                            let catalog_updates: Vec<UpdateAddonCatalogRequest> = edit_catalog_settings
                                                .read()
                                                .iter()
                                                .map(|(catalog_id, c)| {
                                                    let tags: Vec<String> = c
                                                        .tags
                                                        .split(',')
                                                        .map(|t| t.trim().to_string())
                                                        .filter(|t| !t.is_empty())
                                                        .collect();
                                                    UpdateAddonCatalogRequest {
                                                        catalog_id: catalog_id.clone(),
                                                        enabled: c.enabled,
                                                        max_items: c.max_items.trim().parse::<i64>().ok().filter(|&n| n > 0),
                                                        tags: Some(tags),
                                                        collection: Some(c.collection),
                                                        window: c.window,
                                                    }
                                                })
                                                .collect();
                                            editing.set(true);
                                            let c = client.clone();
                                            let is_default = *edit_is_default.peek();
                                            let enabled = *edit_enabled.peek();
                                            let http_redirect_stream = *edit_http_redirect_stream.peek();
                                            let subtitle_extraction = *edit_subtitle_extraction.peek();
                                            let probe_on_scan = *edit_probe_on_scan.peek();
                                            let service_filter: Vec<String> = edit_service_filter
                                                .peek()
                                                .split(',')
                                                .map(|s| s.trim().to_lowercase())
                                                .filter(|s| !s.is_empty())
                                                .collect();
                                            spawn(async move {
                                                let payload = UpdateAddonRequest {
                                                    name: Some(name),
                                                    config: Some(config),
                                                    resources: Some(resources),
                                                    types: Some(types),
                                                    enabled: Some(enabled),
                                                    priority: None,
                                                    is_default: Some(is_default),
                                                    http_redirect_stream: Some(http_redirect_stream),
                                                    subtitle_extraction: Some(subtitle_extraction),
                                                    probe_on_scan: Some(probe_on_scan),
                                                    service_filter: Some(service_filter),
                                                };
                                                let addon_res = c.execute(UpdateAddon { id: edit_id, payload }).await;
                                                let cat_res = if !catalog_updates.is_empty() {
                                                    c.execute(UpdateAddonCatalogs { id: edit_id, payload: catalog_updates }).await.err()
                                                } else {
                                                    None
                                                };
                                                match (addon_res, cat_res) {
                                                    (Ok(_), None) => {
                                                        id_to_edit.set(None);
                                                        let v = *refresh.peek() + 1;
                                                        refresh.set(v);
                                                    }
                                                    (Ok(_), Some(e)) => {
                                                        error.set(Some(format!("Addon saved but catalog update failed: {e}")));
                                                        id_to_edit.set(None);
                                                        let v = *refresh.peek() + 1;
                                                        refresh.set(v);
                                                    }
                                                    (Err(e), _) => {
                                                        error.set(Some(format!("Failed to update addon: {e}")));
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
            }
        }

        if let Some((name, files)) = skipped_files.read().as_ref() {
            div { class: "modal-backdrop",
                div { class: "modal modal--wide",
                    div { class: "modal-header",
                        span { class: "modal-title", "Files left out of {name}" }
                    }
                    div { class: "modal-body",
                        if files.is_empty() {
                            EmptyState { message: "The last scan left no videos out." }
                        } else {
                            table { class: "list-table",
                                thead {
                                    tr {
                                        th { "File" }
                                        th { "Reason" }
                                    }
                                }
                                tbody {
                                    for file in files {
                                        tr { key: "{file.path}",
                                            td { class: "list-table-long", "{file.path}" }
                                            td { "{skip_reason_label(file.reason)}" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    div { class: "modal-footer",
                        button {
                            class: "btn btn-ghost",
                            onclick: move |_| skipped_files.set(None),
                            "Close"
                        }
                    }
                }
            }
        }

        if let Some(del_id) = *id_to_delete.read() {
            div { class: "modal-backdrop",
                div { class: "modal",
                    div { class: "modal-header",
                        span { class: "modal-title", "Delete Addon" }
                    }
                    div { class: "modal-body",
                        p { style: "font-size:.85rem", "Are you sure you want to delete this addon? Catalogs from this addon will be removed on the next import." }
                    }
                    div { class: "modal-footer",
                        button {
                            class: "btn btn-ghost",
                            onclick: move |_| id_to_delete.set(None),
                            "Cancel"
                        }
                        button {
                            class: "btn btn-primary",
                            disabled: *deleting.read(),
                            style: "background:var(--error);border-color:var(--error)",
                            onclick: {
                                let client = app_state.clone();
                                move |_| {
                                    deleting.set(true);
                                    let c = client.clone();
                                    spawn(async move {
                                        match c.execute(DeleteAddon { id: del_id }).await {
                                            Ok(_) => {
                                                id_to_delete.set(None);
                                                let v = *refresh.peek() + 1;
                                                refresh.set(v);
                                            }
                                            Err(e) => {
                                                error.set(Some(format!("Failed to delete addon: {e}")));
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

fn skip_reason_label(reason: SkipReason) -> &'static str {
    match reason {
        SkipReason::Episode => "Looks like an episode",
        SkipReason::NoEpisodeNumber => "No season or episode number",
        SkipReason::NoMatch => "No match with an IMDb id on TMDB",
        SkipReason::LookupFailed => "TMDB could not be reached",
    }
}

/// Generic form-field renderer driven by an [`AddonOption`] descriptor.
/// Stores the current value back into a shared `values` map keyed by option id.
/// The switches of an addon's resources: what it provides, then what it is told,
/// each group with its label and explanation.
fn resource_groups(
    options: Vec<ResourceType>,
    is_user_addon: bool,
) -> Vec<(&'static str, Option<String>, Vec<ResourceType>)> {
    let (shared, provided): (Vec<_>, Vec<_>) = options
        .into_iter()
        .partition(ResourceType::shares_activity);
    let who = if is_user_addon {
        "The addon only gets the activity of users who have it."
    } else {
        "This is a global addon, so it gets the activity of every user, without knowing whose it is. For a personal tracker like Trakt, add the addon on the User tab instead."
    };
    let sharing = format!(
        "Tells the addon what users watch, for example to keep a tracking service up to date.\n\n\
         Playback: what is played, paused and stopped, with the position.\n\n\
         Watched & watchlist: what is marked as watched or unwatched, and what is added to or removed from the watchlist.\n\n\
         {who}"
    );
    [
        ("Resources", None, provided),
        ("Share activity", Some(sharing), shared),
    ]
    .into_iter()
    .filter(|(.., options)| !options.is_empty())
    .collect()
}

#[component]
pub(crate) fn AddonOptionField(
    option: AddonOption,
    values: Signal<std::collections::HashMap<String, serde_json::Value>>,
) -> Element {
    let id = option
        .id
        .clone();
    let label = option
        .name
        .clone();
    let desc = option
        .description
        .clone();
    let id_change = id.clone();
    let id_check = id.clone();
    let id_num = id.clone();
    let id_pwd = id.clone();
    let id_text = id.clone();
    let id_select = id.clone();

    let current_str = values
        .read()
        .get(&id)
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| Some(v.to_string()))
        })
        .unwrap_or_default();
    let current_bool = values
        .read()
        .get(&id)
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let configure_url = (id == "manifest_url")
        .then(|| manifest_configure_url(&current_str))
        .flatten();

    if matches!(option.kind, AddonOptionType::Boolean) {
        return rsx! {
            ToggleRow {
                label,
                help: desc,
                checked: current_bool,
                on_change: move |v| {
                    let mut map = values.write();
                    map.insert(id_check.clone(), serde_json::Value::Bool(v));
                },
            }
        };
    }

    rsx! {
        div { class: "form-group",
            HelpLabel { label, help: desc }
            match &option.kind {
                AddonOptionType::Boolean => unreachable!(),
                AddonOptionType::Url | AddonOptionType::String => rsx! {
                    div {
                        style: "display:flex;gap:6px;align-items:center",
                        input {
                            class: "form-input",
                            style: "flex:1;min-width:0",
                            r#type: "text",
                            value: "{current_str}",
                            oninput: move |e| {
                                let mut map = values.write();
                                map.insert(id_change.clone(), serde_json::Value::String(e.value()));
                            },
                        }
                        if let Some(configure_url) = configure_url {
                            a {
                                class: "btn btn-secondary btn-sm",
                                href: "{configure_url}",
                                target: "_blank",
                                rel: "noopener noreferrer",
                                aria_label: "Open addon configuration",
                                title: "Open addon configuration",
                                Settings2 {
                                    size: "16px",
                                    "aria-hidden": "true",
                                }
                            }
                        }
                    }
                },
                AddonOptionType::Password => rsx! {
                    input {
                        class: "form-input",
                        r#type: "password",
                        value: "{current_str}",
                        oninput: move |e| {
                            let mut map = values.write();
                            map.insert(id_pwd.clone(), serde_json::Value::String(e.value()));
                        },
                    }
                },
                AddonOptionType::Textarea => rsx! {
                    textarea {
                        class: "form-input",
                        rows: 4,
                        oninput: move |e| {
                            let mut map = values.write();
                            map.insert(id_text.clone(), serde_json::Value::String(e.value()));
                        },
                        "{current_str}"
                    }
                },
                AddonOptionType::Number { .. } => rsx! {
                    input {
                        class: "form-input",
                        r#type: "number",
                        value: "{current_str}",
                        oninput: move |e| {
                            let mut map = values.write();
                            if let Ok(n) = e.value().parse::<i64>() {
                                map.insert(id_num.clone(), serde_json::json!(n));
                            }
                        },
                    }
                },
                AddonOptionType::Select { options } => rsx! {
                    select {
                        class: "form-input",
                        onchange: move |e| {
                            let mut map = values.write();
                            map.insert(id_select.clone(), serde_json::Value::String(e.value()));
                        },
                        for so in options.iter().cloned() {
                            option {
                                value: "{so.value}",
                                selected: current_str == so.value,
                                "{so.label}"
                            }
                        }
                    }
                },
                // Edited in the addon's catalog table.
                AddonOptionType::DiscoverCatalogs => rsx! {},
                AddonOptionType::MultiSelect { .. } => rsx! {
                    div { class: "field-hint", "(multi-select not yet supported in dashboard)" }
                },
                AddonOptionType::StringList => {
                    let id_list = id.clone();
                    let id_add = id.clone();
                    let current_list: Vec<String> = values
                        .read()
                        .get(&id)
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    rsx! {
                        div { class: "string-list-field",
                            for (i , item) in current_list.iter().enumerate() {
                                {
                                    let item = item.clone();
                                    let id_input = id_list.clone();
                                    let id_remove = id_list.clone();
                                    rsx! {
                                        div {
                                            class: "string-list-row",
                                            style: "display:flex;gap:6px;margin-bottom:4px",
                                            input {
                                                class: "form-input",
                                                r#type: "text",
                                                value: "{item}",
                                                oninput: move |e| {
                                                    let mut map = values.write();
                                                    let arr = map
                                                        .entry(id_input.clone())
                                                        .or_insert_with(|| serde_json::Value::Array(vec![]));
                                                    if let Some(arr) = arr.as_array_mut() {
                                                        if let Some(slot) = arr.get_mut(i) {
                                                            *slot = serde_json::Value::String(e.value());
                                                        }
                                                    }
                                                },
                                            }
                                            button {
                                                class: "btn btn-ghost btn-sm",
                                                r#type: "button",
                                                onclick: move |_| {
                                                    let mut map = values.write();
                                                    if let Some(arr) = map.get_mut(&id_remove) {
                                                        if let Some(arr) = arr.as_array_mut() {
                                                            if i < arr.len() {
                                                                arr.remove(i);
                                                            }
                                                        }
                                                    }
                                                },
                                                "×"
                                            }
                                        }
                                    }
                                }
                            }
                            button {
                                class: "btn btn-ghost btn-sm",
                                r#type: "button",
                                style: "margin-top:2px",
                                onclick: move |_| {
                                    let mut map = values.write();
                                    let arr = map
                                        .entry(id_add.clone())
                                        .or_insert_with(|| serde_json::Value::Array(vec![]));
                                    if let Some(arr) = arr.as_array_mut() {
                                        arr.push(serde_json::Value::String(String::new()));
                                    }
                                },
                                "+ Add"
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Builds the Stremio addon's configuration endpoint from its manifest URL.
///
/// Stremio addon manifests conventionally live at `/manifest.json`, while the
/// corresponding setup page is served from the same base path at `/configure`.
/// Query parameters and fragments are intentionally retained.
/// Starting form values for a new addon: each option's default, or for a
/// required select with none, its first choice, so what the dropdown shows is
/// what gets saved.
fn initial_option_values(
    options: &[AddonOption],
) -> std::collections::HashMap<String, serde_json::Value> {
    options
        .iter()
        .filter_map(|opt| {
            let value = match (&opt.default, &opt.kind) {
                (Some(default), _) => default.clone(),
                (None, AddonOptionType::Select { options: choices })
                    if opt.required =>
                {
                    serde_json::Value::String(
                        choices
                            .first()?
                            .value
                            .clone(),
                    )
                }
                _ => return None,
            };
            Some((
                opt.id
                    .clone(),
                value,
            ))
        })
        .collect()
}

fn manifest_configure_url(value: &str) -> Option<String> {
    let mut url = Url::parse(value.trim()).ok()?;
    let path = url
        .path()
        .trim_end_matches('/');
    let base = path
        .strip_suffix("/manifest.json")
        .or_else(|| path.strip_suffix("/configure"))
        .unwrap_or(path);
    let configure_path = if base.is_empty() {
        "/configure".to_string()
    } else {
        format!("{base}/configure")
    };
    url.set_path(&configure_path);
    Some(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::{initial_option_values, manifest_configure_url};
    use remux_sdks::remux::{AddonOption, AddonOptionType, AddonSelectOption};

    fn select(id: &str, required: bool, default: Option<&str>) -> AddonOption {
        AddonOption {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            required,
            default: default.map(|d| serde_json::json!(d)),
            kind: AddonOptionType::Select {
                options: vec![
                    AddonSelectOption {
                        label: "Movies".to_string(),
                        value: "movie".to_string(),
                    },
                    AddonSelectOption {
                        label: "Tracks".to_string(),
                        value: "track".to_string(),
                    },
                ],
            },
        }
    }

    #[test]
    fn required_select_without_default_starts_on_first_choice() {
        let values = initial_option_values(&[select("media_kind", true, None)]);
        assert_eq!(values["media_kind"], serde_json::json!("movie"));
    }

    #[test]
    fn explicit_default_wins_and_optional_select_stays_unset() {
        let values = initial_option_values(&[
            select("a", true, Some("track")),
            select("b", false, None),
        ]);
        assert_eq!(values["a"], serde_json::json!("track"));
        assert!(!values.contains_key("b"));
    }

    #[test]
    fn manifest_configure_url_replaces_manifest_path_and_preserves_query() {
        assert_eq!(
            manifest_configure_url(
                "https://example.test/addon/manifest.json?token=abc#settings"
            ),
            Some("https://example.test/addon/configure?token=abc#settings".to_string())
        );
    }

    #[test]
    fn manifest_configure_url_handles_root_and_existing_configure_paths() {
        assert_eq!(
            manifest_configure_url("https://example.test/manifest.json"),
            Some("https://example.test/configure".to_string())
        );
        assert_eq!(
            manifest_configure_url("https://example.test/addon/configure/"),
            Some("https://example.test/addon/configure".to_string())
        );
    }

    #[test]
    fn manifest_configure_url_returns_none_for_invalid_urls() {
        assert_eq!(manifest_configure_url("not a url"), None);
    }
}
