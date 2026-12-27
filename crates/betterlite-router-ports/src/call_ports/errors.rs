use crate::completion_ports::error_classes::context;
use crate::completion_ports::errors::text;
pub(super) use crate::completion_ports::fallback_support::fallback_error;
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::NoRouter;
use betterlite_core::api::messages_context_clear::error::ContextManagementError;
use betterlite_core::api::passthrough_call::PassthroughCallError;
use betterlite_error::error::details::ApiDetails;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::Json;
use betterlite_models::deployment_filters::OrderedDeployment;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_plans::groups::get_pre_routing_selection;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_completion::types::RouterError;

pub(super) fn router_from_generic(error: GenericError) -> RouterError {
    match error {
        GenericError::UnknownCallType(call_type) => RouterError::from(format!(
            "no executor is registered for the call type {call_type}"
        )),
        GenericError::Failed(failure) => generic_failure_router(&failure),
    }
}
pub(super) fn generic_failure_router(failure: &GenericFailure) -> RouterError {
    let mut router = match &failure.cause {
        FailureCause::Class(class)
        | FailureCause::Messages { class, .. }
        | FailureCause::Hop { class, .. } => RouterError::from(class.clone()),
        FailureCause::Context { class, error } => {
            let mut raised = RouterError::from(class.clone());
            raised.context = Some(Box::new(error.clone()));
            raised
        }
        FailureCause::Passthrough(error) => passthrough_router(error),
        FailureCause::Argument { key, expected } => {
            RouterError::from(format!("the {key} argument is not {expected}"))
        }
    };
    router.failed_deployment_id = failure
        .retry_skip_deployment_id
        .clone()
        .or_else(|| failure.failed_deployment_id.clone());
    router.response_headers = failure.response_headers.clone().or(router.response_headers);
    router
}
// a raw upstream status is a plain HTTP exception without a LiteLLM class, while its headers still feed retry-after
fn passthrough_router(error: &PassthroughCallError) -> RouterError {
    let message = error.to_string();
    match error {
        PassthroughCallError::UpstreamStatus { headers, .. } => {
            with_headers(RouterError::from(message), headers)
        }
        PassthroughCallError::Mapped(provider) => match &provider.headers {
            Some(headers) => with_headers(api_router(provider.status_code, message), headers),
            None => api_router(provider.status_code, message),
        },
        PassthroughCallError::Routing { status, .. } => api_router(*status, message),
        PassthroughCallError::ProviderNotFound(_)
        | PassthroughCallError::Resolution(_)
        | PassthroughCallError::MantleEndpoint(_)
        | PassthroughCallError::Transport(_) => RouterError::from(message),
    }
}
fn api_router(status: u16, message: String) -> RouterError {
    RouterError::from(ErrorClass::Api(Box::new(ApiDetails {
        context: context(message, None, None),
        status,
    })))
}
fn with_headers(mut router: RouterError, headers: &[(String, String)]) -> RouterError {
    if !headers.is_empty() {
        let held: ResponseHeaders = headers.iter().cloned().collect();
        router.response_headers = Some(Box::new(held));
    }
    router
}
pub(super) fn same_failure(mapped: &RouterError, final_error: &RouterError) -> bool {
    class_name(&mapped.class) == class_name(&final_error.class)
        && class_status(&mapped.class) == class_status(&final_error.class)
        && class_message(&mapped.class) == class_message(&final_error.class)
        && mapped.failed_deployment_id == final_error.failed_deployment_id
}
pub(super) fn generic_from_router(error: RouterError, retry_skip: Option<String>) -> GenericError {
    GenericError::Failed(Box::new(GenericFailure {
        cause: walked_cause(error.class, error.context),
        failed_deployment_id: error.failed_deployment_id,
        retry_skip_deployment_id: retry_skip,
        response_headers: error.response_headers,
    }))
}
// the walk returns only a class, and the polyfill error it held for that class goes back as raised
fn walked_cause(class: ErrorClass, context: Option<Box<ContextManagementError>>) -> FailureCause {
    match context {
        Some(raised) => FailureCause::Context {
            class,
            error: *raised,
        },
        None => FailureCause::Class(class),
    }
}
impl From<NoRouter> for GenericError {
    fn from(error: NoRouter) -> Self {
        Self::from(RouterError::from(error).class)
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
pub(super) fn primary_order_fallback(
    router: &ProxyRouter,
    request: &RequestMap,
    resumed: bool,
) -> bool {
    let state = if resumed {
        Some(request_metadata(request))
    } else {
        None
    };
    let selected = match &state {
        Some(request_state) => get_pre_routing_selection(request_state),
        None => None,
    };
    let Some(group) = selected.or_else(|| text(request, "model")) else {
        return false;
    };
    let team = match request.get("metadata") {
        Some(Json::Object(metadata)) => text(metadata, "user_api_key_team_id"),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    };
    let snapshot = router.catalog_snapshot();
    let queries = router.catalog_queries(&snapshot);
    let Ok(deployments) = queries.lookup.get_model_list(Some(group), team) else {
        return false;
    };
    let mut orders = deployments.iter().filter_map(OrderedDeployment::order);
    let Some(first) = orders.next() else {
        return false;
    };
    orders.any(|order| order != first)
}
