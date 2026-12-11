use crate::chat::ChatRequest;

use super::ChatDeployment;

// LiteLLM merges the deployment's params under the caller's kwargs, so a request value wins
#[must_use]
pub fn merged_request(deployment: &ChatDeployment, request: &ChatRequest) -> ChatRequest {
    let mut merged = request.clone();
    if merged.reasoning_effort.is_none() {
        merged
            .reasoning_effort
            .clone_from(&deployment.request_params.reasoning_effort);
    }
    merged
}
