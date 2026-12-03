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
use secrecy::{ExposeSecret as _, SecretString};
use subtle::ConstantTimeEq as _;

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

// MCPJWTSigner stamps a live channel bearer token under this header, which LiteLLM's credential list predates
const CHANNEL_TOKEN_HEADER: &str = "x-mcp-channel-token";

// LiteLLM's pre_call_tool_check returns only what it changed: the arguments when a hook modified them and the headers a hook injected
#[derive(Clone, Default)]
pub struct PreCallHookResult {
    pub arguments: Option<ToolArguments>,
    // a hook can stamp a live credential on a header, so a value stays a secret until it is sent upstream
    pub extra_headers: Option<BTreeMap<String, SecretString>>,
}

impl PartialEq for PreCallHookResult {
    fn eq(&self, other: &Self) -> bool {
        if self.arguments != other.arguments {
            return false;
        }
        match (&self.extra_headers, &other.extra_headers) {
            (None, None) => true,
            (Some(left), Some(right)) => headers_equal(left, right),
            (None, Some(_)) | (Some(_), None) => false,
        }
    }
}

impl Eq for PreCallHookResult {}

// a hook-injected header can carry a live credential, so Debug prints credential values redacted
impl fmt::Debug for PreCallHookResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreCallHookResult")
            .field("arguments", &self.arguments)
            .field(
                "extra_headers",
                &printable_headers(self.extra_headers.as_ref()),
            )
            .finish()
    }
}

// header values are credentials, so they compare on the bytes in constant time; only map keys, which are not secret, fail fast
fn headers_equal(
    left: &BTreeMap<String, SecretString>,
    right: &BTreeMap<String, SecretString>,
) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut equal = true;
    for (name, value) in left {
        let Some(found) = right.get(name) else {
            return false;
        };
        let same = found
            .expose_secret()
            .as_bytes()
            .ct_eq(value.expose_secret().as_bytes());
        equal &= bool::from(same);
    }
    equal
}

fn printable_headers<'headers>(
    headers: Option<&'headers BTreeMap<String, SecretString>>,
) -> Option<BTreeMap<&'headers str, &'headers str>> {
    let Some(entries) = headers else {
        return None;
    };
    let mut printable = BTreeMap::new();
    for (name, value) in entries {
        printable.insert(name.as_str(), printable_header_value(name, value));
    }
    Some(printable)
}

fn printable_header_value<'value>(name: &str, value: &'value SecretString) -> &'value str {
    let lower = name.to_lowercase();
    let credential =
        CREDENTIAL_HEADER_NAMES.contains(&lower.as_str()) || lower == CHANNEL_TOKEN_HEADER;
    if credential {
        REDACTED_VALUE
    } else {
        value.expose_secret()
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
    if let Some(headers) = modified.extra_headers.filter(|entries| !entries.is_empty()) {
        result.extra_headers = Some(
            headers
                .into_iter()
                .map(|(name, value)| (name, SecretString::from(value)))
                .collect(),
        );
    }
    Ok(result)
}
