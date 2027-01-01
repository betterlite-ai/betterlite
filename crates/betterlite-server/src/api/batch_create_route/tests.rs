#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request as Incoming;
use axum::http::header::CONTENT_TYPE;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::{ConfigLoader, parse_view};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::routing_timeouts::Settings as TimeoutSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::file_routing_ids::routing::get_original_file_id;
use betterlite_error::rate_limit::{ProxyRateLimitError, ProxyRateLimitErrorInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::{parts::RouterParts, router::ProxyRouter};
use rstest::rstest;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

mod private_team_batches;

use super::access::upload_timeout;
use super::{BatchCreateRouteState, create};
use crate::auth_context::testing::caller_through_key_stage;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::routes;
use crate::routes::tests::{state_for, state_in};
use crate::state::ServerState;

const MASTER: &str = "batch-create-test-key";
const BATCH: &str = r#"{"id":"batch_abc","object":"batch","endpoint":"/v1/chat/completions","input_file_id":"file-abc","completion_window":"24h","status":"validating","created_at":1700000000}"#;
const CREATE: &str =
    r#"{"input_file_id":"file-abc","endpoint":"/v1/chat/completions","completion_window":"24h"}"#;
const NO_FILES_API: &str = r#"{"detail":"Not Found"}"#;
const TEAM_KEY: &str = r#"{"api_key":"sk-team","team_id":"team-1","team_metadata":{"enforced_batch_output_expires_after":{"anchor":"created_at"}}}"#;

pub(in crate::api) type Seen = Arc<Mutex<Vec<String>>>;

struct Limited;

#[async_trait]
impl PreCall<UserAPIKeyAuth> for Limited {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        let limited = ProxyRateLimitError::new(ProxyRateLimitErrorInit {
            detail: JsonValue::String(String::from("over the batch rpm limit")),
            headers: None,
            category: None,
            rate_limit_type: None,
            model: None,
            llm_provider: None,
        })
        .expect("a string detail needs no header");
        Err(PreCallError {
            failure: PreCallFailure::RateLimited(Box::new(limited)),
            data: input.data,
        })
    }
}

fn config(models: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::default(),
    }
    .load(&format!(
        "general_settings:\n  master_key: {MASTER}\n{models}"
    ))
    .expect("the batch-create config loads")
}

// the booted proxy with its router installed from the same config, as startup does
pub(in crate::api) fn routed_state(config: &Config) -> Arc<ServerState> {
    let server = state_for(config);
    let installed = server
        .shared
        .router
        .install_from_config(config, false, RouterConstruction::default())
        .expect("the router installs");
    assert!(installed, "the config lists models");
    server
}

fn deployment(name: &str, model: &str, api_base: &str) -> String {
    format!(
        "model_list:\n  - model_name: {name}\n    litellm_params:\n      model: {model}\n      api_base: {api_base}\n      api_key: sk-batch-create\n"
    )
}

fn unified(models: &str) -> String {
    let text = format!(
        "litellm_proxy:application/octet-stream;unified_id,7f2c1b9e-2d4a-4c1e-9b6f-0a1b2c3d4e5f;target_model_names,{models}"
    );
    URL_SAFE_NO_PAD.encode(text)
}

fn with_file(input_file_id: &str, model: Option<&str>) -> String {
    let model_field = model.map_or_else(String::new, |name| format!(r#","model":"{name}""#));
    format!(
        r#"{{"input_file_id":"{input_file_id}","endpoint":"/v1/chat/completions","completion_window":"24h"{model_field}}}"#
    )
}

pub(in crate::api) fn seen_lines(seen: &Seen) -> Vec<String> {
    seen.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

pub(in crate::api) async fn upstream(
    status: StatusCode,
    body: &'static str,
) -> (String, Seen, JoinSet<()>) {
    let seen = Seen::default();
    let record = Arc::clone(&seen);
    let application = Router::new().fallback(move |request: Incoming| {
        let lines = Arc::clone(&record);
        async move {
            let authorization = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let line = format!(
                "{} {} {authorization}",
                request.method(),
                request.uri().path()
            );
            lines
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(line);
            let reply = body.replace("<authorization>", &authorization);
            (status, [(CONTENT_TYPE, "application/json")], reply).into_response()
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the upstream listener binds");
    let address = listener.local_addr().expect("the listener has an address");
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let _served = axum::serve(listener, application).await;
    });
    (format!("http://{address}/v1"), seen, tasks)
}

pub(in crate::api) async fn answer_of(response: Response) -> (StatusCode, JsonValue) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0001_0000)
        .await
        .expect("the answer is bounded");
    let body = serde_json::from_slice(&bytes).expect("the answer is JSON");
    (status, body)
}

// through the booted proxy, its auth stage included
async fn send(
    server: Arc<ServerState>,
    path: &str,
    body: &str,
    bearer: Option<&str>,
) -> (StatusCode, JsonValue) {
    let mut builder = Request::post(path).header(CONTENT_TYPE, "application/json");
    if let Some(key) = bearer {
        builder = builder.header("authorization", format!("Bearer {key}"));
    }
    let request = builder
        .body(Body::from(body.to_owned()))
        .expect("the request builds");
    let response = routes::tests::router(server, Router::new(), Router::new())
        .oneshot(request)
        .await
        .expect("the route answers");
    answer_of(response).await
}

// the route alone, called as an already authenticated virtual key
async fn send_as(route: BatchCreateRouteState, key: &str, body: &str) -> (StatusCode, JsonValue) {
    let mut request = Request::post("/v1/batches")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("the request builds");
    request
        .extensions_mut()
        .insert(caller_through_key_stage(key));
    let response = Router::new()
        .route("/v1/batches", post(create))
        .with_state(Arc::new(route))
        .oneshot(request)
        .await
        .expect("the route answers");
    answer_of(response).await
}

pub(in crate::api) fn error_text<'body>(body: &'body JsonValue, field: &str) -> &'body str {
    body["error"][field].as_str().unwrap_or_default()
}

#[tokio::test]
async fn native_batch_create_route() {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let server = routed_state(&config(&deployment(
        "batch-model",
        "openai/gpt-4o",
        &api_base,
    )));
    let body = with_file("file-abc", Some("batch-model"));
    let (status, answer) = send(server, "/v1/batches", &body, Some(MASTER)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let id = answer["id"].as_str().expect("the batch has an id");
    assert_ne!(id, "batch_abc");
    assert_eq!(get_original_file_id(id), "batch_abc");
    assert_eq!(
        seen_lines(&seen),
        vec![String::from("POST /v1/batches Bearer sk-batch-create")]
    );
}

#[tokio::test]
async fn managed_batch_create_route() {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let server = routed_state(&config(&deployment(
        "batch-model",
        "openai/gpt-4o",
        &api_base,
    )));
    let file_id = unified("batch-model");
    let body = with_file(&file_id, None);
    let (status, answer) = send(server, "/v1/batches", &body, Some(MASTER)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["id"].as_str(), Some("batch_abc"));
    assert_eq!(answer["input_file_id"].as_str(), Some(file_id.as_str()));
    let lines = seen_lines(&seen);
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("POST /v1/batches")),
        "{lines:?}"
    );
}

#[tokio::test]
async fn executed_batch_create_route() {
    let (api_base, seen, _tasks) = upstream(StatusCode::NOT_FOUND, NO_FILES_API).await;
    let models = deployment("vllm-model", "hosted_vllm/batch-runner", &api_base);
    let server = routed_state(&config(&models));
    let body = with_file(&unified("vllm-model"), None);
    let (status, answer) = send(server, "/v1/batches", &body, Some(MASTER)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(error_text(&answer, "code"), "400");
    assert!(error_text(&answer, "message").contains("database"));
    let lines = seen_lines(&seen);
    assert!(
        lines.iter().all(|line| line.starts_with("GET /v1/files")),
        "{lines:?}"
    );
}

#[tokio::test]
async fn unmanaged_input_rejected() {
    let (api_base, seen, _tasks) = upstream(StatusCode::NOT_FOUND, NO_FILES_API).await;
    let models = deployment("vllm-model", "hosted_vllm/batch-runner", &api_base);
    let server = routed_state(&config(&models));
    let body = with_file("file-abc", Some("vllm-model"));
    let (status, answer) = send(server, "/v1/batches", &body, Some(MASTER)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(error_text(&answer, "code"), "400");
    let lines = seen_lines(&seen);
    assert!(
        lines.iter().all(|line| !line.starts_with("POST")),
        "{lines:?}"
    );
}

#[tokio::test]
async fn create_limit_error() {
    let server = state_for(&config(""));
    let mut route = BatchCreateRouteState::new(&server);
    let limited: Arc<dyn PreCall<UserAPIKeyAuth>> = Arc::new(Limited);
    route.pre_call = limited;
    let (status, answer) = send_as(route, TEAM_KEY, CREATE).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{answer}");
    assert_eq!(error_text(&answer, "type"), "internal_server_error");
    assert_eq!(error_text(&answer, "code"), "429");
    assert_eq!(error_text(&answer, "message"), "over the batch rpm limit");
}

#[tokio::test]
async fn batch_expiry_malformed_500() {
    let server = state_for(&config(""));
    let route = BatchCreateRouteState::new(&server);
    let (status, answer) = send_as(route, TEAM_KEY, CREATE).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
    assert_eq!(error_text(&answer, "code"), "500");
    assert!(error_text(&answer, "message").contains("is malformed"));
}

#[rstest]
#[case::two_models("batch-model,other-model", "Expected 1 model, got 2")]
#[case::three_models("batch-model,other-model,third-model", "Expected 1 model, got 3")]
#[tokio::test]
async fn batch_target_count_400(#[case] targets: &str, #[case] message: &str) {
    let server = state_for(&config(&deployment(
        "batch-model",
        "openai/gpt-4o",
        "http://127.0.0.1:1/v1",
    )));
    let body = with_file(&unified(targets), None);
    let (status, answer) = send(server, "/v1/batches", &body, Some(MASTER)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(error_text(&answer, "code"), "400");
    assert!(error_text(&answer, "message").contains(message), "{answer}");
}

#[tokio::test]
async fn batch_no_router_500() {
    let server = state_for(&config(""));
    let body = with_file(&unified("batch-model"), None);
    let (status, answer) = send(server, "/v1/batches", &body, Some(MASTER)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
    assert_eq!(error_text(&answer, "code"), "500");
    assert!(error_text(&answer, "message").contains("LLM Router not initialized"));
}

#[tokio::test]
async fn batch_no_key_404() {
    let server = state_for(&config(""));
    let (status, answer) = send(server, "/v1/batches", CREATE, Some(MASTER)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    assert_eq!(error_text(&answer, "code"), "404");
    assert_eq!(
        error_text(&answer, "message"),
        "No such File object: file-abc"
    );
}

// the shared create transport wires no Azure or Vertex executor, so the provider alias answers 400 before any upstream call (docs/deviations/B1050.yaml)
#[rstest]
#[case::azure("azure")]
#[case::vertex_ai("vertex_ai")]
#[tokio::test]
async fn unwired_provider_answers_400(#[case] provider: &str) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let fallback = format!("litellm_settings:\n  api_base: {api_base}\n  api_key: sk-env\n");
    let server = state_for(&config(&fallback));
    let path = format!("/{provider}/v1/batches");
    let (status, answer) = send(server, &path, CREATE, Some(MASTER)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(error_text(&answer, "code"), "400");
    assert_eq!(
        error_text(&answer, "message"),
        format!("custom_llm_provider={provider} is not supported for create_batch")
    );
    assert!(seen_lines(&seen).is_empty());
}

#[rstest]
#[case::batches("/batches")]
#[case::v1_batches("/v1/batches")]
#[case::provider_batches("/openai/v1/batches")]
#[tokio::test]
async fn route_aliases(#[case] path: &str) {
    let (api_base, seen, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let server = routed_state(&config(&deployment(
        "batch-model",
        "openai/gpt-4o",
        &api_base,
    )));
    let body = with_file("file-abc", Some("batch-model"));
    let (status, answer) = send(server, path, &body, Some(MASTER)).await;
    assert_eq!(status, StatusCode::OK, "{path}: {answer}");
    assert_eq!(seen_lines(&seen).len(), 1, "{path}");
}

#[rstest]
#[case::batches("/batches")]
#[case::v1_batches("/v1/batches")]
#[case::provider_batches("/openai/v1/batches")]
#[tokio::test]
async fn auth_missing(#[case] path: &str) {
    let server = state_for(&config(""));
    let (status, answer) = send(server, path, CREATE, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {answer}");
    assert_eq!(error_text(&answer, "type"), "auth_error");
    assert_eq!(error_text(&answer, "code"), "401");
}

#[tokio::test]
async fn auth_invalid() {
    let server = state_for(&config(""));
    let (status, answer) = send(server, "/v1/batches", CREATE, Some("not-the-master")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(error_text(&answer, "type"), "no_db_connection");
    assert_eq!(error_text(&answer, "code"), "400");
}

pub(in crate::api) fn vertex_account(identity: &str) -> String {
    let key = include_str!(
        "../../utility_routes/provider_counter/vertex/fixtures/service_account_key.pem"
    );
    let pem = serde_json::to_string(key).unwrap();
    format!(
        r#"{{"type":"service_account","project_id":"account-project","private_key_id":"test-key","private_key":{pem},"client_email":"{identity}@example.com"}}"#
    )
}

pub(in crate::api) fn assert_issuer(headers: &str, identity: &str) {
    let (_, signed) = headers.split_once("Bearer ").unwrap();
    let claims = URL_SAFE_NO_PAD
        .decode(signed.split('.').nth(1).unwrap())
        .unwrap();
    let fields = serde_json::from_slice::<JsonValue>(&claims).unwrap();
    assert_eq!(fields["iss"], format!("{identity}@example.com"));
}

#[rstest]
#[case::package("", "", "6000")]
#[case::environment("router_settings: {timeout: 30}", "0.2", "0.2")]
#[case::explicit_default("router_settings: {timeout: 0.2}", "6000", "6000")]
#[case::config("litellm_settings: {request_timeout: 7}", "30", "7")]
#[case::zero_router("router_settings: {timeout: 0}", "", "6000")]
#[case::package_first("router_settings: {default_litellm_params: {timeout: 5}}", "", "6000")]
fn inherited_upload_seconds(#[case] source: &str, #[case] env: &str, #[case] expected: &str) {
    let settings = ConfigLoader {
        lookup: BTreeMap::from([("REQUEST_TIMEOUT".to_owned(), env.to_owned())]),
    }
    .load(&format!(
        "general_settings: {{master_key: sk-test}}\n{source}"
    ))
    .unwrap();
    let mut params = JsonObject::new();
    params.insert("timeout".to_owned(), Json::Text(String::new()));
    params.insert("request_timeout".to_owned(), Json::Null);
    let deadline = upload_timeout(&Object::new(), &params, &settings.sections.routing_timeouts);
    assert_eq!(deadline, Json::Text(expected.to_owned()));
}

#[rstest]
#[case::timeout(r#"{"timeout":"30","request_timeout":"12"}"#, r#""30""#)]
#[case::request_timeout(r#"{"request_timeout":"12"}"#, r#""12""#)]
#[case::header(r#"{"timeout":30.0,"request_timeout":12}"#, "30.0")]
#[case::fractional(r#"{"timeout":null,"request_timeout":0.25}"#, "0.25")]
#[case::zero(r#"{"timeout":0,"request_timeout":12}"#, "12")]
#[case::empty(r#"{"timeout":"","request_timeout":null}"#, r#""0.2""#)]
fn caller_upload_seconds(#[case] body: &str, #[case] expected: &str) {
    let settings = TimeoutSettings::default();
    let request = serde_json::from_str::<Object>(body).unwrap();
    let mut params = JsonObject::new();
    params.insert("timeout".to_owned(), Json::Text("0.2".to_owned()));
    let deadline = upload_timeout(&request, &params, &settings);
    assert_eq!(serde_json::to_string(&deadline).unwrap(), expected);
}

#[derive(Deserialize)]
struct Deployments {
    model_list: Vec<ModelEntry>,
}

// Keep the full deployment rows, including credentials and buckets omitted by the minimal test router.
pub(in crate::api) fn state_with_entries(
    source: &str,
    env: BTreeMap<String, String>,
) -> Arc<ServerState> {
    let settings = ConfigLoader {
        lookup: env.clone(),
    }
    .load(source)
    .unwrap();
    let server = state_in(&settings, env);
    let (models, _) = parse_view::<Deployments>(source).unwrap();
    let shared = &server.shared;
    let construction = RouterConstruction::from_snapshot(
        shared.environment.clone(),
        settings
            .sections
            .deployment_construction
            .ptu_cost_attribution,
    );
    let mut parts = RouterParts::from_config(&settings, false, construction);
    parts.entries = models.model_list;
    assert!(shared.router.install(ProxyRouter::build(parts).unwrap()));
    server
}
