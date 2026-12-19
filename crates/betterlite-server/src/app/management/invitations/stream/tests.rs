#![cfg(test)]

use std::time::Duration;

use axum::http::HeaderMap;
use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_http::error::HttpError;
use futures_util::stream::{self, StreamExt as _};
use rstest::rstest;

use super::source;
use crate::stream_chunks::{ChunkKind, StreamItem};

fn answer(parts: Vec<Result<Vec<u8>, HttpError>>) -> ChatStreamAnswer {
    ChatStreamAnswer {
        body: stream::iter(parts).boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    }
}

#[rstest]
#[case::finished("\n\ndata: [DONE]\n\ndata: {}\n\n")]
#[case::unterminated("")]
#[tokio::test]
async fn split_events_emit_one_chunk_and_no_done_frame(#[case] tail: &str) {
    let input = answer(vec![
        Ok(b"data: {".to_vec()),
        Ok(format!("\"choices\":[]}}{tail}").into_bytes()),
    ]);
    let mut stream = source(input).items;
    let first = stream.next().await.unwrap().unwrap();
    assert!(
        matches!(first, StreamItem::Chunk(chunk) if chunk.kind == ChunkKind::ModelStream && chunk.body.contains_key("choices"))
    );
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn invalid_queue_streams_return_sanitized_errors() {
    let cases = [
        (
            Err(HttpError::Timeout),
            "the queued chat stream was interrupted",
        ),
        (
            Ok(vec![0_u8; 1_048_577]),
            "the queued chat event exceeded the byte limit",
        ),
        (
            Ok(b"data: secret\n\n".to_vec()),
            "invalid queued chat chunk",
        ),
    ];
    for (part, expected) in cases {
        let mut items = source(answer(vec![part])).items;
        let error = items.next().await.unwrap().unwrap_err();
        assert_eq!(error.message, expected);
        assert!(items.next().await.is_none());
    }
}
