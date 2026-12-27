pub(super) use super::fallbacks::generic_from_router;
use super::fallbacks::{RetryBudget, restore_original, set_retry_counts};
use crate::completion_ports::errors::{RETRY_SKIPPED, integer, text};
pub(super) use crate::completion_ports::fallback_support::fallback_error;
use crate::completion_ports::fallbacks::FallbacksConfig;
use crate::completion_ports::retry_after::retry_after_seconds;
use crate::completion_ports::routing::eligibility::passthrough_router;
use crate::completion_ports::routing::route_inputs::{
    mock_fallback_seed, primary_order_fallback as has_orders,
};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::NoRouter;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::routing_retries::attempt::Observed;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError};
use std::sync::Arc;
use std::time::SystemTime;
pub(super) fn router_from_generic(error: GenericError) -> RouterError {
    match error {
        GenericError::UnknownCallType(call_type) => RouterError::from(format!(
            "no executor is registered for the call type {call_type}"
        )),
        GenericError::Failed(failure) => generic_failure_router(&failure),
    }
}
fn generic_failure_router(failure: &GenericFailure) -> RouterError {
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
    parent_targets: Option<usize>,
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
// The completion walk caches every supplied header, but only Retry-After affects dispatch.
fn retry_error(mapped: &RouterError) -> RouterError {
    let mut retry = RouterError::from(mapped.class.clone());
    retry
        .failed_deployment_id
        .clone_from(&mapped.failed_deployment_id);
    let headers = mapped.response_headers.as_deref();
    if let Some(seconds) = retry_after_seconds(headers, SystemTime::now()) {
        let delay = (String::from("retry-after"), seconds.to_string());
        retry.response_headers = Some(Box::new([delay].into_iter().collect()));
    }
    retry
}

impl Frame {
    fn for_request(router: &ProxyRouter, request: &RequestMap) -> Self {
        let mode = if has_orders(router, request) {
            FrameMode::Ordered
        } else {
            FrameMode::Ordinary
        };
        Self {
            target: None,
            mode,
            failure: None,
            depth: request.get("fallback_depth").and_then(integer).unwrap_or(0),
            max_fallbacks: request
                .get("max_fallbacks")
                .and_then(integer)
                .unwrap_or(i64::MAX),
            parent_targets: None,
            healthy: None,
            attempts: 0,
            model_group: text(request, "model").unwrap_or_default().to_owned(),
            request_num_retries: None,
            first: None,
        }
    }

    const fn set_mode(&mut self, class: &ErrorClass) {
        if !matches!(self.mode, FrameMode::Ordinary) {
            self.mode = if matches!(
                class,
                ErrorClass::ContextWindowExceeded(_) | ErrorClass::ContentPolicyViolation(_)
            ) {
                FrameMode::Skipped
            } else {
                FrameMode::Ordered
            };
        }
    }
}

impl FallbackState {
    pub(super) fn new(
        router: &Arc<ProxyRouter>,
        run: &FallbackRun,
        failure: Option<ErrorClass>,
        config: &FallbacksConfig,
    ) -> Self {
        let mut frames = Vec::new();
        if let Some(class) = failure.or_else(|| mock_fallback_seed(&run.request, run)) {
            let mut frame = Frame::for_request(router, &run.request);
            frame.set_mode(&class);
            frame.failure = Some(BridgeFailure(None, RouterError::from(class)));
            frames.push(frame);
        }
        Self {
            frames,
            router: Arc::clone(router),
            budget: RetryBudget::new(router, config, run),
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
        let mut next = Frame::for_request(&self.router, &target);
        if !self.frames.is_empty()
            && let Some(Json::List(keys)) = target.get(ATTEMPTED_TARGETS)
        {
            next.parent_targets = Some(keys.len());
        }
        next.target = Some(target);
        next.attempts = 1;
        next.request_num_retries = num_retries;
        // Siblings advance depth but inherit the same target set. Only recursion stamps newly attempted targets.
        self.frames.truncate(1);
        if let Some(parent) = self.frames.first_mut()
            && parent.mode != FrameMode::Ordered
            && parent.depth < next.depth
            && parent.depth < parent.max_fallbacks
            && (parent.parent_targets.is_none() || parent.parent_targets < next.parent_targets)
        {
            parent.target = None;
        } else {
            self.frames.clear();
        }
        let id = self.frames.len();
        self.frames.push(next);
        id
    }
    pub(super) fn record_failed(
        &mut self,
        frame: usize,
        error: GenericError,
        healthy: Option<usize>,
    ) -> RouterError {
        let (original, mapped) = match &error {
            GenericError::Failed(failure)
                if matches!(&failure.cause, FailureCause::Passthrough(_)) =>
            {
                let router = generic_failure_router(failure);
                (Some(error), router)
            }
            GenericError::Failed(_) | GenericError::UnknownCallType(_) => {
                (None, router_from_generic(error))
            }
        };
        let Some(slot) = self.frames.get_mut(frame) else {
            return mapped;
        };
        slot.set_mode(&mapped.class);
        if slot.first.is_none() {
            slot.first = Some((
                Observed::from(&mapped.class),
                mapped.class.metadata().retry.num_retries,
            ));
        }
        slot.healthy = healthy;
        let retry = retry_error(&mapped);
        slot.failure = Some(BridgeFailure(original, mapped));
        retry
    }
    pub(super) fn restore(
        &mut self,
        error: RouterError,
        retry_skip: Option<String>,
    ) -> GenericError {
        let terminal = self.frames.len() == 1;
        let Some(frame) = self.frames.first_mut() else {
            return generic_from_router(error, retry_skip);
        };
        let Some(mut failure) = frame.failure.take() else {
            return generic_from_router(error, retry_skip);
        };
        if frame.mode == FrameMode::Ordered && !same_failure(&failure.1, &error) {
            return generic_from_router(error, retry_skip);
        }
        if terminal {
            let retry = error.class.metadata().retry;
            set_retry_counts(&mut failure.1.class, (retry.max_retries, retry.num_retries));
        } else {
            self.budget.finalize(&self.router, frame, &mut failure.1);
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
