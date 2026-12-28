use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::prometheus::failure::exception::LabelException;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_ops::prometheus_hooks::hooks::PrometheusHooks;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    FailureReply, GuardrailCallback, HookOverrides, ProxyCallback,
};
use crate::proxy_logging::failure_ports::facts::hook_error_facts;

// type(self).__name__ of the logger litellm.callbacks holds
const CLASS_NAME: &str = "PrometheusLogger";

// PrometheusLogger in the proxy failure walk: the same collectors the logger writes, and the client's error always kept
pub struct PrometheusProxyHook {
    pub hooks: Arc<PrometheusHooks>,
}

#[async_trait]
impl ProxyCallback for PrometheusProxyHook {
    // PrometheusLogger defines async_post_call_success_hook and async_post_call_failure_hook and no other proxy hook
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.post_call.success = true;
        hooks.post_call.failure = true;
        hooks
    }

    fn class_name(&self) -> &'static str {
        CLASS_NAME
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    async fn post_call_failure(
        &self,
        request_data: &mut JsonMap,
        original_exception: &ProxyHookError,
        user_api_key_dict: &UserAPIKeyAuth,
        _traceback: Option<&str>,
    ) -> Result<FailureReply, ProxyHookError> {
        let exception = LabelException::from_facts(&hook_error_facts(original_exception));
        self.hooks
            .async_post_call_failure_hook(request_data, &exception, user_api_key_dict)
            .await;
        Ok(FailureReply::Original)
    }
}
