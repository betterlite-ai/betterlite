mod deps;
mod intake;
mod speech;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_error::openai::body::OpenaiErrorBody;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use crate::routes::tests::{router, state_for};
use crate::state::ServerState;

const MASTER_KEY: &str = "sk-aws-routes-master";
const MASTER: &str = "general_settings:\n  master_key: sk-aws-routes-master\n";
const AGENT_ENDPOINT: &str = "/bedrock/agents/registration-agent/sessions";
const OPERATION_PATH: &str = "/comprehendmedical/DetectPHI";
const SDK_PATH: &str = "/comprehendmedical";
const AGENT_RUNTIME_SETTING: &str = "disable_bedrock_agent_runtime_passthrough";
const DISABLED: &str = "bedrock-agent-runtime pass-through is disabled on this proxy.";
const STREAM_MEMBER: &str = "'stream' is not a Comprehend Medical request member";
const MISSING_REGION: &str = "AWS region not found. Set AWS_REGION_NAME in the proxy environment.";
const SDK_TARGET: &str =
    "Expected an X-Amz-Target header of the form ComprehendMedical_20181030.<Operation>";
const UNSUPPORTED: &str = "Unsupported Comprehend Medical operation: DetectNothing. Supported operations: DetectEntitiesV2, DetectPHI, InferICD10CM, InferRxNorm, InferSNOMEDCT";
const BEDROCK_ALLOW: &str = "GET, POST, PUT, DELETE, PATCH";
// a host with a space fails the agent-runtime URL right after the gate, before the body read, signing or any network
const BROKEN_REGION: &[(&str, &str)] = &[("AWS_REGION_NAME", "bad region")];

#[derive(Deserialize)]
struct Detail<T = String> {
    detail: T,
}

#[derive(Deserialize)]
struct ModelError {
    error: String,
}

#[derive(Deserialize)]
struct Denial {
    error: OpenaiErrorBody,
}

struct Reply {
    status: StatusCode,
    allow: Option<String>,
    body: Vec<u8>,
}

fn loaded(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

fn booted(state: &Arc<ServerState>) -> Router {
    router(Arc::clone(state), Router::new(), Router::new())
}

async fn live(state: &Arc<ServerState>, variables: &[(&str, &str)]) {
    *state.shared.live_secrets.environment.lock().await = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
}

async fn call(app: Router, method: &str, path: &str, target: Option<&str>, body: &str) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(value) = target {
        request = request.header("x-amz-target", value);
    }
    let response = app
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let allow = response
        .headers()
        .get(header::ALLOW)
        .map(|value| value.to_str().unwrap().to_owned());
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        allow,
        body: bytes.to_vec(),
    }
}

fn detail(reply: &Reply) -> String {
    serde_json::from_slice::<Detail>(&reply.body)
        .unwrap()
        .detail
}

fn gated(value: &str) -> Arc<ServerState> {
    state_for(&loaded(&format!(
        "{MASTER}  {AGENT_RUNTIME_SETTING}: {value}\n"
    )))
}

// the agent-runtime gate answers before the body read and any signing, so each method proves it reached the route
#[rstest]
#[case::get("GET")]
#[case::post("POST")]
#[case::put("PUT")]
#[case::delete("DELETE")]
#[case::patch("PATCH")]
#[tokio::test]
async fn bedrock_serves_its_five_methods(#[case] method: &str) {
    let reply = call(booted(&gated("true")), method, AGENT_ENDPOINT, None, "{}").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(detail(&reply), DISABLED);
}

#[tokio::test]
async fn the_agent_gate_leaves_bedrock_model_validation_in_place() {
    let app = booted(&gated("true"));
    let reply = call(app, "POST", "/bedrock/invoke", None, "{}").await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let answer: Detail<ModelError> = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(
        answer.detail.error,
        "'model' keyword not found and unable to extract model from endpoint. Expected format: /model/{modelId}/{action}. Got: invoke"
    );
}

// FastAPI's GET route takes no HEAD, so the disabled gate is never reached
#[tokio::test]
async fn head_answers_method_not_allowed_with_the_declared_methods() {
    let reply = call(booted(&gated("true")), "HEAD", AGENT_ENDPOINT, None, "").await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.allow.as_deref(), Some(BEDROCK_ALLOW));
}

#[rstest]
#[case::bedrock_trace("TRACE", AGENT_ENDPOINT, BEDROCK_ALLOW)]
#[case::bedrock_options("OPTIONS", AGENT_ENDPOINT, BEDROCK_ALLOW)]
#[case::operation_get("GET", OPERATION_PATH, "POST")]
#[case::operation_put("PUT", OPERATION_PATH, "POST")]
#[case::operation_delete("DELETE", OPERATION_PATH, "POST")]
#[case::operation_patch("PATCH", OPERATION_PATH, "POST")]
#[case::sdk_get("GET", SDK_PATH, "POST")]
#[case::sdk_put("PUT", SDK_PATH, "POST")]
#[case::sdk_delete("DELETE", SDK_PATH, "POST")]
#[case::sdk_patch("PATCH", SDK_PATH, "POST")]
#[tokio::test]
async fn other_methods_answer_method_not_allowed(
    #[case] method: &str,
    #[case] path: &str,
    #[case] allow: &str,
) {
    let app = booted(&state_for(&loaded(MASTER)));
    let reply = call(app, method, path, None, "{}").await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(detail(&reply), "Method Not Allowed");
    assert_eq!(reply.allow.as_deref(), Some(allow));
}

#[rstest]
#[case::bedrock("HEAD", AGENT_ENDPOINT, BEDROCK_ALLOW)]
#[case::operation("GET", OPERATION_PATH, "POST")]
#[case::sdk("GET", SDK_PATH, "POST")]
#[tokio::test]
async fn method_checks_precede_key_auth(
    #[case] method: &str,
    #[case] path: &str,
    #[case] allow: &str,
) {
    let app = booted(&state_for(&loaded(MASTER)));
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers().get(header::ALLOW).unwrap(), allow);
}

#[rstest]
#[case::operation_path("/comprehendmedical/DetectNothing", None, UNSUPPORTED)]
#[case::sdk_without_target(SDK_PATH, None, SDK_TARGET)]
#[case::sdk_forwards_the_operation(
    SDK_PATH,
    Some("ComprehendMedical_20181030.DetectNothing"),
    UNSUPPORTED
)]
#[tokio::test]
async fn comprehend_routes_check_the_operation(
    #[case] path: &str,
    #[case] target: Option<&str>,
    #[case] answer: &str,
) {
    let app = booted(&state_for(&loaded(MASTER)));
    let reply = call(app, "POST", path, target, "{}").await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(detail(&reply), answer);
}

// get_secret reads an environment "true" as a bool, and get_secret_str then answers None
#[rstest]
#[case::unset(&[], MISSING_REGION)]
#[case::empty(&[("AWS_REGION_NAME", "")], MISSING_REGION)]
#[case::region_name(&[("AWS_REGION_NAME", "us-east-1")], STREAM_MEMBER)]
#[case::region(&[("AWS_REGION", "us-west-2")], STREAM_MEMBER)]
#[case::default_region(&[("AWS_DEFAULT_REGION", "eu-west-1")], STREAM_MEMBER)]
#[case::boolean_text(&[("AWS_REGION_NAME", "true")], MISSING_REGION)]
#[tokio::test]
async fn comprehend_reads_the_region_through_the_secret_lookup(
    #[case] environment: &[(&str, &str)],
    #[case] answer: &str,
) {
    let state = state_for(&loaded(MASTER));
    live(&state, environment).await;
    let reply = call(
        booted(&state),
        "POST",
        OPERATION_PATH,
        None,
        r#"{"stream": false}"#,
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(detail(&reply), answer);
}

// B1100's auth intake refuses a non-object body with 400 before the route's own shape check, where LiteLLM's auth answers 500
#[tokio::test]
async fn a_non_object_comprehend_body_answers_the_intake_400() {
    let state = state_for(&loaded(MASTER));
    live(&state, &[("AWS_REGION_NAME", "us-east-1")]).await;
    let body = r#"["Text", "not an object"]"#;
    let reply = call(booted(&state), "POST", OPERATION_PATH, None, body).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let denial: Denial = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(denial.error.kind.as_deref(), Some("invalid_request_error"));
    assert_eq!(denial.error.param.as_deref(), Some("request_body"));
    assert_eq!(denial.error.code.as_deref(), Some("400"));
}

// a database environment_variables reload writes the live map after the routes are mounted
#[tokio::test]
async fn comprehend_reads_a_region_added_after_mount() {
    let state = state_for(&loaded(MASTER));
    let app = booted(&state);
    let body = r#"{"stream": false}"#;
    let before = call(app.clone(), "POST", OPERATION_PATH, None, body).await;
    assert_eq!(detail(&before), MISSING_REGION);
    live(&state, &[("AWS_REGION_NAME", "us-east-1")]).await;
    let after = call(app.clone(), "POST", OPERATION_PATH, None, body).await;
    assert_eq!(detail(&after), STREAM_MEMBER);
    live(&state, &[]).await;
    let removed = call(app, "POST", OPERATION_PATH, None, body).await;
    assert_eq!(detail(&removed), MISSING_REGION);
}

#[rstest]
#[case::flag("true", true)]
#[case::text("\"true\"", true)]
#[case::padded_text("\" True \"", true)]
#[case::flag_off("false", false)]
#[case::text_yes("\"yes\"", false)]
#[case::null("~", false)]
#[tokio::test]
async fn the_agent_runtime_gate_reads_the_loaded_section(
    #[case] value: &str,
    #[case] disabled: bool,
) {
    let state = gated(value);
    live(&state, BROKEN_REGION).await;
    let reply = call(booted(&state), "POST", AGENT_ENDPOINT, None, "{}").await;
    if disabled {
        assert_eq!(reply.status, StatusCode::FORBIDDEN);
        assert_eq!(detail(&reply), DISABLED);
    } else {
        assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    }
}

#[tokio::test]
async fn an_absent_agent_runtime_flag_leaves_the_gate_open() {
    let state = state_for(&loaded(MASTER));
    live(&state, BROKEN_REGION).await;
    let reply = call(booted(&state), "POST", AGENT_ENDPOINT, None, "{}").await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
}
