use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;

use super::HandlerHooks;
use crate::api::audio_routes::calls::{
    AudioCallType, AudioFailure, AudioHooks, HttpFailure, generic_failure,
};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::overlay;

const RATE_LIMIT_CODE: &str = "429";

#[async_trait]
impl AudioHooks for HandlerHooks {
    async fn pre_call_hook(
        &self,
        call_type: AudioCallType,
        key: &UserAPIKeyAuth,
        data: &mut JsonObject,
    ) -> Result<(), AudioFailure> {
        let hook_type = match call_type {
            AudioCallType::Speech => CallType::Aspeech,
            // the transcription handler names its hook call type without the a prefix
            AudioCallType::Transcription => CallType::Transcription,
        };
        let mut sent = convert::<JsonObject, JsonMap>(data).map_err(|error| raised(&error))?;
        self.pre_call(key, &mut sent, hook_type)
            .await
            .map_err(|error| raised(&error))?;
        *data = convert::<JsonMap, JsonObject>(&sent).map_err(|error| raised(&error))?;
        Ok(())
    }

    fn request_succeeded(&self, call_id: &str) {
        self.succeeded(call_id);
    }

    async fn response_headers_hook(
        &self,
        key: &UserAPIKeyAuth,
        data: &JsonObject,
        response: &JsonValue,
        request_headers: &HeaderMap,
    ) -> HeaderMap {
        match convert::<JsonObject, JsonMap>(data) {
            Ok(hooked) => {
                self.response_headers(&hooked, key, response, request_headers)
                    .await
            }
            Err(error) => {
                tracing::warn!(%error, "the audio data has no JSON object form, so the headers hook is skipped");
                HeaderMap::new()
            }
        }
    }

    async fn post_call_failure_hook(
        &self,
        key: &UserAPIKeyAuth,
        data: &JsonObject,
        failure: &AudioFailure,
    ) {
        let error = match failure {
            AudioFailure::Proxy(exception) | AudioFailure::Other(exception) => {
                ProxyHookError::Proxy(exception.clone())
            }
            AudioFailure::Http(http) => ProxyHookError::Http {
                status: http.status,
                detail: http.detail.clone(),
            },
        };
        match convert::<JsonObject, JsonMap>(data) {
            Ok(held) => self.failed(key, &held, &error).await,
            Err(problem) => {
                tracing::warn!(%problem, "the audio data has no JSON object form, so the failure hook is skipped");
            }
        }
    }
}

// the hook's raise as the audio routes render it: the limiters' ProxyRateLimitError and any HTTPException keep their status and headers
fn raised(error: &ProxyHookError) -> AudioFailure {
    match error {
        ProxyHookError::Proxy(exception) if exception.code == RATE_LIMIT_CODE => {
            let mut headers = HeaderMap::new();
            overlay(&mut headers, exception.headers.clone());
            AudioFailure::Http(Box::new(HttpFailure {
                status: 429,
                detail: exception.message.clone(),
                headers,
            }))
        }
        ProxyHookError::Proxy(exception) => AudioFailure::Proxy(exception.clone()),
        ProxyHookError::Http { status, detail } => AudioFailure::Http(Box::new(HttpFailure {
            status: *status,
            detail: detail.clone(),
            headers: HeaderMap::new(),
        })),
        ProxyHookError::GuardrailRaised {
            message, status, ..
        } => AudioFailure::Http(Box::new(HttpFailure {
            status: *status,
            detail: message.clone(),
            headers: HeaderMap::new(),
        })),
        ProxyHookError::Provider { status, message } => AudioFailure::Other(generic_failure(
            message.clone(),
            None,
            None,
            Some(*status),
            None,
        )),
        other @ (ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_)) => {
            AudioFailure::Other(generic_failure(other.to_string(), None, None, None, None))
        }
    }
}
