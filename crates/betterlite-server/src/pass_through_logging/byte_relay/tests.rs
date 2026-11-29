#![cfg(test)]

use std::mem;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_http::error::HttpError;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::response::UpstreamBodyText;
use betterlite_logging::passthrough_logging_state::usage::PassThroughCallState;
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    StreamLoggingJob, StreamLoggingQueue,
};
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_logging::reservation_binding::ReservationBinder;
use betterlite_logging::worker::{Admission, Rejection};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use futures_util::stream;
use http::HeaderMap;
use indexmap::IndexMap;
use url::Url;

use crate::pass_through_logging::success_completion::early_exit::STANDARD_PAYLOAD_KEY;
use crate::pass_through_logging::success_completion::exchange::ExchangeBody;
use crate::pass_through_logging::success_completion::state::PassThroughRequestState;
use crate::pass_through_logging::success_completion::test_support::{
    FakeNormalizer, NormalizeRecord, RecordedDispatch, exchange, json_of, kwargs_of, logging_state,
    payload, quiet_completion, start_time, stream_logging_object,
};

use super::*;

const ROUTE: &str = "https://api.example.test/v1/widgets";

struct RecordingQueue {
    admission: Admission,
    jobs: Mutex<Vec<StreamLoggingJob>>,
}

impl RecordingQueue {
    fn new(admission: Admission) -> Arc<Self> {
        Arc::new(Self {
            admission,
            jobs: Mutex::new(Vec::new()),
        })
    }

    fn take(&self) -> Vec<StreamLoggingJob> {
        mem::take(&mut *self.jobs.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn queued(&self) -> usize {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

impl StreamLoggingQueue for RecordingQueue {
    fn submit(&self, job: StreamLoggingJob) -> Admission {
        if self.admission == Admission::Accepted {
            self.jobs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(job);
        }
        self.admission
    }
}

#[derive(Default)]
struct RecordingBinder {
    binds: AtomicUsize,
}

impl RecordingBinder {
    fn binds(&self) -> usize {
        self.binds.load(Ordering::SeqCst)
    }
}

impl ReservationBinder for RecordingBinder {
    fn bind(&self, litellm_params: &mut IndexMap<String, Json>) {
        self.binds.fetch_add(1, Ordering::SeqCst);
        litellm_params.insert("binder_marker".to_owned(), Json::Bool(true));
    }
}

struct Fixture {
    input: RelayInput,
    queue: Arc<RecordingQueue>,
    binder: Arc<RecordingBinder>,
    dispatch: Arc<RecordedDispatch>,
    normalizer: Arc<FakeNormalizer>,
    logging_obj: Arc<StreamLoggingObject>,
}

fn fixture(chunks: Vec<Result<Bytes, HttpError>>, admission: Admission) -> Fixture {
    let dispatch = RecordedDispatch::new();
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, ..) = quiet_completion(Arc::clone(&normalizer));
    let queue = RecordingQueue::new(admission);
    let binder = Arc::new(RecordingBinder::default());
    let logging_obj = Arc::new(stream_logging_object(Arc::clone(&dispatch)));
    let input = RelayInput {
        stream: stream::iter(chunks).boxed(),
        exchange: exchange(
            "POST",
            ROUTE,
            ExchangeBody::NotRead,
            HeaderMap::new(),
            HeaderMap::new(),
        ),
        request_body: serde_json::from_str(r#"{"question":"life"}"#).unwrap(),
        url_route: ROUTE.to_owned(),
        start_time: start_time(),
        logging_obj: Arc::clone(&logging_obj),
        call_log: logging_state(),
        custom_llm_provider: None,
        state: PassThroughRequestState {
            call: PassThroughCallState::default(),
            payload: payload(),
        },
        kwargs: PassThroughLoggingKwargs::default(),
        completion: Arc::new(completion),
        queue: Arc::<RecordingQueue>::clone(&queue),
        binder: Arc::<RecordingBinder>::clone(&binder),
    };
    Fixture {
        input,
        queue,
        binder,
        dispatch,
        normalizer,
        logging_obj,
    }
}

fn chunk_pair() -> Vec<Result<Bytes, HttpError>> {
    vec![
        Ok(Bytes::from_static(b"first ")),
        Ok(Bytes::from_static(b"second")),
    ]
}

async fn run_jobs(queue: &RecordingQueue) {
    for job in queue.take() {
        job.work.await;
    }
}

#[tokio::test]
async fn relay_yields_every_chunk_unchanged() {
    let fixture = fixture(chunk_pair(), Admission::Accepted);

    let items = relay_response_bytes(fixture.input)
        .collect::<Vec<_>>()
        .await;

    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0].as_ref().expect("the first chunk"),
        &Bytes::from_static(b"first ")
    );
    assert_eq!(
        items[1].as_ref().expect("the second chunk"),
        &Bytes::from_static(b"second")
    );
}

#[tokio::test]
async fn relay_clean_end_runs_the_completion_once() {
    let fixture = fixture(chunk_pair(), Admission::Accepted);
    let queue = Arc::clone(&fixture.queue);
    let dispatch = Arc::clone(&fixture.dispatch);

    let items = relay_response_bytes(fixture.input)
        .collect::<Vec<_>>()
        .await;
    assert_eq!(items.len(), 2);

    assert_eq!(queue.queued(), 1);
    run_jobs(&queue).await;
    assert_eq!(dispatch.records().len(), 1);
    assert!(queue.take().is_empty());
}

#[tokio::test]
async fn relay_drop_runs_the_completion_once() {
    let fixture = fixture(chunk_pair(), Admission::Accepted);
    let queue = Arc::clone(&fixture.queue);
    let dispatch = Arc::clone(&fixture.dispatch);

    let mut body = relay_response_bytes(fixture.input);
    let _first = body
        .next()
        .await
        .expect("the first chunk")
        .expect("no error");
    drop(body);

    assert_eq!(queue.queued(), 1);
    assert!(dispatch.records().is_empty());
    run_jobs(&queue).await;
    assert_eq!(dispatch.records().len(), 1);
    assert!(queue.take().is_empty());
}

#[tokio::test]
async fn relay_read_error_is_yielded_once_and_still_completes() {
    let fixture = fixture(
        vec![Ok(Bytes::from_static(b"partial")), Err(HttpError::Timeout)],
        Admission::Accepted,
    );
    let queue = Arc::clone(&fixture.queue);
    let dispatch = Arc::clone(&fixture.dispatch);

    let items = relay_response_bytes(fixture.input)
        .collect::<Vec<_>>()
        .await;

    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0].as_ref().expect("the first chunk"),
        &Bytes::from_static(b"partial")
    );
    assert!(matches!(
        &items[1],
        Err(RelayError::Upstream(HttpError::Timeout))
    ));
    run_jobs(&queue).await;
    assert_eq!(dispatch.records().len(), 1);
    assert_eq!(
        dispatch.records()[0].result,
        SuccessResult::Other(json_of(r#"{"response":""}"#))
    );
}

#[tokio::test]
async fn relay_rejected_admission_binds_nothing() {
    let fixture = fixture(chunk_pair(), Admission::Rejected(Rejection::QueueFull));
    let binder = Arc::clone(&fixture.binder);

    let items = relay_response_bytes(fixture.input)
        .collect::<Vec<_>>()
        .await;

    assert_eq!(items.len(), 2);
    assert!(fixture.queue.take().is_empty());
    assert_eq!(binder.binds(), 0);
}

#[tokio::test]
async fn relay_accepted_admission_binds_the_request_params() {
    let fixture = fixture(chunk_pair(), Admission::Accepted);
    let binder = Arc::clone(&fixture.binder);
    let logging_obj = Arc::clone(&fixture.logging_obj);

    let _items = relay_response_bytes(fixture.input)
        .collect::<Vec<_>>()
        .await;

    assert_eq!(binder.binds(), 1);
    let marker = logging_obj
        .read(&mut |state| state.litellm_params.get("binder_marker").cloned())
        .flatten();
    assert_eq!(marker, Some(Json::Bool(true)));
    assert!(fixture.dispatch.records().is_empty());
}

#[test]
fn relay_warning_names_the_route_and_the_byte_count() {
    assert_eq!(
        incomplete_relay_warning(false, ROUTE, 5),
        Some(
            "Passthrough stream for https://api.example.test/v1/widgets ended before upstream body was fully relayed; 5 bytes were sent to the client"
                .to_owned()
        )
    );
}

#[test]
fn relay_clean_end_has_no_warning() {
    assert_eq!(incomplete_relay_warning(true, ROUTE, 5), None);
}

#[tokio::test]
async fn relay_completion_gets_no_body_and_an_empty_result() {
    let fixture = fixture(chunk_pair(), Admission::Accepted);
    let normalizer = Arc::clone(&fixture.normalizer);

    let _items = relay_response_bytes(fixture.input)
        .collect::<Vec<_>>()
        .await;
    run_jobs(&fixture.queue).await;

    let records = normalizer.records();
    assert_eq!(records.len(), 1);
    assert_relay_completion_record(&records[0]);
}

fn assert_relay_completion_record(record: &NormalizeRecord) {
    assert_eq!(record.status_code, 200);
    assert_eq!(record.request_method, "POST");
    assert_eq!(record.request_url, Url::parse(ROUTE).unwrap());
    assert_eq!(record.body, UpstreamBodyText::NotRead);
    assert!(record.response_body.is_none());
    assert_eq!(record.result, "");
    assert!(!record.cache_hit);
    assert_eq!(record.url_route, ROUTE);
    assert_eq!(
        record.request_body,
        serde_json::from_str::<JsonMap>(r#"{"question":"life"}"#).unwrap()
    );
    assert!(record.payload_on_logging_obj);
    assert!(record.end_time > start_time());
    assert_eq!(record.kwargs, PassThroughLoggingKwargs::default());
}

#[tokio::test]
async fn relay_completion_records_the_payload_for_the_success_dispatch() {
    let fixture = fixture(chunk_pair(), Admission::Accepted);
    let logging_obj = Arc::clone(&fixture.logging_obj);

    let _items = relay_response_bytes(fixture.input)
        .collect::<Vec<_>>()
        .await;
    run_jobs(&fixture.queue).await;

    assert_eq!(
        fixture.dispatch.records()[0]
            .kwargs
            .entries
            .get(STANDARD_PAYLOAD_KEY),
        Some(&payload().to_json())
    );
    assert_eq!(
        logging_obj
            .read(&mut |state| state
                .model_call_details
                .get("passthrough_logging_payload")
                .cloned())
            .flatten(),
        Some(payload().to_json())
    );
}

#[tokio::test]
async fn relay_counter_stops_at_the_usize_limit() {
    let fixture = fixture(vec![Ok(Bytes::from_static(b"x"))], Admission::Accepted);

    let mut body = relay_response_bytes(fixture.input);
    body.bytes_relayed = usize::MAX;
    let first = body.next().await.expect("a chunk").expect("no error");

    assert_eq!(first, Bytes::from_static(b"x"));
    assert_eq!(body.bytes_relayed, usize::MAX);
}

#[tokio::test]
async fn relay_carries_the_custom_provider_and_kwargs_into_the_completion() {
    let mut fixture = fixture(chunk_pair(), Admission::Accepted);
    fixture.input.custom_llm_provider = Some("acme".to_owned());
    fixture.input.kwargs = kwargs_of(&[("header_auth", Json::Bool(true))]);
    let normalizer = Arc::clone(&fixture.normalizer);

    let _items = relay_response_bytes(fixture.input)
        .collect::<Vec<_>>()
        .await;
    run_jobs(&fixture.queue).await;

    let records = normalizer.records();
    assert_eq!(records[0].custom_llm_provider, Some("acme".to_owned()));
    assert_eq!(
        records[0].kwargs.entries.get("header_auth"),
        Some(&Json::Bool(true))
    );
}
