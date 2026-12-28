#![cfg(test)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::http::StatusCode;
use betterlite_http::error::HttpError;
use betterlite_http_fixture::reply::reply;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::parked_stream::{ParkedArgs, StreamCompletion};
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamWork;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::stream::SseParser;
use betterlite_streaming::stream_chunk_shaping::records::JsonObject as HiddenParams;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::cost::{
    CostError, CostInput, StreamLogging, stamp_usage_cost,
};
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use rstest::rstest;
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio_util::task::TaskTracker;

use super::{UpstreamItems, next_batch, provider_failure, upstream_items};
use crate::app::inference::chat_stream::{
    end_of_stream::StreamEnd,
    logged_request,
    logging::ChatRequestLogging,
    snapshot::ChunkLog,
    tests::{DONE, booted, config},
};
use crate::routes::chat::streaming::{
    relay::relay_bytes,
    tests::bedrock_exchange,
};
use crate::routes::completions::streaming::chunks::{Origin, ProviderOrigin};
use crate::server::error::STREAM_FAILURE_MESSAGE;
use crate::sse_data_generator::types::StreamSnapshot as _;
use crate::sse_data_generator::types::{FailureKind, FailureParam, FailureType, StreamFailure};
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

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
    let origin = if provider == "bedrock" {
        Origin::Bedrock
    } else {
        Origin::Provider(ProviderOrigin::new(provider))
    };
    let body = ChatRequest::parse(request.as_bytes()).unwrap();
    let upstream = stream::iter([
        Ok(EARLY.as_bytes().to_vec()),
        Ok(format!("{STOP}{tail}").into_bytes()),
    ])
    .boxed();
    let mut frames: Vec<_> = relay_bytes(upstream, &body, origin, Arc::clone(&server.executor))
        .map_ok(|bytes| String::from_utf8(bytes.to_vec()).unwrap())
        .try_collect()
        .await
        .unwrap();
    assert_eq!(frames.pop().as_deref(), Some(DONE));
    assert_visible(&frames, cost);
}

#[tokio::test]
async fn bedrock_runtime_preserves_price_through_later_counts() {
    let request = r#"{"model":"gateway-model","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#;
    let update = UPDATE.replace(r#""cost":0"#, r#""cost":null"#);
    let content = EARLY.replace(r#""role":"assistant","#, "");
    let events = format!("{content}{STOP}{update}\n\n{DONE}");
    let response = reply("200 OK", &[("content-type", "text/event-stream")], &events);
    let (status, _, text, _) =
        bedrock_exchange("bedrock/chat_completions/test", request, response).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let mut frames: Vec<_> = text.split_terminator("\n\n").map(str::to_owned).collect();
    assert_eq!(frames.pop().as_deref(), Some("data: [DONE]"));
    assert_visible(&frames, Some("0.0125"));
    assert!(frames[0].contains(r#""role":"assistant""#));
    assert!(frames[2].contains(r#""total_tokens":7"#));
}

struct Park;

impl StreamCompletion for Park {
    fn complete(&self, _: ParkedArgs) -> StreamWork {
        Box::pin(async {})
    }
}

fn logged_end(server: &Arc<ServerState>) -> (StreamEnd, Arc<Mutex<LoggingState>>) {
    let init = serde_json::from_str(r#"{"model":"gpt-4o-mini","call_type":"acompletion","start_time":"2026-02-01T00:00:00+00:00","litellm_call_id":"priced","function_id":"chat","stream":true}"#).unwrap();
    let mut context = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut context,
        settings: CorrelationSettings::default(),
    };
    let mut logging = LoggingState::new(
        init,
        setup,
        &server.executor.redactor,
        || String::from("trace"),
        || Duration::ZERO,
    )
    .unwrap();
    logging.parked.on_complete = Some(Arc::new(Park));
    let state = Arc::new(Mutex::new(logging));
    let tracker = TaskTracker::new();
    let end = StreamEnd {
        logging: Arc::new(ChatRequestLogging {
            logged: logged_request(server, Some(&state), None).unwrap(),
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
    let source = UpstreamItems {
        upstream: stream::iter(input).boxed(),
        model: String::from("chat"),
        include_usage,
        executor: Arc::clone(&server.executor),
        hidden: JsonObject::new(),
        end,
    };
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
    assert_eq!(collected.chunks.len(), if tail == UPDATE {4} else {3});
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
    let events = format!("{EARLY}{DONE}{UPDATE}\n\n");
    let mut upstream = stream::iter([Ok(events.into_bytes())]).boxed();
    let mut parser = SseParser::default();
    let batch = next_batch(&mut upstream, &mut parser, false).await.unwrap();
    assert!(batch.finished);
    assert_eq!(
        batch.events,
        [EARLY.trim().strip_prefix("data: ").unwrap().as_bytes()]
    );
}

fn source_for(server: &Arc<ServerState>, end: StreamEnd, frames: Vec<Result<Vec<u8>, HttpError>>) -> UpstreamItems {
    UpstreamItems {
        upstream: stream::iter(frames).boxed(),
        model: String::from("chat"),
        include_usage:true,
        executor: Arc::clone(&server.executor),
        hidden:JsonObject::new(),
        end,
    }
}

#[rstest]
#[case::disconnect(false)]
#[case::provider_error(true)]
#[tokio::test]
async fn partial_stream_keeps_the_private_price(#[case] read_error:bool) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (end, _state) = logged_end(&server);
    let log = end.log.clone();
    let failure = b"data: {\"error\":{\"message\":\"failed\"}}\n\n".to_vec();
    let source=source_for(&server,end,vec![Ok(EARLY.as_bytes().to_vec()),Ok(failure)]);
    let mut output=upstream_items(source, server.executor.deployments.first().unwrap());
    let StreamItem::Chunk(first)=output.next().await.unwrap().unwrap() else { panic!("missing content") };
    assert!(!first.body.contains_key("usage"));
    if read_error {
        output.next().await.unwrap().unwrap_err();
        assert!(output.next().await.is_none());
    }
    drop(output);
    let logged=serde_json::to_value(log.collected().chunks).unwrap();
    assert_eq!(logged.pointer("/0/usage/cost").unwrap().to_string(),"0.0125");
    assert_eq!(logged.pointer("/0/usage/total_tokens").unwrap(),6);
    assert_eq!(logged.as_array().unwrap().len(),1);
}

#[rstest]
#[case::header("", "0.123")]
#[case::body_zero(r#","cost":0"#, "0")]
#[tokio::test]
async fn private_header_is_only_a_fallback(#[case] body: &str, #[case] expected:&str) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (end, state) = logged_end(&server);
    let log = end.log.clone();
    let priced = EARLY.replace(r#","cost":0.0125"#,body);
    let stopped = STOP.replace(r#""created":7"#,r#""created":7,"service_tier":"priority""#);
    let mut source=source_for(&server,end,vec![Ok(format!("{priced}{stopped}{DONE}").into_bytes())]);
    source.hidden=serde_json::from_str(r#"{"additional_headers":{"llm_provider-x-litellm-response-cost":"0.123"}}"#).unwrap();
    let items:Vec<_>=upstream_items(source,server.executor.deployments.first().unwrap()).try_collect().await.unwrap();
    let StreamItem::Chunk(last)=items.last().unwrap() else {panic!("missing usage")};
    let closing=serde_json::to_value(&last.body).unwrap();
    assert_eq!(closing.pointer("/usage/cost").unwrap().to_string(),expected);
    assert!(closing.get("_hidden_params").is_none());
    let private=serde_json::to_value(log.collected().chunks).unwrap();
    assert_eq!(private.pointer("/2/_hidden_params/additional_headers/llm_provider-x-litellm-response-cost").unwrap(),"0.123");
    let locked=state.lock().unwrap();
    let billed=serde_json::to_value(&locked.parked.assembled.as_ref().unwrap().response).unwrap();
    assert_eq!(billed.pointer("/usage/cost").unwrap().to_string(),expected);
    assert_eq!(billed.get("service_tier").unwrap(),"priority");
}

#[rstest]
#[case::done(DONE)]
#[case::eof("")]
#[tokio::test]
async fn requested_estimate_closes_both_callers(#[case] tail:&str) {
    let (_app,server)=booted(&config("127.0.0.1:1","")).await;
    let (end,_state)=logged_end(&server);
    let text=EARLY.replace(r#","usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6,"cost":0.0125}"#,"");
    let data=format!("{text}{STOP}{tail}");
    let source=source_for(&server,end,vec![Ok(data.as_bytes().to_vec())]);
    let items:Vec<_>=upstream_items(source,server.executor.deployments.first().unwrap()).try_collect().await.unwrap();
    assert_eq!(items.len(),3);
    let StreamItem::Chunk(last)=items.last().unwrap() else {panic!("missing estimate")};
    let closing=serde_json::to_value(&last.body).unwrap();
    assert_eq!(closing.pointer("/usage/completion_tokens").unwrap(),1);
    assert!(closing.pointer("/usage/cost").is_none());
    let request=ChatRequest::parse(ASK.replace("[]",r#"[{"role":"user","content":"hi"}]"#).as_bytes()).unwrap();
    let upstream=stream::iter([Ok(data.into_bytes())]).boxed();
    let origin=Origin::Provider(ProviderOrigin::new("azure"));
    let frames:Vec<_>=relay_bytes(upstream,&request,origin,Arc::clone(&server.executor)).try_collect().await.unwrap();
    assert_eq!(frames.len(),4);
    let estimated:Closing=serde_json::from_slice(&frames[2][6..]).unwrap();
    assert_eq!(estimated.usage.completion_tokens,1);
    assert!(estimated.usage.prompt_tokens > 0);
    assert_eq!(frames[3].as_ref(),DONE.as_bytes());
}

#[rstest]
#[case::combined(r#","finish_reason":"stop""#)]
#[case::missing("")]
#[tokio::test]
async fn one_stop_precedes_the_price(#[case] finish:&str) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (end, _state) = logged_end(&server);
    let content=EARLY.replace(r#""index":0"#, &format!(r#""index":0{finish}"#));
    let source=source_for(&server,end,vec![Ok(content.into_bytes())]);
    let output:Vec<_>=upstream_items(source,server.executor.deployments.first().unwrap()).map_ok(|item| {
        let StreamItem::Chunk(chunk)= item else {panic!("missing chunk")};
        serde_json::to_string(&chunk.body).unwrap()
    }).try_collect().await.unwrap();
    assert_visible(&output,Some("0.0125"));
    assert!(!output[0].contains("finish_reason"));
}

#[tokio::test]
async fn timeout_after_stop_still_fails() {
    let (_app,server)=booted(&config("127.0.0.1:1","")).await;
    let (end,_state)=logged_end(&server);
    let source=source_for(&server,end,vec![Ok(format!("{EARLY}{STOP}").into_bytes()),Err(HttpError::Timeout)]);
    let mut items=upstream_items(source,server.executor.deployments.first().unwrap());
    items.next().await.unwrap().unwrap();
    items.next().await.unwrap().unwrap();
    items.next().await.unwrap().unwrap_err();
    assert!(items.next().await.is_none());
}

#[rstest]
#[case::openai_finished("openai/gpt-4o",STOP)]
#[case::azure_finished("azure/gpt-4o",STOP)]
#[case::early_read("openai/gpt-4o","")]
#[tokio::test]
async fn truncated_direct_response(#[case] model:&str, #[case] stop:&str) {
    let request = r#"{"model":"gateway-model","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#;
    let events=format!("{EARLY}{stop}missing");
    let mut response=reply("200 OK",&[("content-type","text/event-stream")],&events);
    response.truncate(response.len()-7);
    let (status,_,text,_)=bedrock_exchange(model,request,response).await;
    assert_eq!(status,StatusCode::OK,"{text}");
    assert_eq!(text.contains("[DONE]"), !stop.is_empty(),"{text}");
    assert_eq!(text.contains(r#""cost":0.0125"#),!stop.is_empty(),"{text}");
    assert_eq!(text.contains("error"),stop.is_empty(),"{text}");
}
