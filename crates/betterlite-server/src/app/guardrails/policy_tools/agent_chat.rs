use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_error::error::class_message;
use betterlite_openai::chat::ChatRequest;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_server_ops::policy_compliance_routes::agent::{AgentChat, AgentResponse};
use betterlite_server_ops::policy_compliance_routes::error::ComplianceFailure;

use super::completion::answer_body;
use crate::app::inference::router_completion::RouterPortError;

// The compliance route's agent call: one chat completion through the proxy's router completion, which runs as the proxy rather than as the caller's key
pub(super) struct RouterAgentChat {
    pub(super) completion: Result<RouterCompletion, Arc<RouterPortError>>,
}

#[async_trait]
impl AgentChat for RouterAgentChat {
    async fn complete(
        &self,
        request: ChatRequest,
        _principal: &Principal,
    ) -> Result<AgentResponse, ComplianceFailure> {
        let service = self
            .completion
            .as_ref()
            .map_err(|error| ComplianceFailure::Http {
                status: 500,
                detail: error.to_string(),
            })?;
        let arguments: RequestMap = serde_json::to_value(request)
            .and_then(serde_json::from_value)
            .map_err(ComplianceFailure::Messages)?;
        let answer = Box::pin(service.acompletion(arguments))
            .await
            .map_err(|error| ComplianceFailure::Http {
                status: error.class.metadata().status_code,
                detail: class_message(&error.class),
            })?;
        let body = answer_body(answer)
            .await
            .ok_or_else(|| ComplianceFailure::Http {
                status: 500,
                detail: String::from("the agent answered a non-streaming call with a stream"),
            })?;
        serde_json::to_value(body)
            .and_then(serde_json::from_value)
            .map_err(ComplianceFailure::Messages)
    }
}
