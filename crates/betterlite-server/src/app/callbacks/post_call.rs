use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthError, AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_openai::openai_base_config::Object as JsonMap;
use serde_json::Error as JsonError;

use crate::guardrails::bedrock_passthrough::event_stream::hook::PostCallSuccessHook;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::ProxyLogging;
use crate::proxy_logging::state::route_hooks::post_call_success_hook;

#[derive(Debug, thiserror::Error)]
pub enum PostCallHookError {
    // the hook's own error, unchanged
    #[error(transparent)]
    Hook(#[from] ProxyHookError),
    #[error("the request data could not be read as a JSON object")]
    Request(#[source] JsonError),
    #[error("the key fields could not be read as JSON")]
    KeyFields(#[source] JsonError),
    #[error("the key fields do not make a key")]
    Key(#[source] AuthError),
    #[error("the response could not be carried across the hook as JSON")]
    Response(#[source] JsonError),
}

// proxy_logging_obj.post_call_success_hook as the event stream rewrite calls it, over the ProxyLogging the route holds
pub struct ProxyPostCallHook {
    pub logging: Arc<ProxyLogging>,
}

impl PostCallSuccessHook for ProxyPostCallHook {
    type Error = PostCallHookError;

    async fn post_call_success_hook(
        &self,
        data: &BTreeMap<String, GuardrailValue>,
        user_api_key_dict: &BTreeMap<String, GuardrailValue>,
        response: GuardrailValue,
    ) -> Result<GuardrailValue, Self::Error> {
        let mut request_data: JsonMap = serde_json::to_value(data)
            .and_then(serde_json::from_value)
            .map_err(PostCallHookError::Request)?;
        let key_fields: BTreeMap<String, JsonData> = serde_json::to_value(user_api_key_dict)
            .and_then(serde_json::from_value)
            .map_err(PostCallHookError::KeyFields)?;
        let key = UserAPIKeyAuth::construct(AuthInput::Dict(key_fields))
            .map_err(PostCallHookError::Key)?;
        let synthetic = serde_json::to_value(response).map_err(PostCallHookError::Response)?;
        let answer =
            post_call_success_hook(&self.logging, &mut request_data, &key, synthetic).await?;
        serde_json::from_value(answer).map_err(PostCallHookError::Response)
    }
}

mod tests;
