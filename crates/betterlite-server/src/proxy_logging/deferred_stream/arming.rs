use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::parked_stream::{ParkedArgs, StreamCompletion};
use betterlite_logging::passthrough_stream_lifecycle::ports::{StreamLoggingQueue, StreamWork};
use betterlite_logging::worker::Admission;
use tokio_util::task::TaskTracker;

use super::guardrail_run::run_deferred_stream_guardrails;
use super::{
    DeferredGuardrailSource, DeferredRequestData, DeferredSuccess, RequestParking, logged_success,
};
use crate::pre_call::route_type::RouteType;

// Who produces the stream decides which closure LiteLLM arms
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamProducer {
    // CustomStreamWrapper, the chat completions stream
    ChatWrapper,
    // a native or bridged anthropic_messages or aresponses iterator
    Native,
    // a pass-through route's raw generator, which would orphan the closure
    Raw,
}

pub struct StreamArm<'arm> {
    pub producer: StreamProducer,
    pub route_type: RouteType,
    pub key: Arc<UserAPIKeyAuth>,
    pub request_data: Arc<dyn DeferredRequestData>,
    pub guardrails: Arc<dyn DeferredGuardrailSource>,
    pub success: Arc<dyn DeferredSuccess>,
    pub worker: Arc<dyn StreamLoggingQueue>,
    pub parking: &'arm RequestParking,
}

// The chat stream's closure: the post-call guardrails the stream wrapper did not run, then the success handlers
#[derive(Clone)]
pub struct ChatCompletion {
    pub guardrails: Arc<dyn DeferredGuardrailSource>,
    pub request_data: Arc<dyn DeferredRequestData>,
    pub key: Arc<UserAPIKeyAuth>,
    pub logging: Arc<Mutex<LoggingState>>,
    pub success: Arc<dyn DeferredSuccess>,
    pub tasks: TaskTracker,
}

impl StreamCompletion for ChatCompletion {
    fn complete(&self, args: ParkedArgs) -> StreamWork {
        match args {
            ParkedArgs::Assembled(assembled) => {
                Box::pin(run_deferred_stream_guardrails(self.clone(), assembled))
            }
            // LiteLLM's two-argument closure cannot take a Job, so the Job's own log runs instead of being lost
            ParkedArgs::Job(job) => job.work,
        }
    }
}

// The native stream's closure: a parked Job goes to the logging worker, an assembled response to the success handlers
pub struct NativeCompletion {
    pub worker: Arc<dyn StreamLoggingQueue>,
    pub success: Arc<dyn DeferredSuccess>,
}

impl StreamCompletion for NativeCompletion {
    fn complete(&self, args: ParkedArgs) -> StreamWork {
        match args {
            ParkedArgs::Job(job) => {
                let worker = Arc::clone(&self.worker);
                Box::pin(async move {
                    if let Admission::Rejected(reason) = worker.submit(job) {
                        tracing::warn!(
                            ?reason,
                            "the deferred stream log was dropped: the logging worker rejected it"
                        );
                    }
                })
            }
            ParkedArgs::Assembled(assembled) => {
                logged_success(&self.success, assembled.response, assembled.cache_hit)
            }
        }
    }
}

// LiteLLM's _arm_deferred_stream_dispatch; the caller arms only when has_post_call_guardrails answers true
pub fn arm_deferred_stream_dispatch(arm: StreamArm<'_>) {
    let completion: Arc<dyn StreamCompletion> = match arm.producer {
        StreamProducer::ChatWrapper => Arc::new(ChatCompletion {
            guardrails: arm.guardrails,
            request_data: arm.request_data,
            key: arm.key,
            logging: Arc::clone(&arm.parking.state),
            success: arm.success,
            tasks: arm.parking.tasks.clone(),
        }),
        StreamProducer::Native
            if matches!(
                arm.route_type,
                RouteType::AnthropicMessages | RouteType::Responses
            ) =>
        {
            Arc::new(NativeCompletion {
                worker: arm.worker,
                success: arm.success,
            })
        }
        StreamProducer::Native | StreamProducer::Raw => return,
    };
    let mut state = arm
        .parking
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    state.parked.on_complete = Some(completion);
}
