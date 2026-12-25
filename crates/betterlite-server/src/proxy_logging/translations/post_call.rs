use std::collections::BTreeMap;
use std::sync::Weak;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;

use crate::app::callbacks::post_call::{PostCallHookError, ProxyPostCallHook};
use crate::guardrails::bedrock_passthrough::event_stream::hook::PostCallSuccessHook;
use crate::proxy_logging::state::ProxyLogging;

#[derive(Debug, thiserror::Error)]
pub enum RegistryPostCallError {
    #[error("the proxy logging the translation registry belongs to is gone")]
    Dropped,
    #[error(transparent)]
    Hook(#[from] PostCallHookError),
}

// The registry lives on ProxyLogging, so a strong reference here would keep ProxyLogging alive forever
#[derive(Clone)]
pub struct RegistryPostCall(pub Weak<ProxyLogging>);

impl PostCallSuccessHook for RegistryPostCall {
    type Error = RegistryPostCallError;

    async fn post_call_success_hook(
        &self,
        data: &BTreeMap<String, GuardrailValue>,
        user_api_key_dict: &BTreeMap<String, GuardrailValue>,
        response: GuardrailValue,
    ) -> Result<GuardrailValue, Self::Error> {
        let logging = self.0.upgrade().ok_or(RegistryPostCallError::Dropped)?;
        let hook = ProxyPostCallHook { logging };
        Ok(hook
            .post_call_success_hook(data, user_api_key_dict, response)
            .await?)
    }
}
