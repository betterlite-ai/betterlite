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
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub const LITELLM_CALL_ID: &str = "litellm_call_id";

// B3602's credential router answers both relay providers the same way.
pub struct CredentialRouterSource {
    router: Arc<PassthroughEndpointRouter>,
}
impl AssemblyCredentialSource for CredentialRouterSource {
    async fn get_credentials(
        &self,
        custom_llm_provider: &str,
        region_name: Option<&str>,
    ) -> Option<SecretString> {
        self.router
            .get_credentials(custom_llm_provider, region_name)
    }
}

// The per-runtime map from a call id to the request's logging object, so the delayed poll can restore its state.
#[derive(Default)]
pub struct AssemblyCallRegistry {
    entries: Mutex<HashMap<String, Arc<StreamLoggingObject>>>,
}
impl AssemblyCallRegistry {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Arc<StreamLoggingObject>>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub fn insert(&self, call_id: String, object: Arc<StreamLoggingObject>) {
        let mut entries = self.lock();
        entries.insert(call_id, object);
    }
    #[must_use]
    pub fn take(&self, call_id: &str) -> Option<Arc<StreamLoggingObject>> {
        self.lock().remove(call_id)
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
            let AssemblyTranscriptLog {
                response,
                spend,
                result,
                start_time,
                end_time,
                cache_hit,
                kwargs,
            } = call;
            let Some((object, mut state)) = take_log(&registry, &kwargs) else {
                return;
            };
            for (name, value) in spend.entries() {
                state.logging.model_call_details.insert(name, value);
            }
            let handler = SuccessHandler::from(success.as_ref());
            logger
                .log_dispatch()
                .dispatch(PassThroughLogCall {
                    handler: &handler,
                    state: &mut state.logging,
                    correlation: &mut state.correlation,
                    response: Some(response),
                    result: &result,
                    start_time,
                    end_time,
                    cache_hit,
                    kwargs: spend.kwargs(&kwargs),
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
    let Some(call_id) = call_id_from_kwargs(kwargs) else {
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
        match call_id_of(call.logging_obj.as_ref()) {
            Some(call_id) => {
                self.registry
                    .insert(call_id.clone(), Arc::clone(&call.logging_obj));
                kwargs
                    .entries
                    .insert(LITELLM_CALL_ID.to_owned(), Json::Text(call_id));
            }
            None => tracing::warn!(
                "AssemblyAI passthrough: the logging object has no litellm_call_id; its delayed spend is dropped"
            ),
        }
        self.logging.log(assembly_log_call(AssemblyAiCall {
            kwargs: &kwargs,
            ..call
        }));
    }
}

fn call_id_of(object: &StreamLoggingObject) -> Option<String> {
    object
        .read(
            &mut |state| match state.model_call_details.get(LITELLM_CALL_ID) {
                Some(Json::Text(call_id)) => Some(call_id.clone()),
                None | Some(_) => None,
            },
        )
        .flatten()
}

fn call_id_from_kwargs(kwargs: &PassThroughLoggingKwargs) -> Option<String> {
    match kwargs.entries.get(LITELLM_CALL_ID) {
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
) -> EarlyExitHandlers {
    let registry = Arc::new(AssemblyCallRegistry::default());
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
        registry,
    });
    early
}
