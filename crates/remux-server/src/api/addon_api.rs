//! Endpoints an addon adds to Remux. A request to
//! `/remux/addons/{manifest id}/{path}` goes to `{addon address}/api/{path}`,
//! with who is calling. What the endpoints do is up to the addon.

use std::{sync::LazyLock, time::Duration};

use anyhow::anyhow;
use axum::{
    body::{Body, Bytes},
    extract::{FromRequestParts, Path, Request, State},
    response::Response,
};
use axum_anyhow::{ApiError, ApiResult as Result};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header, request::Parts};
use remux_macros::route;
use tracing::warn;
use url::Url;

use crate::{AppState, IntoApiError, OptionExt, ResultExt, db::auth};

const TIMEOUT: Duration = Duration::from_secs(30);

/// The most a request or an answer can hold.
const MAX_BODY: usize = 10 * 1024 * 1024;

/// Redirects are for the caller to follow.
static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(TIMEOUT)
        .build()
        .expect("failed to build HTTP client")
});

/// Headers that are about one connection, so neither side's go to the other.
/// The lengths are set again for the body that is sent.
const CONNECTION_HEADERS: [HeaderName; 10] = [
    header::CONNECTION,
    HeaderName::from_static("keep-alive"),
    header::PROXY_AUTHENTICATE,
    header::PROXY_AUTHORIZATION,
    header::TE,
    header::TRAILER,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
    header::CONTENT_LENGTH,
    header::HOST,
];

/// The other headers a client can send its Remux token in. The addon gets the
/// sign-in in `Authorization`, however the client sent it.
const TOKEN_HEADERS: [&str; 3] = [
    "x-emby-authorization",
    "x-emby-token",
    "x-mediabrowser-token",
];

#[route(
    "/remux/addons/{manifest_id}",
    method = "GET",
    method = "POST",
    method = "PUT",
    method = "PATCH",
    method = "DELETE"
)]
pub async fn addon_api_root(
    State(state): State<AppState>,
    Path(manifest_id): Path<String>,
    request: Request,
) -> Result<Response> {
    forward(state, manifest_id, request).await
}

#[route(
    "/remux/addons/{manifest_id}/{*path}",
    method = "GET",
    method = "POST",
    method = "PUT",
    method = "PATCH",
    method = "DELETE"
)]
pub async fn addon_api(
    State(state): State<AppState>,
    Path((manifest_id, _)): Path<(String, String)>,
    request: Request,
) -> Result<Response> {
    forward(state, manifest_id, request).await
}

async fn forward(
    state: AppState,
    manifest_id: String,
    request: Request,
) -> Result<Response> {
    let (parts, body) = request.into_parts();
    let caller = Caller::of(&parts, &state).await?;
    let address = state
        .ctx
        .addons
        .api_address(
            &state
                .ctx
                .db,
            caller
                .as_ref()
                .map(|c| c.user_id),
            &manifest_id,
        )
        .await
        .context_not_found("no such addon")?;
    let target = Target::new(
        address,
        &manifest_id,
        &parts,
        caller
            .as_ref()
            .map(|c| c.user_id),
    )
    .context_not_found("not found")?;

    let body = axum::body::to_bytes(body, MAX_BODY)
        .await
        .map_err(|_| {
            ApiError::builder()
                .status(StatusCode::PAYLOAD_TOO_LARGE)
                .title("Payload Too Large")
                .detail("the request is larger than an addon can get")
                .build()
        })?;
    let answer = CLIENT
        .request(
            parts
                .method
                .clone(),
            target
                .url
                .clone(),
        )
        .headers(request_headers(&parts.headers, caller.as_ref()))
        .body(body)
        .send()
        .await
        .map_err(|e| unreachable_addon(&manifest_id, e))?;

    let status = answer.status();
    let mut headers = without_connection_headers(answer.headers());
    if let Some(location) = headers.remove(header::LOCATION) {
        let location = location
            .to_str()
            .ok()
            .and_then(|l| target.public_location(l))
            .ok_or_else(|| {
                anyhow!("addon {manifest_id} redirects to its own address")
                    .context_bad_gateway("the addon gave a redirect that can't be used")
            })?;
        headers.insert(header::LOCATION, location);
    }
    let body = limited_body(answer)
        .await
        .map_err(|e| match e {
            BodyError::TooLarge => {
                anyhow!("answer of addon {manifest_id} is too large")
                    .context_bad_gateway("the addon's answer is too large")
            }
            BodyError::Read(e) => unreachable_addon(&manifest_id, e),
        })?;

    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    Ok(response)
}

/// The signed-in user of a request.
struct Caller {
    /// Whose data the request is about: the user themselves, or for an admin
    /// the one named in `userId`.
    user_id: uuid::Uuid,
    /// Their sign-in, as an app sends it.
    authorization: HeaderValue,
}

impl Caller {
    /// `None` when nobody is signed in, which is for the addon to judge. A
    /// sign-in that no longer works is an error, so that the app asks for a new
    /// one.
    async fn of(parts: &Parts, state: &AppState) -> Result<Option<Self>> {
        let mut parts = parts.clone();
        // Everywhere else `token` is one of the names for Remux's token. Here it
        // can be the addon's own, like the one-time token of a link.
        parts.uri = with_query(&parts.uri, |name| !name.eq_ignore_ascii_case("token"));
        let signed_in = auth::JellyfinAuthHeader::from_request_parts(&mut parts, state)
            .await?
            .token
            .is_some_and(|t| !t.is_empty());
        if !signed_in {
            return Ok(None);
        }
        let session = auth::AuthSession::from_request_parts(&mut parts, state).await?;
        let auth::TargetUser(user) =
            auth::TargetUser::from_request_parts(&mut parts, state).await?;
        Ok(Some(Self {
            user_id: user.id,
            authorization: authorization(&session.device)
                .context_internal("invalid sign-in")?,
        }))
    }
}

/// The header an app on this device sends, so the addon can use it as it is.
fn authorization(device: &auth::Device) -> anyhow::Result<HeaderValue> {
    let fields = [
        ("Client", &device.app_name),
        ("Device", &device.name),
        ("DeviceId", &device.id),
        ("Version", &device.app_version),
    ];
    let mut value = String::from("MediaBrowser ");
    for (name, field) in fields {
        value.push_str(&format!("{name}=\"{}\", ", urlencoding::encode(field)));
    }
    value.push_str(&format!(
        "Token=\"{}\"",
        device
            .access_token
            .expose()
    ));
    let mut value = HeaderValue::from_str(&value)?;
    value.set_sensitive(true);
    Ok(value)
}

fn is_user_id(name: &str) -> bool {
    name.replace('_', "")
        .eq_ignore_ascii_case("userid")
}

fn is_remux_token(name: &str) -> bool {
    name.eq_ignore_ascii_case("api_key") || name.eq_ignore_ascii_case("apikey")
}

/// `uri` with only the query values whose name `keep` accepts.
fn with_query(uri: &http::Uri, keep: impl Fn(&str) -> bool) -> http::Uri {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(
            url::form_urlencoded::parse(
                uri.query()
                    .unwrap_or_default()
                    .as_bytes(),
            )
            .filter(|(name, _)| keep(name)),
        )
        .finish();
    http::Uri::try_from(format!("{}?{query}", uri.path()))
        .unwrap_or_else(|_| uri.clone())
}

/// Where a request goes, and how to talk about it without giving away the
/// addon's address, which can hold its secret.
struct Target {
    url: Url,
    /// The path of the addon's endpoints: `/secret/api`.
    api_path: String,
    /// The path of the addon itself: `/secret`, or empty.
    own_path: String,
    /// The path of the endpoints on Remux.
    public_path: String,
}

impl Target {
    /// `None` for a path that leaves the addon's endpoints.
    fn new(
        address: Url,
        manifest_id: &str,
        parts: &Parts,
        user_id: Option<uuid::Uuid>,
    ) -> Option<Self> {
        let own_path = address
            .path()
            .trim_end_matches('/')
            .to_string();
        let api_path = format!("{own_path}/api");
        // As it was sent: decoding and encoding it again can change it.
        let path = parts
            .uri
            .path()
            .splitn(5, '/')
            .nth(4)
            .map(|rest| format!("/{rest}"))
            .unwrap_or_default();

        let mut url = address.clone();
        url.set_path(&format!("{api_path}{path}"));
        let inside = url
            .path()
            .strip_prefix(&api_path)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
        if !inside {
            return None;
        }

        // The addon's address can have a query of its own, which the caller
        // can't change.
        let own_query: Vec<(String, String)> = address
            .query_pairs()
            .into_owned()
            .collect();
        let query = parts
            .uri
            .query()
            .unwrap_or_default();
        url.set_query(None);
        {
            let mut pairs = url.query_pairs_mut();
            pairs.extend_pairs(&own_query);
            pairs.extend_pairs(url::form_urlencoded::parse(query.as_bytes()).filter(
                |(name, _)| {
                    !is_user_id(name)
                        && !is_remux_token(name)
                        && !own_query
                            .iter()
                            .any(|(own, _)| own == name)
                },
            ));
            if let Some(user_id) = user_id {
                // Without dashes, as Remux and Jellyfin write ids.
                pairs.append_pair(
                    "userId",
                    &user_id
                        .simple()
                        .to_string(),
                );
            }
        }
        if url.query() == Some("") {
            url.set_query(None);
        }
        Some(Self {
            url,
            api_path,
            own_path,
            public_path: format!("/remux/addons/{}", urlencoding::encode(manifest_id)),
        })
    }

    /// A redirect of the addon as the caller has to see it: one to the addon's
    /// own endpoints goes through Remux. `None` when it would show the addon's
    /// address.
    fn public_location(&self, location: &str) -> Option<HeaderValue> {
        let to = self
            .url
            .join(location)
            .ok()?;
        let to_addon = to.origin()
            == self
                .url
                .origin();
        if to_addon
            && let Some(rest) = to
                .path()
                .strip_prefix(&self.api_path)
            && (rest.is_empty() || rest.starts_with('/'))
        {
            let mut public = format!("{}{rest}", self.public_path);
            if let Some(query) = to.query() {
                public.push_str(&format!("?{query}"));
            }
            if let Some(fragment) = to.fragment() {
                public.push_str(&format!("#{fragment}"));
            }
            return HeaderValue::from_str(&public).ok();
        }
        // `/web/` is a page of Remux, `https://addon/configure` one of the addon.
        let is_path = location.starts_with('/') && !location.starts_with("//");
        let shows_address = to_addon
            && (!is_path
                || (!self
                    .own_path
                    .is_empty()
                    && to
                        .path()
                        .starts_with(&self.own_path)));
        (!shows_address)
            .then(|| HeaderValue::from_str(location).ok())
            .flatten()
    }
}

fn without_connection_headers(headers: &HeaderMap) -> HeaderMap {
    headers
        .iter()
        .filter(|(name, _)| !CONNECTION_HEADERS.contains(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

fn request_headers(headers: &HeaderMap, caller: Option<&Caller>) -> HeaderMap {
    let mut out = without_connection_headers(headers);
    for name in TOKEN_HEADERS {
        out.remove(name);
    }
    match caller {
        Some(caller) => {
            out.insert(
                header::AUTHORIZATION,
                caller
                    .authorization
                    .clone(),
            );
        }
        // Another kind of sign-in is between the caller and the addon. One that
        // looks like Remux's would pass for a user that Remux didn't check.
        None => {
            let is_other_kind = out
                .get(header::AUTHORIZATION)
                .and_then(|v| {
                    v.to_str()
                        .ok()
                })
                .is_some_and(|v| {
                    let scheme = v
                        .trim_start()
                        .split(' ')
                        .next()
                        .unwrap_or_default();
                    !scheme.eq_ignore_ascii_case("MediaBrowser")
                        && !scheme.eq_ignore_ascii_case("Emby")
                });
            if !is_other_kind {
                out.remove(header::AUTHORIZATION);
            }
        }
    }
    out
}

enum BodyError {
    TooLarge,
    Read(reqwest::Error),
}

async fn limited_body(
    mut answer: reqwest::Response,
) -> std::result::Result<Bytes, BodyError> {
    let mut body = Vec::new();
    while let Some(chunk) = answer
        .chunk()
        .await
        .map_err(BodyError::Read)?
    {
        if body.len() + chunk.len() > MAX_BODY {
            return Err(BodyError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body.into())
}

fn unreachable_addon(manifest_id: &str, error: reqwest::Error) -> ApiError {
    // The address can hold the addon's secret.
    let error = error.without_url();
    warn!(addon = manifest_id, %error, "addon endpoint failed");
    if error.is_timeout() {
        return ApiError::builder()
            .status(StatusCode::GATEWAY_TIMEOUT)
            .title("Gateway Timeout")
            .detail("the addon took too long")
            .build();
    }
    anyhow!("addon {manifest_id} can't be reached")
        .context_bad_gateway("the addon can't be reached")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AppContext,
        addons::{Addon, AddonPresetRef},
        integration_test::{TestGuard, auth_header_with_token, authenticated_server},
    };
    use axum::{Json, Router, response::IntoResponse, routing::any};
    use axum_test::TestServer;
    use remux_sdks::stremio::ResourceType;
    use serde_json::{Value, json};
    use uuid::Uuid;

    /// An addon below `/{secret}`. Its endpoints tell what they were sent, except
    /// for a few that do something of their own.
    async fn addon(secret: &str, manifest_id: &str) -> String {
        let manifest = json!({
            "id": manifest_id, "name": "Test", "version": "1.0.0",
            "resources": [], "types": [], "catalogs": [],
            "remux": { "api": true },
        });
        let echo = |request: Request| async move {
            let (parts, body) = request.into_parts();
            let path = parts
                .uri
                .path()
                .to_string();
            if let Some(to) = parts
                .headers
                .get("x-redirect")
            {
                return (StatusCode::FOUND, [(header::LOCATION, to.clone())])
                    .into_response();
            }
            if path.ends_with("/huge") {
                return vec![0u8; MAX_BODY + 1].into_response();
            }
            if path.ends_with("/teapot") {
                return (
                    StatusCode::IM_A_TEAPOT,
                    [
                        ("x-own", "yes"),
                        ("set-cookie", "a=1"),
                        ("content-type", "text/html"),
                    ],
                    "<p>short and stout</p>",
                )
                    .into_response();
            }
            let headers: std::collections::BTreeMap<_, _> = parts
                .headers
                .iter()
                .map(|(k, v)| {
                    (
                        k.to_string(),
                        v.to_str()
                            .unwrap()
                            .to_string(),
                    )
                })
                .collect();
            let body = axum::body::to_bytes(body, usize::MAX)
                .await
                .unwrap();
            Json(json!({
                "method": parts.method.as_str(),
                "path": path,
                "query": parts.uri.query(),
                "headers": headers,
                "body": String::from_utf8_lossy(&body),
            }))
            .into_response()
        };
        let app = Router::new()
            .route(
                &format!("/{secret}/manifest.json"),
                any(move || async move { Json(manifest) }),
            )
            .fallback(echo);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let address = listener
            .local_addr()
            .unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{address}/{secret}")
    }

    async fn install(
        ctx: &AppContext,
        address: &str,
        switched_on: bool,
        is_default: bool,
        priority: i64,
    ) -> Uuid {
        let now = chrono::Utc::now().naive_utc();
        let row = Addon {
            id: crate::common::get_uuid(),
            name: "Test".into(),
            preset: AddonPresetRef {
                kind: "stremio".into(),
                config:
                    json!({ "manifest_url": format!("{address}/manifest.json?own=1") })
                        .into(),
            },
            resources: if switched_on {
                vec![ResourceType::Api]
            } else {
                vec![]
            },
            types: None,
            enabled: true,
            priority,
            created_at: now,
            updated_at: now,
            system: false,
            is_default,
            http_redirect_stream: false,
            subtitle_extraction: false,
            probe_on_scan: false,
            service_filter: vec![],
        };
        row.insert(&ctx.db)
            .await
            .unwrap();
        ctx.addons
            .reload(&ctx.db, &ctx.config)
            .await
            .unwrap();
        row.id
    }

    async fn setup() -> (TestServer, TestGuard, HeaderValue, String) {
        let (server, guard, token) = authenticated_server().await;
        let address = addon("s3cret", "org.demo").await;
        install(&guard.0, &address, true, true, 0).await;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        (server, guard, auth, token)
    }

    async fn id_of(server: &TestServer, auth: &HeaderValue) -> String {
        server
            .get("/users/me")
            .add_header(header::AUTHORIZATION, auth.clone())
            .await
            .json::<Value>()["Id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Another user, who isn't an admin: their sign-in and id.
    async fn regular_user(
        server: &TestServer,
        admin: &HeaderValue,
    ) -> (HeaderValue, String) {
        server
            .post("/users/new")
            .add_header(header::AUTHORIZATION, admin.clone())
            .json(&json!({ "Name": "regular", "Password": "pw" }))
            .await
            .assert_status_ok();
        let login: Value = server
            .post("/users/authenticatebyname")
            .add_header(
                header::AUTHORIZATION,
                HeaderValue::from_static(
                    "MediaBrowser Client=\"App\", Device=\"Phone\", DeviceId=\"phone\", Version=\"2.0\"",
                ),
            )
            .json(&json!({ "Username": "regular", "Pw": "pw" }))
            .await
            .json();
        let auth = HeaderValue::from_str(&auth_header_with_token(
            login["AccessToken"]
                .as_str()
                .unwrap(),
        ))
        .unwrap();
        let id = login["User"]["Id"]
            .as_str()
            .unwrap()
            .to_string();
        (auth, id)
    }

    #[tokio::test]
    async fn a_request_reaches_the_addon_as_it_was_sent() {
        let (server, _guard, auth, _) = setup().await;
        let me = id_of(&server, &auth).await;
        for method in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
            let got: Value = server
                .method(
                    http::Method::from_bytes(method.as_bytes()).unwrap(),
                    "/remux/addons/org.demo/Some/Path%2Fx?q=a%20b&own=mine",
                )
                .add_header(header::AUTHORIZATION, auth.clone())
                .add_header("x-custom", "1")
                .add_header("cookie", "theme=dark")
                .text("the body")
                .await
                .json();
            assert_eq!(got["method"], method);
            assert_eq!(got["path"], "/s3cret/api/Some/Path%2Fx");
            // The addon's own query stays as it is.
            assert_eq!(got["query"], format!("own=1&q=a+b&userId={me}"));
            assert_eq!(got["headers"]["x-custom"], "1");
            assert_eq!(got["headers"]["cookie"], "theme=dark");
            assert_eq!(got["body"], "the body");
        }
        // The id of the addon itself, in any case, is `/api`.
        let got: Value = server
            .get("/remux/addons/ORG.demo")
            .add_header(header::AUTHORIZATION, auth)
            .await
            .json();
        assert_eq!(got["path"], "/s3cret/api");
    }

    #[tokio::test]
    async fn the_answer_comes_back_as_the_addon_gave_it() {
        let (server, _guard, auth, _) = setup().await;
        let answer = server
            .get("/remux/addons/org.demo/teapot")
            .add_header(header::AUTHORIZATION, auth)
            .expect_failure()
            .await;
        answer.assert_status(StatusCode::IM_A_TEAPOT);
        assert_eq!(answer.header("x-own"), "yes");
        assert_eq!(answer.header("set-cookie"), "a=1");
        assert_eq!(answer.header("content-type"), "text/html");
        assert_eq!(answer.text(), "<p>short and stout</p>");
    }

    /// However an app sends its token, the addon gets one header it can use on
    /// Remux itself, and no token in the address.
    #[tokio::test]
    async fn the_sign_in_is_one_header_that_works_on_remux() {
        let (server, _guard, auth, token) = setup().await;
        let path = "/remux/addons/org.demo/x";
        let requests = [
            server
                .get(path)
                .add_header(header::AUTHORIZATION, auth.clone()),
            server
                .get(path)
                .add_header("x-emby-authorization", auth),
            server
                .get(path)
                .add_header("x-emby-token", token.clone()),
            server.get(&format!("{path}?api_key={token}")),
            server.get(&format!("{path}?ApiKey={token}")),
        ];
        for request in requests {
            let got: Value = request
                .await
                .json();
            let sent = got["headers"]["authorization"]
                .as_str()
                .unwrap();
            for part in ["Client=\"Test\"", "DeviceId=\"test-device\"", &token] {
                assert!(sent.contains(part), "{part} in {sent}");
            }
            assert!(
                !got["query"]
                    .as_str()
                    .unwrap()
                    .contains(&token)
            );
            for name in TOKEN_HEADERS {
                assert_eq!(got["headers"][name], Value::Null, "{name}");
            }
            server
                .get("/users/me")
                .add_header(header::AUTHORIZATION, HeaderValue::from_str(sent).unwrap())
                .await
                .assert_status_ok();
        }
    }

    #[tokio::test]
    async fn user_id_can_be_trusted() {
        let (server, _guard, admin, _) = setup().await;
        let admin_id = id_of(&server, &admin).await;
        let (regular, regular_id) = regular_user(&server, &admin).await;
        let query = async |auth: &HeaderValue, query: &str| {
            server
                .get(&format!("/remux/addons/org.demo/x{query}"))
                .add_header(header::AUTHORIZATION, auth.clone())
                .await
                .json::<Value>()["query"]
                .clone()
        };
        let sent = |id: &str| json!(format!("own=1&userId={id}"));

        assert_eq!(query(&regular, "").await, sent(&regular_id));
        assert_eq!(
            query(&regular, &format!("?UserId={regular_id}")).await,
            sent(&regular_id)
        );
        assert_eq!(
            query(&regular, "?user_id=nonsense").await,
            sent(&regular_id)
        );
        assert_eq!(
            query(&admin, &format!("?userId={regular_id}")).await,
            sent(&regular_id)
        );
        server
            .get(&format!("/remux/addons/org.demo/x?userId={admin_id}"))
            .add_header(header::AUTHORIZATION, regular)
            .expect_failure()
            .await
            .assert_status(StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn without_a_sign_in_the_addon_decides() {
        let (server, _guard, admin, _) = setup().await;
        let admin_id = id_of(&server, &admin).await;
        // Claims to be someone, in every way there is.
        let got: Value = server
            .get(&format!(
                "/remux/addons/org.demo/x?userId={admin_id}&user_id={admin_id}&token=once"
            ))
            .add_header(
                header::AUTHORIZATION,
                "MediaBrowser Client=\"x\", DeviceId=\"x\"",
            )
            .await
            .json();
        // `token` is the addon's own here.
        assert_eq!(got["query"], "own=1&token=once");
        assert_eq!(got["headers"]["authorization"], Value::Null);

        // A sign-in between the caller and the addon isn't ours.
        let got: Value = server
            .get("/remux/addons/org.demo/x")
            .add_header(header::AUTHORIZATION, "Bearer theirs")
            .await
            .json();
        assert_eq!(got["headers"]["authorization"], "Bearer theirs");

        // One that has ended is refused, so that the app signs in again.
        server
            .get("/remux/addons/org.demo/x")
            .add_header("x-emby-token", "ended")
            .expect_failure()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn only_an_addon_that_is_switched_on_and_yours_answers() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let admin = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let (regular, regular_id) = regular_user(&server, &admin).await;
        install(ctx, &addon("off", "org.off").await, false, true, 0).await;
        // The same addon twice: one for everyone, one of this user.
        install(ctx, &addon("shared", "org.demo").await, true, true, 5).await;
        let own = install(ctx, &addon("own", "org.demo").await, true, false, 0).await;
        let private =
            install(ctx, &addon("private", "org.private").await, true, false, 0).await;
        server
            .post(&format!("/users/{regular_id}/addons"))
            .add_header(header::AUTHORIZATION, admin.clone())
            .json(&json!([own, private]))
            .await;

        // Which addon answers `id` for a caller, by the secret in its address.
        let check =
            async |id: &str, auth: Option<&HeaderValue>, answers: Option<&str>| {
                let mut request = server.get(&format!("/remux/addons/{id}/x"));
                if let Some(auth) = auth {
                    request = request.add_header(header::AUTHORIZATION, auth.clone());
                }
                match answers {
                    Some(secret) => assert_eq!(
                        request
                            .await
                            .json::<Value>()["path"],
                        format!("/{secret}/api/x")
                    ),
                    None => request
                        .expect_failure()
                        .await
                        .assert_status(StatusCode::NOT_FOUND),
                };
            };
        check("org.off", Some(&admin), None).await;
        check("org.off", None, None).await;
        check("org.unknown", Some(&admin), None).await;
        check("org.demo", Some(&admin), Some("shared")).await;
        check("org.demo", Some(&regular), Some("own")).await;
        check("org.private", Some(&regular), Some("private")).await;
        check("org.private", Some(&admin), None).await;
        // Before signing in the default one answers, else any.
        check("org.demo", None, Some("shared")).await;
        check("org.private", None, Some("private")).await;
    }

    #[tokio::test]
    async fn the_addons_address_is_never_shown() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let address = addon("s3cret", "org.demo").await;
        install(ctx, &address, true, true, 0).await;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let location = async |to: &str| {
            let answer = server
                .get("/remux/addons/org.demo/a/b")
                .add_header(header::AUTHORIZATION, auth.clone())
                .add_header("x-redirect", to)
                .expect_failure()
                .await;
            assert!(
                !answer
                    .text()
                    .contains("s3cret")
            );
            (answer.status_code() == StatusCode::FOUND).then(|| {
                answer
                    .header(header::LOCATION)
                    .to_str()
                    .unwrap()
                    .to_string()
            })
        };
        let here = |to: &str| Some(to.to_string());
        // To its own endpoints, in every form.
        for to in [
            format!("{address}/api/done?x=1#y"),
            "/s3cret/api/done?x=1#y".to_string(),
            "../done?x=1#y".to_string(),
        ] {
            assert_eq!(
                location(&to).await,
                here("/remux/addons/org.demo/done?x=1#y"),
                "{to}"
            );
        }
        // Elsewhere, and to a page of Remux.
        assert_eq!(
            location("https://login.example/start?a=b").await,
            here("https://login.example/start?a=b")
        );
        assert_eq!(location("/web/#/home").await, here("/web/#/home"));
        // To a page of the addon that isn't an endpoint.
        assert_eq!(location(&format!("{address}/configure")).await, None);
        assert_eq!(location("/s3cret/configure").await, None);

        // Out of its endpoints.
        for path in ["../manifest.json", "%2e%2e/manifest.json", "x/../../secret"] {
            server
                .get(&format!("/remux/addons/org.demo/{path}"))
                .add_header(header::AUTHORIZATION, auth.clone())
                .expect_failure()
                .await
                .assert_status(StatusCode::NOT_FOUND);
        }
    }

    #[tokio::test]
    async fn an_addon_that_fails_gives_a_clear_error() {
        let (server, guard, auth, _) = setup().await;
        let huge = server
            .get("/remux/addons/org.demo/huge")
            .add_header(header::AUTHORIZATION, auth.clone())
            .expect_failure()
            .await;
        huge.assert_status(StatusCode::BAD_GATEWAY);
        server
            .post("/remux/addons/org.demo/x")
            .add_header(header::AUTHORIZATION, auth.clone())
            .bytes(vec![0u8; MAX_BODY + 1].into())
            .expect_failure()
            .await
            .assert_status(StatusCode::PAYLOAD_TOO_LARGE);

        // Gone after it was added.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let address = format!(
            "http://{}/g0ne",
            listener
                .local_addr()
                .unwrap()
        );
        let manifest = Router::new().fallback(|| async {
            Json(json!({
                "id": "org.gone", "name": "Gone", "version": "1.0.0",
                "resources": [], "types": [], "remux": { "api": true },
            }))
        });
        let running =
            tokio::spawn(async move { axum::serve(listener, manifest).await });
        install(&guard.0, &address, true, true, 1).await;
        running.abort();
        let _ = running.await;
        let gone = server
            .get("/remux/addons/org.gone/x")
            .add_header(header::AUTHORIZATION, auth)
            .expect_failure()
            .await;
        gone.assert_status(StatusCode::BAD_GATEWAY);
        assert!(
            !gone
                .text()
                .contains("g0ne")
        );
    }

    #[test]
    fn an_addon_at_the_root_can_send_to_pages_of_remux() {
        let request = http::Request::get("/remux/addons/org.demo/x")
            .body(())
            .unwrap();
        let (parts, _) = request.into_parts();
        let target = Target::new(
            Url::parse("http://addon:7000/").unwrap(),
            "org.demo",
            &parts,
            None,
        )
        .unwrap();
        assert_eq!(
            target
                .url
                .as_str(),
            "http://addon:7000/api/x"
        );
        let to = |l: &str| {
            target
                .public_location(l)
                .map(|v| {
                    v.to_str()
                        .unwrap()
                        .to_string()
                })
        };
        assert_eq!(to("/web/").as_deref(), Some("/web/"));
        assert_eq!(to("/api/y").as_deref(), Some("/remux/addons/org.demo/y"));
        assert_eq!(to("http://addon:7000/configure"), None);
        assert_eq!(to("//addon:7000/configure"), None);
    }
}
