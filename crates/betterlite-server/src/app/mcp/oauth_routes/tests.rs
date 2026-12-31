#![cfg(test)]

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_http_fixture::{
    reply::reply as http_reply,
    request::Request as RecordedRequest,
    server::{Serving, serve_each},
};
use betterlite_mcp::oauth_metadata_cache::{CacheFill, CacheKey, TTL_SECONDS};
use betterlite_server_mcp::mcp::oauth_protected::{
    GetFailure, ProtectedRoot, UpstreamGet, UpstreamReply,
};
use futures_util::{FutureExt as _, stream};
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};
use tower::ServiceExt as _;

use crate::app::mcp::mount_public;
use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, router, state_for, state_over};
use crate::server::listener::RequestScheme;
use crate::shared_ports::tests::support::{AgentDatabase, refused_port};
use crate::state::ServerState;

pub(super) fn configured() -> Config {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master"));
    config.general_settings.cipher.signing_key = Some(SecretString::from("salt"));
    config
}

async fn public_routes() -> Router {
    let state = state_for(&configured());
    let servers: JsonValue = serde_json::from_str(
        r#"{"docs":{"url":"https://docs.test/mcp","transport":"http","auth_type":"oauth2",
        "oauth2_flow":"authorization_code","client_id":"docs-client",
        "authorization_url":"https://idp.test/authorize",
        "token_url":"https://idp.test/token","scopes":["read"]}}"#,
    )
    .unwrap();
    state
        .shared
        .mcp_registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    mount_public(Router::new(), &state)
}

async fn get(routes: &Router, path: &str) -> Response {
    let request = Request::get(path)
        .header(header::HOST, "gateway.test")
        .body(Body::empty())
        .unwrap();
    routes.clone().oneshot(request).await.unwrap()
}

fn post(path: &str, data: &'static str) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(data))
        .unwrap()
}

async fn text(response: Response) -> String {
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn byok_wins_at_the_app_root() {
    let routes = router(state_for(&configured()), Router::new(), Router::new());
    let response = get(&routes, "/.well-known/oauth-authorization-server").await;
    assert_eq!(response.status(), StatusCode::OK);
    let document = text(response).await;
    assert!(document.contains("/v1/mcp/oauth/authorize"));
    assert!(!document.contains("registration_endpoint"));
}

#[rstest]
#[case::byok(
    "/.well-known/oauth-authorization-server",
    "https://gateway.test/v1/mcp/oauth/token"
)]
#[case::protected(
    "/.well-known/oauth-protected-resource/mcp",
    "https://gateway.test/mcp"
)]
#[case::openid(
    "/.well-known/openid-configuration",
    "https://gateway.test/docs/authorize"
)]
#[case::absolute(
    "http://absolute.test/.well-known/oauth-protected-resource/mcp",
    "http://absolute.test/mcp"
)]
#[tokio::test]
async fn discovery_over_tls(#[case] path: &str, #[case] expected: &str) {
    let request = Request::get(path)
        .extension(RequestScheme::Https)
        .header(header::HOST, "gateway.test")
        .body(Body::empty())
        .unwrap();
    let response = public_routes().await.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let document = text(response).await;
    assert!(document.contains(expected), "{document}");
}

#[rstest]
#[case::configured(Some("https://external.test/base"), "https://external.test/base")]
#[case::trusted(None, "http://forwarded.test")]
#[tokio::test]
async fn proxy_overrides_tls_origin(#[case] proxy: Option<&str>, #[case] expected: &str) {
    use std::net::SocketAddr;

    use axum::extract::ConnectInfo;
    let mut config = configured();
    config.sections.proxy_base_url.proxy_base_url = proxy.map(str::to_owned);
    let network = &mut config.sections.trusted_network;
    network.use_x_forwarded_for = true;
    network.mcp_trusted_proxy_ranges = Some(vec!["10.0.0.0/8".to_owned()]);
    network.mcp_xff_num_trusted_hops = Some(1);
    let routes = mount_public(Router::new(), &state_for(&config));
    let peer = "10.0.0.8:443".parse::<SocketAddr>().unwrap();
    let request = Request::get("/.well-known/oauth-authorization-server")
        .extension(RequestScheme::Https)
        .extension(ConnectInfo(peer))
        .header(header::HOST, "gateway.test")
        .header("x-forwarded-proto", "http")
        .header("x-forwarded-host", "forwarded.test")
        .body(Body::empty())
        .unwrap();
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let document = text(response).await;
    assert!(
        document.contains(&format!(r#""issuer":"{expected}""#)),
        "{document}"
    );
}

async fn load_passthrough(state: &ServerState, url: &str) {
    let servers: JsonValue = serde_json::from_str(&format!(
        r#"{{"docs":{{"server_id":"d1","url":"{url}","transport":"http",
        "auth_type":"true_passthrough","dcr_bridge":false}}}}"#
    ))
    .unwrap();
    state
        .shared
        .mcp_registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
}

const DISCOVERY: &str = "/.well-known/oauth-protected-resource/mcp/docs";

async fn metadata_server(answers: Vec<Vec<u8>>) -> Serving<Vec<RecordedRequest>> {
    let mut setup = JoinSet::new();
    setup.spawn_blocking(move || serve_each(answers).unwrap());
    setup.join_next().await.unwrap().unwrap()
}

async fn finish(server: Serving<Vec<RecordedRequest>>) -> Vec<RecordedRequest> {
    let mut teardown = JoinSet::new();
    teardown.spawn_blocking(move || server.finish().unwrap());
    teardown.join_next().await.unwrap().unwrap()
}

#[rstest]
#[case::truncated(b"HTTP/1.1 200 OK\r\nContent-Length: 32\r\nConnection: close\r\n\r\n{")]
#[case::disconnected(b"")]
#[tokio::test]
async fn truncated_metadata_retries(#[case] interrupted: &[u8]) {
    let metadata = r#"{"resource":"https://upstream.test/mcp"}"#;
    let success = http_reply("200 OK", &[("content-type", "application/json")], metadata);
    let server = metadata_server(vec![interrupted.to_vec(), interrupted.to_vec(), success]).await;
    let url = format!("http://{}/mcp", server.address);
    let state = state_for(&configured());
    load_passthrough(&state, &url).await;
    let routes = mount_public(Router::new(), &state);
    assert_eq!(
        get(&routes, DISCOVERY).await.status(),
        StatusCode::BAD_GATEWAY
    );
    let retried = get(&routes, DISCOVERY).await;
    assert_eq!(retried.status(), StatusCode::OK);
    assert_eq!(text(retried).await, metadata);
    let requests = finish(server).await;
    assert_eq!(requests.len(), 3);
    assert!(
        requests
            .get(1)
            .unwrap()
            .line
            .contains("oauth-protected-resource/mcp")
    );
}

#[tokio::test]
async fn malformed_gzip_is_cached() {
    let invalid = http_reply(
        "200 OK",
        &[("content-encoding", "gzip")],
        "invalid gzip header",
    );
    let server = metadata_server(vec![invalid.clone(), invalid]).await;
    let url = format!("http://{}/mcp", server.address);
    let state = state_for(&configured());
    load_passthrough(&state, &url).await;
    let routes = mount_public(Router::new(), &state);
    let before = Instant::now();
    let response = get(&routes, DISCOVERY).await;
    let after = Instant::now();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(text(response).await.contains("metadata unavailable"));
    let key = CacheKey {
        server_id: "d1".to_owned(),
        resource_url: url,
    };
    let cache = &state.shared.mcp_registry.oauth_metadata;
    let live = before.checked_add(Duration::from_secs(59)).unwrap();
    let expired = after.checked_add(Duration::from_secs(60)).unwrap();
    assert_eq!(cache.lookup(&key, live), Some(None));
    assert!(cache.lookup(&key, expired).is_none());
    assert_eq!(finish(server).await.len(), 2);
    let cached = get(&routes, DISCOVERY).await;
    assert_eq!(cached.status(), StatusCode::BAD_GATEWAY);
    assert!(text(cached).await.contains("metadata unavailable"));
}

#[derive(Default)]
struct SlowMetadata(AtomicUsize);

impl UpstreamGet for SlowMetadata {
    async fn get(&self, url: &str, _accept: &str) -> Result<UpstreamReply, GetFailure> {
        let call = self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(url.ends_with("/mcp"), call == 1);
        if call < 2 {
            sleep(Duration::from_secs(60)).await;
            return Err(GetFailure::Transport("timeout".to_owned()));
        }
        assert_eq!(call, 2);
        sleep(Duration::from_secs(45)).await;
        Ok(UpstreamReply {
            status: 200,
            body: br#"{"resource":"https://upstream.test/mcp"}"#.to_vec(),
        })
    }
}

async fn slow_discovery(root_path: &str) -> Router {
    use axum::middleware::from_fn_with_state;

    let mut config = configured();
    config.sections.request_root_paths.server_root_path = root_path.to_owned();
    let state = state_for(&config);
    load_passthrough(&state, "https://upstream.test/mcp").await;
    let mcp = McpState::shared(&state);
    let suffix =
        super::well_known_root_suffix(&config.sections.request_root_paths.server_root_path);
    let facts = super::Discovery {
        server: state,
        settings: Arc::clone(&mcp.core.settings),
    };
    let root = ProtectedRoot {
        registry: Arc::clone(&mcp.core.registry.servers),
        cache: mcp.core.oauth_metadata.clone(),
        upstream: super::Metadata(SlowMetadata::default()),
        request: facts.clone(),
        gateway: facts,
        well_known_suffix: suffix.to_owned(),
        clock: Instant::now,
    };
    let deadline = Duration::from_secs(60);
    root.router()
        .route_layer(from_fn_with_state(deadline, super::serve))
}

#[rstest]
#[case::bare("", DISCOVERY)]
#[case::scalar("-edge", "/.well-known/oauth-protected-resource-edge/mcp/docs")]
#[tokio::test(start_paused = true)]
async fn retry_after_two_timeouts(#[case] root_path: &str, #[case] path: &str) {
    use futures_util::future::join;

    let routes = slow_discovery(root_path).await;
    let start = Instant::now();
    let mut first = std::pin::pin!(get(&routes, path));
    assert!(first.as_mut().now_or_never().is_none());
    let (failed, retried) = join(first, get(&routes, path)).await;
    assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(retried.status(), StatusCode::OK);
    assert_eq!(start.elapsed(), Duration::from_secs(165));
    assert_eq!(
        text(retried).await,
        r#"{"resource":"https://upstream.test/mcp"}"#
    );
}

#[rstest]
#[case::slot("/.well-known/oauth-protected-resource/mcp/stuck")]
#[case::other("/stuck")]
#[tokio::test(start_paused = true)]
async fn slow_fallback_gets_full_budget(#[case] stalled: &str) {
    use axum::middleware::from_fn_with_state;
    use axum::routing::get as get_route;

    let deadline = Duration::from_secs(32);
    let attempt = Duration::from_secs(31);
    let server = Router::new()
        .route(
            DISCOVERY,
            get_route(move || async move {
                sleep(attempt).await;
                sleep(attempt).await;
                StatusCode::OK
            }),
        )
        .route(stalled, get_route(std::future::pending::<StatusCode>))
        .route_layer(from_fn_with_state(deadline, super::serve));
    assert_eq!(get(&server, DISCOVERY).await.status(), StatusCode::OK);
    let start = Instant::now();
    let expired = timeout(Duration::from_secs(95), get(&server, stalled))
        .await
        .unwrap();
    assert_eq!(expired.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(start.elapsed(), Duration::from_secs(94));
}

#[tokio::test]
async fn unreadable_introspection_body() {
    let broken = stream::once(async { Err::<String, _>(io::Error::other("broken body")) });
    let request = post("/introspect", "").map(|_body| Body::from_stream(broken));
    let reply = public_routes().await.oneshot(request).await.unwrap();
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(reply.into_body(), 100).await.unwrap();
    assert_eq!(&bytes[..], b"Failed to buffer the request body");
}

#[tokio::test]
async fn oversized_introspection_body() {
    let mut config = configured();
    config.sections.request_size_limit.max_request_size_mb = Some(0.000_002_f64);
    let routes = mount_public(Router::new(), &state_for(&config));
    let request = post("/introspect", "token=abc");
    let reply = routes.oneshot(request).await.unwrap();
    assert_eq!(reply.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(text(reply).await.contains("request_too_large"));
}

#[tokio::test(start_paused = true)]
async fn passthrough_uses_shared_cache() {
    let mut config = configured();
    config.sections.routing_timeouts.global.explicitly_set = true;
    config.sections.routing_timeouts.global.seconds = 32.0_f64;
    let state = state_for(&config);
    let refused = refused_port();
    let url = format!("http://{}/mcp", refused.address);
    load_passthrough(&state, &url).await;
    let routes = mount_public(Router::new(), &state);
    let key = CacheKey {
        server_id: "d1".to_owned(),
        resource_url: url.clone(),
    };
    let document = format!(r#"{{"resource":"{url}"}}"#);
    let fill = CacheFill {
        payload: Some(serde_json::from_str(&document).unwrap()),
        ttl_seconds: TTL_SECONDS,
    };
    let cache = &state.shared.mcp_registry.oauth_metadata;
    // Another request owns both discovery attempts. This request must still see its successful fallback.
    let slot = cache.enter_fetch(&key).await;
    let mut waiting = std::pin::pin!(get(&routes, DISCOVERY));
    assert!(waiting.as_mut().now_or_never().is_none());
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(63)).await;
    assert!(waiting.as_mut().now_or_never().is_none());
    assert!(cache.store(&key, cache.generation("d1"), fill, Instant::now()));
    drop(slot);
    let response = waiting.await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(text(response).await, document);
}

#[rstest]
#[case::byok(
    "/.well-known/oauth-authorization-server",
    r#""token_endpoint":"http://gateway.test/v1/mcp/oauth/token""#
)]
#[case::issuer(
    "/.well-known/oauth-authorization-server/v1/mcp/oauth",
    r#""issuer":"http://gateway.test/v1/mcp/oauth""#
)]
#[case::byok_resource(
    "/v1/mcp/oauth/protected-resource",
    r#""authorization_servers":["http://gateway.test/v1/mcp/oauth"]"#
)]
#[case::openid(
    "/.well-known/openid-configuration",
    r#""authorization_endpoint":"http://gateway.test/docs/authorize""#
)]
#[case::jwks("/.well-known/jwks.json", r#"{"keys":[]}"#)]
#[case::named(
    "/.well-known/oauth-authorization-server/docs",
    r#""issuer":"http://gateway.test/docs""#
)]
#[case::standard(
    "/.well-known/oauth-authorization-server/mcp/docs",
    r#""issuer":"http://gateway.test/mcp/docs""#
)]
#[case::legacy(
    "/.well-known/oauth-authorization-server/docs/mcp",
    r#""issuer":"http://gateway.test/docs/mcp""#
)]
#[case::root(
    "/.well-known/oauth-protected-resource",
    r#""resource":"http://gateway.test""#
)]
#[case::aggregate(
    "/.well-known/oauth-protected-resource/mcp",
    r#""resource":"http://gateway.test/mcp""#
)]
#[case::aggregate_issuer(
    "/.well-known/oauth-authorization-server/mcp",
    r#""issuer":"http://gateway.test/mcp""#
)]
#[case::resource(
    "/.well-known/oauth-protected-resource/mcp/docs",
    r#""resource":"http://gateway.test/mcp/docs""#
)]
#[case::legacy_resource(
    "/.well-known/oauth-protected-resource/docs/mcp",
    r#""resource":"http://gateway.test/docs/mcp""#
)]
#[tokio::test]
async fn discovery_needs_no_key(#[case] path: &str, #[case] field: &str) {
    let routes = public_routes().await;
    let response = get(&routes, path).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = text(response).await;
    assert!(body.contains(field), "{body}");
}

#[rstest]
#[case::byok(
    "/.well-known/oauth-authorization-server/edge/v1/mcp/oauth",
    "https://public.test/api/v1/mcp/oauth"
)]
#[case::prefix(
    "/.well-known/oauth-authorization-server/tenant/v1/mcp/oauth",
    "https://public.test/tenant/v1/mcp/oauth"
)]
#[case::aggregate(
    "/.well-known/oauth-authorization-server/edge/mcp",
    "https://public.test/api/mcp"
)]
#[tokio::test]
async fn suffix_and_prefix_share_origin(#[case] path: &str, #[case] expected: &str) {
    #[derive(Deserialize)]
    struct Metadata {
        issuer: String,
    }

    let mut config = configured();
    let roots = &mut config.sections.request_root_paths;
    roots.server_root_path = "/edge".to_owned();
    roots.server_root_paths = vec![" /tenant/ ".to_owned(), "/edge".to_owned()];
    config.sections.proxy_base_url.proxy_base_url =
        Some("https://public.test/api/?query".to_owned());
    let routes = mount_public(Router::new(), &state_for(&config));
    let response = get(&routes, path).await;
    assert_eq!(response.status(), StatusCode::OK);
    let metadata: Metadata = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(metadata.issuer, expected);
}

#[rstest]
#[case::byok("/v1/mcp/oauth/token", "code")]
#[case::root("/token", "client_id")]
#[case::named("/docs/token", "client_id")]
#[case::revoke("/revoke", "token")]
#[tokio::test]
async fn public_forms_reach_validation(#[case] path: &str, #[case] missing: &str) {
    let routes = public_routes().await;
    let response = routes
        .oneshot(post(path, "grant_type=authorization_code"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        text(response)
            .await
            .contains(&format!(r#"["body","{missing}"]"#))
    );
}

#[rstest]
#[case::byok("/v1/mcp/oauth/token")]
#[case::consent("/v1/mcp/oauth/authorize")]
#[case::token("/docs/token")]
#[case::introspection("/introspect")]
#[tokio::test(start_paused = true)]
async fn stalled_forms_time_out(#[case] path: &str) {
    let routes = mount_public(Router::new(), &state_for(&configured()));
    let stream = stream::pending::<Result<String, io::Error>>();
    let request = post(path, "").map(|_body| Body::from_stream(stream));
    let start = Instant::now();
    let reply = timeout(Duration::from_secs(31), routes.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(start.elapsed(), Duration::from_secs(30));
}

#[tokio::test]
async fn introspection_checks_key_first() {
    let routes = public_routes().await;
    let wrong_method = get(&routes, "/introspect").await;
    assert_eq!(wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);
    let denied = routes
        .clone()
        .oneshot(post("/introspect", ""))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    assert!(text(denied).await.contains(r#""type":"auth_error""#));
    let mut request = post("/introspect?trace=1", "token=opaque");
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer sk-master".parse().unwrap());
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(text(response).await, r#"{"active":false}"#);
}

#[tokio::test]
async fn unknown_virtual_key_is_denied() {
    let db = AgentDatabase::start().await;
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&configured(), Some(stores));
    let routes = mount_public(Router::new(), &state);
    let mut request = post("/introspect", "token=opaque");
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer sk-invalid".parse().unwrap());
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    drop(state);
    db.close().await;
}

#[tokio::test]
async fn middleware_passes_the_caller() {
    use axum::extract::Extension;
    use axum::middleware::from_fn_with_state;
    use axum::routing::post as post_route;
    use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

    let state = state_for(&configured());
    let routes = Router::new()
        .route(
            "/introspect",
            post_route(|_: Extension<UserAPIKeyAuth>| async { StatusCode::NO_CONTENT }),
        )
        .route("/token", post_route(|| async { StatusCode::ACCEPTED }))
        .route_layer(from_fn_with_state(state, super::key_for_introspection));
    let denied = routes
        .clone()
        .oneshot(post("/introspect", ""))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let mut request = post("/introspect", "token=opaque");
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer sk-master".parse().unwrap());
    let allowed = routes.clone().oneshot(request).await.unwrap();
    assert_eq!(allowed.status(), StatusCode::NO_CONTENT);
    let public = routes.oneshot(post("/token", "")).await.unwrap();
    assert_eq!(public.status(), StatusCode::ACCEPTED);
}
