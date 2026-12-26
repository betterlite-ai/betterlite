use std::error::Error as StdError;

use betterlite_core::passthrough_stream::error::PassthroughStreamError;
use betterlite_server_guardrails::guardrails::bedrock_passthrough::event_stream::hook::EventStreamError;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use thiserror::Error;

use super::parts::PartsError;

// What reply shaping can fail with; the pipeline turns each into the exception LiteLLM's route raises
#[derive(Debug, Error)]
pub enum ReplyError<HookError>
where
    HookError: StdError + Send + Sync + 'static,
{
    // post_call_success_hook raised, a guardrail block included
    #[error(transparent)]
    Hook(ProxyHookError),
    #[error(transparent)]
    EventStream(EventStreamError<HookError>),
    #[error("the upstream stream could not be read")]
    Relay(#[source] PassthroughStreamError),
    #[error(transparent)]
    Parts(#[from] PartsError),
}
