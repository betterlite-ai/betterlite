use betterlite_core::api::realtime_http_calls::error::RealtimeHttpCallsError;
use betterlite_provider::api::realtime_http_transport::error::RealtimeHttpError;

use super::error::RealtimeFailure;

const TIMEOUT_STATUS: u16 = 408;

// The handler's except block over what the SDK call raised: a provider error class keeps its status and message.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn calls_failure(error: &RealtimeHttpCallsError<RealtimeHttpError>) -> RealtimeFailure {
    match error {
        RealtimeHttpCallsError::Dispatch(inner) => transport_failure(inner),
        RealtimeHttpCallsError::Resolution(_)
        | RealtimeHttpCallsError::Record(_)
        | RealtimeHttpCallsError::Logging(_)
        | RealtimeHttpCallsError::Secret(_)
        | RealtimeHttpCallsError::Timeout { .. } => RealtimeFailure::internal(error.to_string()),
    }
}

#[cfg_attr(test, mutants::skip)]
fn transport_failure(error: &RealtimeHttpError) -> RealtimeFailure {
    match error {
        RealtimeHttpError::Provider(provider) => {
            RealtimeFailure::http(provider.status_code, provider.message.clone())
        }
        RealtimeHttpError::Status(status) => {
            RealtimeFailure::http(status.status_code, status.message.clone())
        }
        RealtimeHttpError::Timeout(timeout) => {
            RealtimeFailure::http(TIMEOUT_STATUS, timeout.message.clone())
        }
        RealtimeHttpError::Transport(_)
        | RealtimeHttpError::Client(_)
        | RealtimeHttpError::Logging(_)
        | RealtimeHttpError::Sdp(_)
        | RealtimeHttpError::Config(_)
        | RealtimeHttpError::RequestUrl { .. }
        | RealtimeHttpError::HeaderName { .. }
        | RealtimeHttpError::HeaderValue { .. }
        | RealtimeHttpError::HeaderNotText { .. }
        | RealtimeHttpError::Encode(_) => RealtimeFailure::internal(error.to_string()),
    }
}
