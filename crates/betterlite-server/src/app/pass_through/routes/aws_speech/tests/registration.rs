mod deps;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use crate::routes::tests::{router, state_for, state_in};
use crate::state::ServerState;

const MASTER_KEY: &str = "sk-aws-routes-master";
const MASTER: &str = "general_settings:\n  master_key: sk-aws-routes-master\n";
const COUNT_TOKENS: &str = "/bedrock/model/registration-model/count_tokens";
const AGENT_ENDPOINT: &str = "/bedrock/agents/registration-agent/sessions";
const OPERATION_PATH: &str = "/comprehendmedical/DetectPHI";
const SDK_PATH: &str = "/comprehendmedical";
const AGENT_RUNTIME_SETTING: &str = "disable_bedrock_agent_runtime_passthrough";
const MODEL_REQUIRED: &str = "Model is required in request body";
const DISABLED: &str = "bedrock-agent-runtime pass-through is disabled on this proxy.";
const STREAM_MEMBER: &str = "'stream' is not a Comprehend Medical request member";
const MISSING_REGION: &str = "AWS region not found. Set AWS_REGION_NAME in the proxy environment.";
const SDK_TARGET: &str =
    "Expected an X-Amz-Target header of the form ComprehendMedical_20181030.<Operation>";
const UNSUPPORTED: &str = "Unsupported Comprehend Medical operation: DetectNothing. Supported operations: DetectEntitiesV2, DetectPHI, InferICD10CM, InferRxNorm, InferSNOMEDCT";

#[derive(Deserialize)]
struct Detail {
    detail: String,
}

#[derive(Deserialize)]
struct ErrorDetail {
    detail: ErrorMessage,
}

#[derive(Deserialize)]
struct ErrorMessage {
    error: String,
}

struct Reply {
    status: StatusCode,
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
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        body: bytes.to_vec(),
    }
}

fn detail(reply: &Reply) -> String {
    serde_json::from_slice::<Detail>(&reply.body)
        .unwrap()
        .detail
}

// a count_tokens endpoint answers its model check before any upstream call, so each method proves it reached B3620's route
#[rstest]
#[case::get("GET")]
#[case::post("POST")]
#[case::put("PUT")]
#[case::delete("DELETE")]
#[case::patch("PATCH")]
#[tokio::test]
async fn bedrock_serves_its_five_methods(#[case] method: &str) {
    let app = booted(&state_for(&loaded(MASTER)));
    let reply = call(app, method, COUNT_TOKENS, None, "{}").await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let answer: ErrorDetail = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(answer.detail.error, MODEL_REQUIRED);
}

#[rstest]
#[case::bedrock_trace("TRACE", COUNT_TOKENS)]
#[case::operation_get("GET", OPERATION_PATH)]
#[case::operation_put("PUT", OPERATION_PATH)]
#[case::operation_delete("DELETE", OPERATION_PATH)]
#[case::operation_patch("PATCH", OPERATION_PATH)]
#[case::sdk_get("GET", SDK_PATH)]
#[case::sdk_put("PUT", SDK_PATH)]
#[case::sdk_delete("DELETE", SDK_PATH)]
#[case::sdk_patch("PATCH", SDK_PATH)]
#[tokio::test]
async fn other_methods_answer_method_not_allowed(#[case] method: &str, #[case] path: &str) {
    let app = booted(&state_for(&loaded(MASTER)));
    let reply = call(app, method, path, None, "{}").await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(detail(&reply), "Method Not Allowed");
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
#[case::default_region(&[("AWS_DEFAULT_REGION", "eu-west-1")], STREAM_MEMBER)]
#[case::boolean_text(&[("AWS_REGION_NAME", "true")], MISSING_REGION)]
#[tokio::test]
async fn comprehend_reads_the_region_through_the_secret_lookup(
    #[case] environment: &[(&str, &str)],
    #[case] answer: &str,
) {
    let variables = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let app = booted(&state_in(&loaded(MASTER), variables));
    let reply = call(app, "POST", OPERATION_PATH, None, r#"{"stream": false}"#).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(detail(&reply), answer);
}

// the loader does not take the key yet, so the test puts it in the loaded document the mount reads
#[rstest]
#[case::flag(ConfigValue::Bool(true))]
#[case::text(ConfigValue::Text("true".to_owned()))]
#[tokio::test]
async fn the_agent_runtime_gate_reads_the_loaded_general_settings(#[case] setting: ConfigValue) {
    let mut config = loaded(MASTER);
    config
        .document
        .general_settings
        .insert(AGENT_RUNTIME_SETTING.to_owned(), setting);
    let app = booted(&state_for(&config));
    let reply = call(app, "POST", AGENT_ENDPOINT, None, "{}").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(detail(&reply), DISABLED);
}
