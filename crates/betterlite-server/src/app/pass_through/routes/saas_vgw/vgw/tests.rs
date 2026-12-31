#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use futures_util::future::join;
use rcgen::generate_simple_self_signed;
use rstest::rstest;
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::PassThroughState;
use super::adapters::LiveModelNames;
use super::route_deps;
use crate::api::proxy_endpoint_support::ModelNameCatalog as _;
use crate::routes::tests::{router, state_in};
use crate::state::ServerState;

const MASTER_KEY: &str = "sk-vgw-master";
const MASTER: &str = "general_settings:\n  master_key: sk-vgw-master\n";
const ROUTED: &str = "general_settings:\n  master_key: sk-vgw-master\nmodel_list:\n  - model_name: vgw-gigachat\n    litellm_params:\n      model: gigachat/GigaChat-2\n      api_base: http://127.0.0.1:9\n";
const VLLM_BASE_MISSING: &str = "Provider vllm api base not found";
const MODEL_REQUIRED: &str = "Model is required in request body";
const NO_CREDENTIALS: &str =
    "GigaChat credentials are not set: fill in GIGACHAT_CREDENTIALS or GIGACHAT_API_KEY";

#[derive(Deserialize)]
struct TextDetail {
    detail: String,
}

#[derive(Deserialize)]
struct ErrorDetail {
    detail: ErrorText,
}

#[derive(Deserialize)]
struct ErrorText {
    error: String,
}

#[derive(Deserialize)]
struct Envelope {
    error: EnvelopeBody,
}

#[derive(Deserialize)]
struct EnvelopeBody {
    message: String,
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
struct Validation {
    detail: Vec<FieldError>,
}

#[derive(Deserialize)]
struct FieldError {
    loc: [String; 2],
}

// what each handler answers when its provider is not configured, which the fallback's {"detail": "Not Found"} never is
enum Answer {
    Detail(&'static str),
    Error(&'static str),
    AnyError,
}

struct Reply {
    status: StatusCode,
    allow: Option<String>,
    body: Vec<u8>,
}

fn server(yaml: &str, environment: BTreeMap<String, String>) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap();
    state_in(&config, environment)
}

fn booted() -> Router {
    router(
        server(MASTER, BTreeMap::new()),
        Router::new(),
        Router::new(),
    )
}

async fn call(app: Router, request: Request<Body>) -> Reply {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let allow = response
        .headers()
        .get(header::ALLOW)
        .map(|value| value.to_str().unwrap().to_owned());
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        allow,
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

#[rstest]
#[case::vllm(
    "/vllm/v1/models",
    StatusCode::NOT_FOUND,
    Answer::Detail(VLLM_BASE_MISSING)
)]
#[case::vllm_root("/vllm/", StatusCode::NOT_FOUND, Answer::Detail(VLLM_BASE_MISSING))]
#[case::gigachat(
    "/gigachat/chat/completions",
    StatusCode::BAD_REQUEST,
    Answer::Error(MODEL_REQUIRED)
)]
#[case::gigachat_embeddings(
    "/gigachat/embeddings",
    StatusCode::BAD_REQUEST,
    Answer::Error(MODEL_REQUIRED)
)]
#[case::gigachat_root(
    "/gigachat/",
    StatusCode::INTERNAL_SERVER_ERROR,
    Answer::Error(NO_CREDENTIALS)
)]
#[case::watsonx(
    "/watsonx/ml/v1/text/generation",
    StatusCode::INTERNAL_SERVER_ERROR,
    Answer::AnyError
)]
#[case::watsonx_root("/watsonx/", StatusCode::INTERNAL_SERVER_ERROR, Answer::AnyError)]
#[tokio::test]
async fn registration_each_path_reaches_its_handler_with_the_five_methods(
    #[case] path: &str,
    #[case] status: StatusCode,
    #[case] answer: Answer,
    #[values("GET", "POST", "PUT", "DELETE", "PATCH")] method: &str,
) {
    let app = booted();
    let reply = call(app, keyed(method, path)).await;
    assert_eq!(reply.status, status);
    match answer {
        Answer::Detail(text) => {
            let parsed: TextDetail = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(parsed.detail, text);
        }
        Answer::Error(text) => {
            let parsed: ErrorDetail = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(parsed.detail.error, text);
        }
        Answer::AnyError => {
            let parsed: ErrorDetail = serde_json::from_slice(&reply.body).unwrap();
            assert!(!parsed.detail.error.is_empty());
        }
    }
}

#[rstest]
#[case::vllm("/vllm/v1/models")]
#[case::vllm_root("/vllm/")]
#[case::gigachat("/gigachat/chat/completions")]
#[case::gigachat_root("/gigachat/")]
#[case::watsonx("/watsonx/ml/v1/text/generation")]
#[case::watsonx_root("/watsonx/")]
#[tokio::test]
async fn registration_head_is_refused_with_the_listed_methods(#[case] path: &str) {
    let app = booted();
    let anonymous = call(app.clone(), request("HEAD", path)).await;
    assert_eq!(anonymous.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        anonymous.allow.as_deref(),
        Some("GET, POST, PUT, DELETE, PATCH")
    );
    let authenticated = call(app, keyed("HEAD", path)).await;
    assert_eq!(authenticated.status, anonymous.status);
    assert_eq!(authenticated.allow, anonymous.allow);
}

#[rstest]
#[case::vllm("/vllm/v1/models")]
#[case::gigachat("/gigachat/chat/completions")]
#[case::watsonx("/watsonx/ml/v1/text/generation")]
#[tokio::test]
async fn registration_an_unlisted_method_is_refused(
    #[case] path: &str,
    #[values("TRACE", "OPTIONS")] method: &str,
) {
    let app = booted();
    let reply = call(app, request(method, path)).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        reply.allow.as_deref(),
        Some("GET, POST, PUT, DELETE, PATCH")
    );
    let parsed: TextDetail = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(parsed.detail, "Method Not Allowed");
}

#[rstest]
#[case::vllm("/vllm/v1/models")]
#[case::gigachat("/gigachat/chat/completions")]
#[case::watsonx("/watsonx/ml/v1/text/generation")]
#[case::batch_list("/vllm/v1/batches?limit=101")]
#[case::file_list("/gigachat/v1/files?limit=bad")]
#[case::batch_item("/watsonx/v1/batches/job/cancel")]
#[case::encoded_cancel("/vllm/v1/batches/job%2Fcancel")]
#[case::encoded_collection("/gigachat/v1%2Ffiles")]
#[tokio::test]
async fn registration_each_path_needs_a_key(
    #[case] path: &str,
    #[values("GET", "POST", "PUT", "DELETE", "PATCH")] method: &str,
) {
    let app = booted();
    let reply = call(app, request(method, path)).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    let parsed: Failure = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(parsed.error.kind, "auth_error");
    assert_eq!(parsed.error.param, "None");
    assert_eq!(parsed.error.code, "401");
}

#[rstest]
#[case::list("GET", "v1/batches?limit=101", "limit")]
#[case::create("POST", "v1/batches", "input_file_id")]
#[case::encoded_list("GET", "v1%2F%62atches?limit=101", "limit")]
#[tokio::test]
async fn registration_native_batch_validation(
    #[case] method: &str,
    #[case] endpoint: &str,
    #[case] field: &str,
    #[values("vllm", "gigachat", "watsonx")] provider: &str,
) {
    let app = booted();
    let path = format!("/{provider}/{endpoint}");
    let reply = call(app, keyed(method, &path)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let parsed: Failure = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(parsed.error.param, field);
    assert_eq!(parsed.error.kind, "invalid_request_error");
    assert_eq!(parsed.error.code, "400");
}

#[rstest]
#[case::list("GET", "files?limit=bad", ["query", "limit"])]
#[case::upload("POST", "files", ["body", "file"])]
#[case::retrieve("GET", "files/folder/id?limit=bad", ["query", "limit"])]
#[case::encoded_list("GET", "%66iles?limit=bad", ["query", "limit"])]
#[case::encoded_retrieve("GET", "files/folder%2Fid?limit=bad", ["query", "limit"])]
#[tokio::test]
async fn registration_native_file_validation(
    #[case] method: &str,
    #[case] endpoint: &str,
    #[case] field: [&str; 2],
    #[values("vllm", "gigachat", "watsonx")] provider: &str,
) {
    let app = booted();
    let path = format!("/{provider}/v1/{endpoint}");
    let reply = call(app, keyed(method, &path)).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let parsed: Validation = serde_json::from_slice(&reply.body).unwrap();
    assert!(parsed.detail.iter().any(|issue| issue.loc == field));
}

#[rstest]
#[case::batch("GET", "batches/group/job")]
#[case::cancel("POST", "batches/group/job/cancel")]
#[case::delete("DELETE", "files/folder/id")]
#[case::encoded_batch("GET", "%62atches/job")]
#[case::encoded_cancel("POST", "batches/job%2Fcancel")]
#[case::encoded_delete("DELETE", "files/folder%2Fid")]
#[tokio::test]
async fn registration_native_items_keep_the_provider(
    #[case] method: &str,
    #[case] endpoint: &str,
    #[values("vllm", "gigachat", "watsonx")] provider: &str,
) {
    let app = booted();
    let path = format!("/{provider}/v1/{endpoint}");
    let reply = call(app, keyed(method, &path)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let parsed: Envelope = serde_json::from_slice(&reply.body).unwrap();
    assert!(parsed.error.message.contains(provider));
}

// escaping the 2,000 colons again would push this 62,029-byte URI past http's 65,534-byte limit
#[tokio::test]
async fn registration_a_long_escaped_cancel_stays_native() {
    let colons = ":".repeat(2_000);
    let query = "a".repeat(60_000);
    let path = format!("/vllm/v1/batches/{colons}%2Fcancel?x={query}");
    let reply = call(booted(), keyed("POST", &path)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let parsed: Envelope = serde_json::from_slice(&reply.body).unwrap();
    assert!(parsed.error.message.contains("vllm"));
}

#[tokio::test]
async fn registration_native_file_content_keeps_the_whole_id() {
    let app = booted();
    let mut download = keyed("GET", "/vllm/v1/files/s3://bucket/id/content");
    download.extensions_mut().insert(TaskTracker::new());
    let reply = call(app, download).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let parsed: Envelope = serde_json::from_slice(&reply.body).unwrap();
    assert!(parsed.error.message.contains("cloud storage"));
}

#[rstest]
#[case::update_batches("PUT", "batches")]
#[case::patch_files("PATCH", "files")]
#[case::delete_files("DELETE", "files")]
#[case::update_file("POST", "files/f")]
#[case::patch_file("PATCH", "files/f")]
#[case::delete_batch("DELETE", "batches/job")]
#[case::post_batch("POST", "batches/job")]
#[case::not_cancel("POST", "batches/cancel")]
#[case::cancel_suffix("POST", "batches/job/cancelled")]
#[case::file_prefix("GET", "files-extra/id")]
#[case::nested_files("GET", "other/v1/files/id")]
#[case::double_encoded_cancel("POST", "batches/job%252Fcancel")]
#[case::encoded_collection_update("PUT", "%62atches")]
#[case::empty_file_update("PUT", "files/")]
#[case::empty_batch_delete("DELETE", "batches/")]
#[case::encoded_collection_create("POST", "%62atches")]
#[tokio::test]
async fn registration_other_operations_still_pass_through(
    #[case] method: &str,
    #[case] endpoint: &str,
) {
    let app = booted();
    let path = format!("/vllm/v1/{endpoint}");
    let reply = call(app, keyed(method, &path)).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    let parsed: TextDetail = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(parsed.detail, VLLM_BASE_MISSING);
}

// the native router has no route for an empty id, so it answers what native /v1/files/ answers, never the provider
#[rstest]
#[case::file("GET", "files/")]
#[case::delete_file("DELETE", "files/")]
#[case::batch("GET", "batches/")]
#[tokio::test]
async fn registration_empty_ids_stay_on_the_native_router(
    #[case] method: &str,
    #[case] endpoint: &str,
    #[values("vllm", "gigachat", "watsonx")] provider: &str,
) {
    let app = booted();
    let path = format!("/{provider}/v1/{endpoint}");
    let reply = call(app, keyed(method, &path)).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    let parsed: TextDetail = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(parsed.detail, "Not Found");
}

#[rstest]
#[case::batch("/vllm/v1/batches", "POST")]
#[case::files("/gigachat/v1/files", "POST")]
#[case::file("/watsonx/v1/files/id", "GET")]
#[case::cancel("/vllm/v1/batches/job/cancel", "GET")]
#[case::empty_file_id("/vllm/v1/files/", "GET")]
#[case::empty_batch_id("/gigachat/v1/batches/", "GET")]
#[case::encoded_collection("/watsonx/v1%2Fbatches", "POST")]
#[case::encoded_item("/vllm/v1/%66iles/id", "GET")]
#[case::encoded_cancel("/vllm/v1/batches/job%2Fcancel", "GET")]
#[tokio::test]
async fn registration_method_mismatch_uses_first_matching_route(
    #[case] path: &str,
    #[case] allow: &str,
    #[values("HEAD", "TRACE")] method: &str,
) {
    let app = booted();
    let reply = call(app, request(method, path)).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.allow.as_deref(), Some(allow));
}

#[tokio::test]
async fn registration_head_guard_leaves_native_routes_alone() {
    let reply = call(booted(), keyed("HEAD", "/v1/batches?limit=101")).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
}

// one merge beside the other families: the config routes and the configured fallback still answer in the same app
#[tokio::test]
async fn registration_merges_beside_the_other_families() {
    let app = booted();
    let config = call(app.clone(), keyed("GET", "/config/pass_through_endpoint")).await;
    assert_eq!(config.status, StatusCode::INTERNAL_SERVER_ERROR);
    let sibling = call(app.clone(), keyed("GET", "/vllmx/v1/models")).await;
    assert_eq!(sibling.status, StatusCode::NOT_FOUND);
    let missing: TextDetail = serde_json::from_slice(&sibling.body).unwrap();
    assert_eq!(missing.detail, "Not Found");
    let vllm = call(app, keyed("GET", "/vllm/v1/models")).await;
    let answered: TextDetail = serde_json::from_slice(&vllm.body).unwrap();
    assert_eq!(answered.detail, VLLM_BASE_MISSING);
}

#[tokio::test]
async fn registration_model_names_follow_the_installed_router() {
    let state = server(ROUTED, BTreeMap::new());
    let names = LiveModelNames {
        views: Arc::clone(&state.shared.router_views),
    };
    assert_eq!(names.model_names().unwrap(), Vec::<String>::new());
    let installed = state.shared.router_views.handle.install_from_config(
        &state.config,
        false,
        RouterConstruction::default(),
    );
    assert!(installed.unwrap());
    assert_eq!(
        names.model_names().unwrap(),
        vec!["vgw-gigachat".to_owned()]
    );
}

// the router model reaches the pipeline, the closed port fails the call, and the route answers the handled exception
#[tokio::test]
async fn registration_a_router_model_failure_answers_the_handled_exception() {
    let environment = BTreeMap::from([(
        "GIGACHAT_ACCESS_TOKEN".to_owned(),
        "vgw-gigachat-token".to_owned(),
    )]);
    let state = server(ROUTED, environment);
    let installed = state.shared.router_views.handle.install_from_config(
        &state.config,
        false,
        RouterConstruction::default(),
    );
    assert!(installed.unwrap());
    let request = Request::post("/gigachat/chat/completions")
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"model": "vgw-gigachat", "messages": [{"role": "user", "content": "Say hello."}]}"#,
        ))
        .unwrap();
    let app = router(state, Router::new(), Router::new());
    let reply = call(app, request).await;
    assert!(reply.status.is_server_error() || reply.status.is_client_error());
    let parsed: Envelope = serde_json::from_slice(&reply.body).unwrap();
    assert!(!parsed.error.message.is_empty());
}

#[tokio::test]
async fn registration_watsonx_uses_the_mounted_environment() {
    let base = "https://watsonx.example";
    let environment = BTreeMap::from([("WATSONX_URL".to_owned(), base.to_owned())]);
    let state = server(MASTER, environment);
    let shared = PassThroughState::new(&state).unwrap();
    let deps = route_deps(&shared).unwrap();
    deps.credentials.secrets.environment.lock().await.insert(
        "WATSONX_API_BASE".to_owned(),
        "https://changed.example".to_owned(),
    );
    assert_eq!(deps.watsonx.environment.api_base(), Some(base));
}

async fn untrusted_handshake(listener: TcpListener) {
    let address = listener.local_addr().unwrap();
    let identity = generate_simple_self_signed(vec![address.ip().to_string()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![identity.cert.der().clone()], PrivateKeyDer::Pkcs8(key))
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let (socket, _) = listener.accept().await.unwrap();
    acceptor.accept(socket).await.unwrap_err();
}

#[tokio::test]
async fn registration_gigachat_rejects_an_untrusted_token_server() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = server(MASTER, BTreeMap::new());
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let credentials = &state.shared.config_sync.pass_through.credentials;
    let live = credentials.read().unwrap().secrets.clone();
    live.environment.lock().await.extend([
        ("GIGACHAT_CREDENTIALS".to_owned(), "fixture".to_owned()),
        (
            "GIGACHAT_AUTH_URL".to_owned(),
            format!("https://{address}/oauth"),
        ),
        (
            "GIGACHAT_API_BASE".to_owned(),
            format!("https://{address}/api"),
        ),
    ]);
    let oauth = call(app, keyed("GET", "/gigachat/models"));
    let exchange = join(untrusted_handshake(listener), oauth);
    let ((), reply) = timeout(Duration::from_secs(10), exchange).await.unwrap();
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let parsed: ErrorDetail = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(
        parsed.detail.error,
        "the GigaChat OAuth request did not complete"
    );
}
