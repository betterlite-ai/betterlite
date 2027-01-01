use std::sync::Arc;

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;

use super::HandlerHooks;
use crate::api::image_routes::hooks::ImageHooks;
use crate::api::image_routes::success::Logging;
use crate::guardrails::callback_caps::errors::ProxyHookError;

#[async_trait]
impl ImageHooks for HandlerHooks {
    fn success_status(&self, call_id: &str) {
        self.succeeded(call_id);
    }

    // the hooks may rewrite the data, but the image handlers keep their own copy for the headers
    async fn post_call_hook(
        &self,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
        body: Json,
        logging: Option<&Logging>,
    ) -> Result<Json, ProxyHookError> {
        let mut held = data.clone();
        let sent = convert::<Json, JsonValue>(&body)?;
        let answered = self
            .post_success(&mut held, key, sent, logging.map(Arc::as_ref))
            .await?;
        convert(&answered)
    }

    async fn headers_hook(
        &self,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
        response: &Json,
        request_headers: &HeaderMap,
    ) -> HeaderMap {
        match convert::<Json, JsonValue>(response) {
            Ok(answered) => {
                self.response_headers(data, key, &answered, request_headers)
                    .await
            }
            Err(error) => {
                tracing::warn!(%error, "the image answer has no JSON form, so the headers hook is skipped");
                HeaderMap::new()
            }
        }
    }

    async fn failure(&self, data: &JsonMap, key: &UserAPIKeyAuth, error: &ProxyHookError) {
        self.failed(key, data, error).await;
    }
}
