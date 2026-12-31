#![cfg(test)]

use betterlite_anthropic::response::wire::{ChatMessage, Choice};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::vertex::VertexChatFailure;
use betterlite_provider::bedrock_dispatch::gateway::stream_failure::stream_error;
use futures_util::{StreamExt as _, stream};
use rstest::rstest;

use super::{
    AnthropicReply, AnthropicResult, BedrockChatResult, BodyStream, ChatFailure, HeaderMap,
    HttpError, Json, OperationResult, RegionalResult, SelfHostedResult, VertexAiResult,
    anthropic_body, provider_frames,
};

#[rstest]
#[case::absent(None, "null")]
#[case::text(Some("hello"), r#""hello""#)]
fn logged_anthropic_reply_keeps_content_without_unset_optional_fields(
    #[case] content: Option<&str>,
    #[case] expected: &str,
) {
    let message = ChatMessage {
        role: "assistant".to_owned(),
        content: content.map(str::to_owned),
        tool_calls: None,
        thinking_blocks: None,
        reasoning_content: None,
        provider_specific_fields: None,
    };
    let reply = AnthropicReply {
        id: "c".to_owned(),
        object: "chat.completion".to_owned(),
        created: 7,
        model: "claude".to_owned(),
        system_fingerprint: None,
        choices: vec![Choice {
            index: 0,
            message,
            finish_reason: Some("stop".to_owned()),
        }],
        usage: None,
    };
    let bytes = anthropic_body(&reply).unwrap();
    let body: JsonObject = serde_json::from_slice(&bytes).unwrap();
    let choices = format!(
        r#"[{{"index":0,"message":{{"role":"assistant","content":{expected}}},"finish_reason":"stop"}}]"#
    );
    assert_eq!(
        body["choices"],
        serde_json::from_str::<Json>(&choices).unwrap()
    );
    assert!(!body.contains_key("usage"));
    assert!(!body.contains_key("system_fingerprint"));
}

fn chunks() -> BodyStream {
    stream::iter([
        Ok(b"first".to_vec()),
        Err(HttpError::TooLarge { limit: 32 }),
    ])
    .boxed()
}

#[rstest]
#[case::anthropic(OperationResult::Anthropic(AnthropicResult::Stream(chunks())))]
#[case::regional(OperationResult::Regional(RegionalResult::Stream(chunks())))]
#[case::self_hosted(OperationResult::SelfHosted(SelfHostedResult::Stream(chunks())))]
#[tokio::test]
async fn provider_stream_preserves_the_frame_and_transport_error(#[case] result: OperationResult) {
    let mut frames = provider_frames(result).unwrap();
    assert_eq!(frames.next().await.unwrap().unwrap(), b"first".as_slice());
    assert!(matches!(
        frames.next().await,
        Some(Err(HttpError::TooLarge { limit: 32 }))
    ));
    assert!(frames.next().await.is_none());
}

#[tokio::test]
async fn vertex_failure_ends_the_stream_with_a_transport_error() {
    let source = stream::iter([Ok(b"delta".to_vec()), Err(VertexChatFailure::Timeout)]).boxed();
    let result = OperationResult::VertexAi(VertexAiResult::Stream(source));
    let mut frames = provider_frames(result).unwrap();
    assert_eq!(frames.next().await.unwrap().unwrap(), b"delta".as_slice());
    assert!(matches!(frames.next().await, Some(Err(HttpError::Timeout))));
    assert!(frames.next().await.is_none());
}

#[tokio::test]
async fn bedrock_failure_stays_an_error_frame() {
    let failure = stream_error("bedrock", "model", 500, "upstream error");
    let envelope = serde_json::to_string(&failure.body).unwrap();
    let source = stream::iter([Err(Box::new(failure))]).boxed();
    let result = OperationResult::BedrockChat(BedrockChatResult::Stream(source));
    let mut frames = provider_frames(result).unwrap();
    let bytes = frames.next().await.unwrap().unwrap();
    assert_eq!(bytes, format!("data: {envelope}\n\n").into_bytes());
    assert!(frames.next().await.is_none());
}

#[test]
fn buffered_reply_cannot_be_used_as_a_stream() {
    let result = OperationResult::VertexAi(VertexAiResult::Complete {
        body: Vec::new(),
        headers: HeaderMap::new(),
    });
    assert!(matches!(
        provider_frames(result),
        Err(ChatFailure::Mismatched)
    ));
}
