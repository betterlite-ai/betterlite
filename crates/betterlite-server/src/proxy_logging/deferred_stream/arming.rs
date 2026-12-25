use std::sync::{Arc, Mutex, PoisonError, Weak};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::parked_stream::{ParkedArgs, StreamCompletion};
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    DeferredStreamLogging, StreamLoggingJob, StreamLoggingQueue, StreamWork,
};
use betterlite_logging::worker::Admission;
use tokio_util::task::TaskTracker;

use super::guardrail_run::run_deferred_stream_guardrails;
use super::{
    DeferredGuardrailSource, DeferredRequestData, DeferredSuccess, RequestParking, logged_success,
    post_call_guardrails_active,
};
use crate::guardrails::proxy_stream_wrapper::env::SharedRequestData;
use crate::pass_through_logging::response_costing::ResponseCostService;
use crate::pre_call::route_type::RouteType;
use crate::proxy_logging::state::ProxyLogging;

// Who produces the stream decides which closure LiteLLM arms
pub enum StreamProducer {
    // CustomStreamWrapper, the chat completions stream, whose closure never enqueues
    ChatWrapper,
    // a native or bridged anthropic_messages or aresponses iterator, with the logging worker its parked Job goes to
    Native(Arc<dyn StreamLoggingQueue>),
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

// The native stream's closure: a parked Job goes to the logging worker, an assembled response to the success handlers
pub struct NativeCompletion {
    pub worker: Arc<dyn StreamLoggingQueue>,
    pub success: Arc<dyn DeferredSuccess>,
}

// The closure LiteLLM arms: the chat stream's guardrail run, or the native stream's worker and success handlers
pub enum DeferredCompletion {
    Chat(ChatCompletion),
    Native(NativeCompletion),
}

impl StreamCompletion for DeferredCompletion {
    fn complete(&self, args: ParkedArgs) -> StreamWork {
        match (self, args) {
            (Self::Chat(chat), ParkedArgs::Assembled(assembled)) => {
                Box::pin(run_deferred_stream_guardrails(chat.clone(), assembled))
            }
            // LiteLLM's two-argument closure cannot take a Job, so the Job's own log runs instead of being lost
            (Self::Chat(_), ParkedArgs::Job(job)) => job.work,
            (Self::Native(native), ParkedArgs::Job(job)) => {
                enqueued_job(Arc::clone(&native.worker), job)
            }
            (Self::Native(native), ParkedArgs::Assembled(assembled)) => {
                logged_success(&native.success, assembled.response, assembled.cache_hit)
            }
        }
    }
}

// the native closure's ensure_initialized_and_enqueue, run when the parked call fires
fn enqueued_job(worker: Arc<dyn StreamLoggingQueue>, job: StreamLoggingJob) -> StreamWork {
    Box::pin(async move {
        if let Admission::Rejected(reason) = worker.submit(job) {
            tracing::warn!(
                ?reason,
                "the deferred stream log was dropped: the logging worker rejected it"
            );
        }
    })
}

// LiteLLM's _arm_deferred_stream_dispatch; the caller arms only when has_post_call_guardrails answers true
pub fn arm_deferred_stream_dispatch(arm: StreamArm<'_>) {
    let completion = match arm.producer {
        StreamProducer::ChatWrapper => DeferredCompletion::Chat(ChatCompletion {
            guardrails: arm.guardrails,
            request_data: arm.request_data,
            key: arm.key,
            logging: Arc::clone(&arm.parking.state),
            success: arm.success,
            tasks: arm.parking.tasks.clone(),
        }),
        StreamProducer::Native(worker)
            if matches!(
                arm.route_type,
                RouteType::AnthropicMessages | RouteType::Responses
            ) =>
        {
            DeferredCompletion::Native(NativeCompletion {
                worker,
                success: arm.success,
            })
        }
        StreamProducer::Native(_) | StreamProducer::Raw => return,
    };
    let mut state = arm
        .parking
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    state.parked.on_complete = Some(Arc::new(completion));
}

// What a route hands the arming for one request: its stream producer, caller, data and logging object, and what logs and prices it
pub struct RequestArm {
    pub producer: StreamProducer,
    pub route_type: RouteType,
    pub key: Arc<UserAPIKeyAuth>,
    pub request_data: RequestData,
    pub state: Arc<Mutex<LoggingState>>,
    pub success: Arc<dyn DeferredSuccess>,
    pub costs: Arc<dyn ResponseCostService>,
    pub logging: Arc<ProxyLogging>,
    pub tasks: TaskTracker,
}

// The stream branch of _process_llm_request: the logging object is armed before the body starts, and only with a post_call guardrail
pub async fn arm_request(arm: RequestArm) -> Option<Arc<RequestParking>> {
    if !post_call_guardrails_active(&arm.logging).await {
        return None;
    }
    let parking = Arc::new(RequestParking {
        state: arm.state,
        parked_job: Mutex::new(None),
        costs: arm.costs,
        request_data: SharedRequestData(Arc::new(Mutex::new(arm.request_data))),
        tasks: arm.tasks,
    });
    let guardrails: Arc<dyn DeferredGuardrailSource> = arm.logging;
    arm_deferred_stream_dispatch(StreamArm {
        producer: arm.producer,
        route_type: arm.route_type,
        key: arm.key,
        request_data: Arc::new(SharedRequestData::clone(&parking.request_data)),
        guardrails,
        success: arm.success,
        parking: &parking,
    });
    // the native iterator finds the request's Job slot through its state, since it was built before the arming
    let slot: Weak<dyn DeferredStreamLogging> = Arc::<RequestParking>::downgrade(&parking);
    parking
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .parked
        .job_slot = Some(slot);
    Some(parking)
}

// the request's Job slot while post-call guardrails hold its completion armed; without one a native stream logs at its end
#[must_use]
pub fn armed_slot(request: &Mutex<LoggingState>) -> Option<Arc<dyn DeferredStreamLogging>> {
    let state = request.lock().unwrap_or_else(PoisonError::into_inner);
    state.parked.on_complete.as_ref()?;
    let slot = state.parked.job_slot.as_ref().and_then(Weak::upgrade);
    drop(state);
    slot
}
