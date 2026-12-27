pub(super) use crate::completion_ports::fallback_support::fallback_error;
#[cfg(test)]
pub(super) use crate::completion_ports::routing::route_inputs::retry_skip_id;
pub(super) use crate::completion_ports::routing::router_from_generic;

use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_completion::types::RouterError;

pub(super) fn generic_from_router(error: RouterError, retry_skip: Option<String>) -> GenericError {
    let cause = match error.context {
        Some(raised) => FailureCause::Context {
            class: error.class,
            error: *raised,
        },
        None => FailureCause::Class(error.class),
    };
    GenericError::Failed(Box::new(GenericFailure {
        cause,
        failed_deployment_id: error.failed_deployment_id,
        retry_skip_deployment_id: retry_skip,
        response_headers: error.response_headers,
    }))
}
