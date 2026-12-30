use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_http_fixture::{reply::reply, server::serve};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::stream::chunk::Chunk;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use futures_util::{FutureExt as _, StreamExt as _, TryStreamExt as _};
use rstest::rstest;
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use super::relay_fixture::{
    EARLY, STOP, UPDATE, assert_fallback_details, assert_visible, last_chunk, logged_end,
    source_for,
};
use super::{
    ChunkLog, DONE, FIRST, LAST, WITH_USAGE, booted, config, item_source, priced_items, sse,
};
use crate::routes::chat::call_hooks::tests::{exchanged, posted};
use crate::routes::chat::chat_routes_with_call_id;
use crate::routes::chat::streaming::items::upstream_items;
use crate::sse_data_generator::types::StreamSnapshot as _;
use crate::stream_chunks::StreamItem;
use crate::stream_cleanup::ports::RequestLogging as _;

type Pause = (oneshot::Sender<()>, mpsc::Receiver<()>);
static ASSEMBLY_PAUSE: Mutex<Option<Pause>> = Mutex::new(None);

fn paused_clock() -> SystemTime {
    let pause = ASSEMBLY_PAUSE.lock().unwrap().take();
    if let Some((started, release)) = pause {
        started.send(()).unwrap();
        release.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    SystemTime::now()
}

#[tokio::test]
async fn deployment_assembly_runs_on_the_tracker() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let tracker = TaskTracker::new();
    let mut source = item_source(&server, sse(&[FIRST, DONE]), &ChunkLog::default(), &tracker);
    Arc::get_mut(&mut source.end.logging).unwrap().now = paused_clock;
    source.include_usage = true;
    let request = ChatRequest::parse(WITH_USAGE.as_bytes()).unwrap();
    let selection = Some((0, Arc::clone(&source.counter), SystemTime::now()));
    let deployment = server.executor.deployments.first().unwrap();
    let (items, _billing) =
        priced_items(source, deployment, Arc::clone(&server), &request, selection);
    let (started, running) = oneshot::channel();
    let (release, proceed) = mpsc::sync_channel(1);
    *ASSEMBLY_PAUSE.lock().unwrap() = Some((started, proceed));
    let collector = TaskTracker::new();
    let collecting = collector.spawn(items.try_collect::<Vec<_>>());

    timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap();
    tracker.close();
    let active = tracker.len();
    let waiting = tracker.wait().now_or_never().is_none();
    release.send(()).unwrap();

    assert_eq!(active, 1);
    assert!(waiting);
    assert_eq!(collecting.await.unwrap().unwrap().len(), 3);
    tracker.wait().await;
}

#[derive(Deserialize)]
struct Closing {
    model: String,
    usage: Usage,
    system_fingerprint: Option<String>,
    service_tier: Option<String>,
}

#[rstest]
#[case::openai(
    false,
    "openai/gpt-4o-mini",
    "model-router",
    "gpt-4o-mini",
    "gpt-4o-mini"
)]
#[case::azure_generator(false, "azure/production", "model-router", "up", "production")]
#[case::azure_bare(true, "azure/production", "model-router", "up", "production")]
#[case::alias_generator(false, "azure/production", "chat", "chat", "chat")]
#[case::alias_bare(true, "azure/production", "chat", "chat", "chat")]
#[tokio::test]
async fn router_path_keeps_served_model(
    #[case] bare: bool,
    #[case] deployment: &str,
    #[case] group: &str,
    #[case] original: &str,
    #[case] rebuilt: &str,
) {
    let request = path_request(group);
    let body = model_stream(bare, deployment, group, request, (STOP, DONE)).await;
    assert_frame_models(&body, original, rebuilt, original);
}

#[rstest]
#[case::generator(false)]
#[case::bare(true)]
#[tokio::test]
async fn router_body_keeps_wrapper(#[case] bare: bool) {
    let group = "model-router";
    let request = posted("/v1/chat/completions", &WITH_USAGE.replace("chat", group));
    let body = model_stream(bare, "azure/production", group, request, (STOP, DONE)).await;
    assert_frame_models(&body, "up", "production", "up");
}

#[rstest]
#[case::generator_done(false, DONE)]
#[case::generator_eof(false, "")]
#[case::bare_done(true, DONE)]
#[case::bare_eof(true, "")]
#[tokio::test]
async fn router_stop_uses_wrapper_model(#[case] bare: bool, #[case] end: &str) {
    let group = "model-router";
    let request = path_request(group);
    let body = model_stream(bare, "azure/production", group, request, ("", end)).await;
    assert_frame_models(&body, "up", "production", "production");
}

fn path_request(group: &str) -> Request<Body> {
    posted(
        &format!("/openai/deployments/{group}/chat/completions"),
        r#"{"messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#,
    )
}

async fn model_stream(
    bare: bool,
    deployment: &str,
    group: &str,
    request: Request<Body>,
    (stop, end): (&str, &str),
) -> String {
    let frames = format!("{FIRST}{EARLY}{stop}{end}").replace("gpt-4o-mini", "up");
    let answer = reply("200 OK", &[("content-type", "text/event-stream")], &frames);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let yaml = config(&upstream.address.to_string(), "")
        .replace("model_name: chat", &format!("model_name: {group}"))
        .replace("openai/gpt-4o-mini", deployment);
    let (app, state) = booted(&yaml).await;
    let router = if bare {
        chat_routes_with_call_id(state.chat_calls().unwrap(), false).unwrap()
    } else {
        app
    };
    let response = exchanged(router, request, upstream).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    response.body
}

fn assert_frame_models(body: &str, original: &str, rebuilt: &str, stop: &str) {
    let data = body.strip_suffix(DONE).unwrap();
    let mut events = data.lines().filter_map(|line| line.strip_prefix("data: "));
    let report: Closing = serde_json::from_str(events.next_back().unwrap()).unwrap();
    let chunks: Vec<Chunk> = events
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].choices[0].delta.content.as_deref(), Some("good"));
    assert_eq!(chunks[0].model, original);
    assert_eq!(chunks[1].choices[0].delta.content.as_deref(), Some("paid"));
    assert_eq!(chunks[1].model, rebuilt);
    assert!(chunks[1].usage.is_none());
    assert_eq!(chunks[2].choices[0].finish_reason.as_deref(), Some("stop"));
    assert_eq!(chunks[2].model, stop);
    assert_eq!(report.model, rebuilt);
    assert_eq!(report.usage.cost, Some(Decimal::new(125, 4)));
}

async fn billed_usage(frames: &[&str]) -> Closing {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let log = ChunkLog::default();
    let mut source = item_source(&server, sse(frames), &log, &TaskTracker::new());
    source.include_usage = true;
    let request = ChatRequest::parse(WITH_USAGE.as_bytes()).unwrap();
    let selection = Some((0, Arc::clone(&source.counter), SystemTime::now()));
    let deployment = server.executor.deployments.first().unwrap();
    let (items, _billing) =
        priced_items(source, deployment, Arc::clone(&server), &request, selection);
    let collected: Vec<_> = items.try_collect().await.unwrap();
    let StreamItem::Chunk(closing) = collected.last().unwrap() else {
        panic!("missing closing usage")
    };
    serde_json::from_slice(&serde_json::to_vec(&closing.body).unwrap()).unwrap()
}

const BILLING_AUDIO: &str = concat!(
    r#"data: {"id":"c","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","#,
    r#""choices":[{"index":0,"delta":{"audio":{"data":"A","transcript":"paid"}}}],"usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6,"cost":0.0125}}"#,
    "\n\n"
);
const BILLING_UPDATE: &str = concat!(
    r#"data: {"id":"c","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","#,
    r#""choices":[],"service_tier":"flex","usage":{"prompt_tokens":4,"completion_tokens":3,"total_tokens":7,"cost":null}}"#,
    "\n\n"
);

#[tokio::test]
async fn billed_audio_failure_uses_reported_totals() {
    let closing = billed_usage(&[BILLING_AUDIO, LAST, BILLING_UPDATE, DONE]).await;
    assert_eq!(closing.usage.total_tokens, 7);
    assert_eq!(closing.usage.cost, Some(Decimal::new(125, 4)));
    assert!(closing.usage.completion_tokens_details.is_none());
}

#[rstest]
#[case::absent("")]
#[case::null(r#""prompt_tokens":null,"#)]
#[tokio::test]
async fn billed_audio_failure_normalizes_partial_reports(#[case] prompt: &str) {
    let stop = STOP.replace(r#""created":7"#, r#""created":7,"service_tier":"priority""#);
    let late = BILLING_UPDATE.replace(
        r#""prompt_tokens":4,"completion_tokens":3,"total_tokens":7,"cost":null"#,
        &format!(r#"{prompt}"completion_tokens":3,"reasoning_tokens":1,"cache_read_input_tokens":3,"cost":0.025"#),
    );
    let closing = billed_usage(&[BILLING_AUDIO, &stop, &late, DONE]).await;
    assert_fallback_details(&closing.usage);
    assert_eq!(closing.service_tier, None);
}

#[tokio::test]
async fn billed_closing_usage_takes_metadata_from_content_and_stop() {
    let content = FIRST.replace(
        r#""created":7"#,
        r#""created":7,"system_fingerprint":"fp1","usage":{"cost":0.0125}"#,
    );
    let stop = LAST
        .replace(r#""created":7"#, r#""created":7,"service_tier":"priority""#)
        .replace(r#""content":"bye""#, "");
    let update = BILLING_UPDATE.replace(r#""cost":null"#, r#""cost":0.025"#);
    let closing = billed_usage(&[&content, &stop, &update, DONE]).await;
    assert_eq!(closing.system_fingerprint, None);
    assert_eq!(closing.service_tier.as_deref(), Some("priority"));
    assert_eq!(closing.usage.cost, Some(Decimal::new(25, 3)));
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

fn check_billed_tier(state: &Mutex<LoggingState>, expected: &str) {
    let locked = state.lock().unwrap();
    let billed = serde_json::to_value(&locked.parked.assembled.as_ref().unwrap().response).unwrap();
    assert_eq!(billed.pointer("/usage/cost").unwrap().to_string(), expected);
    assert_eq!(billed.get("service_tier").unwrap(), "priority");
}
