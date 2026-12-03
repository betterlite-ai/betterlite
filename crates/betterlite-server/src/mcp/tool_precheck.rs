pub mod checks;
pub mod data;
pub mod during;
pub mod error;
pub mod hooks;
pub mod kwargs;
pub mod records;

mod tests;

use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fmt;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::credential_headers::{CREDENTIAL_HEADER_NAMES, REDACTED_VALUE};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::mcp::catalog_guard::headers::HeaderSanitizeContext;
use crate::mcp::hook_payloads::kwargs::mcp_response_to_kwargs;
use crate::mcp::hook_payloads::to_llm::AuthGuardrails;
use crate::mcp::hook_payloads::{
    GuardrailContext, GuardrailHookData, McpHookKwargs, ToolArguments,
};
use crate::mcp::tool_precheck::checks::KeyTeamToolAccess;
use crate::mcp::tool_precheck::error::{CheckError, PreCheckError};
use crate::mcp::tool_precheck::hooks::McpGuardrailHooks;
use crate::mcp::tool_precheck::records::{RequestLogger, record_guardrail_evals};

// LiteLLM's pre_call_tool_check returns only what it changed: the arguments when a hook modified them and the headers a hook injected
#[derive(Clone, Default, PartialEq, Eq)]
pub struct PreCallHookResult {
    pub arguments: Option<ToolArguments>,
    pub extra_headers: Option<BTreeMap<String, String>>,
}

// a hook-injected header can carry a live credential, so Debug prints credential values redacted
impl fmt::Debug for PreCallHookResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Option<BTreeMap<&str, &str>> = self.extra_headers.as_ref().map(|headers| {
            headers
                .iter()
                .map(|(name, value)| {
                    let printable =
                        if CREDENTIAL_HEADER_NAMES.contains(&name.to_lowercase().as_str()) {
                            REDACTED_VALUE
                        } else {
                            value.as_str()
                        };
                    (name.as_str(), printable)
                })
                .collect()
        });
        formatter
            .debug_struct("PreCallHookResult")
            .field("arguments", &self.arguments)
            .field("extra_headers", &headers)
            .finish()
    }
}

pub struct PreCallCheck<'call, Access: StdError + Send + Sync + 'static> {
    pub name: &'call str,
    pub arguments: &'call ToolArguments,
    pub server_name: &'call str,
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub hooks: Option<&'call dyn McpGuardrailHooks>,
    pub access: &'call dyn KeyTeamToolAccess<Error = Access>,
    pub server: &'call MCPServer,
    pub prefix_policy: PrefixPolicy,
    pub raw_headers: &'call BTreeMap<String, String>,
    pub header_context: &'call HeaderSanitizeContext<'call>,
    pub logging: Option<&'call dyn RequestLogger>,
    pub guardrail_context: Option<&'call GuardrailContext>,
}

// Authorization runs whether or not a logger exists; only the guardrail hooks depend on the hooks handle
pub async fn pre_call_check<Access>(
    check: PreCallCheck<'_, Access>,
) -> Result<PreCallHookResult, PreCheckError<Access>>
where
    Access: StdError + Send + Sync + 'static,
{
    authorized(&check).await?;
    let Some(hooks) = check.hooks else {
        return Ok(PreCallHookResult::default());
    };
    run_pre_call_hook(&check, hooks).await
}

async fn authorized<Access>(check: &PreCallCheck<'_, Access>) -> Result<(), PreCheckError<Access>>
where
    Access: StdError + Send + Sync + 'static,
{
    checks::check_tool_allowed(check.name, check.server, &check.prefix_policy)?;
    if let Some(auth) = check.auth {
        checks::check_key_team_tool(check.access, check.name, check.server, auth).await?;
    }
    checks::check_allowed_params(
        check.name,
        check.arguments,
        check.server,
        &check.prefix_policy,
    )?;
    Ok(())
}

async fn run_pre_call_hook<Access>(
    check: &PreCallCheck<'_, Access>,
    hooks: &dyn McpGuardrailHooks,
) -> Result<PreCallHookResult, PreCheckError<Access>>
where
    Access: StdError + Send + Sync + 'static,
{
    let inputs = kwargs::PreCallHookInputs {
        name: check.name,
        arguments: check.arguments,
        server_name: check.server_name,
        auth: check.auth,
        server: check.server,
        raw_headers: check.raw_headers,
        header_context: check.header_context,
        guardrail_context: check.guardrail_context,
    };
    let hook_kwargs = kwargs::pre_call_kwargs(&inputs)?;
    let hook_inputs = hooks.auth_guardrails();
    let guardrails = AuthGuardrails {
        policies: &hook_inputs.policies,
        settings: hook_inputs.settings,
    };
    let mut data = data::synthetic_data(&hook_kwargs, &guardrails, check.logging)?;
    let outcome = hooks.pre_call(check.auth, &mut data).await;
    record_guardrail_evals(&data, check.logging);
    if let Err(error) = outcome {
        log_blocked(&error);
        return Err(PreCheckError::Check(CheckError::Hooks(error)));
    }
    Ok(hook_result(&data, &hook_kwargs, check.arguments)?)
}

// LiteLLM logs the block for a raised guardrail and an HTTPException, and nothing for any other hook failure
fn log_blocked(error: &ProxyHookError) {
    match error {
        ProxyHookError::Http { .. } | ProxyHookError::GuardrailRaised { .. } => {
            tracing::error!("Guardrail blocked MCP tool call pre call: {error}");
        }
        ProxyHookError::Proxy(_)
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_) => {}
    }
}

fn hook_result(
    data: &JsonMap,
    original: &McpHookKwargs,
    arguments: &ToolArguments,
) -> Result<PreCallHookResult, CheckError> {
    let hook_data: GuardrailHookData =
        serde_json::from_value(JsonValue::Object(data.clone())).map_err(CheckError::HookData)?;
    let modified = mcp_response_to_kwargs(Some(&hook_data), original.clone());
    let mut result = PreCallHookResult::default();
    if modified.arguments != *arguments {
        result.arguments = Some(modified.arguments);
    }
    if let Some(headers) = modified.extra_headers.filter(|headers| !headers.is_empty()) {
        result.extra_headers = Some(headers);
    }
    Ok(result)
}
