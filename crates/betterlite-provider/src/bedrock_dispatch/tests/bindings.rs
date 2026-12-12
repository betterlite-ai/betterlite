#![cfg(test)]

use super::super::{
    BedrockChat, BedrockChatPrepared, BedrockChatResult, Globals, compose, selection::Probe,
};
use super::execution::{deployment, prepare, signed_call};
use super::{call, catalog};
use crate::operation::{ChatOperation, OperationError, OperationRequest, OperationResult};
use crate::prepared::PreparedRequest;
use crate::provider::Adapter as _;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use betterlite_bedrock::bedrock_model_capabilities::ModelInfoLookup as _;
use betterlite_bedrock::model_routes::{BedrockRoute, ParamValue};
use betterlite_context::chat_config_selection::facts::ModelFamilyProbe as _;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use futures_util::TryStreamExt as _;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::sync::Arc;
use std::time::Duration;

#[test]
fn family_probe() {
    let mut models = catalog();
    models.chat_models.insert("o3".to_owned());
    let probe = Probe { catalog: &models };
    assert!(probe.openai_o_series("o3"));
    assert!(!probe.openai_o_series("o4"));
    assert!(probe.openai_catalog_model("o3"));
    assert!(!probe.openai_catalog_model("unknown"));
    assert!(probe.openai_gpt_5("gpt-5"));
    assert!(!probe.openai_gpt_5("gpt-5-chat"));
    assert!(probe.azure_gpt_5("gpt5_series"));
    assert!(!probe.azure_gpt_5("gpt-5-chat"));
}

#[rstest]
#[case::mantle(BedrockChat::Mantle)]
#[case::nova(BedrockChat::Nova)]
fn key_priority(#[case] provider: BedrockChat) {
    let mut globals = Globals::default();
    globals.mantle.api_base = Some("env-base".to_owned());
    globals.mantle.api_key = Some(SecretString::from("env-key"));
    globals.nova.api_base_environment = Some("env-base".to_owned());
    globals.nova.api_key_environment = Some(SecretString::from("env-key"));
    let mut input = call("test");
    input.provider = provider;
    input.optional.insert("top_p".to_owned(), ParamValue::Null);
    let from_env = compose(input.clone(), &globals, &catalog()).unwrap();
    assert_eq!(from_env.api_base.unwrap(), "env-base");
    assert_eq!(from_env.api_key.unwrap().expose_secret(), "env-key");
    assert_eq!(from_env.optional, input.optional);
    input.api_key = Some(SecretString::from("given"));
    input.plan.api_base = Some("url".to_owned());
    let explicit = compose(input, &globals, &catalog()).unwrap();
    assert_eq!(explicit.api_base.as_deref(), Some("url"));
    assert_eq!(explicit.api_key.unwrap().expose_secret(), "given");
}

#[tokio::test]
async fn catalog_route() {
    let mut inputs = deployment();
    inputs.model = "catalog-model".to_owned();
    let shared = Arc::get_mut(inputs.anthropic.as_mut().unwrap()).unwrap();
    let entry = serde_json::from_str(r#"{"litellm_provider":"bedrock_converse"}"#).unwrap();
    shared
        .map
        .entries
        .insert("bedrock/catalog-model".to_owned(), entry);
    let model = shared.bedrock_model_info("catalog-model").await.unwrap();
    assert!(model.fields.contains_key("litellm_provider"));
    let PreparedRequest::BedrockChat(BedrockChatPrepared(inner)) = prepare(&inputs, false) else {
        panic!("no Bedrock result")
    };
    assert_eq!(inner.completion.route, BedrockRoute::Converse);
    assert!(
        inner
            .completion
            .price_map
            .contains_key("bedrock/catalog-model")
    );
}

#[test]
fn filtered_params() {
    let source = br#"{
        "messages":[],"top_k":3,"custom_prompt_dict":{"name":{}},
        "aws_access_key_id":"untrusted","drop_params":true,"other":null,
        "headers":{"x-merge":"old"}
    }"#;
    let inputs = deployment();
    let mut request = ChatRequest::parse(source).unwrap();
    request.passthrough.insert(
        "extra_headers".to_owned(),
        serde_json::json!({"x-merge":"new"}),
    );
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        request,
        model: inputs.model.clone(),
        control: ControlOptions::default(),
    }));
    let prepared = BedrockChat::Runtime
        .prepare(&operation, &inputs, &catalog())
        .unwrap();
    let PreparedRequest::BedrockChat(BedrockChatPrepared(inner)) = prepared else {
        panic!("no Bedrock result")
    };
    let call = &inner.completion;
    assert_eq!(call.route, BedrockRoute::Converse);
    assert_eq!(call.headers.get("x-merge").map(String::as_str), Some("new"));
    assert!(call.prompts.contains_key("name"));
    assert!(call.optional.contains_key("top_k"));
    assert!(!call.optional.contains_key("aws_access_key_id"));
    assert!(!call.optional.contains_key("other"));
    assert!(!call.optional.contains_key("drop_params"));
}

#[tokio::test]
async fn cross_deployment_execute() {
    let mut inputs = deployment();
    let prepared = prepare(&inputs, false);
    inputs.model_id = Some("two".to_owned());
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let result = BedrockChat::Runtime
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await;
    assert!(matches!(
        result,
        Err(OperationError::UnavailableAdapter { .. })
    ));
}

#[rstest]
#[case::runtime("chat_completions/test", "")]
#[case::converse(
    "converse/test",
    "AAAAlwAAAFfzC+A+CzpldmVudC10eXBlBwARY29udGVudEJsb2NrRGVsdGENOm1lc3NhZ2UtdHlwZQcABWV2ZW50DTpjb250ZW50LXR5cGUHABBhcHBsaWNhdGlvbi9qc29ueyJkZWx0YSI6eyJ0ZXh0IjoiaGVsbG8ifSwiY29udGVudEJsb2NrSW5kZXgiOjB9K2EFQw=="
)]
#[case::invoke(
    "invoke/meta.llama",
    "AAAAhwAAAEuH6ivzCzpldmVudC10eXBlBwAFY2h1bmsNOm1lc3NhZ2UtdHlwZQcABWV2ZW50DTpjb250ZW50LXR5cGUHABBhcHBsaWNhdGlvbi9qc29ueyJieXRlcyI6ImV5Sm5aVzVsY21GMGFXOXVJam9pYUdWc2JHOGlmUT09In0nyAU1"
)]
#[case::openai_sse("openai/test", "")]
#[case::openai_binary(
    "openai/test",
    "AAAAhwAAAEuH6ivzCzpldmVudC10eXBlBwAFY2h1bmsNOm1lc3NhZ2UtdHlwZQcABWV2ZW50DTpjb250ZW50LXR5cGUHABBhcHBsaWNhdGlvbi9qc29ueyJieXRlcyI6ImV5Sm5aVzVsY21GMGFXOXVJam9pYUdWc2JHOGlmUT09In0nyAU1"
)]
#[tokio::test]
async fn stream_dispatch(#[case] model: &str, #[case] encoded: &str) {
    let body = if encoded.is_empty() {
        b"data: [DONE]\n\n".to_vec()
    } else {
        STANDARD.decode(encoded).unwrap()
    };
    let media = if encoded.is_empty() {
        "text/event-stream"
    } else {
        "application/vnd.amazon.eventstream"
    };
    let mut response = reply(
        "200 OK",
        &[("content-type", media)],
        " ".repeat(body.len()).as_str(),
    );
    response.truncate(response.len() - body.len());
    response.extend(body);
    let serving = serve(response, Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.api_base = format!("http://{}", serving.address);
    inputs.model = model.to_owned();
    let prepared = prepare(&inputs, true);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let adapter = BedrockChat::Runtime;
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    let request = serving.finish().unwrap();
    assert!(request.head.contains("first-access"));
    let decoded = adapter.decode(&prepared, upstream).unwrap();
    let OperationResult::BedrockChat(BedrockChatResult::Stream(frames)) = decoded else {
        panic!("missing frames")
    };
    let text = String::from_utf8(frames.try_collect::<Vec<_>>().await.unwrap().concat()).unwrap();
    assert!(text.ends_with("data: [DONE]\n\n"));
    if !encoded.is_empty() {
        assert!(text.contains(r#""content":"hello""#), "{text}");
    }
}

#[tokio::test]
async fn special_routes() {
    let mut inputs = deployment();
    inputs.api_key = Some(SecretString::from("trusted"));
    inputs.model = "claude_platform/claude-sonnet-4-5".to_owned();
    let (url, headers, body) = signed_call(&inputs, prepare(&inputs, false)).await;
    assert!(url.ends_with("/v1/messages"));
    assert_eq!(headers.get("anthropic-workspace-id").unwrap(), "workspace");
    assert_eq!(headers.get("x-api-key").unwrap(), "trusted");
    assert!(!headers.contains_key("authorization"));
    assert!(body.contains_key("messages"));
    inputs.model =
        "agentcore/arn:aws:bedrock-agentcore:us-east-1:123456789012:runtime/test".to_owned();
    let (target, _, agent) = signed_call(&inputs, prepare(&inputs, false)).await;
    assert!(target.ends_with("/invocations"));
    assert_eq!(
        agent.get("prompt"),
        Some(&ParamValue::Text("hello".to_owned()))
    );
}

#[rstest]
#[case::deployment("us-east-1", Some("us-east-1"))]
#[case::environment("eu-west-1", None)]
#[tokio::test]
async fn mantle_surfaces(#[case] region: &str, #[case] configured: Option<&str>) {
    let mut inputs = deployment();
    inputs.api_base.clear();
    inputs.model = "mantle/claude-sonnet-4-5".to_owned();
    inputs.api_key = Some(SecretString::from("trusted"));
    let shared = Arc::get_mut(inputs.anthropic.as_mut().unwrap()).unwrap();
    let runtime = shared.bedrock.as_mut().unwrap();
    runtime
        .settings
        .deployments
        .first_mut()
        .unwrap()
        .region_name = configured.map(str::to_owned);
    runtime.endpoints.aws_region = Some("eu-west-1".to_owned());
    let (url, _, body) = signed_call(&inputs, prepare(&inputs, false)).await;
    assert_eq!(
        url,
        format!("https://bedrock-mantle.{region}.api.aws/anthropic/v1/messages")
    );
    assert_eq!(
        body.get("model"),
        Some(&ParamValue::Text("claude-sonnet-4-5".to_owned()))
    );
}
#[tokio::test]
async fn direct_mantle() {
    let mut inputs = deployment();
    inputs.api_key = Some(SecretString::from("trusted"));
    inputs.model = "openai.gpt-oss-20b".to_owned();
    inputs.api_base = "https://target.example/v1".to_owned();
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        request: ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hello"}]}"#)
            .unwrap(),
        model: inputs.model.clone(),
        control: ControlOptions::default(),
    }));
    let prepared = BedrockChat::Mantle
        .prepare(&operation, &inputs, &catalog())
        .unwrap();
    let (target, _, direct) = signed_call(&inputs, prepared).await;
    assert_eq!(target, "https://target.example/v1/chat/completions");
    assert!(!direct.contains_key("anthropic_version"));
    assert_eq!(direct.get("model"), Some(&ParamValue::Text(inputs.model)));
}

#[tokio::test]
async fn file_media() {
    let serving = serve(
        reply("200 OK", &[("content-type", "application/pdf")], "%PDF-"),
        Duration::ZERO,
    )
    .unwrap();
    let mut inputs = deployment();
    inputs.model = "openai/test".to_owned();
    let source = r#"{"messages":[{"role":"user","content":[{"type":"file","file":{"file_id":"http://HOST/report.pdf"}}]}]}"#.replace("HOST",&serving.address.to_string());
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        request: ChatRequest::parse(source.as_bytes()).unwrap(),
        model: inputs.model.clone(),
        control: ControlOptions::default(),
    }));
    let prepared = BedrockChat::Runtime
        .prepare(&operation, &inputs, &catalog())
        .unwrap();
    let (_, _, body) = signed_call(&inputs, prepared).await;
    assert_eq!(serving.finish().unwrap().line, "GET /report.pdf HTTP/1.1");
    assert!(
        serde_json::to_string(&body)
            .unwrap()
            .contains("data:application/pdf;base64,JVBERi0=")
    );
}

#[tokio::test]
async fn invoke_prompt() {
    let mut inputs = deployment();
    inputs.model = "ai21.j2".to_owned();
    let source = br#"{"messages":[{"role":"user","content":"hello"}],
        "custom_prompt_dict":{"ai21.j2":{"roles":{"user":{"pre_message":"[","post_message":"]"}}}}}"#;
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        request: ChatRequest::parse(source).unwrap(),
        model: inputs.model.clone(),
        control: ControlOptions::default(),
    }));
    let prepared = BedrockChat::Runtime
        .prepare(&operation, &inputs, &catalog())
        .unwrap();
    let (url, _, body) = signed_call(&inputs, prepared).await;
    assert!(url.ends_with("/model/ai21.j2/invoke"));
    assert_eq!(
        body.get("prompt"),
        Some(&ParamValue::Text("[hello]".to_owned()))
    );
}
