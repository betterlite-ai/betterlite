use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_server_ops::request_error_span::exception_facts;

use crate::guardrails::callback_caps::errors::ProxyHookError;

// StandardLoggingPayloadSetup.get_error_information over the exception the hook was handed, named by its LiteLLM class
#[must_use]
pub fn hook_error_facts(error: &ProxyHookError) -> ExceptionFacts {
    match error {
        ProxyHookError::Http { status, detail } => {
            failure_facts("HTTPException", detail.clone(), Some(*status))
        }
        ProxyHookError::Proxy(exception) => exception_facts("ProxyException", exception),
        ProxyHookError::GuardrailRaised {
            message, status, ..
        } => failure_facts("GuardrailRaisedException", message.clone(), Some(*status)),
        ProxyHookError::SensitiveDataRoute(routed) => {
            failure_facts("SensitiveDataRouteException", routed.to_string(), None)
        }
        ProxyHookError::ModifyResponse(modified) => {
            failure_facts("ModifyResponseException", modified.message.clone(), None)
        }
        ProxyHookError::RejectedRequest { message, .. } => {
            failure_facts("RejectedRequestError", message.clone(), Some(400_u16))
        }
        ProxyHookError::Provider { status, message } => {
            failure_facts("Exception", message.clone(), Some(*status))
        }
        ProxyHookError::Other(message) => failure_facts("Exception", message.clone(), None),
    }
}
