//! Command-line arguments shared by the server binary and the desktop app.
//! They win over the environment, so `--port 8096` overrides `PORT`.

use std::path::PathBuf;

#[derive(clap::Parser, Debug, Default)]
#[command(about = "Remux media server")]
pub struct Cli {
    #[arg(long, help = "Data directory")]
    pub datadir: Option<PathBuf>,
    #[arg(long, help = "Bind address")]
    pub host: Option<std::net::IpAddr>,
    #[arg(long, help = "HTTP port")]
    pub port: Option<u16>,
    #[arg(long, help = "SQLite database URL")]
    pub database_url: Option<String>,
    #[arg(long, help = "Path to ffmpeg binary")]
    pub ffmpeg: Option<PathBuf>,
    #[arg(long, help = "Path to ffprobe binary")]
    pub ffprobe: Option<PathBuf>,
    #[arg(
        long,
        help = "OTLP gRPC endpoint for tracing spans and metrics (e.g. http://jaeger:4317)"
    )]
    pub otlp_endpoint: Option<String>,
}

impl Cli {
    /// Parse the process arguments without exiting on an unknown one: a GUI
    /// app can be started with arguments it doesn't know. `--help` and
    /// `--version` still print and exit.
    pub fn parse_lenient() -> Self {
        use clap::Parser;
        match Self::try_parse() {
            Ok(cli) => cli,
            Err(e) if !e.use_stderr() => e.exit(),
            Err(e) => {
                eprintln!("ignoring command-line arguments: {e}");
                Self::default()
            }
        }
    }

    /// Point the ffmpeg/ffprobe lookups at the given binaries. Call before
    /// the config loads: those paths are read as bare env vars.
    pub fn set_tool_paths(&self) {
        let path = |p: &Option<PathBuf>| {
            p.as_ref()
                .map(|p| {
                    p.to_string_lossy()
                        .into_owned()
                })
        };
        crate::tools::set_paths(path(&self.ffmpeg), path(&self.ffprobe));
    }

    /// Both ffmpeg and ffprobe were given, so nothing needs to find them.
    pub fn has_tool_paths(&self) -> bool {
        self.ffmpeg
            .is_some()
            && self
                .ffprobe
                .is_some()
    }

    /// Override the loaded config with the arguments that were given.
    pub fn apply(self, config: &mut crate::Config) {
        if let Some(v) = self.datadir {
            config.data_dir = v;
        }
        if let Some(v) = self.host {
            config.host = v;
        }
        if let Some(v) = self.port {
            config.port = v;
        }
        if let Some(v) = self.database_url {
            config.database_url = Some(v);
        }
        if let Some(v) = self.otlp_endpoint {
            config.otlp_endpoint = Some(v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn arguments_override_the_config() {
        let mut config = crate::Config {
            port: 3000,
            ..Default::default()
        };
        Cli::parse_from(["remux", "--port", "8096", "--datadir", "/data"])
            .apply(&mut config);
        assert_eq!(config.port, 8096);
        assert_eq!(config.data_dir, PathBuf::from("/data"));
    }

    #[test]
    fn missing_arguments_keep_the_config() {
        let mut config = crate::Config {
            port: 3000,
            ..Default::default()
        };
        Cli::parse_from(["remux"]).apply(&mut config);
        assert_eq!(config.port, 3000);
    }
}
