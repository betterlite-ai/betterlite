use std::collections::BTreeMap;
use std::io;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderValue, Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::request_root_paths::Settings as RootPathSettings;
use betterlite_models::price_lookup::PriceLookup as _;
use futures_util::FutureExt as _;
use futures_util::stream::pending;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use tokio::sync::Notify;
use tokio::time::{Instant, timeout};
use tower::ServiceExt as _;

use crate::app::pass_through::routes::deps::PassThroughState;
use crate::app::pass_through::routes::saas_vgw::{saas_mount, saas_routes};
use crate::app::pass_through::{CONFIGURED_INTAKE, IntakeDone};
use crate::middleware::request_root_paths::RootPaths;
use crate::passthrough::route_registration::{
    PassThroughEndpoint, initialize_pass_through_endpoints,
};
use crate::routes::tests::{router, state_in};
use crate::server::listener::RequestScheme;
use crate::state::ServerState;

const MASTER_KEY: &str = "sk-saas-master";
const MASTER: &str = "general_settings:\n  master_key: sk-saas-master\n";
const TUNED: &str =
    "general_settings:\n  master_key: sk-saas-master\n  pass_through_request_timeout: 30\n";
const LISTED: &str = "GET, POST, PUT, DELETE, PATCH";
const TINYFISH_LISTED: &str = "GET, POST";
const PAST_INTAKE: Duration = CONFIGURED_INTAKE.saturating_add(Duration::from_secs(1));
const FAL_NO_KEY: &str =
    "FAL_AI_API_KEY is not set and no fal_ai pass-through deployment credentials are configured";
const TINYFISH_NO_KEY: &str = "TinyFish API key not found. Set the TINYFISH_API_KEY environment variable or add a deployment with use_in_pass_through: true.";
const VAULT_RUN: &str =
    r#"{"url": "https://example.com", "goal": "Read the account page.", "use_vault": true}"#;
const FAL_PRICED: &str = "fal_ai/fal-ai/flux/schnell";
const VLLM_BASE_MISSING: &str = "Provider vllm api base not found";
const CONFIGURED_TINYFISH: &str =
    r#"{"path": "/tinyfish", "target": "http://127.0.0.1:9/configured", "methods": ["POST"]}"#;

#[derive(Deserialize)]
struct TextDetail {
    detail: String,
}

#[derive(Deserialize)]
struct Failure {
    error: ErrorFields,
}

#[derive(Deserialize)]
struct ErrorFields {
    #[serde(rename = "type")]
    kind: String,
    param: String,
    code: String,
}

#[derive(Deserialize)]
struct Internal {
    error: InternalFields,
}

#[derive(Deserialize)]
struct InternalFields {
    message: String,
    #[serde(rename = "type")]
    kind: String,
}

struct Reply {
    status: StatusCode,
    allow: Option<String>,
    location: Option<String>,
    body: Vec<u8>,
}

fn server(
    yaml: &str,
    lookup: BTreeMap<String, String>,
    environment: BTreeMap<String, String>,
) -> Arc<ServerState> {
    let config = ConfigLoader { lookup }.load(yaml).unwrap();
    state_in(&config, environment)
}

fn plain() -> Arc<ServerState> {
    server(MASTER, BTreeMap::new(), BTreeMap::new())
}

fn app(state: &Arc<ServerState>) -> Router {
    router(Arc::clone(state), Router::new(), Router::new())
}

// the live registry the mounted routes read, changed after the mount as a config load or a secret write would
async fn set_secret(state: &ServerState, name: &str, value: &str) {
    let credentials = &state.shared.config_sync.pass_through.credentials;
    let live = credentials.read().unwrap().secrets.clone();
    live.environment
        .lock()
        .await
        .insert(name.to_owned(), value.to_owned());
}

async fn call(application: Router, request: Request<Body>) -> Reply {
    let response = application.oneshot(request).await.unwrap();
    let (parts, content) = response.into_parts();
    let text = |name: header::HeaderName| {
        parts
            .headers
            .get(name)
            .map(|value| value.to_str().unwrap().to_owned())
    };
    let allow = text(header::ALLOW);
    let location = text(header::LOCATION);
    let body = to_bytes(content, usize::MAX).await.unwrap();
    Reply {
        status: parts.status,
        allow,
        location,
        body: body.to_vec(),
    }
}

fn request(method: &str, path: &str) -> Request<Body> {
    let builder = Request::builder().method(method).uri(path);
    if method == "POST" {
        builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    }
}

fn keyed(method: &str, path: &str) -> Request<Body> {
    let mut authenticated = request(method, path);
    let bearer = HeaderValue::try_from(format!("Bearer {MASTER_KEY}")).unwrap();
    authenticated
        .headers_mut()
        .insert(header::AUTHORIZATION, bearer);
    authenticated
}

fn vault_run() -> Request<Body> {
    let mut built = keyed("POST", "/tinyfish/v1/automation/run");
    *built.body_mut() = Body::from(VAULT_RUN);
    built
}

fn detail(reply: &Reply) -> String {
    let parsed: TextDetail = serde_json::from_slice(&reply.body).unwrap();
    parsed.detail
}

#[rstest]
#[case::queue("/fal_ai/fal-ai/flux/schnell")]
#[case::poll("/fal_ai/fal-ai/flux/schnell/requests/req-1/status")]
#[case::root("/fal_ai/")]
#[tokio::test]
async fn fal_takes_the_five_methods(
    #[case] path: &str,
    #[values("GET", "POST", "PUT", "DELETE", "PATCH")] method: &str,
) {
    let reply = call(app(&plain()), keyed(method, path)).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(detail(&reply), FAL_NO_KEY);
}

// a key no header can carry stops the handler right after its key lookup, before anything is forwarded
#[rstest]
#[case::us("/assemblyai/v2/transcript")]
#[case::eu("/eu.assemblyai/v2/transcript")]
#[case::us_root("/assemblyai/")]
#[case::eu_root("/eu.assemblyai/")]
#[tokio::test]
async fn assemblyai_takes_the_five_methods(
    #[case] path: &str,
    #[values("GET", "POST", "PUT", "DELETE", "PATCH")] method: &str,
) {
    let state = plain();
    let application = app(&state);
    set_secret(&state, "ASSEMBLYAI_API_KEY", "line\nbreak").await;
    let reply = call(application, keyed(method, path)).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let parsed: Internal = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(parsed.error.kind, "internal_server_error");
    assert_eq!(parsed.error.message, "Internal server error");
}

#[rstest]
#[case::listing("/tinyfish/v1/runs", "/v1/runs")]
#[case::root("/tinyfish/", "/")]
#[tokio::test]
async fn tinyfish_takes_get_and_post(
    #[case] path: &str,
    #[case] endpoint: &str,
    #[values("GET", "POST")] method: &str,
) {
    let reply = call(app(&plain()), keyed(method, path)).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let expected =
        format!("{method} {endpoint} is not an allowed TinyFish Agent passthrough endpoint.");
    assert!(detail(&reply).starts_with(&expected));
}

#[tokio::test]
async fn tinyfish_post_reaches_the_key_lookup() {
    let reply = call(app(&plain()), keyed("POST", "/tinyfish/v1/automation/run")).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(detail(&reply), TINYFISH_NO_KEY);
}

#[rstest]
#[case::fal("/fal_ai/fal-ai/flux/schnell", LISTED)]
#[case::assemblyai("/assemblyai/v2/transcript", LISTED)]
#[case::eu_assemblyai("/eu.assemblyai/v2/transcript", LISTED)]
#[case::tinyfish("/tinyfish/v1/automation/run", TINYFISH_LISTED)]
#[case::fal_root("/fal_ai/", LISTED)]
#[case::tinyfish_root("/tinyfish/", TINYFISH_LISTED)]
#[tokio::test]
async fn unlisted_methods_are_refused_with_the_listed_methods(
    #[case] path: &str,
    #[case] allow: &str,
    #[values("TRACE", "OPTIONS")] method: &str,
) {
    let reply = call(app(&plain()), keyed(method, path)).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.allow.as_deref(), Some(allow));
    assert_eq!(detail(&reply), "Method Not Allowed");
}

#[rstest]
#[tokio::test]
async fn tinyfish_refuses_the_methods_fal_takes(
    #[values("/tinyfish/v1/automation/run", "/tinyfish/")] path: &str,
    #[values("PUT", "DELETE", "PATCH")] method: &str,
) {
    let state = plain();
    let application = app(&state);
    set_secret(&state, "TINYFISH_API_KEY", "sk-tinyfish").await;
    let reply = call(application, keyed(method, path)).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.allow.as_deref(), Some(TINYFISH_LISTED));
    assert_eq!(detail(&reply), "Method Not Allowed");
}

// axum would run the GET handler for HEAD and forward it with the provider's key
#[rstest]
#[case::fal("/fal_ai/fal-ai/flux/schnell", LISTED)]
#[case::assemblyai("/assemblyai/v2/transcript", LISTED)]
#[case::eu_assemblyai("/eu.assemblyai/v2/transcript", LISTED)]
#[case::tinyfish("/tinyfish/v1/runs/run-1", TINYFISH_LISTED)]
#[case::fal_root("/fal_ai/", LISTED)]
#[case::eu_root("/eu.assemblyai/", LISTED)]
#[case::tinyfish_root("/tinyfish/", TINYFISH_LISTED)]
#[tokio::test]
async fn head_is_refused_with_the_listed_methods(#[case] path: &str, #[case] allow: &str) {
    let state = plain();
    let application = app(&state);
    set_secret(&state, "FAL_AI_API_KEY", "sk-fal").await;
    set_secret(&state, "ASSEMBLYAI_API_KEY", "sk-assemblyai").await;
    set_secret(&state, "TINYFISH_API_KEY", "sk-tinyfish").await;
    let reply = call(application, keyed("HEAD", path)).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.allow.as_deref(), Some(allow));
}

#[rstest]
#[case::fal("GET", "/fal_ai/fal-ai/flux/schnell")]
#[case::fal_put("PUT", "/fal_ai/fal-ai/flux/schnell")]
#[case::assemblyai("POST", "/assemblyai/v2/transcript")]
#[case::eu_assemblyai("DELETE", "/eu.assemblyai/v2/transcript")]
#[case::tinyfish_get("GET", "/tinyfish/v1/automation/run")]
#[case::tinyfish_post("POST", "/tinyfish/v1/automation/run")]
#[case::fal_root("POST", "/fal_ai/")]
#[case::tinyfish_root("GET", "/tinyfish/")]
#[tokio::test]
async fn each_path_needs_a_key(#[case] method: &str, #[case] path: &str) {
    let reply = call(app(&plain()), request(method, path)).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    let parsed: Failure = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(parsed.error.kind, "auth_error");
    assert_eq!(parsed.error.param, "None");
    assert_eq!(parsed.error.code, "401");
}

#[rstest]
#[case::fal("/fal_ai/fal-ai/flux/schnell", MASTER)]
#[case::assemblyai("/assemblyai/v2/transcript", MASTER)]
#[case::eu_assemblyai("/eu.assemblyai/v2/transcript", MASTER)]
#[case::tinyfish("/tinyfish/v1/automation/run", MASTER)]
#[case::root("/tinyfish/", MASTER)]
#[case::public(
    "/tinyfish/v1/automation/run",
    "general_settings:\n  public_routes: [/tinyfish/v1/automation/run]\n"
)]
#[tokio::test(start_paused = true)]
async fn stalled_post_stops_at_intake(#[case] path: &str, #[case] yaml: &str) {
    let state = server(yaml, BTreeMap::new(), BTreeMap::new());
    let application = app(&state);
    let mut upload = keyed("POST", path);
    *upload.body_mut() = Body::from_stream(pending::<io::Result<Bytes>>());
    let started = Instant::now();
    let reply = timeout(PAST_INTAKE, call(application, upload))
        .await
        .unwrap();
    assert!(started.elapsed() >= CONFIGURED_INTAKE);
    assert_eq!(reply.status, StatusCode::REQUEST_TIMEOUT);
    let parsed: Internal = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(parsed.error.kind, "invalid_request_error");
    assert_eq!(parsed.error.message, "request timed out");
    // Every upstream call binds the shared pass-through runtime first.
    assert!(state.shared.pass_through_logging.get().is_none());
}

// the handler reports intake done once the body is read, before the key lookup that may wait on the environment
#[tokio::test]
async fn tinyfish_reports_intake_before_the_key_lookup() {
    let state = plain();
    let shared = PassThroughState::new(&state).unwrap();
    let service = state.cost_service.service.as_ref().unwrap();
    let mounted = saas_routes(Arc::new(saas_mount(&shared, service)));
    let done = Arc::new(Notify::new());
    let mut run = keyed("POST", "/tinyfish/v1/automation/run");
    run.extensions_mut().insert(IntakeDone(Arc::clone(&done)));
    let credentials = &state.shared.config_sync.pass_through.credentials;
    let live = credentials.read().unwrap().secrets.clone();
    let mut serving = pin!(mounted.oneshot(run));
    let held = live.environment.try_lock().unwrap();
    assert!(serving.as_mut().now_or_never().is_none());
    drop(held);
    assert!(done.notified().now_or_never().is_some());
    let response = serving.await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

// FastAPI refuses the method before the route's user_api_key_auth dependency runs
#[rstest]
#[case::fal_head("HEAD", "/fal_ai/fal-ai/flux/schnell", LISTED)]
#[case::assemblyai_trace("TRACE", "/assemblyai/v2/transcript", LISTED)]
#[case::eu_options("OPTIONS", "/eu.assemblyai/", LISTED)]
#[case::tinyfish_put("PUT", "/tinyfish/v1/automation/run", TINYFISH_LISTED)]
#[case::tinyfish_delete("DELETE", "/tinyfish/", TINYFISH_LISTED)]
#[case::tinyfish_head("HEAD", "/tinyfish/v1/runs", TINYFISH_LISTED)]
#[case::native_item("PATCH", "/tinyfish/v1/files/file-1", "GET")]
#[tokio::test]
async fn an_unlisted_method_is_refused_without_a_key(
    #[case] method: &str,
    #[case] path: &str,
    #[case] allow: &str,
) {
    let reply = call(app(&plain()), request(method, path)).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.allow.as_deref(), Some(allow));
}

#[tokio::test]
async fn a_keyed_tinyfish_put_is_refused_before_its_body_is_read() {
    let mut malformed = keyed("PUT", "/tinyfish/v1/automation/run");
    malformed.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    *malformed.body_mut() = Body::from(r#"{"url": "#);
    let reply = call(app(&plain()), malformed).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.allow.as_deref(), Some(TINYFISH_LISTED));
    assert_eq!(detail(&reply), "Method Not Allowed");
}

#[tokio::test]
async fn fal_prices_the_request_from_the_cost_service() {
    let state = plain();
    let application = app(&state);
    set_secret(&state, "FAL_AI_API_KEY", "sk-fal").await;
    let path = "/fal_ai/fal-ai/oracle-unpriced-model";
    let reply = call(application, keyed("POST", path)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        detail(&reply),
        "fal_ai/fal-ai/oracle-unpriced-model has no pricing entry for this request; only priced Fal requests can be submitted through /fal_ai"
    );
}

#[tokio::test]
async fn deps_read_the_pass_through_state() {
    let state = server(TUNED, BTreeMap::new(), BTreeMap::new());
    let shared = PassThroughState::new(&state).unwrap();
    let service = state.cost_service.service.as_ref().unwrap();
    let deps = saas_mount(&shared, service).deps().await.unwrap();
    assert_eq!(
        deps.passthrough_timeout,
        state.config.sections.passthrough_request_policies
    );
    assert_eq!(
        deps.passthrough_timeout.request_timeout.to_bits(),
        30.0_f64.to_bits()
    );
    let priced = deps.prices.raw_cost_map_entry(FAL_PRICED).unwrap();
    let expected = service.lookup.raw_cost_map_entry(FAL_PRICED).unwrap();
    assert!(!priced.is_empty());
    assert!(priced.keys().eq(expected.keys()));
}

// a reload rewrites the live map the key lookup reads, so the queue base and the key move together as os.getenv sees them
#[tokio::test]
async fn deps_follow_a_reload_of_the_live_environment() {
    let state = plain();
    let shared = PassThroughState::new(&state).unwrap();
    let service = state.cost_service.service.as_ref().unwrap();
    let saas = saas_mount(&shared, service);
    let unset = saas.deps().await.unwrap();
    assert!(unset.fal_queue_base.is_none());
    assert!(!unset.tinyfish_route.allow_authenticated_runs);
    set_secret(&state, "FAL_AI_QUEUE_API_BASE", "http://fal-first.example").await;
    set_secret(&state, "FAL_AI_API_KEY", "sk-fal-first").await;
    set_secret(&state, "TINYFISH_ALLOW_AUTHENTICATED_RUNS", " True ").await;
    let first = saas.deps().await.unwrap();
    assert_eq!(
        first.fal_queue_base.as_deref(),
        Some("http://fal-first.example")
    );
    assert!(first.tinyfish_route.allow_authenticated_runs);
    let first_key = first
        .credentials
        .provider_key("fal_ai", None)
        .await
        .unwrap();
    assert_eq!(first_key.unwrap().expose_secret(), "sk-fal-first");
    set_secret(&state, "FAL_AI_QUEUE_API_BASE", "http://fal-second.example").await;
    set_secret(&state, "FAL_AI_API_KEY", "sk-fal-second").await;
    set_secret(&state, "TINYFISH_ALLOW_AUTHENTICATED_RUNS", "1").await;
    let second = saas.deps().await.unwrap();
    assert_eq!(
        second.fal_queue_base.as_deref(),
        Some("http://fal-second.example")
    );
    assert!(!second.tinyfish_route.allow_authenticated_runs);
    let second_key = second
        .credentials
        .provider_key("fal_ai", None)
        .await
        .unwrap();
    assert_eq!(second_key.unwrap().expose_secret(), "sk-fal-second");
}

// a reload between building the deps and reading the key must not pair the new key with the old upstream
#[tokio::test]
async fn one_request_reads_one_copy_of_the_environment() {
    let state = plain();
    let shared = PassThroughState::new(&state).unwrap();
    let service = state.cost_service.service.as_ref().unwrap();
    let saas = saas_mount(&shared, service);
    set_secret(&state, "FAL_AI_QUEUE_API_BASE", "http://fal-first.example").await;
    set_secret(&state, "FAL_AI_API_KEY", "sk-fal-first").await;
    let deps = saas.deps().await.unwrap();
    set_secret(&state, "FAL_AI_QUEUE_API_BASE", "http://fal-second.example").await;
    set_secret(&state, "FAL_AI_API_KEY", "sk-fal-second").await;
    assert_eq!(
        deps.fal_queue_base.as_deref(),
        Some("http://fal-first.example")
    );
    let key = deps.credentials.provider_key("fal_ai", None).await.unwrap();
    assert_eq!(key.unwrap().expose_secret(), "sk-fal-first");
    let next = saas.deps().await.unwrap();
    let next_key = next.credentials.provider_key("fal_ai", None).await.unwrap();
    assert_eq!(next_key.unwrap().expose_secret(), "sk-fal-second");
}

// a queue base no URL parser accepts fails the target join, so the answer shows the route read the reloaded base
#[tokio::test]
async fn the_fal_route_reads_the_reloaded_queue_base() {
    let state = plain();
    let application = app(&state);
    let path = "/fal_ai/fal-ai/flux/schnell/requests/req-1/status";
    let before = call(application.clone(), keyed("GET", path)).await;
    assert_eq!(before.status, StatusCode::UNAUTHORIZED);
    set_secret(&state, "FAL_AI_API_KEY", "sk-fal").await;
    set_secret(&state, "FAL_AI_QUEUE_API_BASE", "not a url").await;
    let after = call(application, keyed("GET", path)).await;
    assert_eq!(after.status, StatusCode::INTERNAL_SERVER_ERROR);
    let parsed: Internal = serde_json::from_slice(&after.body).unwrap();
    assert_eq!(parsed.error.kind, "internal_server_error");
}

#[tokio::test]
async fn the_tinyfish_route_reads_the_reloaded_vault_switch() {
    let state = plain();
    let application = app(&state);
    let refused = call(application.clone(), vault_run()).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    set_secret(&state, "TINYFISH_ALLOW_AUTHENTICATED_RUNS", "true").await;
    let allowed = call(application, vault_run()).await;
    assert_eq!(allowed.status, StatusCode::UNAUTHORIZED);
    assert_eq!(detail(&allowed), TINYFISH_NO_KEY);
}

// Starlette's 405 names the first route whose path matched, and LiteLLM's native file and batch routes come first
#[rstest]
#[case::fal_files("HEAD", "/fal_ai/v1/files", "POST")]
#[case::fal_batches("TRACE", "/fal_ai/v1/batches", "POST")]
#[case::tinyfish_files("PUT", "/tinyfish/v1/files", "POST")]
#[case::tinyfish_file("HEAD", "/tinyfish/v1/files/file-1", "GET")]
#[case::tinyfish_cancel("PATCH", "/tinyfish/v1/batches/job/cancel", "GET")]
#[case::empty_item("HEAD", "/assemblyai/v1/files/", "GET")]
#[case::encoded_collection("HEAD", "/eu.assemblyai/v1%2Ffiles", "POST")]
#[case::not_native("HEAD", "/fal_ai/v1/models", LISTED)]
#[case::files_prefix("HEAD", "/fal_ai/v1/files-extra", LISTED)]
#[case::tinyfish_other("HEAD", "/tinyfish/v2/files", TINYFISH_LISTED)]
#[tokio::test]
async fn a_native_path_names_the_first_partial_match(
    #[case] method: &str,
    #[case] path: &str,
    #[case] allow: &str,
) {
    let reply = call(app(&plain()), keyed(method, path)).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.allow.as_deref(), Some(allow));
}

// Starlette redirects before any dependency runs, so no key is needed
#[rstest]
#[case::fal("/fal_ai", "/fal_ai/")]
#[case::assemblyai("/assemblyai?speech=1", "/assemblyai/?speech=1")]
#[case::eu_assemblyai("/eu.assemblyai", "/eu.assemblyai/")]
#[case::tinyfish("/tinyfish", "/tinyfish/")]
#[tokio::test]
async fn a_slashless_prefix_redirects_to_its_slash_form(
    #[case] path: &str,
    #[case] location: &str,
    #[values("GET", "POST", "PUT", "HEAD", "TRACE")] method: &str,
) {
    let reply = call(app(&plain()), request(method, path)).await;
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(reply.location.as_deref(), Some(location));
}

// Starlette quotes the target with its safe set, so a pipe in the query goes out as %7C
#[tokio::test]
async fn a_slash_redirect_quotes_the_query() {
    let reply = call(app(&plain()), request("GET", "/tinyfish?q=a|b")).await;
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(reply.location.as_deref(), Some("/tinyfish/?q=a%7Cb"));
}

#[tokio::test]
async fn a_slash_redirect_keeps_the_tls_scheme() {
    let mut secured = request("GET", "/tinyfish");
    secured
        .headers_mut()
        .insert(header::HOST, HeaderValue::from_static("proxy.example"));
    secured.extensions_mut().insert(RequestScheme::Https);
    let reply = call(app(&plain()), secured).await;
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        reply.location.as_deref(),
        Some("https://proxy.example/tinyfish/")
    );
}

#[tokio::test]
async fn a_slash_redirect_keeps_the_root_path() {
    let settings = RootPathSettings {
        server_root_path: String::new(),
        server_root_paths: vec!["/tenant".to_owned()],
    };
    let rooted = RootPaths::from_settings(&settings)
        .unwrap()
        .wrap(app(&plain()));
    let reply = call(rooted, request("GET", "/tenant/assemblyai?speech=1")).await;
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        reply.location.as_deref(),
        Some("/tenant/assemblyai/?speech=1")
    );
}

// Starlette tries every route, a configured endpoint at the slashless path included, before it redirects
#[tokio::test]
async fn a_configured_slashless_endpoint_answers_before_the_redirect() {
    let state = plain();
    let endpoint: PassThroughEndpoint = serde_json::from_str(CONFIGURED_TINYFISH).unwrap();
    let shared = &state.shared;
    initialize_pass_through_endpoints(
        &shared.config_sync.pass_through.routes,
        &[endpoint],
        None,
        &shared.secrets,
        &shared.environment,
    )
    .await
    .unwrap();
    let served = call(app(&state), keyed("POST", "/tinyfish")).await;
    assert_ne!(served.status, StatusCode::TEMPORARY_REDIRECT);
    assert_ne!(served.status, StatusCode::NOT_FOUND);
    assert!(served.location.is_none());
    let refused = call(app(&state), keyed("GET", "/tinyfish")).await;
    assert_eq!(refused.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(refused.allow.as_deref(), Some("POST"));
    let below = call(app(&state), request("GET", "/fal_ai")).await;
    assert_eq!(below.status, StatusCode::TEMPORARY_REDIRECT);
}

#[tokio::test]
async fn a_slash_redirect_names_the_request_host() {
    let mut redirected = request("GET", "/tinyfish");
    redirected
        .headers_mut()
        .insert(header::HOST, HeaderValue::from_static("proxy.example"));
    let reply = call(app(&plain()), redirected).await;
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        reply.location.as_deref(),
        Some("http://proxy.example/tinyfish/")
    );
}

// docs/deviations/B8609.yaml: axum matches the raw path, so an escaped prefix misses the mounted routes
#[tokio::test]
async fn an_escaped_prefix_misses_the_mounted_routes() {
    let reply = call(app(&plain()), keyed("GET", "/tiny%66ish/v1/runs")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(detail(&reply), "Not Found");
}

// These routes share one method check before key auth, but each has a different Allow header.
#[tokio::test]
async fn merges_beside_the_other_families() {
    let application = app(&plain());
    let tinyfish = call(
        application.clone(),
        request("PUT", "/tinyfish/v1/automation/run"),
    )
    .await;
    assert_eq!(tinyfish.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(tinyfish.allow.as_deref(), Some(TINYFISH_LISTED));
    assert_eq!(detail(&tinyfish), "Method Not Allowed");
    let identity = call(
        application.clone(),
        request("HEAD", "/v1/agents/identity/providers"),
    )
    .await;
    assert_eq!(identity.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(identity.allow.as_deref(), Some("GET"));
    let vllm = call(application.clone(), keyed("GET", "/vllm/v1/models")).await;
    assert_eq!(vllm.status, StatusCode::NOT_FOUND);
    assert_eq!(detail(&vllm), VLLM_BASE_MISSING);
    let vllm_head = call(application.clone(), keyed("HEAD", "/vllm/v1/models")).await;
    assert_eq!(vllm_head.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(vllm_head.allow.as_deref(), Some(LISTED));
    let config = call(application, keyed("GET", "/config/pass_through_endpoint")).await;
    assert_eq!(config.status, StatusCode::INTERNAL_SERVER_ERROR);
}

// LiteLLM runs its native file and batch routes here; docs/deviations/B8609.yaml says why these stay on the provider
#[rstest]
#[case::fal_files("/fal_ai/v1/files", StatusCode::UNAUTHORIZED, FAL_NO_KEY)]
#[case::fal_batch("/fal_ai/v1/batches/batch-1", StatusCode::UNAUTHORIZED, FAL_NO_KEY)]
#[case::tinyfish_files(
    "/tinyfish/v1/files",
    StatusCode::FORBIDDEN,
    "GET /v1/files is not an allowed TinyFish Agent passthrough endpoint."
)]
#[tokio::test]
async fn native_file_and_batch_paths_stay_on_the_provider(
    #[case] path: &str,
    #[case] status: StatusCode,
    #[case] answer: &str,
) {
    let reply = call(app(&plain()), keyed("GET", path)).await;
    assert_eq!(reply.status, status);
    assert!(detail(&reply).starts_with(answer));
}

#[rstest]
#[case::fal("/fal_aix/fal-ai/flux")]
#[case::tinyfish("/tinyfishy/v1/runs")]
#[case::assemblyai("/us.assemblyai/v2/transcript")]
#[case::eu_dot_is_literal("/euXassemblyai/v2/transcript")]
#[tokio::test]
async fn a_sibling_prefix_stays_unmatched(#[case] path: &str) {
    let reply = call(app(&plain()), keyed("GET", path)).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(detail(&reply), "Not Found");
    // no route matches, so the 404 comes before any key check
    let anonymous = call(app(&plain()), request("GET", path)).await;
    assert_eq!(anonymous.status, StatusCode::NOT_FOUND);
    assert_eq!(detail(&anonymous), "Not Found");
}
