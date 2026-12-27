use super::fallbacks::{primary_order_fallback, restore_original, stamp_retries};
use crate::completion_ports::error_classes::context;
use crate::completion_ports::errors::{RETRY_SKIPPED, integer};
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
#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameMode {
    SeededOrdinary,
    SeededOrdered,
    LiveOrdinary,
    LiveOrdered,
    LiveMultiSkipped,
}
const fn seeded(mode: FrameMode) -> bool {
    matches!(mode, FrameMode::SeededOrdinary | FrameMode::SeededOrdered)
}
const fn ordered(mode: FrameMode) -> bool {
    matches!(mode, FrameMode::SeededOrdered | FrameMode::LiveOrdered)
}
struct Frame {
    depth: i64,
    target: RequestMap,
    attempts: u32,
    mode: FrameMode,
    failure: Option<BridgeFailure>,
}
pub(super) struct FallbackState {
    frames: Vec<Frame>,
}
fn depth_of(request: &RequestMap) -> i64 {
    request
        .get("fallback_depth")
        .and_then(integer)
        .unwrap_or(0_i64)
}
fn retry_target(request: &RequestMap) -> RequestMap {
    let mut target = request.clone();
    target.shift_remove(RETRY_SKIPPED);
    target
}
impl FallbackState {
    pub(super) fn new(
        router: &ProxyRouter,
        request: &RequestMap,
        failure: Option<&ErrorClass>,
    ) -> Self {
        let mut frames = Vec::new();
        if let Some(class) = failure {
            let multi_order = primary_order_fallback(router, request);
            let skips_order = matches!(
                class,
                ErrorClass::ContextWindowExceeded(_) | ErrorClass::ContentPolicyViolation(_)
            );
            let mode = if multi_order && !skips_order {
                FrameMode::SeededOrdered
            } else {
                FrameMode::SeededOrdinary
            };
            frames.push(Frame {
                depth: depth_of(request),
                target: RequestMap::new(),
                attempts: 0,
                mode,
                failure: Some(BridgeFailure {
                    original: None,
                    mapped: RouterError::from(class.clone()),
                }),
            });
        }
        Self { frames }
    }
    fn retry_frame(&mut self, depth: i64, target: &RequestMap) -> Option<usize> {
        let last = self.frames.len().checked_sub(1)?;
        let frame = self.frames.get_mut(last)?;
        if seeded(frame.mode) || frame.depth != depth || frame.target != *target {
            return None;
        }
        frame.attempts = frame.attempts.saturating_add(1);
        frame.failure = None;
        Some(last)
    }
    pub(super) fn begin(&mut self, request: &RequestMap, router: &ProxyRouter) -> usize {
        let depth = depth_of(request);
        let target = retry_target(request);
        if let Some(id) = self.retry_frame(depth, &target) {
            return id;
        }
        while self.frames.last().is_some_and(|frame| frame.depth >= depth) {
            self.frames.pop();
        }
        let multi_order = primary_order_fallback(router, &target);
        let mode = if multi_order {
            FrameMode::LiveOrdered
        } else {
            FrameMode::LiveOrdinary
        };
        let id = self.frames.len();
        self.frames.push(Frame {
            depth,
            target,
            attempts: 1,
            mode,
            failure: None,
        });
        id
    }
    pub(super) fn record_failed(&mut self, frame: usize, error: GenericError) -> RouterError {
        let mut mapped = match &error {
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
        let mode = slot.mode;
        if !seeded(mode) {
            if matches!(mode, FrameMode::LiveOrdered | FrameMode::LiveMultiSkipped) {
                slot.mode = if skips_order {
                    FrameMode::LiveMultiSkipped
                } else {
                    FrameMode::LiveOrdered
                };
            }
            if let Some(count) = slot.attempts.checked_sub(1).filter(|count| *count > 0) {
                stamp_retries(&mut mapped.class, count);
            }
        }
        slot.failure = Some(BridgeFailure {
            original: passthrough.then_some(error),
            mapped: mapped.clone(),
        });
        mapped
    }
    fn selected(&self) -> Option<usize> {
        let leaf = self.frames.len().checked_sub(1)?;
        Some(
            self.frames
                .iter()
                .take(leaf)
                .take_while(|frame| ordered(frame.mode))
                .count(),
        )
    }
    #[cfg(test)]
    pub(super) fn retained_frames(&self) -> usize {
        self.frames.len()
    }
    pub(super) fn restore(
        &mut self,
        error: RouterError,
        retry_skip: Option<String>,
    ) -> GenericError {
        let Some(index) = self.selected() else {
            return generic_from_router(error, retry_skip);
        };
        let Some(frame) = self.frames.get_mut(index) else {
            return generic_from_router(error, retry_skip);
        };
        let Some(BridgeFailure {
            original: failed_original,
            mapped,
        }) = frame.failure.take()
        else {
            return generic_from_router(error, retry_skip);
        };
        if let Some(original) = failed_original {
            return restore_original(
                original,
                mapped.failed_deployment_id,
                retry_skip,
                mapped.response_headers,
            );
        }
        generic_from_router(mapped, retry_skip)
    }
}
