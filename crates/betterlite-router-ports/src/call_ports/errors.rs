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
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_completion::types::RouterError;

pub(super) fn failure_context(
    message: String,
    model: Option<String>,
    provider: String,
) -> ErrorContext {
    ErrorContext {
        message,
        model,
        provider: Some(provider),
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
            let mut router = match cause {
                FailureCause::Class(class) => RouterError::from(class),
                FailureCause::Messages { class, .. } | FailureCause::Hop { class, .. } => {
                    RouterError::from(class)
                }
                FailureCause::Passthrough(error) => {
                    RouterError::from(plain_error(&error.to_string()))
                }
                FailureCause::Argument { key, expected } => RouterError::from(plain_error(
                    &format!("the {key} argument is not {expected}"),
                )),
            };
            router.failed_deployment_id = retry_skip_deployment_id.or(failed_deployment_id);
            router
        }
    }
}

pub(super) fn generic_from_router(error: RouterError, retry_skip: Option<String>) -> GenericError {
    let RouterError {
        class,
        failed_deployment_id,
        ..
    } = error;
    GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Class(class),
        failed_deployment_id,
        retry_skip_deployment_id: retry_skip,
    }))
}

pub(super) fn retry_skip_id(request: &RequestMap) -> Option<String> {
    let Some(Json::Object(info)) = request.get("model_info") else {
        return None;
    };
    match info.get("id") {
        Some(Json::Text(id)) if !id.is_empty() => Some(id.clone()),
        None
        | Some(
            Json::Text(_)
            | Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::List(_)
            | Json::Object(_),
        ) => None,
    }
}

pub(super) fn fallback_error(error: FallbackError) -> RouterError {
    match error {
        FallbackError::Provider(class) => RouterError::from(*class),
        FallbackError::Routing(routing) => routing_failure(*routing),
        FallbackError::Timeout(timeout) => timeout_failure(timeout),
        FallbackError::Backoff { seconds, source } => RouterError::from(format!(
            "the retry backoff of {seconds} seconds failed: {source}"
        )),
        FallbackError::InvalidField { field, expected } => {
            let message = format!("the request field {field} must be {expected}");
            RouterError::from(ErrorClass::BadRequest(Box::new(
                ResponseDetails::<400>::from(failure_context(message, None, String::new())),
            )))
        }
        FallbackError::Unsupported { feature } => RouterError::from(format!(
            "the {feature} fallback successor is not executed by the fallback engine"
        )),
    }
}

fn timeout_failure(error: TimeoutError) -> RouterError {
    let message = error.to_string();
    match error.status_code() {
        Some(code) => {
            let context = failure_context(message, None, String::new());
            RouterError::from(ErrorClass::Timeout(Box::new(TimeoutDetails {
                context,
                original_status: TimeoutStatus(code),
            })))
        }
        None => RouterError::from(message),
    }
}

fn routing_failure(error: RoutingError) -> RouterError {
    let message = error.to_string();
    match error {
        RoutingError::Catalog(
            CatalogLookupError::NoHealthyDeployments { model }
            | CatalogLookupError::OnlyStrategyMarkers { model }
            | CatalogLookupError::AmbiguousTeams { model },
        ) => RouterError::from(ErrorClass::BadRequest(Box::new(
            ResponseDetails::<400>::from(failure_context(message, Some(model), String::new())),
        ))),
        RoutingError::NoDeployment(exhausted) => {
            let mut details = failure_context(message, Some(exhausted.model), String::new());
            details.body_type = Some(exhausted.error_type.wire_name().to_owned());
            RouterError::from(ErrorClass::Api(Box::new(ApiDetails {
                context: details,
                status: 429,
            })))
        }
        RoutingError::Catalog(
            CatalogLookupError::Reserved { .. } | CatalogLookupError::UnindexedCandidate { .. },
        )
        | RoutingError::Eligibility(_)
        | RoutingError::NotBuilt { .. }
        | RoutingError::Cancelled
        | RoutingError::PromptAffinity(_)
        | RoutingError::DeploymentAffinity(_)
        | RoutingError::Shuffle { .. }
        | RoutingError::Metric { .. }
        | RoutingError::LeastBusy(_)
        | RoutingError::TagRouting(_) => RouterError::from(message),
    }
}
