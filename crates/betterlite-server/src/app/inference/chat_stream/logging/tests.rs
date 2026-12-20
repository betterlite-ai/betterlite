#![cfg(test)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use betterlite_core::cost::recording::PortFailure;
use betterlite_logging::logging_state::parked_stream::ParkedAssembled;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use super::{ChatRequestLogging, LoggedRequest};
use crate::app::inference::chat_stream::tests::{Counted, booted, config, logging_state};
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
use crate::proxy_logging::deferred_stream::RequestParking;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;
use crate::stream_cleanup::ports::RequestLogging as _;

struct FreeCost;

impl ResponseCostService for FreeCost {
    fn completion_cost(&self, _request: &ResponseCostRequest<'_>) -> Result<Decimal, PortFailure> {
        Ok(Decimal::ZERO)
    }
}

// one request's logging object shared by the ports and the parking B10334 arms
fn parked_logging(
    server: &Arc<ServerState>,
    runs: Option<&Arc<AtomicUsize>>,
    assembled: bool,
) -> (ChatRequestLogging, Arc<RequestParking>) {
    let mut state = logging_state();
    if let Some(counter) = runs {
        state.parked.on_complete = Some(Arc::new(Counted(Arc::clone(counter))));
    }
    if assembled {
        state.parked.assembled = Some(ParkedAssembled {
            response: Json::Null,
            cache_hit: Some(false),
        });
    }
    let shared = Arc::new(Mutex::new(state));
    let parking = Arc::new(RequestParking {
        state: Arc::clone(&shared),
        parked_job: Mutex::new(None),
        costs: Arc::new(FreeCost),
        tasks: TaskTracker::new(),
    });
    let logging = ChatRequestLogging {
        logged: Some(LoggedRequest {
            state: shared,
            parking: Some(Arc::clone(&parking)),
            success: Arc::clone(&Slot::wiring(server).unwrap().success),
        }),
        tracker: TaskTracker::new(),
        now: SystemTime::now,
    };
    (logging, parking)
}

fn mark_edited(details: &mut JsonObject) {
    details.insert("edited".to_owned(), Json::Bool(true));
}

#[tokio::test]
async fn logging_edits_call_details() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (logging, parking) = parked_logging(&server, None, false);
    let data = JsonObject::new();
    logging.edit_call_details(&data, mark_edited);
    let details = logging.call_details(&data).expect("the request's details");
    assert_eq!(details.get("edited"), Some(&Json::Bool(true)));
    let held = parking.state.lock().unwrap().model_call_details.clone();
    assert_eq!(details, held);
    assert!(!logging.baseline_cache_active(&data));
    logging
        .invalidate_baseline(&data, "incomplete_response", true)
        .await
        .unwrap();
}

#[tokio::test]
async fn chat_logging_without_state() {
    let logging = ChatRequestLogging {
        logged: None,
        tracker: TaskTracker::new(),
        now: SystemTime::now,
    };
    let data = JsonObject::new();
    logging.edit_call_details(&data, mark_edited);
    assert_eq!(logging.call_details(&data), None);
    assert!(!logging.deferred_logging_armed(&data));
    logging.fire_deferred_logging(&data);
    let chunk: JsonObject = serde_json::from_str(r#"{"id":"c1","choices":[]}"#).unwrap();
    let partial = logging.assemble_partial(&data, &[chunk], None).await;
    assert_eq!(partial.unwrap(), None);
    logging
        .dispatch_success(&data, JsonObject::new())
        .await
        .unwrap();
}

#[rstest]
#[case::nothing_parked(false, false, false)]
#[case::args_without_callback(false, true, false)]
#[case::callback_without_args(true, false, false)]
#[case::both_parked(true, true, true)]
#[tokio::test]
async fn deferred_logging_needs_both(
    #[case] armed: bool,
    #[case] assembled: bool,
    #[case] expected: bool,
) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let runs = Arc::new(AtomicUsize::new(0));
    let callback = armed.then_some(&runs);
    let (logging, _parking) = parked_logging(&server, callback, assembled);
    assert_eq!(logging.deferred_logging_armed(&JsonObject::new()), expected);
}

#[tokio::test]
async fn fire_runs_parked_completion() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let runs = Arc::new(AtomicUsize::new(0));
    let (logging, parking) = parked_logging(&server, Some(&runs), true);
    logging.fire_deferred_logging(&JsonObject::new());
    parking.tasks.close();
    parking.tasks.wait().await;
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(parking.state.lock().unwrap().parked.assembled.is_none());
}

// an audio delta with no expiry expires an hour after the clock the stream's logging was handed
const AUDIO_CHUNK: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":7,"model":"m","choices":[{"index":0,"delta":{"content":"A","audio":{"data":"YQ==","transcript":"hi"}}}]}"#;

#[tokio::test]
async fn assembly_reads_the_passed_clock() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (mut logging, _parking) = parked_logging(&server, None, false);
    logging.now = || {
        UNIX_EPOCH
            .checked_add(Duration::from_secs(1_000_000_000))
            .unwrap()
    };
    let chunk: JsonObject = serde_json::from_str(AUDIO_CHUNK).unwrap();
    let assembled = logging
        .assemble_partial(&JsonObject::new(), &[chunk], None)
        .await;
    let text = serde_json::to_string(&assembled.unwrap().unwrap()).unwrap();
    assert!(text.contains(r#""expires_at":1000003600"#), "{text}");
}
