#![cfg(test)]

use std::sync::Arc;

use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_http::error::HttpError;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_openai::chat::ChatRequest;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use futures_util::StreamExt as _;
use rstest::rstest;
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio_util::task::TaskTracker;

use super::{CATALOG, hf_service, hidden_fields};
use crate::app::inference::chat_stream::snapshot::ChunkLog;
use crate::app::inference::chat_stream::tests::{
    DONE, FIRST, LAST, USAGE, WITH_USAGE, booted, config, item_source, sse,
};
use crate::cost_service::deployment::{registration_key, tool_settings};
use crate::routes::chat::streaming::items::priced_items;
use crate::sse_data_generator::types::StreamSnapshot as _;
use crate::stream_chunks::StreamItem;

#[test]
fn deployment_tool_settings() {
    let params = hidden_fields(r#"{"tools":[{"type":"web_search"},{"type":"file_search"}]}"#);
    let expected = hidden_fields(
        r#"{"web_search_options":{"type":"web_search"},"file_search":{"type":"file_search"}}"#,
    );
    assert_eq!(tool_settings(&params), expected);
}

#[test]
fn prefixed_registration_key() {
    let (service, _log) = hf_service(1);
    let map = ModelCostMap::parse(CATALOG.as_bytes()).unwrap();
    let key = registration_key(&service.lookup, &map, "openai/gpt-4o");
    assert_eq!(key, "gpt-4o");
}

#[derive(Deserialize)]
struct Report {
    usage: Usage,
}

const RATES: &str = "      input_cost_per_token: 1\n      output_cost_per_token: 2\n";

async fn relay(
    upstream: Vec<Result<Vec<u8>, HttpError>>,
    include: bool,
) -> (Vec<Option<String>>, Usage) {
    let (_app, state) = booted(&config("127.0.0.1:1", RATES)).await;
    let log = ChunkLog::default();
    let mut source = item_source(&state, upstream, &log, &TaskTracker::new());
    source.include_usage = include;
    let deployment = state.executor.deployments.first().unwrap();
    let request = ChatRequest::parse(WITH_USAGE.as_bytes()).unwrap();
    let mut items = priced_items(source, deployment, Arc::clone(&state), &request, Some(0));
    let mut ids = Vec::new();
    let mut emitted = None;
    while let Some(item) = items.next().await {
        match item {
            Ok(StreamItem::Chunk(chunk)) => {
                let frame: Frame = transcode(&chunk.body).unwrap();
                ids.push(Some(frame.id));
                if frame.usage.is_some() {
                    assert!(emitted.is_none());
                    emitted = frame.usage;
                }
            }
            Ok(StreamItem::Bytes(_) | StreamItem::Text(_)) => panic!("expected a model chunk"),
            Err(failure) => {
                assert_eq!(failure.status_code, Some(500));
                ids.push(None);
            }
        }
    }
    let stored = log.collected();
    let report: Report = transcode(stored.chunks.last().unwrap()).unwrap();
    assert_eq!(emitted, include.then(|| report.usage.clone()));
    (ids, report.usage)
}

#[derive(Deserialize)]
struct Frame {
    id: String,
    usage: Option<Usage>,
}

#[tokio::test]
async fn partial_usage_on_error() {
    let mut upstream = sse(&[FIRST, USAGE]);
    upstream.push(Err(HttpError::Timeout));
    let (ids, usage) = relay(upstream, false).await;
    assert_eq!(ids, [Some("c1".to_owned()), None]);
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (2, 3));
    assert_eq!(usage.cost, Some(Decimal::from(8_i32)));
}

#[tokio::test]
async fn empty_usage_delta() {
    let empty = USAGE.replace("[]", r#"[{"index":0,"delta":{},"finish_reason":null}]"#);
    let (ids, usage) = relay(sse(&[FIRST, LAST, &empty, DONE]), true).await;
    assert_eq!(ids, ["c1", "c2", "c3"].map(|id| Some(id.to_owned())));
    assert_eq!(usage.cost, Some(Decimal::from(8_i32)));
}

#[rstest]
#[case::exact_limit(0, true)]
#[case::over_limit(1, false)]
#[tokio::test]
async fn bounded_usage_events(#[case] extra: usize, #[case] finished: bool) {
    let (_app, state) = booted(&config("127.0.0.1:1", RATES)).await;
    let limit = state.executor.client.limits.body_bytes;
    let event = USAGE.strip_prefix("data: ").unwrap().trim_end();
    let mut frames = Vec::new();
    let mut remaining = limit.checked_add(extra).unwrap();
    // Individually valid usage events are smaller than the SSE parser's buffer.
    while remaining > 0 {
        let size = if remaining < 0x0002_0000 {
            remaining
        } else {
            0x0001_0000
        };
        let width = size.checked_sub(event.len()).unwrap();
        let data = "x".repeat(width);
        let frame = event.replace("c3", &format!("c3{data}"));
        frames.push(Ok(format!("data: {frame}\n\n").into_bytes()));
        remaining = remaining.checked_sub(size).unwrap();
    }
    frames.extend(sse(&[DONE]));
    let (ids, usage) = relay(frames, finished).await;
    assert_eq!(ids.len(), 1);
    assert_eq!(ids.first().unwrap().is_some(), finished);
    assert_eq!(usage.cost, Some(Decimal::from(8_i32)));
}
