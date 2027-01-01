use std::sync::Arc;

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::HandlerHooks;
use crate::api::image_routes::hooks::ImageHooks;
use crate::api::image_routes::success::Logging;
use crate::guardrails::callback_caps::errors::ProxyHookError;

#[async_trait]
impl ImageHooks for HandlerHooks {
    fn success_status(&self, call_id: &str) {
        self.succeeded(call_id);
    }

    // the hooks' edits to the data stay for the headers and the failure answer
    async fn post_call_hook(
        &self,
        data: &mut JsonMap,
        key: &UserAPIKeyAuth,
        body: JsonValue,
        hidden: &mut JsonMap,
        logging: Option<&Logging>,
    ) -> Result<JsonValue, ProxyHookError> {
        let state = logging.map(Arc::as_ref);
        self.post_success(data, key, body, hidden, state).await
    }

    async fn headers_hook(
        &self,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
        response: &JsonValue,
        request_headers: &HeaderMap,
    ) -> HeaderMap {
        self.response_headers(data, key, response, request_headers)
            .await
    }

    async fn failure(&self, data: &JsonMap, key: &UserAPIKeyAuth, error: &ProxyHookError) {
        self.failed(key, data, error).await;
    }
}
