pub mod error;
mod relay;

mod tests;

use std::convert::Infallible;
use std::error::Error;
use std::sync::Arc;

use betterlite_redact::secret::Redactor;

use crate::api::realtime_backend_relay::RealtimeBackendRelay;
use crate::api::realtime_backend_relay::source::RealtimeFailureDispatch;
use crate::api::realtime_client_relay::RealtimeClientRelay;
use crate::api::realtime_contracts::config::BaseRealtimeConfig;
use crate::api::realtime_guardrail_policy::RealtimeGuardrailCallback;
use crate::api::realtime_guardrails::callback::RealtimeGuardrail;
use crate::api::realtime_session_state::RealtimeStreaming;

// LiteLLM's bidirectional_forward over one session state: B1009's client step and B1008's backend step in one biased select, with the provider config and the failure dispatch both sides read
pub struct RealtimeRelay<'deps, Config, CallbackError = Infallible>
where
    Config: BaseRealtimeConfig,
    CallbackError: Error + Send + 'static,
{
    pub provider: Option<Arc<Config>>,
    pub guardrails: &'deps [&'deps dyn RealtimeGuardrail<Error = CallbackError>],
    pub callbacks: Vec<&'deps dyn RealtimeGuardrailCallback<Error = CallbackError>>,
    pub redactor: Option<&'deps Redactor>,
    pub failure_dispatch: &'deps dyn RealtimeFailureDispatch,
}

impl<Config, CallbackError> RealtimeRelay<'_, Config, CallbackError>
where
    Config: BaseRealtimeConfig,
    CallbackError: Error + Send + 'static,
{
    // One client step over the state, sharing the provider, callbacks and redactor the loop was built with
    fn client_relay<'step>(
        &'step self,
        state: &'step mut RealtimeStreaming,
    ) -> RealtimeClientRelay<'step, Config, CallbackError> {
        RealtimeClientRelay {
            state,
            provider: self.provider.as_deref(),
            guardrails: self.guardrails,
            callbacks: self.callbacks.clone(),
            redactor: self.redactor,
        }
    }

    // One backend step over the same state, carrying the failure dispatch a refused or failed upstream needs
    fn backend_relay<'step>(
        &'step self,
        state: &'step mut RealtimeStreaming,
    ) -> RealtimeBackendRelay<'step, Config, CallbackError> {
        RealtimeBackendRelay {
            state,
            provider: self.provider.as_deref(),
            guardrails: self.guardrails,
            callbacks: self.callbacks.clone(),
            failure_dispatch: self.failure_dispatch,
        }
    }
}
