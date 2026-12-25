#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_guardrails::guardrail_registry::handler::locked::initialize_guardrail;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as ProviderRequest;
use betterlite_http_fixture::server::serve_each;
use betterlite_openai::chat::{ChatRequest, MessageContent, Role};
use betterlite_policy::competitor_enrich::prompts::build_variations_prompt;
use betterlite_policy::records::db::PolicyListDBResponse;
use betterlite_policy::records::inspection::{
    PolicyInfoResponse, PolicyListResponse, PolicyTestResponse,
};
use betterlite_policy::validation::types::PolicyValidationResponse;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::{GuardrailRouteState, mount};
use crate::app::guardrails::policy_mount;
use crate::app::inference::router_completion::tests::state_from;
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
        (String::from("MAX_COMPETITOR_NAMES"), String::from("1")),
        (
            String::from("COMPETITOR_LLM_TEMPERATURE"),
            String::from("0.7"),
        ),
    ]);
    state_from(&source, &environment)
}

fn install(state: &ServerState) {
    let construction = RouterConstruction::default();
    let router = &state.shared.router;
    assert!(
        router
            .install_from_config(&state.config, false, construction)
            .unwrap()
    );
}

// a second choice rides on every answer, and its text must never reach the result
fn completion(content: &str) -> Vec<u8> {
    let text = serde_json::to_string(content).unwrap();
    let body = format!(
        r#"{{"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"gpt-4o","choices":[{{"index":0,"message":{{"role":"assistant","content":{text}}},"finish_reason":"stop"}},{{"index":1,"message":{{"role":"assistant","content":"Decoy Air\nSkyline: Decoy"}},"finish_reason":"stop"}}]}}"#
    );
    reply("200 OK", &[("content-type", "application/json")], &body)
}

fn streamed(parts: &[&str]) -> Vec<u8> {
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
    reply(
        "200 OK",
        &[("content-type", "text/event-stream")],
        &frames.concat(),
    )
}

fn variations() -> BTreeMap<String, Vec<String>> {
    let spellings = vec![String::from("Sky Line"), String::from("Skyliner")];
    BTreeMap::from([(String::from("Skyline"), spellings)])
}

// one call through the airlines deployment: its base and key, its own model, the configured temperature and one user message
fn user_prompt(sent: &ProviderRequest, stream: bool) -> String {
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer oracle-key"), "{head}");
    let call: ChatRequest = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(call.model.as_deref(), Some("gpt-4o"));
    let temperature = call.temperature.as_ref().map(ToString::to_string);
    assert_eq!(temperature.as_deref(), Some("0.7"));
    assert_eq!(call.stream, stream);
    let [message] = call.messages.as_slice() else {
        panic!("one message: {}", sent.body);
    };
    assert_eq!(message.role, Role::User);
    let Some(MessageContent::Text(prompt)) = &message.content else {
        panic!("a text prompt: {}", sent.body);
    };
    prompt.clone()
}

#[tokio::test]
async fn enrichment_uses_deployment() {
    let upstream = serve_each(vec![completion(DISCOVERED), completion(VARIATIONS)]).unwrap();
    let state = airline_state(upstream.address);
    install(&state);
    let app = application(&state);
    let enriched: Enriched =
        serde_json::from_slice(&success(&app, ENRICH, DISCOVER).await).unwrap();
    assert_eq!(enriched.competitors, ["Skyline"]);
    assert_eq!(enriched.competitor_variations, variations());
    let sent = upstream.finish().unwrap();
    let [discovery, spellings] = sent.as_slice() else {
        panic!("two provider calls, got {}", sent.len());
    };
    user_prompt(discovery, false);
    let prompt = user_prompt(spellings, false);
    assert_eq!(prompt, build_variations_prompt(&[String::from("Skyline")]));
}

#[tokio::test]
async fn router_reload_is_observed() {
    let streamed_names = streamed(&["Sky", "line\nAero", "Jet\n"]);
    let upstream = serve_each(vec![streamed_names, completion(VARIATIONS)]).unwrap();
    let state = airline_state(upstream.address);
    let app = application(&state);
    assert_eq!(success(&app, STREAM, DISCOVER).await, ROUTER_ERROR);
    install(&state);
    let response = send(&app, STREAM, DISCOVER).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    let content_type = headers[header::CONTENT_TYPE].to_str().unwrap();
    assert!(
        content_type.starts_with("text/event-stream"),
        "{content_type}"
    );
    assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
    assert_eq!(headers["x-accel-buffering"], "no");
    let body = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    let events: Vec<&str> = text
        .split("\n\n")
        .filter_map(|frame| frame.strip_prefix("data: "))
        .collect();
    let named: Vec<&str> = events
        .iter()
        .copied()
        .filter(|event| event.starts_with(r#"{"type":"competitor""#))
        .collect();
    assert_eq!(named, [r#"{"type":"competitor","name":"Skyline"}"#]);
    let last = events.last().unwrap();
    assert!(last.starts_with(r#"{"type":"done""#), "{text}");
    let done: Enriched = serde_json::from_str(last).unwrap();
    assert_eq!(done.competitors, ["Skyline"]);
    assert_eq!(done.competitor_variations, variations());
    let sent = upstream.finish().unwrap();
    let [discovery, spellings] = sent.as_slice() else {
        panic!("two provider calls, got {}", sent.len());
    };
    user_prompt(discovery, true);
    let prompt = user_prompt(spellings, false);
    assert_eq!(prompt, build_variations_prompt(&[String::from("Skyline")]));
}
