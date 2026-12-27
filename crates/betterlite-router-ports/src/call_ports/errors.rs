use std::collections::BTreeSet;

use super::fallbacks::{attempted_set, primary_order_fallback, restore_original, same_failure};
use crate::completion_ports::error_classes::context;
use crate::completion_ports::errors::text;
pub(super) use crate::completion_ports::fallback_support::fallback_error;
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::NoRouter;
use betterlite_core::api::messages_context_clear::error::ContextManagementError;
use betterlite_core::api::passthrough_call::PassthroughCallError;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ApiDetails;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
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
struct BridgeFailure {
    original: Option<GenericError>,
    mapped: RouterError,
}
struct Frame {
    call_set: BTreeSet<String>,
    last_child: Option<usize>,
    multi_order: bool,
    ordered: bool,
    failure: Option<BridgeFailure>,
}
#[derive(Default)]
pub(super) struct FallbackState {
    frames: Vec<Frame>,
    last_root: Option<usize>,
}
impl FallbackState {
    pub(super) fn begin(&mut self, request: &RequestMap, router: &ProxyRouter) -> usize {
        let call_set = attempted_set(request);
        let parent = self
            .frames
            .iter()
            .rposition(|frame| frame.call_set.is_subset(&call_set) && frame.call_set != call_set);
        let multi_order = primary_order_fallback(router, request);
        let id = self.frames.len();
        self.frames.push(Frame {
            call_set,
            last_child: None,
            multi_order,
            ordered: multi_order,
            failure: None,
        });
        match parent.and_then(|index| self.frames.get_mut(index)) {
            Some(frame) => frame.last_child = Some(id),
            None => self.last_root = Some(id),
        }
        id
    }
    pub(super) fn record_failed(&mut self, frame: usize, error: GenericError) -> RouterError {
        let mapped = match &error {
            GenericError::UnknownCallType(call_type) => RouterError::from(format!(
                "no executor is registered for the call type {call_type}"
            )),
            GenericError::Failed(failure) => generic_failure_router(failure),
        };
        let passthrough = matches!(
            &error,
            GenericError::Failed(failure) if matches!(&failure.cause, FailureCause::Passthrough(_))
        );
        let skips_order = matches!(
            &mapped.class,
            ErrorClass::ContextWindowExceeded(_) | ErrorClass::ContentPolicyViolation(_)
        );
        let Some(slot) = self.frames.get_mut(frame) else {
            return mapped;
        };
        slot.failure = Some(BridgeFailure {
            original: passthrough.then_some(error),
            mapped: mapped.clone(),
        });
        slot.ordered = slot.multi_order && !skips_order;
        mapped
    }
    fn terminal(&self, mut terminal: usize) -> usize {
        loop {
            let Some(frame) = self.frames.get(terminal) else {
                break;
            };
            if !frame.ordered {
                break;
            }
            let Some(child) = frame.last_child else {
                break;
            };
            terminal = child;
        }
        terminal
    }
    pub(super) fn restore(
        &mut self,
        error: RouterError,
        retry_skip: Option<String>,
    ) -> GenericError {
        let Some(root) = self.last_root else {
            return generic_from_router(error, retry_skip);
        };
        let terminal = self.terminal(root);
        let Some(frame) = self.frames.get_mut(terminal) else {
            return generic_from_router(error, retry_skip);
        };
        let has_children = frame.last_child.is_some();
        let Some(recorded) = frame.failure.take() else {
            return generic_from_router(error, retry_skip);
        };
        let BridgeFailure { original, mapped } = recorded;
        if let Some(original) = original {
            return restore_original(
                original,
                mapped.failed_deployment_id,
                retry_skip,
                mapped.response_headers,
            );
        }
        if !has_children {
            return generic_from_router(error, retry_skip);
        }
        if same_failure(&mapped, &error) {
            return generic_from_router(error, retry_skip);
        }
        generic_from_router(mapped, retry_skip)
    }
}
