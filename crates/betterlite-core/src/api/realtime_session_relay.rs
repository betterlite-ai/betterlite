mod backend;
mod client;
pub mod error;
mod relay;

mod tests;

use std::convert::Infallible;
use std::error::Error;
use std::sync::Arc;

use betterlite_redact::secret::Redactor;

use crate::api::realtime_backend_relay::source::RealtimeFailureDispatch;
use crate::api::realtime_contracts::config::BaseRealtimeConfig;
use crate::api::realtime_guardrail_policy::RealtimeGuardrailCallback;
use crate::api::realtime_guardrails::callback::RealtimeGuardrail;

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
