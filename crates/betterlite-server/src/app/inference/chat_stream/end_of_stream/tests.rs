#![cfg(test)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_cache::configuration::cache::Backend;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::assembled::FINAL_STREAM_DISPATCH_MARKER;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use chrono::{DateTime, FixedOffset};
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use super::{StreamEnd, finish_stream};
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, LoggedRequest};
use crate::app::inference::chat_stream::snapshot::ChunkLog;
use crate::app::inference::chat_stream::tests::{
    Counted, CountedRelease, DONE, FIRST, LAST, USAGE, booted, caller, config, logging_state,
};
use crate::app::inference::response_cache::step::{AttemptInput, CallTarget, ResponseCacheStep};
use crate::app::inference::response_cache::tests::memory_cache;
use crate::cache_routes::live::LiveCache;
use crate::routes::chat::streaming::items::{UpstreamItems, upstream_items};
use crate::sse_data_generator::types::{CleanupOutcome, ItemStream};
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;
use crate::stream_chunks::StreamItem;
use crate::stream_cleanup::cleanup::DisconnectCleanup;

const USAGE_ONLY: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":7,"model":"m","service_tier":5,"choices":[],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#;

// the server's success clock, counted, so a second success run shows up
struct CountedClock {
    inner: Arc<dyn SuccessClock>,
    reads: Arc<AtomicUsize>,
}

impl SuccessClock for CountedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.now()
    }
}

struct Ended {
    end: StreamEnd,
    state: Arc<Mutex<LoggingState>>,
    reads: Arc<AtomicUsize>,
}

fn ended(
    server: &Arc<ServerState>,
    armed: bool,
    chunks: &[&str],
    messages: Option<Vec<Json>>,
) -> Ended {
    let wiring = Slot::wiring(server).unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let success = OwnedSuccessHandler {
        clock: Arc::new(CountedClock {
            inner: Arc::clone(&wiring.success.clock),
            reads: Arc::clone(&reads),
        }),
        ..(*wiring.success).clone()
    };
    let mut logged = logging_state();
    if armed {
        logged.parked.on_complete = Some(Arc::new(Counted::default()));
    }
    let state = Arc::new(Mutex::new(logged));
    let tracker = TaskTracker::new();
    let log = ChunkLog::default();
    let mut collected = log.stream.lock().unwrap();
    collected.messages = messages;
    for chunk in chunks {
        collected.chunks.push(serde_json::from_str(chunk).unwrap());
    }
    drop(collected);
    let logging = Arc::new(ChatRequestLogging {
        logged: Some(LoggedRequest {
            state: Arc::clone(&state),
            parking: Some((Arc::clone(&server.chat_calls().unwrap().counter), None)),
            success: Arc::new(success),
        }),
        tracker: tracker.clone(),
        now: SystemTime::now,
    });
    let end = StreamEnd {
        logging,
        log,
        request_data: JsonObject::new(),
        tracker,
        cache: None,
        failure: None,
    };
    Ended { end, state, reads }
}

fn chunk_text(frame: &str) -> &str {
    frame.trim().strip_prefix("data: ").unwrap()
}

async fn drained(end: &StreamEnd) {
    end.tracker.close();
    end.tracker.wait().await;
}

fn dispatched(state: &Mutex<LoggingState>) -> bool {
    let locked = state.lock().unwrap();
    locked.model_call_details.get(FINAL_STREAM_DISPATCH_MARKER) == Some(&Json::Bool(true))
}

fn parked(state: &Mutex<LoggingState>) -> Option<(Json, Option<bool>)> {
    state
        .lock()
        .unwrap()
        .parked
        .assembled
        .as_ref()
        .map(|assembled| (assembled.response.clone(), assembled.cache_hit))
}

#[tokio::test]
async fn end_of_stream_armed_parks() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let run = ended(&server, true, &[chunk_text(FIRST), chunk_text(LAST)], None);
    finish_stream(&run.end).await;
    drained(&run.end).await;
    let (response, cache_hit) = parked(&run.state).expect("the parked response");
    assert_eq!(cache_hit, Some(false));
    let Json::Object(fields) = response else {
        panic!("the assembled response is an object");
    };
    assert_eq!(fields.get("id"), Some(&Json::Text("c1".to_owned())));
    assert!(fields.contains_key("choices"), "{fields:?}");
    assert!(!dispatched(&run.state));
    assert_eq!(run.reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn end_of_stream_unarmed_logs() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let run = ended(&server, false, &[chunk_text(FIRST), chunk_text(LAST)], None);
    finish_stream(&run.end).await;
    drained(&run.end).await;
    assert!(dispatched(&run.state));
    assert!(parked(&run.state).is_none());
}

#[tokio::test]
async fn end_of_stream_failure_sums() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let run = ended(&server, true, &[USAGE_ONLY], None);
    finish_stream(&run.end).await;
    drained(&run.end).await;
    let (response, _) = parked(&run.state).expect("the parked usage");
    let Json::Object(fields) = response else {
        panic!("the summed usage is an object");
    };
    assert_eq!(fields.keys().collect::<Vec<_>>(), ["usage"]);
    let Some(Json::Object(usage)) = fields.get("usage") else {
        panic!("the usage is an object: {fields:?}");
    };
    let total: Json = serde_json::from_str("5").unwrap();
    assert_eq!(usage.get("total_tokens"), Some(&total));
}

#[rstest]
#[case::assembled(true)]
#[case::failed_job(false)]
#[tokio::test]
async fn cache_only_complete_answers(#[case] complete: bool) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let cache = memory_cache();
    *server.shared.response_cache.held.write().unwrap() = Some(LiveCache {
        cache: Arc::clone(&cache),
        redis: RedisOverrides::default(),
    });
    let step = ResponseCacheStep::new(&server).unwrap();
    let data = serde_json::from_str(
        r#"{"model":"chat","messages":[],"stream":true,"cache_key":"stream-answer"}"#,
    )
    .unwrap();
    let chunks = [FIRST, LAST, USAGE].map(chunk_text);
    let mut run = ended(&server, true, &chunks, None);
    run.end.cache = step.begin(AttemptInput {
        call_type: CachingSupportedCallType::Acompletion,
        target: CallTarget::Direct { model: "chat" },
        data: &data,
        logging: None,
    });
    assert!(run.end.cache.is_some());
    if !complete {
        Arc::get_mut(&mut run.end.logging).unwrap().now = || panic!("assembly failed");
    }
    finish_stream(&run.end).await;
    drained(&run.end).await;
    server.shared.cache_writes.wait_idle().await;
    let Backend::Memory(memory) = &cache.backend else {
        panic!("expected a local cache");
    };
    let stored = memory.operations.get_cache("stream-answer").unwrap();
    assert_eq!(stored.is_some(), complete);
    let (response, _) = parked(&run.state).unwrap();
    let body = serde_json::to_value(response).unwrap();
    assert_eq!(body.pointer("/usage/total_tokens").unwrap(), 5_i64);
    assert_eq!(body.get("choices").is_some(), complete);
}

// the openai deployment's frames read into items that end through this run's end of stream
fn run_items(server: &ServerState, end: &StreamEnd, frames: [&str; 2]) -> ItemStream {
    let upstream = frames.map(|text| Ok(text.as_bytes().to_vec()));
    let source = UpstreamItems {
        upstream: stream::iter(upstream).boxed(),
        model: "chat".to_owned(),
        include_usage: false,
        counter: Arc::clone(&server.chat_calls().unwrap().counter),
        executor: Arc::clone(&server.executor),
        hidden: JsonObject::new(),
        end: StreamEnd {
            logging: Arc::clone(&end.logging),
            log: end.log.clone(),
            request_data: JsonObject::new(),
            tracker: end.tracker.clone(),
            cache: None,
            failure: None,
        },
    };
    upstream_items(source, server.executor.deployments.first().unwrap())
}

#[rstest]
#[case::armed(true)]
#[case::unarmed(false)]
#[tokio::test]
async fn end_of_stream_error_skips(#[case] armed: bool) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let run = ended(&server, armed, &[], None);
    let failed = "data: {\"error\":{\"message\":\"m\"}}\n\n";
    let items: Vec<_> = run_items(&server, &run.end, [FIRST, failed])
        .collect()
        .await;
    drained(&run.end).await;
    assert!(items.last().is_some_and(Result::is_err), "{items:?}");
    assert!(parked(&run.state).is_none());
    assert!(!dispatched(&run.state));
}

#[tokio::test]
async fn end_of_stream_drop_bills_once() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let run = ended(&server, false, &[chunk_text(FIRST), chunk_text(LAST)], None);
    finish_stream(&run.end).await;
    let tracker = TaskTracker::new();
    let released = Arc::new(AtomicUsize::new(0));
    let cleanup = DisconnectCleanup {
        logging: Arc::<ChatRequestLogging>::clone(&run.end.logging),
        slots: Arc::new(CountedRelease(Arc::clone(&released))),
        tracker: tracker.clone(),
        disable_streaming_logging: false,
    };
    drained(&run.end).await;
    let billed = run.reads.load(Ordering::SeqCst);
    assert!(dispatched(&run.state));
    cleanup
        .run_cleanup(CleanupOutcome {
            request: None,
            request_data: JsonObject::new(),
            key: caller(),
            response: Some(Arc::new(run.end.log.clone())),
            stream_completed: false,
            client_disconnected: true,
        })
        .await
        .unwrap();
    tracker.close();
    tracker.wait().await;
    assert_eq!(run.reads.load(Ordering::SeqCst), billed);
    // the success already logged owns the slot, so the disconnect neither bills again nor releases it
    assert_eq!(released.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn end_of_stream_counts_prompt() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let messages: Vec<Json> = serde_json::from_str(
        r#"[{"role":"user","content":"one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen"}]"#,
    )
    .unwrap();
    let chunks = [chunk_text(FIRST), chunk_text(LAST)];
    let run = ended(&server, true, &chunks, Some(messages));
    finish_stream(&run.end).await;
    drained(&run.end).await;
    let (response, _) = parked(&run.state).expect("the parked response");
    let Json::Object(fields) = response else {
        panic!("the assembled response is an object");
    };
    let Some(Json::Object(usage)) = fields.get("usage") else {
        panic!("the assembled usage: {fields:?}");
    };
    let Some(Json::Number(prompt)) = usage.get("prompt_tokens") else {
        panic!("the prompt token count: {usage:?}");
    };
    assert!(prompt.as_u64().is_some_and(|count| count > 12), "{usage:?}");
}

#[tokio::test]
async fn end_of_stream_no_done_logs() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let run = ended(&server, false, &[], None);
    let items = run_items(&server, &run.end, [FIRST, LAST]);
    let collected: Vec<_> = timeout(Duration::from_secs(5), items.collect())
        .await
        .expect("the items end with the upstream");
    drained(&run.end).await;
    assert_eq!(collected.len(), 3, "{collected:?}");
    assert!(collected.iter().all(Result::is_ok));
    assert!(dispatched(&run.state));
}

#[tokio::test]
async fn done_uses_the_latest_finish_reason_after_content() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let run = ended(&server, true, &[], None);
    let first = FIRST.replace(r#""finish_reason":null"#, r#""finish_reason":"stop""#);
    let second = LAST.replace(r#""finish_reason":"stop""#, r#""finish_reason":"length""#);
    let tail = format!("{second}{DONE}data: invalid\n\n");
    let items: Vec<_> = run_items(&server, &run.end, [&first, &tail])
        .collect()
        .await;
    let [
        Ok(StreamItem::Chunk(opening)),
        Ok(StreamItem::Chunk(continued)),
        Ok(StreamItem::Chunk(stop)),
    ] = items.as_slice()
    else {
        panic!("expected two content frames and one stop: {items:?}");
    };
    let content = serde_json::to_string(&[&opening.body, &continued.body]).unwrap();
    assert!(content.contains(r#""content":"good""#));
    assert!(content.contains(r#""content":"bye""#));
    assert!(!content.contains("finish_reason"));
    let terminal = serde_json::to_value(&stop.body).unwrap();
    assert_eq!(terminal["choices"][0]["finish_reason"], "length");
    let (response, _) = parked(&run.state).unwrap();
    let assembled = serde_json::to_value(response).unwrap();
    assert_eq!(assembled["choices"][0]["message"]["content"], "goodbye");
    assert_eq!(assembled["choices"][0]["finish_reason"], "length");
}
