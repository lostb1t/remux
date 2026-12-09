//! Settings for the Backup Database task: where copies go and how many stay.

use crate::{
    components::{Card, ErrorAlert, LoadingText, SuccessAlert},
    state::AppState,
};
use dioxus::prelude::*;
use remux_sdks::remux::{
    GetSystemConfiguration, GetSystemInfo, ServerConfiguration,
    UpdateSystemConfiguration,
};

/// Must match `DEFAULT_KEEP` in the server's Backup Database task.
const DEFAULT_KEEP: i32 = 3;

/// The directory the task uses when no path is set: `<data dir>/backups`.
fn default_backup_dir(data_dir: Option<&str>) -> String {
    match data_dir {
        Some(dir) if !dir.is_empty() => {
            let sep = if dir.contains('\\') && !dir.contains('/') {
                '\\'
            } else {
                '/'
            };
            format!("{}{sep}backups", dir.trim_end_matches(['/', '\\']))
        }
        _ => "<data dir>/backups".to_string(),
    }
}

#[component]
pub fn DatabaseBackupSettingsCard(app_state: AppState) -> Element {
    let mut base_cfg: Signal<Option<ServerConfiguration>> = use_signal(|| None);
    let mut path = use_signal(String::new);
    let mut keep = use_signal(|| DEFAULT_KEEP);
    let mut default_dir = use_signal(|| default_backup_dir(None));
    let mut loading = use_signal(|| true);
    let mut saving = use_signal(|| false);
    let mut error = use_signal(|| Option::<String>::None);
    let mut saved = use_signal(|| false);

    let app_state_load = app_state.clone();
    use_effect(move || {
        let client = app_state_load.clone();
        spawn(async move {
            match client
                .execute(GetSystemConfiguration)
                .await
            {
                Ok(cfg) => {
                    path.set(
                        cfg.database_backup_path
                            .clone()
                            .unwrap_or_default(),
                    );
                    keep.set(
                        cfg.database_backup_keep
                            .unwrap_or(DEFAULT_KEEP)
                            .max(1),
                    );
                    base_cfg.set(Some(cfg));
                }
                Err(e) => error.set(Some(format!("Failed to load settings: {e}"))),
            }
            if let Ok(info) = client
                .execute(GetSystemInfo)
                .await
            {
                default_dir.set(default_backup_dir(
                    info.program_data_path
                        .as_deref(),
                ));
            }
            loading.set(false);
        });
    });

    let on_submit = move |e: Event<FormData>| {
        e.prevent_default();
        let client = app_state.clone();
        let Some(base) = base_cfg
            .peek()
            .clone()
        else {
            return;
        };
        let trimmed = path
            .peek()
            .trim()
            .to_string();
        let backup_path = (!trimmed.is_empty()).then_some(trimmed);
        let backup_keep = Some((*keep.peek()).max(1));
        saving.set(true);
        error.set(None);
        saved.set(false);
        spawn(async move {
            // Start from the stored configuration so settings saved by the
            // other card on this page since it loaded are not reverted.
            let latest = client
                .execute(GetSystemConfiguration)
                .await
                .unwrap_or(base);
            let updated = ServerConfiguration {
                database_backup_path: backup_path,
                database_backup_keep: backup_keep,
                ..latest
            };
            match client
                .execute(UpdateSystemConfiguration {
                    config: updated.clone(),
                })
                .await
            {
                Ok(_) => {
                    base_cfg.set(Some(updated));
                    saved.set(true);
                }
                Err(e) => error.set(Some(e.user_message())),
            }
            saving.set(false);
        });
    };

    rsx! {
        Card { title: "Database Backups",
            if *loading.read() {
                LoadingText {}
            } else {
                form { onsubmit: on_submit, style: "display:flex;flex-direction:column;gap:14px",
                    div { class: "field-hint",
                        "Used by the Backup Database task (Tasks page). It has no schedule until you add one. A run is skipped with an error when the backup volume has less free space than the database size plus 10%."
                    }
                    div { class: "field",
                        label { class: "field-label", r#for: "backup-path", "Backup Folder" }
                        div { class: "field-hint",
                            "Leave empty to use the default: {default_dir}. A folder on another volume keeps backups apart from the database."
                        }
                        input {
                            id: "backup-path",
                            r#type: "text",
                            class: "text-input",
                            placeholder: "{default_dir}",
                            value: "{path}",
                            oninput: move |e| path.set(e.value()),
                        }
                    }
                    div { class: "field",
                        label { class: "field-label", r#for: "backup-keep", "Backups to Keep" }
                        div { class: "field-hint",
                            "Each backup is about the size of the database. Older ones are deleted after a successful run."
                        }
                        input {
                            id: "backup-keep",
                            r#type: "number",
                            class: "text-input",
                            min: "1",
                            max: "100",
                            value: "{keep}",
                            oninput: move |e| {
                                if let Ok(v) = e.value().parse::<i32>() {
                                    keep.set(v.max(1));
                                }
                            },
                        }
                    }

                    if let Some(err) = error.read().as_ref() {
                        ErrorAlert { message: err.clone() }
                    }
                    if *saved.read() {
                        SuccessAlert { message: "Settings saved.".to_string() }
                    }

                    div { class: "form-actions",
                        button {
                            r#type: "submit",
                            class: "btn btn-primary",
                            disabled: *saving.read(),
                            if *saving.read() { "Saving…" } else { "Save Settings" }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_the_default_folder_under_the_data_dir() {
        assert_eq!(default_backup_dir(Some("/data")), "/data/backups");
        assert_eq!(default_backup_dir(Some("/data/")), "/data/backups");
        assert_eq!(
            default_backup_dir(Some(r"C:\ProgramData\remux")),
            r"C:\ProgramData\remux\backups"
        );
        assert_eq!(default_backup_dir(None), "<data dir>/backups");
    }
}
