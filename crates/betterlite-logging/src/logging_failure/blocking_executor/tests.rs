#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{ThreadId, current};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use opentelemetry::baggage::BaggageExt as _;
use opentelemetry::trace::{TraceContextExt as _, Tracer as _, TracerProvider as _};
use opentelemetry::{Context, KeyValue};
use opentelemetry_sdk::trace::SdkTracerProvider;
use tokio::sync::oneshot;
use tokio_util::task::TaskTracker;

use super::BlockingFailureExecutor;
use crate::callback_logger::CallbackLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::event::LoggerEvent;
use crate::exporter_options::redaction::ResponseStamp;
use crate::fields::payload::StandardLoggingPayload;
use crate::logging_failure::handlers::SyncFailureJob;
use crate::logging_failure::request_redaction::RequestRedaction;
use crate::logging_failure::{SyncAdmission, SyncFailureExecutor as _};
use crate::otel::plumbing::context::context_slots::AnchoredSpan;
use crate::otel::proxy_runtime::slot::{anchor_request_root, request_slot_scope};

const PAYLOAD: &str = r#"{
    "id": "chatcmpl-1",
    "trace_id": "trace-1",
    "session_id": "",
    "call_type": "completion",
    "response_cost": 0.5,
    "status": "success",
    "status_fields": {"llm_api_status": "success", "guardrail_status": "not_run"},
    "total_tokens": 5,
    "prompt_tokens": 2,
    "completion_tokens": 3,
    "startTime": 1704067200.0,
    "endTime": 1704067201.5,
    "completionStartTime": 1704067200.5,
    "response_time": 1.0,
    "model_map_information": {"model_map_key": "", "model_map_value": null},
    "model": "gpt-4o",
    "api_base": "",
    "metadata": {},
    "saved_cache_cost": 0.0,
    "request_tags": [],
    "model_parameters": {},
    "hidden_params": {}
}"#;

struct BlockingRecorder {
    thread: Mutex<Option<ThreadId>>,
    payloads: Mutex<Vec<Arc<StandardLoggingPayload>>>,
    finished: Mutex<Option<oneshot::Sender<Context>>>,
}

impl BlockingRecorder {
    fn new(finished: oneshot::Sender<Context>) -> Self {
        Self {
            thread: Mutex::new(None),
            payloads: Mutex::new(Vec::new()),
            finished: Mutex::new(Some(finished)),
        }
    }

    fn thread(&self) -> Option<ThreadId> {
        *self.thread.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn payload_count(&self) -> usize {
        self.payloads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

#[async_trait]
impl CallbackLogger for BlockingRecorder {
    fn callback_name(&self) -> &'static str {
        "blocking_failure_recorder"
    }

    fn log_failure_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        *self.thread.lock().unwrap_or_else(PoisonError::into_inner) = Some(current().id());
        self.payloads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(&event.payload));
        let finished = self
            .finished
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(signal) = finished
            && signal.send(Context::current()).is_err()
        {
            tracing::warn!("the blocking recorder's completion signal was dropped");
        }
        Ok(())
    }
}

fn job(logger: Arc<dyn CallbackLogger>) -> SyncFailureJob {
    SyncFailureJob {
        request_slot: None,
        litellm_params: IndexMap::new(),
        call_type: "completion".to_owned(),
        stream: false,
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        loggers: vec![logger],
        payload: Some(Arc::new(
            serde_json::from_str(PAYLOAD).expect("the failure payload fixture is valid"),
        )),
        excluded_fields: Vec::new(),
        stamp: ResponseStamp {
            id: "chatcmpl-1".to_owned(),
            created: 0,
        },
        request_redaction: RequestRedaction::LoggerDecides,
    }
}

#[tokio::test]
async fn a_queued_job_runs_a_sync_failure_logger_on_the_blocking_pool() {
    let (finished, mut completion) = oneshot::channel();
    let recorder = Arc::new(BlockingRecorder::new(finished));
    let executor = BlockingFailureExecutor {
        tasks: TaskTracker::new(),
    };
    let logger: Arc<dyn CallbackLogger> = Arc::<BlockingRecorder>::clone(&recorder);
    let provider = SdkTracerProvider::builder().build();
    let live = Context::current_with_span(provider.tracer("test").start("request"))
        .with_baggage([KeyValue::new("litellm.team.id", "ops")]);
    let root = AnchoredSpan {
        context: live.span().span_context().clone(),
        http_route: None,
    };
    let (slot, ()) = request_slot_scope(async { anchor_request_root(root, live) }).await;
    let mut queued = job(logger);
    queued.request_slot = Some(slot);
    let admission = executor.enqueue_sync_failure(queued);
    assert_eq!(admission, SyncAdmission::Accepted);
    executor.tasks.close();
    executor.tasks.wait().await;
    let context = completion
        .try_recv()
        .expect("the queued job runs the logger");
    assert_eq!(
        context.baggage().get("litellm.team.id").unwrap().as_str(),
        "ops"
    );
    assert_eq!(
        recorder.payload_count(),
        1,
        "the logger receives the job's payload"
    );
    let thread = recorder.thread().expect("the logger ran");
    assert_ne!(
        thread,
        current().id(),
        "the job runs on the blocking pool, not the caller's thread"
    );
}
