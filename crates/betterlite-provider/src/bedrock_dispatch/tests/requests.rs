#![cfg(test)]

use super::super::runtime;
use super::super::{BedrockChat, BedrockChatPrepared};
use super::catalog;
use super::execution::{deployment, prepare, signed_call};
use crate::operation::{ChatOperation, OperationError, OperationRequest};
use crate::prepared::{PreparedRequest, deployment::Deployment};
use crate::provider::Adapter as _;
use betterlite_anthropic::stream_state::state;
use betterlite_bedrock::agentcore_stream;
use betterlite_bedrock::model_routes::{ParamMap, ParamValue};
use betterlite_config::sections::claude_platform_inputs::{PlatformValue, UnsupportedParams};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use rstest::rstest;
use secrecy::SecretString;
use std::sync::Arc;
use uuid::Uuid;

pub(super) fn with_params(
    inputs: &Deployment,
    fields: &str,
    provider: BedrockChat,
) -> PreparedRequest {
    let source =
        format!(r#"{{"model":"alias","messages":[{{"role":"user","content":"hello"}}],{fields}}}"#);
    let mut request = ChatRequest::parse(source.as_bytes()).unwrap();
    request.passthrough.insert(
        "extra_headers".to_owned(),
        serde_json::from_str(r#"{"x-merged":"trusted"}"#).unwrap(),
    );
    let chat = ChatOperation {
        model: inputs.model.clone(),
        request,
        control: ControlOptions::default(),
    };
    provider
        .prepare(&OperationRequest::Chat(Box::new(chat)), inputs, &catalog())
        .unwrap()
}
#[tokio::test]
async fn inference_config() {
    let mut inputs = deployment();
    inputs.model = "converse/test".to_owned();
    let prepared = with_params(
        &inputs,
        r#""max_tokens":64,"stop":"END""#,
        BedrockChat::Runtime,
    );
    let (_, headers, body) = signed_call(&inputs, prepared).await;
    let native: ParamValue =
        serde_json::from_str(r#"{"maxTokens":64,"stopSequences":["END"]}"#).unwrap();
    assert_eq!(body.get("inferenceConfig"), Some(&native));
    assert!(!body.contains_key("max_tokens"));
    assert_eq!(headers.get("x-merged").unwrap(), "trusted");
}
#[rstest]
#[case::qwen2("invoke/qwen2.foo")]
#[case::qwen3("invoke/qwen3.foo")]
#[case::llama("invoke/meta.llama")]
#[tokio::test]
async fn native_limits(#[case] model: &str) {
    let mut inputs = deployment();
    inputs.model = model.to_owned();
    let (_, _, body) = signed_call(&inputs, prepare(&inputs, false)).await;
    assert!(body.contains_key("prompt"));
    assert_eq!(
        body.get("max_gen_len"),
        Some(&ParamValue::Number(serde_json::Number::from(5_u32)))
    );
    assert!(!body.contains_key("max_tokens"));
}
#[tokio::test]
async fn guardrail_and_override() {
    let mut inputs = deployment();
    inputs.model = "converse_like/ai21.j2".to_owned();
    let prepared = with_params(
        &inputs,
        r#""model_id":"alternate","guardrailConfig":{"guardrailIdentifier":"abc","guardrailVersion":"1","trace":"enabled"}"#,
        BedrockChat::Runtime,
    );
    let (url, headers, body) = signed_call(&inputs, prepared).await;
    assert!(url.ends_with("/model/alternate/invoke"));
    assert!(!body.contains_key("model_id"));
    assert!(!body.contains_key("guardrailConfig"));
    assert!(body.contains_key("prompt"));
    assert_eq!(
        headers.get("x-amzn-bedrock-guardrailidentifier").unwrap(),
        "abc"
    );
    assert_eq!(headers.get("x-amzn-bedrock-guardrailversion").unwrap(), "1");
    assert_eq!(headers.get("x-amzn-bedrock-trace").unwrap(), "ENABLED");
}
#[rstest]
#[case::path(None, "eu-west-1")]
#[case::deployment(Some("eu-central-1"), "eu-central-1")]
#[tokio::test]
async fn runtime_region(#[case] configured: Option<&str>, #[case] expected: &str) {
    let mut inputs = deployment();
    inputs.model = "chat_completions/eu-west-1/openai.gpt-oss-20b".to_owned();
    inputs.api_base.clear();
    let shared = Arc::get_mut(inputs.anthropic.as_mut().unwrap()).unwrap();
    shared
        .bedrock
        .as_mut()
        .unwrap()
        .settings
        .deployments
        .first_mut()
        .unwrap()
        .region_name = configured.map(str::to_owned);
    let (url, headers, _) = signed_call(&inputs, prepare(&inputs, false)).await;
    assert!(url.contains(expected));
    let auth = headers.get("authorization").unwrap().to_str().unwrap();
    assert!(auth.contains(&format!("/{expected}/bedrock/")));
    assert!(auth.contains("19700101"));
}
#[tokio::test]
async fn mantle_host() {
    let mut inputs = deployment();
    inputs.model = "google.gemma-4-31b".to_owned();
    inputs.api_base = "https://bedrock-mantle.eu-west-1.api.aws/v1".to_owned();
    let prepared = with_params(&inputs, r#""max_tokens":5"#, BedrockChat::Mantle);
    let (_, headers, _) = signed_call(&inputs, prepared).await;
    let auth = headers.get("authorization").unwrap().to_str().unwrap();
    assert!(auth.contains("/eu-west-1/bedrock/"));
}
#[tokio::test]
async fn mantle_catalog() {
    let mut inputs = deployment();
    inputs.model = "us-west-2/google.gemma-4-31b".to_owned();
    inputs.api_base.clear();
    let shared = Arc::get_mut(inputs.anthropic.as_mut().unwrap()).unwrap();
    shared.map.entries.insert(
        "bedrock_mantle/google.gemma-4-31b".to_owned(),
        serde_json::from_str(r#"{"use_openai_responses_path":true}"#).unwrap(),
    );
    let prepared = with_params(&inputs, r#""max_tokens":5"#, BedrockChat::Mantle);
    let (url, _, _) = signed_call(&inputs, prepared).await;
    assert!(url.ends_with("/openai/v1/chat/completions"));
}
#[rstest]
#[case::deployment(r#""temperature":0.5"#, false)]
#[case::requested(r#""temperature":0.5,"claude_platform_unsupported_params":[]"#, true)]
#[tokio::test]
async fn platform_override(#[case] params: &str, #[case] sent: bool) {
    let mut inputs = deployment();
    inputs.model = "claude_platform/claude-sonnet-4-5".to_owned();
    inputs.api_key = Some(SecretString::from("trusted"));
    let shared = Arc::get_mut(inputs.anthropic.as_mut().unwrap()).unwrap();
    let runtime = shared.bedrock.as_mut().unwrap();
    runtime
        .platform
        .deployments
        .first_mut()
        .unwrap()
        .unsupported_params = Some(UnsupportedParams::List(vec![PlatformValue::Text(
        "temperature".to_owned(),
    )]));
    let (_, _, body) =
        signed_call(&inputs, with_params(&inputs, params, BedrockChat::Runtime)).await;
    assert_eq!(body.contains_key("temperature"), sent);
    assert!(!body.contains_key("claude_platform_unsupported_params"));
}
#[tokio::test]
async fn reasoning_policy() {
    let mut inputs = deployment();
    inputs.model = "chat_completions/openai.gpt-5.6-sol".to_owned();
    let params = r#""reasoning_effort":"high","temperature":0.5"#;
    let prepared = with_params(&inputs, params, BedrockChat::Runtime);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let result = BedrockChat::Runtime
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await;
    assert!(matches!(result, Err(OperationError::Parameters { .. })));
    inputs.global_drop_params = true;
    let (_, _, body) =
        signed_call(&inputs, with_params(&inputs, params, BedrockChat::Runtime)).await;
    assert!(!body.contains_key("temperature"));
}
#[tokio::test]
async fn missing_workspace() {
    let mut inputs = deployment();
    inputs.model = "claude_platform/claude-sonnet-4-5".to_owned();
    let shared = Arc::get_mut(inputs.anthropic.as_mut().unwrap()).unwrap();
    shared
        .bedrock
        .as_mut()
        .unwrap()
        .platform
        .environment
        .anthropic_aws_workspace_id = None;
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let result = BedrockChat::Runtime
        .execute(&runtime.remote.client, &prepare(&inputs, false), &inputs)
        .await;
    assert!(matches!(result, Err(OperationError::MissingApiKey)));
}
#[tokio::test]
async fn nova_body() {
    let mut inputs = deployment();
    inputs.api_key = Some(SecretString::from("trusted"));
    inputs.model = "nova-2".to_owned();
    let prepared = with_params(&inputs, r#""max_tokens":4"#, BedrockChat::Nova);
    let PreparedRequest::Chat(chat) = prepared else {
        panic!("missing Nova request")
    };
    assert_eq!(
        chat.http.url.as_str(),
        "https://upstream.example/chat/completions"
    );
    let body: ParamMap = serde_json::from_slice(&chat.http.body).unwrap();
    assert_eq!(body.get("stream"), Some(&ParamValue::Bool(false)));
    assert!(body.contains_key("max_tokens"));
    assert!(!chat.http.headers.contains_key("x-merged"));
    assert!(!body.contains_key("extra_headers"));
    assert_eq!(
        chat.http.headers.get("authorization").unwrap(),
        "Bearer trusted"
    );
}

#[rstest]
#[case::converse("chat_completions/test", true)]
#[case::invoke("invoke/meta.llama", false)]
#[tokio::test]
async fn metadata_policy(#[case] model: &str, #[case] converse: bool) {
    let mut inputs = deployment();
    inputs.model = model.to_owned();
    let shared = Arc::get_mut(inputs.anthropic.as_mut().unwrap()).unwrap();
    shared.bedrock.as_mut().unwrap().policy =
        runtime::metadata_policy(&["user_api_key_team_id".to_owned()]);
    let prepared = with_params(
        &inputs,
        r#""metadata":{"user_api_key_team_id":"example","other":"omitted"}"#,
        BedrockChat::Runtime,
    );
    let (url, headers, body) = signed_call(&inputs, prepared).await;
    assert!(!body.contains_key("metadata"));
    let expected = r#"{"user_api_key_team_id":"example"}"#;
    if converse {
        assert!(url.ends_with("/converse"));
        assert_eq!(
            body.get("requestMetadata"),
            Some(&serde_json::from_str(expected).unwrap())
        );
    } else {
        assert_eq!(
            headers.get("x-amzn-bedrock-request-metadata").unwrap(),
            expected
        );
    }
}

#[test]
fn invalid_guardrail() {
    let mut inputs = deployment();
    inputs.model = "invoke/meta.llama".to_owned();
    let request = ChatRequest::parse(
        br#"{"messages":[],"guardrailConfig":{"guardrailVersion":"private-value"}}"#,
    )
    .unwrap();
    let chat = ChatOperation {
        request,
        model: inputs.model.clone(),
        control: ControlOptions::default(),
    };
    let result =
        BedrockChat::Runtime.prepare(&OperationRequest::Chat(Box::new(chat)), &inputs, &catalog());
    let error = result.unwrap_err();
    assert!(matches!(error, OperationError::Parameters { .. }));
    assert!(!format!("{error} {error:?}").contains("private-value"));
}
#[test]
fn injected_ids() {
    let inputs = deployment();
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let mut sources = runtime.sources;
    sources.clock.next_id = Uuid::max;
    assert_eq!(agentcore_stream::IdSource::next_id(&sources), Uuid::max());
    assert_eq!(state::IdSource::next_id(&sources), Uuid::max());
}

#[test]
fn runtime_auth() {
    let mut inputs = deployment();
    inputs.api_key = Some(SecretString::from("trusted"));
    let PreparedRequest::BedrockChat(BedrockChatPrepared(inner)) = prepare(&inputs, false) else {
        panic!("missing runtime")
    };
    let authorization = inner
        .completion
        .headers
        .get("Authorization")
        .map(String::as_str);
    assert_eq!(authorization, Some("Bearer trusted"));
}
