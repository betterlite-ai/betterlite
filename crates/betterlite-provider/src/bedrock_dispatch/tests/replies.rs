#![cfg(test)]
use super::super::{BedrockChat, BedrockChatResult, frames};
use super::{
    execution::{deployment, prepare},
    requests::with_params,
};
use crate::{
    operation::{OperationError, OperationResult},
    provider::Adapter as _,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use betterlite_bedrock::invoke_events::DecoderClock;
use betterlite_http::error::HttpError;
use betterlite_http_fixture::{reply::reply as answer, server::serve};
use betterlite_openai::stream::chunk::Chunk;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use rstest::rstest;
use secrecy::SecretString;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{io, time::Duration};
use uuid::Uuid;

#[rstest]
#[case::converse("converse/test",r#"{"output":{"message":{"role":"assistant","content":[{"text":"answer"}]}},"stopReason":"end_turn","serviceTier":{"type":"priority"},"usage":{"inputTokens":3,"outputTokens":2,"totalTokens":5}}"#,"priority")]
#[case::runtime("chat_completions/test",r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"<reasoning>why</reasoning>answer"}}]}"#,"why")]
#[case::moonshot("invoke/moonshot.foo",r#"{"id":"id","created":3,"choices":[{"index":0,"message":{"role":"assistant","content":"<reasoning>why</reasoning>answer","reasoning_content":"old"}}]}"#,r#""reasoning_content":"why""#)]
#[case::llama("invoke/meta.llama",r#"{"generation":"answer","stop_reason":"stop","prompt_token_count":1,"generation_token_count":2}"#,"stop")]
#[case::qwen("invoke/qwen2.foo", r#"{"text":"answer"}"#, "stop")]
#[case::agentcore(
    "agentcore/arn:aws:bedrock-agentcore:us-east-1:123456789012:runtime/test",
    r#"{"response":"answer"}"#,
    "stop"
)]
#[case::qwen3("invoke/qwen3.foo", r#"{"generation":"answer"}"#, "stop")]
#[case::mantle("mantle/claude-sonnet-4-5",r#"{"type":"message","id":"msg_a","role":"assistant","model":"claude","content":[{"type":"text","text":"answer"}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":3}}"#,"stop")]
#[case::platform("claude_platform/claude-sonnet-4-5",r#"{"type":"message","id":"msg_a","role":"assistant","model":"claude","content":[{"type":"text","text":"answer"}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":3}}"#,"stop")]
#[tokio::test]
async fn buffered_native(#[case] model: &str, #[case] body: &str, #[case] expected: &str) {
    let serving = serve(
        answer("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let mut inputs = deployment();
    inputs.model = model.to_owned();
    inputs.api_base = format!("http://{}", serving.address);
    inputs.api_key = Some(SecretString::from("trusted"));
    let prepared = if inputs.model.starts_with("agentcore/") {
        with_params(
            &inputs,
            r#""qualifier":"live""#,
            BedrockChat::Runtime,
            false,
        )
    } else {
        prepare(&inputs, false)
    };
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let adapter = BedrockChat::Runtime;
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    serving.finish().unwrap();
    let OperationResult::BedrockChat(BedrockChatResult::Complete(bytes)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing reply")
    };
    let reply = String::from_utf8(bytes).unwrap();
    assert!(reply.contains(r#""model":"client""#));
    assert!(reply.contains(r#""content":"answer""#), "{reply}");
    assert!(reply.contains(expected), "{reply}");
}

#[tokio::test]
async fn split_reasoning() {
    let first = b"data: {\"choices\":[{\"delta\":{\"content\":\"<reas\"}}]}\n\nda";
    let rest = b"ta: {\"choices\":[{\"delta\":{\"content\":\"oning>why</reasoning>answer\"}}]}\n\ndata: [DONE]";
    let chunks = stream::iter([Ok(first.to_vec()), Ok(rest.to_vec())]).boxed();
    let output = frames::reasoning(
        chunks,
        "test".to_owned(),
        DecoderClock {
            next_id: Uuid::nil,
            now: || 0,
        },
        true,
        "bedrock",
    )
    .try_collect::<Vec<_>>()
    .await
    .unwrap();
    let text = String::from_utf8(output.concat()).unwrap();
    assert!(text.contains(r#""reasoning_content":"why""#));
    assert!(text.contains(r#""content":"answer""#));
    // the provider omitted the model, so the request's resolved model fills it
    assert!(text.contains(r#""model":"test""#), "{text}");
    assert_eq!(text.matches(r#""finish_reason":"stop""#).count(), 1);
    assert!(text.ends_with("data: [DONE]\n\n"));
}

#[rstest]
#[case::timeout(HttpError::Timeout, 408)]
#[case::too_large(HttpError::TooLarge { limit: 1 }, 500)]
#[tokio::test]
async fn stream_read_failure_is_terminal(#[case] error: HttpError, #[case] status: u16) {
    let chunks = stream::iter([Err(error), Ok(b"data: [DONE]\n\n".to_vec())]).boxed();
    let mut output = frames::reasoning(
        chunks,
        "test".to_owned(),
        DecoderClock {
            next_id: Uuid::nil,
            now: || 0,
        },
        false,
        "bedrock",
    );
    let failure = output.next().await.unwrap().unwrap_err();
    assert_eq!(failure.status, status);
    let text = serde_json::to_string(&failure.body).unwrap();
    assert!(text.contains(r#""type":null"#), "{text}");
    assert!(text.contains(&format!(r#""code":"{status}""#)));
    assert!(output.next().await.is_none());
}

// A timeout after the finish reason still fails: LiteLLM finalizes only a read or protocol disconnect.
#[tokio::test]
async fn timeout_after_finish_is_terminal() {
    let finished = b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_vec();
    let chunks = stream::iter([Ok(finished), Err(HttpError::Timeout)]).boxed();
    let mut output = frames::reasoning(
        chunks,
        "test".to_owned(),
        DecoderClock {
            next_id: Uuid::nil,
            now: || 0,
        },
        false,
        "bedrock",
    );
    output.next().await.unwrap().unwrap();
    let failure = output.next().await.unwrap().unwrap_err();
    assert_eq!(failure.status, 408);
    assert!(output.next().await.is_none());
}

// LiteLLM finalizes a stream whose finish reason arrived before the body read failed, keeping its usage summary.
#[tokio::test]
async fn disconnect_after_finish_is_finalized() {
    let events = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"answer\"}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n"
    );
    // the head declares eight bytes the connection never delivers, so the read fails after the finish
    let promised = events.len() + 8;
    let mut response = answer(
        "200 OK",
        &[("content-type", "text/event-stream")],
        &" ".repeat(promised),
    );
    response.truncate(response.len() - promised);
    response.extend(events.as_bytes());
    let serving = serve(response, Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.api_base = format!("http://{}", serving.address);
    inputs.api_key = Some(SecretString::from("trusted"));
    let adapter = BedrockChat::Runtime;
    let prepared = prepare(&inputs, true);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    serving.finish().unwrap();
    let OperationResult::BedrockChat(BedrockChatResult::Stream(chunks)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing stream")
    };
    let text = String::from_utf8(chunks.try_collect::<Vec<_>>().await.unwrap().concat()).unwrap();
    assert!(text.contains(r#""total_tokens":5"#), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
}

#[tokio::test]
async fn converse_tools() {
    let body = r#"{"output":{"message":{"role":"assistant","content":[{"toolUse":{"toolUseId":"abc","name":"a1lookup","input":{"query":"hello"}}}]}},"stopReason":"tool_use","usage":{"inputTokens":3,"outputTokens":2,"totalTokens":5},"trace":{"guardrail":{"action":"NONE"}},"serviceTier":{"type":"priority"}}"#;
    let serving = serve(answer("200 OK", &[], body), Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.api_base = format!("http://{}", serving.address);
    inputs.model = "converse/anthropic.claude-3-sonnet-20240229-v1:0".to_owned();
    let fields = r#""tools":[{"type":"function","function":{"name":"1lookup","description":"Lookup","parameters":{"type":"object","properties":{"query":{"type":"string"}}}}}]"#;
    let adapter = BedrockChat::Runtime;
    let prepared = with_params(&inputs, fields, adapter, false);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    assert!(serving.finish().unwrap().body.contains("a1lookup"));
    let OperationResult::BedrockChat(BedrockChatResult::Complete(bytes)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing reply")
    };
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.contains(r#""name":"1lookup""#));
    assert!(text.contains(r#""service_tier":"priority""#));
    assert!(text.contains(r#""trace":{"guardrail":{"action":"NONE"}}"#));
    assert!(text.contains(r#""total_tokens":5"#));
}

// LiteLLM maps a Bedrock HTTP error with _map_bedrock_exception, whose BadRequestError carries no body, so the provider's param is dropped
#[tokio::test]
async fn provider_status() {
    let body = r#"{"error":{"message":"bad request","type":"invalid_request_error","param":"messages","code":"invalid_value"}}"#;
    let serving = serve(answer("400 Bad Request", &[], body), Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.api_base = format!("http://{}", serving.address);
    let adapter = BedrockChat::Runtime;
    let prepared = prepare(&inputs, false);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    serving.finish().unwrap();
    let Err(OperationError::Provider { response }) = adapter.decode(&prepared, upstream) else {
        panic!("lost upstream error")
    };
    assert_eq!(response.status, 400);
    let text = String::from_utf8(response.body).unwrap();
    assert!(text.contains(r#""type":"invalid_request_error""#), "{text}");
    assert!(text.contains(r#""param":null"#), "{text}");
    assert!(text.contains(r#""code":"400""#), "{text}");
    assert!(!text.contains("messages"), "{text}");
    assert!(!text.contains("invalid_value"), "{text}");
}

// the mapping classifies from the provider's error text before it ever looks at the status
#[rstest]
#[case::runtime("chat_completions/test", &[])]
#[case::converse_non_ascii("converse/test", &[("content-type", "text/plain; charset=\"utf\u{ad}32\"")])]
#[tokio::test]
async fn provider_status_classified_from_text(
    #[case] model: &str,
    #[case] headers: &[(&str, &str)],
) {
    let reply = answer(
        "400 Bad Request",
        headers,
        "ThrottlingException private-value",
    );
    let OperationError::Provider { response } =
        buffered_error(BedrockChat::Runtime, model, reply).await
    else {
        panic!("lost upstream error")
    };
    assert_eq!(response.status, 429);
    let text = String::from_utf8(response.body).unwrap();
    assert!(text.contains(r#""type":"throttling_error""#), "{text}");
    assert!(text.contains(r#""param":null"#), "{text}");
    assert!(text.contains(r#""code":"429""#), "{text}");
    assert!(!text.contains("private-value"), "{text}");
}

// no error text matches this body, so the status alone decides the mapped exception
#[tokio::test]
async fn provider_status_fallback() {
    let body = r#"{"error":{"message":"request denied by policy","type":"invalid_request_error","param":"messages","code":"invalid_value"}}"#;
    let serving = serve(answer("401 Unauthorized", &[], body), Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.api_base = format!("http://{}", serving.address);
    let adapter = BedrockChat::Runtime;
    let prepared = prepare(&inputs, false);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    serving.finish().unwrap();
    let Err(OperationError::Provider { response }) = adapter.decode(&prepared, upstream) else {
        panic!("lost upstream error")
    };
    assert_eq!(response.status, 401);
    let text = String::from_utf8(response.body).unwrap();
    assert!(text.contains(r#""type":"authentication_error""#), "{text}");
    assert!(text.contains(r#""param":null"#), "{text}");
    assert!(text.contains(r#""code":"401""#), "{text}");
    assert!(!text.contains("invalid_value"), "{text}");
}

pub(super) fn bytes_answer(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut response = answer(status, headers, &" ".repeat(body.len()));
    response.truncate(response.len().saturating_sub(body.len()));
    response.extend_from_slice(body);
    response
}

async fn buffered_error(adapter: BedrockChat, model: &str, reply: Vec<u8>) -> OperationError {
    let serving = serve(reply, Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.api_base = format!("http://{}", serving.address);
    inputs.model = model.to_owned();
    inputs.api_key = Some(SecretString::from("trusted"));
    let prepared = with_params(&inputs, r#""temperature":0.5"#, adapter, false);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    serving.finish().unwrap();
    let Err(error) = adapter.decode(&prepared, upstream) else {
        panic!("lost upstream error")
    };
    error
}

#[rstest]
#[case::direct(BedrockChat::Mantle, "google.gemma-4-31b", 500)]
#[case::runtime(BedrockChat::Runtime, "mantle/claude-sonnet-4-5", 503)]
#[tokio::test]
async fn buffered_mantle_context_window(
    #[case] adapter: BedrockChat,
    #[case] model: &str,
    #[case] status: u16,
) {
    let body = r#"{"type":"validation_error","message":"prompt tokens (1025) exceed model maximum (1024)"}"#;
    let reply = answer("500 Internal Server Error", &[], body);
    let OperationError::Provider { response } = buffered_error(adapter, model, reply).await else {
        panic!("expected provider error")
    };
    assert_eq!(response.status, status);
    let text = String::from_utf8(response.body).unwrap();
    assert!(text.contains(r#""type":"internal_server_error""#), "{text}");
    assert!(text.contains(r#""param":null"#), "{text}");
    assert!(text.contains(&format!(r#""code":"{status}""#)), "{text}");
}

// The mapped envelope replaces the provider body and status but keeps the upstream headers the route forwards.
#[tokio::test]
async fn provider_error_keeps_upstream_headers() {
    let body = r#"{"error":{"message":"bad request","type":"invalid_request_error","param":"messages","code":"invalid_value"}}"#;
    let reply = answer(
        "400 Bad Request",
        &[
            ("x-request-id", "req-123"),
            ("x-ratelimit-remaining-tokens", "7"),
            ("set-cookie", "session=fixture-session-token"),
        ],
        body,
    );
    let error = buffered_error(BedrockChat::Runtime, "chat_completions/test", reply).await;
    assert!(!format!("{error:?}").contains("fixture-session-token"));
    let OperationError::Provider { response } = error else {
        panic!("lost upstream error")
    };
    assert!(response.headers.get("set-cookie").unwrap().is_sensitive());
    assert_eq!(response.status, 400);
    assert_eq!(response.headers.get("x-request-id").unwrap(), "req-123");
    assert_eq!(
        response
            .headers
            .get("x-ratelimit-remaining-tokens")
            .unwrap(),
        "7"
    );
}

// exception_type() checks its timeout phrases before any provider branch, so this text answers 408, not the provider's 400.
#[tokio::test]
async fn provider_error_uses_the_shared_timeout_preamble() {
    let serving = serve(
        answer("400 Bad Request", &[], "Request Timeout Error"),
        Duration::ZERO,
    )
    .unwrap();
    let mut inputs = deployment();
    inputs.api_base = format!("http://{}", serving.address);
    let adapter = BedrockChat::Runtime;
    let prepared = prepare(&inputs, false);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    serving.finish().unwrap();
    let Err(OperationError::Provider { response }) = adapter.decode(&prepared, upstream) else {
        panic!("lost upstream error")
    };
    assert_eq!(response.status, 408);
    let text = String::from_utf8(response.body).unwrap();
    assert!(text.contains(r#""type":"invalid_request_error""#), "{text}");
    assert!(text.contains(r#""param":null"#), "{text}");
    assert!(text.contains(r#""code":"408""#), "{text}");
}

fn wide_body(text: &str, encode: fn(u32) -> [u8; 4]) -> Vec<u8> {
    text.chars()
        .flat_map(|character| encode(u32::from(character)))
        .collect()
}

#[tokio::test]
async fn unmarked_utf32_failure() {
    let body = wide_body("Service unavailable", u32::to_le_bytes);
    let reply = bytes_answer(
        "503 Service Unavailable",
        &[
            ("content-type", "text/plain; charset=utf-32"),
            ("x-request-id", "req-123"),
            ("x-ratelimit-remaining-tokens", "7"),
        ],
        &body,
    );
    let OperationError::Provider { response } =
        buffered_error(BedrockChat::Runtime, "chat_completions/test", reply).await
    else {
        panic!("lost decoding failure")
    };
    assert_eq!(response.status, 500);
    assert!(response.headers.is_empty());
    let text = String::from_utf8(response.body).unwrap();
    assert!(text.contains(r#""type":"internal_server_error""#), "{text}");
    assert!(text.contains(r#""param":null"#), "{text}");
    assert!(text.contains(r#""code":"500""#), "{text}");
}

const THROTTLED: &str = "ThrottlingException quota d\u{e9}pass\u{e9}";

#[rstest]
#[case::latin1("iso-8859-1", b"ThrottlingException quota d\xe9pass\xe9".to_vec())]
#[case::utf32("utf-32", wide_body(&format!("\u{feff}{THROTTLED}"), u32::to_le_bytes))]
#[case::mixed_little("utf-32_le", wide_body(THROTTLED, u32::to_le_bytes))]
#[case::mixed_big("utf_32-be", wide_body(THROTTLED, u32::to_be_bytes))]
#[case::dotted_little("utf.32le", wide_body(THROTTLED, u32::to_le_bytes))]
#[case::dotted_big("utf.32be", wide_body(THROTTLED, u32::to_be_bytes))]
#[tokio::test]
async fn provider_error_decodes_the_declared_charset(#[case] charset: &str, #[case] body: Vec<u8>) {
    let content_type = format!("text/plain; charset={charset}");
    let reply = bytes_answer("400 Bad Request", &[("content-type", &content_type)], &body);
    let OperationError::Provider { response } =
        buffered_error(BedrockChat::Runtime, "chat_completions/test", reply).await
    else {
        panic!("lost upstream error")
    };
    assert_eq!(response.status, 429);
    let text = String::from_utf8(response.body).unwrap();
    assert!(text.contains(r#""type":"throttling_error""#), "{text}");
    assert!(text.contains(r#""param":null"#), "{text}");
    assert!(text.contains(r#""code":"429""#), "{text}");
}

#[tokio::test]
async fn fake_stream() {
    let body = r#"{"output":{"message":{"role":"assistant","content":[{"text":"answer"}]}},"stopReason":"end_turn","usage":{"inputTokens":3,"outputTokens":2,"totalTokens":5}}"#;
    let serving = serve(answer("200 OK", &[], body), Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.model = "converse/ai21.jamba".to_owned();
    inputs.api_base = format!("http://{}", serving.address);
    let adapter = BedrockChat::Runtime;
    let prepared = prepare(&inputs, true);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    assert!(serving.finish().unwrap().line.contains("/converse "));
    let OperationResult::BedrockChat(BedrockChatResult::Stream(chunks)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing simulated stream")
    };
    let text = String::from_utf8(chunks.try_collect::<Vec<_>>().await.unwrap().concat()).unwrap();
    assert!(text.contains("answer"));
    assert_eq!(text.matches(r#""finish_reason":"stop""#).count(), 1);
    assert!(text.contains(r#""total_tokens":5"#), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"));
}

// The native Invoke wrapper sends Ai21 to the buffered /invoke endpoint and converts the Converse answer it gets.
#[tokio::test]
async fn ai21_stream_is_simulated() {
    let body = r#"{"output":{"message":{"role":"assistant","content":[{"text":"answer"}]}},"stopReason":"end_turn","usage":{"inputTokens":3,"outputTokens":2,"totalTokens":5}}"#;
    let serving = serve(
        answer("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let mut inputs = deployment();
    inputs.model = "invoke/ai21.j2-mid-v1".to_owned();
    inputs.api_base = format!("http://{}", serving.address);
    let adapter = BedrockChat::Runtime;
    let prepared = prepare(&inputs, true);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    let request = serving.finish().unwrap();
    assert!(
        request.line.ends_with("/invoke HTTP/1.1"),
        "{}",
        request.line
    );
    let OperationResult::BedrockChat(BedrockChatResult::Stream(chunks)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing simulated stream")
    };
    let text = String::from_utf8(chunks.try_collect::<Vec<_>>().await.unwrap().concat()).unwrap();
    assert!(text.contains("answer"), "{text}");
    assert!(text.contains(r#""role":"assistant""#), "{text}");
    assert!(text.contains(r#""finish_reason":"stop""#), "{text}");
    assert!(text.contains(r#""total_tokens":5"#), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
}

const LLAMA_STREAM: &str = "AAAA4wAAAEvrWPp+CzpldmVudC10eXBlBwAFY2h1bmsNOm1lc3NhZ2UtdHlwZQcABWV2ZW50DTpjb250ZW50LXR5cGUHABBhcHBsaWNhdGlvbi9qc29ueyJieXRlcyI6ImV5Sm5aVzVsY21GMGFXOXVJam9pYUdWc2JHOGlMQ0p6ZEc5d1gzSmxZWE52YmlJNmJuVnNiQ3dpY0hKdmJYQjBYM1J2YTJWdVgyTnZkVzUwSWpveExDSm5aVzVsY21GMGFXOXVYM1J2YTJWdVgyTnZkVzUwSWpveGZRPT0ifYaqGRoAAADjAAAAS+tY+n4LOmV2ZW50LXR5cGUHAAVjaHVuaw06bWVzc2FnZS10eXBlBwAFZXZlbnQNOmNvbnRlbnQtdHlwZQcAEGFwcGxpY2F0aW9uL2pzb257ImJ5dGVzIjoiZXlKblpXNWxjbUYwYVc5dUlqb2lJSGR2Y214a0lpd2ljM1J2Y0Y5eVpXRnpiMjRpT201MWJHd3NJbkJ5YjIxd2RGOTBiMnRsYmw5amIzVnVkQ0k2TVN3aVoyVnVaWEpoZEdsdmJsOTBiMnRsYmw5amIzVnVkQ0k2TW4wPSJ9Fx9mcQ==";

fn changing_uuid() -> Uuid {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    Uuid::from_u128(u128::from(NEXT.fetch_add(1, Ordering::SeqCst)) + 1)
}

fn changing_seconds() -> i64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    i64::try_from(NEXT.fetch_add(1, Ordering::SeqCst)).unwrap_or(i64::MAX)
}

#[derive(serde::Deserialize)]
struct ChunkIdentity {
    id: String,
    created: i64,
    choices: Vec<IdentityChoice>,
}

#[derive(serde::Deserialize)]
struct IdentityChoice {
    delta: IdentityDelta,
}

#[derive(serde::Deserialize)]
struct IdentityDelta {
    role: Option<String>,
    content: Option<String>,
}

fn llama_stream_body() -> Vec<u8> {
    let events = STANDARD.decode(LLAMA_STREAM).unwrap();
    bytes_answer(
        "200 OK",
        &[("content-type", "application/vnd.amazon.eventstream")],
        &events,
    )
}

async fn llama_stream_text() -> String {
    let serving = serve(llama_stream_body(), Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.model = "invoke/meta.llama".to_owned();
    inputs.api_base = format!("http://{}", serving.address);
    let shared = Arc::get_mut(inputs.anthropic.as_mut().unwrap()).unwrap();
    shared.bedrock.as_mut().unwrap().sources.clock = DecoderClock {
        next_id: changing_uuid,
        now: changing_seconds,
    };
    let adapter = BedrockChat::Runtime;
    let prepared = prepare(&inputs, true);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    serving.finish().unwrap();
    let OperationResult::BedrockChat(BedrockChatResult::Stream(chunks)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing stream")
    };
    String::from_utf8(chunks.try_collect::<Vec<_>>().await.unwrap().concat()).unwrap()
}

// The wrapper keeps one id and creation time and gives the assistant role to its first delta only.
#[tokio::test]
async fn llama_stream_identity() {
    let text = llama_stream_text().await;
    let frames: Vec<ChunkIdentity> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|payload| payload.starts_with('{'))
        .map(|payload| serde_json::from_str(payload).unwrap())
        .collect();
    assert_eq!(frames.len(), 3, "{text}");
    assert!(
        frames.iter().all(|frame| frame.id == frames[0].id),
        "{text}"
    );
    assert!(
        frames
            .iter()
            .all(|frame| frame.created == frames[0].created),
        "{text}"
    );
    assert_eq!(
        frames[0].choices[0].delta.role.as_deref(),
        Some("assistant"),
        "{text}"
    );
    assert!(
        frames
            .iter()
            .skip(1)
            .all(|frame| frame.choices[0].delta.role.is_none()),
        "{text}"
    );
    let content: String = frames
        .iter()
        .filter_map(|frame| frame.choices[0].delta.content.as_deref())
        .collect();
    assert_eq!(content, "hello world");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
}

#[rstest]
#[case::invalid("private-value", 500, "internal_server_error", "invalid stream JSON")]
#[case::provider(
    r#"{"error":{"message":"private-value","code":429}}"#,
    429,
    "throttling_error",
    "Bedrock stream failed"
)]
#[case::auth(
    r#"{"error":{"message":"private-value","code":401}}"#,
    401,
    r#""type":null"#,
    "Bedrock stream failed"
)]
#[tokio::test]
async fn stream_failure(
    #[case] data: &str,
    #[case] code: u16,
    #[case] kind: &str,
    #[case] message: &str,
) {
    let chunks =
        stream::iter([Ok(format!("data: {data}\n\ndata: [DONE]\n\n").into_bytes())]).boxed();
    let mut output = frames::reasoning(
        chunks,
        "test".to_owned(),
        DecoderClock {
            next_id: Uuid::nil,
            now: || 0,
        },
        true,
        "bedrock",
    );
    let failure = output.next().await.unwrap().unwrap_err();
    assert_eq!(failure.status, code);
    let text = serde_json::to_string(&failure.body).unwrap();
    // openai_error_payload: the status picks the type, param is null and the code is the status as text
    assert!(text.contains(&format!(r#""code":"{code}""#)), "{text}");
    assert!(
        text.contains(&format!(r#""message":"{message}""#)),
        "{text}"
    );
    assert!(text.contains(kind), "{text}");
    assert!(text.contains(r#""param":null"#), "{text}");
    assert!(!text.contains("private-value"), "{text}");
    assert!(!text.contains("[DONE]"), "{text}");
    assert!(output.next().await.is_none());
}

#[tokio::test]
async fn reasoning_tokens() {
    let body = r#"{"output":{"message":{"role":"assistant","content":[{"reasoningContent":{"reasoningText":{"text":"a long chain of reasoning","signature":"abc"}}},{"text":"answer"}]}},"stopReason":"end_turn","usage":{"inputTokens":3,"outputTokens":12,"totalTokens":15}}"#;
    let serving = serve(answer("200 OK", &[], body), Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.model = "converse/anthropic.claude-3-7-sonnet".to_owned();
    inputs.api_base = format!("http://{}", serving.address);
    let adapter = BedrockChat::Runtime;
    let prepared = prepare(&inputs, false);
    let (shared, runtime, _) = inputs.bedrock().unwrap();
    let count = shared
        .engine
        .encode("a long chain of reasoning")
        .unwrap()
        .len();
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    serving.finish().unwrap();
    let OperationResult::BedrockChat(BedrockChatResult::Complete(bytes)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing reply")
    };
    let text = String::from_utf8(bytes).unwrap();
    assert!(
        text.contains(&format!(r#""reasoning_tokens":{count}"#)),
        "{text}"
    );
}

#[rstest]
#[case::sse(
    "text/event-stream",
    "data: {\"event\":{\"contentBlockDelta\":{\"delta\":{\"text\":\"hello\"}}}}\n\ndata: {\"message\":{}}\n\n"
)]
#[case::json("application/json", r#"{"response":"hello"}"#)]
#[tokio::test]
async fn agent_sse(#[case] media: &str, #[case] body: &str) {
    let serving = serve(
        answer("200 OK", &[("content-type", media)], body),
        Duration::ZERO,
    )
    .unwrap();
    let mut inputs = deployment();
    // the Converse config's Ai21 fake-stream heuristic must not reach an AgentCore ARN that contains ai21
    inputs.model =
        "agentcore/arn:aws:bedrock-agentcore:us-east-1:123456789012:runtime/ai21-test".to_owned();
    inputs.api_base = format!("http://{}", serving.address);
    let prepared = with_params(&inputs, r#""qualifier":"live""#, BedrockChat::Runtime, true);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let adapter = BedrockChat::Runtime;
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    serving.finish().unwrap();
    let OperationResult::BedrockChat(BedrockChatResult::Stream(chunks)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing AgentCore stream")
    };
    let text = String::from_utf8(chunks.try_collect::<Vec<_>>().await.unwrap().concat()).unwrap();
    assert!(text.contains("hello"));
    assert!(text.contains("stop"));
}

// the imported OpenAI route is not runtime chat: B620's reasoning splitter must not touch its content
#[tokio::test]
async fn imported_openai_keeps_reasoning() {
    let body = r#"{"id":"chatcmpl-answer","model":"up","choices":[{"index":0,"message":{"role":"assistant","content":"<reasoning>why</reasoning>answer"}}]}"#;
    let serving = serve(answer("200 OK", &[], body), Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.model = "openai/test".to_owned();
    inputs.api_base = format!("http://{}", serving.address);
    inputs.api_key = Some(SecretString::from("trusted"));
    let prepared = prepare(&inputs, false);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let adapter = BedrockChat::Runtime;
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    serving.finish().unwrap();
    let OperationResult::BedrockChat(BedrockChatResult::Complete(bytes)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing reply")
    };
    let reply = String::from_utf8(bytes).unwrap();
    assert!(
        reply.contains("<reasoning>why</reasoning>answer"),
        "{reply}"
    );
    assert!(!reply.contains("reasoning_content"), "{reply}");
}

// the separate bedrock_mantle branch is OpenAI-like, so its SSE goes through the OpenAI handler as-is
#[tokio::test]
async fn direct_mantle_stream() {
    let body = concat!(
        "data: {\"id\":\"chatcmpl-x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"why\"},\"finish_reason\":null}]}\n\n",
        "data: [DONE]\n\n"
    );
    let serving = serve(
        answer("200 OK", &[("content-type", "text/event-stream")], body),
        Duration::ZERO,
    )
    .unwrap();
    let mut inputs = deployment();
    inputs.model = "google.gemma-4-31b".to_owned();
    // The path spells ai21 so the native Invoke URI heuristic cannot fake this non-native stream.
    inputs.api_base = format!("http://{}/ai21", serving.address);
    inputs.api_key = Some(SecretString::from("trusted"));
    let prepared = with_params(&inputs, r#""temperature":0.5"#, BedrockChat::Mantle, true);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let adapter = BedrockChat::Mantle;
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    serving.finish().unwrap();
    let OperationResult::BedrockChat(BedrockChatResult::Stream(chunks)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing stream")
    };
    let text = String::from_utf8(chunks.try_collect::<Vec<_>>().await.unwrap().concat()).unwrap();
    assert!(text.contains(r#""reasoning_content":"why""#), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
}

// A message_delta reports zero prompt-side usage, so the counts and cache counters its message_start reported survive the summary.
#[tokio::test]
async fn platform_stream_keeps_reported_cache_counters() {
    let body = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"role\":\"assistant\",\"model\":\"claude\",\"content\":[],\"usage\":{\"input_tokens\":10,\"output_tokens\":0,\"cache_creation_input_tokens\":5,\"cache_read_input_tokens\":3}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":0,\"output_tokens\":2,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0}}\n\n",
        "data: [DONE]\n\n"
    );
    let serving = serve(
        answer("200 OK", &[("content-type", "text/event-stream")], body),
        Duration::ZERO,
    )
    .unwrap();
    let mut inputs = deployment();
    inputs.model = "claude_platform/claude-sonnet-4-5".to_owned();
    inputs.api_base = format!("http://{}", serving.address);
    inputs.api_key = Some(SecretString::from("trusted"));
    let prepared = with_params(&inputs, r#""temperature":0.5"#, BedrockChat::Runtime, true);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let adapter = BedrockChat::Runtime;
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    serving.finish().unwrap();
    let OperationResult::BedrockChat(BedrockChatResult::Stream(chunks)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing stream")
    };
    let text = String::from_utf8(chunks.try_collect::<Vec<_>>().await.unwrap().concat()).unwrap();
    assert!(
        text.contains(r#""cache_creation_input_tokens":5"#),
        "{text}"
    );
    assert!(text.contains(r#""cache_read_input_tokens":3"#), "{text}");
    assert!(text.contains(r#""prompt_tokens":18"#), "{text}");
    assert!(text.contains(r#""completion_tokens":2"#), "{text}");
    assert!(text.contains(r#""total_tokens":20"#), "{text}");
}

// Converse maps response_format to json_mode, and the buffered converter turns the synthetic tool into content
#[tokio::test]
async fn converse_json_mode() {
    let body = r#"{"output":{"message":{"role":"assistant","content":[{"toolUse":{"toolUseId":"abc","name":"json_tool_call","input":{"properties":{"city":"Paris"}}}}]}},"stopReason":"tool_use","usage":{"inputTokens":3,"outputTokens":2,"totalTokens":5}}"#;
    let serving = serve(answer("200 OK", &[], body), Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.model = "converse/anthropic.claude-3-sonnet-20240229-v1:0".to_owned();
    inputs.api_base = format!("http://{}", serving.address);
    inputs.api_key = Some(SecretString::from("trusted"));
    let prepared = with_params(
        &inputs,
        r#""response_format":{"type":"json_object"}"#,
        BedrockChat::Runtime,
        false,
    );
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let adapter = BedrockChat::Runtime;
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    serving.finish().unwrap();
    let OperationResult::BedrockChat(BedrockChatResult::Complete(bytes)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing reply")
    };
    let reply = String::from_utf8(bytes).unwrap();
    assert!(!reply.contains("json_tool_call"), "{reply}");
    assert!(reply.contains("Paris"), "{reply}");
}

#[tokio::test]
async fn malformed_reply() {
    let serving = serve(answer("200 OK", &[], "private-value"), Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.api_base = format!("http://{}", serving.address);
    let adapter = BedrockChat::Runtime;
    let prepared = prepare(&inputs, false);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let result = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await;
    serving.finish().unwrap();
    let Err(OperationError::Decode { source, .. }) = result else {
        panic!("missing decoder error")
    };
    assert!(!format!("{source} {source:?}").contains("private-value"));
    let wrapped = io::Error::from(source);
    assert_eq!(
        format!("{:?}", wrapped.get_ref().unwrap()),
        "Invalid Bedrock data"
    );
}

#[tokio::test]
async fn invoke_json_mode() {
    let body = r#"{"type":"message","id":"msg_a","role":"assistant","model":"claude","content":[{"type":"tool_use","id":"tool1","name":"json_tool_call","input":{"city":"Paris"}}],"stop_reason":"tool_use","usage":{"input_tokens":2,"output_tokens":3}}"#;
    let serving = serve(answer("200 OK", &[], body), Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.model = "invoke/anthropic.claude-3-sonnet-20240229-v1:0".to_owned();
    inputs.api_base = format!("http://{}", serving.address);
    let adapter = BedrockChat::Runtime;
    let prepared = with_params(
        &inputs,
        r#""response_format":{"type":"json_schema","json_schema":{"name":"answer","schema":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}}"#,
        adapter,
        false,
    );
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    let request = serving.finish().unwrap();
    assert!(request.body.contains("json_tool_call"));
    assert!(!request.body.contains("json_mode"));
    let OperationResult::BedrockChat(BedrockChatResult::Complete(bytes)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing reply")
    };
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.contains("Paris"), "{text}");
    assert!(!text.contains("json_tool_call"), "{text}");
}

#[tokio::test]
async fn retained_usage() {
    let input = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"<reas\"}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
        "data: {\"id\":\"first\",\"choices\":[{\"delta\":{\"content\":\"oning>why</reasoning>answer\"}}]}\n\n"
    );
    let frames = frames::reasoning(
        stream::iter([Ok(input.as_bytes().to_vec())]).boxed(),
        "m".to_owned(),
        DecoderClock {
            next_id: Uuid::nil,
            now: || 0,
        },
        true,
        "bedrock",
    );
    let output = frames.try_collect::<Vec<_>>().await.unwrap();
    let text = String::from_utf8(output.concat()).unwrap();
    let events: Vec<_> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .collect();
    assert_eq!(events.len(), 5, "{text}");
    let held = events[0].as_bytes();
    assert!(Chunk::parse(held, "client", false).unwrap().is_none());
    let report = Chunk::parse(held, "client", true).unwrap().unwrap();
    let counts = report.usage.unwrap();
    assert_eq!((counts.prompt_tokens, counts.completion_tokens), (3, 2));
    assert!(events[1].contains("answer"));
    assert!(events[2].contains("stop"));
    let usage = events[3].as_bytes();
    assert!(Chunk::parse(usage, "client", false).unwrap().is_none());
    let chunk = Chunk::parse(usage, "client", true).unwrap().unwrap();
    assert_eq!(chunk.id, "first");
    assert_eq!(chunk.usage.unwrap().total_tokens, 5);
    assert_eq!(events[4], "[DONE]");
}

#[tokio::test]
async fn ai21_open_failure() {
    let serving = serve(
        answer("400 Bad Request", &[], "ThrottlingException private-value"),
        Duration::ZERO,
    )
    .unwrap();
    let mut inputs = deployment();
    inputs.model = "invoke/ai21.j2-mid-v1".to_owned();
    inputs.api_base = format!("http://{}", serving.address);
    let adapter = BedrockChat::Runtime;
    let prepared = prepare(&inputs, true);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let Err(OperationError::Provider { response }) = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
    else {
        panic!("missing service failure")
    };
    serving.finish().unwrap();
    assert_eq!(response.status, 429);
    let text = String::from_utf8(response.body).unwrap();
    assert!(text.contains("throttling_error"), "{text}");
    assert!(!text.contains("private-value"));
}
