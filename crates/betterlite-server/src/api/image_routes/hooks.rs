use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::success::Logging;
use crate::guardrails::callback_caps::errors::ProxyHookError;

#[async_trait]
pub(crate) trait ImageHooks: Send + Sync {
    fn success_status(&self, call_id: &str);

    async fn post_call_hook(
        &self,
        data: &mut JsonMap,
        key: &UserAPIKeyAuth,
        body: JsonValue,
        hidden: &mut JsonMap,
        logging: Option<&Logging>,
    ) -> Result<JsonValue, ProxyHookError>;

    async fn headers_hook(
        &self,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
        response: &JsonValue,
        request_headers: &HeaderMap,
    ) -> HeaderMap;

    async fn failure(&self, data: &JsonMap, key: &UserAPIKeyAuth, error: &ProxyHookError);
}
