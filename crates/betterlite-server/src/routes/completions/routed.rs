use std::sync::Arc;
use std::time::Duration;

use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::message_utilities::response_streams::StreamError;
use betterlite_core::operation::text_stream::{TextStreamFailure, TextStreamResult};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::Utc;
use futures_util::StreamExt as _;
use opentelemetry::{Context, context::FutureExt as _};

use super::error::{FailureAnswer, internal_failure};
use super::failed::{call_failed, step_failure};
use super::stepped::StepRequest;
use super::{CompletionState, StreamExits, answer, hook_answer, provider, stream_exits, streaming};
use crate::routes::chat::provider_fields::provider_body;
use betterlite_openai::text_completion_request::CUSTOM_PROMPT_PARAMS;

use crate::api::response_tail::header_cost;
use crate::app::inference::json_tail::{TailCall, success_headers};
use crate::app::inference::router_calls::text_executors::COMPLETION;
use crate::app::inference::router_routing::single::{self, Intake};
use crate::app::inference::success_logging::SuccessExit;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::messages_call::{MessagesCallError, outcome::MessagesOutcome};
use crate::routes::chat::call_hooks::{CallFailure, Hooked, RouteCall};
use crate::stream_chunks::StreamItem;

pub(super) struct TextStep {
    pub(super) state: CompletionState,
    pub(super) exits: Option<Arc<StreamExits>>,
    pub(super) data: JsonMap,
    pub(super) success: Option<SuccessExit>,
}

pub(super) async fn completion(
    state: &CompletionState,
    request: StepRequest<'_>,
    step: Hooked,
    id: String,
) -> Response {
    let fields = text_fields(&request.data, &step.data);
    let streamed = matches!(fields.get("stream"), Some(JsonValue::Bool(true)));
    let include = state.include_call_id;
    let exit = match SuccessExit::for_step(&state.state, Some(&step.logging), streamed).await {
        Ok(exit) => exit,
        Err(error) => return internal_failure(&error.to_string(), &id, include),
    };
    let mut call = RouteCall {
        id: &id,
        started: request.started,
        include_call_id: include,
        stepped: Some(step),
        exit,
    };
    let failure = match step_failure(state, &call).await {
        Ok(failure) => failure,
        Err(error) => return internal_failure(&error.to_string(), &id, include),
    };
    let exits = stream_exits(&call, failure.as_ref(), streamed).map(Arc::new);
    let receipt = TextStep {
        state: state.clone(),
        exits: exits.clone(),
        data: JsonMap::new(),
        success: call.exit.clone(),
    };
    let result = run(&request, &mut call, receipt, fields).await;
    match result {
        Ok((outcome, headers)) => {
            render(outcome, request.data.get("model"), call, headers, exits).await
        }
        Err(CallFailure::Hook(error)) => Box::pin(hook_answer(error, streamed, None, call)).await,
        Err(CallFailure::Call(error)) => {
            let raised = exception(state, error);
            Box::pin(call_failed(raised, &call, failure.as_deref())).await
        }
    }
}

async fn run(
    request: &StepRequest<'_>,
    call: &mut RouteCall<'_>,
    mut receipt: TextStep,
    fields: JsonMap,
) -> Result<(MessagesOutcome, HeaderMap), CallFailure<MessagesCallError>> {
    let hook = call
        .stepped
        .as_mut()
        .ok_or(CallFailure::Call(MessagesCallError::MissingModel))?;
    let state = receipt.state.clone();
    receipt.data = hook.data.clone();
    let context = Context::current_with_value(receipt);
    let id = call.id;
    let read = state.state.model_read_through.read_through.clone();
    let intake = Intake {
        id: id.to_owned(),
        logging: Arc::clone(&hook.logging),
        fields,
    };
    let future = single::invoke(&state.state, COMPLETION, hook, intake, read);
    let answer = Box::pin(future.with_context(context)).await;
    hook.answered_at = Utc::now().fixed_offset();
    let mut outcome = answer?;
    let tail = TailCall {
        state: &state.state,
        key: &hook.hooks.key,
        request: request.parts,
        call_id: Some(id),
        version: env!("CARGO_PKG_VERSION"),
    };
    let hidden = outcome.hidden_mut();
    let cost = header_cost(hidden, &hook.data);
    let headers = success_headers(&tail, &hook.data, hidden, cost)
        .map_err(|error| CallFailure::Hook(ProxyHookError::from(&error)))?;
    Ok((outcome, headers))
}

fn exception(state: &CompletionState, error: MessagesCallError) -> FailureAnswer {
    match error {
        MessagesCallError::NotFound(missing) => provider::not_found(&state.state, missing),
        MessagesCallError::Call(raised) => FailureAnswer {
            status: raised.status.unwrap_or(500),
            message: raised.message,
            error_type: raised.error_type,
            param: raised.param,
        },
        other @ (MessagesCallError::Steps(_)
        | MessagesCallError::Context(_)
        | MessagesCallError::Blocked
        | MessagesCallError::MissingModel
        | MessagesCallError::UserConfig) => FailureAnswer {
            status: other.status(),
            message: other.to_string(),
            error_type: None,
            param: None,
        },
    }
}

async fn render(
    outcome: MessagesOutcome,
    model: Option<&JsonValue>,
    call: RouteCall<'_>,
    mut headers: HeaderMap,
    exits: Option<Arc<StreamExits>>,
) -> Response {
    match outcome {
        MessagesOutcome::Message { mut body, .. } => {
            if let Some(name) = model.and_then(JsonValue::as_str) {
                body.insert("model".to_owned(), JsonValue::String(name.to_owned()));
            }
            match serde_json::to_vec(&body) {
                Ok(encoded) => answer::finish(encoded, headers, None, call).await,
                Err(error) => internal_failure(&error.to_string(), call.id, call.include_call_id),
            }
        }
        MessagesOutcome::Stream { source, .. } => {
            if let Some(step) = call.stepped {
                step.hooks.stream_headers(&step.data, &mut headers).await;
            }
            let body = source
                .items
                .map(|item| match item {
                    Ok(StreamItem::Chunk(chunk)) => Ok(Json::Object(chunk.body)),
                    Ok(StreamItem::Bytes(bytes)) => {
                        serde_json::from_slice(&bytes).map_err(TextStreamFailure::from)
                    }
                    Ok(StreamItem::Text(_)) | Err(_) => {
                        Err(TextStreamFailure::from(StreamError::NotAnObject))
                    }
                })
                .boxed();
            let stream = TextStreamResult {
                body,
                upstream_headers: HeaderMap::new(),
                upstream_time: Duration::ZERO,
            };
            let done = exits.filter(|_| !headers.contains_key("x-litellm-cache-key"));
            streaming::frames(stream, headers, call.include_call_id, done).await
        }
    }
}

const TEXT_CONTROLS: &str = "timeout max_retries base_model provider_specific_header \
    provider_affinity_header session_id litellm_session_id metadata litellm_metadata";

// the provider inputs of the step's data, with the client's model
pub(super) fn text_fields(client: &JsonMap, data: &JsonMap) -> JsonMap {
    let controls = CUSTOM_PROMPT_PARAMS
        .into_iter()
        .chain(TEXT_CONTROLS.split_whitespace());
    provider_body(client, data, controls)
}
