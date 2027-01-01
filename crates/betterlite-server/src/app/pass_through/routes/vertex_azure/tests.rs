#![cfg(test)]

mod registration;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{MatchedPath, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{Next, from_fn};
use axum::response::Response;
use axum::routing::any;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_server_passthrough::passthrough_vertex_live::registration::LiveHttpPort as _;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::CredentialExecutor as _;
use betterlite_vertex::token_cache::key::CredentialKey;
use betterlite_vertex::token_cache::record::{CacheRecord, CredentialSnapshot};
use betterlite_vertex::token_cache::state::TokenState;
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use tokio::time::sleep;
use tower::ServiceExt as _;

use super::caller_keys::current_caller_key_names;
use super::live::{LiveHttpAdapter, live_deps};
use super::loader::RequestLoader;
use super::mount;
use super::vertex_deps::vertex_deps;
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::auth_context::testing::master_caller;
use crate::endpoints::passthrough_config_reads::db_read::PASS_THROUGH_FIELD;
use crate::passthrough::route_registration::{
    PassThroughEndpoint, initialize_pass_through_endpoints,
};
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::{router, state_for};
use crate::state::ServerState;
use crate::vertex_passthrough_routes::deps::{RelayError, VertexRelay, VertexRelayCall};
use crate::vertex_passthrough_routes::vertex_routes_router;

const UPGRADE: [(&str, &str); 2] = [
    ("connection", "keep-alive, Upgrade"),
    ("upgrade", "websocket"),
];

const MASTER_KEY_CONFIG: &str = "general_settings:\n  master_key: sk-b3629-master\n";

const CUSTOM_KEY_CONFIG: &str =
    "general_settings:\n  master_key: sk-b3629-master\n  litellm_key_header_name: x-custom-key\n";

const GATEWAY_KEY_CONFIG: &str = "general_settings:\n  master_key: sk-b3629-master\n  litellm_key_header_name: x-pass-gateway-key\n";

const GENERATE_PATH: &str = "/vertex_ai/v1/projects/b3629-project/locations/us-central1/publishers/google/models/gemini-2.0-flash:generateContent";

const GOOGLE_KEY: (&str, &str) = ("x-goog-api-key", "b3629-google-key");

const MASTER_BEARER: (&str, &str) = ("authorization", "Bearer sk-b3629-master");

const PROJECT: &str = "b3629-project";

const RELOADED_SETTINGS: &str = r#"{
    "litellm_key_header_name": "Authorization",
    "pass_through_endpoints": [
        {"path": "/first", "target": "http://127.0.0.1:9/first", "headers": {"litellm_user_api_key": "X-First-Key"}},
        {"path": "/second", "target": "http://127.0.0.1:9/second"}
    ]
}"#;

const MAPPED_AUTHORIZATION: &str = r#"{
    "pass_through_endpoints": [
        {"path": "/mapped", "target": "http://127.0.0.1:9/mapped", "headers": {"litellm_user_api_key": "Authorization"}}
    ]
}"#;

fn server_for(yaml: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap();
    state_for(&config)
}

fn configured(yaml: &str) -> PassThroughState {
    PassThroughState::new(&server_for(yaml)).unwrap()
}

fn bare(method: &str, path: &str, headers: &[(&str, &str)]) -> Request {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::empty()).unwrap()
}

async fn answered(app: &Router, request: Request) -> (StatusCode, String) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

// load_yaml skips resource lists, so the reload installs the endpoints separately
async fn reload_general(server: &ServerState, text: &str) {
    let mut settings: ConfigMap = serde_json::from_str(text).unwrap();
    let endpoints = settings.remove(PASS_THROUGH_FIELD);
    let sync = &server.shared.config_sync;
    let mut live = sync.live_config.lock().await;
    live.general_settings.load_yaml(settings);
    if let Some(listed) = endpoints {
        live.general_settings
            .insert(PASS_THROUGH_FIELD, listed)
            .unwrap();
    }
    sync.policy.publish(&live);
}

fn seeded_snapshot() -> CredentialSnapshot {
    CredentialSnapshot {
        token: Some(SecretString::from("ya29.b3629-seeded")),
        state: Some(TokenState::Fresh),
        expires_at: None,
        expired: None,
        valid: None,
        quota_project_id: None,
        project_id: Some(PROJECT.to_owned()),
    }
}

// stands in for a provider that answers after the 30 s deadline route_match gives admin writes
async fn slow_provider(_request: Request, _next: Next) -> &'static str {
    sleep(Duration::from_secs(40)).await;
    "answered after 40 s"
}

async fn matched_route(matched: MatchedPath, Path(endpoint): Path<String>) -> String {
    format!("{} {endpoint}", matched.as_str())
}

async fn forwarded(State(adapter): State<Arc<LiveHttpAdapter>>, request: Request) -> Response {
    adapter.forward(request).await
}

async fn fallback_marker() -> &'static str {
    "fallback"
}

// stands in for the pass-through relay and keeps the forwarded headers and the raw request headers it was handed
#[derive(Default)]
struct RecordingRelay {
    calls: Mutex<Vec<(HeaderMap, HeaderMap)>>,
}

#[async_trait]
impl VertexRelay for RecordingRelay {
    async fn relay(&self, call: VertexRelayCall<'_>) -> Result<Response, RelayError> {
        let raw = call.request.headers().clone();
        self.calls.lock().unwrap().push((call.custom_headers, raw));
        Ok(Response::default())
    }
}

// with no auth layer the Live handler refuses for the key it reads, which only the upgrade arm asks for
#[tokio::test]
async fn registration_a_live_upgrade_reaches_the_live_route() {
    let app = mount(Router::new(), &configured(MASTER_KEY_CONFIG));
    let (status, body) = answered(&app, bare("GET", "/vertex_ai/live", &UPGRADE)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("the request was not authenticated"), "{body}");
}

// with no auth layer the aiplatform handler refuses for its missing AuthContext, which only that handler extracts
#[rstest]
#[case::plain_get("GET", &[])]
#[case::plain_post("POST", &[])]
#[case::upgrade_post("POST", &UPGRADE)]
#[case::upgrade_without_connection("GET", &[("upgrade", "websocket")])]
#[tokio::test]
async fn registration_a_plain_live_request_reaches_the_aiplatform_route(
    #[case] method: &str,
    #[case] headers: &[(&str, &str)],
) {
    let app = mount(Router::new(), &configured(MASTER_KEY_CONFIG));
    assert_live_forward(&app, method, headers).await;
}

async fn assert_live_forward(app: &Router, method: &str, headers: &[(&str, &str)]) {
    let live = answered(app, bare(method, "/vertex_ai/live", headers)).await;
    let catch_all = answered(app, bare(method, "/vertex_ai/other", headers)).await;
    assert_eq!(live.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(live.1.contains("AuthContext"), "{}", live.1);
    assert_eq!(live, catch_all);
}

// with a caller the routes get past their Path extractor, which refuses a second endpoint parameter, on every way in
#[rstest]
#[case::live_forward("/vertex_ai/live")]
#[case::alias("/vertex-ai/live")]
#[case::discovery("/vertex_ai/discovery/v1/live")]
#[tokio::test]
async fn registration_each_vertex_entry_hands_the_routes_one_endpoint_parameter(
    #[case] path: &str,
) {
    let app = mount(Router::new(), &configured(MASTER_KEY_CONFIG));
    let mut request = bare("GET", path, &[]);
    request.extensions_mut().insert(master_caller());
    let (status, body) = answered(&app, request).await;
    assert!(!body.contains("path argument"), "{status} {body}");
    assert!(!body.contains("AuthContext"), "{status} {body}");
}

// the hyphen alias reaches the same aiplatform handler as the underscore path
#[tokio::test]
async fn registration_the_hyphen_alias_reaches_the_aiplatform_route() {
    let app = mount(Router::new(), &configured(MASTER_KEY_CONFIG));
    let alias = answered(&app, bare("GET", "/vertex-ai/other", &[])).await;
    let underscore = answered(&app, bare("GET", "/vertex_ai/other", &[])).await;
    assert_eq!(alias.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(alias, underscore);
}

// route_match sees each Vertex route's own pattern, so it sets no 30 s deadline over the provider call
#[rstest]
#[case::aiplatform(
    "/vertex_ai/v1/projects/p/locations/l/publishers/google/models/m:generateContent"
)]
#[case::alias("/vertex-ai/v1/projects/p/locations/l/publishers/google/models/m:generateContent")]
#[case::discovery(
    "/vertex_ai/discovery/v1/projects/p/locations/global/collections/c/engines/e:search"
)]
#[case::live_forward("/vertex_ai/live")]
#[tokio::test(start_paused = true)]
async fn registration_a_vertex_call_outlasts_the_auth_deadline(#[case] path: &str) {
    let server = server_for(MASTER_KEY_CONFIG);
    let ps = PassThroughState::new(&server).unwrap();
    let routes = mount(Router::new(), &ps).route_layer(from_fn(slow_provider));
    let app = with_key_auth(routes, &server);
    let (status, body) = answered(&app, bare("POST", path, &[MASTER_BEARER])).await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::OK, "answered after 40 s")
    );
}

// the Vertex routes take only a non-empty tail, so a pass-through endpoint configured at a bare prefix answers there
#[rstest]
#[case::underscore("/vertex_ai")]
#[case::alias("/vertex-ai")]
#[tokio::test]
async fn registration_a_bare_vertex_prefix_reaches_its_configured_endpoint(#[case] path: &str) {
    let server = server_for(MASTER_KEY_CONFIG);
    let endpoint: PassThroughEndpoint = serde_json::from_str(&format!(
        r#"{{"path": "{path}", "target": "http://127.0.0.1:9/bare", "methods": ["POST"]}}"#
    ))
    .unwrap();
    let shared = &server.shared;
    initialize_pass_through_endpoints(
        &shared.config_sync.pass_through.routes,
        &[endpoint],
        None,
        &shared.secrets,
        &shared.environment,
    )
    .await
    .unwrap();
    let app = router(server, Router::new(), Router::new());
    let (status, _body) = answered(&app, bare("GET", path, &[MASTER_BEARER])).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

// no Vertex route matches a bare prefix, so the router's fallback, where the configured endpoints sit, gets it
#[rstest]
#[case::underscore("/vertex_ai")]
#[case::alias("/vertex-ai")]
#[tokio::test]
async fn registration_a_bare_vertex_prefix_falls_through_the_vertex_routes(#[case] path: &str) {
    let app = mount(Router::new(), &configured(MASTER_KEY_CONFIG)).fallback(fallback_marker);
    let (status, body) = answered(&app, bare("POST", path, &[])).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "fallback"));
}

// the static Live route already matched, so the forward clears that match and the Vertex router sets its own
#[tokio::test]
async fn registration_the_live_forward_hands_the_vertex_router_a_fresh_match() {
    let vertex = Router::new().route("/vertex_ai/{*endpoint}", any(matched_route));
    let app = Router::new()
        .route("/vertex_ai/live", any(forwarded))
        .with_state(Arc::new(LiveHttpAdapter { vertex }));
    let (status, body) = answered(&app, bare("POST", "/vertex_ai/live", &[])).await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::OK, "/vertex_ai/{*endpoint} live")
    );
}

// both key checks read the startup header; after them every caller key name the startup and current settings give leaves by name and the Google key goes on
#[rstest]
#[case::custom_key(
    CUSTOM_KEY_CONFIG,
    r#"{"litellm_key_header_name": "x-custom-key"}"#,
    &[("x-custom-key", "Bearer sk-b3629-master"), GOOGLE_KEY],
    &["x-custom-key"]
)]
#[case::reloaded_names(
    GATEWAY_KEY_CONFIG,
    RELOADED_SETTINGS,
    &[
        ("x-pass-gateway-key", "Bearer sk-b3629-master"),
        ("x-litellm-api-key", "sk-b3629-litellm-header"),
        ("authorization", "Bearer sk-b3629-bearer"),
        ("x-first-key", "sk-b3629-mapped-\u{e9}"),
        GOOGLE_KEY,
    ],
    &["x-pass-gateway-key", "gateway-key", "authorization", "x-first-key"]
)]
#[tokio::test]
async fn registration_the_caller_key_headers_stay_home_after_both_key_checks(
    #[case] config: &str,
    #[case] reloaded: &str,
    #[case] headers: &[(&str, &str)],
    #[case] dropped: &[&str],
) {
    assert_caller_headers(config, reloaded, headers, dropped).await;
}

async fn assert_caller_headers(
    config: &str,
    reloaded: &str,
    headers: &[(&str, &str)],
    dropped: &[&str],
) {
    let server = server_for(config);
    reload_general(&server, reloaded).await;
    let ps = PassThroughState::new(&server).unwrap();
    let recording = Arc::new(RecordingRelay::default());
    let routes = vertex_routes_router(vertex_deps(&ps, Arc::<RecordingRelay>::clone(&recording)));
    let app = with_key_auth(routes, &server);
    let (status, body) = answered(&app, bare("POST", GENERATE_PATH, headers)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let calls = recording.calls.lock().unwrap();
    let (sent, raw) = calls.first().unwrap();
    let leaked: Vec<&str> = dropped
        .iter()
        .copied()
        .filter(|name| sent.contains_key(*name) || raw.contains_key(*name))
        .collect();
    assert!(leaked.is_empty(), "{leaked:?}");
    let google = HeaderValue::from_static(GOOGLE_KEY.1);
    assert_eq!(sent.get(GOOGLE_KEY.0), Some(&google));
}

// a mapped caller header is no Google credential, so with no other one the route answers 401 and calls nothing upstream
#[tokio::test]
async fn registration_a_mapped_caller_header_is_no_upstream_credential() {
    let server = server_for(MASTER_KEY_CONFIG);
    reload_general(&server, MAPPED_AUTHORIZATION).await;
    let ps = PassThroughState::new(&server).unwrap();
    let recording = Arc::new(RecordingRelay::default());
    let routes = vertex_routes_router(vertex_deps(&ps, Arc::<RecordingRelay>::clone(&recording)));
    let app = with_key_auth(routes, &server);
    let headers = [
        ("x-litellm-api-key", "sk-b3629-master"),
        ("authorization", "Bearer sk-b3629-mapped"),
    ];
    let (status, body) = answered(&app, bare("POST", GENERATE_PATH, &headers)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(recording.calls.lock().unwrap().is_empty());
}

// LiteLLM's isinstance checks skip a name, an entry or a headers map of another type and keep the valid mappings
#[rstest]
#[case::name_not_text(r#"{"litellm_key_header_name": 5}"#, &[])]
#[case::endpoints_null(r#"{"pass_through_endpoints": null}"#, &[])]
#[case::endpoints_not_a_list(r#"{"pass_through_endpoints": "not a list"}"#, &[])]
#[case::mixed_list(
    r#"{"pass_through_endpoints": [
        {"path": "/a", "target": "http://127.0.0.1:9/a", "headers": {"litellm_user_api_key": 5}},
        "not an endpoint",
        {"path": "/b", "target": "http://127.0.0.1:9/b", "headers": "not a map"},
        {"path": "/c", "target": "http://127.0.0.1:9/c", "headers": {"litellm_user_api_key": "X-Kept-Key"}}
    ]}"#,
    &["x-kept-key"]
)]
#[tokio::test]
async fn registration_a_stored_value_of_another_type_names_no_caller_key(
    #[case] reloaded: &str,
    #[case] expected: &[&str],
) {
    let server = server_for(MASTER_KEY_CONFIG);
    reload_general(&server, reloaded).await;
    assert_eq!(current_caller_key_names(&server), expected);
}

// LiteLLM's Live route reads the module-level VertexBase, so a token in startup's cache is used and nothing loads; the offline loader would fail
#[tokio::test]
async fn registration_the_live_route_reuses_a_token_in_the_startup_cache() {
    let ps = configured(MASTER_KEY_CONFIG);
    ps.registries.vertex_tokens.store_record(
        CredentialKey::new(None, Some(PROJECT)),
        CacheRecord::Paired {
            credential: Arc::new(seeded_snapshot()),
            project: Some(PROJECT.to_owned()),
        },
    );
    let live = live_deps(&ps);
    let access = live
        .tokens
        .get_access_token_async(None, Some(PROJECT))
        .await
        .unwrap();
    assert_eq!(access.token.expose_secret(), "ya29.b3629-seeded");
    assert_eq!(access.project, PROJECT);
    assert!(Arc::ptr_eq(&live.tokens, &ps.ports.live.tokens));
}

// the Live route and the HTTP routes read one credential router and one cost map
#[tokio::test]
async fn registration_live_and_http_share_the_credential_router_and_cost_map() {
    let ps = configured(MASTER_KEY_CONFIG);
    let live = live_deps(&ps);
    let routes = vertex_deps(&ps, Arc::new(RecordingRelay::default()));
    assert!(Arc::ptr_eq(&routes.resolution.model_cost, &ps.model_cost));
    assert!(Arc::ptr_eq(&live.credentials, &ps.ports.credentials.router));
    assert!(Arc::ptr_eq(&live.credentials, &ps.registries.credentials));
    assert!(Arc::ptr_eq(&live.model_cost, &ps.model_cost));
    assert!(live.models.is_some());
    let master = routes
        .auth
        .master_key
        .as_ref()
        .map(ExposeSecret::expose_secret);
    assert_eq!(master, Some("sk-b3629-master"));
}

// each load runs the SDK loader the config gives, so a credentials file that is not there fails the load
#[tokio::test]
async fn registration_the_request_loader_loads_through_the_configured_sdk() {
    let loader = RequestLoader {
        server: server_for(MASTER_KEY_CONFIG),
    };
    let missing =
        ConfiguredCredentials::Text(SecretString::from("/b3629/missing-credentials.json"));
    let outcome = loader.load(Some(&missing), Some(PROJECT)).await;
    assert!(matches!(outcome, Err(CredentialCacheError::Load(_))));
}

// the per-call cache holds only the token it just loaded, so the loader has no refresh to run
#[tokio::test]
async fn registration_the_request_loader_refuses_a_refresh() {
    let loader = RequestLoader {
        server: server_for(MASTER_KEY_CONFIG),
    };
    let refreshed = loader.refresh(&seeded_snapshot()).await;
    assert!(matches!(
        refreshed,
        Err(CredentialCacheError::MissingCredentials)
    ));
}
