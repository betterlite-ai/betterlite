use super::fallbacks::{RetryBudget, restore_original, set_retry_counts};
use crate::completion_ports::error_classes::context;
use crate::completion_ports::errors::{RETRY_SKIPPED, text};
pub(super) use crate::completion_ports::fallback_support::fallback_error;
use crate::completion_ports::routing::route_inputs::primary_order_fallback as has_orders;
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::NoRouter;
use betterlite_core::api::messages_context_clear::error::ContextManagementError;
use betterlite_core::api::passthrough_call::PassthroughCallError;
use betterlite_error::error::{ErrorClass, details::ApiDetails};
use betterlite_models::decisions::Json;
use betterlite_router::routing_retries::attempt::Observed;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_completion::{ATTEMPTED_TARGETS, types::RouterError};
use std::sync::Arc;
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
struct BridgeFailure(Option<GenericError>, RouterError);
fn carry_retry_counts(target: &mut ErrorClass, engine: &ErrorClass) {
    let retry = engine.metadata().retry;
    set_retry_counts(target, (retry.max_retries, retry.num_retries));
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameMode {
    Ordinary,
    Ordered,
    Skipped,
}
pub(super) struct Frame {
    target: Option<RequestMap>,
    mode: FrameMode,
    stamp: Option<Json>,
    failure: Option<BridgeFailure>,
    pub(super) attempts: u32,
    pub(super) model_group: String,
    pub(super) request_num_retries: Option<i64>,
    pub(super) first: Option<(Observed, Option<u32>)>,
}
pub(super) struct FallbackState {
    frames: Vec<Frame>,
    router: Arc<ProxyRouter>,
    budget: RetryBudget,
}
fn nested(parent: Option<&Json>, child: Option<&Json>) -> bool {
    let (Some(Json::List(known)), Some(Json::List(target))) = (parent, child) else {
        return matches!((parent, child), (None, Some(Json::List(_))));
    };
    known != target && known.iter().all(|item| target.contains(item))
}
fn begin_parent(frames: &mut Vec<Frame>, stamp: Option<&Json>) -> usize {
    match frames
        .iter()
        .rposition(|frame| nested(frame.stamp.as_ref(), stamp))
    {
        Some(index) => {
            frames.truncate(index.saturating_add(1));
            if let Some(frame) = frames.get_mut(index) {
                frame.target = None;
                if matches!(frame.mode, FrameMode::Ordered) {
                    frame.failure = None;
                }
            }
        }
        None => frames.clear(),
    }
    frames.len()
}
impl FallbackState {
    pub(super) fn new(
        router: &Arc<ProxyRouter>,
        request: &RequestMap,
        failure: Option<&ErrorClass>,
        budget: RetryBudget,
    ) -> Self {
        let mut frames = Vec::new();
        if let Some(class) = failure {
            let ordered = has_orders(router, request)
                && !matches!(
                    class,
                    ErrorClass::ContextWindowExceeded(_) | ErrorClass::ContentPolicyViolation(_)
                );
            let mode = if ordered {
                FrameMode::Ordered
            } else {
                FrameMode::Ordinary
            };
            frames.push(Frame {
                target: None,
                mode,
                stamp: request.get(ATTEMPTED_TARGETS).cloned(),
                failure: Some(BridgeFailure(None, RouterError::from(class.clone()))),
                attempts: 0,
                model_group: String::new(),
                request_num_retries: None,
                first: None,
            });
        }
        Self {
            frames,
            router: Arc::clone(router),
            budget,
        }
    }
    pub(super) fn begin(&mut self, request: &RequestMap, num_retries: Option<i64>) -> usize {
        let mut target = request.clone();
        target.shift_remove(RETRY_SKIPPED);
        if let Some(last) = self.frames.len().checked_sub(1)
            && let Some(frame) = self.frames.get_mut(last)
            && frame.target.as_ref() == Some(&target)
        {
            frame.attempts = frame.attempts.saturating_add(1);
            frame.failure = None;
            return last;
        }
        let stamp = target.get(ATTEMPTED_TARGETS).cloned();
        let id = begin_parent(&mut self.frames, stamp.as_ref());
        let mode = if has_orders(&self.router, &target) {
            FrameMode::Ordered
        } else {
            FrameMode::Ordinary
        };
        let model_group = text(&target, "model").unwrap_or_default().to_owned();
        self.frames.push(Frame {
            target: Some(target),
            mode,
            stamp,
            failure: None,
            attempts: 1,
            model_group,
            request_num_retries: num_retries,
            first: None,
        });
        id
    }
    pub(super) fn record_failed(&mut self, frame: usize, error: GenericError) -> RouterError {
        let mapped = match &error {
            GenericError::UnknownCallType(call) => RouterError::from(format!(
                "no executor is registered for the call type {call}"
            )),
            GenericError::Failed(failure) => generic_failure_router(failure),
        };
        let passthrough = matches!(
            &error,
            GenericError::Failed(failure) if matches!(&failure.cause, FailureCause::Passthrough(_))
        );
        let skips = matches!(
            &mapped.class,
            ErrorClass::ContextWindowExceeded(_) | ErrorClass::ContentPolicyViolation(_)
        );
        let Some(slot) = self.frames.get_mut(frame) else {
            return mapped;
        };
        if matches!(slot.mode, FrameMode::Ordered | FrameMode::Skipped) {
            slot.mode = if skips {
                FrameMode::Skipped
            } else {
                FrameMode::Ordered
            };
        }
        if slot.first.is_none() {
            slot.first = Some((
                Observed::from(&mapped.class),
                mapped.class.metadata().retry.num_retries,
            ));
        }
        slot.failure = Some(BridgeFailure(passthrough.then_some(error), mapped.clone()));
        mapped
    }
    pub(super) fn restore(
        &mut self,
        error: RouterError,
        retry_skip: Option<String>,
    ) -> GenericError {
        let Self {
            frames,
            router,
            budget,
        } = self;
        let last = frames.len().checked_sub(1);
        let found = frames
            .iter()
            .position(|frame| !matches!(frame.mode, FrameMode::Ordered))
            .or(last)
            .and_then(|index| {
                let frame = frames.get_mut(index)?;
                let failure = frame.failure.take()?;
                Some((index, frame, failure))
            });
        let Some((index, frame, mut failure)) = found else {
            return generic_from_router(error, retry_skip);
        };
        if Some(index) == last {
            carry_retry_counts(&mut failure.1.class, &error.class);
        } else {
            budget.finalize(router, frame, &mut failure.1);
        }
        let BridgeFailure(original, mapped) = failure;
        if let Some(original) = original {
            restore_original(
                original,
                mapped.failed_deployment_id,
                retry_skip,
                mapped.response_headers,
            )
        } else {
            generic_from_router(mapped, retry_skip)
        }
    }
}
