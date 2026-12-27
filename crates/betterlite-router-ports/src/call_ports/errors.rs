pub(super) use super::fallbacks::generic_from_router;
use super::fallbacks::{RetryBudget, restore_original};
use crate::completion_ports::errors::{integer, text};
pub(super) use crate::completion_ports::fallback_support::fallback_error;
use crate::completion_ports::fallbacks::FallbacksConfig;
use crate::completion_ports::routing::eligibility::{
    marker_of, request_key, set_retry_counts, stamp_len,
};
use crate::completion_ports::routing::retry_error;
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
use std::collections::BTreeSet;
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};
struct BridgeFailure(Option<GenericError>, RouterError);
#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameMode {
    Ordinary,
    Ordered,
    Skipped,
}
pub(super) struct Frame {
    key: Option<(u64, usize)>,
    mode: FrameMode,
    failure: Option<BridgeFailure>,
    depth: i64,
    max_fallbacks: i64,
    stamp: Option<usize>,
    mock: Option<&'static str>,
    masked: bool,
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
    run: FallbackRun,
    seen_mocks: BTreeSet<String>,
    terminal: Option<usize>,
    pub(super) health: Arc<Mutex<Vec<usize>>>,
}
impl Frame {
    fn for_request(router: &ProxyRouter, request: &RequestMap) -> Self {
        Self {
            key: Some(request_key(request)),
            mode: if has_orders(router, request) {
                FrameMode::Ordered
            } else {
                FrameMode::Ordinary
            },
            failure: None,
            depth: request.get("fallback_depth").and_then(integer).unwrap_or(0),
            max_fallbacks: request
                .get("max_fallbacks")
                .and_then(integer)
                .unwrap_or(i64::MAX),
            stamp: stamp_len(request),
            mock: None,
            masked: false,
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
            frame.key = None;
            frame.set_mode(&class);
            frame.failure = Some(BridgeFailure(None, RouterError::from(class)));
            frames.push(frame);
        }
        Self {
            frames,
            router: Arc::clone(router),
            budget: RetryBudget::new(router, config, run),
            run: run.clone(),
            seen_mocks: BTreeSet::new(),
            terminal: None,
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
    fn parent_index(&self, next: &Frame) -> Option<usize> {
        self.frames
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, parent)| {
                let child = parent.depth < next.depth
                    && parent.depth < parent.max_fallbacks
                    && match (parent.stamp, next.stamp) {
                        (Some(old), Some(new)) => old < new || (old == new && parent.key.is_none()),
                        (Some(_), None) => false,
                        (None, _) => true,
                    };
                child.then_some(index)
            })
    }
    fn enter(&mut self, mut next: Frame) -> usize {
        let keep = self.parent_index(&next).map_or(0, |index| index + 1);
        self.settle_health();
        self.frames.truncate(keep);
        if let Some(parent) = self
            .frames
            .last_mut()
            .filter(|f| f.mode == FrameMode::Ordered)
        {
            parent.failure = None;
            parent.first = None;
        }
        next.masked = self
            .frames
            .iter()
            .any(|frame| frame.mode != FrameMode::Ordered && frame.failure.is_some());
        let index = self.frames.len();
        self.frames.push(next);
        index
    }
    fn start_mock(
        &mut self,
        index: usize,
        request: &RequestMap,
        switch: &'static str,
    ) -> Result<usize, RouterError> {
        let model = text(request, "model").unwrap_or_default().to_owned();
        let mut probe = RequestMap::new();
        probe.insert(String::from("model"), Json::Text(model));
        probe.insert(switch.to_owned(), Json::Bool(true));
        let Some(class) = mock_fallback_seed(&probe, &self.run) else {
            return Ok(index);
        };
        let mapped = RouterError::from(class);
        let mut retry = retry_error(&mapped);
        retry.num_retries = Some(0);
        if let Some(frame) = self.frames.get_mut(index) {
            frame.set_mode(&mapped.class);
            if !frame.masked {
                frame.failure = Some(BridgeFailure(None, mapped));
            }
        }
        self.terminal = Some(index);
        Err(retry)
    }
    pub(super) fn begin(
        &mut self,
        request: &RequestMap,
        num_retries: Option<i64>,
    ) -> Result<usize, RouterError> {
        let key = request_key(request);
        let last = self.frames.len().saturating_sub(1);
        if self
            .frames
            .get(last)
            .is_some_and(|frame| frame.key.as_ref() == Some(&key))
        {
            let mock = self.frames.get_mut(last).and_then(|frame| {
                frame.attempts = frame.attempts.saturating_add(1);
                frame.failure = None;
                frame.mock
            });
            self.terminal = None;
            let mut log = self.health.lock().unwrap_or_else(PoisonError::into_inner);
            log.clear();
            drop(log);
            if let Some(switch) = mock {
                return self.start_mock(last, request, switch);
            }
            return Ok(last);
        }
        let pending = marker_of(request).filter(|(_kind, id)| !self.seen_mocks.contains(id));
        let mut next = Frame::for_request(&self.router, request);
        next.attempts = 1;
        next.request_num_retries = num_retries;
        next.mock = pending.as_ref().map(|(switch, _)| *switch);
        let index = self.enter(next);
        self.terminal = None;
        let Some((switch, id)) = pending else {
            return Ok(index);
        };
        self.seen_mocks.insert(id);
        self.start_mock(index, request, switch)
    }
    pub(super) fn record_failed(&mut self, frame: usize, error: GenericError) -> RouterError {
        let (original, mapped) = match error {
            GenericError::Failed(failure)
                if matches!(&failure.cause, FailureCause::Passthrough(_)) =>
            {
                let mapped = generic_failure_router(&failure);
                (Some(GenericError::Failed(failure)), mapped)
            }
            other @ GenericError::Failed(_) | other @ GenericError::UnknownCallType(_) => {
                (None, router_from_generic(other))
            }
        };
        let retry = retry_error(&mapped);
        if let Some(slot) = self.frames.get_mut(frame) {
            slot.set_mode(&mapped.class);
            if !slot.masked {
                let observed = Observed::from(&mapped.class);
                let count = mapped.class.metadata().retry.num_retries;
                slot.first.get_or_insert((observed, count));
                slot.failure = Some(BridgeFailure(original, mapped));
            }
        }
        self.terminal = Some(frame);
        retry
    }
    pub(super) fn restore(
        &mut self,
        error: RouterError,
        retry_skip: Option<String>,
    ) -> GenericError {
        self.settle_health();
        let mut frames = mem::take(&mut self.frames);
        let index = selected_index(&frames, self.terminal);
        let Some(frame) = index.and_then(|selected| frames.get_mut(selected)) else {
            return generic_from_router(error, retry_skip);
        };
        let Some(mut failure) = frame.failure.take() else {
            return generic_from_router(error, retry_skip);
        };
        let terminal = self.terminal == index;
        if terminal
            && (failure.1.to_string(), Observed::from(&failure.1.class))
                != (error.to_string(), Observed::from(&error.class))
        {
            return generic_from_router(error, retry_skip);
        }
        if frame.first.is_some() {
            if terminal {
                let retry = error.class.metadata().retry;
                set_retry_counts(&mut failure.1.class, (retry.max_retries, retry.num_retries));
            } else {
                self.budget.finalize(&self.router, frame, &mut failure.1);
            }
        }
        let BridgeFailure(original_error, mapped) = failure;
        if let Some(original) = original_error {
            let (id, headers) = (mapped.failed_deployment_id, mapped.response_headers);
            restore_original(original, id, retry_skip, headers)
        } else {
            generic_from_router(mapped, retry_skip)
        }
    }
}
fn selected_index(frames: &[Frame], terminal: Option<usize>) -> Option<usize> {
    let index = frames
        .iter()
        .position(|frame| frame.mode != FrameMode::Ordered)
        .or(terminal)?;
    frames
        .get(index)
        .is_some_and(|frame| frame.failure.is_some())
        .then_some(index)
}
