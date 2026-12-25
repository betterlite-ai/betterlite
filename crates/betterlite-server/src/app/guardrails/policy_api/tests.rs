#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_guardrails::guardrail_registry::handler::locked::initialize_guardrail;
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
