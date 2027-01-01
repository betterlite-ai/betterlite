#![cfg(test)]

use std::collections::BTreeMap;
use std::str::from_utf8;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::schema_identity_history::SCHEMA_UPDATE;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::auth_context::testing::master_caller;
use clap::Parser;
use rstest::rstest;
use secrecy::SecretString;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::SkillProcessor;
use crate::api::claude_skill_read::mount;
use crate::api::claude_skill_write::search::SkillSearch;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::keepalive_interval::DeploymentLookup;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesOutcome, MessagesRouting};
use crate::proxy_logging::testing::{TestProxyLogging, proxy_logging};
use crate::routes::tests::{executor_and_shared, router};
use crate::state::ServerState;

const SKILL: &str = r#"{"id":"skill_1","created_at":"2025-01-01T00:00:00Z","display_title":"Demo","latest_version":"1","source":"custom","type":"skill","updated_at":"2025-01-01T00:00:01Z","description":"Desc"}"#;
const LIST: &str = r#"{"data":[],"next_page":null,"has_more":false}"#;
const DELETED: &str = r#"{"id":"skill_1","type":"skill_deleted"}"#;
const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const FILES: &str = concat!(
    "--abc\r\nContent-Disposition: form-data; name=\"display_title\"\r\n\r\nReport\r\n",
    "--abc\r\nContent-Disposition: form-data; name=\"files[]\"; filename=\"day.zip\"\r\n",
    "Content-Type: application/zip\r\n\r\ndaily-data\r\n",
    "--abc\r\nContent-Disposition: form-data; name=\"files[]\"; filename=\"week.zip\"\r\n",
    "Content-Type: application/zip\r\n\r\nweekly-data\r\n--abc--\r\n"
);

struct Harness {
    app: Router,
    recorded: TestProxyLogging,
    state: Arc<ServerState>,
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

// claude-account-1 is a deployment with its own key on mock A, and the anthropic credentials are mock B's with sk-direct
fn configuration(
    direct: &Serving,
    account: &str,
    retries: u32,
    database: Option<&PostgresFixture>,
) -> (Config, BTreeMap<String, String>) {
    let yaml = format!(
        "general_settings: {{master_key: sk-master}}\nmodel_list:\n  - model_name: claude-account-1\n    model_info: {{id: skill-account-1}}\n    litellm_params: {{model: anthropic/claude-sonnet-4-5, api_key: sk-account-1, api_base: '{account}'}}\nrouter_settings: {{num_retries: {retries}, retry_after: 0}}\n"
    );
    let environment = BTreeMap::from([
        (
            "ANTHROPIC_API_BASE".to_owned(),
            format!("http://{}", direct.address),
        ),
        ("ANTHROPIC_API_KEY".to_owned(), "sk-direct".to_owned()),
    ]);
    let mut config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&yaml)
    .unwrap();
    config.sections.database_urls.config_url = database.map(|db| db.options.url.clone());
    (config, environment)
}

fn harness(
    direct: &Serving,
    account: &str,
    retries: u32,
    database: Option<&PostgresFixture>,
) -> Harness {
    let (config, environment) = configuration(direct, account, retries, database);
    let (executor, mut shared) = executor_and_shared(&config, environment, None);
    let recorded = proxy_logging().unwrap();
    shared.proxy_logging = Arc::clone(&recorded.logging);
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let construction = RouterConstruction::default();
    let handle = &state.shared.router;
    assert!(
        handle
            .install_from_config(&config, false, construction)
            .unwrap()
    );
    Harness {
        app: router(Arc::clone(&state), Router::new(), Router::new()),
        recorded,
        state,
    }
}

fn mock(status: &str, body: &str) -> Serving {
    serve(reply(status, &JSON_HEADERS, body), Duration::ZERO).unwrap()
}

fn account<Answered>(serving: &Serving<Answered>) -> String {
    format!("http://{}", serving.address)
}

fn call(method: &str, path: &str, extra: (&str, &str), body: &'static str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer sk-master")
        .header("content-type", "multipart/form-data; boundary=abc")
        .header(extra.0, extra.1)
        .body(Body::from(body))
        .unwrap()
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let (parts, body) = app.clone().oneshot(request).await.unwrap().into_parts();
    let bytes = to_bytes(body, 0x0001_0000).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    (parts.status, parts.headers, text)
}

async fn finished<Answered>(serving: Serving<Answered>) -> Result<Answered, FixtureError>
where
    Answered: Send + 'static,
{
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || serving.finish());
    tasks.join_next().await.unwrap().unwrap()
}

async fn untouched(serving: Serving) {
    assert!(matches!(
        finished(serving).await,
        Err(FixtureError::NoRequest)
    ));
}

#[tokio::test]
async fn a_list_without_a_model_reaches_the_anthropic_credentials() {
    let direct = mock("200 OK", LIST);
    let routed = mock("200 OK", LIST);
    let harness = harness(&direct, &account(&routed), 0, None);
    let request = call("GET", "/v1/skills", ("x-none", "1"), "");
    let (status, headers, text) = send(&harness.app, request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(headers.get("x-litellm-model-name").is_none());
    assert!(headers.get("x-litellm-model-api-base").is_none());
    let duration = headers["x-litellm-response-duration-ms"].to_str().unwrap();
    assert!(duration.parse::<f64>().unwrap() >= 0.0_f64, "{duration}");
    let sent = finished(direct).await.unwrap();
    assert!(sent.line.starts_with("GET /v1/skills"), "{}", sent.line);
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("x-api-key: sk-direct")
    );
    untouched(routed).await;
}

#[tokio::test]
async fn a_list_with_a_model_reaches_the_deployment_with_its_own_key() {
    let direct = mock("200 OK", LIST);
    let routed = mock("200 OK", LIST);
    let harness = harness(&direct, &account(&routed), 0, None);
    let request = call(
        "GET",
        "/v1/skills?model=claude-account-1",
        ("x-none", "1"),
        "",
    );
    let (status, headers, text) = send(&harness.app, request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(
        headers["x-litellm-model-name"],
        "anthropic/claude-sonnet-4-5"
    );
    let sent = finished(routed).await.unwrap();
    assert!(sent.line.starts_with("GET /v1/skills"), "{}", sent.line);
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("x-api-key: sk-account-1")
    );
    untouched(direct).await;
}

#[tokio::test]
async fn a_create_with_the_model_header_sends_the_files_to_the_deployment() {
    let direct = mock("200 OK", SKILL);
    let routed = mock("200 OK", SKILL);
    let harness = harness(&direct, &account(&routed), 0, None);
    let request = call(
        "POST",
        "/v1/skills",
        ("x-litellm-model", "claude-account-1"),
        FILES,
    );
    let (status, _, text) = send(&harness.app, request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = finished(routed).await.unwrap();
    assert!(sent.body.contains("daily-data"), "{}", sent.body);
    assert!(sent.body.contains("weekly-data"), "{}", sent.body);
    untouched(direct).await;
}

#[tokio::test]
async fn a_get_retries_the_deployment_after_a_500() {
    let direct = mock("200 OK", SKILL);
    let routed = serve_each(vec![
        reply(
            "500 Internal Server Error",
            &JSON_HEADERS,
            r#"{"error":"down"}"#,
        ),
        reply("200 OK", &JSON_HEADERS, SKILL),
    ])
    .unwrap();
    let harness = harness(&direct, &account(&routed), 1, None);
    let request = call(
        "GET",
        "/v1/skills/skill_1?model=claude-account-1",
        ("x-none", "1"),
        "",
    );
    let (status, headers, text) = send(&harness.app, request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(headers["x-litellm-attempted-retries"], "1");
    assert_eq!(
        headers["x-litellm-model-name"],
        "anthropic/claude-sonnet-4-5"
    );
    assert_eq!(finished(routed).await.unwrap().len(), 2);
    untouched(direct).await;
}

#[tokio::test]
async fn a_get_with_an_unknown_model_answers_not_found_and_reaches_no_mock() {
    let direct = mock("200 OK", SKILL);
    let routed = mock("200 OK", SKILL);
    let harness = harness(&direct, &account(&routed), 0, None);
    let request = call(
        "GET",
        "/v1/skills/skill_1?model=nobody",
        ("x-none", "1"),
        "",
    );
    let (status, _, text) = send(&harness.app, request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("/skills/{skill_id}"), "{text}");
    untouched(direct).await;
    untouched(routed).await;
}

#[tokio::test]
async fn a_failing_during_hook_on_create_leaves_both_mocks_untouched() {
    let direct = mock("200 OK", SKILL);
    let routed = mock("200 OK", SKILL);
    let harness = harness(&direct, &account(&routed), 0, None);
    harness.recorded.hooks.set_during(Err(ProxyHookError::Http {
        status: 400,
        detail: "blocked by moderation".to_owned(),
    }));
    let request = call("POST", "/v1/skills", ("x-none", "1"), FILES);
    let (status, _, text) = send(&harness.app, request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    untouched(direct).await;
    untouched(routed).await;
}

#[tokio::test]
async fn a_delete_records_one_unlisted_during_hook_and_one_success_status() {
    let direct = mock("200 OK", DELETED);
    let routed = mock("200 OK", DELETED);
    let harness = harness(&direct, &account(&routed), 0, None);
    let request = call("DELETE", "/v1/skills/skill_1", ("x-none", "1"), "");
    let (status, _, text) = send(&harness.app, request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let calls = harness.recorded.hooks.calls();
    assert_eq!(calls.during, vec![HookCallType::Unlisted("adelete_skill")]);
    let statuses = harness.recorded.statuses.statuses();
    let [(_, status)] = statuses.as_slice() else {
        panic!("one status write, got {}", statuses.len());
    };
    assert!(matches!(status, RequestStatus::Success));
    let sent = finished(direct).await.unwrap();
    assert!(sent.line.starts_with("DELETE /v1/skills/skill_1"));
    untouched(routed).await;
}

#[tokio::test]
async fn a_success_hook_rewrite_and_callback_headers_reach_the_answer() {
    let direct = mock("200 OK", LIST);
    let routed = mock("200 OK", LIST);
    let harness = harness(&direct, &account(&routed), 0, None);
    let rewritten = r#"{"data":[],"next_page":null,"has_more":true}"#;
    let hooks = &harness.recorded.hooks;
    hooks.set_success(Ok(serde_json::from_str(rewritten).unwrap()));
    hooks.set_headers(BTreeMap::from([("x-callback".to_owned(), "1".to_owned())]));
    let request = call("GET", "/v1/skills", ("x-none", "1"), "");
    let (status, headers, text) = send(&harness.app, request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(headers["x-callback"], "1");
    assert!(text.contains("\"has_more\":true"), "{text}");
    finished(direct).await.unwrap();
    untouched(routed).await;
}

#[tokio::test]
async fn the_failure_hook_answer_replaces_a_provider_failure() {
    let direct = mock("500 Internal Server Error", r#"{"error":"down"}"#);
    let routed = mock("200 OK", LIST);
    let harness = harness(&direct, &account(&routed), 0, None);
    harness.recorded.hooks.set_failure(Some(HttpException {
        status: 418,
        detail: "replaced".to_owned(),
    }));
    let request = call("GET", "/v1/skills", ("x-none", "1"), "");
    let (status, _, text) = send(&harness.app, request).await;
    assert_eq!(status.as_u16(), 418, "{text}");
    assert!(text.contains("replaced"), "{text}");
    finished(direct).await.unwrap();
    untouched(routed).await;
}

#[tokio::test]
async fn a_routed_failure_carries_the_deployment_id() {
    let direct = mock("200 OK", SKILL);
    let routed = mock("500 Internal Server Error", r#"{"error":"down"}"#);
    let harness = harness(&direct, &account(&routed), 0, None);
    let request = call(
        "GET",
        "/v1/skills/skill_1?model=claude-account-1",
        ("x-none", "1"),
        "",
    );
    let (status, headers, text) = send(&harness.app, request).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{text}");
    assert_eq!(headers["x-litellm-model-id"], "skill-account-1");
    finished(routed).await.unwrap();
    untouched(direct).await;
}

#[tokio::test]
async fn an_unregistered_agent_model_answers_bad_request_and_reaches_no_mock() {
    let direct = mock("200 OK", LIST);
    let routed = mock("200 OK", LIST);
    let harness = harness(&direct, &account(&routed), 0, None);
    let request = call("GET", "/v1/skills?model=a2a/missing", ("x-none", "1"), "");
    let (status, _, text) = send(&harness.app, request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    untouched(direct).await;
    untouched(routed).await;
}

struct Passthrough;

impl DeploymentLookup for Passthrough {
    fn deployments_for(&self, _model_name: &str) -> Vec<JsonValue> {
        Vec::new()
    }
}

#[async_trait]
impl MessagesRouting for Passthrough {
    fn all_blocked(&self, _model: &str, _team: Option<&str>) -> bool {
        false
    }

    fn map_team_model(&self, _model: Option<&str>, _team: &str) -> Option<String> {
        None
    }

    fn is_recognized_model(&self, model: &str) -> bool {
        assert_eq!(model, "unlisted");
        false
    }

    fn model_names_has(&self, _model: &str) -> bool {
        false
    }

    fn team_public_model_names_has(&self, _model: &str) -> bool {
        false
    }

    fn pass_through_all_models(&self) -> bool {
        true
    }

    fn has_default_or_pattern(&self) -> bool {
        panic!("passthrough precedes wildcard routing")
    }

    fn is_deployment_name(&self, _model: &str) -> bool {
        panic!("passthrough precedes deployment lookup")
    }

    async fn route_call(
        &self,
        _data: Object,
        _specific_deployment: bool,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        panic!("a passthrough call must reach the direct provider")
    }

    async fn a2a_agent(&self, _data: Object) -> Option<Result<MessagesOutcome, MessagesCallError>> {
        panic!("passthrough precedes agent routing")
    }
}

#[rstest]
#[case::unrecognized(false, StatusCode::BAD_REQUEST)]
#[case::passthrough(true, StatusCode::OK)]
#[tokio::test]
async fn passthrough_lists_skills_without_a_deployment_model_name(
    #[case] enabled: bool,
    #[case] expected: StatusCode,
) {
    let direct = mock("200 OK", LIST);
    let routed = mock("200 OK", LIST);
    let harness = harness(&direct, &account(&routed), 0, None);
    let state = &harness.state;
    let mut processor = SkillProcessor::new(state);
    if enabled {
        processor.routing = |_, _, _, _, _| Some(Arc::new(Passthrough));
    }
    let reads = mount(
        state,
        ApiLimits::default(),
        processor,
        SkillSearch::new(state),
    );
    let mut request = call("GET", "/v1/skills?model=unlisted", ("x-none", "1"), "");
    request.extensions_mut().insert(master_caller());
    let (status, headers, text) = send(&reads, request).await;
    assert_eq!(status, expected, "{text}");
    if enabled {
        assert!(!headers.contains_key("x-litellm-model-name"));
        let sent = finished(direct).await.unwrap();
        assert!(sent.line.starts_with("GET /v1/skills"));
    } else {
        untouched(direct).await;
    }
    untouched(routed).await;
}

// a key that is no proxy admin and may use the agent with id allowed
const GRANTS: &str = r#"{"user_id":"alice","object_permission":{"object_permission_id":"perm","agents":["allowed"]}}"#;

// registers the support agent under this id at the agent mock, then lists its skills as the key above
async fn agent_list(
    harness: &Harness,
    agent_id: &str,
    agent: &Serving,
) -> (StatusCode, HeaderMap, String) {
    let row = format!(
        r#"{{"agent_id":"{agent_id}","agent_name":"support","agent_card_params":{{"url":"http://{}/agent"}}}}"#,
        agent.address
    );
    let registry = &harness.state.shared.agents.registry;
    registry.register_agent(serde_json::from_str::<AgentResponse>(&row).unwrap());
    let mut request = call("GET", "/v1/skills?model=a2a/support", ("x-none", "1"), "");
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(GRANTS).unwrap()));
    request.extensions_mut().insert(key.unwrap());
    let state = &harness.state;
    let reads = mount(
        state,
        ApiLimits::default(),
        SkillProcessor::new(state),
        SkillSearch::new(state),
    );
    send(&reads, request).await
}

#[rstest]
#[case::allowed("allowed", StatusCode::OK)]
#[case::forbidden("denied", StatusCode::FORBIDDEN)]
#[tokio::test]
async fn an_agent_list_reaches_the_agent_url_only_for_a_key_that_may_use_it(
    #[case] agent_id: &str,
    #[case] expected: StatusCode,
) {
    let direct = mock("200 OK", LIST);
    let routed = mock("200 OK", LIST);
    let agent = mock("200 OK", LIST);
    let harness = harness(&direct, &account(&routed), 0, None);
    let (status, headers, text) = agent_list(&harness, agent_id, &agent).await;
    assert_eq!(status, expected, "{text}");
    if expected == StatusCode::OK {
        // a direct call with a model names no deployment, so no model name is made up for it
        assert!(headers.get("x-litellm-model-name").is_none());
        let sent = finished(agent).await.unwrap();
        assert!(
            sent.line.starts_with("GET /agent/v1/skills"),
            "{}",
            sent.line
        );
        assert!(
            sent.head
                .to_ascii_lowercase()
                .contains("x-api-key: sk-direct")
        );
    } else {
        untouched(agent).await;
    }
    untouched(direct).await;
    untouched(routed).await;
}

#[tokio::test]
async fn a_hosted_list_without_a_model_answers_from_the_store_with_its_duration() {
    let url = Environment::parse_from(["pipeline"])
        .url
        .map(SecretString::from);
    let schema = vec![from_utf8(SCHEMA_UPDATE.bytes).unwrap().to_owned()];
    let mut task = PostgresFixture::provision_with_statements(url.as_ref(), schema);
    let fixture = task.resolve().await.unwrap();
    let direct = mock("200 OK", LIST);
    let routed = mock("200 OK", LIST);
    let harness = harness(&direct, &account(&routed), 0, Some(&fixture));
    let hosted = "/v1/skills?custom_llm_provider=litellm_proxy";
    let (status, headers, text) =
        send(&harness.app, call("GET", hosted, ("x-none", "1"), "")).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains(r#""data":[]"#), "{text}");
    assert!(headers.get("x-litellm-model-name").is_none());
    assert!(headers.get("x-litellm-model-api-base").is_none());
    let duration = headers["x-litellm-response-duration-ms"].to_str().unwrap();
    assert!(duration.parse::<f64>().unwrap() >= 0.0_f64, "{duration}");
    untouched(direct).await;
    untouched(routed).await;
    drop(harness);
    fixture.close_async().await.unwrap();
}
