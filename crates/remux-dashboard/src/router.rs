use crate::{
    components::{ActivityCard, TasksCard},
    layout::DashboardLayout,
    pages::*,
    state::AppState,
};
use dioxus::prelude::*;

#[derive(Clone, Routable, PartialEq, Debug)]
pub enum Route {
    #[layout(DashboardLayout)]
    #[route("/")]
    DashboardRoute,
    #[route("/addons")]
    AddonsRoute,
    #[route("/content/library")]
    LibraryRoute,
    #[route("/content/iptv?:..query")]
    IptvRoute { query: String },
    #[route("/streaming/general")]
    StreamingGeneralRoute,
    #[route("/streaming/groups")]
    StreamingGroupsRoute,
    #[route("/streaming/previews")]
    StreamingPreviewsRoute,
    #[route("/settings/general")]
    SettingsGeneralRoute,
    #[route("/settings/playback")]
    SettingsPlaybackRoute,
    #[route("/settings/search")]
    SettingsSearchRoute,
    #[route("/settings/jellyfin-sync")]
    SettingsJellyfinSyncRoute,
    #[route("/settings/intro")]
    SettingsIntroRoute,
    #[route("/settings/remuxdb")]
    SettingsRemuxdbRoute,
    #[route("/settings/branding")]
    SettingsBrandingRoute,
    #[route("/settings/webhooks")]
    SettingsWebhooksRoute,
    #[route("/access/users")]
    AccessUsersRoute,
    #[route("/access/apikeys")]
    AccessApiKeysRoute,
    #[route("/tasks")]
    TasksRoute,
    #[route("/devices")]
    DevicesRoute,
    #[route("/activity")]
    ActivityRoute,
    #[route("/logs")]
    LogsRoute,
    #[end_layout]
    #[route("/:..segments")]
    NotFound { segments: Vec<String> },
}

#[component]
pub(crate) fn DashboardRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { DashboardPage { app_state } }
}

#[component]
pub(crate) fn AddonsRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { AddonsPage { app_state } }
}

#[component]
pub(crate) fn LibraryRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { CollectionsPage { app_state } }
}

#[component]
pub(crate) fn IptvRoute(query: String) -> Element {
    let app_state = use_context::<AppState>();
    rsx! { IptvPage { app_state, query } }
}

#[component]
pub(crate) fn StreamingGeneralRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { StreamingGeneralSettingsPage { app_state } }
}

#[component]
pub(crate) fn StreamingGroupsRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { StreamGroupsCard { app_state } }
}

#[component]
pub(crate) fn StreamingPreviewsRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { SeekPreviewSettingsPage { app_state } }
}

#[component]
pub(crate) fn SettingsGeneralRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! {
        ServerSettingsCard { app_state: app_state.clone() }
        DatabaseBackupSettingsCard { app_state }
    }
}

#[component]
pub(crate) fn SettingsPlaybackRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { PlaybackSettingsCard { app_state } }
}

#[component]
pub(crate) fn SettingsSearchRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { SearchSettingsCard { app_state } }
}

#[component]
pub(crate) fn SettingsJellyfinSyncRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { JellyfinImportCard { app_state } }
}

#[component]
pub(crate) fn SettingsIntroRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { IntroSettingsCard { app_state } }
}

#[component]
pub(crate) fn SettingsRemuxdbRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { RemuxdbSettingsCard { app_state } }
}

#[component]
pub(crate) fn SettingsBrandingRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { BrandingPage { app_state } }
}

#[component]
pub(crate) fn SettingsWebhooksRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { WebhooksPage { app_state } }
}

#[component]
pub(crate) fn AccessUsersRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { UsersPage { app_state } }
}

#[component]
pub(crate) fn AccessApiKeysRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { ApiKeysPage { app_state } }
}

#[component]
pub(crate) fn TasksRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { TasksCard { app_state } }
}

#[component]
pub(crate) fn DevicesRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { DevicesPage { app_state } }
}

#[component]
pub(crate) fn ActivityRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { ActivityCard { app_state } }
}

#[component]
pub(crate) fn LogsRoute() -> Element {
    let app_state = use_context::<AppState>();
    rsx! { LogsPage { app_state } }
}

#[component]
pub(crate) fn NotFound(segments: Vec<String>) -> Element {
    navigator().replace(Route::DashboardRoute);
    rsx! {}
}

#[cfg(test)]
mod tests {
    use super::Route;

    #[test]
    fn iptv_route_keeps_query_parameters() {
        let route = "/content/iptv?page=465&other=x"
            .parse::<Route>()
            .unwrap();
        assert_eq!(
            route,
            Route::IptvRoute {
                query: "page=465&other=x".to_owned()
            }
        );
        assert_eq!(route.to_string(), "/content/iptv?page=465&other=x");
    }
}
