pub(super) use super::fallbacks::generic_from_router;
use super::fallbacks::{RetryBudget, restore_original, set_retry_counts};
use crate::completion_ports::errors::{RETRY_SKIPPED, integer, text};
pub(super) use crate::completion_ports::fallback_support::fallback_error;
use crate::completion_ports::routing::eligibility::passthrough_router;
use crate::completion_ports::routing::route_inputs::primary_order_fallback as has_orders;
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::NoRouter;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::routing_retries::attempt::Observed;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_completion::types::RouterError;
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
#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameMode {
    Ordinary,
    Ordered,
    Skipped,
}
pub(super) struct Frame {
    target: Option<RequestMap>,
    mode: FrameMode,
    failure: Option<BridgeFailure>,
    depth: i64,
    max_fallbacks: i64,
    pub(super) healthy: Option<usize>,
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
fn ordinary_index(frames: &[Frame]) -> Option<usize> {
    frames
        .iter()
        .position(|frame| !matches!(frame.mode, FrameMode::Ordered))
}
fn begin_parent(frames: &mut Vec<Frame>, depth: i64) -> usize {
    let parent = frames
        .iter()
        .rposition(|frame| frame.depth < depth && frame.depth < frame.max_fallbacks);
    match parent {
        Some(index) => {
            frames.truncate(index.saturating_add(1));
            let first = ordinary_index(frames);
            if let Some(frame) = frames.get_mut(index) {
                frame.target = None;
                if matches!(frame.mode, FrameMode::Ordered) {
                    frame.failure = None;
                } else if Some(index) != first
                    && let Some(failure) = frame.failure.as_mut()
                {
                    failure.0 = None;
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
        let depth = request
            .get("fallback_depth")
            .and_then(integer)
            .unwrap_or(0_i64);
        let max_fallbacks = request
            .get("max_fallbacks")
            .and_then(integer)
            .unwrap_or(i64::MAX);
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
                failure: Some(BridgeFailure(None, RouterError::from(class.clone()))),
                depth,
                max_fallbacks,
                healthy: None,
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
            frame.healthy = None;
            return last;
        }
        let depth = target
            .get("fallback_depth")
            .and_then(integer)
            .unwrap_or(0_i64);
        let max_fallbacks = target
            .get("max_fallbacks")
            .and_then(integer)
            .unwrap_or(i64::MAX);
        let id = begin_parent(&mut self.frames, depth);
        let mode = if has_orders(&self.router, &target) {
            FrameMode::Ordered
        } else {
            FrameMode::Ordinary
        };
        let model_group = text(&target, "model").unwrap_or_default().to_owned();
        self.frames.push(Frame {
            target: Some(target),
            mode,
            failure: None,
            depth,
            max_fallbacks,
            healthy: None,
            attempts: 1,
            model_group,
            request_num_retries: num_retries,
            first: None,
        });
        id
    }
    pub(super) fn record_failed(
        &mut self,
        frame: usize,
        error: GenericError,
        healthy: Option<usize>,
    ) -> RouterError {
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
        slot.healthy = healthy;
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
        let unrecorded = !frames.iter().any(|frame| {
            frame
                .failure
                .as_ref()
                .is_some_and(|failure| same_failure(&failure.1, &error))
        });
        let first_ordinary = ordinary_index(frames);
        if unrecorded && first_ordinary.is_none() {
            return generic_from_router(error, retry_skip);
        }
        let last = frames.len().checked_sub(1);
        let found = first_ordinary.or(last).and_then(|index| {
            let frame = frames.get_mut(index)?;
            let failure = frame.failure.take()?;
            Some((index, frame, failure))
        });
        let Some((index, frame, mut failure)) = found else {
            return generic_from_router(error, retry_skip);
        };
        if Some(index) == last {
            let retry = error.class.metadata().retry;
            set_retry_counts(&mut failure.1.class, (retry.max_retries, retry.num_retries));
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
fn same_failure(left: &RouterError, right: &RouterError) -> bool {
    (left.to_string(), Observed::from(&left.class))
        == (right.to_string(), Observed::from(&right.class))
}
