use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use tokio::task::JoinHandle;
use tokio_util::task::TaskTracker;

use crate::mcp::hook_payloads::to_llm::AuthGuardrails;
use crate::mcp::hook_payloads::{GuardrailContext, ToolArguments};
use crate::mcp::tool_precheck::data::synthetic_data;
use crate::mcp::tool_precheck::error::CheckError;
use crate::mcp::tool_precheck::hooks::McpGuardrailHooks;
use crate::mcp::tool_precheck::kwargs::{DuringHookInputs, during_kwargs};
use crate::mcp::tool_precheck::records::{RequestLogger, record_guardrail_evals};
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;

pub struct DuringHookCall<'call> {
    pub name: &'call str,
    pub arguments: &'call ToolArguments,
    pub server_name: &'call str,
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub hooks: Arc<dyn McpGuardrailHooks>,
    pub logging: Option<Arc<dyn RequestLogger>>,
    pub guardrail_context: Option<&'call GuardrailContext>,
}

// LiteLLM's _create_during_hook_task: the caller gathers the task before the call's success logging runs
pub fn spawn_during_hook_task(
    call: DuringHookCall<'_>,
    tasks: &TaskTracker,
) -> Result<JoinHandle<Result<(), ProxyHookError>>, CheckError> {
    let DuringHookCall {
        name,
        arguments,
        server_name,
        auth,
        hooks,
        logging,
        guardrail_context,
    } = call;
    let inputs = DuringHookInputs {
        name,
        arguments,
        server_name,
        auth,
        guardrail_context,
    };
    let kwargs = during_kwargs(&inputs)?;
    let hook_inputs = hooks.auth_guardrails();
    let guardrails = AuthGuardrails {
        policies: &hook_inputs.policies,
        settings: hook_inputs.settings,
    };
    let mut data = synthetic_data(&kwargs, &guardrails, logging.as_deref())?;
    let key = auth.cloned();
    Ok(tasks.spawn(async move {
        let outcome = hooks.during_call(key.as_ref(), &mut data).await;
        record_guardrail_evals(&data, logging.as_deref());
        outcome
    }))
}
