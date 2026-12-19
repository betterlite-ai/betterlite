#![cfg(test)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::assembled::FINAL_STREAM_DISPATCH_MARKER;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset};
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use super::{StreamEnd, finish_stream};
use crate::app::inference::chat_stream::items::{UpstreamItems, upstream_items};
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, LoggedRequest};
use crate::app::inference::chat_stream::snapshot::ChunkLog;
use crate::app::inference::chat_stream::tests::{
    Counted, CountedRelease, FIRST, LAST, booted, caller, config, logging_state,
};
use crate::routes::completions::streaming::chunks::Origin;
use crate::sse_data_generator::types::CleanupOutcome;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;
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
    log.stream.lock().unwrap().messages = messages;
    for chunk in chunks {
        log.stream
            .lock()
            .unwrap()
            .chunks
            .push(serde_json::from_str(chunk).unwrap());
    }
    let logging = Arc::new(ChatRequestLogging {
        logged: Some(LoggedRequest {
            state: Arc::clone(&state),
            parking: None,
            success: Arc::new(success),
        }),
        tracker: tracker.clone(),
    });
    let end = StreamEnd {
        logging,
        log,
        request_data: JsonObject::new(),
        tracker,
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
    let locked = state.lock().unwrap();
    let assembled = locked.parked.assembled.as_ref()?;
    Some((assembled.response.clone(), assembled.cache_hit))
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
#[case::armed(true)]
#[case::unarmed(false)]
#[tokio::test]
async fn end_of_stream_error_skips(#[case] armed: bool) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let run = ended(&server, armed, &[], None);
    let upstream = [FIRST, "data: {\"error\":{\"message\":\"m\"}}\n\n"]
        .map(|text| Ok(text.as_bytes().to_vec()));
    let items: Vec<_> = upstream_items(UpstreamItems {
        upstream: stream::iter(upstream).boxed(),
        model: "chat".to_owned(),
        include_usage: false,
        origin: Origin::Bedrock,
        executor: Arc::clone(&server.executor),
        hidden: JsonObject::new(),
        end: StreamEnd {
            logging: Arc::clone(&run.end.logging),
            log: run.end.log.clone(),
            request_data: JsonObject::new(),
            tracker: run.end.tracker.clone(),
        },
    })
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
        logging: Arc::clone(&run.end.logging),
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
    let upstream = [FIRST, LAST].map(|text| Ok(text.as_bytes().to_vec()));
    let items = upstream_items(UpstreamItems {
        upstream: stream::iter(upstream).boxed(),
        model: "chat".to_owned(),
        include_usage: false,
        origin: Origin::Bedrock,
        executor: Arc::clone(&server.executor),
        hidden: JsonObject::new(),
        end: StreamEnd {
            logging: Arc::clone(&run.end.logging),
            log: run.end.log.clone(),
            request_data: JsonObject::new(),
            tracker: run.end.tracker.clone(),
        },
    });
    let collected: Vec<_> = timeout(Duration::from_secs(5), items.collect())
        .await
        .expect("the items end with the upstream");
    drained(&run.end).await;
    assert_eq!(collected.len(), 2, "{collected:?}");
    assert!(dispatched(&run.state));
}
