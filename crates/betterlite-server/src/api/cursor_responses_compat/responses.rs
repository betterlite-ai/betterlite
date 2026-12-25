use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{Notify, OnceCell};

use async_trait::async_trait;
use axum::Json;
use axum::body::{Body, to_bytes};
use axum::http::{header, request::Parts, response::Parts as ResponseParts};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_chat_dispatch::input::StreamStamps;
use betterlite_core::api::response_chat_result::records::ModelResponse;
use betterlite_core::api::response_chat_result::transform::{ResponseSource, transform_response};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::Messages;
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::openai_base_config::Object;

use super::stream::Selection;
use crate::api::responses_read_routes::error::{failure_response, internal};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::state::ServerState;

pub(crate) struct Capture {
    pub(crate) step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub(crate) call: OnceCell<Call>,
    pub(crate) admitted: Notify,
}

pub(crate) struct Call {
    pub(super) selection: Arc<Mutex<Selection>>,
    pub(super) key: UserAPIKeyAuth,
    pub(super) request: Parts,
    pub(super) seed: LoggingInit,
    pub(super) details: JsonObject,
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for Capture {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        let key = input.key;
        let request = input.request;
        let output = self.step.pre_call(input).await?;
        // Dispatch consumes the mutable log. Keep the request's correlation and recovery data for B919.
        let call = Call {
            selection: Arc::default(),
            key: key.clone(),
            request: request.clone(),
            seed: seed(&output),
            details: output.logging.model_call_details.clone(),
        };
        Box::pin(self.call.get_or_init(|| ready(call))).await;
        self.admitted.notify_one();
        Ok(output)
    }
}

fn seed(output: &PreCallOutput) -> LoggingInit {
    let log = &output.logging;
    let model = output
        .data
        .get("model")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    let messages = output
        .data
        .get("input")
        .and_then(|value| transcode::<_, Messages>(value).ok())
        .unwrap_or_else(|| Messages::Values(Vec::new()));
    LoggingInit {
        model: model.to_owned(),
        call_type: log.call_type.clone(),
        start_time: log.start_time,
        litellm_call_id: log.litellm_call_id.clone(),
        function_id: log.function_id.clone(),
        messages: Some(messages),
        stream: log.stream,
        litellm_trace_id: Some(log.litellm_trace_id.clone()),
        kwargs: JsonObject::new(),
        litellm_params: log.litellm_params.clone(),
        callback_dynamic_params: log.callback_dynamic_params.clone(),
        trusted_callback_vars: log.trusted_callback_vars.clone(),
        standard_built_in_tools_params: log.standard_built_in_tools_params.clone(),
        dynamic_callbacks: log.dynamic_callbacks.clone(),
        applied_guardrails: log.applied_guardrails.clone(),
        request_logging: log.request_logging,
        callback_policy: log.callback_policy,
    }
}

impl Call {
    pub(super) fn logging(&self, server: &ServerState) -> Result<LoggingState, LoggingStateError> {
        let mut context = CorrelationContext::default();
        let mut logging = LoggingState::new(
            self.seed.clone(),
            CorrelationSetup {
                context: &mut context,
                settings: CorrelationSettings::default(),
            },
            &server.executor.redactor,
            String::new,
            || Duration::ZERO,
        )?;
        logging.model_call_details.clone_from(&self.details);
        Ok(logging)
    }
}

pub(crate) async fn convert(
    mut answer: Response,
    capture: &Capture,
    server: &ServerState,
    stamps: StreamStamps,
    limits: ApiLimits,
) -> Response {
    if let Some(call) = capture.call.get() {
        call.selection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bind(&mut answer, server, &call.seed.model);
    }
    if !answer.status().is_success()
        || answer
            .headers()
            .get(header::CONTENT_TYPE)
            .is_none_or(|value| value != "application/json")
    {
        return answer;
    }
    let (parts, body) = answer.into_parts();
    let bytes = match to_bytes(body, limits.max_json_bytes).await {
        Ok(bytes) => bytes,
        Err(error) => return internal(&error.to_string()),
    };
    let Ok(response) = serde_json::from_slice::<ResponsesApiResponse>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let Some(call) = capture.call.get() else {
        return internal("missing Responses request context");
    };
    let logging = match call.logging(server) {
        Ok(logging) => logging,
        Err(error) => return internal(&error.to_string()),
    };
    finish(parts, response, &logging, stamps, &limits)
}

fn finish(
    mut parts: ResponseParts,
    mut response: ResponsesApiResponse,
    logging: &LoggingState,
    stamps: StreamStamps,
    limits: &ApiLimits,
) -> Response {
    let source = ResponseSource {
        model: &logging.model,
        response: &mut response,
        hidden_params: &Object::new(),
    };
    let initial = ModelResponse {
        id: String::new(),
        created: (stamps.clock)(),
        model: None,
        object: "chat.completion".to_owned(),
        system_fingerprint: None,
        choices: Vec::new(),
        usage: None,
        extra: Object::new(),
        hidden_params: Object::new(),
    };
    let transformed = transform_response(source, initial, logging, limits);
    match transformed {
        Ok(chat) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            Response::from_parts(parts, Json(chat).into_response().into_body())
        }
        Err(error) => {
            tracing::warn!(%error, "Cursor response conversion failed");
            let failure =
                ProviderFailure::status(500, "could not convert the Responses answer".to_owned());
            failure_response(&failure, Some(&logging.litellm_call_id))
        }
    }
}
