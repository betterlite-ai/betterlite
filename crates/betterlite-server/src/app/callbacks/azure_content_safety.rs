use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_guardrails::azure_content_safety::error::AzureContentSafetyError;
use betterlite_guardrails::azure_content_safety::legacy::{
    LegacyAzureContentSafety, LegacyAzureContentSafetyParams,
};
use betterlite_guardrails::azure_content_safety::legacy_hooks::{
    async_post_call_success_hook, async_pre_call_hook,
};
use betterlite_guardrails::azure_content_safety::legacy_wire::ModelResponse;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::state::ServerState;

mod tests;

pub const CLASS_NAME: &str = "_PROXY_AzureContentSafety";

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error(
        "azure_content_safety is listed in litellm_settings.callbacks without litellm_settings.azure_content_safety_params"
    )]
    MissingParams,
    #[error("the azure_content_safety hook refused its params")]
    Hook(#[source] AzureContentSafetyError),
}

// the azure_content_safety arm of initialize_callbacks_on_proxy: B3728's legacy hook as a proxy callback
#[derive(Debug)]
pub struct AzureContentSafetyCallback {
    pub hook: LegacyAzureContentSafety,
}

pub fn build(state: &ServerState) -> Result<Arc<AzureContentSafetyCallback>, BuildError> {
    let Some(params) = &state.config.sections.azure_content_safety.params else {
        return Err(BuildError::MissingParams);
    };
    let legacy = LegacyAzureContentSafetyParams {
        endpoint: params.endpoint.clone(),
        api_key: params.api_key.clone(),
        // _configure_thresholds fills every category it misses, so None and an empty mapping both keep the defaults
        thresholds: params.thresholds.clone().unwrap_or_default(),
    };
    let client = state.shared.http.client.clone();
    let hook = LegacyAzureContentSafety::new(legacy, client).map_err(BuildError::Hook)?;
    Ok(Arc::new(AzureContentSafetyCallback { hook }))
}

#[async_trait]
impl ProxyCallback for AzureContentSafetyCallback {
    // the class defines async_pre_call_hook and async_post_call_success_hook only
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.pre_call = true;
        hooks.post_call.success = true;
        hooks
    }

    fn class_name(&self) -> &str {
        CLASS_NAME
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        LegacyAzureContentSafety::ENFORCES_REQUEST_CONTENT
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    async fn pre_call(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        let request: Object = convert(&*data)?;
        async_pre_call_hook(&self.hook, &request, call_type.name())
            .await
            .map_err(|error| hook_error(&error))?;
        Ok(PreCallReturn::Unchanged)
    }

    async fn post_call_success(
        &self,
        _data: &mut JsonMap,
        _user_api_key_dict: Option<&UserAPIKeyAuth>,
        response: JsonValue,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        // LiteLLM returns early for anything that is not a ModelResponse, so a body of another shape scans nothing
        let model_response = serde_json::from_value::<ModelResponse>(response).ok();
        async_post_call_success_hook(&self.hook, model_response.as_ref())
            .await
            .map_err(|error| hook_error(&error))?;
        Ok(None)
    }
}

// a violation is LiteLLM's HTTPException(400) with the hook's detail dict; an Azure failure leaves the hook as itself
fn hook_error(error: &AzureContentSafetyError) -> ProxyHookError {
    let Some(detail) = error.detail() else {
        // _handle_llm_api_exception answers an Azure HttpResponseError with its status_code when it is 400 to 599, else 500
        let status = error.status_code().as_u16();
        return ProxyHookError::from(ProxyException::new(ProxyExceptionInit {
            message: error.to_string(),
            error_type: openai_error_type_for(status).to_owned(),
            param: None,
            code: ExceptionCode::Status(i64::from(status)),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        }));
    };
    match serde_json::to_string(&detail) {
        Ok(text) => ProxyHookError::Http {
            status: error.status_code().as_u16(),
            detail: text,
        },
        Err(encode) => ProxyHookError::Other(encode.to_string()),
    }
}
