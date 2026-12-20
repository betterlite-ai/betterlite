use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_guardrail_policy::GuardrailPolicySettings;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::registry::PolicyRegistry;

use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;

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
