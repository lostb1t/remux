//! Anonymous analytics: at startup and then once a day, the server sends its
//! id, version, platform and library size to the analytics endpoint. On by
//! default; set `ANALYTICS_ENABLED=false` to turn it off.

use std::time::Duration;

use serde::Serialize;
use tracing::{debug, info, warn};

use crate::{AppContext, db};

const PING_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Serialize, PartialEq)]
struct Event {
    site: &'static str,
    name: &'static str,
    server_id: String,
    app_version: &'static str,
    props: Props,
}

#[derive(Debug, Serialize, PartialEq)]
struct Props {
    /// Movies, series and audio tracks together.
    library_items: i64,
    movies: i64,
    series: i64,
    tracks: i64,
    /// Live TV channels. Not part of `library_items`.
    tv_channels: i64,
    os: &'static str,
    arch: &'static str,
    /// RemuxDB is configured (`REMUXDB_URL`) and turned on in the server
    /// settings.
    remuxdb_enabled: bool,
}

/// Starts the ping in the background, when enabled: once at startup, then
/// once a day.
pub fn spawn(ctx: AppContext) {
    let Some(url) = ctx
        .config
        .analytics_url()
    else {
        return;
    };
    info!("anonymous analytics enabled (set ANALYTICS_ENABLED=false to turn off)");
    tokio::spawn(async move {
        let client = match reqwest::Client::builder()
            .user_agent("remux-server")
            .timeout(REQUEST_TIMEOUT)
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                warn!(%error, "analytics: no HTTP client");
                return;
            }
        };
        // The first tick fires at once: one ping at startup.
        let mut interval = tokio::time::interval(PING_INTERVAL);
        loop {
            interval
                .tick()
                .await;
            match ping(&ctx, &client, &url).await {
                Ok(()) => debug!("analytics sent"),
                Err(error) => warn!(%error, "analytics ping failed"),
            }
        }
    });
}

async fn ping(
    ctx: &AppContext,
    client: &reqwest::Client,
    url: &str,
) -> anyhow::Result<()> {
    let event = event(ctx).await?;
    client
        .post(url)
        .json(&event)
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

/// The server id as sent: a SHA-256 of a fixed prefix and the id, in hex.
/// Stable per install, so installs can still be counted and followed, but the
/// raw id is public (`/System/Info/Public`) and also goes to RemuxDB, so the
/// analytics can't be traced back to a server or linked to other data. The
/// prefix keeps it apart from any other hash of the same id.
fn anonymous_server_id(server_id: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(format!("remux-analytics:{server_id}"))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

async fn event(ctx: &AppContext) -> anyhow::Result<Event> {
    let counts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT kind, COUNT(*) FROM media WHERE kind IN ('movie', 'series', 'track', 'tv_channel') \
         GROUP BY kind",
    )
    .fetch_all(&ctx.db)
    .await?;
    let count = |kind: &str| {
        counts
            .iter()
            .find(|(k, _)| k == kind)
            .map_or(0, |(_, n)| *n)
    };
    let (movies, series, tracks) = (count("movie"), count("series"), count("track"));
    let tv_channels = count("tv_channel");
    let remuxdb_enabled = ctx
        .config
        .remuxdb_url
        .is_some()
        && db::Settings::get_config_or_default(&ctx.db)
            .await
            .remuxdb_enabled
            .unwrap_or(true);
    Ok(Event {
        site: "remux",
        name: "server_ping",
        server_id: anonymous_server_id(&crate::common::server_id()),
        app_version: env!("CARGO_PKG_VERSION"),
        props: Props {
            library_items: movies + series + tracks,
            movies,
            series,
            tracks,
            tv_channels,
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            remuxdb_enabled,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ping_counts_movies_series_and_tracks() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        crate::integration_test::seed_movie(ctx).await;
        crate::integration_test::seed_episode(ctx).await;

        let event = event(ctx)
            .await
            .unwrap();
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["site"], "remux");
        assert_eq!(json["name"], "server_ping");
        assert_eq!(json["app_version"], env!("CARGO_PKG_VERSION"));
        let id = json["server_id"]
            .as_str()
            .unwrap();
        assert_eq!(id, anonymous_server_id(&crate::common::server_id()));
        assert_ne!(id, crate::common::server_id());
        assert_eq!(json["props"]["os"], std::env::consts::OS);
        assert_eq!(json["props"]["arch"], std::env::consts::ARCH);
        // Seasons and episodes don't count, only the series.
        assert_eq!(json["props"]["movies"], 1);
        assert_eq!(json["props"]["series"], 1);
        assert_eq!(json["props"]["tracks"], 0);
        assert_eq!(json["props"]["tv_channels"], 0);
        assert_eq!(json["props"]["library_items"], 2);
    }

    #[test]
    fn server_id_is_hashed_stably() {
        let id = anonymous_server_id("3f9c1e2a-0000-4000-8000-000000000001");
        assert_eq!(id.len(), 64);
        assert!(
            id.chars()
                .all(|c| c.is_ascii_hexdigit())
        );
        assert_eq!(
            id,
            anonymous_server_id("3f9c1e2a-0000-4000-8000-000000000001")
        );
        assert_ne!(
            id,
            anonymous_server_id("3f9c1e2a-0000-4000-8000-000000000002")
        );
    }

    #[test]
    fn analytics_is_off_in_test_builds_and_when_disabled() {
        // Unit tests never ping the real endpoint.
        assert_eq!(crate::Config::default().analytics_url(), None);
        let on = crate::Config {
            analytics_enabled: true,
            ..Default::default()
        };
        assert!(
            on.analytics_url()
                .is_some()
        );
        let harness = crate::Config {
            analytics_enabled: true,
            disable_startup_tasks: true,
            ..Default::default()
        };
        assert_eq!(harness.analytics_url(), None);
    }
}
