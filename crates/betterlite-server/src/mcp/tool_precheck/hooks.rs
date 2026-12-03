use std::collections::BTreeMap;
use std::mem::take;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthError, AuthInput, UserAPIKeyAuth};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_guardrail_policy::GuardrailPolicySettings;
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::registry::PolicyRegistry;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::passthrough::EndpointType;
use crate::proxy_logging::state::ProxyLogging;
use crate::proxy_logging::state::route_hooks;

pub struct AuthGuardrailsInputs {
    pub policies: PolicyRegistry,
    pub settings: GuardrailPolicySettings,
}

#[async_trait]
pub trait McpGuardrailHooks: Send + Sync {
    fn auth_guardrails(&self) -> AuthGuardrailsInputs;
    async fn pre_call(
        &self,
        key: Option<&UserAPIKeyAuth>,
        data: &mut JsonMap,
    ) -> Result<(), ProxyHookError>;
    async fn during_call(
        &self,
        key: Option<&UserAPIKeyAuth>,
        data: &mut JsonMap,
    ) -> Result<(), ProxyHookError>;
}

// LiteLLM dispatches through proxy_logging_obj, so the live implementation is B8399's ProxyLogging with its call_mcp_tool call type
pub struct ProxyLoggingHooks {
    pub logging: Arc<ProxyLogging>,
    pub policies: Arc<Mutex<PolicyRegistry>>,
    pub premium_user: bool,
}

#[async_trait]
impl McpGuardrailHooks for ProxyLoggingHooks {
    fn auth_guardrails(&self) -> AuthGuardrailsInputs {
        let policies = self
            .policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        AuthGuardrailsInputs {
            policies,
            settings: GuardrailPolicySettings {
                premium_user: self.premium_user,
                limits: ApiLimits::default(),
            },
        }
    }

    async fn pre_call(
        &self,
        key: Option<&UserAPIKeyAuth>,
        data: &mut JsonMap,
    ) -> Result<(), ProxyHookError> {
        let record = hook_key(key)?;
        let passed = take(data);
        let hook_output = route_hooks::pre_call_hook(
            self.logging.as_ref(),
            &record,
            Some(passed),
            CallType::CallMcpTool,
            EndpointType::Generic,
        )
        .await?;
        if let Some(updated) = hook_output {
            *data = updated;
        }
        Ok(())
    }

    async fn during_call(
        &self,
        key: Option<&UserAPIKeyAuth>,
        data: &mut JsonMap,
    ) -> Result<(), ProxyHookError> {
        route_hooks::during_call_hook(
            self.logging.as_ref(),
            data,
            &hook_key(key)?,
            CallType::CallMcpTool,
        )
        .await
    }
}

// route_hooks needs a key, and LiteLLM hands the hook None; an empty auth record is the anonymous principal
fn hook_key(key: Option<&UserAPIKeyAuth>) -> Result<UserAPIKeyAuth, ProxyHookError> {
    let Some(record) = key else {
        return UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
            .map_err(|error| anonymous_key_error(&error));
    };
    Ok(record.clone())
}

fn anonymous_key_error(error: &AuthError) -> ProxyHookError {
    ProxyHookError::Other(format!(
        "the anonymous MCP guardrail principal could not be built: {error}"
    ))
}
