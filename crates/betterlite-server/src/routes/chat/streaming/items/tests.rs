#![cfg(test)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::routes::chat::streaming::relay::TextSource;
use crate::routes::completions::streaming::pump::{Pump, next_frame};
use axum::http::StatusCode;
use axum::{body::Bytes, http::HeaderMap};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use betterlite_core::operation::chat::{ChatCall as _, ChatCallInput, ChatStreamAnswer};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::JsonPost;
use betterlite_http_fixture::{reply::reply, server::serve};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::parked_stream::{ParkedArgs, StreamCompletion};
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamWork;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::text_completion_transport::error::{
    ErrorSource, ErrorStatus, TextCompletionError,
};
use betterlite_streaming::stream_chunk_shaping::records::JsonObject as HiddenParams;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::cost::{
    CostError, CostInput, StreamLogging, stamp_usage_cost,
};
use futures_util::stream::BoxStream;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::Deserialize;
use std::io;
use std::str;
use tokio_util::task::TaskTracker;

use super::{UpstreamItems, provider_failure, upstream_items};
use crate::app::inference::chat_stream::{
    assembly::priced_items,
    end_of_stream::StreamEnd,
    logged_request,
    logging::ChatRequestLogging,
    snapshot::ChunkLog,
    tests::{DONE, WITH_USAGE, booted, config, logging_state},
};
use crate::routes::chat::streaming::{ChatCalls, relay::relay_bytes, tests::bedrock_exchange};
use crate::server::error::STREAM_FAILURE_MESSAGE;
use crate::sse_data_generator::types::StreamSnapshot as _;
use crate::sse_data_generator::types::{FailureKind, FailureParam, FailureType, StreamFailure};
use crate::state::ServerState;
use crate::stream_chunks::{StreamChunk, StreamItem};
use crate::stream_cleanup::ports::RequestLogging as _;

fn failure(
    error_type: FailureType,
    param: FailureParam,
    message: &str,
    status: u16,
) -> StreamFailure {
    StreamFailure {
        message: message.to_owned(),
        error_type,
        param,
        status_code: Some(status),
        code: None,
        body: None,
        kind: FailureKind::Other,
    }
}

#[rstest]
#[case::typed_text_code(
    r#"{"error":{"message":"m","type":"t","param":"p","code":"429"}}"#,
    failure(FailureType::Text("t".to_owned()), FailureParam::Text("p".to_owned()), "m", 429)
)]
#[case::numeric_code(
    r#"{"error":{"message":"m","type":null,"param":null,"code":400}}"#,
    failure(FailureType::Null, FailureParam::Null, "m", 400)
)]
#[case::absent_fields(
    r#"{"error":{"message":"m"}}"#,
    failure(FailureType::Missing, FailureParam::Missing, "m", 500)
)]
#[case::unreadable_code(
    r#"{"error":{"message":7,"type":1,"param":[],"code":"rate"}}"#,
    failure(FailureType::Null, FailureParam::Null, STREAM_FAILURE_MESSAGE, 500)
)]
#[case::text_error(
    r#"{"error":"boom"}"#,
    failure(FailureType::Null, FailureParam::Null, STREAM_FAILURE_MESSAGE, 500)
)]
#[case::broken_envelope(
    r#"{"error":"#,
    failure(FailureType::Null, FailureParam::Null, STREAM_FAILURE_MESSAGE, 500)
)]
fn provider_failure_maps_fields(#[case] envelope: &str, #[case] expected: StreamFailure) {
    assert_eq!(provider_failure(envelope.as_bytes()), expected);
}

const EARLY: &str = concat!(
    r#"data: {"id":"c","object":"chat.completion.chunk","created":7,"model":"up","#,
    r#""choices":[{"index":0,"delta":{"role":"assistant","content":"paid"}}],"usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6,"cost":0.0125}}"#,
    "\n\n"
);
const STOP: &str = concat!(
    r#"data: {"id":"c","object":"chat.completion.chunk","created":7,"model":"up","#,
    r#""choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
    "\n\n"
);
const UPDATE: &str = concat!(
    r#"data: {"id":"c","object":"chat.completion.chunk","created":7,"model":"up","#,
    r#""choices":[],"usage":{"prompt_tokens":4,"completion_tokens":3,"total_tokens":7,"cost":0}}"#
);
const ASK: &str =
    r#"{"model":"chat","messages":[],"stream":true,"stream_options":{"include_usage":true}}"#;
const DECLINE: &str =
    r#"{"model":"chat","messages":[],"stream":true,"stream_options":{"include_usage":false}}"#;
const ABSENT: &str = r#"{"model":"chat","messages":[],"stream":true}"#;

#[derive(Deserialize)]
struct Closing {
    usage: Usage,
}

struct Calculator;

impl StreamLogging for Calculator {
    fn provider(&self) -> Option<&str> {
        Some("openai")
    }

    fn response_cost(&self, _: &CostInput<'_>) -> Result<Option<Decimal>, CostError> {
        Ok(Some(Decimal::ONE))
    }
}

fn assert_visible(events: &[String], cost: Option<&str>) {
    assert!(events[0].contains(r#""content":"paid""#), "{events:?}");
    assert!(events[1].contains(r#""finish_reason":"stop""#));
    assert!(!events[0].contains("usage"));
    assert!(!events[1].contains("usage"));
    if let Some(price) = cost {
        assert_eq!(events.len(), 3, "{events:?}");
        let closing = &events[2];
        assert!(
            closing.contains(r#""choices":[{"index":0,"delta":{}}]"#),
            "{closing}"
        );
        let parsed: Closing = serde_json::from_str(closing.trim_start_matches("data: ")).unwrap();
        assert_eq!(parsed.usage.cost.unwrap().to_string(), price);
        let input = CostInput {
            model: "chat",
            usage: &parsed.usage,
            hidden_params: &HiddenParams::new(),
        };
        assert_eq!(stamp_usage_cost(&input, Some(&Calculator)).unwrap(), None);
        assert_eq!(closing.matches("usage").count(), 1);
    } else {
        assert_eq!(events.len(), 2, "{events:?}");
    }
}

fn deployment_for(server: &ServerState, provider: &str) -> ChatDeployment {
    let mut deployment = server.executor.deployments.first().unwrap().clone();
    if provider != "openai" {
        deployment.provider = Provider::Unsupported {
            model: format!("{provider}/test"),
        };
    }
    deployment
}

fn direct(
    server: &ServerState,
    upstream: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    request: &ChatRequest,
    provider: &str,
) -> BoxStream<'static, Result<Bytes, io::Error>> {
    let answer = ChatStreamAnswer {
        body: upstream,
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    };
    relay_bytes(
        answer,
        request,
        &deployment_for(server, provider),
        Arc::clone(&server.executor),
        Arc::clone(&server.chat_calls().unwrap().counter),
    )
    .boxed()
}

#[rstest]
#[case::azure_done("azure", ASK, DONE, Some("0.0125"))]
#[case::openai_eof("openai", ASK, "", Some("0.0125"))]
#[case::bedrock_done("bedrock", ASK, DONE, Some("0.0125"))]
#[case::report_at_eof("azure", ASK, UPDATE, Some("0"))]
#[case::extra_after_done("openai", ASK, "data: [DONE]\n\ndata: bad\n\n", Some("0.0125"))]
#[case::no_option("openai", ABSENT, DONE, None)]
#[case::declined("bedrock", DECLINE, "", None)]
#[tokio::test]
async fn relay_closes_once_after_the_stop(
    #[case] provider: &str,
    #[case] request: &str,
    #[case] tail: &str,
    #[case] cost: Option<&str>,
) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let body = ChatRequest::parse(request.as_bytes()).unwrap();
    let upstream = stream::iter([
        Ok(EARLY.as_bytes().to_vec()),
        Ok(format!("{STOP}{tail}").into_bytes()),
    ])
    .boxed();
    let mut frames: Vec<_> = direct(&server, upstream, &body, provider)
        .map_ok(|bytes| String::from_utf8(bytes.to_vec()).unwrap())
        .try_collect()
        .await
        .unwrap();
    assert_eq!(frames.pop().as_deref(), Some(DONE));
    assert_visible(&frames, cost);
}

const GATEWAY_REQUEST: &str = r#"{"model":"gateway-model","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#;

async fn bedrock_frames(events: &str) -> Vec<String> {
    let response = reply("200 OK", &[("content-type", "text/event-stream")], events);
    let (status, _, text, _) =
        bedrock_exchange("bedrock/chat_completions/test", GATEWAY_REQUEST, response).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let mut frames: Vec<_> = text.split_terminator("\n\n").map(str::to_owned).collect();
    assert_eq!(frames.pop().as_deref(), Some("data: [DONE]"));
    frames
}

#[tokio::test]
async fn bedrock_runtime_preserves_price_through_later_counts() {
    let update = UPDATE.replace(r#""cost":0"#, r#""cost":null"#);
    let content = EARLY
        .replace(r#""role":"assistant","#, "")
        .replace(r#""created":7"#, r#""created":7,"service_tier":"default""#);
    let stop = STOP.replace(r#""id":"c""#, r#""id":"stop-id","service_tier":"priority""#);
    let events = format!("{content}{stop}{update}\n\n{DONE}");
    let frames = bedrock_frames(&events).await;
    assert_visible(&frames, Some("0.0125"));
    assert!(frames[0].contains(r#""role":"assistant""#));
    assert!(frames.iter().all(|frame| frame.contains(r#""id":"c""#)));
    assert!(frames[2].contains(r#""total_tokens":7"#));
    assert!(frames[2].contains(r#""service_tier":"priority""#));
}

struct Park;

impl StreamCompletion for Park {
    fn complete(&self, _: ParkedArgs) -> StreamWork {
        Box::pin(async {})
    }
}

fn logged_end(server: &Arc<ServerState>) -> (StreamEnd, Arc<Mutex<LoggingState>>) {
    let mut logging = logging_state();
    logging.parked.on_complete = Some(Arc::new(Park));
    let state = Arc::new(Mutex::new(logging));
    let tracker = TaskTracker::new();
    let chat = (Arc::clone(&server.chat_calls().unwrap().counter), None);
    let end = StreamEnd {
        logging: Arc::new(ChatRequestLogging {
            logged: logged_request(server, Some(&state), Some(chat)).unwrap(),
            tracker: tracker.clone(),
            now: SystemTime::now,
        }),
        log: ChunkLog::default(),
        request_data: JsonObject::new(),
        tracker,
        cache: None,
        failure: None,
    };
    (end, state)
}

#[rstest]
#[case::done(true, DONE, "0.0125")]
#[case::eof(true, "", "0.0125")]
#[case::hidden(false, DONE, "0.0125")]
#[case::done_before_bad(true, "data: [DONE]\n\ndata: bad\n\n", "0.0125")]
#[case::hidden_update(false, UPDATE, "0")]
#[case::late_update(true, UPDATE, "0")]
#[tokio::test]
async fn generator_bills_the_actual_closing_report(
    #[case] include_usage: bool,
    #[case] tail: &str,
    #[case] expected: &str,
) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (end, state) = logged_end(&server);
    let log = end.log.clone();
    let input = [EARLY, STOP, tail].map(|frame| Ok(frame.as_bytes().to_vec()));
    let mut source = source_for(&server, end, Vec::from(input));
    source.include_usage = include_usage;
    let visible: Vec<_> = upstream_items(source, server.executor.deployments.first().unwrap())
        .map_ok(|item| {
            let StreamItem::Chunk(chunk) = item else {
                panic!("expected a projected chat chunk");
            };
            serde_json::to_string(&chunk.body).unwrap()
        })
        .try_collect()
        .await
        .unwrap();
    assert_visible(&visible, include_usage.then_some(expected));
    let collected = log.collected();
    assert_eq!(collected.chunks.len(), if tail == UPDATE { 4 } else { 3 });
    let billed = serde_json::to_value(collected.chunks.last().unwrap()).unwrap();
    let price = billed.pointer("/usage/cost").unwrap();
    assert_eq!(price.as_number().unwrap().to_string(), expected);
    let locked = state.lock().unwrap();
    let parked = locked.parked.assembled.as_ref().unwrap();
    let assembled = serde_json::to_value(&parked.response).unwrap();
    assert_eq!(assembled.pointer("/usage/cost"), Some(price));
    assert_eq!(
        assembled.pointer("/_hidden_params/response_cost"),
        Some(price)
    );
}

#[tokio::test]
async fn done_discards_the_rest_of_the_batch() {
    let input = format!("{EARLY}{DONE}{UPDATE}\n\n");
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (end, _state) = logged_end(&server);
    let source = source_for(&server, end, vec![Ok(input.as_bytes().to_vec())]);
    let items: Vec<_> = upstream_items(source, server.executor.deployments.first().unwrap())
        .try_collect()
        .await
        .unwrap();
    let billed = serde_json::to_value(&last_chunk(&items).body).unwrap();
    assert_eq!(billed.pointer("/usage/cost").unwrap().to_string(), "0.0125");
    let upstream = stream::iter([Ok(input.into_bytes())]).boxed();
    let request = ChatRequest::parse(ASK.as_bytes()).unwrap();
    let frames: Vec<_> = direct(&server, upstream, &request, "openai")
        .try_collect()
        .await
        .unwrap();
    assert_eq!(frames.len(), 4);
    let closing: Closing = serde_json::from_slice(&frames[2][6..]).unwrap();
    assert_eq!(closing.usage.cost, Some(Decimal::new(125, 4)));
}

fn source_for(
    server: &Arc<ServerState>,
    end: StreamEnd,
    frames: Vec<Result<Vec<u8>, HttpError>>,
) -> UpstreamItems {
    UpstreamItems {
        upstream: stream::iter(frames).boxed(),
        model: String::from("chat"),
        include_usage: true,
        executor: Arc::clone(&server.executor),
        counter: Arc::clone(&server.chat_calls().unwrap().counter),
        hidden: JsonObject::new(),
        end,
    }
}

#[rstest]
#[case::disconnect(false)]
#[case::provider_error(true)]
#[tokio::test]
async fn partial_stream_keeps_the_private_price(#[case] read_error: bool) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (end, _state) = logged_end(&server);
    let log = end.log.clone();
    let logging = Arc::clone(&end.logging);
    let next = if read_error {
        "data: {\"error\":{\"message\":\"failed\"}}\n\n".to_owned()
    } else {
        EARLY.replace("0.0125", "0.025")
    };
    let source = source_for(
        &server,
        end,
        vec![Ok(format!("{EARLY}{next}").into_bytes())],
    );
    let mut output = upstream_items(source, server.executor.deployments.first().unwrap());
    let StreamItem::Chunk(first) = output.next().await.unwrap().unwrap() else {
        panic!("missing content");
    };
    assert!(!first.body.contains_key("usage"));
    if read_error {
        output.next().await.unwrap().unwrap_err();
        assert!(output.next().await.is_none());
    }
    drop(output);
    let collected = log.collected();
    assert_eq!(collected.chunks.len(), 1);
    let assembled = logging
        .assemble_partial(&JsonObject::new(), &collected.chunks, None)
        .await
        .unwrap()
        .unwrap();
    let billed = serde_json::to_value(assembled).unwrap();
    assert_eq!(billed.pointer("/usage/cost").unwrap().to_string(), "0.0125");
    assert_eq!(billed.pointer("/usage/total_tokens").unwrap(), 6_i64);
}

#[rstest]
#[case::header("", "0.123")]
#[case::body_zero(r#","cost":0"#, "0")]
#[tokio::test]
async fn bare_relay_uses_the_private_header(#[case] body: &str, #[case] expected: &str) {
    let priced = EARLY.replace(r#","cost":0.0125"#, body);
    let response = reply(
        "200 OK",
        &[
            ("content-type", "text/event-stream"),
            ("x-litellm-response-cost", "0.123"),
        ],
        &format!("{priced}{STOP}{DONE}"),
    );
    let (status, _, text, _) =
        bedrock_exchange("openai/gpt-4o-mini", GATEWAY_REQUEST, response).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let mut frames: Vec<_> = text.split_terminator("\n\n").map(str::to_owned).collect();
    assert_eq!(frames.pop().as_deref(), Some("data: [DONE]"));
    assert_visible(&frames, Some(expected));
    assert!(!text.contains("_hidden_params"));
}

#[rstest]
#[case::header("", "0.123")]
#[case::body_zero(r#","cost":0"#, "0")]
#[tokio::test]
async fn private_header_is_only_a_fallback(#[case] body: &str, #[case] expected: &str) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (end, state) = logged_end(&server);
    let log = end.log.clone();
    let priced = EARLY.replace(r#","cost":0.0125"#, body);
    let stopped = STOP.replace(r#""created":7"#, r#""created":7,"service_tier":"priority""#);
    let mut source = source_for(
        &server,
        end,
        vec![Ok(format!("{priced}{stopped}{DONE}").into_bytes())],
    );
    source.hidden = serde_json::from_str(
        r#"{"additional_headers":{"llm_provider-x-litellm-response-cost":"0.123"}}"#,
    )
    .unwrap();
    let items: Vec<_> = upstream_items(source, server.executor.deployments.first().unwrap())
        .try_collect()
        .await
        .unwrap();
    let closing = serde_json::to_value(&last_chunk(&items).body).unwrap();
    assert_eq!(
        closing.pointer("/usage/cost").unwrap().to_string(),
        expected
    );
    assert!(closing.get("_hidden_params").is_none());
    let private = serde_json::to_value(log.collected().chunks).unwrap();
    assert_eq!(
        private
            .pointer("/2/_hidden_params/additional_headers/llm_provider-x-litellm-response-cost")
            .unwrap(),
        "0.123"
    );
    check_billed_tier(&state, expected);
}

fn last_chunk(items: &[StreamItem]) -> &StreamChunk {
    let StreamItem::Chunk(last) = items.last().unwrap() else {
        panic!("missing closing usage");
    };
    last
}

fn check_billed_tier(state: &Mutex<LoggingState>, expected: &str) {
    let locked = state.lock().unwrap();
    let billed = serde_json::to_value(&locked.parked.assembled.as_ref().unwrap().response).unwrap();
    assert_eq!(billed.pointer("/usage/cost").unwrap().to_string(), expected);
    assert_eq!(billed.get("service_tier").unwrap(), "priority");
}

const GREETING: &str = r#""content":"hello world \u4e16\u754c""#;
const TEXT: &str = r#""content":"paid""#;
const FUNCTION: &str = r#""function_call":{"name":"weather","arguments":"{}"}"#;
const TOOL: &str = r#""tool_calls":[{"index":0,"type":"function","id":"call","function":{"name":"weather","arguments":"{}"}}]"#;

fn delta_event(delta: &str) -> String {
    STOP.replace(
        r#""delta":{},"finish_reason":"stop""#,
        &format!(r#""delta":{{{delta}}}"#),
    )
}

fn check_logged_model(log: &ChunkLog, expected: &str) {
    let model = Json::Text(expected.to_owned());
    let records = log.collected().chunks;
    assert!(!records.is_empty());
    assert!(
        records
            .iter()
            .all(|record| record.get("model") == Some(&model))
    );
}

#[rstest]
#[case::done(DONE, TEXT, "azure", "gpt-4o", Some(1))]
#[case::eof("", TEXT, "azure", "gpt-4o", Some(1))]
#[case::tool_done(DONE, TOOL, "azure", "gpt-4o", None)]
#[case::tool_eof("", TOOL, "azure", "gpt-4o", None)]
#[case::azure_served(DONE, GREETING, "azure", "gpt-4o", Some(3))]
#[case::azure_ai_served(DONE, GREETING, "azure_ai", "gpt-4o", Some(3))]
#[case::openai_configured(DONE, GREETING, "openai", "gpt-3.5-turbo", Some(6))]
#[case::bedrock_configured(DONE, GREETING, "bedrock", "test", Some(6))]
#[case::function("", FUNCTION, "azure", "gpt-4o", None)]
#[tokio::test]
async fn requested_estimate_closes_both_callers(
    #[case] tail: &str,
    #[case] delta: &str,
    #[case] provider: &str,
    #[case] model: &str,
    #[case] expected: Option<i64>,
) {
    let yaml = config("127.0.0.1:1", "").replace("gpt-4o-mini", "gpt-3.5-turbo");
    let (_app, server) = booted(&yaml).await;
    let (end, _state) = logged_end(&server);
    let log = end.log.clone();
    let first = delta_event(delta);
    let data = format!("{first}{STOP}{tail}").replace(r#""up""#, r#""gpt-4o""#);
    let source = source_for(&server, end, vec![Ok(data.as_bytes().to_vec())]);
    let streamed = upstream_items(source, &deployment_for(&server, provider));
    let items: Vec<_> = streamed.try_collect().await.unwrap();
    assert_eq!(items.len(), 3);
    check_logged_model(&log, model);
    let body = serde_json::to_value(&last_chunk(&items).body).unwrap();
    assert_eq!(body["model"], "chat");
    let closing: Closing = serde_json::from_value(body).unwrap();
    let count = closing.usage.completion_tokens;
    if let Some(tokens) = expected {
        assert_eq!(count, tokens);
    } else {
        assert!(count > 1);
    }
    assert_eq!(closing.usage.cost, None);
    let request = ChatRequest::parse(WITH_USAGE.as_bytes()).unwrap();
    let upstream = stream::iter([Ok(data.into_bytes())]).boxed();
    let bare = direct(&server, upstream, &request, provider);
    let frames: Vec<_> = bare.try_collect().await.unwrap();
    assert_eq!(frames.len(), 4);
    let reported = str::from_utf8(&frames[2]).unwrap();
    assert!(reported.contains(r#""model":"chat""#));
    let estimated: Closing = serde_json::from_slice(&frames[2][6..]).unwrap();
    assert_eq!(estimated.usage.completion_tokens, count);
    assert!(estimated.usage.prompt_tokens > 0);
    assert_eq!(frames[3].as_ref(), DONE.as_bytes());
}

#[tokio::test]
async fn declined_usage_still_splits_a_combined_stop_before_a_late_price() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (end, _state) = logged_end(&server);
    let log = end.log.clone();
    let combined = STOP.replace(r#""delta":{}"#, r#""delta":{"content":"paid"}"#);
    let events = format!("{combined}{UPDATE}\n\n{DONE}");
    let mut source = source_for(&server, end, vec![Ok(events.into_bytes())]);
    source.include_usage = false;
    let items: Vec<_> = upstream_items(source, server.executor.deployments.first().unwrap())
        .try_collect()
        .await
        .unwrap();
    assert_eq!(items.len(), 2);
    let content = serde_json::to_string(&last_chunk(&items[..1]).body).unwrap();
    let stop = serde_json::to_string(&last_chunk(&items).body).unwrap();
    assert!(!content.contains("finish_reason"));
    assert_visible(&[content, stop], None);
    let billed = serde_json::to_value(log.collected().chunks.last().unwrap()).unwrap();
    assert_eq!(billed.pointer("/usage/cost").unwrap(), 0_i64);
}

#[rstest]
#[case::combined(r#","finish_reason":"stop""#)]
#[case::missing("")]
#[tokio::test]
async fn one_stop_precedes_the_price(#[case] finish: &str) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (end, _state) = logged_end(&server);
    let content = EARLY.replace(r#""index":0"#, &format!(r#""index":0{finish}"#));
    let source = source_for(&server, end, vec![Ok(content.into_bytes())]);
    let output: Vec<_> = upstream_items(source, server.executor.deployments.first().unwrap())
        .map_ok(|item| {
            let StreamItem::Chunk(chunk) = item else {
                panic!("missing chunk");
            };
            serde_json::to_string(&chunk.body).unwrap()
        })
        .try_collect()
        .await
        .unwrap();
    assert_visible(&output, Some("0.0125"));
    assert!(!output[0].contains("finish_reason"));
}

#[rstest]
#[case::bare(false)]
#[case::generator(true)]
#[tokio::test]
async fn timeout_after_stop_still_fails(#[case] generator: bool) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let error = read_error(&server, true).await;
    let frames = vec![Ok(format!("{EARLY}{STOP}").into_bytes()), Err(error)];
    if generator {
        let (end, _state) = logged_end(&server);
        let source = source_for(&server, end, frames);
        let mut items = upstream_items(source, server.executor.deployments.first().unwrap());
        items.next().await.unwrap().unwrap();
        items.next().await.unwrap().unwrap();
        items.next().await.unwrap().unwrap_err();
        assert!(items.next().await.is_none());
    } else {
        let request = ChatRequest::parse(ASK.as_bytes()).unwrap();
        let mut output = direct(&server, stream::iter(frames).boxed(), &request, "openai");
        output.next().await.unwrap().unwrap();
        output.next().await.unwrap().unwrap();
        output.next().await.unwrap().unwrap_err();
        assert!(output.next().await.is_none());
    }
}

async fn read_error(state: &ServerState, timeout: bool) -> HttpError {
    let mut response = reply("200 OK", &[], "truncated");
    response.pop().unwrap();
    let pause = if timeout {
        Duration::from_secs(1)
    } else {
        Duration::ZERO
    };
    let serving = serve(response, pause).unwrap();
    let post = JsonPost {
        url: format!("http://{}/v1/chat/completions", serving.address)
            .parse()
            .unwrap(),
        authorization: SecretString::from("Bearer test"),
        headers: Vec::new(),
        body: ASK.as_bytes().to_vec(),
        timeout: if timeout {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(5)
        },
        body_limit: 1024,
    };
    let request = state
        .executor
        .client
        .json_request(post, "text/event-stream")
        .unwrap();
    let response = state.executor.client.execute(request).await;
    let error = if timeout {
        response.unwrap_err()
    } else {
        HttpError::Request(response.unwrap().bytes().await.unwrap_err())
    };
    serving.finish().unwrap();
    let HttpError::Request(source) = &error else {
        panic!("{error}")
    };
    assert_eq!(source.is_timeout(), timeout);
    error
}

#[rstest]
#[case::openai_finished("openai", STOP, true)]
#[case::azure_finished("azure", STOP, true)]
#[case::azure_ai_finished("azure_ai", STOP, true)]
#[case::partial_report("openai", &format!(r#"{STOP}data: {{"choices":[],"usage":{{"cost":"#), true)]
#[case::early_read("openai", "", false)]
#[case::other_provider("anthropic", STOP, false)]
#[tokio::test]
async fn truncated_direct_response(
    #[case] provider: &str,
    #[case] stop: &str,
    #[case] complete: bool,
) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let upstream = stream::iter([
        Ok(format!("{EARLY}{stop}").into_bytes()),
        Err(read_error(&server, false).await),
    ])
    .boxed();
    let request = ChatRequest::parse(ASK.as_bytes()).unwrap();
    let mut frames: Vec<_> = direct(&server, upstream, &request, provider)
        .collect()
        .await;
    if complete {
        assert_eq!(frames.pop().unwrap().unwrap().as_ref(), DONE.as_bytes());
        let visible: Vec<_> = frames
            .into_iter()
            .map(|frame| String::from_utf8(frame.unwrap().to_vec()).unwrap())
            .collect();
        assert_visible(&visible, Some("0.0125"));
    } else {
        frames.pop().unwrap().unwrap_err();
        assert_eq!(frames.len(), if stop.is_empty() { 1 } else { 2 });
    }
}

#[tokio::test]
async fn azure_ai_generator_finishes_after_read_reset() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (end, _state) = logged_end(&server);
    let error = read_error(&server, false).await;
    let source = source_for(
        &server,
        end,
        vec![Ok(format!("{EARLY}{STOP}").into_bytes()), Err(error)],
    );
    let items: Vec<_> = upstream_items(source, &deployment_for(&server, "azure_ai"))
        .try_collect()
        .await
        .unwrap();
    assert_eq!(items.len(), 3);
    let closing = serde_json::to_value(&last_chunk(&items).body).unwrap();
    assert_eq!(
        closing.pointer("/usage/cost").unwrap().to_string(),
        "0.0125"
    );
}

#[tokio::test]
async fn priced_bedrock_image_reaches_the_client() {
    let image = EARLY.replace(r#""role":"assistant","content":"paid""#, r#""images":[{"type":"image_url","image_url":{"url":"https://example.org/image.png"}}]"#)
        .replace("0.0125", "0.025");
    let frames = bedrock_frames(&format!("{EARLY}{image}{STOP}{DONE}")).await;
    assert!(frames[0].contains(r#""content":"paid""#));
    assert!(frames[1].contains("https://example.org/image.png"));
    assert!(!frames[1].contains("usage"));
    assert!(frames[2].contains(r#""finish_reason":"stop""#));
    let closing: Closing = serde_json::from_str(frames[3].trim_start_matches("data: ")).unwrap();
    assert_eq!(closing.usage.cost, Some(Decimal::new(25, 3)));
}

#[tokio::test]
async fn bare_closing_usage_takes_metadata_from_content_and_stop() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let content = EARLY.replace(
        r#""created":7"#,
        r#""created":7,"system_fingerprint":"fp1""#,
    );
    let stop = STOP.replace(
        r#""created":7"#,
        r#""created":7,"system_fingerprint":null,"service_tier":"priority""#,
    );
    let update = UPDATE.replace(r#""choices":[]"#, r#""choices":[],"service_tier":"flex""#);
    let input = format!("{content}{stop}{update}\n\n{DONE}");
    let request = ChatRequest::parse(ASK.as_bytes()).unwrap();
    let upstream = stream::iter([Ok(input.into_bytes())]).boxed();
    let frames: Vec<_> = direct(&server, upstream, &request, "openai")
        .try_collect()
        .await
        .unwrap();
    assert_eq!(frames.len(), 4);
    let closing = str::from_utf8(&frames[2]).unwrap();
    assert!(!closing.contains("system_fingerprint"));
    assert!(closing.contains(r#""service_tier":"priority""#));
    let parsed: Closing = serde_json::from_str(closing.trim_start_matches("data: ")).unwrap();
    assert_eq!(parsed.usage.cost, Some(Decimal::ZERO));
}

#[tokio::test]
async fn priced_annotation_reaches_the_client() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (end, _state) = logged_end(&server);
    let annotation = EARLY.replace(r#""role":"assistant","content":"paid""#,r#""annotations":[{"type":"url_citation","url_citation":{"url":"https://example.org","title":"a","start_index":0,"end_index":1}}]"#);
    let source = source_for(
        &server,
        end,
        vec![Ok(format!("{EARLY}{annotation}{STOP}{DONE}").into_bytes())],
    );
    let frames: Vec<_> = upstream_items(source, server.executor.deployments.first().unwrap())
        .try_collect()
        .await
        .unwrap();
    assert_eq!(frames.len(), 4);
    let StreamItem::Chunk(citation) = &frames[1] else {
        panic!("missing annotation");
    };
    let rendered = serde_json::to_value(&citation.body).unwrap();
    let path = "/choices/0/delta/annotations/0/url_citation/url";
    assert_eq!(rendered.pointer(path).unwrap(), "https://example.org");
    assert!(rendered.get("usage").is_none());
}

// A Converse message, its stop and then metadata with both guardrail trace and usage.
#[tokio::test]
async fn converse_trace_follows_stop_before_usage() {
    let events = STANDARD.decode("AAAAdgAAAFKW1freCzpldmVudC10eXBlBwAMbWVzc2FnZVN0YXJ0DTptZXNzYWdlLXR5cGUHAAVldmVudA06Y29udGVudC10eXBlBwAQYXBwbGljYXRpb24vanNvbnsicm9sZSI6ImFzc2lzdGFudCJ9bzw4ZAAAAJUAAABXicuzXgs6ZXZlbnQtdHlwZQcAEWNvbnRlbnRCbG9ja0RlbHRhDTptZXNzYWdlLXR5cGUHAAVldmVudA06Y29udGVudC10eXBlBwAQYXBwbGljYXRpb24vanNvbnsiY29udGVudEJsb2NrSW5kZXgiOjAsImRlbHRhIjp7InRleHQiOiJ5ZXMifX1foPMdAAAAegAAAFHKLEZlCzpldmVudC10eXBlBwALbWVzc2FnZVN0b3ANOm1lc3NhZ2UtdHlwZQcABWV2ZW50DTpjb250ZW50LXR5cGUHABBhcHBsaWNhdGlvbi9qc29ueyJzdG9wUmVhc29uIjoiZW5kX3R1cm4ifWENQ0YAAADCAAAATmeTCEULOmV2ZW50LXR5cGUHAAhtZXRhZGF0YQ06bWVzc2FnZS10eXBlBwAFZXZlbnQNOmNvbnRlbnQtdHlwZQcAEGFwcGxpY2F0aW9uL2pzb257InVzYWdlIjp7ImlucHV0VG9rZW5zIjozLCJvdXRwdXRUb2tlbnMiOjIsInRvdGFsVG9rZW5zIjo1fSwidHJhY2UiOnsiZ3VhcmRyYWlsIjp7ImFjdGlvbiI6Ik5PTkUifX19OOsDOw==").unwrap();
    let mut response = reply(
        "200 OK",
        &[("content-type", "application/vnd.amazon.eventstream")],
        &" ".repeat(events.len()),
    );
    response.truncate(response.len().saturating_sub(events.len()));
    response.extend(events);
    let (status, _, text, _) = bedrock_exchange(
        "bedrock/converse/anthropic.claude-3-sonnet-20240229-v1:0",
        GATEWAY_REQUEST,
        response,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let stop = text.find(r#""finish_reason":"stop""#).unwrap();
    let trace = r#""trace":{"guardrail":{"action":"NONE"}}"#;
    let guardrail = text.find(trace).unwrap();
    let provider = text
        .find(&format!(r#""provider_specific_fields":{{{trace}}}"#))
        .unwrap();
    let usage = text.find(r#""total_tokens":5"#).unwrap();
    assert!(
        stop < guardrail && guardrail < usage && stop < provider && provider < usage,
        "{text}"
    );
    assert_eq!(text.matches(r#""usage":"#).count(), 1);
}

#[tokio::test]
async fn bedrock_holds_opening_usage_until_content() {
    let opening = UPDATE.replace(r#""id":"c""#, r#""id":"held""#);
    let next = EARLY.replace(r#","cost":0.0125"#, "");
    let events = format!("{opening}\n\n{next}{STOP}{DONE}");
    let frames = bedrock_frames(&events).await;
    assert_visible(&frames, Some("0"));
    assert!(!frames[0].contains("held"));
    assert!(frames[2].contains(r#""total_tokens":6"#));
}

#[tokio::test]
async fn bedrock_held_price_survives_counted_content() {
    let opening = UPDATE.replace("[]", EMPTY_DELTA);
    let content = EARLY.replace(r#","cost":0.0125"#, "");
    let frames = bedrock_frames(&format!("{opening}\n\n{content}{STOP}{DONE}")).await;
    assert_visible(&frames, Some("0"));
    assert!(frames[2].contains(r#""total_tokens":6"#));
}

const EMPTY_DELTA: &str = r#"[{"index":0,"delta":{"content":""}}]"#;

async fn opening_report(choices: &str) -> (Arc<ServerState>, ChatStreamAnswer) {
    let opening = UPDATE
        .replace(r#""cost":0"#, r#""cost":0.125"#)
        .replace("[]", choices);
    let unpriced = STOP.replace(
        r#""delta":{},"finish_reason":"stop""#,
        r#""delta":{"content":"paid"}"#,
    );
    let events = format!("{opening}\n\n{unpriced}{STOP}{DONE}");
    let response = reply("200 OK", &[("content-type", "text/event-stream")], &events);
    let serving = serve(response, Duration::ZERO).unwrap();
    let yaml = config(
        &serving.address.to_string(),
        "      aws_region_name: us-east-1\n",
    )
    .replace("openai/gpt-4o-mini", "bedrock/chat_completions/test");
    let (_app, server) = booted(&yaml).await;
    let calls = ChatCalls::new(&server.config, Arc::clone(&server.executor), &server).unwrap();
    let deployment = server.executor.deployments.first().unwrap();
    let request =
        ChatRequest::parse(GATEWAY_REQUEST.replace("gateway-model", "chat").as_bytes()).unwrap();
    let input = ChatCallInput {
        deployment: deployment.clone(),
        request: &request,
        logging: None,
    };
    let answer = calls
        .stream(input, calls.prepare(&request).unwrap())
        .await
        .unwrap();
    serving.finish().unwrap();
    (server, answer)
}

#[rstest]
#[case::usage_only("[]")]
#[case::held(EMPTY_DELTA)]
#[tokio::test]
async fn bedrock_opening_price_survives_disconnect(#[case] choices: &str) {
    let (server, answer) = opening_report(choices).await;
    let deployment = server.executor.deployments.first().unwrap();
    let (end, _state) = logged_end(&server);
    let log = end.log.clone();
    let mut source = source_for(&server, end, Vec::new());
    source.upstream = answer.body;
    let mut items = upstream_items(source, deployment);
    let StreamItem::Chunk(first) = items.next().await.unwrap().unwrap() else {
        panic!("missing content");
    };
    assert!(serde_json::to_string(&first.body).unwrap().contains("paid"));
    assert!(!first.body.contains_key("usage"));
    drop(items);
    let private = serde_json::to_value(log.collected().chunks).unwrap();
    assert_eq!(
        private.pointer("/0/usage/cost").unwrap().to_string(),
        "0.125"
    );
    assert_eq!(private.pointer("/0/usage/total_tokens").unwrap(), 7_i64);
    let records = private.pointer("/0/choices").unwrap().as_array().unwrap();
    assert!(records.is_empty());
    assert_eq!(
        private.pointer("/1/choices/0/delta/content").unwrap(),
        "paid"
    );
}

#[tokio::test]
async fn text_bridge_writes_done_at_eof() {
    let source = TextSource {
        stream: stream::empty().boxed(),
        model: String::from("chat"),
        include_usage: true,
    };
    let (frame, remaining) = next_frame(Pump::new(source)).await.unwrap();
    assert_eq!(frame.unwrap().as_ref(), DONE.as_bytes());
    assert!(next_frame(remaining).await.is_none());
}

#[tokio::test]
async fn text_bridge_stops_on_error_without_done() {
    let error = TextCompletionError {
        status: ErrorStatus::Code(422),
        message: String::from("Missing model or messages"),
        headers: None,
        source: Box::new(ErrorSource::Raised),
    };
    let late = serde_json::from_str(STOP.trim().strip_prefix("data: ").unwrap()).unwrap();
    let source = TextSource {
        stream: stream::iter([Err(error), Ok(late)]).boxed(),
        model: String::from("chat"),
        include_usage: false,
    };
    let (frame, remaining) = next_frame(Pump::new(source)).await.unwrap();
    assert!(matches!(frame, Err(HttpError::Timeout)));
    assert!(next_frame(remaining).await.is_none());
}

#[tokio::test]
async fn bedrock_merges_successive_post_stop_reports() {
    let counts = UPDATE
        .replace(r#","cost":0"#, "")
        .replace(r#""completion_tokens":3"#, r#""completion_tokens":5"#);
    let events = format!("{EARLY}{STOP}{UPDATE}\n\n{counts}\n\n{DONE}");
    let frames = bedrock_frames(&events).await;
    assert_visible(&frames, Some("0"));
    assert!(frames[2].contains(r#""total_tokens":9"#));
}

// A runtime usage chunk reporting only cached_tokens keeps both top-level cache counters absent.
#[tokio::test]
async fn runtime_usage_keeps_unreported_cache_counters_absent() {
    let events = "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1,\"total_tokens\":4,\"prompt_tokens_details\":{\"cached_tokens\":2}}}\n\ndata: [DONE]\n\n";
    let text = bedrock_frames(events).await.join("\n");
    assert!(text.contains(r#""cached_tokens":2"#), "{text}");
    assert!(!text.contains("cache_creation_input_tokens"), "{text}");
    assert!(!text.contains("cache_read_input_tokens"), "{text}");
}

#[tokio::test]
async fn bedrock_keeps_split_prompt_cache_and_completion() {
    let opening = UPDATE.replace("[]", EMPTY_DELTA).replace(
        r#""completion_tokens":3,"total_tokens":7,"cost":0"#,
        r#""server_tool_use":{"web_search_requests":3},"cache_read_input_tokens":2,"prompt_tokens_details":{"cached_tokens":2,"audio_tokens":1}"#,
    );
    let completion = EARLY.replace(r#""prompt_tokens":4,"#, "");
    let frames = bedrock_frames(&format!("{opening}\n\n{completion}{STOP}{DONE}")).await;
    assert_visible(&frames, Some("0.0125"));
    let closing: Closing = serde_json::from_str(frames[2].trim_start_matches("data: ")).unwrap();
    let usage = closing.usage;
    assert_eq!(usage.server_tool_use.unwrap().web_search_requests, Some(3));
    assert_eq!(usage.prompt_tokens, 4);
    assert_eq!(usage.completion_tokens, 2);
    assert_eq!(usage.total_tokens, 6);
    assert_eq!(usage.cache_read_input_tokens, Some(2));
    let details = serde_json::to_value(usage.prompt_tokens_details.unwrap()).unwrap();
    assert_eq!(details.get("cached_tokens").unwrap(), 2_i64);
    assert_eq!(details.get("audio_tokens").unwrap(), 1_i64);
}

#[rstest]
#[case::requested(true)]
#[case::declined(false)]
#[tokio::test]
async fn priced_usage_alone_still_emits_stop(#[case] include: bool) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (end, _state) = logged_end(&server);
    let log = end.log.clone();
    let mut source = source_for(
        &server,
        end,
        vec![Ok(format!("{UPDATE}\n\n{DONE}").into_bytes())],
    );
    source.include_usage = include;
    let selected = Some((0, Arc::clone(&source.counter), SystemTime::now()));
    let deployment = server.executor.deployments.first().unwrap();
    let body = if include { ASK } else { DECLINE };
    let request = ChatRequest::parse(body.as_bytes()).unwrap();
    let (items, _billing) =
        priced_items(source, deployment, Arc::clone(&server), &request, selected);
    let frames: Vec<_> = items.try_collect().await.unwrap();
    assert_eq!(frames.len(), if include { 2 } else { 1 });
    let stop = serde_json::to_value(&last_chunk(&frames[..1]).body).unwrap();
    assert_eq!(stop.pointer("/choices/0/finish_reason").unwrap(), "stop");
    assert!(stop.get("usage").is_none());
    let collected = log.collected();
    let billed = collected.chunks.last().unwrap();
    let parsed = serde_json::to_value(billed).unwrap();
    assert_eq!(parsed["model"], "gpt-4o-mini");
    assert_eq!(parsed.pointer("/usage/total_tokens").unwrap(), 7_i64);
    assert_eq!(parsed.pointer("/usage/cost").unwrap(), 0_i64);
    if include {
        let mut visible = billed.clone();
        visible.insert("model".to_owned(), Json::Text("chat".to_owned()));
        assert_eq!(&last_chunk(&frames).body, &visible);
    }
}

fn function_events() -> Vec<u8> {
    let name = r#""function_call":{"name":"weather"}"#;
    let open = r#""function_call":{"arguments":"{"}"#;
    let close = r#""function_call":{"arguments":"}"}"#;
    let deltas = [name, open, close].map(delta_event);
    [deltas.concat(), STOP.to_owned(), DONE.to_owned()]
        .concat()
        .into_bytes()
}

#[rstest]
#[case::unrouted(false)]
#[case::selected(true)]
#[tokio::test]
async fn name_only_function_delta_joins_arguments_on_both_routes(#[case] priced: bool) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (end, state) = logged_end(&server);
    let bytes = function_events();
    let source = source_for(&server, end, vec![Ok(bytes.clone())]);
    let request = ChatRequest::parse(ASK.as_bytes()).unwrap();
    let selected = priced.then(|| (0, Arc::clone(&source.counter), SystemTime::now()));
    let deployment = server.executor.deployments.first().unwrap();
    let (streamed, _billing) =
        priced_items(source, deployment, Arc::clone(&server), &request, selected);
    let items: Vec<_> = streamed.try_collect().await.unwrap();
    assert_eq!(items.len(), 5);
    let upstream = stream::iter([Ok(bytes)]).boxed();
    let frames: Vec<_> = direct(&server, upstream, &request, "openai")
        .try_collect()
        .await
        .unwrap();
    assert_eq!(frames.len(), 6);
    let initial: JsonObject = serde_json::from_slice(&frames[0][6..]).unwrap();
    assert_eq!(&initial, &last_chunk(&items[..1]).body);
    let path = "/choices/0/delta/function_call/arguments";
    let first = serde_json::to_value(initial).unwrap();
    assert_eq!(first.pointer(path).unwrap(), "");
    let estimated: Closing = serde_json::from_slice(&frames[4][6..]).unwrap();
    let usage = serde_json::to_value(&last_chunk(&items).body).unwrap();
    assert!(estimated.usage.completion_tokens > 1);
    assert_eq!(
        usage.pointer("/usage/completion_tokens").unwrap(),
        estimated.usage.completion_tokens
    );
    let locked = state.lock().unwrap();
    let response =
        serde_json::to_value(&locked.parked.assembled.as_ref().unwrap().response).unwrap();
    let joined = "/choices/0/message/function_call/arguments";
    assert_eq!(response.pointer(joined).unwrap(), "{}");
}

#[tokio::test]
async fn broken_audio_keeps_report_and_done() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let audio = EARLY.replace(TEXT, r#""audio":{"data":"A","transcript":"paid"}"#);
    let request = ChatRequest::parse(ASK.as_bytes()).unwrap();
    let unpriced = UPDATE.replace(r#""cost":0"#, r#""cost":null"#);
    let upstream =
        stream::iter([Ok(format!("{audio}{STOP}{unpriced}\n\n{DONE}").into_bytes())]).boxed();
    let frames: Vec<_> = direct(&server, upstream, &request, "openai")
        .try_collect()
        .await
        .unwrap();
    assert_eq!(frames.len(), 4);
    assert!(str::from_utf8(&frames[0]).unwrap().contains(r#""audio""#));
    assert!(
        str::from_utf8(&frames[1])
            .unwrap()
            .contains(r#""finish_reason":"stop""#)
    );
    let closing: Closing = serde_json::from_slice(&frames[2][6..]).unwrap();
    assert_eq!(closing.usage.total_tokens, 7);
    assert_eq!(closing.usage.cost, Some(Decimal::new(125, 4)));
    assert!(closing.usage.completion_tokens_details.is_none());
    assert_eq!(frames[3].as_ref(), DONE.as_bytes());
}
