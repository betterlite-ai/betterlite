use crate::router_source::NoRouter;
use betterlite_error::error::details::{
    ApiDetails, ResponseDetails, TimeoutDetails, TimeoutStatus,
};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::routing_timeouts::error::TimeoutError;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_completion::types::RouterError;
pub(super) fn failure_context(
    message: String,
    model: Option<String>,
    provider: Option<String>,
) -> ErrorContext {
    ErrorContext {
        message,
        model,
        provider,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }
}
pub(super) fn router_from_generic(error: GenericError) -> RouterError {
    match error {
        GenericError::UnknownCallType(call_type) => RouterError::from(format!(
            "no executor is registered for the call type {call_type}"
        )),
        GenericError::Failed(failure) => {
            let GenericFailure {
                cause,
                failed_deployment_id,
                retry_skip_deployment_id,
            } = *failure;
            let mut router = generic_error_cause(cause);
            router.failed_deployment_id = retry_skip_deployment_id.or(failed_deployment_id);
            router
        }
    }
}
fn generic_error_cause(cause: FailureCause) -> RouterError {
    match cause {
        FailureCause::Class(class)
        | FailureCause::Messages { class, .. }
        | FailureCause::Hop { class, .. } => RouterError::from(class),
        FailureCause::Passthrough(error) => RouterError::from(error.to_string()),
        FailureCause::Argument { key, expected } => {
            RouterError::from(format!("the {key} argument is not {expected}"))
        }
    }
}
pub(super) fn generic_from_router(error: RouterError, retry_skip: Option<String>) -> GenericError {
    GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Class(error.class),
        failed_deployment_id: error.failed_deployment_id,
        retry_skip_deployment_id: retry_skip,
    }))
}
impl From<NoRouter> for GenericError {
    fn from(error: NoRouter) -> Self {
        GenericError::from(RouterError::from(error).class)
    }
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
pub(super) fn fallback_error(error: FallbackError) -> RouterError {
    match error {
        FallbackError::Provider(class) => RouterError::from(*class),
        FallbackError::Routing(routing) => routing_failure(&routing),
        FallbackError::Timeout(timeout) => timeout_failure(&timeout),
        FallbackError::Backoff { seconds, source } => RouterError::from(format!(
            "the retry backoff of {seconds} seconds failed: {source}"
        )),
        FallbackError::InvalidField { field, expected } => {
            let message = format!("the request field {field} must be {expected}");
            RouterError::from(ErrorClass::BadRequest(Box::new(
                ResponseDetails::<400>::for_provider(message, None, ""),
            )))
        }
        FallbackError::Unsupported { feature } => RouterError::from(format!(
            "the {feature} fallback successor is not executed by the fallback engine"
        )),
    }
}
fn timeout_failure(error: &TimeoutError) -> RouterError {
    let message = error.to_string();
    let Some(code) = error.status_code() else {
        return RouterError::from(message);
    };
    RouterError::from(ErrorClass::Timeout(Box::new(TimeoutDetails {
        context: failure_context(message, None, Some(String::new())),
        original_status: TimeoutStatus(code),
    })))
}
fn routing_failure(error: &RoutingError) -> RouterError {
    let message = error.to_string();
    if let RoutingError::Catalog(
        CatalogLookupError::NoHealthyDeployments { model }
        | CatalogLookupError::OnlyStrategyMarkers { model }
        | CatalogLookupError::AmbiguousTeams { model },
    ) = error
    {
        return RouterError::from(ErrorClass::BadRequest(Box::new(
            ResponseDetails::<400>::for_provider(message, Some(model.clone()), ""),
        )));
    }
    let RoutingError::NoDeployment(exhausted) = error else {
        return RouterError::from(message);
    };
    let mut context = failure_context(message, Some(exhausted.model.clone()), Some(String::new()));
    context.body_type = Some(exhausted.error_type.wire_name().to_owned());
    RouterError::from(ErrorClass::Api(Box::new(ApiDetails {
        context,
        status: 429,
    })))
}
