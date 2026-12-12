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
use betterlite_bedrock::invoke_events::DecoderClock;
use betterlite_http_fixture::{reply::reply as answer, server::serve};
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use rstest::rstest;
use secrecy::SecretString;
use std::{io, sync::Arc, time::Duration};
use uuid::Uuid;

#[rstest]
#[case::converse("converse/test",r#"{"output":{"message":{"role":"assistant","content":[{"text":"answer"}]}},"stopReason":"end_turn","serviceTier":{"type":"priority"},"usage":{"inputTokens":3,"outputTokens":2,"totalTokens":5}}"#,"priority")]
#[case::runtime("chat_completions/test",r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"<reasoning>why</reasoning>answer"}}]}"#,"why")]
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
    let shared = Arc::get_mut(inputs.anthropic.as_mut().unwrap()).unwrap();
    shared
        .bedrock
        .as_mut()
        .unwrap()
        .endpoints
        .aws_bedrock_runtime_endpoint = Some(inputs.api_base.clone());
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
        DecoderClock {
            next_id: Uuid::nil,
            now: || 0,
        },
    )
    .try_collect::<Vec<_>>()
    .await
    .unwrap();
    let text = String::from_utf8(output.concat()).unwrap();
    assert!(text.contains(r#""reasoning_content":"why""#));
    assert!(text.contains(r#""content":"answer""#));
    assert!(text.ends_with("data: [DONE]\n\n"));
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
    let prepared = with_params(&inputs, fields, adapter);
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

#[tokio::test]
async fn provider_status() {
    let body = r#"{"error":{"message":"bad request","code":"invalid"}}"#;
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
    assert_eq!(response.body, body.as_bytes());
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
    assert!(text.ends_with("data: [DONE]\n\n"));
}

#[rstest]
#[case::invalid("private-value", "502")]
#[case::provider(r#"{"error":{"message":"private-value","code":429}}"#, "429")]
#[tokio::test]
async fn stream_failure(#[case] data: &str, #[case] code: &str) {
    let chunks = stream::iter([Ok(format!("data: {data}\n\n").into_bytes())]).boxed();
    let mut output = frames::reasoning(
        chunks,
        DecoderClock {
            next_id: Uuid::nil,
            now: || 0,
        },
    );
    let text = String::from_utf8(output.next().await.unwrap().unwrap()).unwrap();
    assert!(text.contains(code), "{text}");
    assert!(!text.contains("private-value"));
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
    inputs.model =
        "agentcore/arn:aws:bedrock-agentcore:us-east-1:123456789012:runtime/test".to_owned();
    let shared = Arc::get_mut(inputs.anthropic.as_mut().unwrap()).unwrap();
    shared
        .bedrock
        .as_mut()
        .unwrap()
        .endpoints
        .aws_bedrock_runtime_endpoint = Some(format!("http://{}", serving.address));
    let prepared = prepare(&inputs, true);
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
