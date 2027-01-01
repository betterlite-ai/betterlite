#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::request_body::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_redact::secret::Redactor;
use rstest::rstest;
use tower::ServiceExt as _;

use super::GoogleAgents;
use crate::api::agents::collection_routes::{AGENTS_PATH, AgentCollectionState, routes};
use crate::app::inference::router_calls::router_calls;
use crate::auth::auth_identity::AuthContext;
use crate::auth_context::testing::{caller_through_key_stage, master_caller};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const STUDIO_KEY: &str = "studio-key";
const CALL_ID: &str = "call-1";
const VERSION: &str = "1.0.0-test";
const LOGGING: &str = r#"{"model":"","call_type":"acreate_agent","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":""}"#;
const MODEL_LIST: &str = "model_list:\n  - model_name: gemini-2.0-flash\n    litellm_params:\n      model: gemini/gemini-2.0-flash\n      api_key: deployment-key\n";
const CLIENT_CREDENTIALS: &str = "general_settings:\n  allow_client_side_credentials: true\n";
const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const CREATE_UPSTREAM: &str = r#"{"name":"agent-1","base_agent":"base-agent","instructions":"be brief","base_environment":"env-1"}"#;
const AGENT_REPLY: &str = r#"{"name":"agents/agent-1","displayName":"Agent one"}"#;
const NOT_FOUND_REPLY: &str =
    r#"{"error":{"code":404,"message":"agent not found","status":"NOT_FOUND"}}"#;
const CALLER_TEMPLATE: &str = r#"{"api_key":"caller-key","page_size":2,"page_token":"next"}"#;
// a banned key that names no URL, so the client-side credentials opt-in admits it
const CREDENTIAL_TEMPLATE: &str = r#"{"api_key":"caller-key","aws_role_name":"caller-role"}"#;
const REDACTOR_KEY_LENGTH: usize = 20;

// common_processing_pre_call_logic as the routes see it: the data back with its call id, and a fresh logging object
struct PassingPreCall;

#[async_trait]
impl PreCall<UserAPIKeyAuth> for PassingPreCall {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        let mut data = input.data;
        data.insert("litellm_call_id".to_owned(), JsonValue::from(CALL_ID));
        Ok(PreCallOutput {
            data,
            logging: logging_state(),
        })
    }
}

struct Harness {
    router: Router,
    hooks: Arc<RecordingProxyHooks>,
}

struct Answered {
    status: StatusCode,
    headers: HeaderMap,
    body: JsonValue,
}

fn logging_state() -> LoggingState {
    let init: LoggingInit = serde_json::from_str(LOGGING).unwrap();
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        init,
        setup,
        &Redactor::new(REDACTOR_KEY_LENGTH).unwrap(),
        || "trace-1".to_owned(),
        || Duration::ZERO,
    )
    .unwrap()
}

fn upstream(status: &str, body: &str) -> Serving {
    serve(reply(status, &JSON_HEADERS, body), Duration::ZERO).unwrap()
}

// the Studio base and key come from the environment the config loads with, as GEMINI_API_BASE and GEMINI_API_KEY
fn configured(gemini: &Serving, yaml: &str) -> Arc<ServerState> {
    let lookup = BTreeMap::from([
        (
            "GEMINI_API_BASE".to_owned(),
            format!("http://{}", gemini.address),
        ),
        ("GEMINI_API_KEY".to_owned(), STUDIO_KEY.to_owned()),
    ]);
    let config = ConfigLoader { lookup }.load(yaml).unwrap();
    state_for(&config)
}

fn installed(gemini: &Serving) -> Arc<ServerState> {
    let state = configured(gemini, MODEL_LIST);
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    state
}

fn harness(state: &Arc<ServerState>) -> Harness {
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let calls = router_calls(state).unwrap();
    let agents = GoogleAgents::new(state, &calls.generic, &BTreeMap::new()).unwrap();
    let router = routes(AgentCollectionState {
        pre_call: Arc::new(PassingPreCall),
        processing: Arc::new(agents),
        request_body: Settings::default(),
        limits: ApiLimits::default(),
        version: VERSION.to_owned(),
    });
    Harness { router, hooks }
}

fn caller() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

// a key holder without the proxy admin role, whom the key guard lets through only with an api_key
fn user() -> AuthContext {
    caller_through_key_stage("{}")
}

// routes.rs layers the state over every mounted route, and the template scan reads it from there
fn request(
    state: &Arc<ServerState>,
    method: Method,
    uri: &str,
    body: Option<&str>,
    context: AuthContext,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    builder
        .extension(context)
        .extension(caller())
        .extension(Arc::clone(state))
        .body(body.map_or_else(Body::empty, |text| Body::from(text.to_owned())))
        .unwrap()
}

async fn send(router: Router, request: Request<Body>) -> Answered {
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Answered {
        status,
        headers,
        body: serde_json::from_slice(&bytes).unwrap_or(JsonValue::Null),
    }
}

fn templated(path: &str, template: &str) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    query.append_pair("litellm_params_template", template);
    format!("{path}?{}", query.finish())
}

fn header_value<'map>(headers: &'map HeaderMap, name: &str) -> Option<&'map str> {
    headers.get(name)?.to_str().ok()
}

fn error_field<'body>(answered: &'body Answered, field: &str) -> Option<&'body str> {
    answered.body.get("error")?.get(field)?.as_str()
}

fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

fn sent_key(head: &str) -> Option<String> {
    head.lines().find_map(|line| {
        line.to_ascii_lowercase()
            .strip_prefix("x-goog-api-key: ")
            .map(str::to_owned)
    })
}

#[tokio::test]
async fn create_with_a_body_api_key_sends_the_callers_key_and_the_agent_body() {
    let gemini = upstream("200 OK", AGENT_REPLY);
    let state = configured(&gemini, "");
    let harness = harness(&state);
    let body = r#"{"name":"agent-1","base_agent":"base-agent","instructions":"be brief","base_environment":"env-1","api_key":"caller-key"}"#;
    let created = request(&state, Method::POST, AGENTS_PATH, Some(body), user());
    let answered = send(harness.router, created).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert_eq!(
        answered.body,
        json(r#"{"id":"agent-1","name":"agents/agent-1","displayName":"Agent one"}"#)
    );
    assert_eq!(
        header_value(&answered.headers, "x-litellm-call-id"),
        Some(CALL_ID)
    );
    let calls = harness.hooks.calls();
    assert!(matches!(
        calls.during.as_slice(),
        [HookCallType::Unlisted("acreate_agent")]
    ));
    assert_eq!((calls.successes, calls.headers, calls.failures), (1, 1, 0));
    let sent = gemini.finish().unwrap();
    assert!(
        sent.line.starts_with("POST /v1beta/agents "),
        "{}",
        sent.line
    );
    assert_eq!(sent_key(&sent.head).as_deref(), Some("caller-key"));
    // CreateAgentRequest skips the fields the call left out, so these four are the whole body
    assert_eq!(json(&sent.body), json(CREATE_UPSTREAM));
}

#[rstest]
#[case::list(
    Method::GET,
    AGENTS_PATH,
    r#"{"agents":[{"name":"agents/a"}],"nextPageToken":"t2"}"#,
    "GET /v1beta/agents?pageSize=2&pageToken=next ",
    r#"{"agents":[{"name":"agents/a"}],"next_page_token":"t2"}"#
)]
#[case::get(
    Method::GET,
    "/v1beta/agents/agent-1",
    AGENT_REPLY,
    "GET /v1beta/agents/agent-1 ",
    r#"{"id":"agent-1","name":"agents/agent-1","displayName":"Agent one"}"#
)]
#[case::delete(
    Method::DELETE,
    "/v1beta/agents/agent-1",
    "{}",
    "DELETE /v1beta/agents/agent-1 ",
    r#"{"name":"agent-1","deleted":true}"#
)]
#[case::versions(
    Method::GET,
    "/v1beta/agents/agent-1/versions",
    r#"{"agentVersions":[{"version":"1"}]}"#,
    "GET /v1beta/agents/agent-1/versions?pageSize=2&pageToken=next ",
    r#"{"agent_versions":[{"version":"1"}],"next_page_token":null}"#
)]
#[tokio::test]
async fn each_agent_route_answers_its_record_with_the_query_template(
    #[case] method: Method,
    #[case] path: &str,
    #[case] gemini_reply: &str,
    #[case] sent_line: &str,
    #[case] expected: &str,
) {
    let gemini = upstream("200 OK", gemini_reply);
    let state = configured(&gemini, "");
    let harness = harness(&state);
    let uri = templated(path, CALLER_TEMPLATE);
    let answered = send(harness.router, request(&state, method, &uri, None, user())).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert_eq!(answered.body, json(expected));
    let sent = gemini.finish().unwrap();
    assert!(sent.line.starts_with(sent_line), "{}", sent.line);
    assert_eq!(sent_key(&sent.head).as_deref(), Some("caller-key"));
}

#[tokio::test]
async fn a_proxy_admin_without_api_key_reaches_gemini_with_the_studio_key_past_the_router() {
    let gemini = upstream("200 OK", AGENT_REPLY);
    let state = installed(&gemini);
    let harness = harness(&state);
    let created = request(
        &state,
        Method::POST,
        AGENTS_PATH,
        Some(r#"{"name":"agent-1"}"#),
        master_caller(),
    );
    let answered = send(harness.router, created).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    let sent = gemini.finish().unwrap();
    assert!(
        sent.line.starts_with("POST /v1beta/agents "),
        "{}",
        sent.line
    );
    assert_eq!(sent_key(&sent.head).as_deref(), Some(STUDIO_KEY));
}

// the user's Router is built and checked, then Router.acreate_agent calls the agents function directly
#[rstest]
#[case::built(r#"{"model_list":[]}"#, StatusCode::OK)]
#[case::refused(r#"{"model_list":[{"model_name":"m","litellm_params":{"model":"openai/x","api_key":"os.environ/OPENAI_API_KEY"}}]}"#, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn create_with_user_config_calls_studio_once_the_user_router_builds(
    #[case] user_config: &str,
    #[case] status: StatusCode,
) {
    let gemini = upstream("200 OK", AGENT_REPLY);
    let state = configured(&gemini, CLIENT_CREDENTIALS);
    let harness = harness(&state);
    let body = format!(r#"{{"name":"agent-1","user_config":{user_config}}}"#);
    let created = request(
        &state,
        Method::POST,
        AGENTS_PATH,
        Some(&body),
        master_caller(),
    );
    let answered = send(harness.router, created).await;
    assert_eq!(answered.status, status, "{:?}", answered.body);
    let sent = gemini.finish();
    assert_eq!(sent.is_ok(), status == StatusCode::OK);
    if let Ok(taken) = sent {
        assert_eq!(json(&taken.body), json(r#"{"name":"agent-1"}"#));
    }
}

#[tokio::test]
async fn without_a_router_or_api_key_an_admin_gets_the_route_not_found_error() {
    let gemini = upstream("200 OK", AGENT_REPLY);
    let state = configured(&gemini, "");
    let harness = harness(&state);
    let listed = request(&state, Method::GET, AGENTS_PATH, None, master_caller());
    let answered = send(harness.router, listed).await;
    assert_eq!(
        answered.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        answered.body
    );
    let message = error_field(&answered, "message").unwrap_or_default();
    assert!(
        message.starts_with("/v1beta/agents: Invalid model name passed in"),
        "{message}"
    );
    assert_eq!(
        header_value(&answered.headers, "x-litellm-call-id"),
        Some(CALL_ID)
    );
    assert!(matches!(gemini.finish(), Err(FixtureError::NoRequest)));
}

// a template api_base stays refused once client-side credentials are allowed, B884's security decision
#[rstest]
#[case::strict_destination("", "api_base")]
#[case::opted_in_destination(CLIENT_CREDENTIALS, "api_base")]
#[case::strict_credential("", "aws_role_name")]
#[tokio::test]
async fn a_banned_template_key_is_the_auth_stage_refusal_before_any_call(
    #[case] settings: &str,
    #[case] field: &str,
) {
    let gemini = upstream("200 OK", AGENT_REPLY);
    let state = configured(&gemini, settings);
    let harness = harness(&state);
    let body = format!(
        r#"{{"name":"agent-1","litellm_params_template":{{"api_key":"caller-key","{field}":"http://{}"}}}}"#,
        gemini.address
    );
    let created = request(&state, Method::POST, AGENTS_PATH, Some(&body), user());
    let answered = send(harness.router, created).await;
    assert_eq!(
        answered.status,
        StatusCode::UNAUTHORIZED,
        "{:?}",
        answered.body
    );
    assert_eq!(error_field(&answered, "type"), Some("auth_error"));
    assert!(harness.hooks.calls().during.is_empty());
    assert!(matches!(gemini.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_template_credential_reaches_gemini_once_client_side_credentials_are_allowed() {
    let gemini = upstream("200 OK", AGENT_REPLY);
    let state = configured(&gemini, CLIENT_CREDENTIALS);
    let harness = harness(&state);
    let uri = templated("/v1beta/agents/agent-1", CREDENTIAL_TEMPLATE);
    let answered = send(
        harness.router,
        request(&state, Method::GET, &uri, None, user()),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    let sent = gemini.finish().unwrap();
    assert!(
        sent.line.starts_with("GET /v1beta/agents/agent-1 "),
        "{}",
        sent.line
    );
    assert_eq!(sent_key(&sent.head).as_deref(), Some("caller-key"));
}

#[tokio::test]
async fn create_without_a_name_is_a_bad_request_naming_the_param() {
    let gemini = upstream("200 OK", AGENT_REPLY);
    let state = configured(&gemini, "");
    let harness = harness(&state);
    let created = request(
        &state,
        Method::POST,
        AGENTS_PATH,
        Some(r#"{"api_key":"caller-key"}"#),
        user(),
    );
    let answered = send(harness.router, created).await;
    assert_eq!(
        answered.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        answered.body
    );
    assert_eq!(error_field(&answered, "param"), Some("name"));
    assert_eq!(
        error_field(&answered, "type"),
        Some("invalid_request_error")
    );
    assert!(matches!(gemini.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_gemini_not_found_answers_its_status_and_type_with_the_call_id() {
    let gemini = upstream("404 Not Found", NOT_FOUND_REPLY);
    let state = configured(&gemini, "");
    let harness = harness(&state);
    let uri = templated("/v1beta/agents/missing", CALLER_TEMPLATE);
    let answered = send(
        harness.router,
        request(&state, Method::GET, &uri, None, user()),
    )
    .await;
    assert_eq!(
        answered.status,
        StatusCode::NOT_FOUND,
        "{:?}",
        answered.body
    );
    assert_eq!(error_field(&answered, "code"), Some("404"));
    assert!(
        error_field(&answered, "type").is_some_and(|kind| !kind.is_empty()),
        "{:?}",
        answered.body
    );
    assert_eq!(
        header_value(&answered.headers, "x-litellm-call-id"),
        Some(CALL_ID)
    );
    assert_eq!(harness.hooks.calls().failures, 1);
    let sent = gemini.finish().unwrap();
    assert!(
        sent.line.starts_with("GET /v1beta/agents/missing "),
        "{}",
        sent.line
    );
}

#[tokio::test]
async fn a_failing_during_call_hook_leaves_gemini_without_a_request() {
    let gemini = upstream("200 OK", AGENT_REPLY);
    let state = configured(&gemini, "");
    let harness = harness(&state);
    harness.hooks.set_during(Err(ProxyHookError::Http {
        status: 400,
        detail: "blocked by moderation".to_owned(),
    }));
    let uri = templated(AGENTS_PATH, CALLER_TEMPLATE);
    let answered = send(
        harness.router,
        request(&state, Method::GET, &uri, None, user()),
    )
    .await;
    assert_eq!(
        answered.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        answered.body
    );
    assert_eq!(
        error_field(&answered, "message"),
        Some("blocked by moderation")
    );
    assert!(matches!(gemini.finish(), Err(FixtureError::NoRequest)));
}
