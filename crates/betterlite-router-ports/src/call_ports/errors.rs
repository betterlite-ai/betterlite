pub(super) use crate::completion_ports::fallback_support::fallback_error;
pub(super) use crate::completion_ports::routing::router_from_generic;

use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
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

pub(super) fn retry_skip_id(request: &RequestMap) -> Option<String> {
    let Json::Object(info) = request.get("model_info")? else {
        return None;
    };
    let Json::Text(id) = info.get("id")? else {
        return None;
    };
    (!id.is_empty()).then(|| id.clone())
}
