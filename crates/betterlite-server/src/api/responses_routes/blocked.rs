use crate::api::responses_read_routes::{
    error::{failure_response, internal},
    processor::ProviderFailure,
};
use crate::api::responses_routes::handler::CreateState;
use crate::api::vector_file_routes::failure::exception_response;
use crate::app::inference::failure_logging::{FailureExit, HookStep, hook_step, route_exit};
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
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object;
use betterlite_server_guardrails::guardrails::callback_caps::errors::{
    ModifiedResponseError, ProxyHookError,
};
use betterlite_server_guardrails::guardrails::responses_translation::block_events::{
    BlockStamp, build_block_sse_chunks, build_blocked_response,
};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

// The standalone pre-call step has no installed guardrail callbacks. B8804 installs this port beside it.
#[async_trait]
pub(crate) trait CreateGuardrail: Send + Sync {
    async fn check(&self, data: &Object) -> Result<(), Box<ModifyResponseFailure>>;
}

// B10353's hook step: post_call_failure_hook over the server's ProxyLogging, with the request's state as its logging object
pub struct FailureReporter;

// what post_call_failure_hook reads beside the block: the caller's key, the route's failure exit and the request's logging object
pub(crate) struct BlockedRequest<'call> {
    pub(crate) auth: &'call UserAPIKeyAuth,
    pub(crate) exit: &'call FailureExit,
    pub(crate) logging: &'call Arc<Mutex<LoggingState>>,
}

#[async_trait]
pub(crate) trait FailureDispatch: Send + Sync {
    async fn report(
        &self,
        error: &ModifyResponseFailure,
        request: BlockedRequest<'_>,
    ) -> Result<(), ProviderFailure>;
}

#[async_trait]
impl FailureDispatch for FailureReporter {
    async fn report(
        &self,
        error: &ModifyResponseFailure,
        request: BlockedRequest<'_>,
    ) -> Result<(), ProviderFailure> {
        let data = transcode(&error.request_data)
            .map_err(|rewrite_error| ProviderFailure::status(500, rewrite_error.to_string()))?;
        let raised = raised_error(error)
            .map_err(|proxy_error| ProviderFailure::status(500, proxy_error.to_string()))?;
        let step = HookStep {
            data: &data,
            error: &raised,
            key: request.auth,
            route: Some("/v1/responses"),
        };
        let logging = Some(request.exit.logging(request.logging));
        // the create handler awaits post_call_failure_hook and drops what it answers
        let _replacement = Box::pin(hook_step(&request.exit.proxy_logging, step, logging)).await;
        Ok(())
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
    state: &CreateState,
    error: &ModifyResponseFailure,
    stream: bool,
    auth: &UserAPIKeyAuth,
    logging: &Arc<Mutex<LoggingState>>,
) -> Response {
    if let Some(dispatcher) = state.failure.as_deref() {
        let exit = match route_exit(&state.failures, &state.server).await {
            Ok(exit) => exit,
            Err(setup) => return internal(&setup.to_string()),
        };
        let request = BlockedRequest {
            auth,
            exit: &exit,
            logging,
        };
        if let Err(failure) = dispatcher.report(error, request).await {
            return failure_response(&failure, None);
        }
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
