use std::time::Duration;

use axum::http::HeaderMap;
use betterlite_config::sections::mock_response::failure::MockError;
use betterlite_config::sections::mock_response::selection::{MockPlan, resolve_mock};
use betterlite_core::dispatch::chat::mock_stream::mock_frames;
use betterlite_core::mock::chat::{ChatAnswer, answer};
use betterlite_core::mock::stream::StreamSpec;
use betterlite_core::operation::chat::{ChatCallInput, ChatFailure, ChatStreamAnswer};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::chat::{ChatRequest, RequestError, client_mock, mock_failure};
use futures_util::StreamExt as _;
use futures_util::stream;

// the frames a mock answers a streaming call with, when this deployment has one
pub(super) fn resolved_stream(
    executor: &ChatExecutor,
    call: &ChatCallInput<'_>,
) -> Result<Option<ChatStreamAnswer>, ChatFailure> {
    let (client_response, client_tool_calls) =
        client_mock(&call.request.passthrough, executor.mock.permission)
            .map_err(|source| ChatFailure::Route(ChatError::from(RequestError::Body { source })))?;
    let resolved = resolve_mock(
        executor.mock.responses.get(&call.deployment.model_id),
        client_response.as_ref(),
        client_tool_calls.as_deref(),
        call.request.choice_count,
    );
    let Some(plan) = resolved else {
        return Ok(None);
    };
    mock_stream(executor, &call.deployment, call.request, &plan).map(Some)
}

// the frames a mock answered call streams, built with the executor's own clock and id
fn mock_stream(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &ChatRequest,
    plan: &MockPlan<'_>,
) -> Result<ChatStreamAnswer, ChatFailure> {
    let answer = answer(plan).map_err(|error| ChatFailure::Route(mock_failure(error)))?;
    let ChatAnswer::Content(content) = answer else {
        // LiteLLM answers a 500 attribute error here; a 400 names the misuse instead
        return Err(ChatFailure::Route(mock_failure(MockError::ObjectStream)));
    };
    let id = format!("chatcmpl-{}", (executor.next_id)());
    let spec = StreamSpec {
        content,
        choice_count: plan.choice_count,
        model: request.model.as_deref().unwrap_or(&deployment.model_group),
        id: &id,
        created: (executor.clock)(),
    };
    let frames = mock_frames(&spec, request, plan.prompt_tokens, executor.mock.usage)
        .map_err(|source| ChatFailure::Route(ChatError::Encode { source }))?;
    let body = stream::iter(frames.into_iter().map(Ok)).boxed();
    Ok(ChatStreamAnswer {
        body,
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    })
}
