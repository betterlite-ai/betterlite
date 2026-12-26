use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_ops::hooks::cache_control_permissions::{
    CacheControlCallData, CacheControlPermissions, CacheControlPermissionsError,
};

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};

const CALLBACK_NAME: &str = "_PROXY_CacheControlCheck";

pub(super) struct CacheControlCheck;

#[async_trait]
impl ProxyCallback for CacheControlCheck {
    fn overrides(&self) -> HookOverrides {
        super::PRE_CALL_OVERRIDES
    }

    fn class_name(&self) -> &'static str {
        CALLBACK_NAME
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

    async fn pre_call(
        &self,
        auth: &UserAPIKeyAuth,
        data: &mut JsonMap,
        _call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        let call_data = cache_call_data(data);
        CacheControlPermissions
            .async_pre_call_hook(auth, None, &call_data, "")
            .await
            .map_err(|error| cache_control_error(&error))?;
        Ok(PreCallReturn::Unchanged)
    }
}

fn cache_call_data(data: &JsonMap) -> CacheControlCallData {
    let cache: Option<JsonData> = data
        .get("cache")
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    CacheControlCallData { cache }
}

fn cache_control_error(error: &CacheControlPermissionsError) -> ProxyHookError {
    ProxyHookError::Http {
        status: error.status_code().as_u16(),
        detail: error.to_string(),
    }
}
