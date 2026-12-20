use std::collections::BTreeMap;

use betterlite_error::error::details::{
    ApiDetails, RateLimitDetails, ResponseDetails, TimeoutDetails, TimeoutStatus,
};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::{RateLimitCategory, RateLimitDimension};
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_clients::guard::MaxParallelRequestsExceeded;
use betterlite_router::request_scheduler::error::SchedulerError;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::routing_timeouts::error::TimeoutError;
use betterlite_router::static_eligibility::optional::PreCallError;
use betterlite_sdk::router_completion::types::RouterError;

const QUEUE_TIMEOUT: &str = "Request timed out while polling queue";

fn context(message: String, model: Option<&str>, provider: &str) -> ErrorContext {
    ErrorContext {
        message,
        model: model.map(str::to_owned),
        provider: Some(provider.to_owned()),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }
}

// litellm.BadRequestError(message, model, llm_provider=""), the class the router raises for a request it cannot route
pub(super) fn bad_request(message: String, model: Option<&str>) -> RouterError {
    let details = ResponseDetails::<400>::from(context(message, model, ""));
    RouterError::from(ErrorClass::BadRequest(Box::new(details)))
}

fn rate_limit(
    context: ErrorContext,
    category: RateLimitCategory,
    dimension: Option<RateLimitDimension>,
) -> RouterError {
    RouterError::from(ErrorClass::RateLimit(Box::new(RateLimitDetails {
        context,
        category,
        dimension,
        headers: BTreeMap::new(),
    })))
}

pub(super) fn routing_error(error: RoutingError) -> RouterError {
    let message = error.to_string();
    match error {
        RoutingError::Catalog(
            CatalogLookupError::NoHealthyDeployments { model }
            | CatalogLookupError::OnlyStrategyMarkers { model }
            | CatalogLookupError::AmbiguousTeams { model },
        ) => bad_request(message, Some(&model)),
        // RouterRateLimitError: the proxy answers it 429 and reads its type back as the error type
        RoutingError::NoDeployment(exhausted) => {
            let mut details = context(message, Some(&exhausted.model), "");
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

// the pre-call RateLimitError a deployment over its limit raises: the deployment's model, llm_provider ""
pub(super) fn pre_call_error(error: PreCallError, model: &str) -> RouterError {
    let message = error.to_string();
    match error {
        PreCallError::RateLimited { .. } => rate_limit(
            context(message, Some(model), ""),
            RateLimitCategory::VendorRateLimit,
            None,
        ),
        PreCallError::Failed { .. } => RouterError::from(message),
    }
}

pub(super) fn parallel_limit_error(error: &MaxParallelRequestsExceeded) -> RouterError {
    let provider = MaxParallelRequestsExceeded::LLM_PROVIDER;
    rate_limit(
        context(error.to_string(), Some(&error.model_group), provider),
        MaxParallelRequestsExceeded::CATEGORY,
        Some(MaxParallelRequestsExceeded::DIMENSION),
    )
}

// an expired deadline is litellm.Timeout, 408; a malformed timeout field stays a plain error
pub(super) fn timeout_error(error: &TimeoutError, model: Option<&str>) -> RouterError {
    let Some(status) = error.status_code() else {
        return RouterError::from(error.to_string());
    };
    RouterError::from(ErrorClass::Timeout(Box::new(TimeoutDetails {
        context: context(error.to_string(), model, ""),
        original_status: TimeoutStatus(status),
    })))
}

pub(super) fn scheduler_error(error: SchedulerError) -> RouterError {
    match error {
        SchedulerError::Provider { error: class, .. } => RouterError::from(*class),
        // litellm.Timeout("Request timed out while polling queue", model, llm_provider="openai")
        SchedulerError::TimedOut { model, .. } => {
            RouterError::from(ErrorClass::Timeout(Box::new(TimeoutDetails {
                context: context(String::from(QUEUE_TIMEOUT), Some(&model), "openai"),
                original_status: TimeoutStatus::default(),
            })))
        }
        SchedulerError::QueueFull { .. }
        | SchedulerError::InvalidRequestId { .. }
        | SchedulerError::Key { .. }
        | SchedulerError::NotAQueue { .. }
        | SchedulerError::EmptyQueue { .. }
        | SchedulerError::Contended { .. }
        | SchedulerError::Cancelled { .. }
        | SchedulerError::Local { .. } => RouterError::from(error.to_string()),
    }
}
