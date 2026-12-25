#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::{AzureContentSafetyCallback, BuildError, CLASS_NAME, build};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{HookOverrides, PreCallReturn, ProxyCallback as _};
use crate::routes::tests::state_for;
use crate::state::ServerState;

const CLEAN: &str = r#"{"categoriesAnalysis":[{"category":"Hate","severity":2}]}"#;
const HATEFUL: &str = r#"{"categoriesAnalysis":[{"category":"Hate","severity":4}]}"#;
const SELF_HARM: &str = r#"{"categoriesAnalysis":[{"category":"SelfHarm","severity":6}]}"#;
const AZURE_ERROR: &str = r#"{"error":{"code":"Denied","message":"Access denied"}}"#;
// nothing listens on port 1, so the analysis request fails before any answer
const UNREACHABLE: &str = "http://127.0.0.1:1";

fn state_with(source: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    state_for(&config)
}

fn listed(endpoint: &str, thresholds: &str) -> String {
    format!(
        "litellm_settings:\n  callbacks: [azure_content_safety]\n  azure_content_safety_params:\n    endpoint: {endpoint}\n    api_key: oracle-azure-key\n{thresholds}"
    )
}

fn callback(endpoint: &str) -> Arc<AzureContentSafetyCallback> {
    build(&state_with(&listed(endpoint, ""))).unwrap()
}

fn key() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

fn chat_request() -> JsonMap {
    serde_json::from_str(r#"{"model": "chat", "messages": [{"role": "user", "content": "hello"}]}"#)
        .unwrap()
}

fn chat_response() -> JsonValue {
    serde_json::from_str(
        r#"{"object": "chat.completion", "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi there"}}]}"#,
    )
    .unwrap()
}

async fn pre_call(hook: &AzureContentSafetyCallback) -> Result<PreCallReturn, ProxyHookError> {
    let call_type = HookCallType::Known(CallType::Acompletion);
    hook.pre_call(&key(), &mut chat_request(), call_type).await
}

async fn post_call(hook: &AzureContentSafetyCallback) -> Result<Option<JsonValue>, ProxyHookError> {
    hook.post_call_success(&mut chat_request(), Some(&key()), chat_response())
        .await
}

#[tokio::test]
async fn the_loaded_params_build_the_legacy_hook() {
    let source = listed("https://safety.example.com", "    thresholds: {Hate: 6}\n");
    let hook = build(&state_with(&source)).unwrap();
    assert_eq!(hook.hook.endpoint, "https://safety.example.com");
    assert_eq!(hook.hook.api_key.expose_secret(), "oracle-azure-key");
    assert_eq!(hook.hook.thresholds.hate, 6);
    assert_eq!(hook.hook.thresholds.violence, 4);
}

#[tokio::test]
async fn a_config_without_params_builds_nothing() {
    let state = state_with("litellm_settings:\n  callbacks: [dynamic_rate_limiter]\n");
    assert!(matches!(build(&state), Err(BuildError::MissingParams)));
}

#[tokio::test]
async fn the_callback_enforces_content_through_its_two_hooks() {
    let hook = callback("https://safety.example.com");
    let mut expected = HookOverrides::default();
    expected.request.pre_call = true;
    expected.post_call.success = true;
    assert_eq!(hook.overrides(), expected);
    assert_eq!(hook.class_name(), CLASS_NAME);
    assert!(!hook.is_base_logger());
    assert!(hook.enforces_request_content());
    assert!(!hook.use_native_lifecycle_hooks());
    assert!(hook.guardrail().is_none());
}

#[tokio::test]
async fn a_clean_input_passes_unchanged() {
    let serving = serve(reply("200 OK", &[], CLEAN), Duration::ZERO).unwrap();
    let hook = callback(&format!("http://{}", serving.address));
    assert_eq!(pre_call(&hook).await.unwrap(), PreCallReturn::Unchanged);
    let request = serving.finish().unwrap();
    let analyze = "/contentsafety/text:analyze?api-version=2023-10-01";
    assert!(request.line.contains(analyze), "{}", request.line);
    assert!(request.body.contains("hello"), "{}", request.body);
}

#[tokio::test]
async fn a_violating_input_is_a_400_with_the_detail() {
    let serving = serve(reply("200 OK", &[], HATEFUL), Duration::ZERO).unwrap();
    let hook = callback(&format!("http://{}", serving.address));
    let Err(ProxyHookError::Http { status, detail }) = pre_call(&hook).await else {
        panic!("Hate 4 meets the default threshold");
    };
    assert_eq!(status, 400);
    let detail: JsonValue = serde_json::from_str(&detail).unwrap();
    let expected: JsonValue = serde_json::from_str(
        r#"{"error": "Violated content safety policy", "source": "input", "category": "Hate", "severity": 4}"#,
    )
    .unwrap();
    assert_eq!(detail, expected);
    assert!(serving.finish().unwrap().body.contains("hello"));
}

#[tokio::test]
async fn a_clean_output_passes_and_a_violating_one_is_a_400() {
    let clean = serve(reply("200 OK", &[], CLEAN), Duration::ZERO).unwrap();
    let passing = callback(&format!("http://{}", clean.address));
    assert_eq!(post_call(&passing).await.unwrap(), None);
    assert!(clean.finish().unwrap().body.contains("hi there"));
    let blocked = serve(reply("200 OK", &[], SELF_HARM), Duration::ZERO).unwrap();
    let hook = callback(&format!("http://{}", blocked.address));
    let Err(ProxyHookError::Http { status, detail }) = post_call(&hook).await else {
        panic!("SelfHarm 6 meets the default threshold");
    };
    assert_eq!(status, 400);
    assert!(detail.contains(r#""source":"output""#), "{detail}");
    assert!(blocked.finish().unwrap().body.contains("hi there"));
}

#[tokio::test]
async fn a_transport_failure_passes_the_input_and_fails_the_output() {
    let hook = callback(UNREACHABLE);
    assert_eq!(pre_call(&hook).await.unwrap(), PreCallReturn::Unchanged);
    let Err(ProxyHookError::Proxy(exception)) = post_call(&hook).await else {
        panic!("the post-call hook lets the Azure failure through");
    };
    assert_eq!(
        exception.message,
        "the Azure Content Safety API could not be reached"
    );
    assert_eq!(exception.code, "500");
    assert_eq!(exception.error_type, "internal_server_error");
}

#[rstest]
#[case::unauthorized("401 Unauthorized", "401", "authentication_error")]
#[case::rate_limited("429 Too Many Requests", "429", "rate_limit_error")]
#[tokio::test]
async fn an_azure_error_status_reaches_the_client_from_the_output_scan(
    #[case] answer: &str,
    #[case] code: &str,
    #[case] error_type: &str,
) {
    let serving = serve(reply(answer, &[], AZURE_ERROR), Duration::ZERO).unwrap();
    let hook = callback(&format!("http://{}", serving.address));
    let Err(ProxyHookError::Proxy(exception)) = post_call(&hook).await else {
        panic!("the post-call hook lets the Azure answer through");
    };
    assert_eq!(exception.code, code);
    assert_eq!(exception.error_type, error_type);
    assert!(exception.param.is_none());
    assert!(serving.finish().unwrap().body.contains("hi there"));
}
