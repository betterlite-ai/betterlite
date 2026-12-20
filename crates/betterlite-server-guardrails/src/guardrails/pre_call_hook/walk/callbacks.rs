use std::collections::BTreeSet;
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use betterlite_openai::openai_base_config::Object as JsonMap;

use super::ports::{
    EndpointPreCallHook, PreCallMode, PreCallServiceEvent, SERVICE_EVENT_THRESHOLD,
};
use super::{CallbackRun, PreCallWalk};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{GuardrailCallback, ProxyCallback};
use crate::guardrails::hook_execution::execute::process_pre_call_response;
use crate::guardrails::hook_execution::pre_call_runners::run_sequential;
use crate::guardrails::unified_guardrail::other_adapters::mcp::MCP_CALL_TYPES;

// One callback of the walk: its guardrail hook, or the proxy hook the callback brings itself
pub(super) async fn run_callback(
    walk: &PreCallWalk<'_>,
    callback: &Arc<dyn ProxyCallback>,
    data: &mut JsonMap,
    raw_snapshot: Option<&JsonMap>,
    managed: &BTreeSet<String>,
) -> Result<CallbackRun, ProxyHookError> {
    if let Some(guardrail) = callback.guardrail() {
        if matches!(walk.mode, PreCallMode::SkipGuardrails)
            || guardrail
                .guardrail_name()
                .is_some_and(|name| !name.is_empty() && managed.contains(name))
            || guardrail.run_in_parallel()
        {
            return Ok(CallbackRun::SKIPPED);
        }
        let result = run_sequential(
            walk.hook.hooks.as_ref(),
            callback.as_ref(),
            data,
            raw_snapshot,
            walk.context(),
        )
        .await;
        return callback_run(result);
    }
    if !callback.overrides().request.pre_call
        || (matches!(walk.mode, PreCallMode::GuardrailsOnly)
            && !callback.enforces_request_content())
        || (MCP_CALL_TYPES
            .iter()
            .any(|call_type| walk.call_type == *call_type)
            && walk.user_api_key_dict.is_none())
    {
        return Ok(CallbackRun::SKIPPED);
    }
    own_outcome(walk, callback, data).await
}

async fn own_outcome(
    walk: &PreCallWalk<'_>,
    callback: &Arc<dyn ProxyCallback>,
    data: &mut JsonMap,
) -> Result<CallbackRun, ProxyHookError> {
    let Some(user_api_key_dict) = walk.user_api_key_dict else {
        return Err(ProxyHookError::Other(format!(
            "the pre-call hook of {} needs the caller's key",
            callback.class_name()
        )));
    };
    let response = match endpoint_hook_for(walk, callback) {
        Some(endpoint) => {
            endpoint
                .pre_call_with_endpoint(user_api_key_dict, data, walk.call_type, walk.endpoint_type)
                .await
        }
        None => {
            callback
                .pre_call(user_api_key_dict, data, walk.call_type)
                .await
        }
    };
    callback_run(
        response.and_then(|answer| process_pre_call_response(answer, data, walk.call_type)),
    )
}

// the v3 limiter is recognized by identity, so no other callback ever sees the endpoint type
fn endpoint_hook_for(
    walk: &PreCallWalk<'_>,
    callback: &Arc<dyn ProxyCallback>,
) -> Option<Arc<dyn EndpointPreCallHook>> {
    let registered = walk.hook.endpoint_hook()?;
    if !ptr::addr_eq(Arc::as_ptr(&registered), Arc::as_ptr(callback)) {
        return None;
    }
    Some(registered)
}

pub(super) async fn report_callback(
    walk: &PreCallWalk<'_>,
    callback: &dyn ProxyCallback,
    started: SystemTime,
) {
    let Some(service_logging) = walk.hook.service_logging.as_ref() else {
        return;
    };
    let ended = walk.hook.hooks.clock.now();
    let duration = ended.duration_since(started).unwrap_or(Duration::ZERO);
    if duration <= SERVICE_EVENT_THRESHOLD {
        return;
    }
    service_logging
        .async_service_success_hook(PreCallServiceEvent {
            class_name: callback.class_name(),
            duration,
            start_time: started,
            end_time: ended,
            user_api_key_dict: walk.user_api_key_dict,
        })
        .await;
}

fn callback_run(result: Result<(), ProxyHookError>) -> Result<CallbackRun, ProxyHookError> {
    match result {
        Ok(()) => Ok(CallbackRun::RAN),
        Err(ProxyHookError::SensitiveDataRoute(route)) => Ok(CallbackRun {
            ran: true,
            routed: Some(route),
        }),
        Err(error) => Err(error),
    }
}

// a scan_raw_request guardrail reads the snapshot taken before any guardrail or pipeline ran
pub(super) fn raw_request_snapshot(
    callbacks: &[Arc<dyn ProxyCallback>],
    data: &JsonMap,
) -> Option<JsonMap> {
    let scans = callbacks.iter().any(|callback| {
        callback
            .guardrail()
            .is_some_and(GuardrailCallback::scan_raw_request)
    });
    scans.then(|| data.clone())
}

pub(super) fn parallel_guardrails(
    callbacks: &[Arc<dyn ProxyCallback>],
    managed: &BTreeSet<String>,
    mode: PreCallMode,
) -> Vec<Arc<dyn ProxyCallback>> {
    if matches!(mode, PreCallMode::SkipGuardrails) {
        return Vec::new();
    }
    callbacks
        .iter()
        .filter(|callback| {
            callback.guardrail().is_some_and(|guardrail| {
                guardrail.run_in_parallel()
                    && !guardrail
                        .guardrail_name()
                        .is_some_and(|name| !name.is_empty() && managed.contains(name))
            })
        })
        .cloned()
        .collect()
}
