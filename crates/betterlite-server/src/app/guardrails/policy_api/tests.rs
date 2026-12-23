#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::State;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_openai::chat::{ChatRequest, MessageContent, Role};
use betterlite_policy::competitor_enrich::prompts::build_variations_prompt;
use betterlite_policy::records::db::PolicyListDBResponse;
use betterlite_policy::records::inspection::{
    PolicyInfoResponse, PolicyListResponse, PolicyTestResponse,
};
use betterlite_policy::validation::types::PolicyValidationResponse;
use rstest::rstest;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{GuardrailRouteState, mount};
use crate::app::guardrails::policy_mount;
use crate::auth::route_match::admit;
use crate::routes::key_auth::with_key_auth;
use crate::routes::router;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const ENRICH: &str = "/policy/templates/enrich";
const STREAM: &str = "/policy/templates/enrich/stream";
const DISCOVER: &str = r#"{"template_id":"aviation-operations-security","parameters":{"brand_name":"Example Air"},"model":"airlines"}"#;
const SUPPLIED: &str = r#"{"template_id":"aviation-operations-security","parameters":{"brand_name":"Example Air"},"competitors":["Skyline"]}"#;
const REFINE: &str = r#"{"template_id":"aviation-operations-security","parameters":{"brand_name":"Example Air"},"competitors":["Skyline"],"instruction":"Add regional airlines"}"#;
const ROUTER_ERROR: &str =
    "data: {\"type\":\"error\",\"message\":\"LLM router not initialized\"}\n\n";

fn server(source: &str, lookup: BTreeMap<String, String>) -> Arc<ServerState> {
    let config = ConfigLoader { lookup }
        .load(&format!(
            "general_settings: {{master_key: oracle-master}}\n{source}"
        ))
        .unwrap();
    state_for(&config)
}

fn application(state: &Arc<ServerState>) -> Router {
    let routes = GuardrailRouteState::new(state);
    let crud = policy_mount::mount(Router::new(), state, &routes);
    with_key_auth(mount(crud, state, &routes), state)
}

async fn send(app: &Router, path: &str, body: &'static str) -> Response {
    let method = if body.is_empty() {
        Method::GET
    } else {
        Method::POST
    };
    let request = Request::builder()
        .uri(path)
        .method(method)
        .header(header::AUTHORIZATION, "Bearer oracle-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    app.clone().oneshot(request).await.unwrap()
}

async fn success(app: &Router, path: &str, body: &'static str) -> Bytes {
    let response = send(app, path, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    to_bytes(response.into_body(), 1_048_576).await.unwrap()
}

#[rstest]
#[case::validate(Method::POST, "/policy/validate")]
#[case::list(Method::GET, "/policy/list")]
#[case::info(Method::GET, "/policy/info/example")]
#[case::matches(Method::POST, "/policy/test")]
#[case::resolve(Method::POST, "/policies/resolve")]
#[case::enrich(Method::POST, ENRICH)]
#[case::stream(Method::POST, STREAM)]
#[tokio::test]
async fn mounted_paths_require_auth(#[case] method: Method, #[case] path: &str) {
    let app = router(server("", BTreeMap::new()), Router::new(), Router::new());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[rstest]
#[case::version("/v1/policy/list")]
#[case::openai("/openai/v1/policy/templates/enrich")]
#[case::provider("/anthropic/policy/info/sample")]
#[case::extra_segment("/policy/info/sample/extra")]
#[case::unknown("/policy/other")]
#[tokio::test]
async fn unrelated_paths_are_absent(#[case] path: &str) {
    let state = server("", BTreeMap::new());
    let app = mount(Router::new(), &state, &GuardrailRouteState::new(&state));
    assert_eq!(send(&app, path, "").await.status(), StatusCode::NOT_FOUND);
}

const POLICY: &str = "
guardrails:
  - guardrail_name: tools
    guardrail_id: fixed
    litellm_params: {guardrail: tool_policy, mode: pre_call}
policies:
  sample:
    guardrails: {add: [tools]}
policy_attachments:
  - policy: sample
    scope: '*'
";

async fn load_policy(state: &ServerState) {
    let sections = &state.config.sections;
    let entry = sections
        .guardrail_params
        .guardrails
        .first()
        .unwrap()
        .clone();
    let runtime = &state.shared.guardrails.runtime;
    runtime
        .handler()
        .write()
        .await
        .initialize_guardrail(entry, GuardrailDefinitionLocation::Config)
        .unwrap();
    state
        .shared
        .policies
        .init_policies(&sections.policy_engine)
        .await
        .unwrap();
}

#[tokio::test]
async fn selector_reads_the_mounted_area() {
    let state = server(POLICY, BTreeMap::new());
    load_policy(&state).await;
    let app = router(state, Router::new(), Router::new());
    let list: PolicyListDBResponse =
        serde_json::from_slice(&success(&app, "/policies/list", "").await).unwrap();
    let [selected] = list.policies.as_slice() else {
        panic!("expected the configured policy");
    };
    assert_eq!(selected.policy_name, "sample");
    let path = format!("/policy/info/{}", selected.policy_name);
    let info: PolicyInfoResponse = serde_json::from_slice(&success(&app, &path, "").await).unwrap();
    assert_eq!(info.policy_name, selected.policy_name);
    assert_eq!(info.resolved_guardrails, ["tools"]);
}

#[tokio::test]
async fn inspection_uses_shared_runtime() {
    let state = server(POLICY, BTreeMap::new());
    let app = application(&state);
    load_policy(&state).await;
    let list: PolicyListResponse =
        serde_json::from_slice(&success(&app, "/policy/list", "").await).unwrap();
    assert_eq!(
        list.policies.get("sample").unwrap().resolved_guardrails,
        ["tools"]
    );
    let info: PolicyInfoResponse =
        serde_json::from_slice(&success(&app, "/policy/info/sample", "").await).unwrap();
    assert_eq!(info.policy_name, "sample");
    assert_eq!(info.resolved_guardrails, ["tools"]);
    let matches: PolicyTestResponse =
        serde_json::from_slice(&success(&app, "/policy/test", "{}").await).unwrap();
    assert_eq!(matches.matching_policies, ["sample"]);
    assert_eq!(matches.resolved_guardrails, ["tools"]);
    let body = r#"{"policies":{"example":{"guardrails":{"add":["tools","missing"]}}}}"#;
    let report: PolicyValidationResponse =
        serde_json::from_slice(&success(&app, "/policy/validate", body).await).unwrap();
    assert!(!report.valid);
    assert_eq!(report.errors.len(), 1);
    assert_eq!(
        report.errors.first().unwrap().value.as_deref(),
        Some("missing")
    );
}

#[derive(Deserialize)]
struct Enriched {
    competitors: Vec<String>,
    competitor_variations: BTreeMap<String, Vec<String>>,
}

#[test]
fn admission_requires_a_known_path() {
    admit("/policy/info/sample", "GET").unwrap();
    admit("/policy/other", "POST").unwrap_err();
    admit("/policy/info/sample/extra", "GET").unwrap_err();
}

#[tokio::test]
async fn no_router_still_mounts() {
    let state = server("", BTreeMap::new());
    assert!(state.shared.router.get().is_none());
    let app = application(&state);
    let list: PolicyListResponse =
        serde_json::from_slice(&success(&app, "/policy/list", "").await).unwrap();
    assert!(list.policies.is_empty());
    let resolve = send(&app, "/policies/resolve?force_sync=true", "{}").await;
    assert_eq!(resolve.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let detail = to_bytes(resolve.into_body(), 1024).await.unwrap();
    assert_eq!(&*detail, br#"{"detail":"Database not connected"}"#);
    let discovery: Enriched =
        serde_json::from_slice(&success(&app, ENRICH, DISCOVER).await).unwrap();
    assert!(discovery.competitors.is_empty());
    assert!(discovery.competitor_variations.is_empty());
    let supplied: Enriched =
        serde_json::from_slice(&success(&app, ENRICH, SUPPLIED).await).unwrap();
    assert_eq!(supplied.competitors, ["Skyline"]);
    assert!(supplied.competitor_variations.is_empty());
    assert_eq!(success(&app, STREAM, DISCOVER).await, ROUTER_ERROR);
    let expected =
        format!("data: {{\"type\":\"competitor\",\"name\":\"Skyline\"}}\n\n{ROUTER_ERROR}");
    assert_eq!(success(&app, STREAM, REFINE).await, expected);
}

#[tokio::test]
async fn stream_checks_template_first() {
    let app = application(&server("", BTreeMap::new()));
    let response = send(&app, STREAM, r#"{"template_id":"unknown","parameters":{}}"#).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    assert!(!response.headers().contains_key(header::CACHE_CONTROL));
    assert!(!response.headers().contains_key("x-accel-buffering"));
}

type Calls = Arc<Mutex<Vec<ChatRequest>>>;

const CHUNKS: &str = concat!(
    "data: {\"id\":\"one\",\"created\":1,\"model\":\"gpt-4o\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n",
    "data: {\"id\":\"one\",\"created\":1,\"model\":\"gpt-4o\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Sky\"}},{\"index\":1,\"delta\":{\"content\":\"Other\"}}]}\n\n",
    "data: {\"id\":\"one\",\"created\":1,\"model\":\"gpt-4o\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"line\\nWest Air\"}}]}\n\n",
    "data: {\"id\":\"one\",\"created\":1,\"model\":\"gpt-4o\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n"
);
const NAMES: &str = r#"{"id":"one","created":1,"model":"gpt-4o","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"Skyline\nWest Air"},"finish_reason":"stop"},{"index":1,"message":{"role":"assistant","content":"Other"},"finish_reason":"stop"}]}"#;
const VARIATIONS: &str = r#"{"id":"two","created":2,"model":"gpt-4o","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"Skyline: Sky Line"},"finish_reason":"stop"}]}"#;

async fn provider(State(calls): State<Calls>, Json(chat): Json<ChatRequest>) -> Response {
    let mut requests = calls.lock().await;
    let reply = if chat.stream {
        ("text/event-stream", CHUNKS)
    } else if requests.is_empty() {
        ("application/json", NAMES)
    } else {
        ("application/json", VARIATIONS)
    };
    requests.push(chat);
    drop(requests);
    ([(header::CONTENT_TYPE, reply.0)], reply.1).into_response()
}

async fn deployment(tasks: &mut JoinSet<()>) -> (Arc<ServerState>, Calls) {
    let calls = Calls::default();
    let upstream = Router::new()
        .route("/v1/chat/completions", post(provider))
        .with_state(Arc::clone(&calls));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tasks.spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });
    let config = format!(
        "model_list:
  - model_name: airlines
    litellm_params:
      model: openai/gpt-4o
      api_base: http://{address}/v1
      api_key: oracle-key
router_settings: {{num_retries: 0}}
"
    );
    let environment = BTreeMap::from([
        // A call that ignores the deployment must also stay on the local fixture.
        (
            "OPENAI_BASE_URL".to_owned(),
            format!("http://{address}/wrong"),
        ),
        ("MAX_COMPETITOR_NAMES".to_owned(), "1".to_owned()),
        ("COMPETITOR_LLM_TEMPERATURE".to_owned(), "0.7".to_owned()),
    ]);
    (server(&config, environment), calls)
}

fn install(state: &ServerState) {
    let handle = &state.shared.router;
    assert!(
        handle
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
}

fn prompt(chat: &ChatRequest) -> &str {
    assert_eq!(chat.model.as_deref(), Some("gpt-4o"));
    assert_eq!(chat.temperature.as_ref().unwrap().to_string(), "0.7");
    assert_eq!(chat.messages.len(), 1);
    let message = chat.messages.first().unwrap();
    assert_eq!(message.role, Role::User);
    let Some(MessageContent::Text(text)) = &message.content else {
        panic!("missing user text");
    };
    text
}

async fn assert_calls(calls: &Calls, streamed: bool) {
    let sent = calls.lock().await;
    let [discovery, variations] = sent.as_slice() else {
        panic!("expected discovery and variations");
    };
    assert_eq!(discovery.stream, streamed);
    assert!(prompt(discovery).contains("direct competitors of Example Air"));
    assert!(!variations.stream);
    assert_eq!(
        prompt(variations),
        build_variations_prompt(&["Skyline".to_owned()])
    );
}

#[tokio::test]
async fn enrichment_uses_deployment() {
    let mut tasks = JoinSet::new();
    let (state, calls) = deployment(&mut tasks).await;
    install(&state);
    let app = application(&state);
    let result: Enriched = serde_json::from_slice(&success(&app, ENRICH, DISCOVER).await).unwrap();
    assert_eq!(result.competitors, ["Skyline"]);
    assert_eq!(
        result
            .competitor_variations
            .get("Skyline")
            .unwrap()
            .as_slice(),
        ["Sky Line"]
    );
    assert_calls(&calls, false).await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn router_reload_is_observed() {
    let mut tasks = JoinSet::new();
    let (state, calls) = deployment(&mut tasks).await;
    let app = application(&state);
    assert_eq!(success(&app, STREAM, DISCOVER).await, ROUTER_ERROR);
    assert!(calls.lock().await.is_empty());
    install(&state);
    let response = send(&app, STREAM, DISCOVER).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "text/event-stream; charset=utf-8"
    );
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-cache");
    assert_eq!(headers.get("x-accel-buffering").unwrap(), "no");
    let bytes = to_bytes(response.into_body(), 1_048_576).await.unwrap();
    let events = str::from_utf8(&bytes).unwrap();
    assert!(events.starts_with("data: {\"type\":\"competitor\",\"name\":\"Skyline\"}\n\n"));
    assert!(!events.contains("West Air"));
    assert!(events.contains(r#""type":"done""#));
    assert!(events.contains(r#""competitor_variations":{"Skyline":["Sky Line"]}"#));
    assert_calls(&calls, true).await;
    tasks.shutdown().await;
}
