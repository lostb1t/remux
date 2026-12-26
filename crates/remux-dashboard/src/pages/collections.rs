use crate::{components::*, state::AppState};
use dioxus::prelude::*;
use remux_sdks::remux::{
    BaseItemDto, CollectionCover, CollectionFilter, CollectionImageConfig,
    CollectionOverlay, CollectionPosterLayout, CollectionType, CreateVirtualFolder,
    CreateVirtualFolderPayload, DeleteVirtualFolder, FilterGroup, FilterMatchMode,
    FilterRule, GetItems, GetItemsQuery, GetWatchProviders, HexColor, ItemFields,
    ItemSortBy, MediaType, PatchItem, PatchItemPayload, SortOrder, WatchProviderItem,
};

/// Whether the collection's poster is a GIF the image configurator must leave
/// alone. Any other cover without a config (an older upload or a generated
/// fallback) still gets the configurator.
fn untracked_gif(
    config: Option<&CollectionImageConfig>,
    cover: Option<CollectionCover>,
) -> bool {
    config.is_none() && cover == Some(CollectionCover::Gif)
}

/// Whether a smart collection's saved filter fits the flat "Collection Filters"
/// list without changing what it matches: at most one non-empty group, and that
/// group is all-AND (or has a single rule). Anything else keeps the grouped editor.
fn is_flat_collection_filter(filter: Option<&CollectionFilter>) -> bool {
    let Some(filter) = filter else { return true };
    let mut non_empty = filter
        .groups
        .iter()
        .filter(|g| {
            !g.rules
                .is_empty()
        });
    match (non_empty.next(), non_empty.next()) {
        (None, _) => true,
        (Some(group), None) => {
            group.match_mode == FilterMatchMode::All
                || group
                    .rules
                    .len()
                    <= 1
        }
        _ => false,
    }
}

/// The smart filter to save or preview. A flat collection list becomes one
/// all-AND group; otherwise the grouped editor's state is used as is.
fn smart_collection_filter(
    flat: Option<Vec<FilterRule>>,
    match_mode: FilterMatchMode,
    groups: Vec<FilterGroup>,
) -> CollectionFilter {
    match flat {
        Some(rules) => CollectionFilter {
            match_mode: FilterMatchMode::All,
            groups: vec![FilterGroup {
                match_mode: FilterMatchMode::All,
                rules,
            }],
        },
        None => CollectionFilter { match_mode, groups },
    }
}

fn is_group_container(item: &BaseItemDto) -> bool {
    item.collection_type
        .as_ref()
        == Some(&CollectionType::Boxsets)
}

// Keep in sync with `provider_wordmark()` in
// crates/remux-server/src/services/image.rs — this must accept exactly the
// names that function can actually render a logo for, or the picker would
// offer providers whose logo silently never appears.
fn has_transparent_provider_wordmark(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase()
            .as_str(),
        "netflix"
            | "amazon prime video"
            | "prime video"
            | "disney plus"
            | "disney+"
            | "max"
            | "hbo max"
            | "hulu"
            | "paramount plus"
            | "paramount+"
            | "crunchyroll"
            | "apple tv plus"
            | "apple tv+"
            | "apple tv"
            | "viaplay"
            | "skyshowtime"
            | "peacock"
            | "mubi"
            | "pluto tv"
            | "youtube"
            | "youtube premium"
            | "amc+"
            | "amc plus"
            | "adn"
            | "animation digital network"
            | "funimation now"
            | "funimation"
            | "illico+"
            | "illico plus"
            | "sky mais"
            | "skymais"
            | "c more"
            | "cmore"
            | "foxtel now"
            | "jiohotstar"
            | "wetv"
            | "chorki"
            | "tvp vod"
            | "kwelitv"
            | "vidio"
            | "vivamax"
            | "ruutu"
            | "samsung tv plus"
            | "craftsy"
            | "mx player"
            | "axn now"
            | "axnnow"
            | "claro video"
            | "dimsum"
            | "catchplay+"
            | "catchplay"
            | "fanatiz"
            | "movistar plus+"
            | "movistar+"
            | "movistar plus"
            | "discovery+"
            | "discovery plus"
            | "kocowa"
            | "toku"
            | "watcha"
            | "wakanim"
            | "dplay"
            | "filmdoo"
            | "globoplay"
            | "mtv katsomo"
            | "u-next"
            | "unext"
            | "rcti+"
            | "rcti plus"
            | "nfl+"
            | "nfl plus"
            | "nasa+"
            | "nasa plus"
            | "iwanttfc"
            | "iwant"
            | "kapamilya online live"
            | "hayu"
            | "watch it"
            | "stan"
            | "shudder"
            | "roxi"
    )
}

fn is_promoted(item: &BaseItemDto) -> bool {
    item.remux
        .as_ref()
        .and_then(|r| r.promoted)
        .unwrap_or(false)
}

/// Which collection is currently being edited (None = creating new).
#[derive(Clone, Debug)]
pub enum FormMode {
    Create,
    Edit(BaseItemDto),
}

impl PartialEq for FormMode {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (FormMode::Create, FormMode::Create) => true,
            (FormMode::Edit(a), FormMode::Edit(b)) => a.id == b.id,
            _ => false,
        }
    }
}

#[component]
pub fn CollectionsPage(app_state: AppState) -> Element {
    let mut collections: Signal<Vec<BaseItemDto>> = use_signal(Vec::new);
    let mut loading = use_signal(|| true);
    let mut error = use_signal(|| Option::<String>::None);
    let mut refresh = use_signal(|| 0_u32);
    let mut form_mode: Signal<Option<FormMode>> = use_signal(|| None);

    let app_state_effect = app_state.clone();
    use_effect(move || {
        let _r = *refresh.read();
        loading.set(true);
        let client = app_state_effect.clone();
        spawn(async move {
            match client
                .execute(GetItems(GetItemsQuery {
                    include_item_types: Some(vec![MediaType::BoxSet]),
                    include_childless: Some(true),
                    fields: Some(vec![ItemFields::Tags]),
                    sort_by: Some(vec![ItemSortBy::DisplayOrder]),
                    sort_order: Some(vec![SortOrder::Ascending]),
                    ..Default::default()
                }))
                .await
            {
                Ok(result) => {
                    collections.set(result.items);
                    error.set(None);
                }
                Err(e) => error.set(Some(format!("Failed to load collections: {e}"))),
            }
            loading.set(false);
        });
    });

    rsx! {
        div { class: "card",
            div { class: "card-header",
                span { class: "card-title", "Collections" }
                button {
                    class: "btn btn-primary",
                    style: "height:32px;font-size:.68rem",
                    onclick: move |_| form_mode.set(Some(FormMode::Create)),
                    "+ New Collection"
                }
            }
            div { class: "card-body tight",
                if *loading.read() {
                    LoadingText {}
                } else if let Some(err) = error.read().as_ref() {
                    span { class: "loading-text", style: "color:var(--error)", "{err}" }
                } else if collections.read().is_empty() {
                    EmptyState { message: "No collections yet" }
                } else {
                    div { class: "data-table-container",
                        {
                            let collection_items = collections.read().clone();
                            let original_order: Vec<String> = collection_items
                                .iter()
                                .map(|col| col.id.to_string())
                                .collect();
                            let list_key = original_order.join(":");
                            let items: Vec<Element> = collection_items
                                .into_iter()
                                .map(|col| {
                                    let col_edit = col.clone();
                                    let col_id_str = col.id.to_string();
                                    let name = col.name.clone().unwrap_or_default();
                                    let col_type_label = match col.collection_type.as_ref() {
                                        Some(ct) => match ct {
                                            remux_sdks::remux::CollectionType::Movies    => "Movies",
                                            remux_sdks::remux::CollectionType::Tvshows  => "Shows",
                                            remux_sdks::remux::CollectionType::Mixed    => "Mixed",
                                            remux_sdks::remux::CollectionType::Music    => "Music",
                                            remux_sdks::remux::CollectionType::Boxsets  => "Collections",
                                            remux_sdks::remux::CollectionType::Playlists => "Playlists",
                                            _ => "Unknown",
                                        },
                                        None => "Unknown",
                                    };
                                    let col_kind_label = match col.remux.as_ref().and_then(|r| r.collection_kind.as_ref()) {
                                        Some(remux_sdks::remux::RemuxCollectionKind::Smart)   => "Smart",
                                        Some(remux_sdks::remux::RemuxCollectionKind::Manual)  => "Manual",
                                        None => "",
                                    };
                                    rsx! {
                                        div { class: "flex items-center", key: "{col_id_str}",
                                            div { class: "flex-1 min-w-0 px-3 py-[10px]",
                                                div { class: "catalog-name", "{name}" }
                                                div { class: "catalog-meta",
                                                    span { class: "session-client-badge", "{col_type_label}" }
                                                    if !col_kind_label.is_empty() {
                                                        span { class: "session-client-badge", "{col_kind_label}" }
                                                    }
                                                    if is_promoted(&col) {
                                                        span { class: "task-badge task-badge-running", "Library" }
                                                    }
                                                    if is_group_container(&col) && !is_promoted(&col) {
                                                        span { class: "task-badge task-badge-idle", "Group" }
                                                    }
                                                    for tag in col.tags.clone() {
                                                        span { class: "session-client-badge", "{tag}" }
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
                                                        form_mode.set(Some(FormMode::Edit(col_edit.clone())));
                                                    },
                                                    "Edit"
                                                }
                                            }
                                        }
                                    }
                                })
                                .collect();

                            let app_state_reorder = app_state.clone();

                            rsx! {
                                DragAndDropList {
                                    key: "{list_key}",
                                    items,
                                    aria_label: "Collections",
                                    on_reorder: move |new_order: Vec<String>| {
                                        let mut reordered_collections = collections.peek().clone();
                                        reordered_collections.sort_by_key(|col| {
                                            new_order.iter().position(|id| *id == col.id.to_string())
                                        });
                                        for (index, col) in reordered_collections.iter_mut().enumerate() {
                                            col.remux
                                                .get_or_insert_with(Default::default)
                                                .sort_order = Some(index as i64 * 10);
                                        }
                                        let reorder_updates: Vec<(String, i64)> = reordered_collections
                                            .iter()
                                            .filter_map(|col| {
                                                Some((col.id.to_string(), col.remux.as_ref()?.sort_order?))
                                            })
                                            .collect();
                                        collections.set(reordered_collections);

                                        let app_state = app_state_reorder.clone();
                                        let mut reorder_error = error;

                                        spawn(async move {
                                            for (id, so) in reorder_updates {
                                                if let Err(e) = app_state
                                                    .execute(PatchItem {
                                                        item_id: id,
                                                        payload: PatchItemPayload {
                                                            sort_order: Some(so),
                                                            ..Default::default()
                                                        },
                                                    })
                                                    .await
                                                {
                                                    reorder_error.set(Some(format!(
                                                        "Failed to update collection order: {e}"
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

        if let Some(mode) = form_mode.read().clone() {
            div { class: "modal-backdrop",
                div { class: "modal modal--filters",
                    CollectionForm {
                        mode,
                        app_state: app_state.clone(),
                        // New collections go to the top of the list.
                        new_sort_order: collections
                            .peek()
                            .iter()
                            .filter_map(|col| col.remux.as_ref()?.sort_order)
                            .min()
                            .map_or(0, |sort_order| sort_order.saturating_sub(10)),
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
pub fn CollectionForm(
    mode: FormMode,
    app_state: AppState,
    /// `sort_order` for a newly created collection; ignored when editing.
    new_sort_order: i64,
    on_done: EventHandler,
    on_cancel: EventHandler,
) -> Element {
    let is_edit = matches!(mode, FormMode::Edit(_));
    let existing: Option<BaseItemDto> = match &mode {
        FormMode::Edit(f) => Some(f.clone()),
        FormMode::Create => None,
    };

    let mut title = use_signal(|| {
        existing
            .as_ref()
            .and_then(|f| {
                f.name
                    .clone()
            })
            .unwrap_or_default()
    });
    let mut promoted = use_signal(|| {
        existing
            .as_ref()
            .and_then(|f| {
                f.remux
                    .as_ref()
            })
            .and_then(|r| r.promoted)
            .unwrap_or(false)
    });
    let mut col_type = use_signal(|| {
        // Prefer the Remux namespace's CollectionMediaKind — it's the canonical source
        // and round-trips correctly for mixed (CollectionType is omitted for mixed).
        if let Some(mk) = existing
            .as_ref()
            .and_then(|f| {
                f.remux
                    .as_ref()
            })
            .and_then(|r| {
                r.collection_media_kind
                    .as_ref()
            })
        {
            return match mk {
                remux_sdks::remux::MediaKind::Movie => "movies".to_string(),
                remux_sdks::remux::MediaKind::Series => "tvshows".to_string(),
                remux_sdks::remux::MediaKind::Episode => "episodes".to_string(),
                remux_sdks::remux::MediaKind::Mixed => "mixed".to_string(),
                remux_sdks::remux::MediaKind::Track => "music".to_string(),
                remux_sdks::remux::MediaKind::Collection => "collections".to_string(),
                remux_sdks::remux::MediaKind::Playlist => "playlists".to_string(),
                remux_sdks::remux::MediaKind::Recording => "recordings".to_string(),
                _ => "movies".to_string(),
            };
        }
        // Fallback: infer from CollectionType (covers non-remux legacy items)
        existing
            .as_ref()
            .and_then(|f| {
                f.collection_type
                    .as_ref()
            })
            .map(|ct| match ct {
                remux_sdks::remux::CollectionType::Movies => "movies".to_string(),
                remux_sdks::remux::CollectionType::Tvshows => "tvshows".to_string(),
                remux_sdks::remux::CollectionType::Music => "music".to_string(),
                remux_sdks::remux::CollectionType::Boxsets => "collections".to_string(),
                _ => "movies".to_string(),
            })
            .unwrap_or_else(|| "movies".to_string())
    });
    let mut col_kind = use_signal(|| {
        existing
            .as_ref()
            .and_then(|f| {
                f.remux
                    .as_ref()
            })
            .and_then(|r| {
                r.collection_kind
                    .as_ref()
            })
            .map(|k| k.to_string())
            .unwrap_or_else(|| "smart".to_string())
    });
    // Smart filter rules
    let sf_match: Signal<FilterMatchMode> = use_signal(|| {
        existing
            .as_ref()
            .and_then(|f| {
                f.remux
                    .as_ref()
            })
            .and_then(|r| {
                r.smart_filter
                    .as_ref()
            })
            .map(|sf| {
                sf.match_mode
                    .clone()
            })
            .unwrap_or(FilterMatchMode::All)
    });
    let sf_groups: Signal<Vec<FilterGroup>> = use_signal(|| {
        existing
            .as_ref()
            .and_then(|f| {
                f.remux
                    .as_ref()
            })
            .and_then(|r| {
                r.smart_filter
                    .as_ref()
            })
            .map(|sf| {
                sf.groups
                    .clone()
            })
            .unwrap_or_else(|| vec![FilterGroup::default()])
    });
    // A smart collection of collections can only contain collections, so a
    // simple filter is edited as a flat "Collection Filters" list.
    let flat_collection_filter: bool = is_flat_collection_filter(
        existing
            .as_ref()
            .and_then(|f| {
                f.remux
                    .as_ref()
            })
            .and_then(|r| {
                r.smart_filter
                    .as_ref()
            }),
    );
    let cf_rules: Signal<Vec<FilterRule>> = use_signal(|| {
        sf_groups
            .peek()
            .iter()
            .flat_map(|g| {
                g.rules
                    .iter()
                    .cloned()
            })
            .collect()
    });
    let tags: Signal<Vec<String>> = use_signal(|| {
        existing
            .as_ref()
            .map(|f| {
                f.tags
                    .clone()
            })
            .unwrap_or_default()
    });
    let mut latest_auto_unplayed = use_signal(|| {
        existing
            .as_ref()
            .and_then(|f| {
                f.remux
                    .as_ref()
            })
            .and_then(|r| r.latest_auto_unplayed)
            .unwrap_or(false)
    });
    let mut latest_sort_digital = use_signal(|| {
        existing
            .as_ref()
            .and_then(|f| {
                f.remux
                    .as_ref()
            })
            .and_then(|r| r.latest_sort_digital)
            .unwrap_or(false)
    });
    let initial_shuffle = existing
        .as_ref()
        .and_then(|f| {
            f.remux
                .as_ref()
        })
        .and_then(|r| r.latest_shuffle)
        .filter(|n| *n > 0);
    let mut latest_shuffle = use_signal(|| initial_shuffle.is_some());
    let mut latest_shuffle_count = use_signal(|| {
        initial_shuffle
            .unwrap_or(50)
            .to_string()
    });
    // Default sort for catalog / smart collections
    let mut default_sort = use_signal(|| {
        existing
            .as_ref()
            .and_then(|f| {
                f.remux
                    .as_ref()
            })
            .and_then(|r| {
                r.collection_default_sort
                    .as_ref()
            })
            .and_then(|v| v.first())
            .map(|s| s.to_string())
            .unwrap_or_default()
    });
    let mut default_sort_order = use_signal(|| {
        existing
            .as_ref()
            .and_then(|f| {
                f.remux
                    .as_ref()
            })
            .and_then(|r| {
                r.collection_default_sort_order
                    .as_ref()
            })
            .and_then(|v| v.first())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "Descending".to_string())
    });

    // Image config state
    let existing_image_config = existing
        .as_ref()
        .and_then(|f| {
            f.remux
                .as_ref()
        })
        .and_then(|r| {
            r.image_config
                .as_ref()
        });
    // A cover saved before the collection had an image config (an upload from
    // before the configurator existed, or a generated fallback). An uploaded
    // one becomes the configurator's source image on Save; a GIF is served
    // as-is to preserve animation, so skip the configurator UI for it entirely
    // rather than let a later Save attach a config that would flatten it.
    let existing_cover = existing
        .as_ref()
        .and_then(|f| {
            f.remux
                .as_ref()
        })
        .and_then(|r| r.collection_cover);
    let existing_untracked_gif = untracked_gif(existing_image_config, existing_cover);
    let existing_overlay = existing_image_config.map(|c| &c.overlay);
    let existing_layout = existing_image_config
        .map(|c| {
            match c.layout {
                CollectionPosterLayout::None => "none",
                CollectionPosterLayout::Grid => "grid",
                CollectionPosterLayout::Row => "row",
                CollectionPosterLayout::Scatter => "scatter",
                CollectionPosterLayout::Duotone => "duotone",
            }
            .to_string()
        })
        .unwrap_or_else(|| "grid".to_string());
    let existing_background_color = existing_image_config.and_then(|config| {
        config
            .background_color
            .as_ref()
            .map(ToString::to_string)
    });
    let should_apply_provider_color = existing_background_color.is_none();
    let existing_provider_name = existing_overlay.and_then(|overlay| match overlay {
        CollectionOverlay::StreamingLogo { provider_name, .. } => provider_name.clone(),
        _ => None,
    });
    let mut background_color = use_signal(|| existing_background_color);
    let mut background_color_custom = use_signal(|| !should_apply_provider_color);
    let mut poster_layout = use_signal(|| existing_layout);
    let mut overlay_type = use_signal(|| match existing_overlay {
        Some(CollectionOverlay::Text { .. }) => "text".to_string(),
        Some(CollectionOverlay::StreamingLogo { .. }) => "logo".to_string(),
        _ => "none".to_string(),
    });
    let mut overlay_text = use_signal(|| {
        if let Some(CollectionOverlay::Text { text, .. }) = existing_overlay {
            text.clone()
                .unwrap_or_default()
        } else {
            String::new()
        }
    });
    let mut overlay_font_size = use_signal(|| {
        if let Some(CollectionOverlay::Text { font_size, .. }) = existing_overlay {
            font_size
                .map(|s| s.to_string())
                .unwrap_or_else(|| "80".to_string())
        } else {
            "80".to_string()
        }
    });
    let mut overlay_font_family = use_signal(|| {
        if let Some(CollectionOverlay::Text { font_family, .. }) = existing_overlay {
            font_family
                .map(|family| family.to_string())
                .unwrap_or_else(|| "roboto".to_string())
        } else {
            "roboto".to_string()
        }
    });
    let mut overlay_font_weight = use_signal(|| {
        if let Some(CollectionOverlay::Text { font_weight, .. }) = existing_overlay {
            font_weight
                .map(|weight| weight.to_string())
                .unwrap_or_else(|| "bold".to_string())
        } else {
            "bold".to_string()
        }
    });
    let mut logo_provider_id: Signal<Option<i64>> = use_signal(|| {
        if let Some(CollectionOverlay::StreamingLogo { provider_id, .. }) =
            existing_overlay
        {
            Some(*provider_id)
        } else {
            None
        }
    });
    let mut logo_provider_name: Signal<Option<String>> = use_signal(|| {
        if let Some(CollectionOverlay::StreamingLogo { provider_name, .. }) =
            existing_overlay
        {
            provider_name.clone()
        } else {
            None
        }
    });
    let mut logo_path: Signal<Option<String>> = use_signal(|| {
        if let Some(CollectionOverlay::StreamingLogo { logo_path, .. }) =
            existing_overlay
        {
            logo_path.clone()
        } else {
            None
        }
    });
    let mut watch_providers: Signal<Vec<WatchProviderItem>> = use_signal(Vec::new);
    let mut providers_loading = use_signal(|| false);
    let mut providers_loaded = use_signal(|| false);
    let mut providers_error: Signal<Option<String>> = use_signal(|| None);
    let mut previewing = use_signal(|| false);

    let mut saving = use_signal(|| false);
    let mut err = use_signal(|| Option::<String>::None);

    // Image upload state (edit mode only)
    let existing_image_tag = existing
        .as_ref()
        .and_then(|f| {
            f.image_tags
                .as_ref()
        })
        .and_then(|t| {
            t.primary
                .clone()
        });
    let existing_item_id = existing
        .as_ref()
        .map(|f| {
            f.id.to_string()
        });
    let server_base = app_state
        .server
        .manual_address
        .clone();
    let current_image_url = existing_item_id
        .as_ref()
        .map(|id| {
            existing_image_tag
                .as_ref()
                .map(|tag| format!("{server_base}/Items/{id}/Images/Primary?tag={tag}"))
                .unwrap_or_else(|| format!("{server_base}/Items/{id}/Images/Primary"))
        });
    let mut pending_image_bytes: Signal<Option<Vec<u8>>> = use_signal(|| None);
    let mut pending_image_preview: Signal<Option<String>> = use_signal(|| None);
    let mut has_image = use_signal(|| existing_image_tag.is_some());
    let existing_custom_image_source = existing_cover
        == Some(CollectionCover::Uploaded)
        || existing
            .as_ref()
            .and_then(|item| {
                item.image_tags
                    .as_ref()
            })
            .and_then(|tags| {
                tags.backdrop
                    .as_ref()
            })
            .is_some();
    let mut has_custom_image_source = use_signal(|| existing_custom_image_source);
    let is_gif_poster = use_memo(move || {
        if !*has_image.read() {
            // No image at all (e.g. just deleted) — nothing to gate on.
            false
        } else if let Some(bytes) = pending_image_bytes
            .read()
            .as_ref()
        {
            crate::state::detect_image_content_type(bytes) == "image/gif"
        } else {
            existing_untracked_gif
        }
    });
    let client_for_delete = app_state.clone();
    let app_state_delete = app_state.clone();
    let delete_name = existing
        .as_ref()
        .and_then(|f| {
            f.name
                .clone()
        })
        .unwrap_or_default();

    let app_state_providers = app_state.clone();
    let mut provider_background = background_color;
    use_effect(move || {
        if overlay_type
            .read()
            .as_str()
            != "logo"
            || !watch_providers
                .read()
                .is_empty()
            || *providers_loaded.read()
            || *providers_loading.read()
        {
            return;
        }

        providers_loading.set(true);
        providers_error.set(None);
        let client = app_state_providers.clone();
        let provider_name = existing_provider_name.clone();
        spawn(async move {
            match client
                .execute(GetWatchProviders)
                .await
            {
                Ok(providers) => {
                    if should_apply_provider_color {
                        if let Some(name) = provider_name.as_deref() {
                            if let Some(provider) = providers
                                .iter()
                                .find(|provider| {
                                    provider
                                        .provider_name
                                        .eq_ignore_ascii_case(name)
                                })
                            {
                                if let Some(color) = provider
                                    .color
                                    .as_deref()
                                {
                                    provider_background.set(Some(color.to_string()));
                                }
                            }
                        }
                    }
                    watch_providers.set(providers)
                }
                Err(error) => providers_error.set(Some(error.user_message())),
            }
            providers_loaded.set(true);
            providers_loading.set(false);
        });
    });
    let app_state_preview = app_state.clone();

    let on_submit = move |e: Event<FormData>| {
        e.prevent_default();
        let client = app_state.clone();
        let item_id = existing
            .as_ref()
            .map(|f| {
                f.id.to_string()
            });
        let name = title
            .peek()
            .clone();
        let ct = col_type
            .peek()
            .clone();
        let is_group = ct == "collections";
        let ck = col_kind
            .peek()
            .clone();
        let prm = *promoted.peek();
        let auto_unplayed = *latest_auto_unplayed.peek();
        let sort_digital = *latest_sort_digital.peek();
        // 0 is off, and so is an empty field.
        let shuffle = if *latest_shuffle.peek() {
            latest_shuffle_count
                .peek()
                .trim()
                .parse::<i64>()
                .unwrap_or(0)
        } else {
            0
        };
        let current_tags = tags
            .peek()
            .clone();
        let smart_filter_payload = if ck == "smart" {
            Some(smart_collection_filter(
                (flat_collection_filter && is_group).then(|| {
                    cf_rules
                        .peek()
                        .clone()
                }),
                sf_match
                    .peek()
                    .clone(),
                sf_groups
                    .peek()
                    .clone(),
            ))
        } else {
            None
        };
        let ds = default_sort
            .peek()
            .clone();
        let dso = default_sort_order
            .peek()
            .clone();
        let default_sort_payload: Option<Vec<ItemSortBy>> = if ds.is_empty() {
            Some(vec![])
        } else {
            ds.parse::<ItemSortBy>()
                .ok()
                .map(|s| vec![s])
        };
        let default_sort_order_payload: Option<Vec<SortOrder>> = if ds.is_empty() {
            Some(vec![])
        } else {
            default_sort_payload
                .as_ref()
                .map(|_| {
                    vec![dso
                        .parse::<SortOrder>()
                        .unwrap_or(SortOrder::Ascending)]
                })
        };
        // Build image config payload. A GIF poster never gets one — sending
        // `None` here leaves collection_image_config untouched (the backend
        // clears it itself on GIF upload), so a plain "rename and save" can't
        // resurrect a config for what the configurator UI isn't even showing.
        let ot = overlay_type
            .peek()
            .clone();
        let image_config_payload = if *is_gif_poster.peek() {
            None
        } else {
            Some(CollectionImageConfig {
                layout: poster_layout
                    .peek()
                    .parse::<CollectionPosterLayout>()
                    .unwrap_or_default(),
                overlay: match ot.as_str() {
                    "text" => CollectionOverlay::Text {
                        text: {
                            let t = overlay_text
                                .peek()
                                .clone();
                            if t.is_empty() {
                                None
                            } else {
                                Some(t)
                            }
                        },
                        font_size: overlay_font_size
                            .peek()
                            .parse::<u32>()
                            .ok(),
                        font_family: overlay_font_family
                            .peek()
                            .parse()
                            .ok(),
                        font_weight: overlay_font_weight
                            .peek()
                            .parse()
                            .ok(),
                    },
                    "logo" => CollectionOverlay::StreamingLogo {
                        provider_id: logo_provider_id
                            .peek()
                            .unwrap_or(0),
                        provider_name: logo_provider_name
                            .peek()
                            .clone(),
                        logo_path: logo_path
                            .peek()
                            .clone(),
                    },
                    _ => CollectionOverlay::None,
                },
                background_color: background_color
                    .peek()
                    .as_deref()
                    .and_then(|color| HexColor::try_new(color.to_string()).ok()),
            })
        };

        saving.set(true);
        err.set(None);
        let pending_bytes = pending_image_bytes
            .peek()
            .clone();
        spawn(async move {
            let result = if let Some(id) = item_id {
                // Edit existing collection
                let patch = client
                    .execute(PatchItem {
                        item_id: id.clone(),
                        payload: PatchItemPayload {
                            name: Some(name),
                            collection_type: Some(ct),
                            collection_kind: Some(ck),
                            smart_filter: smart_filter_payload,
                            promoted: Some(prm),
                            tags: Some(current_tags),
                            latest_auto_unplayed: Some(if is_group {
                                false
                            } else {
                                auto_unplayed
                            }),
                            latest_sort_digital: Some(if is_group {
                                false
                            } else {
                                sort_digital
                            }),
                            latest_shuffle: Some(if is_group { 0 } else { shuffle }),
                            collection_default_sort: default_sort_payload,
                            collection_default_sort_order: default_sort_order_payload,
                            image_config: image_config_payload,
                            ..Default::default()
                        },
                    })
                    .await;
                if patch.is_ok() {
                    if let Some(bytes) = pending_bytes {
                        let ct = crate::state::detect_image_content_type(&bytes);
                        let _ = client
                            .execute(remux_sdks::remux::UploadItemImage {
                                item_id: id,
                                image_type: "Primary".to_string(),
                                bytes,
                                content_type: ct,
                            })
                            .await;
                    }
                }
                patch
            } else {
                // Create new collection, then patch extra fields the create endpoint doesn't accept
                let info = match client
                    .execute(CreateVirtualFolder {
                        payload: CreateVirtualFolderPayload {
                            name,
                            collection_type: Some(ct),
                            collection_kind: Some(ck),
                            promoted: Some(prm),
                            sort_order: Some(new_sort_order),
                        },
                    })
                    .await
                {
                    Ok(info) => info,
                    Err(e) => return err.set(Some(e.user_message())),
                };
                let Some(new_id) = info.item_id else {
                    return on_done.call(());
                };
                let patch = client
                    .execute(PatchItem {
                        item_id: new_id.clone(),
                        payload: PatchItemPayload {
                            smart_filter: smart_filter_payload,
                            tags: Some(current_tags),
                            latest_auto_unplayed: Some(if is_group {
                                false
                            } else {
                                auto_unplayed
                            }),
                            latest_sort_digital: Some(if is_group {
                                false
                            } else {
                                sort_digital
                            }),
                            latest_shuffle: Some(if is_group { 0 } else { shuffle }),
                            collection_default_sort: default_sort_payload,
                            collection_default_sort_order: default_sort_order_payload,
                            image_config: image_config_payload,
                            ..Default::default()
                        },
                    })
                    .await;
                if patch.is_ok() {
                    if let Some(bytes) = pending_bytes {
                        let ct = crate::state::detect_image_content_type(&bytes);
                        let _ = client
                            .execute(remux_sdks::remux::UploadItemImage {
                                item_id: new_id,
                                image_type: "Primary".to_string(),
                                bytes,
                                content_type: ct,
                            })
                            .await;
                    }
                }
                patch
            };
            match result {
                Ok(_) => on_done.call(()),
                Err(e) => {
                    err.set(Some(e.user_message()));
                    saving.set(false);
                }
            }
        });
    };

    let pending_preview_label = {
        let text = overlay_text.read();
        if text.is_empty() {
            title
                .read()
                .clone()
        } else {
            text.clone()
        }
    };
    let pending_preview_font_size = overlay_font_size
        .read()
        .parse::<u32>()
        .unwrap_or(80)
        / 2;

    rsx! {
        p { class: "modal-title",
            if is_edit { "Edit Collection" } else { "New Collection" }
        }

        form {
            onsubmit: on_submit,
            style: "display:flex;flex-direction:column;gap:14px",

            div { class: "field",
                label { class: "field-label", r#for: "col-title", "Title" }
                input {
                    id: "col-title",
                    r#type: "text",
                    class: "field-input",
                    required: true,
                    value: "{title}",
                    oninput: move |e| title.set(e.value()),
                }
            }

            div { class: "field",
                label { class: "field-label", r#for: "col-type", "Media Kind" }
                select {
                    id: "col-type",
                    class: "select-input",
                    value: "{col_type}",
                    // The built-in recordings library stays what it is.
                    disabled: col_type() == "recordings",
                    onchange: move |e| {
                        col_type.set(e.value());
                    },
                    if col_type() == "recordings" {
                        option { value: "recordings", "Recordings" }
                    }
                    option { value: "movies",      "Movies"      }
                    option { value: "tvshows",     "TV Shows"    }
                    option { value: "episodes",    "Episodes"    }
                    option { value: "mixed",       "Mixed (Movies & Shows)" }
                    option { value: "music",       "Music"       }
                    option { value: "collections", "Collections" }
                    option { value: "playlists",   "Playlists"   }
                }
            }

            div { class: "field",
                label { class: "field-label", r#for: "col-kind", "Collection Kind" }
                select {
                    id: "col-kind",
                    class: "select-input",
                    value: "{col_kind}",
                    disabled: col_type() == "recordings",
                    onchange: move |e| col_kind.set(e.value()),
                    option { value: "smart",  "Smart"  }
                    option { value: "manual", "Manual" }
                }
            }

            div { class: "field",
                label { class: "field-label", "Tags" }
                TagChipInput { tags }
            }

            if is_edit {
                div { class: "field",
                    label { class: "field-label", "Image" }
                    div { style: "display:flex;flex-direction:column;gap:8px",
                        // Preview: local pick takes priority over server image
                        if let Some(preview) = pending_image_preview.read().as_ref() {
                            div { style: "position:relative",
                                img {
                                    src: "{preview}",
                                    style: "width:100%;max-height:180px;object-fit:cover;border-radius:6px;border:1px solid var(--border)",
                                }
                                // Only a locally-picked file needs this DOM approximation of
                                // the text overlay — a server-generated preview (no pending
                                // local file) already has it baked into the image pixels.
                                if *overlay_type.read() == "text" && pending_image_bytes.read().is_some() {
                                    div {
                                        style: "position:absolute;left:10.4%;right:10%;top:50%;transform:translateY(-50%);color:white;font-size:{pending_preview_font_size}px;font-weight:700;line-height:1.08;pointer-events:none;text-shadow:0 2px 12px rgba(0,0,0,.6);overflow-wrap:anywhere",
                                        "{pending_preview_label}"
                                    }
                                }
                                if *previewing.read() {
                                    div {
                                        style: "position:absolute;inset:0;display:flex;align-items:center;justify-content:center;background:rgba(0,0,0,0.45);border-radius:6px",
                                        span { class: "spinner" }
                                    }
                                }
                            }
                        } else if let Some(url) = &current_image_url {
                            if *has_image.read() {
                                {
                                    let is_previewing = *previewing.read();
                                    rsx! {
                                        div { style: "position:relative",
                                            img {
                                                src: "{url}",
                                                style: "width:100%;max-height:180px;object-fit:cover;border-radius:6px;border:1px solid var(--border);display:block",
                                                onload: move |_| previewing.set(false),
                                                onerror: move |_| {
                                                    has_image.set(false);
                                                    previewing.set(false);
                                                },
                                            }
                                            if is_previewing {
                                                div {
                                                    style: "position:absolute;inset:0;display:flex;align-items:center;justify-content:center;background:rgba(0,0,0,0.45);border-radius:6px",
                                                    span { class: "spinner" }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        div { style: "display:flex;flex-wrap:wrap;gap:8px;align-items:center",
                            label {
                                class: "btn btn-ghost",
                                style: "height:30px;font-size:.68rem;padding:0 10px;cursor:pointer",
                                input {
                                    r#type: "file",
                                    accept: "image/*",
                                    style: "display:none",
                                    onchange: move |e| {
                                        spawn(async move {
                                            let files_data = e.files();
                                            if let Some(file_data) = files_data.first() {
                                                if let Ok(raw) = file_data.read_bytes().await {
                                                    let bytes: Vec<u8> = raw.to_vec();
                                                    let ct = crate::state::detect_image_content_type(&bytes);
                                                    let b64 = base64::Engine::encode(
                                                        &base64::engine::general_purpose::STANDARD,
                                                        &bytes
                                                    );
                                                    let data_url = format!("data:{ct};base64,{b64}");
                                                    pending_image_preview.set(Some(data_url));
                                                    pending_image_bytes.set(Some(bytes));
                                                    has_image.set(true);
                                                    has_custom_image_source.set(true);
                                                }
                                            }
                                        });
                                    },
                                }
                                "Choose image"
                            }
                            if *has_image.read() {
                                button {
                                    r#type: "button",
                                    class: "btn btn-ghost",
                                    style: "height:30px;font-size:.68rem;padding:0 10px;color:var(--error);border-color:var(--error);background:rgba(239,68,68,.12)",
                                    onclick: {
                                        let item_id = existing_item_id.clone();
                                        let client = client_for_delete.clone();
                                        move |_| {
                                            let item_id = item_id.clone();
                                            let client = client.clone();
                                            spawn(async move {
                                                if let Some(id) = item_id {
                                                    let _ = client.execute(remux_sdks::remux::DeleteItemImage {
                                                        item_id: id,
                                                        image_type: "Primary".to_string(),
                                                    }).await;
                                                }
                                                pending_image_bytes.set(None);
                                                pending_image_preview.set(None);
                                                has_image.set(false);
                                                has_custom_image_source.set(false);
                                            });
                                        }
                                    },
                                    "Delete"
                                }
                            }
                            if !*is_gif_poster.read() && existing_item_id.is_some() { {
                                let id = existing_item_id
                                    .clone()
                                    .unwrap();
                                rsx! {
                                button {
                                    r#type: "button",
                                    class: "btn btn-ghost",
                                    style: "height:30px;font-size:.68rem;padding:0 10px",
                                    disabled: *previewing.read(),
                                    onclick: {
                                        let client = app_state_preview.clone();
                                        move |_| {
                                            let ot = overlay_type.peek().clone();
                                            let smart_filter = if col_kind.peek().as_str() == "smart" {
                                                Some(smart_collection_filter(
                                                    (flat_collection_filter
                                                        && col_type.peek().as_str() == "collections")
                                                        .then(|| cf_rules.peek().clone()),
                                                    sf_match.peek().clone(),
                                                    sf_groups.peek().clone(),
                                                ))
                                            } else {
                                                None
                                            };
                                            let cfg = CollectionImageConfig {
                                                layout: poster_layout
                                                    .peek()
                                                    .parse::<CollectionPosterLayout>()
                                                    .unwrap_or_default(),
                                                overlay: match ot.as_str() {
                                                    "text" => CollectionOverlay::Text {
                                                        text: {
                                                            let t = overlay_text.peek().clone();
                                                            if t.is_empty() { None } else { Some(t) }
                                                        },
                                                        font_size: overlay_font_size.peek().parse::<u32>().ok(),
                                                        font_family: overlay_font_family.peek().parse().ok(),
                                                        font_weight: overlay_font_weight.peek().parse().ok(),
                                                    },
                                                    "logo" => CollectionOverlay::StreamingLogo {
                                                        provider_id: logo_provider_id.peek().unwrap_or(0),
                                                        provider_name: logo_provider_name.peek().clone(),
                                                        logo_path: logo_path.peek().clone(),
                                                    },
                                                    _ => CollectionOverlay::None,
                                                },
                                                background_color: background_color
                                                    .peek()
                                                    .as_deref()
                                                    .and_then(|color| HexColor::try_new(color.to_string()).ok()),
                                            };
                                            // A locally-picked file already renders live from an
                                            // in-browser data URL (see the file input's onchange
                                            // below) with no server round-trip — nothing to do here.
                                            // This button must never PATCH/upload anything; only the
                                            // real Save action persists changes.
                                            if pending_image_bytes
                                                .peek()
                                                .is_some()
                                            {
                                                return;
                                            }
                                            previewing.set(true);
                                            let client = client.clone();
                                            let id = id.clone();
                                            spawn(async move {
                                                match client
                                                    .execute(remux_sdks::remux::PreviewCollectionImage {
                                                        item_id: id,
                                                        payload: remux_sdks::remux::PreviewCollectionImagePayload {
                                                            image_config: cfg,
                                                            smart_filter,
                                                        },
                                                    })
                                                    .await
                                                {
                                                    Ok(resp) => {
                                                        let data_url = format!(
                                                            "data:{};base64,{}",
                                                            resp.content_type, resp.data
                                                        );
                                                        pending_image_preview.set(Some(data_url));
                                                        previewing.set(false);
                                                    }
                                                    Err(e) => {
                                                        err.set(Some(e.user_message()));
                                                        previewing.set(false);
                                                    }
                                                }
                                            });
                                        }
                                    },
                                    if *previewing.read() { "Updating…" } else { "Update preview" }
                                }
                                }
                            } }
                        }
                    }
                }
            }

            // Image poster configurator (edit mode only). Hidden entirely for
            // a GIF poster — it's served as-is, so there's no config to set.
            if is_edit && !*is_gif_poster.read() {
                if !*has_custom_image_source.read() {
                    div { class: "field",
                        label { class: "field-label", "Layout" }
                        p { class: "field-hint", "Choose how the item posters are arranged in the generated image." }
                        select {
                            class: "select-input",
                            value: "{poster_layout}",
                            oninput: move |e| poster_layout.set(e.value()),
                            option { value: "none", selected: *poster_layout.read() == "none", "None" }
                            option { value: "grid", selected: *poster_layout.read() == "grid", "Grid" }
                            option { value: "row", selected: *poster_layout.read() == "row", "Row" }
                            option { value: "scatter", selected: *poster_layout.read() == "scatter", "Scatter" }
                            option { value: "duotone", selected: *poster_layout.read() == "duotone", "Duotone" }
                        }
                    }
                }
                if !*has_custom_image_source.read() {
                    div { class: "field",
                        label { class: "field-label", r#for: "collection-background-color", "Background color" }
                        p { class: "field-hint",
                            if *poster_layout.read() == "duotone" {
                                "Seeds the Duotone palette. Left empty, it is taken from the posters."
                            } else {
                                "Used as the base color for a bottom-to-top gradient behind the posters."
                            }
                        }
                        input {
                            id: "collection-background-color",
                            r#type: "text",
                            class: "field-input",
                            placeholder: "#000000",
                            title: "Enter a six-digit hex color, with or without # (for example #B20710).",
                            value: "{background_color.read().as_deref().unwrap_or(\"\")}",
                            oninput: move |e| {
                                let value = e.value();
                                background_color_custom.set(!value.trim().is_empty());
                                background_color.set((!value.trim().is_empty()).then_some(value));
                            },
                        }
                    }
                }
                div { class: "field",
                    label { class: "field-label", "Overlay" }
                    p { class: "field-hint",
                        "Select an overlay to add on top of the generated image."
                    }
                    select {
                        class: "select-input",
                        value: "{overlay_type}",
                        onchange: move |e| {
                            let v = e.value();
                            overlay_type.set(v);
                        },
                        option { value: "none", selected: *overlay_type.read() == "none", "None" }
                        option { value: "text", selected: *overlay_type.read() == "text", "Text" }
                        option { value: "logo", selected: *overlay_type.read() == "logo", "Streaming Logo" }
                    }

                    if *overlay_type.read() == "text" {
                        div { style: "display:flex;flex-direction:column;gap:8px;margin-top:8px",
                            input {
                                r#type: "text",
                                class: "field-input",
                                placeholder: "Custom text (leave blank to use collection name)",
                                value: "{overlay_text}",
                                oninput: move |e| overlay_text.set(e.value()),
                            }
                            div { style: "display:flex;flex-wrap:wrap;gap:8px",
                                select {
                                    class: "select-input",
                                    style: "flex:1 1 160px",
                                    value: "{overlay_font_family}",
                                    onchange: move |e| overlay_font_family.set(e.value()),
                                    option { value: "roboto",           selected: *overlay_font_family.read() == "roboto",           "Roboto" }
                                    option { value: "open_sans",        selected: *overlay_font_family.read() == "open_sans",        "Open Sans" }
                                    option { value: "lato",             selected: *overlay_font_family.read() == "lato",             "Lato" }
                                    option { value: "montserrat",       selected: *overlay_font_family.read() == "montserrat",       "Montserrat" }
                                    option { value: "poppins",          selected: *overlay_font_family.read() == "poppins",          "Poppins" }
                                    option { value: "oswald",           selected: *overlay_font_family.read() == "oswald",           "Oswald" }
                                    option { value: "raleway",          selected: *overlay_font_family.read() == "raleway",          "Raleway" }
                                    option { value: "merriweather",     selected: *overlay_font_family.read() == "merriweather",     "Merriweather" }
                                    option { value: "playfair_display", selected: *overlay_font_family.read() == "playfair_display", "Playfair Display" }
                                    option { value: "bebas_neue",       selected: *overlay_font_family.read() == "bebas_neue",       "Bebas Neue" }
                                }
                                select {
                                    class: "select-input",
                                    style: "flex:1 1 96px",
                                    value: "{overlay_font_weight}",
                                    onchange: move |e| overlay_font_weight.set(e.value()),
                                    option { value: "regular", selected: *overlay_font_weight.read() == "regular", "Regular" }
                                    option { value: "bold", selected: *overlay_font_weight.read() == "bold", "Bold" }
                                }
                                input {
                                    r#type: "range",
                                    style: "flex:1 1 140px;min-width:0;accent-color:var(--accent)",
                                    min: "32",
                                    max: "160",
                                    step: "2",
                                    value: "{overlay_font_size}",
                                    oninput: move |e| overlay_font_size.set(e.value()),
                                }
                                span { style: "flex:0 0 42px;text-align:right;font-variant-numeric:tabular-nums", "{overlay_font_size}px" }
                            }
                        }
                    }

                    if *overlay_type.read() == "logo" {
                        div { style: "margin-top:8px",
                            if *providers_loading.read() {
                                span { class: "loading-text", "Loading providers…" }
                            } else if let Some(error) = providers_error.read().as_ref() {
                                p { class: "field-hint", style: "color:var(--error);margin:0", "Could not load providers: {error}" }
                            } else if watch_providers.read().is_empty() {
                                p { class: "field-hint", style: "margin:0", "No streaming providers were returned by TMDB." }
                            } else {
                                select {
                                    class: "select-input",
                                    value: logo_provider_id.read().as_ref().map(|id| id.to_string()).unwrap_or_default(),
                                    onchange: move |e| {
                                        let val = e.value();
                                        if let Ok(pid) = val.parse::<i64>() {
                                            logo_provider_id.set(Some(pid));
                                            // Find logo_path and name from the list
                                            let providers = watch_providers.read();
                                            let selected_provider = providers
                                                .iter()
                                                .find(|p| p.provider_id == pid)
                                                .map(|p| {
                                                    (p.provider_name.clone(), p.logo_path.clone(), p.color.clone())
                                                });
                                            drop(providers);
                                            if let Some((provider_name, provider_logo, provider_color)) = selected_provider {
                                                logo_provider_name.set(Some(provider_name));
                                                logo_path.set(provider_logo);
                                                if !*background_color_custom.peek() {
                                                    if let Some(color) = provider_color {
                                                        background_color.set(Some(color));
                                                    }
                                                }
                                            }
                                        } else {
                                            logo_provider_id.set(None);
                                            logo_provider_name.set(None);
                                            logo_path.set(None);
                                        }
                                    },
                                    option { value: "", "— Select provider —" }
                                    for p in watch_providers.read().iter().filter(|provider| has_transparent_provider_wordmark(&provider.provider_name)) {
                                        option {
                                            value: "{p.provider_id}",
                                            selected: *logo_provider_id.read() == Some(p.provider_id),
                                            "{p.provider_name}"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

            }

            if is_edit {
                div { style: "height:1px;background:var(--border);margin:2px 0" }
            }

            ToggleRow {
                label: "Promote to Library",
                checked: *promoted.read(),
                on_change: move |v| promoted.set(v),
            }

            if col_type.read().as_str() != "collections" {
                ToggleRow {
                    label: "Latest: Unplayed Only",
                    description: "Hides watched items from Latest, which clients usually show as a home row.",
                    checked: *latest_auto_unplayed.read(),
                    on_change: move |v| latest_auto_unplayed.set(v),
                }

                ToggleRow {
                    label: "Latest: Sort by Digital Release",
                    description: "Sorts Latest by digital release date, which clients usually show as a home row.",
                    checked: *latest_sort_digital.read(),
                    on_change: move |v| latest_sort_digital.set(v),
                }

                ToggleRow {
                    label: "Latest: Shuffle",
                    description: "Mixes up the first items of Latest every time it loads. Clients usually show Latest as a home row. The collection itself keeps its order.",
                    checked: *latest_shuffle.read(),
                    on_change: move |v| latest_shuffle.set(v),
                }

                if *latest_shuffle.read() {
                    div { class: "field",
                        label { class: "field-label", "Items to Shuffle" }
                        p { class: "field-hint", "For example, 50 with a popularity sort shows a mix of the 50 most popular items." }
                        input {
                            class: "field-input",
                            r#type: "number",
                            min: "2",
                            max: "500",
                            value: "{latest_shuffle_count}",
                            oninput: move |e| latest_shuffle_count.set(e.value()),
                        }
                    }
                }
            }

            if col_kind.read().as_str() == "smart" {
                if col_type.read().as_str() == "collections" {
                    if flat_collection_filter {
                        CollectionRuleEditor {
                            rules: cf_rules,
                            hint: "Choose which collections this smart collection contains.",
                        }
                    } else {
                        FilterRuleEditor {
                            match_mode: sf_match,
                            groups: sf_groups,
                            allowed_fields: vec!["collection_id"],
                            title: "Collection Filters",
                        }
                    }
                } else {
                    // The collection's own type already says what it holds, so
                    // "media kind" is only offered on a user's filters.
                    FilterRuleEditor {
                        match_mode: sf_match,
                        groups: sf_groups,
                        hidden_fields: vec!["media_kind", "collection_tag"],
                    }

                    div { class: "field",
                        label { class: "field-label", "Default Sort Override" }
                        p { class: "field-hint", "Overrides the sort order when the client sends no preference or its default (Sort Name). Note: the client UI may still show its own sort label." }
                        div { style: "display:flex;gap:8px",
                            select {
                                class: "select-input",
                                style: "flex:1;min-width:0",
                                value: "{default_sort}",
                                onchange: move |e| default_sort.set(e.value()),
                                option { value: "", selected: default_sort.read().is_empty(), "— None —" }
                                if sf_groups.read().iter().flat_map(|g| g.rules.iter()).any(|r| matches!(r, remux_sdks::remux::FilterRule::Catalog { .. })) {
                                    option { value: "CatalogOrder", selected: *default_sort.read() == "CatalogOrder", "Catalog Order" }
                                }
                                option { value: "DatePlayed",         selected: *default_sort.read() == "DatePlayed",         "Date Played" }
                                option { value: "SortName",           selected: *default_sort.read() == "SortName",           "Name" }
                                option { value: "PremiereDate",       selected: *default_sort.read() == "PremiereDate",       "Release Date" }
                                option { value: "DigitalReleaseDate", selected: *default_sort.read() == "DigitalReleaseDate", "Digital Release Date" }
                                option { value: "DateCreated",        selected: *default_sort.read() == "DateCreated",        "Date Added" }
                                option { value: "CommunityRating",    selected: *default_sort.read() == "CommunityRating",    "Community Rating" }
                                option { value: "PopularityDay",      selected: *default_sort.read() == "PopularityDay",      "Popularity (Today)" }
                                option { value: "PopularityWeek",     selected: *default_sort.read() == "PopularityWeek",     "Popularity (This Week)" }
                                option { value: "PopularityMonth",    selected: *default_sort.read() == "PopularityMonth",    "Popularity (This Month)" }
                                option { value: "PopularityAllTime",  selected: *default_sort.read() == "PopularityAllTime",  "Popularity (All Time)" }
                                option { value: "TrendingWeek",       selected: *default_sort.read() == "TrendingWeek",       "Trending (7 days)" }
                                option { value: "TrendingMonth",      selected: *default_sort.read() == "TrendingMonth",      "Trending (30 days)" }
                                option { value: "Random",             selected: *default_sort.read() == "Random",             "Random" }
                            }
                            if !default_sort.read().is_empty() && *default_sort.read() != "Random" {
                                select {
                                    class: "select-input",
                                    style: "flex:0 0 auto;width:auto",
                                    value: "{default_sort_order}",
                                    onchange: move |e| default_sort_order.set(e.value()),
                                    option { value: "Ascending",  selected: *default_sort_order.read() == "Ascending",  "Asc" }
                                    option { value: "Descending", selected: *default_sort_order.read() == "Descending", "Desc" }
                                }
                            }
                        }
                    }
                }
            }

            if let Some(e) = err.read().as_ref() {
                ErrorAlert { message: e.clone() }
            }

            FormActions {
                if is_edit {
                    button {
                        r#type: "button",
                        class: "btn btn-ghost",
                        style: "color:var(--error);border-color:var(--error);margin-right:auto",
                        onclick: {
                            let client = app_state_delete.clone();
                            let name = delete_name.clone();
                            move |_| {
                                let client = client.clone();
                                let name = name.clone();
                                spawn(async move {
                                    let _ = client.execute(DeleteVirtualFolder { name }).await;
                                    on_done.call(());
                                });
                            }
                        },
                        "Delete"
                    }
                }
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
    }
}

#[cfg(test)]
mod collection_cover_tests {
    use super::*;

    #[test]
    fn only_a_gif_cover_hides_the_configurator() {
        assert!(untracked_gif(None, Some(CollectionCover::Gif)));
        // Covers from before the configurator: an upload, or a generated
        // fallback (no `collection_cover`), keep it.
        assert!(!untracked_gif(None, Some(CollectionCover::Uploaded)));
        assert!(!untracked_gif(None, None));
        assert!(!untracked_gif(
            Some(&CollectionImageConfig::default()),
            None
        ));
    }
}

#[cfg(test)]
mod collection_filter_tests {
    use super::*;
    use remux_sdks::remux::SetOp;
    use uuid::Uuid;

    fn collection_rule(n: u128) -> FilterRule {
        FilterRule::CollectionId {
            op: SetOp::In,
            ids: vec![Uuid::from_u128(n)],
        }
    }

    fn group(match_mode: FilterMatchMode, rules: Vec<FilterRule>) -> FilterGroup {
        FilterGroup { match_mode, rules }
    }

    fn filter(groups: Vec<FilterGroup>) -> CollectionFilter {
        CollectionFilter {
            match_mode: FilterMatchMode::All,
            groups,
        }
    }

    #[test]
    fn simple_filters_use_the_flat_list() {
        assert!(is_flat_collection_filter(None));
        assert!(is_flat_collection_filter(Some(&filter(vec![]))));
        assert!(is_flat_collection_filter(Some(&filter(vec![
            FilterGroup::default()
        ]))));
        assert!(is_flat_collection_filter(Some(&filter(vec![group(
            FilterMatchMode::All,
            vec![collection_rule(1), collection_rule(2)],
        )]))));
        // A single rule means the same under AND and OR.
        assert!(is_flat_collection_filter(Some(&filter(vec![group(
            FilterMatchMode::Any,
            vec![collection_rule(1)],
        )]))));
        // Empty groups don't count.
        assert!(is_flat_collection_filter(Some(&filter(vec![
            FilterGroup::default(),
            group(FilterMatchMode::All, vec![collection_rule(1)]),
        ]))));
    }

    #[test]
    fn filters_the_flat_list_cannot_express_keep_the_grouped_editor() {
        // OR across several rules.
        assert!(!is_flat_collection_filter(Some(&filter(vec![group(
            FilterMatchMode::Any,
            vec![collection_rule(1), collection_rule(2)],
        )]))));
        // Several groups.
        assert!(!is_flat_collection_filter(Some(&filter(vec![
            group(FilterMatchMode::All, vec![collection_rule(1)]),
            group(FilterMatchMode::All, vec![collection_rule(2)]),
        ]))));
    }

    #[test]
    fn a_flat_list_is_saved_as_one_all_group() {
        let saved = smart_collection_filter(
            Some(vec![collection_rule(1), collection_rule(2)]),
            FilterMatchMode::Any,
            vec![group(FilterMatchMode::Any, vec![collection_rule(9)])],
        );
        assert_eq!(saved.match_mode, FilterMatchMode::All);
        assert_eq!(
            saved.groups,
            vec![group(
                FilterMatchMode::All,
                vec![collection_rule(1), collection_rule(2)]
            )]
        );
    }

    #[test]
    fn the_grouped_editor_state_is_saved_unchanged() {
        let groups = vec![
            group(
                FilterMatchMode::Any,
                vec![collection_rule(1), collection_rule(2)],
            ),
            group(FilterMatchMode::All, vec![collection_rule(3)]),
        ];
        let saved = smart_collection_filter(None, FilterMatchMode::Any, groups.clone());
        assert_eq!(saved.match_mode, FilterMatchMode::Any);
        assert_eq!(saved.groups, groups);
    }
}
