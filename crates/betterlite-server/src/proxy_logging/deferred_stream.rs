pub mod arming;
pub mod guardrail_run;
pub(crate) mod tests;

use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_logging::fields::response::ServedTexts;
use betterlite_logging::fields::usage::Usage;
use betterlite_logging::fields::usage::parse::usage_from_mapping;
use betterlite_logging::logging_failure::partial_usage::{
    AssembledResponse,
    // ast-grep-ignore: no-long-names - B3632's free function name
    record_assembled_response_for_failure,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::parked_stream::ParkedArgs;
use betterlite_logging::logging_success::types::{SuccessError, SuccessRequest, SuccessResult};
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    DeferredStreamLogging, StreamJobKind, StreamLoggingJob, StreamWork,
};
use betterlite_logging::payload::response::record_served_output_texts;
use betterlite_models::decisions::Json;
use futures_util::future::BoxFuture;
use tokio_util::task::TaskTracker;

use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::hook_execution::execute::{GuardrailBases, HookExecution};
use crate::guardrails::proxy_stream_wrapper::env::{PipelineSource, SharedRequestData};
use crate::guardrails::proxy_stream_wrapper::serve_log::ParkedStreamLogging;
use crate::pass_through_logging::response_costing::{ResponseCostService, compute_response_cost};
use crate::proxy_logging::state::{ProxyLogging, callbacks};
use crate::proxy_logging::stream_guardrails::{stream_guardrails, stream_parts};

// LiteLLM's closure keeps a live reference to the request data that stream guardrails keep writing into
pub trait DeferredRequestData: Send + Sync {
    fn current(&self) -> RequestData;

    // the metadata buckets the deferred hooks edited, which LiteLLM's shallow merge shares with the request
    fn write_buckets(&self, buckets: RequestData);
}

// B250's dispatch_success_handlers over the request's logging object, which the chat and native routes bind
pub trait DeferredSuccess: Send + Sync {
    fn dispatch_success_handlers(
        self: Arc<Self>,
        request: SuccessRequest,
    ) -> BoxFuture<'static, Result<(), SuccessError>>;
}

// litellm.callbacks and B10309's pipeline source over them, read when the deferred run starts
pub struct DeferredGuardrails {
    pub callbacks: Vec<Arc<dyn ProxyCallback>>,
    pub pipelines: Box<dyn PipelineSource>,
    // the execution that records a decorated hook; None until startup installs the stream parts
    pub hooks: Option<Arc<HookExecution>>,
}

pub trait DeferredGuardrailSource: Send + Sync {
    fn load(&self) -> BoxFuture<'_, DeferredGuardrails>;
}

impl DeferredGuardrailSource for ProxyLogging {
    fn load(&self) -> BoxFuture<'_, DeferredGuardrails> {
        Box::pin(async move {
            let listed = callbacks::callbacks(self).await;
            let pipelines = stream_guardrails(self).await;
            DeferredGuardrails {
                callbacks: listed,
                pipelines: Box::new(pipelines),
                hooks: stream_parts(self).map(|parts| Arc::clone(&parts.pipelines.hooks)),
            }
        })
    }
}

impl DeferredRequestData for SharedRequestData {
    fn current(&self) -> RequestData {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn write_buckets(&self, buckets: RequestData) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(buckets);
    }
}

// LiteLLM's _has_post_call_guardrails: an unset event_hook matches every hook but never defers logging
#[must_use]
pub fn has_post_call_guardrails(
    callbacks: &[Arc<dyn ProxyCallback>],
    bases: &dyn GuardrailBases,
) -> bool {
    callbacks.iter().any(|callback| {
        callback.guardrail().is_some()
            && bases.base(callback.as_ref()).is_some_and(|base| {
                base.settings.event_hook.is_some()
                    && base.event_hook_is_event_type(GuardrailEventHooks::PostCall)
            })
    })
}

// _has_post_call_guardrails over litellm.callbacks; without installed stream parts no callback has a base to answer it
pub async fn post_call_guardrails_active(logging: &ProxyLogging) -> bool {
    let Some(parts) = stream_parts(logging) else {
        return false;
    };
    let listed = callbacks::callbacks(logging).await;
    has_post_call_guardrails(&listed, parts.pipelines.hooks.bases.as_ref())
}

// dispatch_success_handlers(response, cache_hit, start_time=None, end_time=None, prefer_async_handlers=True)
fn logged_success(
    success: &Arc<dyn DeferredSuccess>,
    response: Json,
    cache_hit: Option<bool>,
) -> StreamWork {
    let dispatch = Arc::clone(success).dispatch_success_handlers(SuccessRequest {
        result: SuccessResult::Chat(response),
        start_time: None,
        end_time: None,
        cache_hit,
        prefer_async_handlers: true,
        standard_logging_object: None,
        guardrail_snapshot: None,
    });
    Box::pin(async move {
        if let Err(error) = dispatch.await {
            tracing::error!("Error in deferred streaming success logging: {error}");
        }
    })
}

// One request's deferred stream logging: its logging object, a parked Job and the failure row's pricing
pub struct RequestParking {
    pub state: Arc<Mutex<LoggingState>>,
    pub parked_job: Mutex<Option<StreamLoggingJob>>,
    pub costs: Arc<dyn ResponseCostService>,
    // the request data the stream guardrails write into; the armed closure reads it when it fires
    pub request_data: SharedRequestData,
    // LiteLLM's create_task: the fired work runs on the server's tracker, so shutdown drains it
    pub tasks: TaskTracker,
}

// The armed completion holds the state it logs into, so the request's end disarms it and frees both
impl Drop for RequestParking {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.parked.on_complete = None;
        state.parked.job_slot = None;
    }
}

impl ParkedStreamLogging for RequestParking {
    fn record_served_texts(&self, texts: Option<ServedTexts>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        record_served_output_texts(&mut state, texts);
    }

    fn parked_assembled(&self) -> Option<Json> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let response = state
            .parked
            .assembled
            .as_ref()
            .map(|assembled| assembled.response.clone());
        drop(state);
        response
    }

    fn take_deferred(&self) -> Option<StreamLoggingJob> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut parked_job = self
            .parked_job
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.parked.on_complete.as_ref()?;
        let args = match state.parked.assembled.take() {
            Some(assembled) => ParkedArgs::Assembled(assembled),
            None => ParkedArgs::Job(parked_job.take()?),
        };
        let completion = state.parked.on_complete.take()?;
        drop(parked_job);
        drop(state);
        Some(StreamLoggingJob {
            kind: StreamJobKind::Success,
            work: completion.complete(args),
        })
    }

    fn clear_deferred(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.parked.on_complete = None;
        state.parked.assembled = None;
        drop(state);
        *self
            .parked_job
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn schedule_deferred(&self, job: StreamLoggingJob) {
        self.tasks.spawn(job.work);
    }

    fn record_assembled_for_failure(&self, assembled: &Json) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        bill_partial_usage(&mut state, Some(self.costs.as_ref()), assembled);
    }
}

impl DeferredStreamLogging for RequestParking {
    fn park(&self, job: StreamLoggingJob) {
        *self
            .parked_job
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(job);
    }
}

// record_assembled_response_for_failure: only a Usage is billed, and a cost the calculator refuses or no cost service is zero
pub fn bill_partial_usage(
    state: &mut LoggingState,
    costs: Option<&dyn ResponseCostService>,
    assembled: &Json,
) {
    let Json::Object(fields) = assembled else {
        return;
    };
    let Some(Json::Object(usage_fields)) = fields.get("usage") else {
        return;
    };
    let usage = match usage_from_mapping(usage_fields) {
        Ok(parsed) => parsed,
        Err(error) => {
            tracing::warn!(%error, "the stream's usage was not billed on the failure row");
            return;
        }
    };
    let priced =
        costs.map(|service| compute_response_cost(service, assembled, &state.model, state));
    let cost = priced
        .as_ref()
        .and_then(|outcome| outcome.as_ref().ok().copied());
    // ast-grep-ignore: no-long-names - B3632's free function name
    record_assembled_response_for_failure(state, &AssembledUsage(usage), |_response| cost);
    if let Some(Err(error)) = priced {
        tracing::warn!(%error, "the stream's response cost could not be computed");
    }
}

struct AssembledUsage(Usage);

impl AssembledResponse for AssembledUsage {
    fn usage(&self) -> Option<&Usage> {
        Some(&self.0)
    }
}
