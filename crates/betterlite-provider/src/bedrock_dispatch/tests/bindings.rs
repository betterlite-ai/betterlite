#![cfg(test)]

use super::super::{BedrockChat, BedrockChatPrepared, BedrockChatResult, Globals, compose};
use super::execution::{deployment, prepare, signed_call};
use super::replies::bytes_answer;
use super::requests::with_params;
use super::{call, catalog};
use crate::operation::{ChatOperation, OperationError, OperationRequest, OperationResult};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::Adapter as _;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use betterlite_bedrock::model_routes::{BedrockRoute, ParamValue};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot};
use betterlite_openai::chat::ChatRequest;
use futures_util::TryStreamExt as _;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;
use std::sync::Arc;
use std::time::Duration;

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

// a reloaded alias is a key of its own in LiteLLM's map, so it routes and prices like the entry it names
#[rstest]
#[case::own_key(r#"{"bedrock/catalog-model":{"litellm_provider":"bedrock_converse"}}"#)]
#[case::alias(r#"{"bedrock/catalog-canonical":{"litellm_provider":"bedrock_converse","aliases":["bedrock/catalog-model"]}}"#)]
#[tokio::test]
async fn catalog_route(#[case] source: &str) {
    let mut inputs = deployment();
    inputs.model = "catalog-model".to_owned();
    let shared = inputs.anthropic.as_ref().unwrap();
    shared.catalog_store.store(Arc::new(CatalogSnapshot {
        cost_map: Arc::new(ModelCostMap::parse(source.as_bytes()).unwrap()),
        catalog: Arc::new(ModelCatalog::parse(source.as_bytes(), UnknownFields::Reject).unwrap()),
        provenance: CatalogProvenance::default(),
    }));
    let PreparedRequest::BedrockChat(BedrockChatPrepared(inner)) = prepare(&inputs, false) else {
        panic!("no Bedrock result")
    };
    shared.catalog_store.store(Arc::default());
    assert!(!inner.snapshot.cost_map.entries.is_empty());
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
        serde_json::from_str(r#"{"x-merge":"new"}"#).unwrap(),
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
    let other = deployment();
    let (_, second, _) = other.bedrock().unwrap();
    let wrong = BedrockChat::Runtime
        .execute(&second.remote.client, &prepared, &other)
        .await;
    assert!(matches!(
        wrong,
        Err(OperationError::UnavailableAdapter { .. })
    ));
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

fn stream_response(encoded: &str) -> Vec<u8> {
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
    bytes_answer("200 OK", &[("content-type", media)], &body)
}

#[rstest]
#[case::runtime("chat_completions/test", "")]
#[case::converse(
    "converse/anthropic.claude-3-sonnet-20240229-v1:0",
    "AAAAlwAAAFfzC+A+CzpldmVudC10eXBlBwARY29udGVudEJsb2NrRGVsdGENOm1lc3NhZ2UtdHlwZQcABWV2ZW50DTpjb250ZW50LXR5cGUHABBhcHBsaWNhdGlvbi9qc29ueyJkZWx0YSI6eyJ0ZXh0IjoiaGVsbG8ifSwiY29udGVudEJsb2NrSW5kZXgiOjB9K2EFQw=="
)]
#[case::invoke(
    "invoke/meta.llama",
    "AAAAhwAAAEuH6ivzCzpldmVudC10eXBlBwAFY2h1bmsNOm1lc3NhZ2UtdHlwZQcABWV2ZW50DTpjb250ZW50LXR5cGUHABBhcHBsaWNhdGlvbi9qc29ueyJieXRlcyI6ImV5Sm5aVzVsY21GMGFXOXVJam9pYUdWc2JHOGlmUT09In0nyAU1"
)]
#[case::anthropic(
    "invoke/anthropic.claude-3-sonnet-20240229-v1:0",
    "AAAA2wAAAEt6CQk5CzpldmVudC10eXBlBwAFY2h1bmsNOm1lc3NhZ2UtdHlwZQcABWV2ZW50DTpjb250ZW50LXR5cGUHABBhcHBsaWNhdGlvbi9qc29ueyJieXRlcyI6ImV5SjBlWEJsSWpvaVkyOXVkR1Z1ZEY5aWJHOWphMTlrWld4MFlTSXNJbWx1WkdWNElqb3dMQ0prWld4MFlTSTZleUowZVhCbElqb2lkR1Y0ZEY5a1pXeDBZU0lzSW5SbGVIUWlPaUpvWld4c2J5SjlmUT09In1kBaGf"
)]
#[case::openai_sse("openai/test", "")]
#[case::openai_binary(
    "openai/test",
    "AAAAhwAAAEuH6ivzCzpldmVudC10eXBlBwAFY2h1bmsNOm1lc3NhZ2UtdHlwZQcABWV2ZW50DTpjb250ZW50LXR5cGUHABBhcHBsaWNhdGlvbi9qc29ueyJieXRlcyI6ImV5Sm5aVzVsY21GMGFXOXVJam9pYUdWc2JHOGlmUT09In0nyAU1"
)]
#[tokio::test]
async fn stream_dispatch(#[case] model: &str, #[case] encoded: &str) {
    let serving = serve(stream_response(encoded), Duration::ZERO).unwrap();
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
        // a native stream that ended without a finish chunk still gets the wrapper's closing chunk
        assert!(text.contains(r#""finish_reason":"stop""#), "{text}");
    }
}

#[rstest]
#[case::platform("claude_platform/claude-sonnet-4-5")]
#[case::mantle("mantle/claude-sonnet-4-5")]
#[tokio::test]
async fn claude_stream_chunks(#[case] model: &str) {
    let events = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_stream\",\"role\":\"assistant\",\"model\":\"claude-3-haiku\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":7}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let serving = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], events),
        Duration::ZERO,
    )
    .unwrap();
    let mut inputs = deployment();
    inputs.api_base = format!("http://{}", serving.address);
    inputs.model = model.to_owned();
    inputs.api_key = Some(SecretString::from("trusted"));
    let prepared = prepare(&inputs, true);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let adapter = BedrockChat::Runtime;
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    serving.finish().unwrap();
    let OperationResult::BedrockChat(BedrockChatResult::Stream(frames)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing frames")
    };
    let text = String::from_utf8(frames.try_collect::<Vec<_>>().await.unwrap().concat()).unwrap();
    assert!(text.contains(r#""object":"chat.completion.chunk""#));
    assert!(text.contains(r#""id":"chatcmpl-"#), "{text}");
    assert!(text.contains(r#""created":0"#), "{text}");
    assert!(text.contains(r#""model":"claude-3-haiku""#), "{text}");
    assert!(text.contains(r#""content":"hello""#), "{text}");
    assert!(text.contains(r#""finish_reason":"stop""#), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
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
    let endpoint = r#""qualifier":"live""#;
    let prepared = with_params(&inputs, endpoint, BedrockChat::Runtime, false);
    let (target, _, agent) = signed_call(&inputs, prepared).await;
    assert!(target.ends_with("/invocations?qualifier=live"));
    assert_eq!(
        agent.get("prompt"),
        Some(&ParamValue::Text("hello".to_owned()))
    );
}

async fn platform_max_tokens(inputs: &Deployment, limit: u32) -> Option<ParamValue> {
    let source = format!(
        r#"{{"claude-live":{{"litellm_provider":"anthropic","mode":"chat","max_output_tokens":{limit}}}}}"#
    );
    inputs
        .anthropic
        .as_ref()
        .unwrap()
        .catalog_store
        .store(Arc::new(CatalogSnapshot {
            cost_map: Arc::new(ModelCostMap::parse(source.as_bytes()).unwrap()),
            catalog: Arc::new(
                ModelCatalog::parse(source.as_bytes(), UnknownFields::Reject).unwrap(),
            ),
            provenance: CatalogProvenance::default(),
        }));
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        request: ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hello"}]}"#)
            .unwrap(),
        model: inputs.model.clone(),
        control: ControlOptions::default(),
    }));
    let prepared = BedrockChat::Runtime
        .prepare(&operation, inputs, &catalog())
        .unwrap();
    let (_, _, body) = signed_call(inputs, prepared).await;
    body.get("max_tokens").cloned()
}

// AnthropicConfig.get_config reads get_max_tokens from the live map, so a reload moves the Claude Platform default
#[tokio::test]
async fn platform_max_tokens_follow_a_reload() {
    let mut inputs = deployment();
    inputs.api_key = Some(SecretString::from("trusted"));
    inputs.model = "claude_platform/claude-live".to_owned();
    let first = platform_max_tokens(&inputs, 1111).await;
    assert_eq!(first, Some(ParamValue::Number(Number::from(1111_u32))));
    let second = platform_max_tokens(&inputs, 2222).await;
    assert_eq!(second, Some(ParamValue::Number(Number::from(2222_u32))));
}

// One Converse stream for a tool the request sanitized from 1lookup to a1lookup.
const CONVERSE_TOOL_STREAM: &str = "AAAAdgAAAFKW1freCzpldmVudC10eXBlBwAMbWVzc2FnZVN0YXJ0DTptZXNzYWdlLXR5cGUHAAVldmVudA06Y29udGVudC10eXBlBwAQYXBwbGljYXRpb24vanNvbnsicm9sZSI6ImFzc2lzdGFudCJ9bzw4ZAAAALsAAABX9zoiOws6ZXZlbnQtdHlwZQcAEWNvbnRlbnRCbG9ja1N0YXJ0DTptZXNzYWdlLXR5cGUHAAVldmVudA06Y29udGVudC10eXBlBwAQYXBwbGljYXRpb24vanNvbnsic3RhcnQiOnsidG9vbFVzZSI6eyJ0b29sVXNlSWQiOiJ0b29sLTEiLCJuYW1lIjoiYTFsb29rdXAifX0sImNvbnRlbnRCbG9ja0luZGV4IjowfcHaQSsAAACzAAAAV8dKafoLOmV2ZW50LXR5cGUHABFjb250ZW50QmxvY2tEZWx0YQ06bWVzc2FnZS10eXBlBwAFZXZlbnQNOmNvbnRlbnQtdHlwZQcAEGFwcGxpY2F0aW9uL2pzb257ImRlbHRhIjp7InRvb2xVc2UiOnsiaW5wdXQiOiJ7XCJjaXR5XCI6XCJQYXJpc1wifSJ9fSwiY29udGVudEJsb2NrSW5kZXgiOjB96qThMgAAAH0AAABW5mgP1gs6ZXZlbnQtdHlwZQcAEGNvbnRlbnRCbG9ja1N0b3ANOm1lc3NhZ2UtdHlwZQcABWV2ZW50DTpjb250ZW50LXR5cGUHABBhcHBsaWNhdGlvbi9qc29ueyJjb250ZW50QmxvY2tJbmRleCI6MH1YQmUaAAAAegAAAFHKLEZlCzpldmVudC10eXBlBwALbWVzc2FnZVN0b3ANOm1lc3NhZ2UtdHlwZQcABWV2ZW50DTpjb250ZW50LXR5cGUHABBhcHBsaWNhdGlvbi9qc29ueyJzdG9wUmVhc29uIjoidG9vbF91c2UifaN5YzsAAACaAAAATm/wjE8LOmV2ZW50LXR5cGUHAAhtZXRhZGF0YQ06bWVzc2FnZS10eXBlBwAFZXZlbnQNOmNvbnRlbnQtdHlwZQcAEGFwcGxpY2F0aW9uL2pzb257InVzYWdlIjp7ImlucHV0VG9rZW5zIjoxLCJvdXRwdXRUb2tlbnMiOjIsInRvdGFsVG9rZW5zIjozfX2n6F5B";

// the Converse plan survives execute, so the stream undoes the request's tool-name sanitizing
#[tokio::test]
async fn converse_stream_tool_names() {
    let serving = serve(stream_response(CONVERSE_TOOL_STREAM), Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.model = "converse/anthropic.claude-3-sonnet-20240229-v1:0".to_owned();
    inputs.api_base = format!("http://{}", serving.address);
    inputs.api_key = Some(SecretString::from("trusted"));
    let fields = r#""tools":[{"type":"function","function":{"name":"1lookup","description":"Lookup","parameters":{"type":"object","properties":{"query":{"type":"string"}}}}}]"#;
    let prepared = with_params(&inputs, fields, BedrockChat::Runtime, true);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let adapter = BedrockChat::Runtime;
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    assert!(serving.finish().unwrap().body.contains("a1lookup"));
    let OperationResult::BedrockChat(BedrockChatResult::Stream(frames)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing frames")
    };
    let text = String::from_utf8(frames.try_collect::<Vec<_>>().await.unwrap().concat()).unwrap();
    assert!(text.contains(r#""name":"1lookup""#), "{text}");
    assert!(!text.contains("a1lookup"), "{text}");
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
    let shared = Arc::get_mut(inputs.anthropic.as_mut().unwrap()).unwrap();
    let runtime = shared.bedrock.as_mut().unwrap();
    runtime
        .globals
        .headers
        .insert("x-mantle-default".to_owned(), "configured".to_owned());
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        request: ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hello"}]}"#)
            .unwrap(),
        model: inputs.model.clone(),
        control: ControlOptions::default(),
    }));
    let prepared = BedrockChat::Mantle
        .prepare(&operation, &inputs, &catalog())
        .unwrap();
    let (target, headers, direct) = signed_call(&inputs, prepared).await;
    assert_eq!(target, "https://target.example/v1/chat/completions");
    assert_eq!(headers.get("x-mantle-default").unwrap(), "configured");
    assert_eq!(direct.get("stream"), Some(&ParamValue::Bool(false)));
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

#[tokio::test]
async fn gateway_agent_stream() {
    let frames =
        hex::decode(include_str!("../../bedrock_agent_dispatch/fixtures/trace.hex").trim())
            .unwrap();
    let media = [("content-type", "application/vnd.amazon.eventstream")];
    let serving = serve(bytes_answer("200 OK", &media, &frames), Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.model = "agent/ID/ALIAS".to_owned();
    inputs.api_base = format!("http://{}", serving.address);
    let adapter = BedrockChat::Runtime;
    let prepared = with_params(&inputs, r#""sessionID":"s1""#, adapter, true);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    assert!(
        serving
            .finish()
            .unwrap()
            .line
            .contains("/sessions/s1/text ")
    );
    let OperationResult::BedrockChat(BedrockChatResult::Stream(chunks)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing agent stream")
    };
    let text = String::from_utf8(chunks.try_collect::<Vec<_>>().await.unwrap().concat()).unwrap();
    assert!(text.contains("answer"));
    assert!(text.contains(r#""total_tokens":3"#));
    assert!(text.ends_with("data: [DONE]\n\n"));
}
