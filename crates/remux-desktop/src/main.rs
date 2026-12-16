#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod ffmpeg;

use anyhow::Result;
use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
};
use tao::event_loop::{ControlFlow, EventLoop};
use tray_icon::{
    TrayIconBuilder,
    menu::{Menu, MenuEvent, MenuItem},
};

#[cfg(dashboard_built)]
include!(concat!(env!("OUT_DIR"), "/dashboard_embed.rs"));

#[cfg(jellyfin_web_built)]
include!(concat!(env!("OUT_DIR"), "/jellyfin_web_embed.rs"));

#[cfg(remux_web_built)]
include!(concat!(env!("OUT_DIR"), "/remux_web_embed.rs"));

fn data_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("remux")
}

fn server_url(config: &remux_server::Config) -> String {
    // `0.0.0.0`/`::` mean "every interface", which isn't itself an address a
    // browser can open — loopback is always one of those interfaces, so fall
    // back to it. A specific bind address is used as-is.
    let host = if config
        .host
        .is_unspecified()
    {
        "localhost".to_string()
    } else {
        config
            .host
            .to_string()
    };
    format!("http://{host}:{}/admin", config.port)
}

fn ensure_data_dirs(config: &remux_server::Config) -> Result<()> {
    std::fs::create_dir_all(
        config
            .torrent_data_dir
            .as_deref()
            .unwrap_or_default(),
    )?;
    Ok(())
}

fn main() -> Result<()> {
    // Same arguments as the server binary (`--port`, `--datadir`, ...); they
    // win over the environment.
    let cli = remux_server::cli::Cli::parse_lenient();
    cli.set_tool_paths();
    let find_ffmpeg = !cli.has_tool_paths();
    let mut config = remux_server::load_config_from_env()?;
    config.data_dir = data_dir();
    cli.apply(&mut config);
    let config = config.resolve();
    let log_dir = remux_server::logging::prepare_log_dir(
        config.log_file_enabled,
        config
            .log_dir
            .as_deref(),
    );
    remux_server::setup_logging(
        log_dir.as_deref(),
        config.log_file_max_files,
        config
            .otlp_endpoint
            .as_deref(),
        config.otlp_traces,
        config.otlp_protocol,
    );
    if let Some(log_dir) = &log_dir {
        remux_server::logging::cleanup_old_logs(
            log_dir,
            config.log_file_retention_days,
        );
    }
    ensure_data_dirs(&config)?;

    // Start the remux server in a background tokio thread with embedded assets.
    let rt = tokio::runtime::Runtime::new()?;
    let rt_handle = rt
        .handle()
        .clone();
    // Filled once the server is up, so Quit can shut it down.
    let app: Arc<OnceLock<remux_server::AppContext>> = Arc::new(OnceLock::new());
    let server_app = app.clone();
    let server_config = config.clone();
    let cleanup_dir = log_dir.clone();
    let cleanup_retention = config.log_file_retention_days;
    let data_dir_for_ffmpeg = config
        .data_dir
        .clone();
    std::thread::spawn(move || {
        rt.block_on(async move {
            if let Some(log_dir) = cleanup_dir {
                remux_server::logging::start_periodic_cleanup(
                    log_dir,
                    cleanup_retention,
                );
            }
            // Skipped when `--ffmpeg` and `--ffprobe` were given.
            if find_ffmpeg
                && let Err(e) = ffmpeg::ensure_ffmpeg(&data_dir_for_ffmpeg).await
            {
                tracing::warn!(
                    "ffmpeg could not be downloaded and was not found on this system: {e:#}. \
                     Transcoding will not work. Install ffmpeg manually \
                     (e.g. via Homebrew: brew install ffmpeg) or set the FFMPEG_PATH \
                     environment variable."
                );
            }
            if let Err(e) = serve(server_config, &server_app).await {
                tracing::error!("server error: {e:#}");
            }
        });
    });

    // Build event loop. On macOS set Accessory policy so the app has no Dock icon
    // and doesn't appear in the Cmd+Tab switcher.
    let event_loop = {
        #[cfg(target_os = "macos")]
        {
            use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
            let mut el = EventLoop::new();
            el.set_activation_policy(ActivationPolicy::Accessory);
            el
        }
        #[cfg(not(target_os = "macos"))]
        EventLoop::new()
    };

    let open_item = MenuItem::new("Open", true, None);
    let logs_item = MenuItem::new("Logs", log_dir.is_some(), None);
    let quit_item = MenuItem::new("Quit", true, None);
    let open_id = open_item
        .id()
        .clone();
    let logs_id = logs_item
        .id()
        .clone();
    let quit_id = quit_item
        .id()
        .clone();

    let menu = Menu::new();
    menu.append(&open_item)?;
    menu.append(&logs_item)?;
    menu.append(&quit_item)?;

    let _tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Remux")
        .with_icon(load_icon())
        .with_icon_as_template(true)
        .build()?;

    tracing::info!("remux desktop started — tray icon active");

    let menu_channel = MenuEvent::receiver();
    let url = server_url(&config);

    event_loop.run(move |_event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        if let Ok(ev) = menu_channel.try_recv() {
            if ev.id == open_id {
                tracing::info!("opening {url}");
                let _ = open::that(&url);
            } else if ev.id == logs_id {
                if let Some(log_dir) = &log_dir {
                    let _ = open::that(log_dir);
                }
            } else if ev.id == quit_id {
                tracing::info!("quit");
                // Exiting runs no destructors: ffmpeg would outlive the app.
                if let Some(ctx) = app.get() {
                    rt_handle.block_on(ctx.shutdown());
                }
                *control_flow = ControlFlow::Exit;
            }
        }
    });
}

async fn serve(
    config: remux_server::Config,
    app: &OnceLock<remux_server::AppContext>,
) -> anyhow::Result<()> {
    #[cfg(dashboard_built)]
    let admin = remux_server::embedded_static::EmbeddedDir {
        dir: &DASHBOARD,
        spa_fallback: true,
    }
    .into_admin_service();

    #[cfg(not(dashboard_built))]
    let admin = remux_server::admin_from_filesystem(
        &config
            .paths
            .dashboard_path,
    );

    let addr = std::net::SocketAddr::new(config.host, config.port);
    #[cfg(not(jellyfin_web_built))]
    let web_path = config
        .paths
        .web_path
        .clone();
    #[cfg(remux_web_built)]
    let remux_web = Some(remux_server::RemuxWeb::from_embedded(&REMUX_WEB));
    #[cfg(not(remux_web_built))]
    let remux_web = None;

    let (router, ctx) =
        remux_server::init_app(config, None, admin, remux_web, |pool| {
            #[cfg(jellyfin_web_built)]
            {
                remux_server::WebClientService::from_embedded(&JELLYFIN_WEB, pool)
            }

            #[cfg(not(jellyfin_web_built))]
            {
                remux_server::WebClientService::from_filesystem(&web_path, pool)
            }
        })
        .await?;
    let _ = app.set(ctx);
    remux_server::bind_and_serve(router, addr).await
}

fn load_icon() -> tray_icon::Icon {
    let bytes = include_bytes!("../../../logo.png");
    let img = image::load_from_memory(bytes).expect("valid icon");

    // Crop bottom 25% to remove the "REMUX" wordmark, keeping only the R mark.
    let (fw, fh) = (img.width(), img.height());
    let icon_only = img
        .crop_imm(0, 0, fw, fh * 3 / 4)
        .into_rgba8();

    // Strip the background at full resolution so edges are clean before downscaling.
    // Dark green background → transparent; golden R → opaque.
    let (fw, fh) = icon_only.dimensions();
    let mut full = image::RgbaImage::new(fw, fh);
    for (x, y, pixel) in icon_only.enumerate_pixels() {
        let [r, g, b, _] = pixel.0;
        let luma = (r as u16 + g as u16 + b as u16) / 3;
        let alpha = ((luma.saturating_sub(60)) * 4).min(255) as u8;

        #[cfg(target_os = "macos")]
        full.put_pixel(x, y, image::Rgba([0, 0, 0, alpha]));
        #[cfg(not(target_os = "macos"))]
        full.put_pixel(x, y, image::Rgba([r, g, b, alpha]));
    }

    // Downscale after background removal so Lanczos3 anti-aliases clean edges.
    // 64px renders as 32pt on Retina (@2x) for a sharp menu bar icon.
    let out =
        image::imageops::resize(&full, 64, 64, image::imageops::FilterType::Lanczos3);
    let (w, h) = out.dimensions();
    tray_icon::Icon::from_rgba(out.into_raw(), w, h).expect("valid icon")
}
