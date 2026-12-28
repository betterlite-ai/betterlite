#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::prepare::ResponseView;
use betterlite_core::routes::CallType;
use betterlite_http::error::HttpError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::Provider;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use futures_util::StreamExt as _;
use rstest::rstest;
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio_util::task::TaskTracker;

use super::{CATALOG, hf_service, hidden_fields};
use crate::api::responses_routes::processing::{CostInputs, cost_request, registration_key};
use crate::app::inference::chat_stream::assembly::priced_items;
use crate::app::inference::chat_stream::snapshot::ChunkLog;
use crate::app::inference::chat_stream::tests::{
    DONE, FIRST, LAST, USAGE, WITH_USAGE, assert_invalid_content, billed_stream, booted, config,
    item_source, sse,
};
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, posted};
use crate::routes::chat::dispatch_request;
use crate::sse_data_generator::types::StreamSnapshot as _;
use crate::stream_chunks::StreamItem;

#[tokio::test]
async fn deployment_tool_settings() {
    let params = hidden_fields(r#"{"tools":[{"type":"web_search"},{"type":"file_search"}]}"#);
    let expected = hidden_fields(
        r#"{"web_search_options":{"type":"web_search"},"file_search":{"type":"file_search"}}"#,
    );
    let (_app, state) = booted(&config("127.0.0.1:1", RATES)).await;
    let deployment = state.executor.deployments.first().unwrap();
    let inputs = CostInputs::new(params, Json::Null, ResponseView::Other);
    let empty = JsonObject::new();
    let bill = cost_request(deployment, &empty, &inputs, &empty, CallType::Acompletion);
    assert_eq!(bill.standard_built_in_tools_params, &expected);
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

#[rstest]
#[case::messages("anthropic", true, Some(true))]
#[case::hosted("groq", true, Some(true))]
#[case::cohere("cohere_chat", true, Some(true))]
#[case::regional("gigachat", true, Some(true))]
#[case::native("ollama", true, Some(true))]
#[case::relay("oobabooga", true, Some(true))]
#[case::raw("hosted_vllm", true, Some(false))]
#[case::buffered("anthropic", false, Some(false))]
#[tokio::test]
async fn adapter_options(#[case] slug: &str, #[case] stream: bool, #[case] expected: Option<bool>) {
    let (_app, state) = booted(&config("127.0.0.1:1", RATES)).await;
    let mut deployment = state.executor.deployments.first().unwrap().clone();
    deployment.provider = Provider::Unsupported {
        model: format!("{slug}/model"),
    };
    let body = WITH_USAGE.replace("true}", "false}");
    let mut request = ChatRequest::parse(body.as_bytes()).unwrap();
    request.stream = stream;
    let dispatched = dispatch_request(&request, &deployment);
    assert_eq!(dispatched.stream_options.unwrap().include_usage, expected);
    assert_eq!(request.stream_options.unwrap().include_usage, Some(false));
}

#[tokio::test]
async fn hidden_anthropic_usage() {
    let events = [
        r#"{"type":"message_start","message":{"id":"msg_a","role":"assistant","model":"claude-3-haiku-20240307","usage":{"input_tokens":120,"output_tokens":1}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":17}}"#,
        r#"{"type":"message_stop"}"#,
    ];
    let frames = events.map(|event| format!("data: {event}\n\n")).concat();
    let fixture = reply("200 OK", &[("content-type", "text/event-stream")], &frames);
    let upstream = serve(fixture, Duration::ZERO).unwrap();
    let yaml = config(&upstream.address.to_string(), RATES)
        .replace("openai/gpt-4o-mini", "anthropic/claude-3-haiku-20240307")
        .replace("/v1\n", "\n");
    let (app, state) = booted(&yaml).await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let request = posted(
        "/v1/chat/completions",
        &WITH_USAGE.replace("include_usage\":true", "include_usage\":false"),
    );
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(exchange.body.contains("hello"));
    assert!(!exchange.body.contains("prompt_tokens"));
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    let report: Report = transcode(&logged.first().unwrap().response).unwrap();
    assert_eq!(report.usage.prompt_tokens, 120);
    assert_eq!(report.usage.completion_tokens, 17);
    assert_eq!(report.usage.cost, Some(Decimal::from(154_i32)));
}

#[rstest]
#[case::configured("      aws_region_name: us-gov-west-1\n", "example.com", 1248)]
#[case::endpoint("", "bedrock-mantle.us-gov-west-1.api.aws", 1248)]
#[case::default("", "example.com", 1040)]
#[tokio::test]
async fn mantle_catalog_rate(#[case] region: &str, #[case] host: &str, #[case] nanos: i64) {
    let yaml = config(host, region)
        .replace("http:", "https:")
        .replace("openai/gpt-4o-mini", "bedrock_mantle/openai.gpt-oss-20b");
    let (_app, state) = booted(&yaml).await;
    let usage = billed_stream(&state, 0, &HeaderMap::new(), WITH_USAGE).await;
    assert_eq!(usage.cost, Some(Decimal::new(nanos, 9)));
}

#[tokio::test]
async fn mantle_request_region() {
    let yaml = config("example.com", "      aws_region_name: us-gov-west-1\n")
        .replace("http:", "https:")
        .replace("openai/gpt-4o-mini", "bedrock_mantle/openai.gpt-oss-20b");
    let (_app, state) = booted(&yaml).await;
    let request = WITH_USAGE.replace(
        r#""stream":true"#,
        r#""stream":true,"aws_region_name":"us-east-1""#,
    );
    let usage = billed_stream(&state, 0, &HeaderMap::new(), &request).await;
    assert_eq!(usage.cost, Some(Decimal::new(1040, 9)));
}

#[rstest]
#[case::regional("us-central1", 33)]
#[case::global("global", 30)]
#[tokio::test]
async fn vertex_endpoint_cost(#[case] location: &str, #[case] micros: i64) {
    let options = format!("      vertex_location: {location}\n");
    let yaml = config("example.com", &options)
        .replace("http:", "https:")
        .replace("openai/gpt-4o-mini", "vertex_ai/gemini-3.5-flash");
    let (_app, state) = booted(&yaml).await;
    let usage = billed_stream(&state, 0, &HeaderMap::new(), WITH_USAGE).await;
    assert_eq!(usage.cost, Some(Decimal::new(micros, 6)));
}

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
    let counter = Arc::clone(&state.chat_calls().unwrap().counter);
    let selected = Some((0, counter));
    let (mut items, _billing) =
        priced_items(source, deployment, Arc::clone(&state), &request, selected);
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
async fn model_aware_tokens() {
    let first = FIRST
        .replace("good", "\u{4f60}\u{597d}")
        .replace("gpt-4o-mini", "gpt-4o");
    let (_, usage) = relay(sse(&[&first, DONE]), true).await;
    assert_eq!(usage.completion_tokens, 1);
    let expected = Decimal::from(usage.prompt_tokens).checked_add(Decimal::from(2_i32));
    assert_eq!(usage.cost, expected);
}

#[tokio::test]
async fn empty_usage_delta() {
    let empty = USAGE.replace("[]", r#"[{"index":0,"delta":{},"finish_reason":null}]"#);
    let (ids, usage) = relay(sse(&[FIRST, LAST, &empty, DONE]), true).await;
    assert_eq!(ids, ["c1", "c2", "c3"].map(|id| Some(id.to_owned())));
    assert_eq!(usage.cost, Some(Decimal::from(8_i32)));
}

#[tokio::test]
async fn broken_content_keeps_usage() {
    let broken = LAST.replace(
        r#""content":"bye""#,
        r#""audio":{"data":"A","transcript":"bye"}"#,
    );
    assert_invalid_content(&broken).await;
    let reported = USAGE.replace(r#""total_tokens":5"#, r#""total_tokens":5,"cost":0.07"#);
    let (_, usage) = relay(sse(&[FIRST, &reported, &broken, DONE]), true).await;
    assert_eq!(usage.total_tokens, 5);
    assert_eq!(usage.cost, Some(Decimal::new(7, 2)));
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
