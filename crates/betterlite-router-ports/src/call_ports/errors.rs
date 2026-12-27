pub(super) use super::fallbacks::generic_from_router;
use super::fallbacks::{RetryBudget, restore_original};
use crate::completion_ports::errors::{RETRY_SKIPPED, integer, text};
pub(super) use crate::completion_ports::fallback_support::fallback_error;
use crate::completion_ports::fallbacks::FallbacksConfig;
use crate::completion_ports::retry_after::retry_after_seconds;
use crate::completion_ports::routing::eligibility::{mock_targets, set_retry_counts, stamp_of};
use crate::completion_ports::routing::route_inputs::{
    mock_fallback_seed, primary_order_fallback as has_orders,
};
pub(super) use crate::completion_ports::routing::{generic_failure_router, router_from_generic};
use crate::proxy_router::router::ProxyRouter;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::routing_retries::attempt::Observed;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError};
use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;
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
    stamp: Option<BTreeSet<String>>,
    pub(super) healthy: Option<usize>,
    pub(super) attempts: u32,
    pub(super) model_group: String,
    pub(super) request_num_retries: Option<i64>,
    pub(super) first: Option<(Observed, Option<u32>)>,
}
pub(super) struct FallbackState {
    pub(super) frames: Vec<Frame>,
    router: Arc<ProxyRouter>,
    budget: RetryBudget,
    mocks: BTreeMap<String, ErrorClass>,
    seen_mocks: BTreeSet<String>,
    pub(super) health: Arc<Mutex<Vec<usize>>>,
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
            stamp: stamp_of(request),
            healthy: None,
            attempts: 0,
            model_group: text(request, "model").unwrap_or_default().to_owned(),
            request_num_retries: None,
            first: None,
        }
    }
    const fn set_mode(&mut self, class: &ErrorClass) {
        if !matches!(self.mode, FrameMode::Ordinary) {
            self.mode = FrameMode::Ordered;
            if matches!(
                class,
                ErrorClass::ContextWindowExceeded(_) | ErrorClass::ContentPolicyViolation(_)
            ) {
                self.mode = FrameMode::Skipped;
            }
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
            mocks: mock_targets(run),
            seen_mocks: BTreeSet::new(),
            health: Arc::new(Mutex::new(Vec::new())),
        }
    }
    fn settle_health(&mut self) {
        let mut log = self.health.lock().unwrap_or_else(PoisonError::into_inner);
        let last = log.last().copied();
        if let Some(frame) = self.frames.last_mut().filter(|_| last.is_some()) {
            frame.healthy = last;
        }
        log.clear();
    }
    fn parent_of(&self, next: &Frame) -> Option<usize> {
        for (index, parent) in self.frames.iter().enumerate().rev() {
            if parent.depth >= next.depth || parent.depth >= parent.max_fallbacks {
                continue;
            }
            let child = match (&parent.stamp, &next.stamp) {
                (Some(old), Some(new)) => {
                    // A resumed failure has no dispatched target and may already include its group.
                    (old.len() < new.len() && old.is_subset(new))
                        || (index == 0 && parent.target.is_none() && old == new)
                }
                (Some(_), None) => false,
                (None, _) => true,
            };
            if child {
                return Some(index);
            }
        }
        None
    }
    fn push_frame(&mut self, next: Frame) -> usize {
        let keep = self
            .parent_of(&next)
            .map_or(0, |index| index.saturating_add(1));
        self.frames.truncate(keep);
        let id = self.frames.len();
        self.frames.push(next);
        id
    }
    fn insert_mock(&mut self, child: &Frame, key: &str, class: &ErrorClass) {
        let mut mock = Frame::for_request(&self.router, &RequestMap::new());
        mock.depth = child.depth.saturating_sub(1);
        mock.max_fallbacks = child.max_fallbacks;
        mock.failure = Some(BridgeFailure(None, RouterError::from(class.clone())));
        mock.stamp = child.stamp.clone().map(|mut stamp| {
            stamp.remove(key);
            stamp
        });
        self.push_frame(mock);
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
            let mut log = self.health.lock().unwrap_or_else(PoisonError::into_inner);
            log.clear();
            return last;
        }
        self.settle_health();
        let mut next = Frame::for_request(&self.router, &target);
        next.target = Some(target);
        next.attempts = 1;
        next.request_num_retries = num_retries;
        let pending = next.stamp.as_ref().and_then(|stamp| {
            self.mocks.iter().find_map(|(key, class)| {
                let unseen = stamp.contains(key) && !self.seen_mocks.contains(key);
                unseen.then(|| (key.clone(), class.clone()))
            })
        });
        if let Some((key, class)) = pending {
            self.seen_mocks.insert(key.clone());
            self.insert_mock(&next, &key, &class);
        }
        self.push_frame(next)
    }
    pub(super) fn record_failed(&mut self, frame: usize, error: GenericError) -> RouterError {
        let (original, mapped) = match &error {
            GenericError::Failed(failure)
                if matches!(&failure.cause, FailureCause::Passthrough(_)) =>
            {
                let mapped = generic_failure_router(failure);
                (Some(error), mapped)
            }
            GenericError::Failed(_) | GenericError::UnknownCallType(_) => {
                (None, router_from_generic(error))
            }
        };
        let Some(slot) = self.frames.get_mut(frame) else {
            return mapped;
        };
        slot.set_mode(&mapped.class);
        let first = (
            Observed::from(&mapped.class),
            mapped.class.metadata().retry.num_retries,
        );
        slot.first.get_or_insert(first);
        let retry = retry_error(&mapped);
        slot.failure = Some(BridgeFailure(original, mapped));
        retry
    }
    pub(super) fn restore(
        &mut self,
        error: RouterError,
        retry_skip: Option<String>,
    ) -> GenericError {
        self.settle_health();
        let mut frames = mem::take(&mut self.frames);
        let Some(index) = selected_index(&frames, &error) else {
            return generic_from_router(error, retry_skip);
        };
        let Some(frame) = frames.get_mut(index) else {
            return generic_from_router(error, retry_skip);
        };
        let Some(mut failure) = frame.failure.take() else {
            return generic_from_router(error, retry_skip);
        };
        if same_failure(&failure.1, &error) {
            let retry = error.class.metadata().retry;
            set_retry_counts(&mut failure.1.class, (retry.max_retries, retry.num_retries));
        } else if frame.first.is_some() {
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
fn selected_index(frames: &[Frame], error: &RouterError) -> Option<usize> {
    let ordered_root = frames
        .first()
        .is_some_and(|frame| frame.mode == FrameMode::Ordered);
    let unrecorded = ordered_root && !frames.iter().any(|frame| matches_error(frame, error));
    if unrecorded {
        return None;
    }
    match frames
        .iter()
        .position(|frame| frame.mode != FrameMode::Ordered)
    {
        Some(index) => frames
            .get(index)
            .is_some_and(|frame| frame.failure.is_some())
            .then_some(index),
        None => frames.iter().rposition(|frame| matches_error(frame, error)),
    }
}
fn matches_error(frame: &Frame, error: &RouterError) -> bool {
    frame
        .failure
        .as_ref()
        .is_some_and(|failure| same_failure(&failure.1, error))
}
fn same_failure(left: &RouterError, right: &RouterError) -> bool {
    (left.to_string(), Observed::from(&left.class))
        == (right.to_string(), Observed::from(&right.class))
}
