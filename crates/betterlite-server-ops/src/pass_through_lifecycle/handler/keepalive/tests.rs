#![cfg(test)]

use std::time::Duration;

use betterlite_http::error::HttpError;
use futures_util::StreamExt as _;
use http::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use rstest::rstest;
use tokio::time::sleep;

use super::CommentPingKeepalive;
use crate::pass_through_lifecycle::handler::ports::{SseByteStream, SseKeepalive as _};

const PING: &[u8] = b": ping\n\n";
const EVENT_STREAM: &str = "text/event-stream";
const ONE_SECOND: Option<f64> = Some(1.0_f64);

// each chunk arrives that many milliseconds after the one before, on the paused clock
fn upstream(chunks: Vec<(u64, &'static str)>) -> SseByteStream {
    async_stream::stream! {
        for (delay_ms, chunk) in chunks {
            sleep(Duration::from_millis(delay_ms)).await;
            yield Ok(chunk.as_bytes().to_vec());
        }
    }
    .boxed()
}

fn headers(content_type: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers
}

async fn relayed(
    chunks: Vec<(u64, &'static str)>,
    interval: Option<f64>,
    content_type: &'static str,
) -> Vec<Vec<u8>> {
    CommentPingKeepalive
        .wrap(upstream(chunks), interval, &headers(content_type))
        .map(Result::unwrap)
        .collect()
        .await
}

#[tokio::test(start_paused = true)]
async fn a_stall_before_the_first_chunk_gets_a_comment_ping() {
    let chunks = relayed(vec![(1500, "data: a\n\n")], ONE_SECOND, EVENT_STREAM).await;
    assert_eq!(chunks, vec![PING.to_vec(), b"data: a\n\n".to_vec()]);
}

#[tokio::test(start_paused = true)]
async fn a_stall_inside_a_frame_gets_no_ping_until_the_frame_ends() {
    let upstream_chunks = vec![(0, "data: {"), (2500, "}\n\n"), (1500, "data: b\n\n")];
    let chunks = relayed(upstream_chunks, ONE_SECOND, EVENT_STREAM).await;
    let expected = vec![
        b"data: {".to_vec(),
        b"}\n\n".to_vec(),
        PING.to_vec(),
        b"data: b\n\n".to_vec(),
    ];
    assert_eq!(chunks, expected);
}

#[tokio::test(start_paused = true)]
async fn a_delimiter_split_across_two_reads_still_marks_a_frame_boundary() {
    let upstream_chunks = vec![(0, "data: a\r\n"), (0, "\r\n"), (1500, "data: b\n\n")];
    let chunks = relayed(upstream_chunks, ONE_SECOND, EVENT_STREAM).await;
    let expected = vec![
        b"data: a\r\n".to_vec(),
        b"\r\n".to_vec(),
        PING.to_vec(),
        b"data: b\n\n".to_vec(),
    ];
    assert_eq!(chunks, expected);
}

#[rstest]
#[case::json("application/json", false)]
#[case::aws_event_stream("application/vnd.amazon.eventstream", false)]
#[case::plain_event_stream("text/event-stream", true)]
#[case::mixed_case_with_parameters("Text/Event-Stream ; charset=utf-8", true)]
#[tokio::test(start_paused = true)]
async fn only_a_stream_the_upstream_declares_as_sse_gets_pings(
    #[case] content_type: &'static str,
    #[case] pinged: bool,
) {
    let chunks = relayed(vec![(1500, "data: a\n\n")], ONE_SECOND, content_type).await;
    assert_eq!(chunks.first().map(Vec::as_slice) == Some(PING), pinged);
    assert_eq!(
        chunks.last().map(Vec::as_slice),
        Some(b"data: a\n\n".as_slice())
    );
}

#[rstest]
#[case::unset(None)]
#[case::zero(Some(0.0_f64))]
#[case::negative(Some(-1.0_f64))]
#[case::not_a_number(Some(f64::NAN))]
#[case::infinite(Some(f64::INFINITY))]
#[tokio::test(start_paused = true)]
async fn no_usable_interval_leaves_the_stream_as_it_is(#[case] interval: Option<f64>) {
    let chunks = relayed(vec![(1500, "data: a\n\n")], interval, EVENT_STREAM).await;
    assert_eq!(chunks, vec![b"data: a\n\n".to_vec()]);
}

#[tokio::test(start_paused = true)]
async fn an_upstream_error_ends_the_relay() {
    let failing: SseByteStream = async_stream::stream! {
        yield Ok(b"data: a\n\n".to_vec());
        yield Err(HttpError::Required { field_name: "upstream".to_owned() });
        yield Ok(b"data: b\n\n".to_vec());
    }
    .boxed();
    let items: Vec<Result<Vec<u8>, HttpError>> = CommentPingKeepalive
        .wrap(failing, ONE_SECOND, &headers(EVENT_STREAM))
        .collect()
        .await;
    assert_eq!(items.len(), 2);
    assert!(matches!(items.first(), Some(Ok(chunk)) if chunk == b"data: a\n\n"));
    assert!(matches!(
        items.get(1),
        Some(Err(HttpError::Required { .. }))
    ));
}
