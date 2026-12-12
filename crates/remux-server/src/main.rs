#[cfg(feature = "jemalloc")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

// Allocator defaults for a long-running server. jemalloc starts with
// `4 * ncpu` arenas and, without a background thread, only returns memory from
// an idle arena when that arena itself allocates or frees again, so after a
// burst (library refresh, large queries) RSS stays near its peak.
//
// - `narenas:4`: bounds the number of arenas on many-core hosts.
// - `dirty_decay_ms:5000`, `muzzy_decay_ms:0`: return freed pages to the OS
//   after 5 s instead of the 10 s default, and do not park them in the muzzy
//   state first.
// - `background_thread:true` (Linux only, where jemalloc supports it): purges
//   idle arenas on a timer.
//
// On glibc Linux jemalloc is built unprefixed, so it also serves C code's
// `malloc` (the bundled SQLite) instead of leaving that to glibc, whose freed
// memory stays in RSS. There the symbol and env var are `malloc_conf` and
// `MALLOC_CONF`; elsewhere jemalloc stays prefixed (`_rjem_`).
//
// The symbol is the compile-time default. The env var is read afterwards and
// wins, so it can still override any of it.
#[cfg(all(feature = "jemalloc", target_os = "linux"))]
const MALLOC_CONF: &[u8] =
    b"background_thread:true,narenas:4,dirty_decay_ms:5000,muzzy_decay_ms:0\0";
#[cfg(all(feature = "jemalloc", not(target_os = "linux")))]
const MALLOC_CONF: &[u8] = b"narenas:4,dirty_decay_ms:5000,muzzy_decay_ms:0\0";

// jemalloc reads this symbol as a C string: a pointer to the first byte of the
// NUL terminated `MALLOC_CONF`.
#[cfg(all(feature = "jemalloc", target_os = "linux", target_env = "gnu"))]
#[allow(non_upper_case_globals)]
#[unsafe(export_name = "malloc_conf")]
static malloc_conf: &u8 = &MALLOC_CONF[0];
#[cfg(all(
    feature = "jemalloc",
    not(all(target_os = "linux", target_env = "gnu"))
))]
#[allow(non_upper_case_globals)]
#[unsafe(export_name = "_rjem_malloc_conf")]
static malloc_conf: &u8 = &MALLOC_CONF[0];

use anyhow::Result;
use clap::Parser;
use remux_server::{load_config_from_env, serve, setup_logging};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Remux media server")]
struct Cli {
    #[arg(long, help = "Data directory")]
    datadir: Option<PathBuf>,
    #[arg(long, help = "Bind address")]
    host: Option<std::net::IpAddr>,
    #[arg(long, help = "HTTP port")]
    port: Option<u16>,
    #[arg(long, help = "SQLite database URL")]
    database_url: Option<String>,
    #[arg(long, help = "Path to ffmpeg binary")]
    ffmpeg: Option<PathBuf>,
    #[arg(long, help = "Path to ffprobe binary")]
    ffprobe: Option<PathBuf>,
    #[arg(
        long,
        help = "OTLP gRPC endpoint for tracing spans and metrics (e.g. http://jaeger:4317)"
    )]
    otlp_endpoint: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();

    let cli = Cli::parse();

    // Bootstrap ffmpeg paths before Config loads (they're read as bare env vars).
    remux_server::tools::set_paths(
        cli.ffmpeg
            .as_ref()
            .map(|p| {
                p.to_string_lossy()
                    .into_owned()
            }),
        cli.ffprobe
            .as_ref()
            .map(|p| {
                p.to_string_lossy()
                    .into_owned()
            }),
    );

    let mut config = load_config_from_env()?;

    // CLI args win over env.
    if let Some(v) = cli.datadir {
        config.data_dir = v;
    }
    if let Some(v) = cli.host {
        config.host = v;
    }
    if let Some(v) = cli.port {
        config.port = v;
    }
    if let Some(v) = cli.database_url {
        config.database_url = Some(v);
    }
    if let Some(v) = cli.otlp_endpoint {
        config.otlp_endpoint = Some(v);
    }

    // Needs config loaded first — the OTLP endpoint (if any) lives there.
    let config = config.resolve();
    let log_dir = remux_server::logging::prepare_log_dir(
        config.log_file_enabled,
        config
            .log_dir
            .as_deref(),
    );
    setup_logging(
        log_dir.as_deref(),
        config.log_file_max_files,
        config
            .otlp_endpoint
            .as_deref(),
        config.otlp_traces,
        config.otlp_protocol,
    );

    if let Some(log_dir) = log_dir {
        remux_server::logging::cleanup_old_logs(
            &log_dir,
            config.log_file_retention_days,
        );
        remux_server::logging::start_periodic_cleanup(
            log_dir,
            config.log_file_retention_days,
        );
    }

    serve(config).await?;
    // Don't wait for in-flight blocking tasks.
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use remux_server::load_config;
    #[test]
    fn parses_port_from_string_environment_value() {
        let env = config::Environment::default().source(Some({
            let mut env = config::Map::new();
            env.insert("PORT".into(), "5000".into());
            env
        }));

        let config = load_config(env).unwrap();

        assert_eq!(config.port, 5000);
    }

    #[test]
    fn parses_sqlite_temp_store_and_rejects_typos() {
        let load = |value: Option<&str>| {
            load_config(config::Environment::default().source(Some({
                let mut env = config::Map::new();
                if let Some(value) = value {
                    env.insert("SQLITE_TEMP_STORE".into(), value.into());
                }
                env
            })))
        };
        use remux_server::db::TempStore;
        assert_eq!(
            load(None)
                .unwrap()
                .sqlite_temp_store,
            TempStore::Memory
        );
        assert_eq!(
            load(Some("memory"))
                .unwrap()
                .sqlite_temp_store,
            TempStore::Memory
        );
        assert_eq!(
            load(Some("file"))
                .unwrap()
                .sqlite_temp_store,
            TempStore::File
        );
        assert_eq!(
            load(Some("FILE"))
                .unwrap()
                .sqlite_temp_store,
            TempStore::File
        );
        assert!(load(Some("fiel")).is_err());
    }

    #[test]
    fn parses_host_from_environment_value() {
        let env = config::Environment::default().source(Some({
            let mut env = config::Map::new();
            env.insert("HOST".into(), "::".into());
            env
        }));

        let config = load_config(env).unwrap();

        assert_eq!(
            config.host,
            std::net::IpAddr::from(std::net::Ipv6Addr::UNSPECIFIED)
        );
    }

    #[test]
    fn parses_log_file_settings_from_environment_values() {
        let env = config::Environment::default().source(Some({
            let mut env = config::Map::new();
            env.insert("LOG_FILE_ENABLED".into(), "false".into());
            env.insert("LOG_DIR".into(), "/tmp/remux-logs".into());
            env.insert("LOG_FILE_MAX_FILES".into(), "7".into());
            env
        }));

        let config = load_config(env)
            .unwrap()
            .resolve();
        assert!(!config.log_file_enabled);
        assert_eq!(
            config
                .log_dir
                .unwrap(),
            std::path::PathBuf::from("/tmp/remux-logs")
        );
        assert_eq!(config.log_file_max_files, 7);
    }

    #[test]
    fn web_paths_and_ytdlp_args_come_from_the_environment() {
        let env = config::Environment::default().source(Some({
            let mut env = config::Map::new();
            env.insert("WEB_PATH".into(), "/srv/web".into());
            env.insert("REMUX_WEB_PATH".into(), "/srv/remux-web".into());
            env.insert("YTDLP_EXTRA_ARGS".into(), "--a --b".into());
            env
        }));

        let config = load_config(env).unwrap();

        assert_eq!(
            config
                .paths
                .web_path,
            "/srv/web"
        );
        assert_eq!(
            config
                .paths
                .remux_web_path,
            "/srv/remux-web"
        );
        assert_eq!(
            config
                .ytdlp_extra_args
                .as_deref(),
            Some("--a --b")
        );
    }

    #[test]
    fn host_defaults_to_every_ipv4_interface() {
        let config = load_config(
            config::Environment::default().source(Some(config::Map::new())),
        )
        .unwrap();

        assert_eq!(
            config.host,
            std::net::IpAddr::from(std::net::Ipv4Addr::UNSPECIFIED)
        );
    }

    /// The env var jemalloc reads its options from (see `malloc_conf`).
    #[cfg(feature = "jemalloc")]
    const MALLOC_CONF_ENV: &str = if cfg!(all(target_os = "linux", target_env = "gnu"))
    {
        "MALLOC_CONF"
    } else {
        "_RJEM_MALLOC_CONF"
    };

    #[cfg(feature = "jemalloc")]
    #[test]
    fn jemalloc_uses_the_built_in_malloc_conf() {
        // Skip when the environment overrides it, which is the supported way
        // to change these values.
        if std::env::var_os(MALLOC_CONF_ENV).is_some() {
            return;
        }
        assert_eq!(tikv_jemalloc_ctl::opt::narenas::read().unwrap(), 4);
        // SAFETY: both options are `ssize_t` in jemalloc.
        unsafe {
            assert_eq!(
                tikv_jemalloc_ctl::raw::read::<isize>(b"opt.dirty_decay_ms\0").unwrap(),
                5000
            );
            assert_eq!(
                tikv_jemalloc_ctl::raw::read::<isize>(b"opt.muzzy_decay_ms\0").unwrap(),
                0
            );
        }
        #[cfg(target_os = "linux")]
        assert!(tikv_jemalloc_ctl::opt::background_thread::read().unwrap());
    }

    #[cfg(feature = "jemalloc")]
    #[test]
    fn jemalloc_reports_narenas_from_the_environment() {
        // Only meaningful in the child process spawned below.
        if std::env::var(MALLOC_CONF_ENV).as_deref() != Ok("narenas:2") {
            return;
        }
        assert_eq!(tikv_jemalloc_ctl::opt::narenas::read().unwrap(), 2);
    }

    #[cfg(feature = "jemalloc")]
    #[test]
    fn jemalloc_env_var_overrides_the_built_in_malloc_conf() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "tests::jemalloc_reports_narenas_from_the_environment",
                "--exact",
                "--nocapture",
            ])
            .env(MALLOC_CONF_ENV, "narenas:2")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status
                .success(),
            "{stdout}"
        );
        assert!(stdout.contains("1 passed"), "{stdout}");
    }
}
