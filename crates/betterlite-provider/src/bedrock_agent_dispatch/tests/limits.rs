#![cfg(test)]
use super::super::{BedrockAgentResult, DispatchError, Surface, Transport, buffered, dispatch};
use super::{
    CLAUDE, PLATFORM,
    fixture::{Fixture, inputs},
};
use crate::bedrock_dispatch::BedrockChatResult;
use crate::operation::{ChatOperation, OperationError};
use betterlite_bedrock::agentcore_stream::transport::StreamHead;
use betterlite_http::error::HttpError;
use betterlite_models::controls::control_options::ControlOptions;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use http::HeaderMap;
use rstest::rstest;
use std::sync::{Arc, Mutex};

#[rstest]
#[case::exact_limit(3)]
#[case::over_limit(2)]
#[tokio::test]
async fn response_limit(#[case] limit: usize) {
    let head = StreamHead {
        status: 200,
        headers: HeaderMap::new(),
        chunks: stream::iter([Ok(vec![1, 2]), Ok(vec![3])]).boxed(),
    };
    let result = buffered(head, limit).await;
    if limit == 3 {
        assert_eq!(result.unwrap().body, [1, 2, 3]);
    } else {
        assert!(matches!(result, Err(HttpError::TooLarge { limit: 2 })));
    }
}

#[rstest]
#[case::stream(399)]
#[case::error(400)]
#[tokio::test]
async fn platform_stream(#[case] status: u16) {
    let settings = inputs(PLATFORM);
    let chat = ChatOperation {
        model: settings.model.clone(),
        request: serde_json::from_str(CLAUDE).unwrap(),
        control: ControlOptions::default(),
    };
    let events = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_a\",\"role\":\"assistant\",\"model\":\"claude\",\"content\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"live\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
        "data: [DONE]\n\n"
    );
    let fixture = Arc::new(Fixture {
        status,
        sent: Mutex::new(None),
        media: "text/event-stream",
        bytes: events.as_bytes().to_vec(),
    });
    let handler = Arc::clone(&fixture);
    let transport = Transport {
        handler,
        logger: fixture.as_ref(),
    };
    let result = dispatch(chat, Surface::Stream, &settings, transport).await;
    let sent = fixture.sent.lock().unwrap().take().unwrap();
    assert!(sent.stream);
    if status == 400 {
        assert!(
            matches!(result, Err(DispatchError::Operation(OperationError::Provider { response })) if response.status == 400)
        );
    } else {
        let BedrockAgentResult::Chat(BedrockChatResult::Stream(frames), warnings) = result.unwrap()
        else {
            panic!("expected a stream")
        };
        let text =
            String::from_utf8(frames.try_collect::<Vec<_>>().await.unwrap().concat()).unwrap();
        assert!(text.contains("live"));
        assert_eq!(warnings.len(), 1);
    }
}
