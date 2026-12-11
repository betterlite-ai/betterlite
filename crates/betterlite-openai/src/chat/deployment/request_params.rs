use crate::chat::ChatRequest;

use super::ChatDeployment;

impl ChatDeployment {
    // LiteLLM merges the deployment's params under the caller's kwargs, so a request value wins
    pub fn merged_request(&self, request: &ChatRequest) -> ChatRequest {
        let mut merged = request.clone();
        if merged.reasoning_effort.is_none() {
            merged
                .reasoning_effort
                .clone_from(&self.request_params.reasoning_effort);
        }
        merged
    }
}
