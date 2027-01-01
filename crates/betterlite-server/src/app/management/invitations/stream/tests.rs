#![cfg(test)]

use std::time::Duration;

use axum::http::HeaderMap;
use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_http::error::{HttpError, StreamReadError};
use futures_util::stream::{self, StreamExt as _};
use rstest::rstest;

use super::source;
use crate::stream_chunks::{ChunkKind, StreamItem};

fn answer(parts: Vec<Result<Vec<u8>, HttpError>>) -> ChatStreamAnswer {
    ChatStreamAnswer {
        body: stream::iter(
            parts
                .into_iter()
                .map(|part| part.map_err(StreamReadError::from)),
        )
        .boxed(),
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

#[rstest]
#[case::timeout(Err(HttpError::Timeout), "the queued chat stream was interrupted")]
#[case::oversized(Ok(vec![0_u8; 0x0010_0001]), "the queued chat event exceeded the byte limit")]
#[case::malformed(Ok(b"data: secret\n\n".to_vec()), "invalid queued chat chunk")]
#[tokio::test]
async fn invalid_queue_streams_return_sanitized_errors(
    #[case] part: Result<Vec<u8>, HttpError>,
    #[case] expected: &str,
) {
    let mut items = source(answer(vec![part])).items;
    let error = items.next().await.unwrap().unwrap_err();
    assert_eq!(error.message, expected);
    assert!(items.next().await.is_none());
}
