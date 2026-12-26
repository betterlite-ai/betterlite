use std::time::Duration;

use betterlite_config::sections::mock_response::failure::MockError;
use betterlite_config::sections::mock_response::selection::resolve_mock;
use betterlite_http::proxy::UpstreamResponse;
use http::HeaderMap;
use tokio::time::sleep;

use super::{ChatError, ChatExecutor, ChatOutcome};
use crate::chat::deployment::ChatDeployment;
use crate::chat::{ChatRequest, RequestError, client_mock, mock_failure, mock_model};

// a mock_timeout deployment waits its resolved timeout and answers the timeout before any mock response or provider
pub(super) async fn answer(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &ChatRequest,
) -> Result<Option<ChatOutcome>, ChatError> {
    if executor.mock.mock_timeouts.contains(&deployment.model_id) {
        sleep(deployment.timeout).await;
        return Err(mock_failure(MockError::Timeout));
    }
    let (client_response, client_tool_calls) =
        client_mock(&request.passthrough, executor.mock.permission)
            .map_err(|source| ChatError::from(RequestError::Body { source }))?;
    let Some(plan) = resolve_mock(
        executor.mock.responses.get(&deployment.model_id),
        client_response.as_ref(),
        client_tool_calls.as_deref(),
        request.choice_count,
    ) else {
        return Ok(None);
    };
    let id = format!("chatcmpl-{}", (executor.next_id)());
    let response = (executor.mock_chat)(
        &plan,
        executor.mock.usage,
        mock_model(&deployment.litellm_model),
        &id,
        (executor.clock)(),
    )
    .map_err(mock_failure)?;
    Ok(Some(ChatOutcome {
        response: response.for_client(request.model.as_deref()),
        upstream: UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: Vec::new(),
        },
        upstream_time: Duration::ZERO,
    }))
}
