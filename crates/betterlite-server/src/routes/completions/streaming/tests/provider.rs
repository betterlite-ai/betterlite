use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_core::message_utilities::response_streams::text_completion::TextCompletionStreamWrapper;
use betterlite_core::operation::text_stream::TextStreamResult;
use betterlite_http::error::{ProviderFailure, StreamReadError};
use betterlite_models::decisions::Json;
use betterlite_openai::stream::SseParser;
use futures_util::stream::{self, StreamExt as _};
use http::HeaderMap;
use rstest::rstest;

use super::{chat_setup, frames, rendered, text_field};
use crate::routes::completions::streaming::chunks::{ChatChunks, ChunkUsage, frames_answer};
use crate::server::error::STREAM_FAILURE_MESSAGE;

const FIRST: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"good\"},\"finish_reason\":null}]}\n\n";
const LAST: &str = "data: {\"id\":\"c2\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"bye\"},\"finish_reason\":\"stop\"}]}\n\n";
const PRIVATE: &str = "sk-private-provider-text";

// the client's text for one chat provider stream, read through ChatChunks and the text completion wrapper
async fn streamed(bytes: Vec<Result<Vec<u8>, StreamReadError>>) -> (StatusCode, String, String) {
    let chunks = ChatChunks {
        bytes: stream::iter(bytes).boxed(),
        parser: SseParser::default(),
        model: String::from("text-model"),
        usage: ChunkUsage::Chat(false),
    };
    let executor = Arc::new(chat_setup(SocketAddr::from(([127_u8, 0, 0, 1], 9_u16))));
    let answer = frames_answer(chunks, HeaderMap::new(), Duration::ZERO, executor);
    let wrapper = TextCompletionStreamWrapper {
        chunks: answer.body.map(|item| item.expect("a text chunk")),
        stream_options: None,
    };
    let result = TextStreamResult {
        body: wrapper.boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    };
    let response = rendered(result).await;
    let status = response.status();
    let content_type = response.headers()["content-type"]
        .to_str()
        .unwrap()
        .to_owned();
    let body = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    (
        status,
        content_type,
        String::from_utf8(body.to_vec()).unwrap(),
    )
}

fn first_text(chunk: &Json) -> Option<&str> {
    let Json::Object(fields) = chunk else {
        return None;
    };
    let Some(Json::List(choices)) = fields.get("choices") else {
        return None;
    };
    text_field(choices.first()?, "text")
}

// a failed read after the first text chunk and the same failure as an SSE event both end on one mapped error frame
#[rstest]
#[case::rate_limit(429, "429", "rate_limit_error", "model", "throttling_error")]
#[case::bad_request(
    400,
    r#""400""#,
    "invalid_request_error",
    "prompt",
    "invalid_request_error"
)]
#[tokio::test]
async fn completion_provider_failure(
    #[case] status: u16,
    #[case] code: &str,
    #[case] reported: &str,
    #[case] param: &str,
    #[case] expected: &str,
) {
    let message = format!("upstream refused {PRIVATE}");
    let failure = ProviderFailure {
        status,
        error_type: Some(reported.to_owned()),
        param: Some(param.to_owned()),
        message: message.clone(),
    };
    let typed = vec![
        Ok(FIRST.as_bytes().to_vec()),
        Err(StreamReadError::Provider(Box::new(failure))),
        Ok(LAST.as_bytes().to_vec()),
    ];
    let event = format!(
        r#"data: {{"error":{{"message":"{message}","type":"{reported}","param":"{param}","code":{code},"detail":"{PRIVATE}"}}}}"#
    );
    let framed = format!("{event}\n\n");
    let in_band =
        Vec::from([FIRST, framed.as_str(), LAST].map(|frame| Ok(frame.as_bytes().to_vec())));
    let error = format!(
        r#"{{"error":{{"message":"{STREAM_FAILURE_MESSAGE}","type":"{expected}","param":"{param}","code":"{status}"}}}}"#
    );
    let terminal: Json = serde_json::from_str(&error).unwrap();
    assert_terminal(streamed(typed).await, &terminal);
    assert_terminal(streamed(in_band).await, &terminal);
}

// the first text chunk, then the one mapped error frame and nothing after it
fn assert_terminal((answered, content_type, text): (StatusCode, String, String), terminal: &Json) {
    assert_eq!(answered, StatusCode::OK, "{text}");
    assert!(
        content_type.starts_with("text/event-stream"),
        "{content_type}"
    );
    let written: Vec<Json> = frames(&text)
        .into_iter()
        .map(|frame| serde_json::from_str(frame.strip_prefix("data: ").unwrap()).unwrap())
        .collect();
    assert_eq!(written.len(), 2, "{text}");
    assert_eq!(first_text(&written[0]), Some("good"), "{text}");
    assert_eq!(&written[1], terminal, "{text}");
    assert!(!text.contains("bye"), "{text}");
    assert!(!text.contains("[DONE]"), "{text}");
    assert!(!text.contains(PRIVATE), "{text}");
}
