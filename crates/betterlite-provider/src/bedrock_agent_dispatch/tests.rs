#![cfg(test)]
mod fixture;
mod limits;
use super::{BedrockAgentResult, DispatchError, Surface};
use crate::bedrock_dispatch::{BedrockChatResult, gateway::service_failure};
use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use betterlite_bedrock::{
    agentcore_response::error::AgentCoreResponseError,
    agentcore_stream::{AgentCoreStreamError, transport::PostRequest},
    invoke_agent::error::InvokeAgentRequestError,
    invoke_agent_reply::wire::ModelResponse,
    model_routes::{ParamMap, ParamValue},
};
use fixture::{authorization, inputs, send};
use futures_util::TryStreamExt as _;
use rstest::rstest;
use secrecy::SecretString;
use std::{error::Error, sync::Arc};
const ARN: &str = "agentcore/arn:aws:bedrock-agentcore:us-east-1:123456789012:runtime/test";
const CORE: &str = r#"{"messages":[{"role":"user","content":"hello"}],"runtimeSessionId":"session-12345678901234567890123456789","qualifier":"live"}"#;
const JSON: &str = r#"{"response":"answer"}"#;
const SSE: &str = "data: {\"event\":{\"contentBlockDelta\":{\"delta\":{\"text\":\"answer\"}}}}\ndata: {\"event\":{\"metadata\":{\"usage\":{\"inputTokens\":3,\"outputTokens\":4,\"totalTokens\":7}}}}\n";
const PLATFORM: &str = "claude_platform/claude-sonnet-4-5";
const CLAUDE: &str = r#"{"messages":[{"role":"user","content":"hello"}],"max_tokens":5,"context_management":{"edits":[]},"extra_headers":{"x-api-key":"caller","anthropic-version":"caller","anthropic-workspace-id":"wrong"}}"#;
const MESSAGE: &str = r#"{"type":"message","id":"msg_a","role":"assistant","model":"claude","content":[{"type":"text","text":"answer"}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":3}}"#;

#[rstest]
#[case::invoke_agent(invoke())]
#[case::agentcore_json(buffered())]
#[case::agentcore_stream(live())]
#[case::claude_platform_chat(platform(Surface::Chat))]
#[case::claude_platform_messages(platform(Surface::Messages))]
#[tokio::test]
async fn bedrock_agent_dispatch_cases<F>(#[case] exercise: F)
where
    F: Future<Output = ()>,
{
    exercise.await;
}

#[tokio::test]
async fn bedrock_agent_dispatch_unsupported_operation() {
    let (sent, result) = send(
        &inputs("converse/test"),
        CORE,
        Surface::Chat,
        "application/json",
        Vec::new(),
    )
    .await;
    assert!(sent.is_none());
    assert!(matches!(result, Err(DispatchError::Unsupported)));
    let (absent, native) = send(
        &inputs(ARN),
        CORE,
        Surface::Messages,
        "application/json",
        Vec::new(),
    )
    .await;
    assert!(absent.is_none());
    assert!(matches!(native, Err(DispatchError::Unsupported)));
}

fn answer(result: BedrockAgentResult) -> ModelResponse {
    let BedrockAgentResult::Chat(BedrockChatResult::Complete(bytes), _) = result else {
        panic!("expected a completion")
    };
    let reply: ModelResponse = serde_json::from_slice(&bytes).unwrap();
    let choice = reply.choices.first().unwrap();
    assert_eq!(choice.finish_reason, "stop");
    assert_eq!(choice.message.content.as_deref(), Some("answer"));
    reply
}

async fn invoke() {
    let source = r#"{"messages":[{"role":"user","content":"hello"}],"sessionID":"s1","extra_body":{"custom":"merged"}}"#;
    let settings = inputs("agent/ID/ALIAS");
    let media = "application/vnd.amazon.eventstream";
    let frames = hex::decode(include_str!("fixtures/trace.hex").trim()).unwrap();
    let (sent, result) = send(&settings, source, Surface::Chat, media, frames).await;
    let request = sent.unwrap();
    assert_eq!(
        request.url.as_str(),
        "https://bedrock-agent-runtime.us-east-1.amazonaws.com/agents/ID/agentAliases/ALIAS/sessions/s1/text"
    );
    assert!(authorization(&request).contains("/us-east-1/bedrock/aws4_request"));
    let body: ParamMap = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(
        body,
        serde_json::from_str::<ParamMap>(
            r#"{"enableTrace":true,"inputText":"hello","sessionID":"s1","custom":"merged"}"#
        )
        .unwrap()
    );
    let reply = answer(result.unwrap());
    assert_eq!(reply.model.as_deref(), Some("m1"));
    assert_eq!(reply.usage.unwrap().total_tokens, 3);
    let untraced = hex::decode(include_str!("fixtures/chunk.hex").trim()).unwrap();
    let (fake, streamed) = send(&settings, source, Surface::Stream, media, untraced).await;
    let upstream = fake.unwrap();
    assert!(!upstream.stream);
    assert_eq!(upstream.body, request.body);
    let BedrockAgentResult::Chat(BedrockChatResult::Stream(chunks), _) = streamed.unwrap() else {
        panic!("expected fake stream")
    };
    let text = String::from_utf8(chunks.try_collect::<Vec<_>>().await.unwrap().concat()).unwrap();
    assert!(text.contains("answer"));
    assert!(text.contains("agent/ID/ALIAS"));
    limits::throttled(&settings, source, Surface::Stream).await;
    invalid_agent(source, media).await;
}
async fn invalid_agent(source: &str, media: &'static str) {
    let (absent, error) = send(
        &inputs("agent/ID"),
        source,
        Surface::Chat,
        media,
        Vec::new(),
    )
    .await;
    assert!(absent.is_none());
    let Err(DispatchError::Operation(cause @ OperationError::Parameters { .. })) = error else {
        panic!("missing parameter error")
    };
    assert!(matches!(
        leaf(&cause),
        Some(InvokeAgentRequestError::InvalidModelFormat)
    ));
}

fn leaf<T>(error: &OperationError) -> Option<&T>
where
    T: Error + 'static,
{
    let mut next = error.source();
    while let Some(source) = next {
        if let Some(cause) = source.downcast_ref::<T>() {
            return Some(cause);
        }
        next = source.source();
    }
    None
}

async fn core(
    surface: Surface,
    media: &'static str,
    text: &str,
    jwt: bool,
) -> Result<BedrockAgentResult, DispatchError> {
    let mut settings = inputs(ARN);
    settings.api_key = jwt.then(|| SecretString::from("token"));
    let (sent, result) = send(&settings, CORE, surface, media, text.as_bytes().to_vec()).await;
    let request = sent.unwrap();
    assert_eq!(request.stream, surface == Surface::Stream);
    assert_eq!(
        request.url.as_str(),
        "https://bedrock-agentcore.us-east-1.amazonaws.com/runtimes/arn%3Aaws%3Abedrock-agentcore%3Aus-east-1%3A123456789012%3Aruntime%2Ftest/invocations?qualifier=live"
    );
    assert_eq!(
        request
            .headers
            .get("x-amzn-bedrock-agentcore-runtime-session-id")
            .unwrap(),
        "session-12345678901234567890123456789"
    );
    assert_eq!(
        request.headers.get("accept").unwrap(),
        "application/json, text/event-stream"
    );
    if jwt {
        assert_eq!(authorization(&request), "Bearer token");
    } else {
        assert!(authorization(&request).contains("/us-east-1/bedrock-agentcore/aws4_request"));
    }
    assert_eq!(
        serde_json::from_slice::<ParamMap>(&request.body).unwrap(),
        ParamMap::from([("prompt".to_owned(), ParamValue::Text("hello".to_owned()))])
    );
    result
}
async fn buffered() {
    let json = core(Surface::Chat, "application/json", JSON, true)
        .await
        .unwrap();
    assert_eq!(answer(json).model.as_deref(), Some(ARN));
    let sse = core(Surface::Chat, "text/event-stream", SSE, false)
        .await
        .unwrap();
    assert_eq!(answer(sse).usage.unwrap().total_tokens, 7);
    limits::throttled(&inputs(ARN), CORE, Surface::Chat).await;
    let error = core(Surface::Chat, "application/json", "{", true).await;
    let Err(DispatchError::Operation(cause @ OperationError::Decode { .. })) = error else {
        panic!("missing decode error")
    };
    assert!(matches!(
        leaf(&cause),
        Some(AgentCoreResponseError::Bedrock { status: 200, .. })
    ));
}

async fn chunks(result: BedrockAgentResult) -> Option<u64> {
    let BedrockAgentResult::AgentCore(mut iterator) = result else {
        panic!("expected AgentCore stream")
    };
    let first = iterator.next_chunk().await.unwrap().unwrap();
    let last = iterator.next_chunk().await.unwrap().unwrap();
    assert_eq!(
        first.choices.first().unwrap().delta.content.as_deref(),
        Some("answer")
    );
    assert_eq!(
        last.choices.first().unwrap().finish_reason.as_deref(),
        Some("stop")
    );
    assert!(iterator.next_chunk().await.unwrap().is_none());
    last.usage.map(|usage| usage.total_tokens)
}
async fn live() {
    let json = core(Surface::Stream, "application/json", JSON, false)
        .await
        .unwrap();
    assert_eq!(chunks(json).await, None);
    let sse = core(Surface::Stream, "text/event-stream", SSE, true)
        .await
        .unwrap();
    assert_eq!(chunks(sse).await, Some(7));
    let error = core(Surface::Stream, "application/json", "{", true).await;
    assert!(matches!(
        error,
        Err(DispatchError::Stream(AgentCoreStreamError::Provider {
            status: 200,
            ..
        }))
    ));
}

fn assert_platform_request(request: &PostRequest) {
    assert_eq!(
        request.url.as_str(),
        "https://aws-external-anthropic.us-east-1.api.aws/v1/messages"
    );
    assert_eq!(
        request.headers.get("anthropic-workspace-id").unwrap(),
        "workspace"
    );
    assert!(!request.headers.contains_key("authorization"));
    let body: ParamMap = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(
        body.get("model"),
        Some(&ParamValue::Text("claude-sonnet-4-5".to_owned()))
    );
    assert!(!body.contains_key("context_management"));
}

async fn platform(surface: Surface) {
    let mut settings = inputs(PLATFORM);
    settings.api_key = Some(SecretString::from("resolved"));
    let bytes = MESSAGE.as_bytes().to_vec();
    let (sent, result) = send(&settings, CLAUDE, surface, "application/json", bytes).await;
    let request = sent.unwrap();
    assert_platform_request(&request);
    let key = request.headers.get("x-api-key").unwrap();
    let version = request.headers.get("anthropic-version").unwrap();
    if surface == Surface::Messages {
        assert_eq!(key, "caller");
        assert_eq!(version, "caller");
        let BedrockAgentResult::Messages(raw, warnings) = result.unwrap() else {
            panic!("expected native message")
        };
        assert_eq!(warnings.len(), 1);
        assert_eq!(raw.body, MESSAGE.as_bytes());
    } else {
        assert_eq!(key, "resolved");
        assert_eq!(version, "2023-06-01");
        assert_eq!(answer(result.unwrap()).usage.unwrap().total_tokens, 5);
    }
    limits::throttled(&settings, CLAUDE, surface).await;
    limits::null_override(surface).await;
    missing_workspace(settings, surface).await;
}
async fn missing_workspace(mut settings: Deployment, surface: Surface) {
    let shared = Arc::get_mut(settings.anthropic.as_mut().unwrap()).unwrap();
    shared
        .bedrock
        .as_mut()
        .unwrap()
        .platform
        .environment
        .anthropic_aws_workspace_id = None;
    let (absent, error) = send(&settings, CLAUDE, surface, "application/json", Vec::new()).await;
    assert!(absent.is_none());
    let Err(DispatchError::Operation(cause)) = error else {
        panic!("expected missing workspace")
    };
    assert_eq!(service_failure(&cause).unwrap().response().status, 401);
}
