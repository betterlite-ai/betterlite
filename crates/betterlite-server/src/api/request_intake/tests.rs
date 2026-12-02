#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Extension};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_intake::input::{
    IntakePrincipal, RequestFacts, RequestIntakeInput, RequestIntakeResult,
};
use betterlite_core::api::request_intake::settings::{IntakeClock, IntakeObserver};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use serde::Deserialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tower::ServiceExt as _;

use crate::auth::auth_identity::AuthContext;
use crate::routes::chat::chat_routes_with_call_id;
use crate::routes::chat::streaming::ChatCalls;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

use extra::{assert_budget_fields, assert_provenance, budget_body};

mod extra;

const FIXED_TIME: f64 = 1_000.0;
const RECEIVED_AT: f64 = 1_700_000_000.0;
const ANSWER: &str = r#"{"id":"c1","object":"chat.completion","created":7,"model":"up","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#;
const ROOT_CONTROLS: [&str; 34] = [
    "weights",
    "_router_weights",
    "proxy_server_request",
    "standard_logging_object",
    "secret_fields",
    "mock_response",
    "mock_tool_calls",
    "disable_global_guardrails",
    "disable_global_guardrail",
    "enable_prompt_caching",
    "opted_out_global_guardrails",
    "applied_guardrails",
    "applied_policies",
    "policy_sources",
    "guardrail_scan_ids",
    "guardrail_scan_metadata",
    "routing_decision",
    "litellm_gateway_injected_cache",
    "pillar_response_headers",
    "_guardrail_pipelines",
    "_pipeline_managed_guardrails",
    "callbacks",
    "service_callback",
    "logger_fn",
    "litellm_disabled_callbacks",
    "_agentic_loop_depth",
    "_agentic_loop_fingerprints",
    "_code_interpreter_interception_active",
    "_code_interpreter_interception_converted_stream",
    "_code_interpreter_interception_sandbox_key",
    "_code_interpreter_interception_session_scoped",
    "_headroom_interception_converted_stream",
    "max_agentic_loops",
    "client_side_timeout",
];
const METADATA_CONTROLS: [&str; 29] = [
    "disable_global_guardrails",
    "disable_global_guardrail",
    "opted_out_global_guardrails",
    "pillar_response_headers",
    "_pillar_response_headers_trusted",
    "pillar_flagged",
    "pillar_scanners",
    "pillar_evidence",
    "pillar_evidence_truncated",
    "pillar_session_id_response",
    "applied_guardrails",
    "applied_policies",
    "policy_sources",
    "guardrail_scan_ids",
    "guardrail_scan_metadata",
    "routing_decision",
    "litellm_gateway_injected_cache",
    "_session_deployment_affinity_ttl",
    "_consumed_request_tags",
    "_routing_request_tags",
    "internal_call_origin",
    "standard_logging_object",
    "proxy_server_request",
    "secret_fields",
    "_guardrail_pipelines",
    "_pipeline_managed_guardrails",
    "client_disconnected",
    "error_information",
    "_pre_call_executed_guardrails",
];
const CHAT: &str = r#"{"model":"g","messages":[{"role":"user","content":"hi"}]}"#;

struct Fixture {
    server: Arc<ServerState>,
    recorder: Arc<Recorder>,
}

#[derive(Default)]
struct Recorder {
    results: Mutex<Vec<RequestIntakeResult>>,
}

impl IntakeObserver for Recorder {
    fn record(&self, result: &RequestIntakeResult) {
        self.results
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(result.clone());
    }
}

impl Recorder {
    fn single(&self) -> RequestIntakeResult {
        let results = self.results.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(results.len(), 1, "exactly one intake record");
        results.first().cloned().expect("the recorded intake")
    }
}

struct FixedClock(f64);

impl IntakeClock for FixedClock {
    fn now_seconds(&self) -> f64 {
        self.0
    }
}

fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("the test JSON")
}

fn object(value: Json) -> IndexMap<String, Json> {
    match value {
        Json::Object(map) => map,
        _ => panic!("the test value is an object"),
    }
}

fn json_text<T>(value: &T) -> String
where
    T: serde::Serialize + ?Sized,
{
    serde_json::to_string(value).expect("the value serializes")
}

fn source(base: &str, extra: &str) -> String {
    format!(
        "model_list:\n  - {{model_name: g, litellm_params: {{model: openai/up, api_base: '{base}', api_key: deployment-key, timeout: 30}}}}\n{extra}"
    )
}

fn fixture(base: &str, extra: &str) -> Fixture {
    let config: Config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source(base, extra))
    .expect("the config loads");
    let executor =
        chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(3)).expect("the executor");
    let shared = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .expect("the shared state");
    let server = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let recorder = Arc::new(Recorder::default());
    server.request_intake.set_observer(Arc::clone(&recorder));
    server
        .request_intake
        .set_clock(Arc::new(FixedClock(FIXED_TIME)));
    Fixture { server, recorder }
}

fn listener_fixture(listener: &TcpListener, extra: &str) -> Fixture {
    let base = format!(
        "http://{}/v1",
        listener.local_addr().expect("the bound address")
    );
    fixture(&base, extra)
}

fn key(fields: &str) -> UserAPIKeyAuth {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).expect("key fields");
    UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("a key record")
}

fn auth_for(key: UserAPIKeyAuth) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::ServiceAccount,
            subject: String::new(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey(Some(key)),
        },
    }
}

fn router(fixture: &Fixture, auth: &AuthContext, peer: Option<SocketAddr>) -> Router {
    let calls = ChatCalls::new(
        &fixture.server.config,
        Arc::clone(&fixture.server.executor),
        &fixture.server,
    )
    .expect("the chat calls");
    let mut router = chat_routes_with_call_id(Arc::new(calls), false)
        .expect("the chat routes")
        .layer(Extension(Arc::clone(&fixture.server)))
        .layer(Extension(auth.clone()));
    if let Some(peer) = peer {
        router = router.layer(Extension(ConnectInfo(peer)));
    }
    router
}

fn post(path: &str, body: Json, headers: &[(&str, &str)]) -> Request<Body> {
    let mut builder = Request::post(path)
        .header("host", "proxy.local")
        .header("content-type", "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let encoded = serde_json::to_vec(&body).expect("the body serializes");
    builder.body(Body::from(encoded)).expect("the request")
}

struct Upstream {
    head: String,
    body: IndexMap<String, Json>,
}

async fn upstream(listener: TcpListener) -> Option<Upstream> {
    let Ok(Ok((mut stream, _))) = timeout(Duration::from_secs(2), listener.accept()).await else {
        return None;
    };
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.ok()?);
    }
    let head = String::from_utf8(head).expect("the request head is UTF-8");
    let length = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(str::to_owned)
        })
        .and_then(|text| text.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body).await.ok()?;
    let reply = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{ANSWER}",
        ANSWER.len()
    );
    stream.write_all(reply.as_bytes()).await.ok()?;
    Some(Upstream {
        head,
        body: object(serde_json::from_slice(&body).expect("the provider body is JSON")),
    })
}

async fn exchange(
    fixture: &Fixture,
    listener: TcpListener,
    auth: &AuthContext,
    request: Request<Body>,
    peer: Option<SocketAddr>,
) -> (Option<Upstream>, Response) {
    let answered = router(fixture, auth, peer).oneshot(request);
    let (sent, response) = tokio::join!(upstream(listener), answered);
    (sent, response.expect("the route answers"))
}

fn slot_of(result: &RequestIntakeResult) -> &IndexMap<String, Json> {
    match result.data.get(result.metadata_variable_name.as_str()) {
        Some(Json::Object(map)) => map,
        _ => panic!("the metadata slot is an object"),
    }
}

fn text<'map>(map: &'map IndexMap<String, Json>, name: &str) -> Option<&'map str> {
    match map.get(name) {
        Some(Json::Text(value)) => Some(value),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn text_list(map: &IndexMap<String, Json>, name: &str) -> Vec<String> {
    match map.get(name) {
        Some(Json::List(items)) => items
            .iter()
            .filter_map(|item| match item {
                Json::Text(value) => Some(value.clone()),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .collect(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_)) | None => Vec::new(),
        Some(Json::Object(_)) => Vec::new(),
    }
}

fn number(map: &IndexMap<String, Json>, name: &str) -> Option<f64> {
    match map.get(name) {
        Some(Json::Number(value)) => value.as_f64(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn object_field<'map>(
    map: &'map IndexMap<String, Json>,
    name: &str,
) -> &'map IndexMap<String, Json> {
    match map.get(name) {
        Some(Json::Object(value)) => value,
        _ => panic!("{name} is an object"),
    }
}

fn attacker_entries(names: &[&str]) -> IndexMap<String, Json> {
    names
        .iter()
        .map(|name| ((*name).to_owned(), json("\"attacker\"")))
        .collect()
}

fn facts() -> RequestFacts {
    RequestFacts {
        method: "POST".to_owned(),
        url: "http://proxy.local/v1/chat/completions".to_owned(),
        route: "/v1/chat/completions".to_owned(),
        query: Vec::new(),
        query_unavailable: false,
        headers: IndexMap::new(),
        client_host: None,
        received_at: None,
        parent_span: None,
    }
}

fn facts_with(
    headers: &[(&str, &str)],
    client_host: Option<&str>,
    received_at: Option<f64>,
) -> RequestFacts {
    RequestFacts {
        headers: headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
        client_host: client_host.map(str::to_owned),
        received_at,
        ..facts()
    }
}

fn run_core(
    fixture: &Fixture,
    data: Json,
    request: RequestFacts,
    principal: &str,
) -> RequestIntakeResult {
    let input = RequestIntakeInput {
        data: object(data),
        request,
        principal: serde_json::from_str(principal).expect("the principal"),
        version: None,
        carried_budget: IndexMap::new(),
    };
    fixture
        .server
        .request_intake
        .run(input)
        .expect("intake runs")
}

async fn response_json(response: Response) -> Json {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    serde_json::from_slice(&bytes).expect("the response is JSON")
}

#[derive(Deserialize)]
struct ErrorReply {
    error: ErrorFields,
}

#[derive(Deserialize)]
struct ErrorFields {
    message: String,
    #[serde(rename = "type")]
    error_type: String,
    param: Option<String>,
    code: String,
}

#[tokio::test]
async fn forged_controls() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let fixture = listener_fixture(&listener, "");
    let auth = auth_for(key(
        r#"{"api_key":"sk-forged","metadata":{"allow_client_mock_response":true,"disable_global_guardrails":true},"team_metadata":{"disable_global_guardrails":false}}"#,
    ));
    let (sent, response) = exchange(
        &fixture,
        listener,
        &auth,
        post("/v1/chat/completions", forged_body(), &[]),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let sent = sent.expect("the provider is called");
    assert!(!json_text(&sent.body).contains("attacker"));
    let result = fixture.recorder.single();
    assert!(!json_text(&result.data).contains("attacker"));
    assert_eq!(
        result.data.get("mock_response"),
        Some(&json(r#"{"ok":true}"#))
    );
    assert_eq!(
        result.data.get("mock_tool_calls"),
        Some(&json(r#"[{"id":"t1"}]"#))
    );
    let slot = slot_of(&result);
    assert_eq!(text(slot, "tenant"), Some("kept"));
    assert_eq!(
        slot.get("disable_global_guardrails"),
        Some(&Json::Bool(false))
    );
    assert!(!slot.contains_key("enable_prompt_caching"));
    assert!(!result.data.contains_key("enable_prompt_caching"));
}

fn forged_body() -> Json {
    let mut body = object(json(CHAT));
    for (name, value) in attacker_entries(&ROOT_CONTROLS) {
        body.insert(name, value);
    }
    body.insert("input_cost_per_token".to_owned(), json("\"attacker\""));
    body.insert("dd_api_key".to_owned(), json("\"attacker\""));
    body.insert("mock_response".to_owned(), json(r#"{"ok":true}"#));
    body.insert("mock_tool_calls".to_owned(), json(r#"[{"id":"t1"}]"#));
    let mut metadata = attacker_entries(&METADATA_CONTROLS);
    metadata.insert("tenant".to_owned(), json("\"kept\""));
    metadata.insert("model_info".to_owned(), json("\"attacker\""));
    metadata.insert("request_retry_count".to_owned(), json("\"attacker\""));
    let mut secondary = attacker_entries(&METADATA_CONTROLS);
    secondary.insert("tenant".to_owned(), json("\"secondary\""));
    body.insert("metadata".to_owned(), Json::Object(metadata));
    body.insert("litellm_metadata".to_owned(), Json::Object(secondary));
    Json::Object(body)
}

#[tokio::test]
async fn invalid_metadata() {
    invalid_metadata_field(
        "metadata",
        json(r#"{"model":"g","messages":[],"metadata":[]}"#),
    )
    .await;
    invalid_metadata_field(
        "litellm_metadata",
        json(r#"{"model":"g","messages":[],"litellm_metadata":[]}"#),
    )
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let fixture = listener_fixture(&listener, "");
    let auth = auth_for(key(r#"{"api_key":"sk-string"}"#));
    let body = json(
        r#"{"model":"g","messages":[],"metadata":"{\"tenant\":\"t\",\"user_api_key_forged\":\"x\"}"}"#,
    );
    let (sent, response) = exchange(
        &fixture,
        listener,
        &auth,
        post("/v1/chat/completions", body, &[]),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        sent.is_some(),
        "the string metadata reaches the provider path"
    );
    let result = fixture.recorder.single();
    assert_eq!(text(slot_of(&result), "tenant"), Some("t"));
    assert!(!json_text(&result.data).contains("user_api_key_forged"));
}

async fn invalid_metadata_field(field: &str, body: Json) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let fixture = listener_fixture(&listener, "");
    let auth = auth_for(key(r#"{"api_key":"sk-invalid"}"#));
    let (sent, response) = exchange(
        &fixture,
        listener,
        &auth,
        post("/v1/chat/completions", body, &[]),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(sent.is_none(), "the provider is never called");
    let reply: ErrorReply =
        serde_json::from_value(response_json(response).await).expect("the error body");
    assert_eq!(reply.error.error_type, "bad_request_error");
    assert_eq!(reply.error.code, "400");
    assert_eq!(reply.error.param.as_deref(), Some(field));
    assert_eq!(
        reply.error.message,
        format!("Invalid type for '{field}': expected an object, but got an array instead.")
    );
}

const AUTH_HEADERS: [(&str, &str); 8] = [
    ("x-litellm-api-key", "proxy-key"),
    ("authorization", "Bearer proxy-key"),
    ("x-api-key", "provider-key"),
    ("anthropic-version", "2023-06-01"),
    ("anthropic-beta", "prompt-caching-2024-07-31"),
    ("x-request-id", "req_1"),
    ("cache-control", "s-maxage=60, public"),
    ("x-mcp-authorization", "mcp-secret"),
];

async fn auth_case(
    extra: &str,
    headers: &[(&str, &str)],
) -> (Option<Upstream>, RequestIntakeResult) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let fixture = listener_fixture(&listener, extra);
    let auth = auth_for(key(r#"{"api_key":"sk-proxy"}"#));
    let request = post("/v1/chat/completions", json(CHAT), headers);
    let (sent, response) = exchange(&fixture, listener, &auth, request, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    (sent, fixture.recorder.single())
}

async fn forwarded_by_general_setting() {
    let (sent, result) = auth_case(
        "general_settings:\n  forward_llm_provider_auth_headers: true\n",
        &AUTH_HEADERS,
    )
    .await;
    let sent = sent.expect("the provider is called");
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer provider-key")
    );
    assert_eq!(text(&result.data, "api_key"), Some("provider-key"));
    assert!(json_text(&result.data).contains("2023-06-01"));
    assert_eq!(
        result
            .secret_fields
            .raw_headers
            .get("x-api-key")
            .map(String::as_str),
        Some("provider-key")
    );
    let secret_fields = object_field(&result.data, "secret_fields");
    assert_eq!(
        text(object_field(secret_fields, "raw_headers"), "x-api-key"),
        Some("provider-key")
    );
    assert_eq!(
        format!("{:?}", result.secret_fields),
        "RedactedDict(REDACTED)"
    );
    let snapshot = object_field(&result.data, "proxy_server_request");
    let safe = object_field(snapshot, "headers");
    assert_eq!(text(safe, "x-api-key"), Some("***REDACTED***"));
    assert!(!safe.contains_key("x-litellm-api-key"));
    assert!(!safe.contains_key("x-mcp-authorization"));
    assert_eq!(text(safe, "x-request-id"), Some("req_1"));
    let slot = slot_of(&result);
    assert_eq!(
        text(object_field(slot, "headers"), "x-api-key"),
        Some("***REDACTED***")
    );
}

async fn x_api_key_auth_is_not_forwarded() {
    let (sent, result) = auth_case(
        "general_settings:\n  forward_llm_provider_auth_headers: true\n",
        &[("x-api-key", "proxy-key")],
    )
    .await;
    let sent = sent.expect("the provider is called");
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer deployment-key")
    );
    assert!(!result.data.contains_key("api_key"));
    assert!(
        !object_field(&result.data, "proxy_server_request")
            .get("headers")
            .is_some_and(|headers| match headers {
                Json::Object(map) => map.contains_key("x-api-key"),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) =>
                    false,
            })
    );
}

async fn forwarded_by_module_setting() {
    let (sent, result) = auth_case(
        "general_settings:\n  forward_llm_provider_auth_headers: false\nlitellm_settings:\n  forward_llm_provider_auth_headers: true\n",
        &AUTH_HEADERS,
    )
    .await;
    assert!(sent.is_some(), "the provider is called");
    assert_eq!(text(&result.data, "api_key"), Some("provider-key"));
}

async fn not_forwarded_by_default() {
    let (sent, result) = auth_case("", &AUTH_HEADERS).await;
    let sent = sent.expect("the provider is called");
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer deployment-key")
    );
    assert!(!result.data.contains_key("api_key"));
    let snapshot = object_field(&result.data, "proxy_server_request");
    assert!(!object_field(snapshot, "headers").contains_key("x-api-key"));
}

#[tokio::test]
async fn provider_auth_forwarding() {
    forwarded_by_general_setting().await;
    x_api_key_auth_is_not_forwarded().await;
    forwarded_by_module_setting().await;
    not_forwarded_by_default().await;
}

#[tokio::test]
async fn snapshot_and_metadata_order() {
    let fixture = fixture("http://127.0.0.1:9/v1", "");
    let body = json(
        r#"{"model":"g","messages":[],"metadata":{"tenant":"body","user_api_key_forged":"bad","tags":["body"]},"litellm_metadata":{"tenant":"secondary","trace_id":"body-trace","tags":["secondary"]},"api_key":"secret","headers":{"x-internal":"secret"},"provider_specific_header":"secret"}"#,
    );
    let result = run_core(
        &fixture,
        body,
        facts_with(&[], None, Some(RECEIVED_AT)),
        "{}",
    );
    let snapshot = object_field(&result.data, "proxy_server_request");
    assert_eq!(
        text_list(snapshot, "credential_fields"),
        vec![
            String::from("api_key"),
            String::from("headers"),
            String::from("provider_specific_header")
        ]
    );
    let body_snapshot = object_field(snapshot, "body");
    let excluded = [
        "secret_fields",
        "proxy_server_request",
        "litellm_logging_obj",
        "provider_specific_header",
        "headers",
        "api_key",
    ];
    assert!(
        excluded
            .iter()
            .all(|name| !body_snapshot.contains_key(*name)),
        "the snapshot excludes every intake-added key"
    );
    assert_eq!(
        text(object_field(body_snapshot, "metadata"), "tenant"),
        Some("body")
    );
    assert!(!json_text(body_snapshot).contains("user_api_key_forged"));
    let slot = slot_of(&result);
    assert_eq!(
        text(object_field(slot, "requester_metadata"), "tenant"),
        Some("body")
    );
    assert_eq!(text(slot, "tenant"), Some("body"));
    assert_eq!(
        text_list(slot, "tags"),
        vec![String::from("body"), String::from("secondary")]
    );
    assert!(!result.data.contains_key("litellm_metadata"));
    assert_eq!(
        text(snapshot, "url"),
        Some("http://proxy.local/v1/chat/completions")
    );
    assert_eq!(text(snapshot, "method"), Some("POST"));
    assert_eq!(number(snapshot, "arrival_time"), Some(RECEIVED_AT));
    assert_eq!(
        text(slot, "endpoint"),
        Some("http://proxy.local/v1/chat/completions")
    );
    assert_eq!(slot.get("litellm_api_version"), Some(&Json::Null));
    assert_eq!(
        slot.get("llm_api_timing_windows"),
        Some(&Json::List(Vec::new()))
    );
}

#[tokio::test]
async fn query_version_and_cache() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let fixture = listener_fixture(&listener, "");
    let auth = auth_for(key(r#"{"api_key":"sk-query"}"#));
    let request = post(
        "/v1/chat/completions?api-version=2024-06-01",
        json(CHAT),
        &[("cache-control", "s-maxage=60, public")],
    );
    let (sent, response) = exchange(&fixture, listener, &auth, request, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let sent = sent.expect("the provider is called");
    let result = fixture.recorder.single();
    assert_eq!(text(&result.data, "api_version"), Some("2024-06-01"));
    assert_eq!(text(&result.data, "ttl"), Some("60"));
    assert_eq!(sent.body.get("ttl"), Some(&json("\"60\"")));
    assert!(!sent.body.contains_key("api_version"));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let fixture = listener_fixture(&listener, "");
    let auth = auth_for(key(r#"{"api_key":"sk-plain"}"#));
    let (sent, response) = exchange(
        &fixture,
        listener,
        &auth,
        post("/v1/chat/completions", json(CHAT), &[]),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let sent = sent.expect("the provider is called");
    let result = fixture.recorder.single();
    assert!(!result.data.contains_key("api_version"));
    assert!(!result.data.contains_key("ttl"));
    assert!(!sent.body.contains_key("ttl"));
}

const BUDGET_PRINCIPAL: &str = r#"{
    "api_key": "sk-budget",
    "spend": 1.5,
    "max_budget": 10,
    "user_spend": 3.5,
    "user_max_budget": 30,
    "team_spend": 2.5,
    "team_max_budget": 20,
    "end_user_max_budget": 40,
    "team_id": "team-1",
    "team_alias": "Team",
    "user_id": "user-1",
    "request_route": "/v1/chat/completions",
    "metadata": {
        "tags": ["key", "same"],
        "spend_logs_metadata": {"key": "adds"},
        "otel_service_name_override": "key-override",
        "otel_service_name": "key"
    },
    "team_metadata": {
        "tags": ["team", "same"],
        "spend_logs_metadata": {"team": "adds"},
        "otel_service_name_override": "team-override",
        "otel_service_name": "team"
    },
    "project_metadata": {"tags": ["project"]},
    "model_max_budget": {"g": 5},
    "team_model_max_budget": {"g": 6},
    "user_model_max_budget": {"g": 7},
    "object_permission_id": "obj-1",
    "team_object_permission_id": "team-obj-1",
    "allowed_model_region": "eu"
}"#;

#[tokio::test]
async fn principal_budget_projection() {
    let fixture = fixture("http://127.0.0.1:9/v1", "");
    let result = run_core(
        &fixture,
        budget_body(),
        facts_with(&[], None, None),
        BUDGET_PRINCIPAL,
    );
    assert_provenance(slot_of(&result));
    assert_budget_fields(&result);
    let plain = fixture("http://127.0.0.1:9/v1", "");
    let body = json(r#"{"model":"g","messages":[],"user":"supplied"}"#);
    let result = run_core(&plain, body.clone(), facts_with(&[], None, None), "{}");
    assert_eq!(text(&result.data, "user"), Some("supplied"));
    let hashed = fixture(
        "http://127.0.0.1:9/v1",
        "litellm_settings:\n  overwrite_user_with_key_hash: true\n",
    );
    let staged = key(r#"{"api_key":"sk-hashed","user_id":"user-1"}"#);
    let encoded = serde_json::to_vec(&staged).expect("the key serializes");
    let key_hash = text(
        &object(serde_json::from_slice(&encoded).expect("the key JSON")),
        "api_key",
    )
    .expect("the hashed key")
    .to_owned();
    let principal =
        format!(r#"{{"api_key":"{key_hash}","via_virtual_key":true,"user_id":"user-1"}}"#);
    let result = run_core(&hashed, body, facts_with(&[], None, None), &principal);
    assert_eq!(text(&result.data, "user"), Some(key_hash.as_str()));

    let parent = fixture("http://127.0.0.1:9/v1", "");
    let result = run_core(
        &parent,
        json(CHAT),
        facts_with(&[], None, None),
        r#"{"api_key":"sk-parent","parent_otel_span":"000000000000000000000000000000ff"}"#,
    );
    assert_eq!(
        text(&result.data, "litellm_trace_id"),
        Some("000000000000000000000000000000ff")
    );
}

#[test]
fn model_group_headers() {
    let configured = fixture(
        "http://127.0.0.1:9/v1",
        "litellm_settings:\n  model_group_settings:\n    forward_client_headers_to_llm_api: [g]\n",
    );
    let result = run_core(
        &configured,
        json(CHAT),
        facts_with(&[("x-model-group", "group-value")], None, None),
        "{}",
    );
    assert_eq!(
        text(object_field(&result.data, "headers"), "x-model-group"),
        Some("group-value")
    );
}

#[test]
fn litellm_metadata_route_keeps_request_tags() {
    let configured = fixture("http://127.0.0.1:9/v1", "");
    let body = json(
        r#"{"model":"g","messages":[],"metadata":{"tags":["requester"]},"litellm_metadata":{"tags":["selected"]}}"#,
    );
    let mut request = facts_with(&[("x-litellm-tags", "header")], None, None);
    request.route = "/v1/threads".to_owned();
    let result = run_core(&configured, body, request, "{}");
    assert_eq!(
        text_list(slot_of(&result), "caller_tags"),
        vec![String::from("header"), String::from("requester")]
    );
}

#[test]
fn system_clock_returns_epoch_seconds() {
    use betterlite_core::api::request_intake::settings::{IntakeClock, SystemClock};

    let seconds = SystemClock.now_seconds();
    assert!(seconds > 1_600_000_000.0_f64);
    assert!(seconds < 2_500_000_000.0_f64);
}

fn logging_body() -> Json {
    json(
        r#"{"model":"g","messages":[],"turn_off_message_logging":"off","metadata":{"turn_off_message_logging":"false"}}"#,
    )
}

fn slot_key(result: &RequestIntakeResult) -> Option<&Json> {
    slot_of(result).get("turn_off_message_logging")
}

#[tokio::test]
async fn turn_off_logging_and_agentic_drop() {
    let configured = fixture(
        "http://127.0.0.1:9/v1",
        "litellm_settings:\n  turn_off_message_logging: true\n",
    );
    let result = run_core(
        &configured,
        logging_body(),
        facts_with(&[], None, None),
        "{}",
    );
    assert!(!result.data.contains_key("turn_off_message_logging"));
    assert_eq!(
        slot_key(&result),
        None,
        "the metadata value is stripped too"
    );
    let opted_out = run_core(
        &configured,
        logging_body(),
        facts_with(&[], None, None),
        r#"{"metadata":{"allow_client_message_redaction_opt_out":true}}"#,
    );
    assert_eq!(
        text(&opted_out.data, "turn_off_message_logging"),
        Some("off")
    );
    assert_eq!(
        text(slot_of(&opted_out), "turn_off_message_logging"),
        Some("false")
    );
    let plain = fixture("http://127.0.0.1:9/v1", "");
    let kept = run_core(&plain, logging_body(), facts_with(&[], None, None), "{}");
    assert_eq!(text(&kept.data, "turn_off_message_logging"), Some("off"));
    agentic_drop_cases();
}

fn agentic_drop_cases() {
    let plain = fixture("http://127.0.0.1:9/v1", "");
    let claude = run_core(
        &plain,
        json(CHAT),
        facts_with(&[("user-agent", "claude-code/1.0")], None, None),
        "{}",
    );
    assert_eq!(claude.data.get("drop_params"), Some(&Json::Bool(true)));
    let codex = run_core(
        &plain,
        json(CHAT),
        facts_with(&[("user-agent", "Codex/0.1")], None, None),
        "{}",
    );
    assert_eq!(codex.data.get("drop_params"), Some(&Json::Bool(true)));
    let explicit = run_core(
        &plain,
        json(r#"{"model":"g","messages":[],"drop_params":false}"#),
        facts_with(&[("user-agent", "claude-code/1.0")], None, None),
        "{}",
    );
    assert_eq!(explicit.data.get("drop_params"), Some(&Json::Bool(false)));
    let configured = fixture(
        "http://127.0.0.1:9/v1",
        "litellm_settings:\n  drop_params: false\n",
    );
    let held = run_core(
        &configured,
        json(CHAT),
        facts_with(&[("user-agent", "claude-code/1.0")], None, None),
        "{}",
    );
    assert!(!held.data.contains_key("drop_params"));
}

#[tokio::test]
async fn final_handoff_order() {
    let fixture = fixture("http://127.0.0.1:9/v1", "");
    let principal = r#"{
        "api_key": "sk-handoff",
        "metadata": {"guardrails": ["g1"], "litellm_disabled_callbacks": ["datadog"]},
        "team_metadata": {"callback_settings": {
            "success_callback": ["langfuse"],
            "failure_callback": ["langfuse"],
            "callback_vars": {"langfuse_public_key": "pk"}
        }},
        "team_model_aliases": {"g": "team-g"},
        "aliases": {"team-g": "key-g"}
    }"#;
    let result = run_core(&fixture, json(CHAT), facts_with(&[], None, None), principal);
    assert_eq!(text(&result.data, "model"), Some("key-g"));
    assert_eq!(
        text_list(&result.data, "success_callback"),
        vec![String::from("langfuse")]
    );
    assert_eq!(
        text_list(&result.data, "failure_callback"),
        vec![String::from("langfuse")]
    );
    assert_eq!(text(&result.data, "langfuse_public_key"), Some("pk"));
    assert_eq!(
        result.data.get("litellm_trusted_callback_vars"),
        Some(&json(r#"{"langfuse_public_key":"pk"}"#))
    );
    assert_eq!(
        text_list(&result.data, "litellm_disabled_callbacks"),
        vec![String::from("datadog")]
    );
    assert_eq!(
        text_list(slot_of(&result), "guardrails"),
        vec![String::from("g1")]
    );
    let bare = run_core(
        &fixture,
        json(CHAT),
        facts_with(&[], None, None),
        r#"{"api_key":"sk-handoff","team_metadata":{"callback_settings":{"success_callback":["langfuse"]}}}"#,
    );
    assert_eq!(
        bare.data.get("litellm_trusted_callback_vars"),
        Some(&json("{}")),
        "callback settings without vars still mark the trusted field"
    );
    assert_eq!(
        text_list(&bare.data, "success_callback"),
        vec![String::from("langfuse")]
    );
    assert_eq!(
        text_list(&bare.data, "failure_callback"),
        Vec::<String>::new()
    );
    assert_eq!(result.event.service, "proxy_pre_call");
    assert_eq!(result.event.call_type, "add_litellm_data_to_request");
    assert_eq!(result.event.start_time, FIXED_TIME);
    assert_eq!(result.event.end_time, FIXED_TIME);
    assert_eq!(result.event.duration_seconds, 0.0);
    assert_eq!(result.event.parent_otel_span, None);
}
