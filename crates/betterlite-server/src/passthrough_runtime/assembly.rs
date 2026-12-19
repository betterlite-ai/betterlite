use super::RuntimeInputs;
use super::rates::SharedPrices;
use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::pass_through_logging::success_completion::early_exit::{
    AssemblyAiCall, AssemblyAiRelayLogging, EarlyExitHandlers, assembly_log_call,
};
use crate::pass_through_logging::tinyfish::billing::TinyfishRunBilling;
use crate::pass_through_logging::transcribe_logging::TranscribeLogger;
use betterlite_core::relay::assemblyai::poll::TokioSleeper;
use betterlite_core::relay::assemblyai::{
    AssemblyAiLogging, AssemblyAiPorts, AssemblyAiSettings, AssemblyCredentialSource,
    AssemblyTranscriptLog, AssemblyTranscriptLogSink,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_success::handler::SuccessHandler;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::passthrough_logging_state::dispatch::{
    PassThroughLogCall, PassThroughLoggingKwargs,
};
use betterlite_logging::passthrough_logging_state::logger::PassThroughEndpointLogging;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState,
};
use betterlite_models::decisions::Json;
use http::Method;
use secrecy::SecretString;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub const LITELLM_CALL_ID: &str = "litellm_call_id";

// B3602's credential router answers both relay providers the same way.
pub struct CredentialRouterSource {
    router: Arc<PassthroughEndpointRouter>,
}
impl AssemblyCredentialSource for CredentialRouterSource {
    fn get_credentials(
        &self,
        custom_llm_provider: &str,
        region_name: Option<&str>,
    ) -> impl Future<Output = Option<SecretString>> + Send {
        let router = Arc::clone(&self.router);
        let provider = custom_llm_provider.to_owned();
        let region = region_name.map(str::to_owned);
        async move {
            match router.get_credentials(&provider, region.as_deref()).await {
                Ok(secret) => secret,
                Err(error) => {
                    tracing::warn!(%error, "the AssemblyAI passthrough credential lookup failed");
                    None
                }
            }
        }
    }
}

// The per-runtime map from a call id to the request's logging object, so the delayed poll can restore its state.
pub struct AssemblyCallRegistry {
    entries: Mutex<HashMap<String, (i64, Arc<StreamLoggingObject>)>>,
    deadline_seconds: i64,
    clock: fn() -> i64,
}
impl AssemblyCallRegistry {
    // A poll that outlived every attempt and every read still ends without its sink, so an entry past that whole wall clock is released on the next insert.
    #[must_use]
    pub fn new(clock: fn() -> i64, read_timeout: Duration) -> Self {
        let settings = AssemblyAiSettings::new();
        let attempt_seconds = i64::try_from(settings.polling_interval.as_secs())
            .unwrap_or(i64::MAX)
            .saturating_add(i64::try_from(read_timeout.as_secs()).unwrap_or(i64::MAX));
        let deadline_seconds =
            i64::from(settings.max_polling_attempts).saturating_mul(attempt_seconds);
        Self {
            entries: Mutex::new(HashMap::default()),
            deadline_seconds,
            clock,
        }
    }
    pub fn insert(&self, call_id: String, object: Arc<StreamLoggingObject>) {
        let now = (self.clock)();
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.retain(|_, (inserted, _)| now.saturating_sub(*inserted) < self.deadline_seconds);
        entries.insert(call_id, (now, object));
    }
    #[must_use]
    pub fn take(&self, call_id: &str) -> Option<Arc<StreamLoggingObject>> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(call_id)
            .map(|(_, object)| object)
    }
    // How many calls wait for their delayed log; the sweep keeps a failed poll from growing it.
    #[must_use]
    pub fn registered(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

// B3605's dispatch reached from B3647's detached poll: the request's own state, never a second success path.
pub struct AssemblySink {
    logger: Arc<PassThroughEndpointLogging>,
    success: Arc<OwnedSuccessHandler>,
    registry: Arc<AssemblyCallRegistry>,
}
impl AssemblyTranscriptLogSink for AssemblySink {
    fn handle_logging(&self, call: AssemblyTranscriptLog) -> impl Future<Output = ()> + Send {
        let logger = Arc::clone(&self.logger);
        let success = Arc::clone(&self.success);
        let registry = Arc::clone(&self.registry);
        async move {
            let Some((object, mut state)) = take_log(&registry, &call.kwargs) else {
                return;
            };
            for (name, value) in call.spend.entries() {
                state.logging.model_call_details.insert(name, value);
            }
            let handler = SuccessHandler::from(success.as_ref());
            logger
                .log_dispatch()
                .dispatch(PassThroughLogCall {
                    handler: &handler,
                    state: &mut state.logging,
                    correlation: &mut state.correlation,
                    response: Some(call.response),
                    result: &call.result,
                    start_time: call.start_time,
                    end_time: call.end_time,
                    cache_hit: call.cache_hit,
                    kwargs: call.spend.kwargs(&call.kwargs),
                })
                .await;
            *object.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(state);
        }
    }
}

// The request's object and its log state, taken out of the call-id map for this delayed dispatch.
fn take_log(
    registry: &AssemblyCallRegistry,
    kwargs: &PassThroughLoggingKwargs,
) -> Option<(Arc<StreamLoggingObject>, StreamLoggingState)> {
    let Some(call_id) = call_id(kwargs.entries.get(LITELLM_CALL_ID)) else {
        tracing::warn!("AssemblyAI passthrough: the delayed log carried no litellm_call_id");
        return None;
    };
    let Some(object) = registry.take(&call_id) else {
        tracing::warn!("AssemblyAI passthrough: the request's logging object was released");
        return None;
    };
    let taken = object
        .slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let Some(state) = taken else {
        tracing::warn!("AssemblyAI passthrough: the request log is held by the success dispatch");
        return None;
    };
    Some((object, state))
}

// The runtime's AssemblyAI relay: register the request object, then hand B3647 the call it polls.
pub struct AssemblyRelay {
    logging: Arc<RuntimeAssemblyLogging>,
    registry: Arc<AssemblyCallRegistry>,
}
impl AssemblyAiRelayLogging for AssemblyRelay {
    fn should_log_request(&self, method: &Method) -> bool {
        *method == Method::POST
    }
    // The delayed log is keyed by the call id, so the relay stamps it into the kwargs the poll clones.
    fn log(&self, call: AssemblyAiCall<'_>) {
        let mut kwargs = call.kwargs.clone();
        if let Some(call_id) = call_id_of(call.logging_obj.as_ref()) {
            self.registry
                .insert(call_id.clone(), Arc::clone(&call.logging_obj));
            kwargs
                .entries
                .insert(LITELLM_CALL_ID.to_owned(), Json::Text(call_id));
        } else {
            tracing::warn!(
                "AssemblyAI passthrough: the logging object has no litellm_call_id; its delayed spend is dropped"
            );
        }
        self.logging.log(assembly_log_call(AssemblyAiCall {
            kwargs: &kwargs,
            ..call
        }));
    }
}

fn call_id_of(object: &StreamLoggingObject) -> Option<String> {
    object
        .read(&mut |state| call_id(state.model_call_details.get(LITELLM_CALL_ID)))
        .flatten()
}

fn call_id(value: Option<&Json>) -> Option<String> {
    match value {
        Some(Json::Text(call_id)) => Some(call_id.clone()),
        None | Some(_) => None,
    }
}

// B3647's poller over the runtime's credential source, HTTP client, prices and delayed sink.
pub type RuntimeAssemblyLogging = AssemblyAiLogging<
    CredentialRouterSource,
    ProxiedClient,
    SharedPrices,
    TokioSleeper,
    AssemblySink,
>;

// The three early-exit services each success path may hand a call to, all over the runtime's own resources.
pub(super) fn early_exits(
    inputs: &RuntimeInputs,
    logger: &Arc<PassThroughEndpointLogging>,
    transcribe: &Arc<TranscribeLogger>,
    tinyfish: Arc<TinyfishRunBilling>,
) -> (EarlyExitHandlers, Arc<AssemblyCallRegistry>) {
    let registry = Arc::new(AssemblyCallRegistry::new(
        inputs.unix_now,
        inputs.http.limits.read_timeout,
    ));
    let assembly = Arc::new(RuntimeAssemblyLogging::new(
        AssemblyAiPorts {
            credentials: CredentialRouterSource {
                router: Arc::clone(&inputs.credentials),
            },
            transport: inputs.http.clone(),
            pricing: SharedPrices::clone(&inputs.prices),
            sleeper: TokioSleeper,
            sink: AssemblySink {
                logger: Arc::clone(logger),
                success: Arc::clone(&inputs.success),
                registry: Arc::clone(&registry),
            },
        },
        AssemblyAiSettings::new(),
        inputs.tasks.clone(),
    ));
    let mut early = EarlyExitHandlers::production(
        tinyfish,
        Arc::clone(&assembly),
        Arc::clone(transcribe),
        Arc::clone(&inputs.payload_builder),
    );
    early.assemblyai = Arc::new(AssemblyRelay {
        logging: assembly,
        registry: Arc::clone(&registry),
    });
    (early, registry)
}
