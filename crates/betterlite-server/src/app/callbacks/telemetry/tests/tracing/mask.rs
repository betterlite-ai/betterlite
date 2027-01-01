use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::callback_caps::traits::{
    FailureReply, GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_openai::openai_base_config::Object as JsonMap;

pub(super) struct Mask;
#[async_trait]
impl ProxyCallback for Mask {
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.pre_call = true;
        hooks.post_call.failure = true;
        hooks
    }
    fn class_name(&self) -> &str {
        "Mask"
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
        _request: &mut JsonMap,
        _error: &ProxyHookError,
        _key: &UserAPIKeyAuth,
        _traceback: Option<&str>,
    ) -> Result<FailureReply, ProxyHookError> {
        tokio::task::yield_now().await;
        Ok(FailureReply::Replace(HttpException {
            status: 403,
            detail: "access denied".to_owned(),
        }))
    }
    async fn pre_call(
        &self,
        _auth: &UserAPIKeyAuth,
        data: &mut JsonMap,
        _kind: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        let masked: JsonValue =
            serde_json::from_str(r#"[{"role":"user","content":"masked"}]"#).unwrap();
        data.insert("messages".to_owned(), masked);
        Ok(PreCallReturn::Data(data.clone()))
    }
}
