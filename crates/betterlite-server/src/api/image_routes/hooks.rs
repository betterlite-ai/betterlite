use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::success::Logging;
use crate::guardrails::callback_caps::errors::ProxyHookError;

// the four ProxyLogging steps LiteLLM's image handlers run after their call; HandlerHooks serves them in production
#[async_trait]
pub(crate) trait ImageHooks: Send + Sync {
    fn success_status(&self, call_id: &str);

    async fn post_call_hook(
        &self,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
        body: Json,
        logging: Option<&Logging>,
    ) -> Result<Json, ProxyHookError>;

    async fn headers_hook(
        &self,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
        response: &Json,
        request_headers: &HeaderMap,
    ) -> HeaderMap;

    async fn failure(&self, data: &JsonMap, key: &UserAPIKeyAuth, error: &ProxyHookError);
}
