#![cfg(test)]

use super::AppStream;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_mcp_events::event::{McpEventKind, StreamEvent};
use betterlite_core::api::responses_stream_driver::source::{
    PayloadSource as _, PrefetchedSource, SourceFailure,
};
use rstest::rstest;
use serde::Deserialize;

const ADDED: &str = r#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"id":"msg_a","type":"message","role":"assistant","status":"in_progress","content":[]}}"#;

#[derive(Deserialize)]
struct Sequence {
    sequence_number: i64,
}

#[tokio::test]
async fn discovery_and_upstream_share_sequence() {
    let created = r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_a","object":"response","created_at":1741476542,"status":"in_progress","model":"gpt-4o","output":[]}}"#;
    let delta = r#"{"type":"response.output_text.delta","sequence_number":2,"item_id":"msg_a","output_index":0,"content_index":0,"delta":"hi"}"#;
    let ahead = r#"{"type":"response.output_text.done","sequence_number":8,"item_id":"msg_a","output_index":0,"content_index":0,"text":"hi"}"#;
    let source = PrefetchedSource::new(
        [created, created, ADDED, delta, ahead, "[DONE]"]
            .into_iter()
            .map(|payload| Ok(payload.as_bytes().to_vec()))
            .collect(),
    );
    let mut stream = AppStream {
        opened: false,
        last_sequence: 0,
        events: vec![
            StreamEvent::new(McpEventKind::ListToolsInProgress, 1, 0),
            StreamEvent::new(McpEventKind::ListToolsCompleted, 2, 0),
            StreamEvent::new(McpEventKind::OutputItemDone, 1, 0),
        ]
        .into_iter(),
        source: Box::new(source),
    };
    let sequences = [
        next_sequence(&mut stream).await,
        next_sequence(&mut stream).await,
        next_sequence(&mut stream).await,
        next_sequence(&mut stream).await,
        next_sequence(&mut stream).await,
        next_sequence(&mut stream).await,
        next_sequence(&mut stream).await,
        next_sequence(&mut stream).await,
    ];
    assert_eq!(sequences, [0, 0, 1, 2, 3, 4, 5, 8]);
    assert_eq!(
        stream.next_payload().await.unwrap().unwrap().as_slice(),
        b"[DONE]"
    );
    assert!(stream.next_payload().await.is_none());
}

async fn next_sequence(stream: &mut AppStream) -> i64 {
    let payload = stream.next_payload().await.unwrap().unwrap();
    let sequence: Sequence = serde_json::from_slice(&payload).unwrap();
    sequence.sequence_number
}

#[rstest]
#[case::after_discovery(4_i64, (5_i64, 6_i64))]
#[case::without_prior_number(0_i64, (1_i64, 3_i64))]
#[tokio::test]
async fn provider_done_sequence(#[case] last_sequence: i64, #[case] expected: (i64, i64)) {
    let delta = r#"{"type":"response.output_text.delta","item_id":"msg_a","output_index":0,"content_index":0,"delta":"hi"}"#;
    let done = r#"{"type":"response.output_item.done","output_index":0,"item":{"id":"msg_a","type":"message","role":"assistant","status":"completed","content":[]}}"#;
    let completed = r#"{"type":"response.completed","sequence_number":3,"response":{"id":"resp_a","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o","output":[]}}"#;
    let source = PrefetchedSource::new(
        [delta, done, completed]
            .into_iter()
            .map(|payload| Ok(payload.as_bytes().to_vec()))
            .collect(),
    );
    let mut stream = AppStream {
        opened: true,
        last_sequence,
        events: Vec::new().into_iter(),
        source: Box::new(source),
    };
    assert_eq!(
        stream.next_payload().await.unwrap().unwrap(),
        delta.as_bytes()
    );
    assert_eq!(
        (
            next_sequence(&mut stream).await,
            next_sequence(&mut stream).await
        ),
        expected
    );
}

#[tokio::test]
async fn discovery_sequence_overflow_is_reported() {
    let source = PrefetchedSource::new(vec![Ok(ADDED.as_bytes().to_vec())]);
    let mut stream = AppStream {
        opened: false,
        last_sequence: i64::MAX,
        events: Vec::new().into_iter(),
        source: Box::new(source),
    };
    let error = stream.next_payload().await.unwrap().unwrap_err();
    assert!(matches!(error, SourceFailure::Decode(message) if message.contains("overflow")));
}

#[tokio::test]
async fn discovery_event_limit() {
    let mut payload = ADDED.as_bytes().to_vec();
    let limit = ApiLimits::default().max_event_bytes;
    payload.resize(limit, b' ');
    let mut oversized = payload.clone();
    oversized.push(b' ');
    let source = PrefetchedSource::new(vec![Ok(oversized.clone()), Ok(payload.clone())]);
    let mut stream = AppStream {
        opened: false,
        last_sequence: 0,
        events: Vec::new().into_iter(),
        source: Box::new(source),
    };
    assert_eq!(stream.next_payload().await.unwrap().unwrap(), oversized);
    assert!(!stream.opened);
    assert_eq!(stream.next_payload().await.unwrap().unwrap(), payload);
    assert!(stream.opened);
}
