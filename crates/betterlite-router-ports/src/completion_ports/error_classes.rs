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
use betterlite_router::router_core::no_deployment::NoDeployment;
use betterlite_router::static_eligibility::error::EligibilityError;
use betterlite_router::static_eligibility::optional::PreCallError;
use betterlite_router::static_eligibility::tokens::ContextWindowExceeded;
use betterlite_sdk::router_completion::types::{NoDeploymentFacts, RouterError};

const QUEUE_TIMEOUT: &str = "Request timed out while polling queue";

pub(crate) fn context(
    message: String,
    model: Option<&str>,
    provider: Option<&str>,
) -> ErrorContext {
    ErrorContext {
        message,
        model: model.map(str::to_owned),
        provider: provider.map(str::to_owned),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }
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

pub(crate) fn routing_error(error: RoutingError) -> RouterError {
    let message = error.to_string();
    match error {
        RoutingError::Catalog(
            CatalogLookupError::NoHealthyDeployments { model }
            | CatalogLookupError::OnlyStrategyMarkers { model }
            | CatalogLookupError::AmbiguousTeams { model },
        ) => bad_request(message, &model),
        // RouterRateLimitError: the proxy answers it 429 and reads its type back as the error type
        RoutingError::NoDeployment(exhausted) => {
            let mut details = context(message, Some(&exhausted.model), Some(""));
            details.body_type = Some(exhausted.error_type.wire_name().to_owned());
            RouterError::from(ErrorClass::Api(Box::new(ApiDetails {
                context: details,
                status: 429,
            })))
        }
        RoutingError::Eligibility(EligibilityError::ContextWindow(exceeded)) => {
            context_window_error(&exceeded, None)
        }
        RoutingError::Catalog(CatalogLookupError::Reserved { .. }) => bad_request(message, ""),
        RoutingError::Eligibility(EligibilityError::Blocked { model }) => {
            let paused = context(message, Some(&model), Some(""));
            RouterError::from(ErrorClass::ServiceUnavailable(Box::new(paused)))
        }
        RoutingError::Catalog(CatalogLookupError::UnindexedCandidate { .. })
        | RoutingError::Eligibility(
            EligibilityError::Environment(_)
            | EligibilityError::WebSearch(_)
            | EligibilityError::RateLimited(_),
        )
        | RoutingError::NotBuilt { .. }
        | RoutingError::Cancelled
        | RoutingError::PromptAffinity(_)
        | RoutingError::DeploymentAffinity(_)
        | RoutingError::ResponsesAffinity(_)
        | RoutingError::Shuffle { .. }
        | RoutingError::Metric { .. }
        | RoutingError::LeastBusy(_)
        | RoutingError::TagRouting(_)
        // the budget callback raises a bare ValueError with no status_code, which the proxy answers 500 (B10417 kept_bugs)
        | RoutingError::Budget(_) => RouterError::from(message),
    }
}

// litellm.BadRequestError(message, model, llm_provider=""), the class the router raises for a request it cannot route
fn bad_request(message: String, model: &str) -> RouterError {
    RouterError::from(ErrorClass::BadRequest(Box::new(
        ResponseDetails::<400>::from(context(message, Some(model), Some(""))),
    )))
}

// _pre_call_checks: litellm.ContextWindowExceededError(message, model, llm_provider="")
fn context_window_error(exceeded: &ContextWindowExceeded, requested: Option<&str>) -> RouterError {
    let prefixed = format!("litellm._pre_call_checks: {exceeded}");
    RouterError::from(ErrorClass::ContextWindowExceeded(Box::new(
        ResponseDetails::<400>::from(context(prefixed, requested, Some(""))),
    )))
}

// RouterRateLimitError is a plain exception without a status_code: the route's ProxyException rule on the message answers 429, and the facts give it the error type and retry-after
fn selection_no_deployment(exhausted: &NoDeployment) -> RouterError {
    let mut mapped = RouterError::from(exhausted.to_string());
    if let ErrorClass::Unclassified(context) = &mut mapped.class {
        context.body_type = Some(exhausted.error_type.wire_name().to_owned());
    }
    mapped.no_deployment = Some(Box::new(NoDeploymentFacts {
        error_type: exhausted.error_type.wire_name().to_owned(),
        cooldown_time: exhausted.cooldown_time,
    }));
    mapped
}

pub(crate) fn selection_error(error: RoutingError, model: Option<&str>) -> RouterError {
    if let RoutingError::NoDeployment(exhausted) = &error {
        return selection_no_deployment(exhausted);
    }
    if let RoutingError::Eligibility(EligibilityError::ContextWindow(exceeded)) = &error {
        return context_window_error(exceeded, model);
    }
    if let (RoutingError::Catalog(CatalogLookupError::Reserved { .. }), Some(name)) =
        (&error, model)
    {
        return bad_request(error.to_string(), name);
    }
    routing_error(error)
}

// the pre-call RateLimitError a deployment over its limit raises: the deployment's model, llm_provider ""
pub(crate) fn pre_call_error(error: &PreCallError, model: &str) -> RouterError {
    let message = error.to_string();
    match error {
        PreCallError::RateLimited { .. } => rate_limit(
            context(message, Some(model), Some("")),
            RateLimitCategory::VendorRateLimit,
            None,
        ),
        PreCallError::Failed { .. } => RouterError::from(message),
    }
}

pub(super) fn parallel_limit_error(error: &MaxParallelRequestsExceeded) -> RouterError {
    let provider = MaxParallelRequestsExceeded::LLM_PROVIDER;
    rate_limit(
        context(error.to_string(), Some(&error.model_group), Some(provider)),
        MaxParallelRequestsExceeded::CATEGORY,
        Some(MaxParallelRequestsExceeded::DIMENSION),
    )
}

// litellm.Timeout with its status, or a plain error when there is none, as for a malformed timeout field
pub(crate) fn timeout_error(
    message: String,
    status: Option<u16>,
    model: Option<&str>,
    provider: &str,
) -> RouterError {
    let Some(code) = status else {
        return RouterError::from(message);
    };
    RouterError::from(ErrorClass::Timeout(Box::new(TimeoutDetails {
        context: context(message, model, Some(provider)),
        original_status: TimeoutStatus(code),
    })))
}

pub(super) fn scheduler_error(error: SchedulerError) -> RouterError {
    // litellm.Timeout("Request timed out while polling queue", model, llm_provider="openai")
    if let SchedulerError::TimedOut { model, .. } = &error {
        let queued = Some(TimeoutStatus::default().0);
        return timeout_error(String::from(QUEUE_TIMEOUT), queued, Some(model), "openai");
    }
    if let SchedulerError::Provider { error: class, .. } = error {
        return RouterError::from(*class);
    }
    RouterError::from(error.to_string())
}
