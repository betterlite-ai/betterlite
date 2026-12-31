#![cfg(test)]

use std::time::Duration;

use axum::http::HeaderMap;
use betterlite_core::operation::chat::ChatStreamAnswer;
use betterlite_models::decisions::Json;
use betterlite_router_ports::completion_ports::stream_codec::{Live, stream_items};
use futures_util::{StreamExt as _, stream};
use opentelemetry::{Context, context::FutureExt as _};
use rstest::rstest;

use super::capture;

fn answer(pieces: &[&str]) -> ChatStreamAnswer {
    let chunks: Vec<_> = pieces
        .iter()
        .map(|text| Ok(text.as_bytes().to_vec()))
        .collect();
    ChatStreamAnswer {
        body: stream::iter(chunks).boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    }
}

#[rstest]
#[case::exact(12_usize, true)]
#[case::one_short(11_usize, false)]
#[tokio::test]
async fn live_reader_enforces_the_attempt_limit_across_reads(
    #[case] limit: usize,
    #[case] accepted: bool,
) {
    let context = Context::current_with_value(Live::default());
    let mut metadata = async { capture(answer(&["data: ", "true\n\n"]), limit) }
        .with_context(context.clone())
        .await;
    assert!(metadata.body.next().await.is_none());
    let mut chunks = stream_items(Json::List(Vec::new()), &context);
    let read = chunks.next().await.unwrap();
    if accepted {
        assert_eq!(read.unwrap(), Json::Bool(true));
    } else {
        assert!(read.is_err());
    }
    assert!(chunks.next().await.is_none());
}

#[rstest]
#[case::done("data: false\n\ndata: [DONE]\n\ndata: true\n\n")]
#[case::eof("data: false")]
#[tokio::test]
async fn live_reader_stops_on_done_or_an_unterminated_final_event(#[case] data: &str) {
    let context = Context::current_with_value(Live::default());
    let _metadata = async { capture(answer(&[data]), data.len()) }
        .with_context(context.clone())
        .await;
    let mut chunks = stream_items(Json::Null, &context);
    assert_eq!(chunks.next().await.unwrap().unwrap(), Json::Bool(false));
    assert!(chunks.next().await.is_none());
    let mut buffered = stream_items(Json::Bool(true), &context);
    assert_eq!(buffered.next().await.unwrap().unwrap(), Json::Bool(true));
}

#[tokio::test]
async fn bare_upstream_is_left_for_its_normal_consumer() {
    let mut upstream = capture(answer(&["data: true\n\n"]), 12);
    assert_eq!(
        upstream.body.next().await.unwrap().unwrap(),
        b"data: true\n\n"
    );
    assert!(upstream.body.next().await.is_none());
}
