#![cfg(test)]

use super::super::gateway::service_failure;
use super::super::platform::live_platform_environment;
use super::super::runtime;
use super::super::transform::CatalogLookup;
use super::super::{BedrockChat, BedrockChatPrepared, transform::Inputs, wire};
use super::catalog;
use super::execution::{deployment, prepare, signed_call};
use crate::operation::{ChatOperation, OperationError, OperationRequest};
use crate::prepared::{PreparedRequest, deployment::Deployment};
use crate::provider::Adapter as _;
use betterlite_anthropic::stream_state::state;
use betterlite_bedrock::agentcore_stream;
use betterlite_bedrock::bedrock_model_capabilities::ModelInfoLookup as _;
use betterlite_bedrock::claude_platform::error::{ChatValidationError, WorkspaceError};
use betterlite_bedrock::model_routes::{ParamMap, ParamValue};
use betterlite_config::sections::claude_platform_inputs::{PlatformValue, UnsupportedParams};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::params::ParameterError;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot};
use betterlite_openai::chat::ChatRequest;
use rstest::rstest;
use secrecy::SecretString;
use std::sync::Arc;
use uuid::Uuid;

pub(super) fn with_params(
    inputs: &Deployment,
    fields: &str,
    provider: BedrockChat,
    stream: bool,
) -> PreparedRequest {
    let source = format!(
        r#"{{"model":"client","messages":[{{"role":"user","content":"hello"}}],{fields}}}"#
    );
    let mut request = ChatRequest::parse(source.as_bytes()).unwrap();
    request.passthrough.insert(
        "extra_headers".to_owned(),
        serde_json::from_str(r#"{"x-merged":"trusted"}"#).unwrap(),
    );
    let chat = Box::new(ChatOperation {
        model: inputs.model.clone(),
        request,
        control: ControlOptions::default(),
    });
    let operation = if stream {
        OperationRequest::Stream(chat)
    } else {
        OperationRequest::Chat(chat)
    };
    provider.prepare(&operation, inputs, &catalog()).unwrap()
}
#[tokio::test]
async fn inference_config() {
    let mut inputs = deployment();
    inputs.model = "converse/test".to_owned();
    let prepared = with_params(
        &inputs,
        r#""max_tokens":64,"stop":"END""#,
        BedrockChat::Runtime,
        false,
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
    // top_k is a converse-only route key, but the second selection reads the stripped model alone.
    let prepared = with_params(
        &inputs,
        r#""model_id":"alternate","top_k":3,"guardrailConfig":{"guardrailIdentifier":"abc","guardrailVersion":"1","trace":"enabled"}"#,
        BedrockChat::Runtime,
        false,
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
    // the direct Mantle route is OpenAI-like: its mapper replaces max_completion_tokens with max_tokens
    let prepared = with_params(
        &inputs,
        r#""max_completion_tokens":5,"frequency_penalty":0.5,"aws_bedrock_project_id":"project""#,
        BedrockChat::Mantle,
        false,
    );
    let (_, headers, body) = signed_call(&inputs, prepared).await;
    let auth = headers.get("authorization").unwrap().to_str().unwrap();
    assert!(auth.contains("/eu-west-1/bedrock/"));
    assert_eq!(headers.get("openai-project").unwrap(), "project");
    assert!(!headers.contains_key("anthropic-workspace"));
    assert!(!body.contains_key("aws_bedrock_project_id"));
    assert_eq!(
        body.get("max_tokens"),
        Some(&ParamValue::Number(serde_json::Number::from(5_u32)))
    );
    assert!(!body.contains_key("max_completion_tokens"));
    assert!(body.contains_key("frequency_penalty"));
}
#[tokio::test]
async fn mantle_catalog() {
    let mut inputs = deployment();
    inputs.model = "us-west-2/google.gemma-4-31b".to_owned();
    inputs.api_base.clear();
    let shared = inputs.anthropic.as_ref().unwrap();
    let map = ModelCostMap::parse(
        br#"{"bedrock_mantle/google.gemma-4-31b":{"use_openai_responses_path":true}}"#,
    )
    .unwrap();
    shared.model_cost.store(Arc::new(CatalogSnapshot {
        cost_map: Arc::new(map),
        catalog: Arc::default(),
        provenance: CatalogProvenance::default(),
    }));
    let prepared = with_params(&inputs, r#""max_tokens":5"#, BedrockChat::Mantle, false);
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
    let (_, _, body) = signed_call(
        &inputs,
        with_params(&inputs, params, BedrockChat::Runtime, false),
    )
    .await;
    assert_eq!(body.contains_key("temperature"), sent);
    assert!(!body.contains_key("claude_platform_unsupported_params"));
}
#[tokio::test]
async fn reasoning_policy() {
    let mut inputs = deployment();
    inputs.model = "chat_completions/openai.gpt-5.6-sol".to_owned();
    let params = r#""reasoning_effort":"high","temperature":0.5"#;
    let prepared = with_params(&inputs, params, BedrockChat::Runtime, false);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let result = BedrockChat::Runtime
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await;
    assert!(matches!(result, Err(OperationError::Parameters { .. })));
    inputs.global_drop_params = true;
    let (_, _, body) = signed_call(
        &inputs,
        with_params(&inputs, params, BedrockChat::Runtime, false),
    )
    .await;
    assert!(!body.contains_key("temperature"));
}
#[tokio::test]
async fn platform_sigv4_without_api_key() {
    let mut inputs = deployment();
    inputs.model = "claude_platform/claude-sonnet-4-5".to_owned();
    let (_, headers, _) = signed_call(&inputs, prepare(&inputs, false)).await;
    let auth = headers.get("authorization").unwrap().to_str().unwrap();
    assert!(auth.contains("/us-east-1/aws-external-anthropic/aws4_request"));
    assert_eq!(headers.get("anthropic-workspace-id").unwrap(), "workspace");
    assert!(!headers.contains_key("x-api-key"));
}

#[tokio::test]
async fn missing_workspace() {
    let mut inputs = deployment();
    inputs.model = "claude_platform/claude-sonnet-4-5".to_owned();
    let shared = inputs.anthropic.as_ref().unwrap();
    shared
        .secrets
        .environment
        .lock()
        .await
        .remove("ANTHROPIC_AWS_WORKSPACE_ID");
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let result = BedrockChat::Runtime
        .execute(&runtime.remote.client, &prepare(&inputs, false), &inputs)
        .await;
    let Err(error) = result else {
        panic!("missing workspace answer")
    };
    let failure = service_failure(&error).unwrap();
    assert_eq!(failure.status, 401);
    assert!(matches!(
        failure
            .cause
            .get_ref()
            .unwrap()
            .downcast_ref::<ChatValidationError>(),
        Some(ChatValidationError::Workspace(
            WorkspaceError::Missing { .. }
        ))
    ));
}
#[tokio::test]
async fn nova_body() {
    let mut inputs = deployment();
    inputs.api_key = Some(SecretString::from("trusted"));
    inputs.model = "nova-2".to_owned();
    let prepared = with_params(
        &inputs,
        r#""max_tokens":4,"reasoning_effort":"high""#,
        BedrockChat::Nova,
        false,
    );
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
    // AmazonNovaChatConfig's own supported list accepts reasoning_effort
    assert_eq!(
        body.get("reasoning_effort"),
        Some(&ParamValue::Text("high".to_owned()))
    );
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
        false,
    );
    let (url, headers, body) = signed_call(&inputs, prepared).await;
    assert!(!body.contains_key("metadata"));
    let expected = r#"{"user_api_key_team_id":"example"}"#;
    if converse {
        assert!(url.ends_with("/converse"));
        assert!(!headers.contains_key("x-amzn-bedrock-request-metadata"));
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

#[rstest]
#[case::platform("claude_platform/claude-sonnet-4-5")]
#[case::mantle("mantle/claude-sonnet-4-5")]
#[tokio::test]
async fn claude_stop_alias(#[case] model: &str) {
    let mut inputs = deployment();
    inputs.model = model.to_owned();
    inputs.api_key = Some(SecretString::from("trusted"));
    let prepared = with_params(&inputs, r#""stop":["END"]"#, BedrockChat::Runtime, false);
    let (_, _, body) = signed_call(&inputs, prepared).await;
    let expected: ParamValue = serde_json::from_str(r#"["END"]"#).unwrap();
    assert_eq!(body.get("stop_sequences"), Some(&expected));
    assert!(!body.contains_key("stop"));
}

#[rstest]
#[case::converse("converse/test")]
#[case::invoke("invoke/meta.llama")]
#[case::runtime("chat_completions/test")]
#[tokio::test]
async fn extra_body_merged(#[case] model: &str) {
    let mut inputs = deployment();
    inputs.model = model.to_owned();
    let prepared = with_params(
        &inputs,
        r#""extra_body":{"custom_field":"kept","dropped":1,"nested":{"a":1,"b":2}},"additional_drop_params":["dropped","extra_body.nested.a"]"#,
        BedrockChat::Runtime,
        false,
    );
    let (_, _, body) = signed_call(&inputs, prepared).await;
    // a flat drop name never reaches inside extra_body; only the nested path strips nested.a
    if model.starts_with("converse/") {
        // the Converse transform nests the whole extra_body under additionalModelRequestFields
        assert_eq!(
            body.get("additionalModelRequestFields"),
            Some(
                &serde_json::from_str(
                    r#"{"extra_body":{"custom_field":"kept","dropped":1,"nested":{"b":2}}}"#
                )
                .unwrap()
            )
        );
        assert!(!body.contains_key("custom_field"));
        return;
    }
    assert_eq!(
        body.get("custom_field"),
        Some(&ParamValue::Text("kept".to_owned()))
    );
    assert_eq!(
        body.get("dropped"),
        Some(&ParamValue::Number(serde_json::Number::from(1_u8)))
    );
    assert!(!body.contains_key("extra_body"));
    assert_eq!(
        body.get("nested"),
        Some(&serde_json::from_str(r#"{"b":2}"#).unwrap())
    );
}

#[tokio::test]
async fn nova_params() {
    let mut inputs = deployment();
    inputs.api_key = Some(SecretString::from("trusted"));
    inputs.model = "nova-2".to_owned();
    let request = ChatRequest::parse(
        br#"{"messages":[{"role":"user","content":"hello"}],"frequency_penalty":0.5}"#,
    )
    .unwrap();
    let chat = ChatOperation {
        request,
        model: inputs.model.clone(),
        control: ControlOptions::default(),
    };
    let rejected =
        BedrockChat::Nova.prepare(&OperationRequest::Chat(Box::new(chat)), &inputs, &catalog());
    assert!(matches!(rejected, Err(OperationError::Parameters { .. })));
    inputs.global_drop_params = true;
    let prepared = with_params(
        &inputs,
        r#""max_completion_tokens":4,"frequency_penalty":0.5,"extra_body":{"custom":true,"removed":1},"additional_drop_params":["removed"]"#,
        BedrockChat::Nova,
        false,
    );
    let PreparedRequest::Chat(outbound) = prepared else {
        panic!("missing Nova request")
    };
    let body: ParamMap = serde_json::from_slice(&outbound.http.body).unwrap();
    assert_eq!(
        body.get("max_tokens"),
        Some(&ParamValue::Number(serde_json::Number::from(4_u32)))
    );
    assert!(!body.contains_key("max_completion_tokens"));
    assert!(!body.contains_key("frequency_penalty"));
    assert_eq!(body.get("custom"), Some(&ParamValue::Bool(true)));
    // a flat additional_drop_params name drops a top-level parameter, never a key inside extra_body
    assert_eq!(
        body.get("removed"),
        Some(&ParamValue::Number(serde_json::Number::from(1_u8)))
    );
}

#[tokio::test]
async fn agentcore_params() {
    let mut inputs = deployment();
    inputs.api_key = Some(SecretString::from("trusted"));
    inputs.model =
        "agentcore/arn:aws:bedrock-agentcore:us-east-1:123456789012:runtime/test".to_owned();
    let request =
        ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hello"}],"max_tokens":4}"#)
            .unwrap();
    let chat = ChatOperation {
        request,
        model: inputs.model.clone(),
        control: ControlOptions::default(),
    };
    let rejected =
        BedrockChat::Runtime.prepare(&OperationRequest::Chat(Box::new(chat)), &inputs, &catalog());
    assert!(matches!(rejected, Err(OperationError::Parameters { .. })));
    inputs.global_drop_params = true;
    let prepared = with_params(
        &inputs,
        r#""max_tokens":4,"qualifier":"release","extra_body":{"max_tokens":9,"context":{"custom":"kept"},"removed":1},"additional_drop_params":["max_tokens","extra_body.removed"]"#,
        BedrockChat::Runtime,
        false,
    );
    let (url, _, body) = signed_call(&inputs, prepared).await;
    assert!(url.ends_with("/invocations?qualifier=release"));
    // the top-level max_tokens is dropped; the nested extra_body value survives and lands over the payload
    assert_eq!(
        body.get("max_tokens"),
        Some(&ParamValue::Number(serde_json::Number::from(9_u8)))
    );
    // the HTTP composition merges extra_body over the transformed AgentCore payload before signing
    assert_eq!(
        body.get("prompt"),
        Some(&ParamValue::Text(String::from("hello")))
    );
    assert_eq!(
        body.get("context"),
        Some(&serde_json::from_str(r#"{"custom":"kept"}"#).unwrap())
    );
    assert!(!body.contains_key("removed"));
    assert!(!body.contains_key("extra_body"));
}

// The native Invoke URL heuristic must not fake an AgentCore stream, even when the runtime ARN spells ai21.
#[tokio::test]
async fn agentcore_arn_is_not_faked() {
    let mut inputs = deployment();
    inputs.api_key = Some(SecretString::from("trusted"));
    inputs.model =
        "agentcore/arn:aws:bedrock-agentcore:us-east-1:123456789012:runtime/ai21".to_owned();
    inputs.global_drop_params = true;
    let prepared = with_params(&inputs, r#""max_tokens":4"#, BedrockChat::Runtime, true);
    let PreparedRequest::BedrockChat(BedrockChatPrepared(inner)) = prepared else {
        panic!("missing AgentCore request")
    };
    let (shared, runtime, index) = inputs.bedrock().unwrap();
    let request = Inputs {
        runtime,
        index,
        chat: &inner.chat,
        call: &inner.completion,
        deployment: &inputs,
        platform: &live_platform_environment(&shared.secrets, &inner.completion, runtime, index)
            .await
            .unwrap(),
    };
    let signed = wire::request(shared, &request).await.unwrap();
    assert!(
        signed.request.url.contains("ai21"),
        "{}",
        signed.request.url
    );
    assert!(!signed.fake);
}

#[tokio::test]
async fn agentcore_endpoint() {
    let mut inputs = deployment();
    inputs.api_key = Some(SecretString::from("trusted"));
    inputs.model =
        "agentcore/arn:aws:bedrock-agentcore:us-east-1:123456789012:runtime/test".to_owned();
    let shared = Arc::get_mut(inputs.anthropic.as_mut().unwrap()).unwrap();
    shared
        .bedrock
        .as_mut()
        .unwrap()
        .endpoints
        .aws_bedrock_runtime_endpoint = Some("http://169.254.169.254".to_owned());
    inputs.api_base.clear();
    let prepared = with_params(
        &inputs,
        r#""qualifier":"release""#,
        BedrockChat::Runtime,
        false,
    );
    let (url, _, _) = signed_call(&inputs, prepared).await;
    assert!(
        url.starts_with("https://bedrock-agentcore.us-east-1.amazonaws.com/"),
        "{url}"
    );
    assert!(url.ends_with("/invocations?qualifier=release"));
}

#[test]
fn agentcore_rejects_request_urls() {
    let mut inputs = deployment();
    inputs.model =
        "agentcore/arn:aws:bedrock-agentcore:us-east-1:123456789012:runtime/test".to_owned();
    let request = ChatRequest::parse(
        br#"{"messages":[],"aws_bedrock_runtime_endpoint":"http://untrusted.invalid"}"#,
    )
    .unwrap();
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        request,
        model: inputs.model.clone(),
        control: ControlOptions::default(),
    }));
    let error = BedrockChat::Runtime
        .prepare(&operation, &inputs, &catalog())
        .unwrap_err();
    assert!(format!("{error}").contains("aws_bedrock_runtime_endpoint"));
}

#[tokio::test]
async fn stripped_runtime_route() {
    let mut inputs = deployment();
    inputs.model = "converse_like/chat_completions/openai.gpt-oss-20b".to_owned();
    let prepared = with_params(&inputs, r#""top_k":3"#, BedrockChat::Runtime, false);
    let (url, _, body) = signed_call(&inputs, prepared).await;
    assert!(url.ends_with("/openai/v1/chat/completions"), "{url}");
    assert_eq!(
        body.get("model"),
        Some(&ParamValue::Text("openai.gpt-oss-20b".to_owned()))
    );
}

#[tokio::test]
async fn nested_mantle_params() {
    let mut inputs = deployment();
    inputs.model = "mantle/claude-sonnet-4-5".to_owned();
    inputs.api_key = Some(SecretString::from("trusted"));
    let fields = r#""frequency_penalty":0.5,"stop":"END","aws_bedrock_project_id":"project""#;
    assert_unsupported(&inputs, fields, "frequency_penalty").await;
    inputs.global_drop_params = true;
    let prepared = with_params(&inputs, fields, BedrockChat::Runtime, false);
    let (_, headers, body) = signed_call(&inputs, prepared).await;
    assert_eq!(headers.get("anthropic-workspace").unwrap(), "project");
    assert!(!headers.contains_key("openai-project"));
    assert_eq!(headers.get("authorization").unwrap(), "Bearer trusted");
    assert!(!body.contains_key("frequency_penalty"));
    assert!(body.contains_key("stop_sequences"));
}

// AmazonBedrockOpenAIConfig inherits the GPT list, which carries no reasoning_effort
#[tokio::test]
async fn imported_params() {
    let mut inputs = deployment();
    inputs.model = "openai/test".to_owned();
    inputs.api_key = Some(SecretString::from("trusted"));
    assert_unsupported(&inputs, r#""reasoning_effort":"high""#, "reasoning_effort").await;
}

// Each runtime route checks its supported parameters when mapping the body for signing.
async fn assert_unsupported(inputs: &Deployment, fields: &str, name: &str) {
    let prepared = with_params(inputs, fields, BedrockChat::Runtime, false);
    let PreparedRequest::BedrockChat(BedrockChatPrepared(inner)) = prepared else {
        panic!("missing runtime request")
    };
    let (shared, runtime, index) = inputs.bedrock().unwrap();
    let mapping = Inputs {
        runtime,
        index,
        chat: &inner.chat,
        call: &inner.completion,
        deployment: inputs,
        platform: &live_platform_environment(&shared.secrets, &inner.completion, runtime, index)
            .await
            .unwrap(),
    };
    let Err(OperationError::Parameters {
        source: ParameterError::Unsupported { names, .. },
    }) = wire::request(shared, &mapping).await
    else {
        panic!("expected unsupported parameter {name}")
    };
    assert_eq!(names, [name]);
}

#[tokio::test]
async fn imported_global_drop() {
    let mut inputs = deployment();
    inputs.model = "openai/test".to_owned();
    inputs.api_key = Some(SecretString::from("trusted"));
    inputs.global_drop_params = true;
    let prepared = with_params(
        &inputs,
        r#""reasoning_effort":"high","model_id":"override","fake_stream":false"#,
        BedrockChat::Runtime,
        false,
    );
    let (_, _, body) = signed_call(&inputs, prepared).await;
    assert!(!body.contains_key("reasoning_effort"));
    assert!(!body.contains_key("model_id"));
    assert!(!body.contains_key("fake_stream"));
}

// Direct Mantle forwards reasoning_effort once the capability policy says the model reasons.
#[tokio::test]
async fn mantle_reasoning_effort() {
    let mut inputs = deployment();
    inputs.model = "openai.gpt-oss-20b".to_owned();
    inputs.api_key = Some(SecretString::from("trusted"));
    let prepared = with_params(
        &inputs,
        r#""reasoning_effort":"high""#,
        BedrockChat::Mantle,
        false,
    );
    let (_, _, body) = signed_call(&inputs, prepared).await;
    assert_eq!(
        body.get("reasoning_effort"),
        Some(&ParamValue::Text("high".to_owned()))
    );
}

#[tokio::test]
async fn mantle_regional_reasoning() {
    let mut inputs = deployment();
    inputs.api_key = Some(SecretString::from("trusted"));
    inputs.api_base.clear();
    let shared = Arc::get_mut(inputs.anthropic.as_mut().unwrap()).unwrap();
    let runtime = shared.bedrock.as_mut().unwrap();
    runtime
        .settings
        .deployments
        .first_mut()
        .unwrap()
        .region_name = None;
    inputs.model = "us-west-2/openai.gpt-oss-20b".to_owned();
    let fields = r#""reasoning_effort":"medium""#;
    let prepared = with_params(&inputs, fields, BedrockChat::Mantle, true);
    let (url, _, body) = signed_call(&inputs, prepared).await;
    assert!(url.starts_with("https://bedrock-mantle.us-west-2.api.aws/"));
    assert_eq!(
        body.get("model"),
        Some(&ParamValue::Text("openai.gpt-oss-20b".to_owned()))
    );
    assert_eq!(body.get("stream"), Some(&ParamValue::Bool(true)));
    assert_eq!(
        body.get("reasoning_effort"),
        Some(&ParamValue::Text("medium".to_owned()))
    );

    inputs.model = "us-west-2/unknown.model".to_owned();
    inputs.global_drop_params = true;
    let unsupported = with_params(&inputs, fields, BedrockChat::Mantle, false);
    let (_, _, dropped) = signed_call(&inputs, unsupported).await;
    assert!(!dropped.contains_key("reasoning_effort"));
}

#[tokio::test]
async fn mantle_complete_endpoint() {
    let mut inputs = deployment();
    inputs.api_key = Some(SecretString::from("trusted"));
    inputs.model = "openai.gpt-oss-20b".to_owned();
    inputs.api_base = "https://target.example/v1/chat/completions/".to_owned();
    let prepared = with_params(&inputs, r#""max_tokens":5"#, BedrockChat::Mantle, false);
    let (url, _, _) = signed_call(&inputs, prepared).await;
    assert_eq!(url, "https://target.example/v1/chat/completions");
}

#[rstest]
#[case::buffered(false)]
#[case::streaming(true)]
#[tokio::test]
async fn mantle_drops_stream(#[case] stream: bool) {
    let mut inputs = deployment();
    inputs.api_key = Some(SecretString::from("trusted"));
    inputs.model = "openai.gpt-oss-20b".to_owned();
    let fields = format!(r#""stream":{stream},"additional_drop_params":["stream"],"max_tokens":5"#);
    let prepared = with_params(&inputs, &fields, BedrockChat::Mantle, stream);
    let (_, _, body) = signed_call(&inputs, prepared).await;
    assert!(!body.contains_key("stream"));
    assert!(body.contains_key("max_tokens"));
}

#[tokio::test]
async fn moonshot_invoke_body() {
    let mut inputs = deployment();
    inputs.model = "invoke/moonshot/kimi-thinking-preview".to_owned();
    let prepared = with_params(
        &inputs,
        r#""tool_choice":"required","max_completion_tokens":6,"temperature":1.5"#,
        BedrockChat::Runtime,
        false,
    );
    let (url, headers, body) = signed_call(&inputs, prepared).await;
    assert!(url.ends_with("/invoke"));
    assert_eq!(headers.get("x-merged").unwrap(), "trusted");
    assert_eq!(
        body["model"],
        ParamValue::Text("kimi-thinking-preview".to_owned())
    );
    assert_eq!(
        body["max_tokens"],
        serde_json::from_str::<ParamValue>("6").unwrap()
    );
    assert_eq!(
        body["temperature"],
        serde_json::from_str::<ParamValue>("1").unwrap()
    );
    assert!(!body.contains_key("tool_choice"));
    let expected=serde_json::from_str::<ParamValue>(r#"[{"role":"user","content":"hello"},{"role":"user","content":"Please select a tool to handle the current issue."}]"#).unwrap();
    assert_eq!(body["messages"], expected);
}

// the packaged fallbacks read the cost-map key the live lookup matched, as LiteLLM's model info names it
#[tokio::test]
async fn the_live_lookup_names_the_matched_cost_map_key() {
    let map = ModelCostMap::parse(
        br#"{"bedrock/anthropic.claude-opus-4-7":{"litellm_provider":"bedrock","mode":"chat"}}"#,
    )
    .unwrap();
    let lookup = CatalogLookup(&map.entries);
    let info = lookup
        .bedrock_model_info("anthropic.claude-opus-4-7")
        .await
        .unwrap();
    assert_eq!(
        info.fields.get("key"),
        Some(&Json::Text(String::from(
            "bedrock/anthropic.claude-opus-4-7"
        )))
    );
    let missing = lookup.bedrock_model_info("unknown").await.unwrap();
    assert!(missing.fields.is_empty());
}

// a reloaded entry without the strict flag reads the packaged one under the key the live lookup matched
#[rstest]
#[case::packaged_off("anthropic.claude-opus-4-7", false)]
#[case::unknown_default("anthropic.claude-unlisted", true)]
#[tokio::test]
async fn reloaded_strict_tools(#[case] model: &str, #[case] strict: bool) {
    let mut inputs = deployment();
    inputs.model = format!("converse/{model}");
    let shared = inputs.anthropic.as_ref().unwrap();
    let source =
        format!(r#"{{"{model}":{{"litellm_provider":"bedrock_converse","mode":"chat"}}}}"#);
    shared.model_cost.store(Arc::new(CatalogSnapshot {
        cost_map: Arc::new(ModelCostMap::parse(source.as_bytes()).unwrap()),
        catalog: Arc::default(),
        provenance: CatalogProvenance::default(),
    }));
    let tools = r#""tools":[{"type":"function","function":{"name":"lookup","strict":true,"parameters":{"type":"object","properties":{}}}}]"#;
    let prepared = with_params(&inputs, tools, BedrockChat::Runtime, false);
    let (_, _, body) = signed_call(&inputs, prepared).await;
    let sent = serde_json::to_string(&body).unwrap();
    assert_eq!(sent.contains(r#""strict":true"#), strict);
}
