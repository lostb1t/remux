//! Compression of what is text: listings and web pages.
//!
//! The guide of a few hundred channels is megabytes of JSON, which takes longer
//! than clients wait on a slow connection, and a fifth of that compressed. Video,
//! audio and images are compressed already.

use axum::http::header;
use tower_http::{
    CompressionLevel,
    compression::{
        CompressionLayer, Predicate,
        predicate::{And, SizeAbove},
    },
};

/// Not worth it below this many bytes: it fits a packet or two anyway.
const LEAST: u16 = 1024;

pub fn layer() -> CompressionLayer<And<SizeAbove, IsText>> {
    CompressionLayer::new()
        .no_br()
        .no_deflate()
        .no_zstd()
        .quality(CompressionLevel::Precise(5))
        .compress_when(SizeAbove::new(LEAST).and(IsText))
}

#[derive(Clone, Copy, Debug)]
pub struct IsText;

impl Predicate for IsText {
    fn should_compress<B>(&self, response: &axum::http::Response<B>) -> bool
    where
        B: axum::body::HttpBody,
    {
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| {
                value
                    .to_str()
                    .ok()
            })
            .is_some_and(is_text)
    }
}

/// What Jellyfin compresses, save for plain text: that is mostly subtitles here,
/// read by players rather than by a browser or an API client. Playlists aren't
/// in its list either.
fn is_text(content_type: &str) -> bool {
    let kind = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(
        kind.as_str(),
        "application/javascript"
            | "application/json"
            | "application/wasm"
            | "application/xml"
            | "text/css"
            | "text/html"
            | "text/javascript"
            | "text/json"
            | "text/xml"
    )
}

#[cfg(test)]
mod tests {
    use axum::{Router, body::Body, http::Request, routing::get};
    use tower::ServiceExt;

    use super::*;

    async fn encoding(kind: &'static str, size: usize, asked: Option<&str>) -> String {
        let app = Router::new()
            .route(
                "/",
                get(move || async move {
                    ([(header::CONTENT_TYPE, kind)], "a".repeat(size))
                }),
            )
            .layer(layer());
        let mut request = Request::builder().uri("/");
        if let Some(asked) = asked {
            request = request.header(header::ACCEPT_ENCODING, asked);
        }
        let response = app
            .oneshot(
                request
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let encoding = response
            .headers()
            .get(header::CONTENT_ENCODING)
            .map_or("", |value| {
                value
                    .to_str()
                    .unwrap()
            })
            .to_string();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.len() < size, !encoding.is_empty());
        encoding
    }

    #[tokio::test]
    async fn text_is_compressed_for_clients_that_ask() {
        for kind in [
            "application/json",
            "application/json; charset=utf-8",
            "text/html; charset=utf-8",
            "application/wasm",
        ] {
            assert_eq!(encoding(kind, 50_000, Some("gzip")).await, "gzip", "{kind}");
            assert_eq!(encoding(kind, 50_000, None).await, "", "{kind}");
            assert_eq!(encoding(kind, 50_000, Some("identity")).await, "", "{kind}");
            assert_eq!(encoding(kind, 500, Some("gzip")).await, "", "{kind}");
        }
    }

    #[tokio::test]
    async fn what_players_read_is_not() {
        for kind in [
            "video/mp2t",
            "video/mp4",
            "audio/aac",
            "image/jpeg",
            "application/octet-stream",
            "application/vnd.apple.mpegurl",
            "text/vtt",
            "text/plain; charset=utf-8",
            "text/event-stream",
        ] {
            assert_eq!(encoding(kind, 50_000, Some("gzip")).await, "", "{kind}");
        }
    }

    #[tokio::test]
    async fn lengths_and_ranges_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path()
                .join("film.mp4"),
            vec![0; 50_000],
        )
        .unwrap();
        std::fs::write(
            dir.path()
                .join("lines.txt"),
            "a".repeat(50_000),
        )
        .unwrap();
        for (file, range, status, length) in [
            ("/film.mp4", None, 200, "50000"),
            ("/film.mp4", Some("bytes=100-299"), 206, "200"),
            ("/lines.txt", Some("bytes=100-2299"), 206, "2200"),
        ] {
            let mut request = Request::builder()
                .uri(file)
                .header(header::ACCEPT_ENCODING, "gzip");
            if let Some(range) = range {
                request = request.header(header::RANGE, range);
            }
            let response = Router::new()
                .fallback_service(tower_http::services::ServeDir::new(dir.path()))
                .layer(layer())
                .oneshot(
                    request
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let headers = response.headers();
            assert_eq!(response.status(), status, "{file}");
            assert_eq!(headers[header::CONTENT_LENGTH], length, "{file}");
            assert!(headers.contains_key(header::ACCEPT_RANGES), "{file}");
            assert!(!headers.contains_key(header::CONTENT_ENCODING), "{file}");
        }
    }

    /// Over a connection, through everything the server puts around its routes.
    #[tokio::test]
    async fn as_the_server_sends_it() {
        use axum::extract::ws::WebSocketUpgrade;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path()
                .join("film.mp4"),
            vec![0; 50_000],
        )
        .unwrap();
        let router = Router::new()
            .route(
                "/livetv/programs",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        "a".repeat(50_000),
                    )
                }),
            )
            .route(
                "/socket",
                get(|ws: WebSocketUpgrade| async { ws.on_upgrade(|_| async {}) }),
            )
            .fallback_service(tower_http::services::ServeDir::new(dir.path()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        let server = tokio::spawn(crate::serve_on(listener, router));
        let client = reqwest::Client::new();
        let ask = |method, path, asked: &[(&str, &str)]| {
            let mut request = client.request(method, format!("http://{addr}{path}"));
            for (name, value) in asked {
                request = request.header(*name, *value);
            }
            async move {
                request
                    .send()
                    .await
                    .unwrap()
            }
        };
        let gzip = ("accept-encoding", "gzip");

        let guide = ask(reqwest::Method::GET, "/LiveTv/Programs", &[gzip]).await;
        assert_eq!(guide.headers()["content-encoding"], "gzip");
        assert_eq!(guide.headers()["vary"], "accept-encoding");
        assert!(
            guide
                .bytes()
                .await
                .unwrap()
                .len()
                < 1000
        );
        let plain = ask(reqwest::Method::GET, "/LiveTv/Programs", &[]).await;
        assert!(
            !plain
                .headers()
                .contains_key("content-encoding")
        );
        assert_eq!(plain.headers()["content-length"], "50000");

        for (method, range, status, length) in [
            (reqwest::Method::GET, None, 200, "50000"),
            (reqwest::Method::HEAD, None, 200, "50000"),
            (reqwest::Method::GET, Some("bytes=0-99"), 206, "100"),
        ] {
            let mut asked = vec![gzip];
            asked.extend(range.map(|range| ("range", range)));
            let film = ask(method, "/film.mp4", &asked).await;
            assert_eq!(film.status(), status);
            assert_eq!(film.headers()["content-length"], length);
            assert_eq!(film.headers()["accept-ranges"], "bytes");
        }

        let mut socket = tokio::net::TcpStream::connect(addr)
            .await
            .unwrap();
        socket
            .write_all(
                b"GET /socket HTTP/1.1\r\nHost: a\r\nConnection: Upgrade\r\n\
                  Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
                  Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                  Accept-Encoding: gzip\r\n\r\n",
            )
            .await
            .unwrap();
        let mut answer = [0; 12];
        socket
            .read_exact(&mut answer)
            .await
            .unwrap();
        assert_eq!(&answer, b"HTTP/1.1 101");
        server.abort();
    }
}
