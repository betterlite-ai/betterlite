use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::mcp_guardrail_translation::call_tool_result::CallToolResult;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::{PostCallServices, gate};
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{GuardrailCallback, GuardrailEvent, ProxyCallback};
use crate::guardrails::hook_execution::bridge::{enrich_error, record_raising_guardrail};
use crate::guardrails::hook_execution::execute::{
    CallContext, GuardrailHook, HookAnswer, HookCall, HookExecution,
};
use crate::guardrails::hook_execution::metrics::observe;

const MCP_HOOK_TYPE: &str = "post_mcp_call";

// LiteLLM's ProxyLogging.post_mcp_call_hook
pub async fn post_mcp_call_hook(
    services: &PostCallServices,
    mut response: CallToolResult,
    request_data: &mut JsonMap,
    user_api_key_dict: Option<&UserAPIKeyAuth>,
    capabilities: &CallbackCapabilities,
) -> Result<CallToolResult, ProxyHookError> {
    if !capabilities.guardrails.has_guardrail {
        return Ok(response);
    }
    let execution = services.pipelines.hooks.as_ref();
    for callback in &capabilities.resolved_callbacks {
        if !mcp_guardrail(callback.as_ref(), request_data)? {
            continue;
        }
        let body = serde_json::to_value(&response)
            .map_err(|error| ProxyHookError::Other(error.to_string()))?;
        let answer = run_mcp_guardrail(
            execution,
            callback.as_ref(),
            body,
            request_data,
            user_api_key_dict,
        )
        .await?;
        if let HookAnswer::PostCall(Some(replaced)) = answer {
            response = serde_json::from_value::<CallToolResult>(replaced)
                .map_err(|error| ProxyHookError::Other(error.to_string()))?;
        }
    }
    Ok(response)
}

// Only a CustomGuardrail on the unified path that is gated for post_mcp_call runs here
fn mcp_guardrail(
    callback: &dyn ProxyCallback,
    request_data: &JsonMap,
) -> Result<bool, ProxyHookError> {
    let Some(guardrail) = callback.guardrail() else {
        return Ok(false);
    };
    if !callback.overrides().apply_guardrail || callback.use_native_lifecycle_hooks() {
        return Ok(false);
    }
    gate(guardrail, GuardrailEvent::PostMcpCall, request_data)
}

// _run_guardrail_with_metrics with the post_mcp_call hook type, which the shared runner doesn't take
async fn run_mcp_guardrail(
    execution: &HookExecution,
    callback: &dyn ProxyCallback,
    response: JsonValue,
    request_data: &mut JsonMap,
    user_api_key_dict: Option<&UserAPIKeyAuth>,
) -> Result<HookAnswer, ProxyHookError> {
    let guardrail_name = callback
        .guardrail()
        .and_then(GuardrailCallback::guardrail_name)
        .unwrap_or_else(|| callback.class_name());
    let started_at = execution.clock.now();
    let call = HookCall {
        callback,
        hook: GuardrailHook::PostCall(response),
        context: CallContext {
            user_api_key_dict,
            call_type: HookCallType::Known(CallType::CallMcpTool),
        },
    };
    let mut outcome = execution.execute_guardrail_hook(call, request_data).await;
    if let Err(error) = &mut outcome {
        enrich_error(execution, error, callback);
        record_raising_guardrail(execution, request_data, callback, error);
    }
    observe(
        execution,
        guardrail_name,
        started_at,
        &outcome,
        MCP_HOOK_TYPE,
    );
    outcome
}
