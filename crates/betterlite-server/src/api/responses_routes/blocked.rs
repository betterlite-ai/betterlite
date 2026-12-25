use crate::api::responses_read_routes::{
    error::{failure_response, internal},
    processor::ProviderFailure,
};
use crate::api::vector_file_routes::failure::exception_response;
use crate::routes::chat::call_hooks::failure::{RaisedAt, hook_exception};
use async_trait::async_trait;
use axum::{
    Json,
    body::Body,
    response::{IntoResponse as _, Response},
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_guardrails::guardrail_base::failure::ModifyResponseFailure;
use betterlite_openai::openai_base_config::Object;
use betterlite_server_guardrails::failure_hook::hook::{FailureHook, FailureHookInput, FailureKey};
use betterlite_server_guardrails::guardrails::callback_caps::{
    errors::{ModifiedResponseError, ProxyHookError},
    traits::ProxyCallback,
};
use betterlite_server_guardrails::guardrails::responses_translation::block_events::{
    BlockStamp, build_block_sse_chunks, build_blocked_response,
};
use std::sync::Arc;
use uuid::Uuid;

// The standalone pre-call step has no installed guardrail callbacks. B8804 installs this port beside it.
#[async_trait]
pub(crate) trait CreateGuardrail: Send + Sync {
    async fn check(&self, data: &Object) -> Result<(), Box<ModifyResponseFailure>>;
}

pub struct FailureReporter {
    pub hook: Arc<FailureHook>,
    pub callbacks: Vec<Arc<dyn ProxyCallback>>,
}

#[async_trait]
pub(crate) trait FailureDispatch: Send + Sync {
    async fn report(
        &self,
        error: &ModifyResponseFailure,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), ProviderFailure>;
}

#[async_trait]
impl FailureDispatch for FailureReporter {
    async fn report(
        &self,
        error: &ModifyResponseFailure,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), ProviderFailure> {
        let mut data = transcode(&error.request_data)
            .map_err(|rewrite_error| ProviderFailure::status(500, rewrite_error.to_string()))?;
        let raised = raised_error(error)
            .map_err(|proxy_error| ProviderFailure::status(500, proxy_error.to_string()))?;
        let replacement = self
            .hook
            .post_call_failure_hook(FailureHookInput {
                request_data: &mut data,
                error: &raised,
                auth,
                key: FailureKey {
                    request_route: Some(String::from("/v1/responses")),
                    team_id: None,
                    logged_key_metadata: Object::new(),
                },
                error_type: None,
                route: Some("/v1/responses"),
                traceback: None,
                logging: None,
                callbacks: &self.callbacks,
            })
            .await;
        match replacement {
            Some(failure) => Err(ProviderFailure::status(failure.status, failure.detail)),
            None => Ok(()),
        }
    }
}

pub(crate) fn raised_error(
    error: &ModifyResponseFailure,
) -> Result<ProxyHookError, ResponseRewriteError> {
    let original_response = error
        .original_response
        .as_ref()
        .map(transcode)
        .transpose()?;
    Ok(ProxyHookError::ModifyResponse(Box::new(
        ModifiedResponseError {
            message: error.message.clone(),
            model: error.model.clone(),
            guardrail_name: error.guardrail_name.clone(),
            detection_info: transcode(&error.detection_info)?,
            original_response,
        },
    )))
}

pub(super) async fn answer(
    error: &ModifyResponseFailure,
    stream: bool,
    auth: &UserAPIKeyAuth,
    reporter: Option<&dyn FailureDispatch>,
) -> Response {
    if let Some(dispatcher) = reporter
        && let Err(failure) = dispatcher.report(error, auth).await
    {
        return failure_response(&failure, None);
    }
    match error.original_response.as_ref().map(transcode).transpose() {
        Ok(original) => blocked_body(&error.message, &error.model, original.as_ref(), stream),
        Err(cause) => internal(&cause.to_string()),
    }
}

// the create handler's ModifyResponseException branch answers a call hook's block in the Responses shape; any other hook error goes through _handle_llm_api_exception
pub(super) fn hook_answer(error: ProxyHookError, stream: bool) -> Response {
    match error {
        ProxyHookError::ModifyResponse(modified) => blocked_body(
            &modified.message,
            &modified.model,
            modified.original_response.as_ref(),
            stream,
        ),
        other @ (ProxyHookError::Http { .. }
        | ProxyHookError::Proxy(_)
        | ProxyHookError::GuardrailRaised { .. }
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::Provider { .. }
        | ProxyHookError::Other(_)) => {
            exception_response(&hook_exception(other, RaisedAt::Handler))
        }
    }
}

fn blocked_body(
    message: &str,
    model: &str,
    original: Option<&JsonValue>,
    stream: bool,
) -> Response {
    let stamp = BlockStamp {
        response_id: format!("resp_{}", Uuid::new_v4()),
        message_id: format!("msg_{}", Uuid::new_v4()),
        created_at: chrono::Utc::now().timestamp(),
    };
    if !stream {
        return Json(build_blocked_response(message, model, original, &stamp)).into_response();
    }
    match build_block_sse_chunks(message, model, original, false, None, &stamp) {
        Ok(mut frames) => {
            frames.push(b"data: [DONE]\n\n".to_vec());
            (
                [("content-type", "text/event-stream")],
                Body::from(frames.concat()),
            )
                .into_response()
        }
        Err(cause) => internal(&cause.to_string()),
    }
}
