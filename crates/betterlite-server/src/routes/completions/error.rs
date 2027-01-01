use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::text_completion::{
    ChatCallAnswer, TextCompletionCallInput, TextCompletionFailure,
};
use betterlite_core::xai_mistral::NativeError;
use betterlite_error::envelope::error_body_call_id;
use betterlite_error::proxy_exception::{ProxyException, openai_error_type_for};
use betterlite_http::error::StreamReadError;
use betterlite_openai::chat::RequestError;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::stream::SseParser;
use betterlite_openai::text_completion_request::CompletionRequestError;
use betterlite_provider::operation::OperationResult;
use betterlite_provider::provider::Provider;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};

use crate::pre_call::failure::PreCallError;
use crate::routes::chat::call_hooks::failure::{clause_step_exception, exception, failure_call_id};
use crate::routes::chat::headers::failure_headers;
use crate::routes::chat::streaming::recovery::recovered_frames;
use crate::server::chat_setup::provider_call::CallError;
use crate::server::{ErrorBody, ErrorObject};

use super::CompletionCalls;
use super::bridge::{MISMATCHED, text_result};
use super::streaming::buffered;
use super::streaming::chunks::{ChatChunks, ChunkUsage, Origin, frames_answer};

pub(super) struct FailureAnswer {
    pub(super) status: u16,
    pub(super) error_type: Option<String>,
    pub(super) param: Option<String>,
    pub(super) message: String,
}

pub(super) fn failure_answer(error: DispatchError) -> FailureAnswer {
    match error {
        DispatchError::Rejected {
            status,
            error_type,
            param,
            message,
            ..
        } => FailureAnswer {
            status,
            // the text completion dispatch keeps a null type as an empty string, so it serializes as null again
            error_type: (!error_type.is_empty()).then_some(error_type),
            param,
            message,
        },
        DispatchError::Native { status, source } => native_answer(status, &source),
        DispatchError::MissingDeployment { model_id } => FailureAnswer {
            status: 400,
            error_type: Some(String::from("invalid_request_error")),
            param: None,
            message: format!("no model_list entry serves the model {model_id}"),
        },
        DispatchError::DeadlineExpired { .. } => FailureAnswer {
            status: 408,
            error_type: Some(String::from("invalid_request_error")),
            param: None,
            message: String::from("the completion call passed its deadline"),
        },
        DispatchError::NotBuilt { .. }
        | DispatchError::UnknownOperation { .. }
        | DispatchError::MismatchedOperation { .. }
        | DispatchError::Rules { .. }
        | DispatchError::Chat { .. }
        | DispatchError::Embedding { .. } => FailureAnswer {
            status: 500,
            error_type: Some(String::from("internal_server_error")),
            param: None,
            message: String::from("the completion call could not be dispatched"),
        },
    }
}

// the answer Rejected gave a native failure: its status, the OpenAI type for it, no param
fn native_answer(status: u16, source: &NativeError) -> FailureAnswer {
    FailureAnswer {
        status,
        error_type: Some(openai_error_type_for(status).to_owned()),
        param: None,
        message: source.to_string(),
    }
}

// a body the completion request can't be read from; LiteLLM's provider call raises it as a 400
pub(super) fn request_failure(
    error: &CompletionRequestError,
    body: &[u8],
    call_id: &str,
    include_call_id: bool,
) -> Response {
    let mut include = include_call_id;
    // LiteLLM's _read_request_body reads an empty body as {} and never builds a call id for a body it cannot parse
    if let CompletionRequestError::Body { source } = error {
        include &= body.is_empty() || !(source.is_syntax() || source.is_eof());
    }
    let raised = exception(error.to_string(), 400);
    render(&FailureAnswer::from(&raised), Some(call_id), include)
}

// a step the route could not set up, or an answer it could not encode or read back
pub(super) fn internal_failure(message: &str, call_id: &str, include_call_id: bool) -> Response {
    render(
        &FailureAnswer {
            status: 500,
            error_type: Some(String::from("internal_server_error")),
            param: None,
            message: message.to_owned(),
        },
        Some(call_id),
        include_call_id,
    )
}

pub(super) fn pre_call_failure(error: PreCallError, include_call_id: bool) -> Response {
    let id = failure_call_id(&error);
    let raised = FailureAnswer::from(&clause_step_exception(error.failure));
    render(&raised, Some(&id), include_call_id)
}

// the except clause's ProxyException(message, type, param, code): a raised ProxyException keeps all four
impl From<&ProxyException> for FailureAnswer {
    fn from(exception: &ProxyException) -> Self {
        Self {
            status: exception.code.parse().unwrap_or(500),
            error_type: Some(exception.error_type.clone()),
            param: exception.param.clone(),
            message: exception.message.clone(),
        }
    }
}

// proxy_server.py's completion except answers a failure with litellm_call_id_headers alone, so no provider or deployment header comes back
pub(super) fn render(
    answer: &FailureAnswer,
    call_id: Option<&str>,
    include_call_id: bool,
) -> Response {
    let status = StatusCode::from_u16(answer.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ErrorBody {
        error: ErrorObject {
            message: answer.message.clone(),
            error_type: answer.error_type.clone(),
            param: answer.param.clone(),
            code: answer.status.to_string(),
            provider_specific_fields: None,
            litellm_call_id: error_body_call_id(include_call_id, call_id).map(str::to_owned),
        },
    };
    (
        status,
        call_id.map_or_else(HeaderMap::new, |id| failure_headers(None, None, id, None)),
        Json(body),
    )
        .into_response()
}

pub(super) fn chat_call_failure(
    error: CallError<ChatError>,
    calls: &CompletionCalls,
    deployment: &ChatDeployment,
) -> TextCompletionFailure {
    match error {
        CallError::Route(route) => {
            let error_body = Provider::error_body(deployment);
            let mut failure = route.failure(&calls.state.executor.redactor, error_body);
            // text_completion() raises UnsupportedParamsError, whose type the proxy writes as the string None
            if let ChatError::Request {
                source: RequestError::Unsupported { .. },
            } = &route
            {
                failure.error_type = String::from("None");
            }
            TextCompletionFailure {
                status: failure.status,
                error_type: Some(failure.error_type),
                param: failure.param,
                message: if let ChatError::Provider { response } = &route {
                    let body = str::from_utf8(&response.body).unwrap_or_default();
                    let detail = calls.state.executor.redactor.redact_internal_details(body);
                    format!("Error code: {} - {detail}", response.status)
                } else {
                    route.to_string()
                },
            }
        }
        CallError::Operation { source } => TextCompletionFailure::internal(&source.to_string()),
        CallError::Mismatched => TextCompletionFailure::internal(MISMATCHED),
    }
}

pub(super) async fn chat_reply(
    calls: &CompletionCalls,
    call: &TextCompletionCallInput<'_>,
    result: OperationResult,
    headers: HeaderMap,
    time: Duration,
) -> Result<ChatCallAnswer, TextCompletionFailure> {
    let executor = &calls.state.executor;
    let request = call.request;
    let (bytes, upstream, usage) = if let OperationResult::Stream(response) = result {
        let options = request.stream_options.as_ref();
        let include = options.is_some_and(|choice| choice.include_usage == Some(true));
        let direct = ChunkUsage::Direct(include, Origin::from(&call.deployment));
        (
            response
                .body_stream()
                .map_err(StreamReadError::from)
                .boxed(),
            headers,
            direct,
        )
    } else if request.stream == Some(true)
        && let OperationResult::OutputLimit { sent } = &result
    {
        let Some(counter) = &calls.counter else {
            return Err(TextCompletionFailure::internal(MISMATCHED));
        };
        let (frames, recovered) = recovered_frames(executor, counter, sent, headers)
            .await
            .map_err(|error| TextCompletionFailure::internal(&error.to_string()))?;
        let local = stream::iter(frames.into_iter().map(Ok)).boxed();
        (local, recovered, ChunkUsage::Chat(false))
    } else {
        let answer = buffered(calls, request, (result, headers, time)).await?;
        return Ok(ChatCallAnswer::Buffered(text_result(answer)));
    };
    let chunks = ChatChunks {
        bytes,
        parser: SseParser::default(),
        model: request.model.clone().unwrap_or_default(),
        usage,
    };
    let answer = frames_answer(chunks, upstream, time, Arc::clone(executor));
    Ok(ChatCallAnswer::Streamed(answer))
}
