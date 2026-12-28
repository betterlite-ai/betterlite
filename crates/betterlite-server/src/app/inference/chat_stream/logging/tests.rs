#![cfg(test)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::app::inference::chat_stream::{
    assembly::priced_items,
    snapshot::ChunkLog,
    tests::{DONE, FIRST, WITH_USAGE, item_source, sse},
};
use betterlite_core::cost::recording::PortFailure;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_logging::logging_state::parked_stream::ParkedAssembled;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use futures_util::TryStreamExt as _;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;
use tokio::task::try_id;
use tokio_util::task::TaskTracker;

use super::{ChatRequestLogging, LoggedRequest};
use crate::app::inference::chat_stream::tests::{Counted, booted, config, logging_state};
use crate::guardrails::proxy_stream_wrapper::env::SharedRequestData;
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
use crate::proxy_logging::deferred_stream::RequestParking;
use crate::routing::routing_baselines;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;
use crate::stream_cleanup::ports::{CleanupError, RequestLogging as _};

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
        request_data: SharedRequestData(Arc::new(Mutex::new(RequestData::new()))),
        tasks: TaskTracker::new(),
    });
    let logging = ChatRequestLogging {
        logged: Some(LoggedRequest {
            state: shared,
            parking: Some((
                Arc::clone(&server.chat_calls().unwrap().counter),
                Some(Arc::clone(&parking)),
            )),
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

fn context_object(started_at: f64) -> JsonObject {
    let text = format!(
        r#"{{"capture":{{"scope":"autorouter-baseline:v3:scope","api_key":"hashed-key","session_id":"session-1","router_name":"auto-router","baseline_model":"claude-opus-4-5","model":"claude-opus-4-5","prices":{{"input_cost_per_token":0.000003}},"observation":{{"version":3,"request_id":"call-end","started_at":{started_at:?},"available_at":{started_at:?},"outcome":"uncertain","baseline_equivalent":false,"usage":null,"plan":null,"minimum_cache_tokens":0,"reason":"incomplete_response"}}}},"invalidated":null}}"#
    );
    serde_json::from_str(&text).unwrap()
}

fn seed_context(parking: &RequestParking, started_at: f64) {
    let mut state = parking.state.lock().unwrap();
    state.model_call_details.insert(
        routing_baselines::CONTEXT_KEY.to_owned(),
        Json::Object(context_object(started_at)),
    );
}

async fn seeded_logging(started_at: f64) -> (ChatRequestLogging, Arc<RequestParking>) {
    let server = booted(&config("127.0.0.1:1", "")).await.1;
    let (logging, parking) = parked_logging(&server, None, false);
    seed_context(&parking, started_at);
    (logging, parking)
}

fn capture_object(started_at: f64) -> JsonObject {
    let Some(Json::Object(capture)) = context_object(started_at).shift_remove("capture") else {
        panic!("the capture object");
    };
    capture
}

fn expected_capture(started_at: f64, available_at: Json, reason: &str) -> JsonObject {
    let mut capture = capture_object(started_at);
    let Some(Json::Object(observation)) = capture.get_mut("observation") else {
        panic!("the observation object");
    };
    observation.insert("available_at".to_owned(), available_at);
    observation.insert("reason".to_owned(), Json::Text(reason.to_owned()));
    capture
}

fn observation_of(parking: &RequestParking) -> Option<JsonObject> {
    let state = parking.state.lock().unwrap();
    let Some(Json::Text(text)) = state
        .model_call_details
        .get(routing_baselines::OBSERVATION_KEY)
    else {
        return None;
    };
    Some(serde_json::from_str(text).unwrap())
}

fn assert_invalidation_fields(
    observation: &JsonObject,
    original: &JsonObject,
    reason: &str,
) -> f64 {
    let Some(Json::Object(fields)) = observation.get("observation") else {
        panic!("the observation object");
    };
    let Some(Json::Object(original_fields)) = original.get("observation") else {
        panic!("the original observation object");
    };
    for (key, value) in original {
        if key != "observation" {
            assert_eq!(observation.get(key), Some(value), "{key}");
        }
    }
    assert_eq!(fields.get("started_at"), original_fields.get("started_at"));
    assert_eq!(
        fields.get("reason"),
        Some(&Json::Text(String::from(reason)))
    );
    let Some(Json::Number(available_at)) = fields.get("available_at") else {
        panic!("the available_at number");
    };
    available_at.as_f64().unwrap()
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
    assert!(observation_of(&parking).is_none());
}

#[rstest]
#[case::absent(None, false)]
#[case::null(Some(Json::Null), false)]
#[case::text(Some(Json::Text(String::from("context"))), false)]
#[case::list(Some(Json::List(Vec::new())), false)]
#[case::empty_object(Some(Json::Object(JsonObject::new())), true)]
#[case::invalidated_object(
    Some(Json::Object(JsonObject::from([(
        "invalidated".to_owned(),
        Json::Text(String::from("retried_request")),
    )]))),
    true
)]
#[tokio::test]
async fn baseline_cache_active_needs_an_object_context(
    #[case] context: Option<Json>,
    #[case] active: bool,
) {
    let server = booted(&config("127.0.0.1:1", "")).await.1;
    let (logging, parking) = parked_logging(&server, None, false);
    if let Some(value) = context {
        parking
            .state
            .lock()
            .unwrap()
            .model_call_details
            .insert(routing_baselines::CONTEXT_KEY.to_owned(), value);
    }
    assert_eq!(logging.baseline_cache_active(&JsonObject::new()), active);
}

#[tokio::test]
async fn chat_logging_without_state_ignores_baseline_cache() {
    let logging = ChatRequestLogging {
        logged: None,
        tracker: TaskTracker::new(),
        now: SystemTime::now,
    };
    let data = JsonObject::new();
    assert!(!logging.baseline_cache_active(&data));
    logging
        .invalidate_baseline(&data, "incomplete_response", true)
        .await
        .unwrap();
}

#[tokio::test]
async fn baseline_invalidation_publishes_an_uncertain_observation() {
    let future_started = 4_000_000_000.5_f64;
    let (logging, parking) = seeded_logging(future_started).await;
    let data = JsonObject::new();
    assert!(logging.baseline_cache_active(&data));
    logging
        .invalidate_baseline(&data, "retried_request", false)
        .await
        .unwrap();
    assert!(logging.baseline_cache_active(&data));
    let observation = observation_of(&parking).expect("the published observation");
    let expected = expected_capture(
        future_started,
        Json::Number(Number::from_f64(future_started).unwrap()),
        "retried_request",
    );
    assert_eq!(observation, expected);
    let state = parking.state.lock().unwrap();
    let Some(Json::Object(context)) = state.model_call_details.get(routing_baselines::CONTEXT_KEY)
    else {
        panic!("the context object");
    };
    assert_eq!(
        context.get("invalidated"),
        Some(&Json::Text(String::from("retried_request")))
    );
    assert_eq!(
        context.get("capture"),
        Some(&Json::Object(capture_object(future_started)))
    );
}

#[tokio::test]
async fn baseline_invalidation_uses_the_wall_clock_after_start() {
    let server = booted(&config("127.0.0.1:1", "")).await.1;
    let (logging, parking) = parked_logging(&server, None, false);
    seed_context(&parking, 100.5_f64);
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    logging
        .invalidate_baseline(&JsonObject::new(), "incomplete_response", true)
        .await
        .unwrap();
    let after = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let observation = observation_of(&parking).expect("the published observation");
    let original = capture_object(100.5_f64);
    let available = assert_invalidation_fields(&observation, &original, "incomplete_response");
    assert!(available >= before, "{available} < {before}");
    assert!(available <= after, "{available} > {after}");
}

#[tokio::test]
async fn baseline_invalidation_reads_the_injected_clock() {
    let server = booted(&config("127.0.0.1:1", "")).await.1;
    let (mut logging, parking) = parked_logging(&server, None, false);
    seed_context(&parking, 100.5_f64);
    logging.now = || UNIX_EPOCH.checked_add(Duration::from_secs(200)).unwrap();
    logging
        .invalidate_baseline(&JsonObject::new(), "incomplete_response", true)
        .await
        .unwrap();
    let observation = observation_of(&parking).expect("the published observation");
    let original = capture_object(100.5_f64);
    let available = assert_invalidation_fields(&observation, &original, "incomplete_response");
    assert!(available.mul_add(1.0_f64, -200.0_f64).abs() < f64::EPSILON);
}

#[tokio::test]
async fn repeated_baseline_invalidation_restarts_from_the_original_capture() {
    let future_started = 4_000_000_000.5_f64;
    let (logging, parking) = seeded_logging(future_started).await;
    let data = JsonObject::new();
    logging
        .invalidate_baseline(&data, "retried_request", false)
        .await
        .unwrap();
    logging
        .invalidate_baseline(&data, "incomplete_response", true)
        .await
        .unwrap();
    let observation = observation_of(&parking).expect("the published observation");
    let expected = expected_capture(
        future_started,
        Json::Number(Number::from_f64(future_started).unwrap()),
        "incomplete_response",
    );
    assert_eq!(observation, expected);
    let state = parking.state.lock().unwrap();
    let Some(Json::Object(context)) = state.model_call_details.get(routing_baselines::CONTEXT_KEY)
    else {
        panic!("the context object");
    };
    assert_eq!(
        context.get("invalidated"),
        Some(&Json::Text(String::from("incomplete_response")))
    );
    assert_eq!(
        context.get("capture"),
        Some(&Json::Object(capture_object(future_started)))
    );
}

#[tokio::test]
async fn malformed_baseline_context_is_ignored_without_an_observation() {
    let server = booted(&config("127.0.0.1:1", "")).await.1;
    let (logging, parking) = parked_logging(&server, None, false);
    let mut context = context_object(100.0_f64);
    context.insert("capture".to_owned(), Json::Text(String::from("bad")));
    parking.state.lock().unwrap().model_call_details.insert(
        routing_baselines::CONTEXT_KEY.to_owned(),
        Json::Object(context),
    );
    logging
        .invalidate_baseline(&JsonObject::new(), "retried_request", false)
        .await
        .unwrap();
    assert!(observation_of(&parking).is_none());
    let state = parking.state.lock().unwrap();
    let Some(Json::Object(stored)) = state.model_call_details.get(routing_baselines::CONTEXT_KEY)
    else {
        panic!("the context object");
    };
    assert_eq!(
        stored.get("invalidated"),
        Some(&Json::Text(String::from("retried_request")))
    );
}

#[rstest]
#[case::scope_without_observation(r#"{"scope":"scope"}"#)]
#[case::observation_without_started_number(r#"{"observation":{"started_at":"soon"}}"#)]
#[tokio::test]
async fn baseline_context_without_observation_or_number_publishes_nothing(#[case] capture: &str) {
    let server = booted(&config("127.0.0.1:1", "")).await.1;
    let (logging, parking) = parked_logging(&server, None, false);
    let parsed_capture: JsonObject = serde_json::from_str(capture).expect("the capture object");
    let context = JsonObject::from([
        ("capture".to_owned(), Json::Object(parsed_capture)),
        ("invalidated".to_owned(), Json::Null),
    ]);
    parking.state.lock().unwrap().model_call_details.insert(
        routing_baselines::CONTEXT_KEY.to_owned(),
        Json::Object(context),
    );
    logging
        .invalidate_baseline(&JsonObject::new(), "retried_request", false)
        .await
        .unwrap();
    assert!(observation_of(&parking).is_none());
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

#[tokio::test]
async fn assembly_preserves_task_failure() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (mut logging, _parking) = parked_logging(&server, None, false);
    logging.now = || panic!("assembly clock failed");
    let chunks = [serde_json::from_str(AUDIO_CHUNK).unwrap()];
    let error = logging
        .assemble_partial(&JsonObject::new(), &chunks, None)
        .await
        .unwrap_err();
    let retry = logging
        .assemble_partial(&JsonObject::new(), &chunks, None)
        .await
        .unwrap_err();
    let saved = error.clone();
    assert_eq!(error, saved);
    assert_ne!(error, retry);
    assert_ne!(
        error,
        CleanupError::Port("assembly clock failed".to_owned())
    );
    assert!(matches!(error, CleanupError::Join(source) if source.is_panic()));
    assert!(matches!(retry, CleanupError::Join(source) if source.is_panic()));
}

#[tokio::test]
async fn partial_assembly_counts_with_the_served_model() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (mut logging, _parking) = parked_logging(&server, None, false);
    logging.now = assembly_clock;
    let frame = r#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":"\u4f60\u597d"}}]}"#;
    let chunk = serde_json::from_str(frame).unwrap();
    let partial = logging
        .assemble_partial(&JsonObject::new(), &[chunk], None)
        .await
        .unwrap()
        .unwrap();
    let reply = serde_json::to_value(partial).unwrap();
    assert_eq!(reply.pointer("/usage/completion_tokens").unwrap(), 1_i64);
}

fn assembly_clock() -> SystemTime {
    assert!(try_id().is_some(), "assembly ran on the calling thread");
    SystemTime::now()
}

#[tokio::test]
async fn deployment_assembly_runs_on_the_tracker() {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let tracker = TaskTracker::new();
    let mut source = item_source(&server, sse(&[FIRST, DONE]), &ChunkLog::default(), &tracker);
    Arc::get_mut(&mut source.end.logging).unwrap().now = assembly_clock;
    source.include_usage = true;
    let request = ChatRequest::parse(WITH_USAGE.as_bytes()).unwrap();
    let selected = Some((0, Arc::clone(&source.counter), SystemTime::now()));
    let deployment = server.executor.deployments.first().unwrap();
    let (items, _billing) =
        priced_items(source, deployment, Arc::clone(&server), &request, selected);
    let collected: Vec<_> = items.try_collect().await.unwrap();
    assert_eq!(collected.len(), 3);
    tracker.close();
    tracker.wait().await;
}
