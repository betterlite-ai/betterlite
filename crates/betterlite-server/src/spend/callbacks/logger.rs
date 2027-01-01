use std::sync::Arc;

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::collector_producer::{Fallback, FallbackError, SpendEventProducer};
use betterlite_logging::spend_event::build::build_spend_event;
use betterlite_logging::spend_event::decode::decode_spend_event;
use betterlite_logging::spend_event::error::SpendEventBuildError;
use betterlite_logging::spend_event::input::{
    BuildInput, CachePresence, ResponseBody, ResponseObject, TypedAuths,
};
use betterlite_logging::spend_event::restore::callback_args;
use betterlite_logging::spend_event::time::EventTime;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::event::{SuccessCall, from_callback_args, from_logger_event};
use super::response::CallbackResponse;
use super::tracker::{CostTracker, track_success};

pub const CALLBACK_NAME: &str = "_ProxyDBLogger";

#[derive(Debug, thiserror::Error)]
pub(super) enum SerializeError {
    #[error("the response object cannot be serialized")]
    Response,
    #[error(transparent)]
    Build(#[from] SpendEventBuildError),
}

// _ProxyDBLogger: offload an eligible success event, and run the same pipeline in process for the rest
pub struct ProxyDbLogger {
    tracker: Arc<CostTracker>,
    producer: Option<Arc<Mutex<SpendEventProducer>>>,
    shutdown: CancellationToken,
}

impl ProxyDbLogger {
    #[must_use]
    pub const fn new(
        tracker: Arc<CostTracker>,
        producer: Option<Arc<Mutex<SpendEventProducer>>>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            tracker,
            producer,
            shutdown,
        }
    }

    async fn offload(&self, producer: &Mutex<SpendEventProducer>, call: &SuccessCall) {
        let line = match serialize_event(&self.tracker, call).await {
            Ok(line) => line,
            Err(reason) => {
                tracing::warn!(
                    "collector: tracking cost in-process, event not buildable: {reason}"
                );
                track_success(&self.tracker, call.clone()).await;
                return;
            }
        };
        let guard = producer.lock().await;
        if let Err(error) = guard.publish(line, &self.shutdown).await {
            tracing::error!(%error, "collector: spend event was not admitted");
        }
    }
}

#[async_trait]
impl CallbackLogger for ProxyDbLogger {
    fn callback_name(&self) -> &'static str {
        CALLBACK_NAME
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let call = match from_logger_event(&event) {
            Ok(call) => call,
            Err(error) => {
                tracing::debug!(%error, "spend callback could not read the success payload");
                return Ok(());
            }
        };
        match &self.producer {
            Some(producer) if call.response.is_offloadable() => {
                self.offload(producer, &call).await;
            }
            Some(_) | None => track_success(&self.tracker, call).await,
        }
        Ok(())
    }
}

pub(super) async fn serialize_event(
    tracker: &CostTracker,
    call: &SuccessCall,
) -> Result<Vec<u8>, SerializeError> {
    let response = match &call.response {
        CallbackResponse::Absent => ResponseObject::Absent,
        CallbackResponse::Mapping(fields) => ResponseObject::Mapping(ResponseBody {
            fields: fields.clone(),
            tool_call_names: call.response.tool_call_names(),
        }),
        CallbackResponse::Batch(_) | CallbackResponse::Interaction(_) | CallbackResponse::Other => {
            return Err(SerializeError::Response);
        }
    };
    let (sanitize, cache) = tracker.settings.policy.snapshot().await;
    let typed = TypedAuths::default();
    let input = BuildInput {
        kwargs: &call.kwargs,
        typed_auth: &typed,
        response: &response,
        start_time: EventTime::new(call.start_time),
        end_time: EventTime::new(call.end_time),
        store_bodies: sanitize.store_bodies,
        cache: if cache.is_some() {
            CachePresence::On
        } else {
            CachePresence::Off
        },
    };
    build_spend_event(&input).map_err(SerializeError::from)
}

// the fallback closure owns the tracker, so a dropped requester still finishes the in-process callback
#[must_use]
pub fn in_process_fallback(tracker: Arc<CostTracker>) -> Fallback {
    Arc::new(move |line| {
        let owned = Arc::clone(&tracker);
        Box::pin(async move {
            run_spend_event(owned.as_ref(), &line).await;
            Ok::<(), FallbackError>(())
        })
    })
}

// run_spend_event: the decoded event reaches the unchanged cost callback, and an undecodable line is discarded
pub async fn run_spend_event(tracker: &CostTracker, line: &[u8]) {
    let event = match decode_spend_event(line) {
        Ok(event) => event,
        Err(error) => {
            tracing::error!("collector: discarding undecodable spend event: {error}");
            return;
        }
    };
    let args = match callback_args(event) {
        Ok(args) => args,
        Err(error) => {
            tracing::error!("collector: discarding undecodable spend event: {error}");
            return;
        }
    };
    let call = match from_callback_args(&args) {
        Ok(call) => call,
        Err(error) => {
            tracing::error!("collector: discarding undecodable spend event: {error}");
            return;
        }
    };
    track_success(tracker, call).await;
}
