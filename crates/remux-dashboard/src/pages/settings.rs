use super::{stream_sorting_description, DEVICE_SORTING_HINT};
use crate::{
    components::{Card, ErrorAlert, FormActions, LoadingText, SuccessAlert, ToggleRow},
    state::AppState,
};
use dioxus::prelude::*;
use remux_sdks::remux::{
    CountryInfo, CultureDto, DefaultWebClient, EmbeddedSubtitleHandling,
    EncodingOptions, GetCountries, GetCultures, GetEncodingConfiguration,
    GetIntroConfiguration, GetSystemConfiguration, HardwareAccelerationType,
    IntroOptions, IntroOrder, IntroTriggers, ServerConfiguration, SortMediaSourcesMode,
    StartTask, UpdateEncodingConfiguration, UpdateIntroConfiguration,
    UpdateSystemConfiguration,
};

#[component]
pub fn ServerSettingsCard(app_state: AppState) -> Element {
    let mut base_cfg: Signal<Option<ServerConfiguration>> = use_signal(|| None);
    let mut server_name = use_signal(String::new);
    let mut metadata_country = use_signal(|| "US".to_string());
    let mut metadata_language = use_signal(|| "en".to_string());
    let mut default_web_client = use_signal(DefaultWebClient::default);
    let mut countries: Signal<Vec<CountryInfo>> = use_signal(Vec::new);
    let mut cultures: Signal<Vec<CultureDto>> = use_signal(Vec::new);
    let mut catalog_max_items = use_signal(|| 100_i64);
    let mut meta_concurrency = use_signal(|| 20_i64);
    let mut addon_fetch_timeout_secs = use_signal(|| 5_i64);
    let mut stream_ttl_secs =
        use_signal(|| ServerConfiguration::DEFAULT_STREAM_TTL_SECS);
    let mut series_cast_limit =
        use_signal(|| ServerConfiguration::DEFAULT_SERIES_CAST_LIMIT);
    let mut filter_digital_release = use_signal(|| true);
    let mut digital_release_buffer = use_signal(|| 0_i64);
    let mut subtitle_languages = use_signal(String::new);
    let mut quick_connect_enabled = use_signal(|| true);
    let mut enable_next_up_in_continue_watching = use_signal(|| false);
    let mut force_default_view_order = use_signal(|| false);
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
                    server_name.set(
                        cfg.server_name
                            .clone()
                            .unwrap_or_default(),
                    );
                    metadata_country.set(
                        cfg.metadata_country_code
                            .clone()
                            .unwrap_or_else(|| "US".to_string()),
                    );
                    metadata_language.set(
                        cfg.preferred_metadata_language
                            .clone()
                            .unwrap_or_else(|| "en".to_string()),
                    );
                    default_web_client.set(
                        cfg.default_web_client
                            .unwrap_or_default(),
                    );
                    catalog_max_items.set(
                        cfg.catalog_max_items
                            .unwrap_or(100),
                    );
                    meta_concurrency.set(cfg.meta_concurrency);
                    addon_fetch_timeout_secs.set(
                        cfg.addon_fetch_timeout_secs
                            .unwrap_or(5),
                    );
                    stream_ttl_secs.set(cfg.stream_ttl_secs());
                    series_cast_limit.set(
                        cfg.series_cast_limit
                            .unwrap_or(ServerConfiguration::DEFAULT_SERIES_CAST_LIMIT),
                    );
                    filter_digital_release.set(cfg.filter_by_digital_release_date);
                    digital_release_buffer.set(cfg.digital_release_buffer_days);
                    subtitle_languages.set(
                        cfg.subtitle_languages
                            .as_deref()
                            .map(|v| v.join(", "))
                            .unwrap_or_default(),
                    );
                    quick_connect_enabled.set(
                        cfg.quick_connect_available
                            .unwrap_or(true),
                    );
                    enable_next_up_in_continue_watching.set(
                        cfg.enable_next_up_in_continue_watching
                            .unwrap_or(false),
                    );
                    force_default_view_order.set(
                        cfg.force_default_view_order
                            .unwrap_or(false),
                    );
                    base_cfg.set(Some(cfg));
                }
                Err(e) => error.set(Some(format!("Failed to load settings: {e}"))),
            }
            if let Ok(list) = client
                .execute(GetCountries)
                .await
            {
                countries.set(list);
            }
            if let Ok(list) = client
                .execute(GetCultures)
                .await
            {
                cultures.set(list);
            }
            loading.set(false);
        });
    });

    let on_submit = move |e: Event<FormData>| {
        e.prevent_default();
        let client = app_state.clone();
        let name = server_name
            .peek()
            .clone();
        let country = metadata_country
            .peek()
            .clone();
        let language = metadata_language
            .peek()
            .clone();
        let web_client = *default_web_client.peek();
        let max = *catalog_max_items.peek();
        let concurrency = *meta_concurrency.peek();
        let addon_timeout = *addon_fetch_timeout_secs.peek();
        let stream_ttl = *stream_ttl_secs.peek();
        let cast_limit = *series_cast_limit.peek();
        let filter_dr = *filter_digital_release.peek();
        let dr_buffer = *digital_release_buffer.peek();
        let sub_langs_str = subtitle_languages
            .peek()
            .clone();
        let qc_enabled = *quick_connect_enabled.peek();
        let next_up_unified = *enable_next_up_in_continue_watching.peek();
        let force_view_order = *force_default_view_order.peek();

        let mut cfg = base_cfg
            .peek()
            .clone()
            .unwrap_or_default();
        cfg.server_name = Some(name);
        cfg.metadata_country_code = Some(country);
        cfg.preferred_metadata_language = Some(language);
        cfg.default_web_client = Some(web_client);
        cfg.quick_connect_available = Some(qc_enabled);
        cfg.enable_next_up_in_continue_watching = Some(next_up_unified);
        cfg.force_default_view_order = Some(force_view_order);
        cfg.catalog_max_items = Some(max);
        cfg.meta_concurrency = concurrency;
        cfg.addon_fetch_timeout_secs = Some(addon_timeout);
        cfg.stream_ttl_secs = Some(stream_ttl);
        cfg.series_cast_limit = Some(cast_limit.max(0));
        cfg.filter_by_digital_release_date = filter_dr;
        cfg.digital_release_buffer_days = dr_buffer;
        cfg.subtitle_languages = Some(
            sub_langs_str
                .split(',')
                .map(|s| {
                    s.trim()
                        .to_lowercase()
                })
                .filter(|s| !s.is_empty())
                .collect(),
        );

        saving.set(true);
        error.set(None);
        saved.set(false);
        spawn(async move {
            match client
                .execute(UpdateSystemConfiguration { config: cfg })
                .await
            {
                Ok(_) => saved.set(true),
                Err(e) => error.set(Some(e.user_message())),
            }
            saving.set(false);
        });
    };

    let stream_ttl_min = *ServerConfiguration::STREAM_TTL_SECS_RANGE.start();
    let stream_ttl_max = *ServerConfiguration::STREAM_TTL_SECS_RANGE.end();
    rsx! {
        Card { title: "General Settings",
            if *loading.read() {
                LoadingText {}
            } else {
                form {
                        onsubmit: on_submit,
                        style: "display:flex;flex-direction:column;gap:14px",

                        div { class: "field",
                            label { class: "field-label", r#for: "s-name", "Server Name" }
                            input {
                                id: "s-name",
                                r#type: "text",
                                class: "field-input",
                                value: "{server_name}",
                                oninput: move |e| server_name.set(e.value()),
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "s-country", "Metadata Country" }
                            select {
                                id: "s-country",
                                class: "select-input",
                                value: "{metadata_country}",
                                onchange: move |e| metadata_country.set(e.value()),
                                for country in countries.read().iter() {
                                    option {
                                        value: "{country.two_letter_iso_region_name}",
                                        selected: metadata_country.read().as_str() == country.two_letter_iso_region_name,
                                        "{country.name} ({country.two_letter_iso_region_name})"
                                    }
                                }
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "s-language", "Metadata Language" }
                            select {
                                id: "s-language",
                                class: "select-input",
                                value: "{metadata_language}",
                                onchange: move |e| metadata_language.set(e.value()),
                                for culture in cultures.read().iter() {
                                    option {
                                        value: "{culture.two_letter_iso_language_name}",
                                        selected: metadata_language.read().as_str() == culture.two_letter_iso_language_name,
                                        "{culture.display_name} ({culture.two_letter_iso_language_name})"
                                    }
                                }
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "s-web-client", "Default Web Client" }
                            select {
                                id: "s-web-client",
                                class: "select-input",
                                value: "{default_web_client.read().as_str()}",
                                onchange: move |e| default_web_client.set(DefaultWebClient::from_str_lossy(&e.value())),
                                for client in DefaultWebClient::ALL {
                                    option {
                                        value: "{client.as_str()}",
                                        selected: *default_web_client.read() == client,
                                        "{client.label()}"
                                    }
                                }
                            }
                            p { class: "field-hint", "Opened when you visit the server address. Both clients stay available at /web/ and /remux/." }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "s-max", "Catalog Max Items" }
                            input {
                                id: "s-max",
                                r#type: "number",
                                class: "field-input",
                                min: "1",
                                value: "{catalog_max_items}",
                                oninput: move |e| {
                                    if let Ok(n) = e.value().parse::<i64>() {
                                        catalog_max_items.set(n);
                                    }
                                },
                            }
                            p { class: "field-hint",
                                "Maximum number of items imported per catalog."
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "s-concurrency", "Metadata Concurrency" }
                            input {
                                id: "s-concurrency",
                                r#type: "number",
                                class: "field-input",
                                min: "1",
                                max: "200",
                                value: "{meta_concurrency}",
                                oninput: move |e| {
                                    if let Ok(n) = e.value().parse::<i64>() {
                                        meta_concurrency.set(n);
                                    }
                                },
                            }
                            p { class: "field-hint",
                                "Number of items to enrich with metadata concurrently during library import. Higher values are faster but increase memory usage and may trigger rate limits on metadata sources. Default: 12."
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "s-addon-timeout", "Addon Fetch Timeout (seconds)" }
                            input {
                                id: "s-addon-timeout",
                                r#type: "number",
                                class: "field-input",
                                min: "1",
                                max: "120",
                                value: "{addon_fetch_timeout_secs}",
                                oninput: move |e| {
                                    if let Ok(n) = e.value().parse::<i64>() {
                                        addon_fetch_timeout_secs.set(n);
                                    }
                                },
                            }
                            p { class: "field-hint",
                                "Max time to wait for a single metadata addon's response before treating it as failed and moving on. Lower values keep a slow or unreachable addon from stalling a refresh; higher values give slow addons more room to respond. Default: 5."
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "s-stream-ttl", "Stream List Cache (seconds)" }
                            input {
                                id: "s-stream-ttl",
                                r#type: "number",
                                class: "field-input",
                                min: "{stream_ttl_min}",
                                max: "{stream_ttl_max}",
                                value: "{stream_ttl_secs}",
                                oninput: move |e| {
                                    if let Ok(n) = e.value().parse::<i64>() {
                                        stream_ttl_secs.set(n);
                                    }
                                },
                            }
                            p { class: "field-hint",
                                "How long an item's stream list from each addon is reused before the addon is asked again. Lower values keep lists fresher; higher values make fewer addon calls. {stream_ttl_min} to {stream_ttl_max}. Default: 60."
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "s-series-cast", "Series Cast Limit" }
                            input {
                                id: "s-series-cast",
                                r#type: "number",
                                class: "field-input",
                                min: "0",
                                value: "{series_cast_limit}",
                                oninput: move |e| {
                                    if let Ok(n) = e.value().parse::<i64>() {
                                        series_cast_limit.set(n);
                                    }
                                },
                            }
                            p { class: "field-hint",
                                "How many cast members a series keeps, the ones in the most episodes. Long-running shows list hundreds of one-episode actors, who stay on their episodes as guest stars. 0 keeps everyone. Applies on the next metadata refresh. Default: 50."
                            }
                        }

                        div { class: "field",
                            ToggleRow {
                                label: "Filter by digital release date",
                                description: "Hide items that haven't been digitally released yet. Items released theatrically within the past year are always hidden when no digital date is available.",
                                checked: *filter_digital_release.read(),
                                on_change: move |v| filter_digital_release.set(v),
                            }
                        }

                        if *filter_digital_release.read() {
                            div { class: "field",
                                label { class: "field-label", r#for: "s-dr-buf", "Release buffer (days)" }
                                input {
                                    id: "s-dr-buf",
                                    r#type: "number",
                                    class: "field-input",
                                    min: "0",
                                    max: "365",
                                    value: "{digital_release_buffer}",
                                    oninput: move |e| {
                                        if let Ok(n) = e.value().parse::<i64>() {
                                            digital_release_buffer.set(n);
                                        }
                                    },
                                }
                                p { class: "field-hint",
                                    "Show items releasing up to this many days in the future. 0 = today or earlier only."
                                }
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "s-sub-langs", "Subtitle Languages" }
                            input {
                                id: "s-sub-langs",
                                r#type: "text",
                                class: "field-input",
                                placeholder: "en, de, fr",
                                value: "{subtitle_languages}",
                                oninput: move |e| subtitle_languages.set(e.value()),
                            }
                            p { class: "field-hint",
                                "Comma-separated ISO 639-1 codes (e.g. \"en, de\"). "
                                "Only subtitles in these languages are shown and the first match is selected by default. "
                                "Leave empty to show all subtitles without a default."
                            }
                        }

                        div { class: "field",
                            ToggleRow {
                                label: "Enable QuickConnect",
                                description: "Allow clients to log in by entering a code shown on the login screen.",
                                checked: *quick_connect_enabled.read(),
                                on_change: move |v| quick_connect_enabled.set(v),
                            }
                        }

                        div { class: "field",
                            ToggleRow {
                                label: "Include Next Up in Continue Watching",
                                description: "Add the next released episode of a started series when that series has no episode currently in progress. Disabled by default.",
                                checked: *enable_next_up_in_continue_watching.read(),
                                on_change: move |v| enable_next_up_in_continue_watching.set(v),
                            }
                        }

                        div { class: "field",
                            ToggleRow {
                                label: "Force default library order",
                                description: "Ignore users' own home screen ordering and show everyone the library order set in the dashboard. Users' saved orders are kept and apply again when this is off.",
                                checked: *force_default_view_order.read(),
                                on_change: move |v| force_default_view_order.set(v),
                            }
                        }

                        if let Some(err) = error.read().as_ref() {
                            ErrorAlert { message: err.clone() }
                        }
                        if *saved.read() {
                            SuccessAlert { message: "Settings saved.".to_string() }
                        }

                        FormActions {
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

#[component]
pub fn PlaybackSettingsCard(app_state: AppState) -> Element {
    let mut encoding_preset = use_signal(|| "ultrafast".to_string());
    let mut hw_accel = use_signal(|| "none".to_string());
    let mut auto_detect = use_signal(|| true);
    let mut enable_tonemapping = use_signal(|| false);
    let mut enable_vpp_tonemapping = use_signal(|| false);
    let mut tonemapping_algorithm = use_signal(|| "hable".to_string());
    let mut tonemapping_desat = use_signal(|| 0.0_f32);
    let mut tonemapping_peak = use_signal(|| 0.0_f32);
    let mut allow_hevc_encoding = use_signal(|| false);
    let mut allow_av1_encoding = use_signal(|| false);
    let mut h264_crf = use_signal(|| 23_u32);
    let mut h265_crf = use_signal(|| 28_u32);
    let mut normalize_audio_loudness = use_signal(|| false);
    let mut enable_video_transcoding = use_signal(|| true);
    let mut enable_audio_transcoding = use_signal(|| true);
    let mut enable_remuxing = use_signal(|| true);
    let mut subtitle_mode = use_signal(|| "Burn".to_string());
    let mut deduplicate_subtitle_tracks = use_signal(|| true);
    let mut max_external_subtitles_per_language = use_signal(|| 1_i64);
    let mut base_cfg: Signal<Option<ServerConfiguration>> = use_signal(|| None);
    let mut min_resume_pct = use_signal(|| 5_i64);
    let mut max_resume_pct = use_signal(|| 90_i64);
    let mut min_resume_duration_seconds = use_signal(|| 90_i64);
    let mut loading = use_signal(|| true);
    let mut saving = use_signal(|| false);
    let mut error = use_signal(|| Option::<String>::None);
    let mut saved = use_signal(|| false);

    let app_state_load = app_state.clone();
    use_effect(move || {
        let client = app_state_load.clone();
        spawn(async move {
            if let Ok(cfg) = client
                .execute(GetSystemConfiguration)
                .await
            {
                min_resume_pct.set(
                    cfg.min_resume_pct
                        .unwrap_or(5),
                );
                max_resume_pct.set(
                    cfg.max_resume_pct
                        .unwrap_or(90),
                );
                min_resume_duration_seconds.set(
                    cfg.min_resume_duration_seconds
                        .unwrap_or(90),
                );
                deduplicate_subtitle_tracks.set(
                    cfg.deduplicate_subtitle_tracks
                        .unwrap_or(true),
                );
                max_external_subtitles_per_language.set(
                    cfg.max_external_subtitles_per_language
                        .unwrap_or(1),
                );
                base_cfg.set(Some(cfg));
            }
            match client
                .execute(GetEncodingConfiguration)
                .await
            {
                Ok(opts) => {
                    encoding_preset.set(
                        opts.encoding_preset
                            .unwrap_or_default()
                            .to_string(),
                    );
                    auto_detect.set(
                        opts.auto_detect_hardware_acceleration
                            .unwrap_or(true),
                    );
                    let accel_str = match opts
                        .hardware_acceleration_type
                        .unwrap_or_default()
                    {
                        HardwareAccelerationType::None => "none",
                        HardwareAccelerationType::Vaapi => "vaapi",
                        HardwareAccelerationType::Nvenc => "nvenc",
                        HardwareAccelerationType::Qsv => "qsv",
                        HardwareAccelerationType::Amf => "amf",
                        HardwareAccelerationType::VideoToolbox => "videotoolbox",
                        HardwareAccelerationType::V4l2m2m => "v4l2m2m",
                        HardwareAccelerationType::Rkmpp => "rkmpp",
                    };
                    hw_accel.set(accel_str.to_string());
                    enable_tonemapping.set(
                        opts.enable_tonemapping
                            .unwrap_or(false),
                    );
                    enable_vpp_tonemapping.set(
                        opts.enable_vpp_tonemapping
                            .unwrap_or(false),
                    );
                    tonemapping_algorithm.set(
                        opts.tonemapping_algorithm
                            .unwrap_or_else(|| "hable".to_string()),
                    );
                    tonemapping_desat.set(
                        opts.tonemapping_desat
                            .unwrap_or(0.0),
                    );
                    tonemapping_peak.set(
                        opts.tonemapping_peak
                            .unwrap_or(0.0),
                    );
                    allow_hevc_encoding.set(
                        opts.allow_hevc_encoding
                            .unwrap_or(true),
                    );
                    allow_av1_encoding.set(
                        opts.allow_av1_encoding
                            .unwrap_or(false),
                    );
                    h264_crf.set(
                        opts.h264_crf
                            .unwrap_or(23),
                    );
                    h265_crf.set(
                        opts.h265_crf
                            .unwrap_or(28),
                    );
                    normalize_audio_loudness.set(
                        opts.normalize_audio_loudness
                            .unwrap_or(true),
                    );
                    enable_video_transcoding.set(
                        opts.enable_video_transcoding
                            .unwrap_or(true),
                    );
                    enable_audio_transcoding.set(
                        opts.enable_audio_transcoding
                            .unwrap_or(true),
                    );
                    enable_remuxing.set(
                        opts.enable_remuxing
                            .unwrap_or(true),
                    );
                    subtitle_mode.set(
                        opts.subtitle_mode
                            .unwrap_or(EmbeddedSubtitleHandling::Burn)
                            .to_string(),
                    );
                }
                Err(e) => error.set(Some(format!("Failed to load settings: {e}"))),
            }
            loading.set(false);
        });
    });

    let on_submit = move |e: Event<FormData>| {
        e.prevent_default();
        let client = app_state.clone();
        let accel_type = match hw_accel
            .peek()
            .as_str()
        {
            "vaapi" => HardwareAccelerationType::Vaapi,
            "nvenc" => HardwareAccelerationType::Nvenc,
            "qsv" => HardwareAccelerationType::Qsv,
            "amf" => HardwareAccelerationType::Amf,
            "videotoolbox" => HardwareAccelerationType::VideoToolbox,
            "v4l2m2m" => HardwareAccelerationType::V4l2m2m,
            "rkmpp" => HardwareAccelerationType::Rkmpp,
            _ => HardwareAccelerationType::None,
        };
        let opts = EncodingOptions {
            encoding_preset: encoding_preset
                .peek()
                .parse()
                .ok(),
            hardware_acceleration_type: Some(accel_type),
            vaapi_device: None,
            vaapi_driver: None,
            auto_detect_hardware_acceleration: Some(*auto_detect.peek()),
            enable_tonemapping: Some(*enable_tonemapping.peek()),
            enable_vpp_tonemapping: Some(*enable_vpp_tonemapping.peek()),
            tonemapping_algorithm: Some(
                tonemapping_algorithm
                    .peek()
                    .clone(),
            ),
            tonemapping_desat: Some(*tonemapping_desat.peek()),
            tonemapping_peak: Some(*tonemapping_peak.peek()),
            allow_hevc_encoding: Some(*allow_hevc_encoding.peek()),
            allow_av1_encoding: Some(*allow_av1_encoding.peek()),
            h264_crf: Some(*h264_crf.peek()),
            h265_crf: Some(*h265_crf.peek()),
            enable_video_transcoding: Some(*enable_video_transcoding.peek()),
            enable_audio_transcoding: Some(*enable_audio_transcoding.peek()),
            enable_remuxing: Some(*enable_remuxing.peek()),
            normalize_audio_loudness: Some(*normalize_audio_loudness.peek()),
            subtitle_mode: subtitle_mode
                .peek()
                .parse::<EmbeddedSubtitleHandling>()
                .ok(),
        };
        let min_pct = *min_resume_pct.peek();
        let max_pct = *max_resume_pct.peek();
        let min_dur = *min_resume_duration_seconds.peek();
        let mut server_cfg = base_cfg
            .peek()
            .clone()
            .unwrap_or_default();
        server_cfg.min_resume_pct = Some(min_pct);
        server_cfg.max_resume_pct = Some(max_pct);
        server_cfg.min_resume_duration_seconds = Some(min_dur);
        server_cfg.deduplicate_subtitle_tracks =
            Some(*deduplicate_subtitle_tracks.peek());
        server_cfg.max_external_subtitles_per_language =
            Some(*max_external_subtitles_per_language.peek());

        saving.set(true);
        error.set(None);
        saved.set(false);
        spawn(async move {
            let enc_result = client
                .execute(UpdateEncodingConfiguration { config: opts })
                .await;
            let srv_result = client
                .execute(UpdateSystemConfiguration { config: server_cfg })
                .await;
            match enc_result.and(srv_result) {
                Ok(_) => saved.set(true),
                Err(e) => error.set(Some(e.user_message())),
            }
            saving.set(false);
        });
    };

    rsx! {
        Card { title: "Playback",
            if *loading.read() {
                LoadingText {}
            } else {
                form { onsubmit: on_submit, style: "display:flex;flex-direction:column;gap:14px",
                        div { class: "field",
                            ToggleRow {
                                label: "Video Transcoding",
                                description: "Allow the server to re-encode video streams. When disabled, the video track is always copied as-is (remux). Per-user policy can restrict this further.",
                                checked: *enable_video_transcoding.read(),
                                on_change: move |v| enable_video_transcoding.set(v),
                            }
                        }

                        div { class: "field",
                            ToggleRow {
                                label: "Audio Transcoding",
                                description: "Allow the server to re-encode audio streams. When disabled, audio is always copied as-is. Per-user policy can restrict this further.",
                                checked: *enable_audio_transcoding.read(),
                                on_change: move |v| enable_audio_transcoding.set(v),
                            }
                        }

                        div { class: "field",
                            ToggleRow {
                                label: "Remuxing",
                                description: "Allow the server to remux streams (copy video and audio into a different container). When disabled, pure remux requests fall back to direct play. Audio and video transcoding remain independently controlled. Per-user policy can restrict this further.",
                                checked: *enable_remuxing.read(),
                                on_change: move |v| enable_remuxing.set(v),
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", "Unsupported Subtitle Handling" }
                            div { class: "field-hint",
                                "Fallback for an embedded subtitle the client device doesn't support, used when extraction isn't attempted (local files always try extraction first; remote sources never extract). Burn encodes it into the video. Strip removes it from the media source so the client never sees it — no subtitle-triggered transcoding."
                            }
                            select {
                                class: "select-input",
                                value: subtitle_mode.read().clone(),
                                onchange: move |e| subtitle_mode.set(e.value()),
                                option { value: "Burn", "Burn into video (default)" }
                                option { value: "Strip", "Strip (remove, no transcoding)" }
                            }
                        }

                        div { class: "field",
                            ToggleRow {
                                label: "Deduplicate Subtitle Tracks",
                                description: "When a language has both an embedded and an addon-external subtitle, show only the one that actually plays without a slow re-encode/extraction. Turn off to see every subtitle option, even redundant ones.",
                                checked: *deduplicate_subtitle_tracks.read(),
                                on_change: move |v| deduplicate_subtitle_tracks.set(v),
                            }
                        }

                        if !*deduplicate_subtitle_tracks.read() {
                            div { class: "field",
                                label { class: "field-label", r#for: "pb-max-external-subs", "Max External Subtitles Per Language" }
                                input {
                                    id: "pb-max-external-subs",
                                    r#type: "number",
                                    class: "field-input",
                                    min: "0",
                                    value: "{max_external_subtitles_per_language}",
                                    oninput: move |e| {
                                        if let Ok(n) = e.value().parse::<i64>() {
                                            max_external_subtitles_per_language.set(n);
                                        }
                                    },
                                }
                                p { class: "field-hint",
                                    "Caps how many addon-external subtitle candidates are added per language when deduplication is off. Embedded tracks are never capped by this. Default: 1."
                                }
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", "Hardware Acceleration" }
                            div { class: "field-hint",
                                "GPU-accelerated video encoding. When auto-detect is on, the server probes available hardware at startup and selects the best option."
                            }
                            ToggleRow {
                                label: "Auto-detect at startup",
                                checked: *auto_detect.read(),
                                on_change: move |v| auto_detect.set(v),
                            }
                            select {
                                id: "hw-accel",
                                class: "select-input",
                                disabled: *auto_detect.read(),
                                value: "{hw_accel}",
                                onchange: move |e| hw_accel.set(e.value()),
                                option { value: "none", "None (Software)" }
                                option { value: "vaapi", "VAAPI (Intel/AMD on Linux)" }
                                option { value: "nvenc", "NVENC (NVIDIA)" }
                                option { value: "qsv", "Quick Sync (Intel)" }
                                option { value: "amf", "AMF (AMD on Windows)" }
                                option { value: "videotoolbox", "VideoToolBox (macOS/Apple)" }
                                option { value: "v4l2m2m", "V4L2M2M (ARM/embedded)" }
                                option { value: "rkmpp", "RKMPP (Rockchip)" }
                            }
                            if *auto_detect.read() {
                                div { class: "field-hint", style: "margin-top:6px",
                                    "Currently using: {hw_accel} (detected at last startup)"
                                }
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "encoding-preset", "Encoding Preset" }
                            div { class: "field-hint", "FFmpeg -preset for software transcoding. Faster presets use more CPU; slower presets produce smaller files." }
                            select {
                                id: "encoding-preset",
                                class: "select-input",
                                value: "{encoding_preset}",
                                onchange: move |e| encoding_preset.set(e.value()),
                                option { value: "ultrafast", "Ultrafast (default)" }
                                option { value: "superfast", "Superfast" }
                                option { value: "veryfast", "Veryfast" }
                                option { value: "faster", "Faster" }
                                option { value: "fast", "Fast" }
                                option { value: "medium", "Medium" }
                                option { value: "slow", "Slow" }
                                option { value: "slower", "Slower" }
                                option { value: "slowest", "Slowest" }
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", "Codec Gates" }
                            div { class: "field-hint", "Allow these codecs for hardware/software encoding." }
                            ToggleRow {
                                label: "Allow HEVC (H.265) encoding",
                                checked: *allow_hevc_encoding.read(),
                                on_change: move |v| allow_hevc_encoding.set(v),
                            }
                            ToggleRow {
                                label: "Allow AV1 encoding",
                                checked: *allow_av1_encoding.read(),
                                on_change: move |v| allow_av1_encoding.set(v),
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", "Software Encoding Quality (CRF)" }
                            div { class: "field-hint", "Constant Rate Factor for libx264/libx265. Lower = better quality, larger file. Ignored when using hardware encoding or bitrate-limited streams." }
                            div { style: "display:flex;gap:16px;flex-wrap:wrap",
                                div { style: "display:flex;flex-direction:column;gap:4px",
                                    label { r#for: "h264-crf", style: "font-size:0.85em", "H.264 CRF (0–51, default 23)" }
                                    input {
                                        id: "h264-crf",
                                        r#type: "number",
                                        class: "text-input",
                                        style: "width:80px",
                                        min: "0",
                                        max: "51",
                                        value: "{h264_crf}",
                                        onchange: move |e| {
                                            if let Ok(v) = e.value().parse::<u32>() {
                                                h264_crf.set(v.min(51));
                                            }
                                        },
                                    }
                                }
                                div { style: "display:flex;flex-direction:column;gap:4px",
                                    label { r#for: "h265-crf", style: "font-size:0.85em", "H.265 CRF (0–51, default 28)" }
                                    input {
                                        id: "h265-crf",
                                        r#type: "number",
                                        class: "text-input",
                                        style: "width:80px",
                                        min: "0",
                                        max: "51",
                                        value: "{h265_crf}",
                                        onchange: move |e| {
                                            if let Ok(v) = e.value().parse::<u32>() {
                                                h265_crf.set(v.min(51));
                                            }
                                        },
                                    }
                                }
                            }
                        }

                        div { class: "field",
                            ToggleRow {
                                label: "Audio Loudness Normalization",
                                description: "Normalize transcoded audio to a consistent volume level. May increase time to first segment. Has no effect when audio is stream-copied.",
                                checked: *normalize_audio_loudness.read(),
                                on_change: move |v| normalize_audio_loudness.set(v),
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", "HDR Tone Mapping" }
                            div { class: "field-hint", "Convert HDR content to SDR using tone mapping. Without tone mapping, colour metadata is rewritten so clients treat the stream as SDR (may look washed out on some content)." }
                            ToggleRow {
                                label: "Tone mapping (OpenCL on the GPU with Intel QSV or VAAPI when available, otherwise tonemapx on the CPU)",
                                checked: *enable_tonemapping.read(),
                                on_change: move |v| enable_tonemapping.set(v),
                            }
                            ToggleRow {
                                label: "Hardware VPP tone mapping (tonemap_vaapi, Intel VAAPI/QSV)",
                                checked: *enable_vpp_tonemapping.read(),
                                on_change: move |v| enable_vpp_tonemapping.set(v),
                            }
                            if *enable_tonemapping.read() && !*enable_vpp_tonemapping.read() {
                                div { style: "margin-top:4px",
                                    label { class: "field-label", r#for: "tonemap-algo", style: "font-size:0.85em", "Algorithm" }
                                    select {
                                        id: "tonemap-algo",
                                        class: "select-input",
                                        style: "margin-top:4px",
                                        value: "{tonemapping_algorithm}",
                                        onchange: move |e| tonemapping_algorithm.set(e.value()),
                                        option { value: "hable", "Hable (Filmic, default)" }
                                        option { value: "reinhard", "Reinhard" }
                                        option { value: "mobius", "Mobius" }
                                        option { value: "bt2390", "BT.2390 (perceptual quantizer)" }
                                        option { value: "bt2446a", "BT.2446a" }
                                        option { value: "none", "None (clip)" }
                                    }
                                    div { style: "display:flex;gap:16px;flex-wrap:wrap;margin-top:8px",
                                        div { style: "display:flex;flex-direction:column;gap:4px",
                                            label { r#for: "tonemap-desat", style: "font-size:0.85em", "Desaturation (0 = disabled)" }
                                            input {
                                                id: "tonemap-desat",
                                                r#type: "number",
                                                class: "text-input",
                                                style: "width:80px",
                                                min: "0",
                                                max: "1",
                                                step: "0.1",
                                                value: "{tonemapping_desat}",
                                                onchange: move |e| {
                                                    if let Ok(v) = e.value().parse::<f32>() {
                                                        tonemapping_desat.set(v);
                                                    }
                                                },
                                            }
                                        }
                                        div { style: "display:flex;flex-direction:column;gap:4px",
                                            label { r#for: "tonemap-peak", style: "font-size:0.85em", "Peak luminance nits (0 = auto)" }
                                            input {
                                                id: "tonemap-peak",
                                                r#type: "number",
                                                class: "text-input",
                                                style: "width:90px",
                                                min: "0",
                                                step: "100",
                                                value: "{tonemapping_peak}",
                                                onchange: move |e| {
                                                    if let Ok(v) = e.value().parse::<f32>() {
                                                        tonemapping_peak.set(v);
                                                    }
                                                },
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "pb-min-resume-pct", "Min Resume %" }
                            input {
                                id: "pb-min-resume-pct",
                                r#type: "number",
                                class: "field-input",
                                min: "0",
                                max: "100",
                                value: "{min_resume_pct}",
                                oninput: move |e| {
                                    if let Ok(n) = e.value().parse::<i64>() {
                                        min_resume_pct.set(n);
                                    }
                                },
                            }
                            p { class: "field-hint",
                                "Minimum playback position percentage to create a resume point. Below this the position resets to the start on stop. Default: 5."
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "pb-max-resume-pct", "Max Resume %" }
                            input {
                                id: "pb-max-resume-pct",
                                r#type: "number",
                                class: "field-input",
                                min: "0",
                                max: "100",
                                value: "{max_resume_pct}",
                                oninput: move |e| {
                                    if let Ok(n) = e.value().parse::<i64>() {
                                        max_resume_pct.set(n);
                                    }
                                },
                            }
                            p { class: "field-hint",
                                "Playback position percentage at which an item is marked as played. Default: 90."
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "pb-min-resume-dur", "Min Resume Duration (seconds)" }
                            input {
                                id: "pb-min-resume-dur",
                                r#type: "number",
                                class: "field-input",
                                min: "0",
                                value: "{min_resume_duration_seconds}",
                                oninput: move |e| {
                                    if let Ok(n) = e.value().parse::<i64>() {
                                        min_resume_duration_seconds.set(n);
                                    }
                                },
                            }
                            p { class: "field-hint",
                                "Items shorter than this (in seconds) are never shown in continue-watching. Default: 90."
                            }
                        }

                        if let Some(err) = error.read().as_ref() {
                            ErrorAlert { message: err.clone() }
                        }
                        if *saved.read() {
                            SuccessAlert { message: "Settings saved. Restart the server to apply hardware acceleration changes.".to_string() }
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

#[component]
pub fn StreamSortingSettingsCard(app_state: AppState) -> Element {
    let mut base_cfg: Signal<Option<ServerConfiguration>> = use_signal(|| None);
    let mut sort_mode = use_signal(|| SortMediaSourcesMode::Best);
    let mut show_decision = use_signal(|| true);
    let mut loading = use_signal(|| true);
    let mut saving = use_signal(|| false);
    let mut error: Signal<Option<String>> = use_signal(|| None);

    let app_state_load = app_state.clone();
    use_effect(move || {
        let client = app_state_load.clone();
        spawn(async move {
            match client
                .execute(GetSystemConfiguration)
                .await
            {
                Ok(cfg) => {
                    sort_mode.set(
                        cfg.sort_media_sources
                            .unwrap_or_default(),
                    );
                    show_decision.set(
                        cfg.show_playback_decision_in_title
                            .unwrap_or(true),
                    );
                    base_cfg.set(Some(cfg));
                }
                Err(e) => error.set(Some(format!("Failed to load settings: {e}"))),
            }
            loading.set(false);
        });
    });

    let description = stream_sorting_description(*sort_mode.read());

    rsx! {
        Card { title: "General",
            if *loading.read() {
                LoadingText {}
            } else {
                div { style: "display:flex;flex-direction:column;gap:14px",
                    div { class: "field",
                        label { class: "field-label", r#for: "sort-media-sources", "Sort streams by device capability" }
                        div { class: "field-hint", "{description}" }
                        if matches!(*sort_mode.read(), SortMediaSourcesMode::Best | SortMediaSourcesMode::Compatibility | SortMediaSourcesMode::AddonOrder) {
                            div { class: "field-hint", "{DEVICE_SORTING_HINT}" }
                        }
                        select {
                            id: "sort-media-sources",
                            class: "select-input",
                            disabled: *saving.read(),
                            value: "{sort_mode.read().to_string()}",
                            onchange: {
                                let client = app_state.clone();
                                move |e: Event<FormData>| {
                                    let Ok(mode) = e.value().parse::<SortMediaSourcesMode>() else { return };
                                    sort_mode.set(mode);
                                    let Some(cfg) = base_cfg.peek().clone() else { return };
                                    let updated = ServerConfiguration {
                                        sort_media_sources: Some(mode),
                                        ..cfg
                                    };
                                    saving.set(true);
                                    error.set(None);
                                    let c = client.clone();
                                    spawn(async move {
                                        match c.execute(UpdateSystemConfiguration { config: updated.clone() }).await {
                                            Ok(_) => base_cfg.set(Some(updated)),
                                            Err(e) => error.set(Some(format!("Failed to save: {e}"))),
                                        }
                                        saving.set(false);
                                    });
                                }
                            },
                            option { value: "Disabled", selected: *sort_mode.read() == SortMediaSourcesMode::Disabled, "Disabled" }
                            option { value: "Best", selected: *sort_mode.read() == SortMediaSourcesMode::Best, "Best" }
                            option { value: "Compatibility", selected: *sort_mode.read() == SortMediaSourcesMode::Compatibility, "Compatibility" }
                            option { value: "Quality", selected: *sort_mode.read() == SortMediaSourcesMode::Quality, "Quality" }
                            option { value: "AddonOrder", selected: *sort_mode.read() == SortMediaSourcesMode::AddonOrder, "Addon order" }
                        }
                    }
                    ToggleRow {
                        label: "Show playback decision in title",
                        description: "Append \"(Direct Play)\", \"(Direct Stream)\", or \"(Transcode)\" to each stream's display title, judged against the device's last known DeviceProfile. Enabled by default.",
                        checked: *show_decision.read(),
                        disabled: *saving.read(),
                        on_change: {
                            let client = app_state.clone();
                            move |v| {
                                show_decision.set(v);
                                let Some(cfg) = base_cfg.peek().clone() else { return };
                                let updated = ServerConfiguration {
                                    show_playback_decision_in_title: Some(v),
                                    ..cfg
                                };
                                saving.set(true);
                                error.set(None);
                                let c = client.clone();
                                spawn(async move {
                                    match c.execute(UpdateSystemConfiguration { config: updated.clone() }).await {
                                        Ok(_) => base_cfg.set(Some(updated)),
                                        Err(e) => error.set(Some(format!("Failed to save: {e}"))),
                                    }
                                    saving.set(false);
                                });
                            }
                        }
                    }
                    if let Some(err) = error.read().as_ref() {
                        ErrorAlert { message: err.clone() }
                    }
                }
            }
        }
    }
}

#[component]
pub fn ProbeSettingsCard(app_state: AppState) -> Element {
    let mut base_cfg: Signal<Option<ServerConfiguration>> = use_signal(|| None);
    let mut probe_timeout = use_signal(|| 20_i64);
    let mut probe_timeout_p2p = use_signal(|| 60_i64);
    let mut auto_next_stream = use_signal(|| true);
    let mut max_fallback_streams = use_signal(|| 3_i64);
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
                    probe_timeout.set(
                        cfg.probe_timeout_secs
                            .unwrap_or(20),
                    );
                    probe_timeout_p2p.set(
                        cfg.probe_timeout_p2p_secs
                            .unwrap_or(60),
                    );
                    auto_next_stream.set(
                        cfg.auto_next_stream_on_probe_fail
                            .unwrap_or(true),
                    );
                    max_fallback_streams.set(
                        cfg.max_probe_fallback_streams
                            .unwrap_or(3),
                    );
                    base_cfg.set(Some(cfg));
                }
                Err(e) => error.set(Some(format!("Failed to load settings: {e}"))),
            }
            loading.set(false);
        });
    });

    let on_submit = move |e: Event<FormData>| {
        e.prevent_default();
        let client = app_state.clone();
        let Some(cfg) = base_cfg
            .peek()
            .clone()
        else {
            return;
        };
        let updated = ServerConfiguration {
            probe_timeout_secs: Some(*probe_timeout.peek()),
            probe_timeout_p2p_secs: Some(*probe_timeout_p2p.peek()),
            auto_next_stream_on_probe_fail: Some(*auto_next_stream.peek()),
            max_probe_fallback_streams: Some(*max_fallback_streams.peek()),
            ..cfg
        };
        saving.set(true);
        error.set(None);
        saved.set(false);
        spawn(async move {
            match client
                .execute(UpdateSystemConfiguration { config: updated })
                .await
            {
                Ok(_) => saved.set(true),
                Err(e) => error.set(Some(e.user_message())),
            }
            saving.set(false);
        });
    };

    rsx! {
        Card { title: "Stream Probing",
            if *loading.read() {
                LoadingText {}
            } else {
                form { onsubmit: on_submit, style: "display:flex;flex-direction:column;gap:14px",
                        div { class: "field",
                            label { class: "field-label", r#for: "probe-timeout", "Probe Timeout (seconds)" }
                            div { class: "field-hint",
                                "Seconds to wait for stream probe before giving up on HTTP/local streams."
                            }
                            input {
                                id: "probe-timeout",
                                r#type: "number",
                                class: "text-input",
                                min: "1",
                                max: "300",
                                value: "{probe_timeout}",
                                oninput: move |e| {
                                    if let Ok(v) = e.value().parse::<i64>() {
                                        probe_timeout.set(v);
                                    }
                                },
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "probe-timeout-p2p", "P2P Probe Timeout (seconds)" }
                            div { class: "field-hint",
                                "Seconds to wait for stream probe before giving up on torrent/P2P streams."
                            }
                            input {
                                id: "probe-timeout-p2p",
                                r#type: "number",
                                class: "text-input",
                                min: "1",
                                max: "600",
                                value: "{probe_timeout_p2p}",
                                oninput: move |e| {
                                    if let Ok(v) = e.value().parse::<i64>() {
                                        probe_timeout_p2p.set(v);
                                    }
                                },
                            }
                        }

                        div { class: "field",
                            ToggleRow {
                                label: "Auto Next Stream on Probe Fail",
                                description: "When a stream probe fails, automatically try the next stream with matching resolution and type.",
                                checked: *auto_next_stream.read(),
                                on_change: move |v| auto_next_stream.set(v),
                            }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "max-fallback", "Max Stream Retries" }
                            div { class: "field-hint",
                                "How many alternative streams to try before giving up and returning an error."
                            }
                            input {
                                id: "max-fallback",
                                r#type: "number",
                                class: "text-input",
                                min: "0",
                                max: "20",
                                value: "{max_fallback_streams}",
                                oninput: move |e| {
                                    if let Ok(v) = e.value().parse::<i64>() {
                                        max_fallback_streams.set(v);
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

#[component]
pub fn SearchSettingsCard(app_state: AppState) -> Element {
    let mut base_cfg: Signal<Option<ServerConfiguration>> = use_signal(|| None);
    let mut movies_remote = use_signal(|| true);
    let mut series_remote = use_signal(|| true);
    let mut tracks_remote = use_signal(|| true);
    let mut albums_remote = use_signal(|| true);
    let mut artists_remote = use_signal(|| true);
    let mut person_import = use_signal(|| false);
    let mut person_import_limit = use_signal(|| 20_i64);
    let mut person_import_series = use_signal(|| false);
    let mut person_import_title_open = use_signal(|| false);
    let mut person_import_title_cast = use_signal(|| 10_i64);
    let mut person_import_title_directors = use_signal(|| false);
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
                    let enabled = &cfg.search_remote_enabled;
                    let all = enabled.is_none();
                    let list = enabled
                        .as_deref()
                        .unwrap_or(&[]);
                    movies_remote.set(all || list.contains(&"movie".to_string()));
                    series_remote.set(all || list.contains(&"series".to_string()));
                    tracks_remote.set(all || list.contains(&"track".to_string()));
                    albums_remote.set(all || list.contains(&"album".to_string()));
                    artists_remote.set(all || list.contains(&"artist".to_string()));
                    person_import.set(
                        cfg.person_credits_import
                            .unwrap_or(false),
                    );
                    person_import_limit.set(
                        cfg.person_credits_import_limit
                            .unwrap_or(20)
                            .max(0),
                    );
                    person_import_series.set(
                        cfg.person_credits_import_series
                            .unwrap_or(false),
                    );
                    person_import_title_open.set(
                        cfg.person_credits_import_on_title_open
                            .unwrap_or(false),
                    );
                    person_import_title_cast.set(
                        cfg.person_credits_import_title_cast
                            .unwrap_or(10)
                            .max(0),
                    );
                    person_import_title_directors.set(
                        cfg.person_credits_import_title_directors
                            .unwrap_or(false),
                    );
                    base_cfg.set(Some(cfg));
                }
                Err(e) => error.set(Some(format!("Failed to load settings: {e}"))),
            }
            loading.set(false);
        });
    });

    let on_submit = move |e: Event<FormData>| {
        e.prevent_default();
        let client = app_state.clone();
        let mut cfg = base_cfg
            .peek()
            .clone()
            .unwrap_or_default();
        let mut remote_enabled: Vec<String> = Vec::new();
        if *movies_remote.peek() {
            remote_enabled.push("movie".to_string());
        }
        if *series_remote.peek() {
            remote_enabled.push("series".to_string());
        }
        if *tracks_remote.peek() {
            remote_enabled.push("track".to_string());
        }
        if *albums_remote.peek() {
            remote_enabled.push("album".to_string());
        }
        if *artists_remote.peek() {
            remote_enabled.push("artist".to_string());
        }
        cfg.search_remote_enabled = Some(remote_enabled);
        cfg.person_credits_import = Some(*person_import.peek());
        cfg.person_credits_import_limit = Some(*person_import_limit.peek());
        cfg.person_credits_import_series = Some(*person_import_series.peek());
        cfg.person_credits_import_on_title_open =
            Some(*person_import_title_open.peek());
        cfg.person_credits_import_title_cast = Some(*person_import_title_cast.peek());
        cfg.person_credits_import_title_directors =
            Some(*person_import_title_directors.peek());
        saving.set(true);
        error.set(None);
        saved.set(false);
        spawn(async move {
            match client
                .execute(UpdateSystemConfiguration { config: cfg })
                .await
            {
                Ok(_) => saved.set(true),
                Err(e) => error.set(Some(e.user_message())),
            }
            saving.set(false);
        });
    };

    rsx! {
        Card { title: "Remote Search",
            if *loading.read() {
                LoadingText {}
            } else {
                form { onsubmit: on_submit, style: "display:flex;flex-direction:column;gap:14px",
                    div { class: "field",
                        ToggleRow {
                            label: "Movies",
                            checked: *movies_remote.read(),
                            on_change: move |v| movies_remote.set(v),
                        }
                    }
                    div { class: "form-field",
                        ToggleRow {
                            label: "Series",
                            checked: *series_remote.read(),
                            on_change: move |v| series_remote.set(v),
                        }
                    }
                    div { class: "form-field",
                        ToggleRow {
                            label: "Tracks",
                            checked: *tracks_remote.read(),
                            on_change: move |v| tracks_remote.set(v),
                        }
                    }
                    div { class: "form-field",
                        ToggleRow {
                            label: "Albums",
                            checked: *albums_remote.read(),
                            on_change: move |v| albums_remote.set(v),
                        }
                    }
                    div { class: "form-field",
                        ToggleRow {
                            label: "Artists",
                            checked: *artists_remote.read(),
                            on_change: move |v| artists_remote.set(v),
                        }
                    }
                    div { class: "form-field",
                        ToggleRow {
                            label: "Add a Person's Titles to the Library",
                            checked: *person_import.read(),
                            on_change: move |v| person_import.set(v),
                        }
                        p { class: "field-hint",
                            "When a person's page is opened, add their released titles to the library in the background, most popular first, at most once a day per person and one title at a time. Default: off."
                        }
                    }
                    if *person_import.read() {
                        div { class: "field",
                            label { class: "field-label", r#for: "s-person-import-limit", "Titles per Person" }
                            input {
                                id: "s-person-import-limit",
                                r#type: "number",
                                class: "field-input",
                                min: "0",
                                value: "{person_import_limit}",
                                oninput: move |e| {
                                    if let Ok(n) = e.value().parse::<i64>() {
                                        person_import_limit.set(n.max(0));
                                    }
                                },
                            }
                            p { class: "field-hint",
                                "Their most popular titles first. 0 adds all of them, up to 200 movies and 200 series. Default: 20."
                            }
                        }
                        div { class: "form-field",
                            ToggleRow {
                                label: "Include Series",
                                checked: *person_import_series.read(),
                                on_change: move |v| person_import_series.set(v),
                            }
                            p { class: "field-hint",
                                "Also add their series, each with all its seasons and episodes (many more metadata requests per title). Default: off, movies only."
                            }
                        }
                        div { class: "form-field",
                            ToggleRow {
                                label: "Also When a Title Is Opened",
                                checked: *person_import_title_open.read(),
                                on_change: move |v| person_import_title_open.set(v),
                            }
                            p { class: "field-hint",
                                "When a movie or series page is opened, do the same for its top-billed cast, so their pages are ready when tapped. Pages opened in quick succession don't count, and titles added this way don't trigger it again. Default: off."
                            }
                        }
                        if *person_import_title_open.read() {
                            div { class: "field",
                                label { class: "field-label", r#for: "s-person-import-title-cast", "Cast Members per Title" }
                                input {
                                    id: "s-person-import-title-cast",
                                    r#type: "number",
                                    class: "field-input",
                                    min: "0",
                                    value: "{person_import_title_cast}",
                                    oninput: move |e| {
                                        if let Ok(n) = e.value().parse::<i64>() {
                                            person_import_title_cast.set(n.max(0));
                                        }
                                    },
                                }
                                p { class: "field-hint",
                                    "In billing order. Default: 10."
                                }
                            }
                            div { class: "form-field",
                                ToggleRow {
                                    label: "Include Directors",
                                    checked: *person_import_title_directors.read(),
                                    on_change: move |v| person_import_title_directors.set(v),
                                }
                                p { class: "field-hint",
                                    "Default: off."
                                }
                            }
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

#[component]
pub fn JellyfinImportCard(app_state: AppState) -> Element {
    let mut base_cfg: Signal<Option<ServerConfiguration>> = use_signal(|| None);
    let mut jellyfin_url = use_signal(String::new);
    let mut jellyfin_api_key = use_signal(String::new);
    let mut loading = use_signal(|| true);
    let mut saving = use_signal(|| false);
    let mut save_error = use_signal(|| Option::<String>::None);
    let mut saved = use_signal(|| false);
    let mut importing = use_signal(|| false);
    let mut import_error = use_signal(|| Option::<String>::None);
    let mut import_done = use_signal(|| false);

    let app_state_load = app_state.clone();
    use_effect(move || {
        let client = app_state_load.clone();
        spawn(async move {
            match client
                .execute(GetSystemConfiguration)
                .await
            {
                Ok(cfg) => {
                    jellyfin_url.set(
                        cfg.jellyfin_url
                            .clone()
                            .unwrap_or_default(),
                    );
                    jellyfin_api_key.set(
                        cfg.jellyfin_api_key
                            .clone()
                            .unwrap_or_default(),
                    );
                    base_cfg.set(Some(cfg));
                }
                Err(e) => save_error.set(Some(format!("Failed to load settings: {e}"))),
            }
            loading.set(false);
        });
    });

    let app_state_save = app_state.clone();
    let on_save = move |e: Event<FormData>| {
        e.prevent_default();
        let client = app_state_save.clone();
        let url = jellyfin_url
            .peek()
            .clone();
        let key = jellyfin_api_key
            .peek()
            .clone();

        let mut cfg = base_cfg
            .peek()
            .clone()
            .unwrap_or_default();
        cfg.jellyfin_url = if url.is_empty() { None } else { Some(url) };
        cfg.jellyfin_api_key = if key.is_empty() { None } else { Some(key) };

        saving.set(true);
        save_error.set(None);
        saved.set(false);
        spawn(async move {
            match client
                .execute(UpdateSystemConfiguration { config: cfg })
                .await
            {
                Ok(_) => saved.set(true),
                Err(e) => save_error.set(Some(e.user_message())),
            }
            saving.set(false);
        });
    };

    let on_import = move |_| {
        let client = app_state.clone();
        importing.set(true);
        import_error.set(None);
        import_done.set(false);
        spawn(async move {
            match client
                .execute(StartTask {
                    task_id: "JellyfinImport".into(),
                })
                .await
            {
                Ok(_) => import_done.set(true),
                Err(e) => import_error.set(Some(e.user_message())),
            }
            importing.set(false);
        });
    };

    let url_filled = !jellyfin_url
        .read()
        .is_empty();
    let key_filled = !jellyfin_api_key
        .read()
        .is_empty();
    let can_import = url_filled && key_filled && !*importing.read();

    rsx! {
        Card { title: "Jellyfin Import",
            if *loading.read() {
                LoadingText {}
            } else {
                form {
                    onsubmit: on_save,
                    style: "display:flex;flex-direction:column;gap:14px",

                        div { class: "field",
                            label { class: "field-label", r#for: "jf-url", "Jellyfin URL" }
                            input {
                                id: "jf-url",
                                r#type: "url",
                                class: "field-input",
                                placeholder: "http://192.168.1.x:8096",
                                value: "{jellyfin_url}",
                                oninput: move |e| jellyfin_url.set(e.value()),
                            }
                            p { class: "field-hint", "Base URL of the source Jellyfin server." }
                        }

                        div { class: "field",
                            label { class: "field-label", r#for: "jf-key", "API Key" }
                            input {
                                id: "jf-key",
                                r#type: "password",
                                class: "field-input",
                                placeholder: "••••••••••••••••",
                                value: "{jellyfin_api_key}",
                                oninput: move |e| jellyfin_api_key.set(e.value()),
                            }
                            p { class: "field-hint",
                                "Found in Jellyfin → Dashboard → API Keys."
                            }
                        }

                        if let Some(err) = save_error.read().as_ref() {
                            ErrorAlert { message: err.clone() }
                        }
                        if *saved.read() {
                            SuccessAlert { message: "Settings saved.".to_string() }
                        }

                        div { class: "form-actions", style: "display:flex;gap:8px;align-items:center",
                            button {
                                r#type: "submit",
                                class: "btn btn-primary",
                                disabled: *saving.read(),
                                if *saving.read() { "Saving…" } else { "Save" }
                            }
                            button {
                                r#type: "button",
                                class: "btn btn-secondary",
                                disabled: !can_import,
                                onclick: on_import,
                                if *importing.read() { "Starting…" } else { "Import Users" }
                            }
                        }

                        if let Some(err) = import_error.read().as_ref() {
                            ErrorAlert { message: err.clone() }
                        }
                        if *import_done.read() {
                            SuccessAlert { message: "Import started. Check the Tasks page for progress.".to_string() }
                        }
                    }
                }
        }
    }
}

#[component]
pub fn P2pSettingsCard(app_state: AppState) -> Element {
    let mut base_cfg: Signal<Option<ServerConfiguration>> = use_signal(|| None);
    let mut p2p_enabled = use_signal(|| true);
    let mut p2p_upload_speed = use_signal(|| 0_i64);
    let mut p2p_download_speed = use_signal(|| 0_i64);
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
                    p2p_enabled.set(
                        cfg.p2p_enabled
                            .unwrap_or(true),
                    );
                    p2p_upload_speed.set(
                        cfg.p2p_upload_speed_kbps
                            .unwrap_or(0),
                    );
                    p2p_download_speed.set(
                        cfg.p2p_download_speed_kbps
                            .unwrap_or(0),
                    );
                    base_cfg.set(Some(cfg));
                }
                Err(e) => error.set(Some(format!("Failed to load: {e}"))),
            }
            loading.set(false);
        });
    });

    let on_submit = move |e: Event<FormData>| {
        e.prevent_default();
        let client = app_state.clone();
        let Some(cfg) = base_cfg
            .peek()
            .clone()
        else {
            return;
        };
        let updated = ServerConfiguration {
            p2p_enabled: Some(*p2p_enabled.peek()),
            p2p_upload_speed_kbps: Some(*p2p_upload_speed.peek()),
            p2p_download_speed_kbps: Some(*p2p_download_speed.peek()),
            ..cfg
        };
        saving.set(true);
        error.set(None);
        saved.set(false);
        spawn(async move {
            match client
                .execute(UpdateSystemConfiguration { config: updated })
                .await
            {
                Ok(_) => saved.set(true),
                Err(e) => error.set(Some(e.user_message())),
            }
            saving.set(false);
        });
    };

    rsx! {
        Card { title: "P2P / Torrent Streams",
            if *loading.read() {
                LoadingText {}
            } else {
                form { onsubmit: on_submit, style: "display:flex;flex-direction:column;gap:14px",
                        div { class: "field",
                            ToggleRow {
                                label: "Enable P2P Streams",
                                description: "Allow torrent/magnet streams from AIO sources.",
                                checked: *p2p_enabled.read(),
                                on_change: move |v| p2p_enabled.set(v),
                            }
                        }

                        if *p2p_enabled.read() {
                            div { class: "field",
                                label { class: "field-label", r#for: "p2p-up", "Upload Speed Limit (KB/s)" }
                                input {
                                    id: "p2p-up",
                                    r#type: "number",
                                    class: "field-input",
                                    min: "0",
                                    value: "{p2p_upload_speed}",
                                    oninput: move |e| {
                                        if let Ok(n) = e.value().parse::<i64>() { p2p_upload_speed.set(n); }
                                    },
                                }
                                p { class: "field-hint", "0 = no uploading (seeding disabled)." }
                            }

                            div { class: "field",
                                label { class: "field-label", r#for: "p2p-down", "Download Speed Limit (KB/s)" }
                                input {
                                    id: "p2p-down",
                                    r#type: "number",
                                    class: "field-input",
                                    min: "0",
                                    value: "{p2p_download_speed}",
                                    oninput: move |e| {
                                        if let Ok(n) = e.value().parse::<i64>() { p2p_download_speed.set(n); }
                                    },
                                }
                                p { class: "field-hint", "0 = unlimited." }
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

#[component]
pub fn IntroSettingsCard(app_state: AppState) -> Element {
    let mut intro_dir = use_signal(String::new);
    let mut order = use_signal(|| "random".to_string());
    let mut movies = use_signal(|| true);
    let mut season_premieres = use_signal(|| true);
    let mut all_episodes = use_signal(|| false);
    let mut skip_resume = use_signal(|| true);
    let mut loading = use_signal(|| true);
    let mut saving = use_signal(|| false);
    let mut error = use_signal(|| Option::<String>::None);
    let mut saved = use_signal(|| false);

    let app_state_load = app_state.clone();
    use_effect(move || {
        let client = app_state_load.clone();
        spawn(async move {
            match client
                .execute(GetIntroConfiguration)
                .await
            {
                Ok(opts) => {
                    intro_dir.set(
                        opts.intro_dir
                            .unwrap_or_default(),
                    );
                    order.set(match opts.order {
                        IntroOrder::Sequential => "sequential".to_string(),
                        IntroOrder::Random => "random".to_string(),
                    });
                    movies.set(
                        opts.triggers
                            .movies,
                    );
                    season_premieres.set(
                        opts.triggers
                            .season_premieres,
                    );
                    all_episodes.set(
                        opts.triggers
                            .all_episodes,
                    );
                    skip_resume.set(opts.skip_resume);
                }
                Err(e) => {
                    error.set(Some(format!("Failed to load intro settings: {e}")))
                }
            }
            loading.set(false);
        });
    });

    let on_submit = move |e: Event<FormData>| {
        e.prevent_default();
        let client = app_state.clone();
        let dir_val = intro_dir
            .peek()
            .clone();
        let opts = IntroOptions {
            intro_dir: if dir_val
                .trim()
                .is_empty()
            {
                None
            } else {
                Some(dir_val)
            },
            order: if *order.peek() == "sequential" {
                IntroOrder::Sequential
            } else {
                IntroOrder::Random
            },
            triggers: IntroTriggers {
                movies: *movies.peek(),
                season_premieres: *season_premieres.peek(),
                all_episodes: *all_episodes.peek(),
            },
            skip_resume: *skip_resume.peek(),
        };
        saved.set(false);
        error.set(None);
        saving.set(true);
        spawn(async move {
            match client
                .execute(UpdateIntroConfiguration { config: opts })
                .await
            {
                Ok(_) => saved.set(true),
                Err(e) => error.set(Some(e.user_message())),
            }
            saving.set(false);
        });
    };

    rsx! {
        Card { title: "Intro",
            if *loading.read() {
                LoadingText {}
            } else {
                form { onsubmit: on_submit, style: "display:flex;flex-direction:column;gap:14px",
                    div { class: "field",
                        label { class: "field-label", r#for: "intro-dir", "Intro Folder" }
                        div { class: "field-hint",
                            "Absolute path to a folder containing intro video files (mp4, mkv, mov, avi, m4v). Leave blank to disable intros."
                        }
                        input {
                            id: "intro-dir",
                            r#type: "text",
                            class: "text-input",
                            placeholder: "/path/to/intros",
                            value: "{intro_dir}",
                            oninput: move |e| intro_dir.set(e.value()),
                        }
                    }

                    div { class: "field",
                        label { class: "field-label", r#for: "intro-order", "Playback Order" }
                        div { class: "field-hint", "How to pick an intro when multiple files are present." }
                        select {
                            id: "intro-order",
                            class: "select-input",
                            value: "{order}",
                            onchange: move |e| order.set(e.value()),
                            option { value: "random", "Random" }
                            option { value: "sequential", "Sequential (round-robin)" }
                        }
                    }

                    div { class: "field",
                        label { class: "field-label", "Play Before" }
                        div { class: "field-hint", "Which content types trigger an intro." }
                        ToggleRow {
                            label: "Movies",
                            checked: *movies.read(),
                            on_change: move |v| movies.set(v),
                        }
                        ToggleRow {
                            label: "Season premieres (episode 1 of each season)",
                            checked: *season_premieres.read(),
                            on_change: move |v| season_premieres.set(v),
                        }
                        ToggleRow {
                            label: "All episodes",
                            checked: *all_episodes.read(),
                            on_change: move |v| all_episodes.set(v),
                        }
                    }

                    div { class: "field",
                        ToggleRow {
                            label: "Skip intro when resuming",
                            description: "Skip intro when user is resuming from a saved position.",
                            checked: *skip_resume.read(),
                            on_change: move |v| skip_resume.set(v),
                        }
                    }

                    if let Some(err) = error.read().as_ref() {
                        ErrorAlert { message: err.clone() }
                    }
                    if *saved.read() {
                        SuccessAlert { message: "Intro settings saved. The intro folder will be scanned in the background.".to_string() }
                    }

                    FormActions {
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

#[component]
pub fn RemuxdbSettingsCard(app_state: AppState) -> Element {
    let mut base_cfg: Signal<Option<ServerConfiguration>> = use_signal(|| None);
    let mut enabled = use_signal(|| true);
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
                    enabled.set(
                        cfg.remuxdb_enabled
                            .unwrap_or(true),
                    );
                    base_cfg.set(Some(cfg));
                }
                Err(e) => error.set(Some(format!("Failed to load: {e}"))),
            }
            loading.set(false);
        });
    });

    let on_submit = move |e: Event<FormData>| {
        e.prevent_default();
        let client = app_state.clone();
        let Some(cfg) = base_cfg
            .peek()
            .clone()
        else {
            return;
        };
        let updated = ServerConfiguration {
            remuxdb_enabled: Some(*enabled.peek()),
            ..cfg
        };
        saving.set(true);
        error.set(None);
        saved.set(false);
        spawn(async move {
            match client
                .execute(UpdateSystemConfiguration { config: updated })
                .await
            {
                Ok(_) => saved.set(true),
                Err(e) => error.set(Some(e.user_message())),
            }
            saving.set(false);
        });
    };

    rsx! {
        Card { title: "RemuxDB",
            if *loading.read() {
                LoadingText {}
            } else {
                form { onsubmit: on_submit, style: "display:flex;flex-direction:column;gap:14px",
                    p { style: "font-size:.8rem;color:var(--text-secondary);line-height:1.5;margin:0",
                        "Remux DB is an attempt to build a comprehensive media information database for torrents and NZBs by probing the actual media files rather than relying solely on filenames."
                    }
                    p { style: "font-size:.8rem;color:var(--text-secondary);line-height:1.5;margin:0",
                        "This means detailed media information is available before a stream is selected or downloaded. Jellyfin clients can, for example, display available audio and subtitle tracks ahead of time."
                    }
                    p { style: "font-size:.8rem;color:var(--text-secondary);line-height:1.5;margin:0",
                        "Having this information upfront also enables smarter stream selection. Because the characteristics of each release, such as codecs, resolution, audio tracks, languages, and subtitles are already known, Remux can automatically select streams that best match a user\u{2019}s preferences."
                    }
                    p { style: "font-size:.8rem;color:var(--text-secondary);line-height:1.5;margin:0",
                        "Want to help populate the DB faster? You can run a worker! Join Discord for more info."
                    }
                    div { class: "field",
                        ToggleRow {
                            label: "Enable RemuxDB",
                            description: "Submit probe data to RemuxDB after each live probe.",
                            checked: *enabled.read(),
                            on_change: move |v| enabled.set(v),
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
