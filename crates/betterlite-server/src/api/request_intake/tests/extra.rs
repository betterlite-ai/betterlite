use std::sync::Arc;

use axum::http::{HeaderMap, HeaderValue};
use betterlite_core::api::request_intake::input::RequestIntakeResult;
use betterlite_logging::logging_service_events::types::{ServiceEvent, ServiceType};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use indexmap::IndexMap;
use std::sync::Mutex;
use tokio_util::task::TaskTracker;

use super::*;
use crate::api::request_intake::request::mcp_credential_header_names;
use crate::api::request_intake::{IntakeCaller, IntakeServiceEventRecorder, replay, run};
use crate::state::ServerState;

const FORWARD_PROVIDER_AUTH: &str =
    "general_settings:\n  forward_llm_provider_auth_headers: true\n";

pub(super) fn assert_secret_field(result: &RequestIntakeResult) {
    let secret_fields = object_field(&result.data, "secret_fields");
    assert_eq!(
        text(object_field(secret_fields, "raw_headers"), "x-api-key"),
        Some("provider-key")
    );
}

pub(super) fn assert_credential_fields(snapshot: &IndexMap<String, Json>) {
    assert_eq!(
        text_list(snapshot, "credential_fields"),
        vec![
            String::from("api_key"),
            String::from("headers"),
            String::from("provider_specific_header")
        ]
    );
}

pub(super) fn logging_body() -> Json {
    json(
        r#"{"model":"g","messages":[],"turn_off_message_logging":"off","metadata":{"turn_off_message_logging":"false"}}"#,
    )
}

#[derive(Default)]
struct RecordedIntakeEvents(Mutex<Vec<ServiceEvent>>);

pub(super) async fn assert_proxy_pre_call_event_is_scheduled() {
    let fixture = request_fixture("http://127.0.0.1:9/v1", "");
    let recorder = Arc::new(RecordedIntakeEvents::default());
    let tasks = TaskTracker::new();
    let caller = event_caller(&fixture, &recorder, &tasks);
    let original = ChatRequest::parse(CHAT.as_bytes()).expect("client chat request");
    let outcome = run(
        caller.server.as_deref().expect("server state"),
        &caller,
        &original,
        CHAT.as_bytes(),
    )
    .expect("request intake succeeds");
    tasks.close();
    tasks.wait().await;
    assert_recorded_event(&recorder, outcome.result.event.duration_seconds);
}

fn event_caller(
    fixture: &Fixture,
    recorder: &Arc<RecordedIntakeEvents>,
    tasks: &TaskTracker,
) -> IntakeCaller {
    let mut headers = HeaderMap::new();
    headers.insert("x-litellm-call-id", HeaderValue::from_static("call-1"));
    let captured = Arc::clone(recorder);
    let event_recorder: Arc<IntakeServiceEventRecorder> = Arc::new(move |event| {
        captured.0.lock().expect("event lock").push(event);
    });
    IntakeCaller {
        server: Some(Arc::clone(&fixture.server)),
        auth: None,
        uri: "/v1/chat/completions".parse().expect("a URI"),
        headers,
        host: None,
        client_host: None,
        event_recorder: Some(event_recorder),
        tasks: Some(tasks.clone()),
    }
}

fn assert_recorded_event(recorder: &RecordedIntakeEvents, duration: f64) {
    let events = recorder.0.lock().expect("event lock");
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.call_id, "call-1");
    assert_eq!(event.payload.service, ServiceType::ProxyPreCall);
    assert_eq!(event.payload.call_type, "add_litellm_data_to_request");
    assert!(!event.payload.is_error);
    assert_eq!(event.payload.duration.to_bits(), duration.to_bits());
    drop(events);
}

pub(super) fn slot_key(result: &RequestIntakeResult) -> Option<&Json> {
    slot_of(result).get("turn_off_message_logging")
}

pub(super) async fn auth_case(
    extra: &str,
    headers: &[(&str, &str)],
) -> (Option<Upstream>, RequestIntakeResult) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let fixture = listener_fixture(&listener, extra);
    let auth = auth_for(key(r#"{"api_key":"sk-proxy"}"#));
    let request = post("/v1/chat/completions", &json(CHAT), headers);
    let (sent, response) = exchange(&fixture, listener, &auth, request, None).await;
    let status = response.status();
    let response_body = response_json(response).await;
    assert_eq!(status, StatusCode::OK, "{response_body:?}");
    (sent, fixture.recorder.single())
}

#[tokio::test]
async fn query_unavailable_is_empty() {
    let fixture = request_fixture("http://127.0.0.1:9/v1", "");
    let mut request = facts_with(&[], None, None);
    request.query = vec![(String::from("api-version"), String::from("2024-06-01"))];
    request.query_unavailable = true;
    let result = run_core(&fixture, json(CHAT), request, "{}");
    assert!(!result.data.contains_key("api_version"));
}

pub(super) fn budget_body() -> Json {
    json(
        r#"{"model":"g","messages":[],"tags":["request","same"],"metadata":{"tags":["request","same"],"spend_logs_metadata":{"request":"wins"}}}"#,
    )
}

#[test]
fn replay_keeps_provider_controls_out_of_chat_validation() {
    let configured = request_fixture("http://127.0.0.1:9/v1", FORWARD_PROVIDER_AUTH);
    let data = json(r#"{"model":"g","messages":[],"extra_headers":{"x-provider":"value"}}"#);
    let request = facts_with(
        &[
            ("x-litellm-api-key", "proxy-key"),
            ("authorization", "Bearer proxy-key"),
            ("x-api-key", "provider-key"),
            ("cache-control", "s-maxage=60"),
            ("user-agent", "claude-code/1.0"),
        ],
        None,
        None,
    );
    let result = run_core(&configured, data, request, "{}");
    let original = ChatRequest::parse(CHAT.as_bytes()).expect("client chat request");
    let replayed = replay(&result, &original).expect("intake replay");
    assert_eq!(text(&result.data, "api_version"), None);
    assert_eq!(text(&result.data, "api_key"), Some("provider-key"));
    assert_eq!(
        replayed
            .passthrough
            .get("extra_headers")
            .map(json_text)
            .as_deref(),
        Some(r#"{"x-provider":"value"}"#)
    );
    assert_eq!(
        replayed.passthrough.get("ttl").map(json_text).as_deref(),
        Some("\"60\"")
    );
    assert_eq!(
        replayed
            .passthrough
            .get("drop_params")
            .map(json_text)
            .as_deref(),
        Some("true")
    );
    assert!(!replayed.passthrough.contains_key("api_key"));
}

#[tokio::test]
async fn replay_uses_key_disabled_callbacks() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let fixture = listener_fixture(&listener, "");
    let auth = auth_for(key(
        r#"{"api_key":"sk-disabled","metadata":{"litellm_disabled_callbacks":["key-callback"]}}"#,
    ));
    let body = json(
        r#"{"model":"g","messages":[{"role":"user","content":"hi"}],"litellm_disabled_callbacks":["forged-callback"]}"#,
    );
    let (sent, response) = exchange(
        &fixture,
        listener,
        &auth,
        post("/v1/chat/completions", &body, &[]),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let upstream = sent.expect("the provider is called");
    assert_eq!(
        upstream.body.get("litellm_disabled_callbacks"),
        Some(&json(r#"["key-callback"]"#))
    );
}

#[tokio::test]
async fn replay_drops_proxy_secret_fields() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let fixture = listener_fixture(
        &listener,
        "general_settings:\n  forward_llm_provider_auth_headers: true\n",
    );
    let auth = auth_for(key(r#"{"api_key":"sk-secret-fields"}"#));
    let body = json(r#"{"model":"g","messages":[],"secret_fields":{"forged":"body-secret"}}"#);
    let (sent, response) = exchange(
        &fixture,
        listener,
        &auth,
        post(
            "/v1/chat/completions",
            &body,
            &[
                ("x-api-key", "provider-secret"),
                ("authorization", "Bearer auth-secret"),
            ],
        ),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let upstream = sent.expect("the provider is called");
    assert!(!upstream.body.contains_key("secret_fields"));
    let upstream_body = json_text(&upstream.body);
    assert!(!upstream_body.contains("provider-secret"));
    assert!(!upstream_body.contains("Bearer auth-secret"));
}

#[tokio::test]
async fn replay_drops_callback_secrets() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let fixture = listener_fixture(&listener, "");
    let auth = auth_for(key(
        r#"{"api_key":"sk-callback","team_id":"team-1","team_metadata":{"callback_settings":{"success_callback":["langfuse"],"failure_callback":["langfuse"],"callback_vars":{"langfuse_secret":"team-secret"}}}}"#,
    ));
    let body = json(
        r#"{"model":"g","messages":[],"langfuse_secret":"forged","success_callback":["forged"],"failure_callback":["forged"]}"#,
    );
    let (sent, response) = exchange(
        &fixture,
        listener,
        &auth,
        post("/v1/chat/completions", &body, &[]),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let upstream = sent.expect("the provider is called");
    assert!(!upstream.body.contains_key("langfuse_secret"));
    assert!(!upstream.body.contains_key("success_callback"));
    assert!(!upstream.body.contains_key("failure_callback"));
    assert!(!json_text(&upstream.body).contains("team-secret"));
}

#[test]
fn replay_carries_intake_user() {
    let fixture = request_fixture(
        "http://127.0.0.1:9/v1",
        "general_settings:\n  user_header_name: x-user-name\n",
    );
    let result = run_core(
        &fixture,
        json(CHAT),
        facts_with(&[("x-user-name", "header-user")], None, None),
        "{}",
    );
    let original = ChatRequest::parse(CHAT.as_bytes()).expect("client chat request");
    let replayed = replay(&result, &original).expect("intake replay");
    assert_eq!(text(&result.data, "user"), Some("header-user"));
    assert_eq!(replayed.user.as_deref(), Some("header-user"));
}

#[test]
fn chat_safe_header_exclusions_keep_provider_auth_for_redaction() {
    let fixture = request_fixture("http://127.0.0.1:9/v1", MCP_HEADER_SETTINGS);
    let caller = caller_for_server(Arc::clone(&fixture.server));
    let data = credential_header_data();
    let raw = mcp_header_map();
    let excluded = mcp_credential_header_names(&caller, &data, &raw);
    assert_custom_headers_excluded(&excluded);
    assert_client_auth_carveout_is_excluded(&data);
}

const MCP_HEADER_SETTINGS: &str = "general_settings:\n  user_header_name: x-user-name\n  mcp_client_side_auth_header_name: x-custom-auth\n  user_header_mappings:\n    - header_name: x-user-role\n      litellm_user_role: internal_user\n";

fn caller_for_server(server: Arc<ServerState>) -> IntakeCaller {
    IntakeCaller {
        server: Some(server),
        auth: None,
        uri: "/v1/chat/completions".parse().expect("a URI"),
        headers: HeaderMap::new(),
        host: None,
        client_host: None,
        event_recorder: None,
        tasks: None,
    }
}

fn credential_header_data() -> IndexMap<String, Json> {
    object(json(
        r#"{"extra_headers":{"x-provider-token":"configured","x-user-name":"identity","x-user-role":"identity","authorization":"auth"}}"#,
    ))
}

fn mcp_header_map() -> IndexMap<String, String> {
    [
        (
            String::from("x-mcp-authorization"),
            String::from("mcp-secret"),
        ),
        (String::from("x-custom-auth"), String::from("mcp-secret")),
        (
            String::from("x-provider-token"),
            String::from("provider-secret"),
        ),
        (String::from("x-api-key"), String::from("provider-key")),
        (String::from("host"), String::from("proxy.local")),
        (String::from("x-request-id"), String::from("req_1")),
        (String::from("x-user-name"), String::from("identity")),
        (String::from("x-user-role"), String::from("identity")),
        (String::from("x-mcp-servers"), String::from("[]")),
        (String::from("x-mcp-access-groups"), String::from("[]")),
    ]
    .into_iter()
    .collect()
}

fn assert_custom_headers_excluded(excluded: &[String]) {
    assert!(excluded.iter().any(|name| name == "x-mcp-authorization"));
    assert!(excluded.iter().any(|name| name == "x-custom-auth"));
    assert!(excluded.iter().any(|name| name == "x-provider-token"));
    assert!(!excluded.iter().any(|name| name == "x-user-name"));
    assert!(!excluded.iter().any(|name| name == "x-user-role"));
    assert!(!excluded.iter().any(|name| name == "x-mcp-servers"));
    assert!(!excluded.iter().any(|name| name == "x-mcp-access-groups"));
    assert!(!excluded.iter().any(|name| name == "x-api-key"));
    assert!(!excluded.iter().any(|name| name == "host"));
}

fn assert_client_auth_carveout_is_excluded(data: &IndexMap<String, Json>) {
    let carveout_fixture = request_fixture(
        "http://127.0.0.1:9/v1",
        "general_settings:\n  mcp_client_side_auth_header_name: x-mcp-servers\n",
    );
    let carveout_caller = caller_for_server(Arc::clone(&carveout_fixture.server));
    let carveout_headers = IndexMap::from([(String::from("x-mcp-servers"), String::from("[]"))]);
    let carveout_excluded = mcp_credential_header_names(&carveout_caller, data, &carveout_headers);
    assert!(carveout_excluded.iter().any(|name| name == "x-mcp-servers"));
}

#[test]
fn chat_intake_applies_missing_session_rejection() {
    let fixture = request_fixture(
        "http://127.0.0.1:9/v1",
        "general_settings:\n  missing_session_id: reject\n",
    );
    let rejecting_input = RequestIntakeInput {
        data: object(json(CHAT)),
        request: facts_with(&[], None, None),
        principal: serde_json::from_str(r#"{"api_key":"sk-session","metadata":{}}"#)
            .expect("the principal"),
        version: None,
        carried_budget: IndexMap::new(),
    };
    let error = fixture
        .server
        .request_intake
        .run(rejecting_input)
        .expect_err("the configured session policy rejects an absent id");
    assert_eq!(error.facts().status, 400);
    assert_eq!(error.facts().param.as_deref(), Some("session_id"));

    let mut request = facts_with(&[], None, None);
    request.route = String::from("/not-an-llm-route");
    let non_llm_input = RequestIntakeInput {
        data: object(json(CHAT)),
        request,
        principal: serde_json::from_str(r#"{"api_key":"sk-session","metadata":{}}"#)
            .expect("the principal"),
        version: None,
        carried_budget: IndexMap::new(),
    };
    fixture
        .server
        .request_intake
        .run(non_llm_input)
        .expect("non-LLM routes do not enforce the session policy");
}

pub(super) fn assert_provenance(slot: &IndexMap<String, Json>) {
    assert_eq!(
        text_list(slot, "tags"),
        vec!["request", "same", "key", "team", "project"]
    );
    assert_eq!(
        text_list(slot, "inherited_tags"),
        vec![
            String::from("key"),
            String::from("same"),
            String::from("team"),
            String::from("project")
        ]
    );
    assert_eq!(
        text_list(slot, "caller_tags"),
        vec![String::from("request"), String::from("same")]
    );
    let spend_logs = object_field(slot, "spend_logs_metadata");
    assert_eq!(text(spend_logs, "request"), Some("wins"));
    assert_eq!(text(spend_logs, "team"), Some("adds"));
    assert_eq!(text(spend_logs, "key"), Some("adds"));
    let auth_metadata = object_field(slot, "user_api_key_auth_metadata");
    assert_eq!(
        text(auth_metadata, "otel_service_name_override"),
        Some("key-override")
    );
    assert_eq!(text(auth_metadata, "otel_service_name"), Some("key"));
}

#[test]
fn whitespace_key_otel_service_name_keeps_team_value() {
    let fixture = request_fixture("http://127.0.0.1:9/v1", "");
    let principal = r#"{
        "api_key":"sk-otel",
        "metadata":{"otel_service_name":"  "},
        "team_metadata":{"otel_service_name":"svc"}
    }"#;
    let result = run_core(&fixture, json(CHAT), facts_with(&[], None, None), principal);
    let auth_metadata = object_field(slot_of(&result), "user_api_key_auth_metadata");
    assert_eq!(text(auth_metadata, "otel_service_name"), Some("svc"));
}

pub(super) fn assert_budget_fields(result: &RequestIntakeResult) {
    let slot = slot_of(result);
    assert_budget_amounts(slot);
    assert_budget_metadata(slot);
    assert_budget_transport(result, slot);
}

fn assert_budget_amounts(slot: &IndexMap<String, Json>) {
    assert_eq!(number(slot, "user_api_key_spend"), Some(1.5_f64));
    assert_eq!(number(slot, "user_api_key_max_budget"), Some(10.0_f64));
    assert_eq!(number(slot, "user_api_key_team_spend"), Some(2.5_f64));
    assert_eq!(number(slot, "user_api_key_team_max_budget"), Some(20.0_f64));
    assert_eq!(number(slot, "user_api_key_user_spend"), Some(3.5_f64));
    assert_eq!(number(slot, "user_api_key_user_max_budget"), Some(30.0_f64));
    assert_eq!(
        number(slot, "user_api_key_end_user_model_max_budget"),
        Some(40.0_f64)
    );
}

fn assert_budget_metadata(slot: &IndexMap<String, Json>) {
    assert_eq!(
        slot.get("user_api_key_model_max_budget"),
        Some(&json(r#"{"g":5}"#))
    );
    assert_eq!(
        slot.get("user_api_key_team_model_max_budget"),
        Some(&json(r#"{"g":6}"#))
    );
    assert_eq!(
        slot.get("user_api_key_user_model_max_budget"),
        Some(&json(r#"{"g":7}"#))
    );
    assert_eq!(
        text(slot, "user_api_key_request_route"),
        Some("/v1/chat/completions")
    );
    assert_eq!(
        text(slot, "user_api_key_object_permission_id"),
        Some("obj-1")
    );
    assert_eq!(
        text(slot, "user_api_key_team_object_permission_id"),
        Some("team-obj-1")
    );
}

fn assert_budget_transport(result: &RequestIntakeResult, slot: &IndexMap<String, Json>) {
    let key_metadata = object_field(slot, "user_api_key_metadata");
    assert_eq!(text(key_metadata, "otel_service_name"), Some("key"));
    let team_metadata = object_field(slot, "user_api_key_team_metadata");
    assert_eq!(text(team_metadata, "otel_service_name"), Some("team"));
    assert_eq!(text(&result.data, "allowed_model_region"), Some("eu"));
    assert_eq!(
        text(slot, "endpoint"),
        Some("http://proxy.local/v1/chat/completions")
    );
    assert!(
        slot.get("headers").is_some(),
        "the safe headers are present"
    );
    assert_eq!(slot.get("litellm_received_at"), Some(&Json::Null));
    assert_eq!(slot.get("litellm_parent_otel_span"), Some(&Json::Null));
    assert_eq!(
        slot.get("llm_api_timing_windows"),
        Some(&Json::List(Vec::new()))
    );
}

#[test]
fn configured_traceparent_without_otel_logger_is_not_forwarded() {
    let fixture = request_fixture(
        "http://127.0.0.1:9/v1",
        "litellm_settings:\n  forward_traceparent_to_llm_provider: true\n",
    );
    let result = run_core(
        &fixture,
        json(CHAT),
        facts_with(
            &[(
                "traceparent",
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ea902b7-01",
            )],
            None,
            None,
        ),
        "{}",
    );
    assert!(!result.data.contains_key("extra_headers"));
}

#[test]
fn identity_defaults_and_forwarded_for() {
    assert_empty_identity_defaults();
    assert_forwarded_for_precedence();
    assert_forwarded_for_default();
}

fn assert_empty_identity_defaults() {
    let plain = request_fixture("http://127.0.0.1:9/v1", "");
    let empty = run_core(&plain, json(CHAT), facts_with(&[], None, None), "{}");
    assert_eq!(text(slot_of(&empty), "user_agent"), Some(""));
    assert_eq!(text(slot_of(&empty), "requester_ip_address"), Some(""));
}

fn assert_forwarded_for_precedence() {
    let forwarded = request_fixture(
        "http://127.0.0.1:9/v1",
        "general_settings:\n  use_x_forwarded_for: true\n",
    );
    let chosen = run_core(
        &forwarded,
        json(CHAT),
        facts_with(
            &[
                ("x-forwarded-for", "198.51.100.7"),
                ("user-agent", "Mozilla/5.0"),
            ],
            Some("203.0.113.9"),
            None,
        ),
        "{}",
    );
    assert_eq!(
        text(slot_of(&chosen), "requester_ip_address"),
        Some("198.51.100.7")
    );
    assert_eq!(text(slot_of(&chosen), "user_agent"), Some("Mozilla/5.0"));
    let fallback = run_core(
        &forwarded,
        json(CHAT),
        facts_with(&[], Some("203.0.113.9"), None),
        "{}",
    );
    assert_eq!(
        text(slot_of(&fallback), "requester_ip_address"),
        Some("203.0.113.9")
    );
}

fn assert_forwarded_for_default() {
    let plain = request_fixture("http://127.0.0.1:9/v1", "");
    let plain_peer = run_core(
        &plain,
        json(CHAT),
        facts_with(
            &[("x-forwarded-for", "198.51.100.7")],
            Some("203.0.113.9"),
            None,
        ),
        "{}",
    );
    assert_eq!(
        text(slot_of(&plain_peer), "requester_ip_address"),
        Some("203.0.113.9")
    );
}

#[test]
fn model_group_headers() {
    let configured = request_fixture(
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
    let configured = request_fixture("http://127.0.0.1:9/v1", "");
    let body = json(
        r#"{"model":"g","messages":[],"metadata":{"tags":["requester"],"trace_name":"request-trace"},"litellm_metadata":{"tags":["selected"]}}"#,
    );
    let mut request = facts_with(&[("x-litellm-tags", "header")], None, None);
    request.route = "/v1/threads".to_owned();
    let result = run_core(&configured, body, request, "{}");
    assert_eq!(text(slot_of(&result), "trace_name"), Some("request-trace"));
    assert_eq!(
        text_list(slot_of(&result), "tags"),
        vec!["selected", "header", "requester"]
    );
    assert_eq!(
        text_list(slot_of(&result), "caller_tags"),
        vec![String::from("header"), String::from("requester")]
    );
}

#[test]
fn system_clock_returns_epoch_seconds() {
    use betterlite_core::api::request_intake::settings::{IntakeClock as _, SystemClock};

    let seconds = SystemClock.now_seconds();
    assert!(seconds > 1_600_000_000.0_f64);
    assert!(seconds < 2_500_000_000.0_f64);
}
