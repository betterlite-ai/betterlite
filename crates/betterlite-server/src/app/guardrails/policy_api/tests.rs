#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse as _, Response};
use axum::{Json, Router, serve};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_guardrails::guardrail_registry::handler::locked::initialize_guardrail;
use betterlite_openai::chat::{ChatRequest, MessageContent, Role};
use betterlite_policy::competitor_enrich::prompts::build_variations_prompt;
use betterlite_policy::records::db::PolicyListDBResponse;
use betterlite_policy::records::inspection::{
    PolicyInfoResponse, PolicyListResponse, PolicyTestResponse,
};
use betterlite_policy::validation::types::PolicyValidationResponse;
use betterlite_streaming::passthrough_reconstruction::events::{
    RawSseChunk, split_sse_chunk_into_events,
};
use rstest::rstest;
use serde::Deserialize;
use subtle::ConstantTimeEq as _;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{GuardrailRouteState, mount};
use crate::app::guardrails::policy_mount;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::auth::route_match::admit;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::router;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const ENRICH: &str = "/policy/templates/enrich";
const STREAM: &str = "/policy/templates/enrich/stream";
const DISCOVER: &str = r#"{"template_id":"aviation-operations-security","parameters":{"brand_name":"Example Air"},"model":"airlines"}"#;
const SUPPLIED: &str = r#"{"template_id":"aviation-operations-security","parameters":{"brand_name":"Example Air"},"competitors":["Skyline"]}"#;
const REFINE: &str = r#"{"template_id":"aviation-operations-security","parameters":{"brand_name":"Example Air"},"competitors":["Skyline"],"instruction":"Add regional airlines"}"#;
const ROUTER_ERROR: &str =
    "data: {\"type\":\"error\",\"message\":\"LLM router not initialized\"}\n\n";

fn server(source: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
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
    to_bytes(response.into_body(), 0x0010_0000).await.unwrap()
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
    let app = router(server(""), Router::new(), Router::new());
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
    let state = server("");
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
    initialize_guardrail(
        runtime.handler(),
        entry,
        GuardrailDefinitionLocation::Config,
    )
    .await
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
    let state = server(POLICY);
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
    let state = server(POLICY);
    let app = application(&state);
    load_policy(&state).await;
    let list: PolicyListResponse =
        serde_json::from_slice(&success(&app, "/policy/list", "").await).unwrap();
    assert_eq!(list.policies["sample"].resolved_guardrails, ["tools"]);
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
    let state = server("");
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
    let app = application(&server(""));
    let response = send(&app, STREAM, r#"{"template_id":"unknown","parameters":{}}"#).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    assert!(!response.headers().contains_key(header::CACHE_CONTROL));
    assert!(!response.headers().contains_key("x-accel-buffering"));
}

const DISCOVERED: &str = "Skyline\nAeroJet\n";
const VARIATIONS: &str = "Skyline: Sky Line, Skyliner\nAeroJet: Aero Jet";

struct Provider {
    requests: Vec<ChatRequest>,
    replies: VecDeque<Response>,
}

async fn answer(
    State(provider): State<Arc<Mutex<Provider>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Json(chat): Json<ChatRequest>,
) -> Response {
    let mut script = provider.lock().unwrap();
    script.requests.push(chat);
    if method != Method::POST || uri.path() != "/v1/chat/completions" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let authorization = headers.get_all(header::AUTHORIZATION);
    let mut values = authorization.iter();
    let valid = values
        .next()
        .is_some_and(|value| bool::from(value.as_bytes().ct_eq(b"Bearer oracle-key")));
    if !valid || values.next().is_some() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    script
        .replies
        .pop_front()
        .unwrap_or_else(|| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_airlines(
    discovery: Response,
) -> (Arc<ServerState>, Arc<Mutex<Provider>>, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let state = airline_state(listener.local_addr().unwrap());
    let provider = Arc::new(Mutex::new(Provider {
        requests: Vec::new(),
        replies: VecDeque::from([discovery, completion(VARIATIONS)]),
    }));
    let app = Router::new()
        .fallback(answer)
        .with_state(Arc::clone(&provider));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        serve(listener, app).await.unwrap();
    });
    (state, provider, tasks)
}

// the airlines deployment on the local provider; OPENAI_BASE_URL points at its /wrong path, so a call past the deployment fails there
fn airline_state(address: SocketAddr) -> Arc<ServerState> {
    let source = format!(
        "general_settings: {{master_key: oracle-master}}\nmodel_list:\n  - model_name: airlines\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{address}/v1\n      api_key: oracle-key\nrouter_settings:\n  num_retries: 0\n"
    );
    let environment = BTreeMap::from([
        (
            String::from("OPENAI_BASE_URL"),
            format!("http://{address}/wrong"),
        ),
        (
            String::from("OPENAI_API_KEY"),
            String::from("environment-key"),
        ),
        (String::from("MAX_COMPETITOR_NAMES"), String::from("1")),
        (
            String::from("COMPETITOR_LLM_TEMPERATURE"),
            String::from("0.7"),
        ),
    ]);
    state_from(&source, &environment)
}

// a second choice rides on every answer, and its text must never reach the result
fn completion(content: &str) -> Response {
    let text = serde_json::to_string(content).unwrap();
    let body = format!(
        r#"{{"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"gpt-4o","choices":[{{"index":0,"message":{{"role":"assistant","content":{text}}},"finish_reason":"stop"}},{{"index":1,"message":{{"role":"assistant","content":"Decoy Air\nSkyline: Decoy"}},"finish_reason":"stop"}}]}}"#
    );
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

fn streamed(parts: &[&str]) -> Response {
    let mut frames: Vec<String> = parts
        .iter()
        .map(|part| {
            let text = serde_json::to_string(part).unwrap();
            format!(
                "data: {{\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-4o\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{text}}},\"finish_reason\":null}},{{\"index\":1,\"delta\":{{\"content\":\"Decoy Air\\n\"}},\"finish_reason\":null}}]}}\n\n"
            )
        })
        .collect();
    frames.push(String::from("data: [DONE]\n\n"));
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        frames.concat(),
    )
        .into_response()
}

fn variations() -> BTreeMap<String, Vec<String>> {
    let spellings = vec![String::from("Sky Line"), String::from("Skyliner")];
    BTreeMap::from([(String::from("Skyline"), spellings)])
}

fn user_prompt(call: &ChatRequest, stream: bool) -> &str {
    assert_eq!(call.model.as_deref(), Some("gpt-4o"));
    let temperature = call.temperature.as_ref().map(ToString::to_string);
    assert_eq!(temperature.as_deref(), Some("0.7"));
    assert_eq!(call.stream, stream);
    let [message] = call.messages.as_slice() else {
        panic!("expected one message");
    };
    assert_eq!(message.role, Role::User);
    let Some(MessageContent::Text(prompt)) = &message.content else {
        panic!("expected a text prompt");
    };
    prompt
}

fn assert_calls(state: &ServerState, requests: &[ChatRequest], streaming: bool) {
    let [discovery, spellings] = requests else {
        panic!("expected two provider calls, got {}", requests.len());
    };
    let prompt = user_prompt(discovery, streaming);
    assert!(prompt.contains("direct competitors of Example Air in the airline industry"));
    assert_eq!(
        user_prompt(spellings, false),
        build_variations_prompt(&[String::from("Skyline")])
    );
    // Both attempts must be visible to the same completion the chat routes use.
    let shared = state.shared.router_completion.get().unwrap();
    let counts = shared.completion.counters.lock().unwrap();
    assert_eq!(counts.len(), 1);
    assert_eq!(counts.values().next().unwrap().success, 2);
}

#[tokio::test]
async fn enrichment_uses_deployment() {
    let (state, provider, mut tasks) = serve_airlines(completion(DISCOVERED)).await;
    assert!(install_router(&state, false));
    let app = application(&state);
    let enriched: Enriched =
        serde_json::from_slice(&success(&app, ENRICH, DISCOVER).await).unwrap();
    assert_eq!(enriched.competitors, ["Skyline"]);
    assert_eq!(enriched.competitor_variations, variations());
    tasks.shutdown().await;
    assert_calls(&state, &provider.lock().unwrap().requests, false);
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum EnrichmentEvent {
    Competitor { name: String },
    Status { message: String },
    Done(Enriched),
}

fn assert_events(body: &[u8]) {
    let frames = split_sse_chunk_into_events(&RawSseChunk::Bytes(body.to_vec())).unwrap();
    let events: Vec<EnrichmentEvent> = frames
        .iter()
        .filter(|frame| !frame.starts_with(':'))
        .map(|frame| serde_json::from_str(frame.strip_prefix("data: ").unwrap()).unwrap())
        .collect();
    let [
        EnrichmentEvent::Competitor { name },
        EnrichmentEvent::Status {
            message: generating,
        },
        EnrichmentEvent::Status { message: building },
        EnrichmentEvent::Done(done),
    ] = events.as_slice()
    else {
        panic!("expected one competitor, two statuses and a done event");
    };
    assert_eq!(name, "Skyline");
    assert_eq!(
        generating,
        "Generating alternate spellings for 1 competitors..."
    );
    assert_eq!(
        building,
        "Building guardrail definitions with 2 variations..."
    );
    assert_eq!(done.competitors, ["Skyline"]);
    assert_eq!(done.competitor_variations, variations());
}

#[tokio::test]
async fn router_reload_is_observed() {
    let stream_reply = streamed(&["Sky", "line\nAero", "Jet\n"]);
    let (state, provider, mut tasks) = serve_airlines(stream_reply).await;
    let app = application(&state);
    assert_eq!(success(&app, STREAM, DISCOVER).await, ROUTER_ERROR);
    assert!(provider.lock().unwrap().requests.is_empty());
    assert!(install_router(&state, false));
    let response = send(&app, STREAM, DISCOVER).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "text/event-stream; charset=utf-8"
    );
    assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
    assert_eq!(headers["x-accel-buffering"], "no");
    let body = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    assert_events(&body);
    tasks.shutdown().await;
    assert_calls(&state, &provider.lock().unwrap().requests, true);
}
