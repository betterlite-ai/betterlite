use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::message_utilities::response_streams::StreamError;
use betterlite_core::operation::text_stream::{TextStreamFailure, TextStreamResult};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::StreamExt as _;
use opentelemetry::{Context, context::FutureExt as _};

use super::error::{FailureAnswer, internal_failure};
use super::failed::{call_failed, step_failure};
use super::stepped::StepRequest;
use super::{CompletionState, StreamExits, answer, hook_answer, provider, stream_exits, streaming};

use crate::app::inference::router_calls::text_executors::COMPLETION;
use crate::app::inference::router_routing::single::{self, ModelName};
use crate::app::inference::success_logging::SuccessExit;
use crate::messages_call::{MessagesCallError, outcome::MessagesOutcome, steps::CallStepError};
use crate::routes::chat::call_hooks::{CallFailure, Hooked, RouteCall};
use crate::stream_chunks::StreamItem;

pub(super) struct TextStep {
    pub(super) state: CompletionState,
    pub(super) exits: Option<Arc<StreamExits>>,
    pub(super) failure: Arc<Mutex<Option<FailureAnswer>>>,
    pub(super) success: Option<SuccessExit>,
}

pub(super) async fn completion(
    state: &CompletionState,
    request: StepRequest<'_>,
    step: Hooked,
    id: String,
) -> Response {
    let streamed = matches!(step.data.get("stream"), Some(JsonValue::Bool(true)));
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
    let Some(hook) = call.stepped.as_mut() else {
        return internal_failure("missing completion hooks", &id, include);
    };
    let saved = Arc::default();
    let context = Context::current_with_value(TextStep {
        state: state.clone(),
        exits: exits.clone(),
        success: call.exit.clone(),
        failure: Arc::clone(&saved),
    });
    let read = state.state.model_read_through.read_through.clone();
    let future = single::invoke(&state.state, COMPLETION, hook, (&id, request.parts), read);
    let result = Box::pin(future.with_context(context)).await;
    match result {
        Ok((outcome, headers)) => render(outcome, &request.data, call, headers, exits).await,
        Err(CallFailure::Hook(error)) => Box::pin(hook_answer(error, streamed, None, call)).await,
        Err(CallFailure::Call(error)) => {
            let provider = saved.lock().unwrap_or_else(PoisonError::into_inner).take();
            let raised = exception(state, error, provider);
            Box::pin(call_failed(raised, &call, failure.as_deref())).await
        }
    }
}

fn exception(
    state: &CompletionState,
    error: MessagesCallError,
    provider: Option<FailureAnswer>,
) -> FailureAnswer {
    match error {
        MessagesCallError::NotFound(missing) => provider::not_found(&state.state, missing),
        MessagesCallError::Call(raised) => {
            if let Some(saved) = provider
                && raised.status == Some(saved.status)
                && raised.cooldown.is_none()
            {
                return saved;
            }
            FailureAnswer {
                status: raised.status.unwrap_or(500),
                message: raised.message,
                error_type: raised.error_type,
                param: raised.param,
            }
        }
        disabled @ MessagesCallError::Steps(CallStepError::MockParamsDisabled { .. }) => {
            FailureAnswer {
                status: 400,
                message: disabled.to_string(),
                error_type: Some("None".to_owned()),
                param: Some("None".to_owned()),
            }
        }
        other @ (MessagesCallError::Steps(CallStepError::MissingParam { .. })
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
    client: &JsonMap,
    call: RouteCall<'_>,
    mut headers: HeaderMap,
    exits: Option<Arc<StreamExits>>,
) -> Response {
    match outcome {
        MessagesOutcome::Message { body, hidden } => match serde_json::to_vec(&body) {
            Ok(encoded) => {
                let model = Some(ModelName(&hidden, client));
                answer::finish(encoded, headers, None, call, model).await
            }
            Err(error) => internal_failure(&error.to_string(), call.id, call.include_call_id),
        },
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
