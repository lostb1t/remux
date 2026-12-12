use crate::{
    components::*,
    pages::{addons::AddonOptionField, streams::StreamFilterEditor},
    state::{fmt_datetime, AppState},
};
use dioxus::prelude::*;
use remux_sdks::remux::{
    AddonDto, AdminSetPassword, BeginTrackerDeviceCode, CollectionFilter,
    ConnectTrackerWithToken, CreateUser, CultureDto, DeleteUser, DisconnectTracker,
    FilterGroup, FilterMatchMode, FilterRule, GetCultures, GetUserAddons,
    GetUserTrackers, GetUsers, ListAddons, MediaTrackerEventKind, MediaTrackerStatus,
    PollTrackerDeviceCode, SetTrackerDefer, SetTrackerEvents, SetTrackerSkipSyncs,
    SetUserAddons, StreamFilter, StreamRule, SubtitleMode, TrackerAuthFlow,
    TrackerConnection, TrackerDeviceCode, TrackerDevicePollStatus, UpdateUser,
    UpdateUserConfiguration, UpdateUserPolicy, UserConfiguration,
    UserConfigurationRemux, UserDto,
};
use uuid::Uuid;

#[derive(Clone)]
pub enum UserFormMode {
    Create,
    Edit(UserDto),
}

impl PartialEq for UserFormMode {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Create, Self::Create) => true,
            (Self::Edit(a), Self::Edit(b)) => a.id == b.id,
            _ => false,
        }
    }
}

#[component]
pub fn UsersPage(app_state: AppState) -> Element {
    let mut users: Signal<Vec<UserDto>> = use_signal(Vec::new);
    let mut loading = use_signal(|| true);
    let mut error = use_signal(|| Option::<String>::None);
    let mut refresh = use_signal(|| 0_u32);
    let mut form_mode: Signal<Option<UserFormMode>> = use_signal(|| None);
    let mut confirm_delete: Signal<Option<(Uuid, String)>> = use_signal(|| None);

    // ID of the currently logged-in user (to disable self-delete)
    let self_id = app_state
        .server
        .user_id
        .clone();

    let app_state_effect = app_state.clone();
    use_effect(move || {
        let _r = *refresh.read();
        loading.set(true);
        let client = app_state_effect.clone();
        spawn(async move {
            match client
                .execute(GetUsers)
                .await
            {
                Ok(list) => {
                    users.set(list);
                    error.set(None);
                }
                Err(e) => error.set(Some(format!("Failed to load users: {e}"))),
            }
            loading.set(false);
        });
    });

    rsx! {
        div { class: "card",
            div { class: "card-header",
                span { class: "card-title", "Users" }
                button {
                    class: "btn btn-primary",
                    style: "height:32px;font-size:.68rem",
                    onclick: move |_| form_mode.set(Some(UserFormMode::Create)),
                    "+ New User"
                }
            }
            div { class: "card-body tight",
                if *loading.read() {
                    LoadingText {}
                } else if let Some(err) = error.read().as_ref() {
                    span { class: "loading-text", style: "color:var(--error)", "{err}" }
                } else if users.read().is_empty() {
                    EmptyState { message: "No users found" }
                } else {
                    div { class: "data-table-container",
                        div { class: "row-list",
                            for user in users.read().clone() {
                                {
                                    let is_self   = user.id.to_string() == self_id;
                                    let is_admin  = user.policy.is_administrator;
                                    let user_edit = user.clone();
                                    let user_id   = user.id;
                                    let user_name = user.name.clone();
                                    rsx! {
                                        div { class: "flex items-center border-b border-[var(--border)] hover:bg-[rgba(0,0,0,0.03)] even:bg-[rgba(0,0,0,0.02)] even:hover:bg-[rgba(0,0,0,0.03)]", key: "{user.id}",
                                            div { class: "flex-1 min-w-0 px-3 py-[10px]",
                                                div { class: "user-info",
                                                    span { class: "user-name", "{user.name}" }
                                                    if is_self {
                                                        span { class: "user-badge user-badge-self", "You" }
                                                    }
                                                    if is_admin {
                                                        span { class: "user-badge user-badge-admin", "Admin" }
                                                    }
                                                }
                                            }
                                            div { class: "shrink-0 px-3 py-[10px] flex items-center gap-2",
                                                button {
                                                    class: "btn btn-ghost",
                                                    style: "height:30px;font-size:.68rem;padding:0 10px",
                                                    onclick: move |_| form_mode.set(Some(UserFormMode::Edit(user_edit.clone()))),
                                                    "Edit"
                                                }
                                                button {
                                                    class: "btn btn-ghost",
                                                    style: "height:30px;font-size:.68rem;padding:0 10px;color:var(--error);border-color:var(--error)",
                                                    disabled: is_self,
                                                    onclick: move |_| confirm_delete.set(Some((user_id, user_name.clone()))),
                                                    "Delete"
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
        }

        if let Some((user_id, name)) = confirm_delete.read().clone() {
            ConfirmDialog {
                message: format!("Are you sure you want to delete user \"{name}\"? This cannot be undone."),
                on_confirm: {
                    let client = app_state.clone();
                    move |_| {
                        let client = client.clone();
                        confirm_delete.set(None);
                        spawn(async move {
                            match client.execute(DeleteUser { user_id }).await {
                                Ok(_) => {}
                                Err(e) => error.set(Some(format!("Failed to delete user: {e}"))),
                            }
                            let v = *refresh.peek() + 1;
                            refresh.set(v);
                        });
                    }
                },
                on_cancel: move |_| confirm_delete.set(None),
            }
        }

        if let Some(mode) = form_mode.read().clone() {
            div { class: "modal-backdrop",
                div { class: "modal modal--filters",
                    UserForm {
                        mode,
                        app_state: app_state.clone(),
                        on_done: move |_| {
                            form_mode.set(None);
                            let v = *refresh.peek() + 1;
                            refresh.set(v);
                        },
                        on_cancel: move |_| form_mode.set(None),
                    }
                }
            }
        }
    }
}

#[component]
pub fn UserForm(
    mode: UserFormMode,
    app_state: AppState,
    on_done: EventHandler,
    on_cancel: EventHandler,
) -> Element {
    let is_edit = matches!(mode, UserFormMode::Edit(_));
    let existing: Option<UserDto> = match &mode {
        UserFormMode::Edit(u) => Some(u.clone()),
        UserFormMode::Create => None,
    };

    let mut username = use_signal(|| {
        existing
            .as_ref()
            .map(|u| {
                u.name
                    .clone()
            })
            .unwrap_or_default()
    });
    let mut is_admin = use_signal(|| {
        existing
            .as_ref()
            .map(|u| {
                u.policy
                    .is_administrator
            })
            .unwrap_or(false)
    });
    let mut password = use_signal(String::new);
    let mut password2 = use_signal(String::new);
    let mut saving = use_signal(|| false);
    let mut err = use_signal(|| Option::<String>::None);
    let fr_match: Signal<FilterMatchMode> = use_signal(|| {
        existing
            .as_ref()
            .and_then(|u| {
                u.policy
                    .filter_rules
                    .as_ref()
            })
            .map(|f| {
                f.match_mode
                    .clone()
            })
            .unwrap_or(FilterMatchMode::All)
    });
    // Collection rules (which collections the user sees) are edited apart from
    // the media filters; they are stored together in the policy's one filter.
    let (media_groups, collection_rules) = split_collection_rules(
        existing
            .as_ref()
            .and_then(|u| {
                u.policy
                    .filter_rules
                    .as_ref()
            }),
    );
    let fr_groups: Signal<Vec<FilterGroup>> = use_signal(|| media_groups);
    let cf_rules: Signal<Vec<FilterRule>> = use_signal(|| collection_rules);
    let sf_stream_match: Signal<FilterMatchMode> = use_signal(|| {
        existing
            .as_ref()
            .and_then(|u| {
                u.policy
                    .stream_filter
                    .as_ref()
            })
            .map(|f| {
                f.match_mode
                    .clone()
            })
            .unwrap_or(FilterMatchMode::All)
    });
    let sf_stream_rules: Signal<Vec<StreamRule>> = use_signal(|| {
        existing
            .as_ref()
            .and_then(|u| {
                u.policy
                    .stream_filter
                    .as_ref()
            })
            .map(|f| {
                f.rules
                    .clone()
            })
            .unwrap_or_default()
    });
    let mut enable_remote_search = use_signal(|| {
        existing
            .as_ref()
            .map(|u| {
                u.policy
                    .enable_remote_search
            })
            .unwrap_or(true)
    });
    let mut max_active_sessions: Signal<i64> = use_signal(|| {
        existing
            .as_ref()
            .map(|u| {
                u.policy
                    .max_active_sessions
            })
            .unwrap_or(0)
    });
    let mut enable_video_transcoding = use_signal(|| {
        existing
            .as_ref()
            .map(|u| {
                u.policy
                    .enable_video_playback_transcoding
            })
            .unwrap_or(true)
    });
    let mut enable_audio_transcoding = use_signal(|| {
        existing
            .as_ref()
            .map(|u| {
                u.policy
                    .enable_audio_playback_transcoding
            })
            .unwrap_or(true)
    });
    let mut enable_remuxing = use_signal(|| {
        existing
            .as_ref()
            .map(|u| {
                u.policy
                    .enable_playback_remuxing
            })
            .unwrap_or(true)
    });
    let mut enable_media_playback = use_signal(|| {
        existing
            .as_ref()
            .map(|u| {
                u.policy
                    .enable_media_playback
            })
            .unwrap_or(true)
    });
    let mut enable_content_downloading = use_signal(|| {
        existing
            .as_ref()
            .map(|u| {
                u.policy
                    .enable_content_downloading
            })
            .unwrap_or(true)
    });
    let mut subtitle_mode = use_signal(|| {
        existing
            .as_ref()
            .and_then(|u| {
                u.configuration
                    .as_ref()
            })
            .map(|c| {
                c.subtitle_mode
                    .clone()
            })
            .unwrap_or(SubtitleMode::Default)
    });
    let mut subtitle_language = use_signal(|| {
        existing
            .as_ref()
            .and_then(|u| {
                u.configuration
                    .as_ref()
            })
            .and_then(|c| {
                c.subtitle_language_preference
                    .clone()
            })
            .unwrap_or_default()
    });
    let mut metadata_language = use_signal(|| {
        existing
            .as_ref()
            .and_then(|u| {
                u.configuration
                    .as_ref()
            })
            .and_then(|c| {
                c.remux
                    .as_ref()
            })
            .and_then(|r| {
                r.metadata_language
                    .as_ref()
            })
            .map(ToString::to_string)
            .unwrap_or_default()
    });
    let mut cultures: Signal<Vec<CultureDto>> = use_signal(Vec::new);
    let cultures_client = app_state.clone();
    use_effect(move || {
        let c = cultures_client.clone();
        spawn(async move {
            if let Ok(list) = c
                .execute(GetCultures)
                .await
            {
                cultures.set(list);
            }
        });
    });

    // Addon override state — edit only.
    // Each entry is (addon_id, enabled). Order is the user-defined priority.
    // None = no override (use default list).
    let mut all_addons: Signal<Vec<AddonDto>> = use_signal(Vec::new);
    let mut addon_override: Signal<Option<Vec<(Uuid, bool)>>> = use_signal(|| None);
    let edit_user_id = existing
        .as_ref()
        .map(|u| u.id);
    let addon_client = app_state.clone();
    use_effect(move || {
        let Some(uid) = edit_user_id else {
            return;
        };
        let c = addon_client.clone();
        spawn(async move {
            let (addons_res, override_res) = futures::join!(
                c.execute(ListAddons),
                c.execute(GetUserAddons { user_id: uid }),
            );
            if let Ok(ref a) = addons_res {
                all_addons.set(a.clone());
            }
            if let Ok(enabled_ids) = override_res {
                if !enabled_ids.is_empty() {
                    // Reconstruct full ordered list: enabled IDs in saved order,
                    // then any addons not in the saved list appended (disabled).
                    let addons = addons_res.unwrap_or_default();
                    let mut ordered: Vec<(Uuid, bool)> = enabled_ids
                        .iter()
                        .filter_map(|id| {
                            addons
                                .iter()
                                .find(|a| a.id == *id)
                                .map(|a| (a.id, true))
                        })
                        .collect();
                    // Addons not in the saved list are appended as unchecked — the user
                    // hasn't opted them into their custom list.
                    for a in &addons {
                        if !enabled_ids.contains(&a.id) {
                            ordered.push((a.id, false));
                        }
                    }
                    // Always ensure system addons are marked enabled.
                    for entry in ordered.iter_mut() {
                        if addons
                            .iter()
                            .any(|a| a.id == entry.0 && a.system)
                        {
                            entry.1 = true;
                        }
                    }
                    addon_override.set(Some(ordered));
                }
            }
        });
    });

    let trackers_client = app_state.clone();
    let on_submit = move |e: Event<FormData>| {
        e.prevent_default();
        let pw = password
            .peek()
            .clone();
        let pw2 = password2
            .peek()
            .clone();
        if !pw.is_empty() && pw != pw2 {
            err.set(Some("Passwords do not match".into()));
            return;
        }
        if !is_edit && pw.is_empty() {
            err.set(Some("Password is required".into()));
            return;
        }

        let client = app_state.clone();
        let name = username
            .peek()
            .clone();
        let admin = *is_admin.peek();
        let user_dto = existing.clone();
        let groups_snapshot = fr_groups
            .peek()
            .clone();
        let collection_rules_snapshot = cf_rules
            .peek()
            .clone();
        let match_snapshot = fr_match
            .peek()
            .clone();
        let stream_rules_snapshot = sf_stream_rules
            .peek()
            .clone();
        let stream_match_snapshot = sf_stream_match
            .peek()
            .clone();
        let remote_search_snapshot = *enable_remote_search.peek();
        let max_sessions_snapshot = *max_active_sessions.peek();
        let video_transcoding_snapshot = *enable_video_transcoding.peek();
        let audio_transcoding_snapshot = *enable_audio_transcoding.peek();
        let remuxing_snapshot = *enable_remuxing.peek();
        let media_playback_snapshot = *enable_media_playback.peek();
        let content_downloading_snapshot = *enable_content_downloading.peek();
        let addon_override_snapshot = addon_override
            .peek()
            .clone();
        // Only save addon override when the addon list loaded successfully.
        // If it failed, all_addons is empty and we must not POST [] (which would clear the override).
        let addons_loaded = !all_addons
            .peek()
            .is_empty();
        let subtitle_mode_snapshot = subtitle_mode
            .peek()
            .clone();
        let subtitle_language_snapshot = subtitle_language
            .peek()
            .clone();
        let metadata_language_snapshot = metadata_language
            .peek()
            .clone();

        saving.set(true);
        err.set(None);
        spawn(async move {
            let groups_snapshot =
                merge_collection_rules(groups_snapshot, collection_rules_snapshot);
            let has_rules = groups_snapshot
                .iter()
                .any(|g| {
                    !g.rules
                        .is_empty()
                });
            let filter_rules = if has_rules {
                Some(CollectionFilter {
                    match_mode: match_snapshot,
                    groups: groups_snapshot,
                })
            } else {
                None
            };
            let stream_filter = if stream_rules_snapshot.is_empty() {
                None
            } else {
                Some(StreamFilter {
                    match_mode: stream_match_snapshot,
                    rules: stream_rules_snapshot,
                })
            };
            let result: Result<(), remux_sdks::ClientError> = async {
                if is_edit {
                    let user = user_dto
                        .as_ref()
                        .unwrap();
                    // Update username
                    let mut updated = user.clone();
                    updated.name = name;
                    client
                        .execute(UpdateUser {
                            user_id: user.id,
                            dto: updated,
                        })
                        .await?;
                    // Update admin flag and filter rules
                    let mut policy = user
                        .policy
                        .clone();
                    policy.is_administrator = admin;
                    policy.filter_rules = filter_rules.clone();
                    policy.stream_filter = stream_filter.clone();
                    policy.enable_remote_search = remote_search_snapshot;
                    policy.max_active_sessions = max_sessions_snapshot;
                    policy.enable_video_playback_transcoding =
                        video_transcoding_snapshot;
                    policy.enable_audio_playback_transcoding =
                        audio_transcoding_snapshot;
                    policy.enable_playback_remuxing = remuxing_snapshot;
                    policy.enable_media_playback = media_playback_snapshot;
                    policy.enable_content_downloading = content_downloading_snapshot;
                    client
                        .execute(UpdateUserPolicy {
                            user_id: user.id,
                            policy,
                        })
                        .await?;
                    // Change password only if provided
                    if !pw.is_empty() {
                        client
                            .execute(AdminSetPassword {
                                user_id: user.id,
                                new_pw: pw,
                            })
                            .await?;
                    }
                    // Save addon override only when the addon list loaded successfully.
                    if addons_loaded {
                        let ids: Vec<Uuid> = addon_override_snapshot
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|(_, enabled)| *enabled)
                            .map(|(id, _)| id)
                            .collect();
                        client
                            .execute(SetUserAddons {
                                user_id: user.id,
                                addon_ids: ids,
                            })
                            .await?;
                    }
                    // Update subtitle preferences
                    let mut cfg = user
                        .configuration
                        .clone()
                        .unwrap_or_default();
                    cfg.subtitle_mode = subtitle_mode_snapshot;
                    cfg.subtitle_language_preference =
                        if subtitle_language_snapshot.is_empty() {
                            None
                        } else {
                            Some(subtitle_language_snapshot)
                        };
                    // Sent even when unset: that clears the stored language,
                    // while an absent `remux` object keeps it.
                    cfg.remux = Some(UserConfigurationRemux {
                        metadata_language: metadata_language_snapshot
                            .parse()
                            .ok(),
                    });
                    client
                        .execute(UpdateUserConfiguration {
                            user_id: user.id,
                            config: cfg,
                        })
                        .await?;
                } else {
                    // Create user
                    let new_user = client
                        .execute(CreateUser { name, password: pw })
                        .await?;
                    if admin
                        || filter_rules.is_some()
                        || stream_filter.is_some()
                        || !remote_search_snapshot
                        || max_sessions_snapshot > 0
                        || !video_transcoding_snapshot
                        || !audio_transcoding_snapshot
                        || !remuxing_snapshot
                        || !media_playback_snapshot
                        || !content_downloading_snapshot
                    {
                        let mut policy = new_user
                            .policy
                            .clone();
                        policy.is_administrator = admin;
                        policy.filter_rules = filter_rules.clone();
                        policy.stream_filter = stream_filter.clone();
                        policy.enable_remote_search = remote_search_snapshot;
                        policy.max_active_sessions = max_sessions_snapshot;
                        policy.enable_video_playback_transcoding =
                            video_transcoding_snapshot;
                        policy.enable_audio_playback_transcoding =
                            audio_transcoding_snapshot;
                        policy.enable_playback_remuxing = remuxing_snapshot;
                        policy.enable_media_playback = media_playback_snapshot;
                        policy.enable_content_downloading =
                            content_downloading_snapshot;
                        client
                            .execute(UpdateUserPolicy {
                                user_id: new_user.id,
                                policy,
                            })
                            .await?;
                    }
                    // Set subtitle preferences on new user
                    let mut cfg = UserConfiguration::default();
                    cfg.subtitle_mode = subtitle_mode_snapshot;
                    cfg.subtitle_language_preference =
                        if subtitle_language_snapshot.is_empty() {
                            None
                        } else {
                            Some(subtitle_language_snapshot)
                        };
                    if let Ok(language) = metadata_language_snapshot.parse() {
                        cfg.remux = Some(UserConfigurationRemux {
                            metadata_language: Some(language),
                        });
                    }
                    if cfg.subtitle_mode != SubtitleMode::Default
                        || cfg
                            .subtitle_language_preference
                            .is_some()
                        || cfg
                            .remux
                            .is_some()
                    {
                        client
                            .execute(UpdateUserConfiguration {
                                user_id: new_user.id,
                                config: cfg,
                            })
                            .await?;
                    }
                }
                Ok(())
            }
            .await;

            match result {
                Ok(_) => on_done.call(()),
                Err(e) => {
                    err.set(Some(e.user_message()));
                    saving.set(false);
                }
            }
        });
    };

    rsx! {
        p { class: "modal-title",
            if is_edit { "Edit User" } else { "New User" }
        }

        form {
            onsubmit: on_submit,
            style: "display:flex;flex-direction:column;gap:14px",

            div { class: "field",
                label { class: "field-label", r#for: "u-name", "Username" }
                input {
                    id: "u-name",
                    r#type: "text",
                    class: "field-input",
                    required: true,
                    value: "{username}",
                    oninput: move |e| username.set(e.value()),
                }
            }

            div { class: "field",
                label { class: "field-label", r#for: "u-pw",
                    if is_edit { "New Password" } else { "Password" }
                }
                input {
                    id: "u-pw",
                    r#type: "password",
                    class: "field-input",
                    required: !is_edit,
                    placeholder: if is_edit { "Leave blank to keep current" } else { "" },
                    value: "{password}",
                    oninput: move |e| password.set(e.value()),
                }
            }

            if !password.read().is_empty() || !is_edit {
                div { class: "field",
                    label { class: "field-label", r#for: "u-pw2", "Confirm Password" }
                    input {
                        id: "u-pw2",
                        r#type: "password",
                        class: "field-input",
                        required: !is_edit,
                        value: "{password2}",
                        oninput: move |e| password2.set(e.value()),
                    }
                }
            }

            ToggleRow {
                label: "Administrator",
                checked: *is_admin.read(),
                on_change: move |v| is_admin.set(v),
            }

            ToggleRow {
                label: "Allow Remote Search",
                checked: *enable_remote_search.read(),
                on_change: move |v| enable_remote_search.set(v),
            }

            ToggleRow {
                label: "Allow Media Playback",
                checked: *enable_media_playback.read(),
                on_change: move |v| enable_media_playback.set(v),
            }

            ToggleRow {
                label: "Allow Video Transcoding",
                checked: *enable_video_transcoding.read(),
                on_change: move |v| enable_video_transcoding.set(v),
            }

            ToggleRow {
                label: "Allow Audio Transcoding",
                checked: *enable_audio_transcoding.read(),
                on_change: move |v| enable_audio_transcoding.set(v),
            }

            ToggleRow {
                label: "Allow Remuxing",
                checked: *enable_remuxing.read(),
                on_change: move |v| enable_remuxing.set(v),
            }

            ToggleRow {
                label: "Allow media downloads",
                checked: *enable_content_downloading.read(),
                on_change: move |v| enable_content_downloading.set(v),
            }

            div { class: "field",
                label { class: "field-label", r#for: "u-max-streams", "Max Concurrent Streams" }
                input {
                    id: "u-max-streams",
                    r#type: "number",
                    class: "field-input",
                    min: "1",
                    placeholder: "Unlimited",
                    value: if *max_active_sessions.read() > 0 { max_active_sessions.read().to_string() } else { String::new() },
                    oninput: move |e| {
                        let v = e.value();
                        max_active_sessions.set(
                            v.parse::<i64>().map(|n| n.max(1)).unwrap_or(0)
                        );
                    },
                }
                span { class: "field-hint", "Leave blank for unlimited" }
            }

            if is_edit && !all_addons.read().is_empty() {
                div { class: "field",
                    ToggleRow {
                        label: "Custom Addon List",
                        description: "Override which addons run for this user and in what order. System addons always run regardless.",
                        checked: addon_override.read().is_some(),
                        on_change: move |v| {
                            if v {
                                let entries = all_addons.read().iter()
                                    .map(|a| (a.id, a.is_default || a.system))
                                    .collect();
                                addon_override.set(Some(entries));
                            } else {
                                addon_override.set(None);
                            }
                        },
                    }
                    if addon_override.read().is_some() {
                        {
                            let entries = addon_override.read().clone().unwrap_or_default();
                            let total = entries.len();
                            rsx! {
                                div { style: "display:flex;flex-direction:column;gap:2px;margin-top:8px",
                                    for (idx, (aid, enabled)) in entries.iter().enumerate() {
                                        {
                                            let aid = *aid;
                                            let enabled = *enabled;
                                            let is_system = all_addons.read().iter()
                                                .find(|a| a.id == aid)
                                                .map(|a| a.system)
                                                .unwrap_or(false);
                                            let addon_info = all_addons.read().iter()
                                                .find(|a| a.id == aid)
                                                .cloned();
                                            let name = addon_info.as_ref().map(|a| a.name.clone()).unwrap_or_default();
                                            let kind = addon_info.as_ref().map(|a| a.kind.clone()).unwrap_or_default();
                                            let resources = addon_info.as_ref().map(|a| a.supported_resources_user.clone()).unwrap_or_default();
                                            let display_types = addon_info.as_ref().map(|a| a.supported_types_user.clone()).unwrap_or_default();
                                            rsx! {
                                                div {
                                                    key: "{aid}",
                                                    style: if enabled { "display:flex;gap:6px;padding:6px 0;border-bottom:1px solid var(--border)" } else { "display:flex;gap:6px;padding:6px 0;border-bottom:1px solid var(--border);opacity:.4" },
                                                    // Checkbox / lock
                                                    div { style: "padding-top:2px",
                                                        if is_system {
                                                            span { style: "font-size:.65rem;color:var(--text-dim)", "🔒" }
                                                        } else {
                                                            Switch {
                                                                checked: enabled,
                                                                on_change: move |v| {
                                                                    let mut ov = addon_override.write();
                                                                    if let Some(ref mut list) = *ov {
                                                                        if let Some(entry) = list.iter_mut().find(|(id, _)| *id == aid) {
                                                                            entry.1 = v;
                                                                        }
                                                                    }
                                                                },
                                                            }
                                                        }
                                                    }
                                                    // Name + badges stacked
                                                    div { style: "flex:1;display:flex;flex-direction:column;gap:3px;min-width:0",
                                                        div { style: "display:flex;align-items:center;gap:6px",
                                                            span { style: "font-size:.8rem;font-weight:600;white-space:nowrap;overflow:hidden;text-overflow:ellipsis", "{name}" }
                                                            span { class: "addon-card-kind", style: "font-size:.6rem", "{kind}" }
                                                        }
                                                        div { class: "addon-kind-card-badges",
                                                            for res in resources.iter() {
                                                                span { class: "addon-kind-badge", "{res}" }
                                                            }
                                                            for t in display_types.iter() {
                                                                span { class: "addon-kind-type", "{t}" }
                                                            }
                                                        }
                                                    }
                                                    // Reorder buttons
                                                    div { style: "display:flex;flex-direction:column;gap:1px",
                                                        button {
                                                            r#type: "button",
                                                            class: "btn btn-ghost",
                                                            style: "padding:0 4px;height:16px;font-size:.6rem;line-height:1",
                                                            disabled: idx == 0,
                                                            onclick: move |_| {
                                                                let mut ov = addon_override.write();
                                                                if let Some(ref mut list) = *ov {
                                                                    if idx > 0 { list.swap(idx - 1, idx); }
                                                                }
                                                            },
                                                            "↑"
                                                        }
                                                        button {
                                                            r#type: "button",
                                                            class: "btn btn-ghost",
                                                            style: "padding:0 4px;height:16px;font-size:.6rem;line-height:1",
                                                            disabled: idx == total - 1,
                                                            onclick: move |_| {
                                                                let mut ov = addon_override.write();
                                                                if let Some(ref mut list) = *ov {
                                                                    if idx < list.len() - 1 { list.swap(idx, idx + 1); }
                                                                }
                                                            },
                                                            "↓"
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
                }
            }

            div { class: "field",
                label { class: "field-label", r#for: "u-subtitle-mode", "Subtitle Mode" }
                select {
                    id: "u-subtitle-mode",
                    class: "field-input",
                    value: match *subtitle_mode.read() {
                        SubtitleMode::Default => "Default",
                        SubtitleMode::Always => "Always",
                        SubtitleMode::Smart => "Smart",
                        SubtitleMode::OnlyForced => "OnlyForced",
                        SubtitleMode::None => "None",
                    },
                    onchange: move |e| {
                        let v = match e.value().as_str() {
                            "Always" => SubtitleMode::Always,
                            "Smart" => SubtitleMode::Smart,
                            "OnlyForced" => SubtitleMode::OnlyForced,
                            "None" => SubtitleMode::None,
                            _ => SubtitleMode::Default,
                        };
                        subtitle_mode.set(v);
                    },
                    option { value: "Default", "Default" }
                    option { value: "Always", "Always" }
                    option { value: "Smart", "Smart" }
                    option { value: "OnlyForced", "Only Forced" }
                    option { value: "None", "None" }
                }
                span { class: "field-hint",
                    "Always: auto-enable subtitles. Smart: only when audio language differs."
                }
            }

            div { class: "field",
                label { class: "field-label", r#for: "u-subtitle-lang", "Subtitle Language" }
                input {
                    id: "u-subtitle-lang",
                    r#type: "text",
                    class: "field-input",
                    placeholder: "e.g. eng",
                    value: "{subtitle_language}",
                    oninput: move |e| subtitle_language.set(e.value()),
                }
                span { class: "field-hint", "ISO 639-2 language code. Leave blank to use server default." }
            }

            div { class: "field",
                label { class: "field-label", r#for: "u-metadata-lang", "Metadata Language" }
                select {
                    id: "u-metadata-lang",
                    class: "field-input",
                    value: "{metadata_language}",
                    onchange: move |e| metadata_language.set(e.value()),
                    option { value: "", selected: metadata_language.read().is_empty(), "Server default" }
                    // A value set through the API that the list doesn't offer
                    // (e.g. "pt-br") stays selectable so saving keeps it.
                    if !metadata_language.read().is_empty()
                        && !cultures
                            .read()
                            .iter()
                            .any(|c| c.two_letter_iso_language_name == *metadata_language.read())
                    {
                        option { value: "{metadata_language}", selected: true, "{metadata_language}" }
                    }
                    for culture in cultures.read().iter() {
                        option {
                            value: "{culture.two_letter_iso_language_name}",
                            selected: metadata_language.read().as_str() == culture.two_letter_iso_language_name,
                            "{culture.display_name} ({culture.two_letter_iso_language_name})"
                        }
                    }
                }
                span { class: "field-hint",
                    "Language of the titles, descriptions and genres this user sees and searches. Server default uses the server's metadata language."
                }
            }

            FilterRuleEditor {
                match_mode: fr_match,
                groups: fr_groups,
                hidden_fields: vec!["collection_id", "collection_tag", "for_you", "recent_seed"],
            }
            CollectionRuleEditor {
                rules: cf_rules,
                hint: "Choose which collections this user sees in their library, by collection or by tag. Items in a hidden collection stay visible everywhere else.",
                fields: vec!["collection_id", "collection_tag"],
            }

            div { style: "margin-top:10px",
                StreamFilterEditor {
                    match_mode: sf_stream_match,
                    rules: sf_stream_rules,
                    addons: all_addons,
                }
            }

            if let Some(e) = err.read().as_ref() {
                ErrorAlert { message: e.clone() }
            }

            FormActions {
                button {
                    r#type: "button",
                    class: "btn btn-ghost",
                    onclick: move |_| on_cancel.call(()),
                    "Cancel"
                }
                button {
                    r#type: "submit",
                    class: "btn btn-primary",
                    disabled: *saving.read(),
                    if *saving.read() { "Saving…" } else { "Save" }
                }
            }
        }

        // Outside the form: these apply at once, and Enter in a token field
        // must not save the user.
        if let Some(user_id) = edit_user_id {
            UserTrackers { app_state: trackers_client, user_id }
        }
    }
}

/// The user's tracking services (#207), one row per enabled tracker addon:
/// its state, connect or reconnect, disconnect, and what it is sent.
#[component]
fn UserTrackers(app_state: AppState, user_id: Uuid) -> Element {
    let mut trackers: Signal<Vec<TrackerConnection>> = use_signal(Vec::new);
    let mut err = use_signal(|| Option::<String>::None);
    let mut refresh = use_signal(|| 0_u32);
    let mut connecting: Signal<Option<Uuid>> = use_signal(|| None);
    let mut confirm_disconnect: Signal<Option<(Uuid, String)>> = use_signal(|| None);

    let list_client = app_state.clone();
    use_effect(move || {
        let _r = *refresh.read();
        let c = list_client.clone();
        spawn(async move {
            match c
                .execute(GetUserTrackers { user_id })
                .await
            {
                Ok(list) => trackers.set(list),
                Err(e) => err.set(Some(format!(
                    "Failed to load trackers: {}",
                    e.user_message()
                ))),
            }
        });
    });

    if trackers
        .read()
        .is_empty()
        && err
            .read()
            .is_none()
    {
        return rsx! {};
    }

    let events_client = app_state.clone();
    let disconnect_client = app_state.clone();
    rsx! {
        div { class: "field", style: "margin-top:18px;padding-top:14px;border-top:1px solid var(--border)",
            span { class: "field-label", "Tracking" }
            span { class: "field-hint", "Changes here apply at once." }
            if let Some(e) = err.read().as_ref() {
                ErrorAlert { message: e.clone() }
            }
            for t in trackers.read().clone() {
                {
                    let id = t.addon_id;
                    let name = t.name.clone();
                    let connected = t.status != MediaTrackerStatus::Disconnected;
                    let can_connect = matches!(t.auth_flow, TrackerAuthFlow::Token | TrackerAuthFlow::OAuthDeviceCode);
                    let (state, color) = tracker_state(t.status);
                    let events_client = events_client.clone();
                    rsx! {
                        div {
                            key: "{id}",
                            style: "display:flex;flex-direction:column;gap:4px;padding:8px 0;border-bottom:1px solid var(--border)",
                            div { style: "display:flex;align-items:center;gap:8px",
                                span { style: "flex:1;font-size:.8rem;font-weight:600", "{t.name}" }
                                span { style: "font-size:.7rem;color:{color}", "{state}" }
                                if can_connect {
                                    button {
                                        r#type: "button",
                                        class: "btn btn-ghost",
                                        style: "height:28px;font-size:.65rem;padding:0 8px",
                                        onclick: move |_| connecting.set(Some(id)),
                                        if connected { "Reconnect" } else { "Connect" }
                                    }
                                }
                                if connected {
                                    button {
                                        r#type: "button",
                                        class: "btn btn-ghost",
                                        style: "height:28px;font-size:.65rem;padding:0 8px;color:var(--error);border-color:var(--error)",
                                        onclick: move |_| confirm_disconnect.set(Some((id, name.clone()))),
                                        "Disconnect"
                                    }
                                }
                            }
                            if let Some(at) = t.last_success_at {
                                span { class: "field-hint", "Last synced {fmt_datetime(at)}" }
                            }
                            if let (Some(at), Some(msg)) = (t.last_error_at, t.last_error.as_ref()) {
                                span { class: "field-hint", style: "color:var(--error)", "Last error {fmt_datetime(at)}: {msg}" }
                            }
                            if *connecting.read() == Some(id) {
                                TrackerConnect {
                                    app_state: app_state.clone(),
                                    user_id,
                                    tracker: t.clone(),
                                    on_connected: move |c: TrackerConnection| {
                                        if let Some(row) = trackers.write().iter_mut().find(|r| r.addon_id == c.addon_id) {
                                            *row = c;
                                        }
                                        connecting.set(None);
                                    },
                                    on_cancel: move |_| connecting.set(None),
                                }
                            } else if connected {
                                for kind in t.supported_events.clone() {
                                    {
                                        let on = t.event_filters.contains(&kind);
                                        let filters = t.event_filters.clone();
                                        let client = events_client.clone();
                                        rsx! {
                                            ToggleRow {
                                                label: format!("Send {}", event_label(kind)),
                                                checked: on,
                                                on_change: move |v| {
                                                    let client = client.clone();
                                                    let event_filters = with_event(&filters, kind, v);
                                                    spawn(async move {
                                                        match client
                                                            .execute(SetTrackerEvents { user_id, addon_id: id, event_filters })
                                                            .await
                                                        {
                                                            Ok(c) => {
                                                                if let Some(row) = trackers.write().iter_mut().find(|r| r.addon_id == c.addon_id) {
                                                                    *row = c;
                                                                }
                                                            }
                                                            Err(e) => err.set(Some(format!("Failed to save: {}", e.user_message()))),
                                                        }
                                                    });
                                                },
                                            }
                                        }
                                    }
                                }
                                if t.can_defer && t.defer_minutes > 0 {
                                    {
                                        let client = events_client.clone();
                                        rsx! {
                                            ToggleRow {
                                                label: "Leave out watches an app syncs from offline",
                                                checked: t.skip_syncs,
                                                on_change: move |v: bool| {
                                                    let client = client.clone();
                                                    spawn(async move {
                                                        match client
                                                            .execute(SetTrackerSkipSyncs { user_id, addon_id: id, skip_syncs: v })
                                                            .await
                                                        {
                                                            Ok(c) => {
                                                                if let Some(row) = trackers.write().iter_mut().find(|r| r.addon_id == c.addon_id) {
                                                                    *row = c;
                                                                }
                                                            }
                                                            Err(e) => err.set(Some(format!("Failed to save: {}", e.user_message()))),
                                                        }
                                                    });
                                                },
                                            }
                                        }
                                    }
                                }
                                if t.can_defer {
                                    {
                                        let client = events_client.clone();
                                        rsx! {
                                            ToggleRow {
                                                label: "Hold finished watches 5 minutes, skip any another app reported",
                                                checked: t.defer_minutes > 0,
                                                on_change: move |v: bool| {
                                                    let client = client.clone();
                                                    let defer_minutes = if v { 5 } else { 0 };
                                                    spawn(async move {
                                                        match client
                                                            .execute(SetTrackerDefer { user_id, addon_id: id, defer_minutes })
                                                            .await
                                                        {
                                                            Ok(c) => {
                                                                if let Some(row) = trackers.write().iter_mut().find(|r| r.addon_id == c.addon_id) {
                                                                    *row = c;
                                                                }
                                                            }
                                                            Err(e) => err.set(Some(format!("Failed to save: {}", e.user_message()))),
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
                }
            }
        }

        if let Some((addon_id, name)) = confirm_disconnect.read().clone() {
            ConfirmDialog {
                message: format!("Disconnect {name}? Nothing is imported from it or sent to it until it is connected again."),
                on_confirm: move |_| {
                    let client = disconnect_client.clone();
                    confirm_disconnect.set(None);
                    spawn(async move {
                        if let Err(e) = client.execute(DisconnectTracker { user_id, addon_id }).await {
                            err.set(Some(format!("Failed to disconnect: {}", e.user_message())));
                        }
                        let v = *refresh.peek() + 1;
                        refresh.set(v);
                    });
                },
                on_cancel: move |_| confirm_disconnect.set(None),
            }
        }
    }
}

/// Connects one tracker: its token form, or for a device-code sign-in the code
/// to enter, polled until it is approved, declined or expired.
#[component]
fn TrackerConnect(
    app_state: AppState,
    user_id: Uuid,
    tracker: TrackerConnection,
    on_connected: EventHandler<TrackerConnection>,
    on_cancel: EventHandler,
) -> Element {
    let addon_id = tracker.addon_id;
    let device = tracker.auth_flow == TrackerAuthFlow::OAuthDeviceCode;
    let values =
        use_signal(std::collections::HashMap::<String, serde_json::Value>::new);
    let mut err = use_signal(|| Option::<String>::None);
    let mut busy = use_signal(|| false);
    let mut device_code: Signal<Option<TrackerDeviceCode>> = use_signal(|| None);

    // The poll stops when this form closes: spawned tasks end with it.
    let device_client = app_state.clone();
    use_effect(move || {
        if !device {
            return;
        }
        let c = device_client.clone();
        spawn(async move {
            let start = match c
                .execute(BeginTrackerDeviceCode { user_id, addon_id })
                .await
            {
                Ok(start) => start,
                Err(e) => return err.set(Some(e.user_message())),
            };
            device_code.set(Some(start.clone()));
            let interval = start
                .interval
                .max(1);
            for _ in 0..=start.expires_in / interval {
                gloo_timers::future::sleep(std::time::Duration::from_secs(interval))
                    .await;
                let poll = c
                    .execute(PollTrackerDeviceCode {
                        user_id,
                        addon_id,
                        poll_token: start
                            .poll_token
                            .clone(),
                    })
                    .await;
                match poll {
                    Ok(p) => match (p.status, p.connection) {
                        (TrackerDevicePollStatus::Connected, Some(c)) => {
                            return on_connected.call(c)
                        }
                        (TrackerDevicePollStatus::Denied, _) => break,
                        _ => {}
                    },
                    Err(e) => {
                        device_code.set(None);
                        return err.set(Some(e.user_message()));
                    }
                }
            }
            device_code.set(None);
            err.set(Some(
                "The sign-in was declined or the code expired. Try again.".into(),
            ));
        });
    });

    let token_client = app_state.clone();
    let connect = move |_| {
        let client = token_client.clone();
        let fields = serde_json::Value::Object(
            values
                .read()
                .clone()
                .into_iter()
                .collect(),
        );
        busy.set(true);
        err.set(None);
        spawn(async move {
            match client
                .execute(ConnectTrackerWithToken {
                    user_id,
                    addon_id,
                    fields,
                })
                .await
            {
                Ok(c) => on_connected.call(c),
                Err(e) => err.set(Some(e.user_message())),
            }
            busy.set(false);
        });
    };

    rsx! {
        div { style: "display:flex;flex-direction:column;gap:8px;padding:6px 0",
            if device {
                if let Some(start) = device_code.read().as_ref() {
                    span { class: "field-hint",
                        "Open "
                        a { href: "{start.verification_url}", target: "_blank", rel: "noopener noreferrer", "{start.verification_url}" }
                        " and enter the code "
                        code { "{start.user_code}" }
                        ". This updates once the sign-in is approved."
                    }
                } else if err.read().is_none() {
                    LoadingText {}
                }
            } else {
                for field in tracker.connect_fields.clone() {
                    AddonOptionField { option: field, values }
                }
            }
            if let Some(e) = err.read().as_ref() {
                ErrorAlert { message: e.clone() }
            }
            FormActions {
                button {
                    r#type: "button",
                    class: "btn btn-ghost",
                    onclick: move |_| on_cancel.call(()),
                    "Cancel"
                }
                if !device {
                    button {
                        r#type: "button",
                        class: "btn btn-primary",
                        disabled: *busy.read(),
                        onclick: connect,
                        if *busy.read() { "Connecting…" } else { "Connect" }
                    }
                }
            }
        }
    }
}

/// What a connection's state reads as, and its colour.
fn tracker_state(status: MediaTrackerStatus) -> (&'static str, &'static str) {
    match status {
        MediaTrackerStatus::Disconnected => ("Not connected", "var(--text-dim)"),
        MediaTrackerStatus::Connected => ("Connected", "var(--success)"),
        MediaTrackerStatus::Error => ("Connected, last sync failed", "var(--error)"),
        MediaTrackerStatus::AuthExpired => ("Reconnect needed", "var(--error)"),
    }
}

fn event_label(kind: MediaTrackerEventKind) -> &'static str {
    use MediaTrackerEventKind as K;
    match kind {
        K::PlaybackStart => "playback starts",
        K::PlaybackProgress => "playback progress",
        K::PlaybackStop => "playback stops",
        K::MarkPlayed => "marked as played",
        K::MarkUnplayed => "marked as unplayed",
        K::MarkFavorite => "favorites",
        K::UnmarkFavorite => "removed favorites",
        K::Rating => "ratings",
    }
}

/// `filters` with `kind` turned on or off.
fn with_event(
    filters: &[MediaTrackerEventKind],
    kind: MediaTrackerEventKind,
    on: bool,
) -> Vec<MediaTrackerEventKind> {
    let mut out: Vec<MediaTrackerEventKind> = filters
        .iter()
        .copied()
        .filter(|k| *k != kind)
        .collect();
    if on {
        out.push(kind);
    }
    out
}

/// Splits a policy filter into the media groups and the flat list of collection
/// rules, so each can be edited on its own. A group left with no media rules by
/// the split is dropped; an empty group the user added themselves is kept.
fn split_collection_rules(
    filter: Option<&CollectionFilter>,
) -> (Vec<FilterGroup>, Vec<FilterRule>) {
    let Some(filter) = filter else {
        return (vec![FilterGroup::default()], Vec::new());
    };
    let is_collection = |r: &FilterRule| r.is_collection_visibility();
    let groups: Vec<FilterGroup> = filter
        .groups
        .iter()
        .filter_map(|g| {
            let rules: Vec<FilterRule> = g
                .rules
                .iter()
                .filter(|r| !is_collection(r))
                .cloned()
                .collect();
            (!rules.is_empty()
                || g.rules
                    .is_empty())
            .then(|| FilterGroup {
                match_mode: g
                    .match_mode
                    .clone(),
                rules,
            })
        })
        .collect();
    let collection_rules = filter
        .groups
        .iter()
        .flat_map(|g| {
            g.rules
                .iter()
        })
        .filter(|r| is_collection(r))
        .cloned()
        .collect();
    (
        if groups.is_empty() {
            vec![FilterGroup::default()]
        } else {
            groups
        },
        collection_rules,
    )
}

/// Inverse of [`split_collection_rules`]: the collection rules go back into the
/// policy as one extra group. The server collects them across all groups and
/// skips groups that have no media rules, so this doesn't change media filtering.
fn merge_collection_rules(
    mut groups: Vec<FilterGroup>,
    collection_rules: Vec<FilterRule>,
) -> Vec<FilterGroup> {
    if !collection_rules.is_empty() {
        groups.push(FilterGroup {
            match_mode: FilterMatchMode::All,
            rules: collection_rules,
        });
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use remux_sdks::remux::SetOp;

    #[test]
    fn turning_an_event_on_or_off_keeps_the_others() {
        use MediaTrackerEventKind as K;
        let filters = vec![K::MarkPlayed, K::PlaybackStop];
        assert_eq!(
            with_event(&filters, K::PlaybackStop, false),
            vec![K::MarkPlayed]
        );
        assert_eq!(
            with_event(&filters, K::MarkUnplayed, true),
            vec![K::MarkPlayed, K::PlaybackStop, K::MarkUnplayed]
        );
        assert_eq!(with_event(&filters, K::MarkPlayed, true).len(), 2);
    }

    fn collection(id: u128) -> FilterRule {
        FilterRule::CollectionId {
            op: SetOp::NotIn,
            ids: vec![Uuid::from_u128(id)],
        }
    }

    fn genre(name: &str) -> FilterRule {
        FilterRule::Genre {
            op: SetOp::In,
            values: vec![name.to_string()],
        }
    }

    #[test]
    fn collection_rules_move_out_of_the_media_groups() {
        let filter = CollectionFilter {
            match_mode: FilterMatchMode::Any,
            groups: vec![
                FilterGroup {
                    match_mode: FilterMatchMode::All,
                    rules: vec![genre("Drama"), collection(1)],
                },
                FilterGroup {
                    match_mode: FilterMatchMode::Any,
                    rules: vec![collection(2)],
                },
            ],
        };
        let (groups, collections) = split_collection_rules(Some(&filter));
        assert_eq!(
            groups.len(),
            1,
            "the collection-only group moves out entirely"
        );
        assert_eq!(groups[0].rules, vec![genre("Drama")]);
        assert_eq!(groups[0].match_mode, FilterMatchMode::All);
        assert_eq!(collections, vec![collection(1), collection(2)]);
    }

    #[test]
    fn collection_tag_rules_move_out_with_the_collection_rules() {
        let tag = FilterRule::CollectionTag {
            op: SetOp::In,
            values: vec!["for:anna".to_string()],
        };
        let filter = CollectionFilter {
            match_mode: FilterMatchMode::All,
            groups: vec![FilterGroup {
                match_mode: FilterMatchMode::All,
                rules: vec![genre("Drama"), tag.clone(), collection(1)],
            }],
        };
        let (groups, collections) = split_collection_rules(Some(&filter));
        assert_eq!(groups[0].rules, vec![genre("Drama")]);
        assert_eq!(collections, vec![tag, collection(1)]);
    }

    #[test]
    fn no_filter_gives_one_empty_media_group_and_no_collection_rules() {
        let (groups, collections) = split_collection_rules(None);
        assert_eq!(groups, vec![FilterGroup::default()]);
        assert!(collections.is_empty());

        // Only collection rules: the media editor still gets an empty group.
        let only_collections = CollectionFilter {
            match_mode: FilterMatchMode::All,
            groups: vec![FilterGroup {
                match_mode: FilterMatchMode::All,
                rules: vec![collection(1)],
            }],
        };
        let (groups, collections) = split_collection_rules(Some(&only_collections));
        assert_eq!(groups, vec![FilterGroup::default()]);
        assert_eq!(collections, vec![collection(1)]);
    }

    #[test]
    fn an_empty_group_the_user_added_is_kept() {
        let filter = CollectionFilter {
            match_mode: FilterMatchMode::All,
            groups: vec![FilterGroup::default(), FilterGroup::default()],
        };
        let (groups, _) = split_collection_rules(Some(&filter));
        assert_eq!(groups.len(), 2);
    }

    #[test]
    fn splitting_then_merging_loses_no_rules() {
        let filter = CollectionFilter {
            match_mode: FilterMatchMode::All,
            groups: vec![
                FilterGroup {
                    match_mode: FilterMatchMode::Any,
                    rules: vec![genre("Drama"), genre("Comedy"), collection(1)],
                },
                FilterGroup {
                    match_mode: FilterMatchMode::All,
                    rules: vec![collection(2), collection(3)],
                },
            ],
        };
        let (groups, collections) = split_collection_rules(Some(&filter));
        let merged = merge_collection_rules(groups, collections);
        let all_rules: Vec<&FilterRule> = merged
            .iter()
            .flat_map(|g| {
                g.rules
                    .iter()
            })
            .collect();
        for rule in [
            genre("Drama"),
            genre("Comedy"),
            collection(1),
            collection(2),
            collection(3),
        ] {
            assert!(all_rules.contains(&&rule), "lost {rule:?}");
        }
        assert_eq!(all_rules.len(), 5);
        // The media group keeps its own match mode.
        assert_eq!(merged[0].match_mode, FilterMatchMode::Any);
        assert_eq!(merged[0].rules, vec![genre("Drama"), genre("Comedy")]);
    }

    #[test]
    fn merging_without_collection_rules_adds_no_group() {
        let groups = vec![FilterGroup::default()];
        assert_eq!(merge_collection_rules(groups.clone(), Vec::new()), groups);
    }
}
