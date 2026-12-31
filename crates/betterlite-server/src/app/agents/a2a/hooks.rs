use std::error::Error;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_core::agents::json::AgentJson;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_mcp::agent_endpoints::a2a_routes::ports::{
    FailureHook, PortFailure, SuccessHook,
};

use crate::failure_hook::hook::FailureKey;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::route_hooks::{post_call_failure_hook, post_call_success_hook};
use crate::proxy_logging::state::{FailureCall, ProxyLogging};

const BAD_REQUEST: u16 = 400;

// proxy_logging_obj's post-call hooks, which the A2A route awaits around the agent's answer
pub struct A2aLogging {
    pub logging: Arc<ProxyLogging>,
}

#[async_trait]
impl SuccessHook for A2aLogging {
    async fn post_call_success(
        &self,
        key: &UserAPIKeyAuth,
        data: &mut JsonMap,
        response: AgentJson,
    ) -> Result<AgentJson, PortFailure> {
        post_call_success_hook(&self.logging, data, key, response)
            .await
            .map_err(hook_failure)
    }
}

#[async_trait]
impl FailureHook for A2aLogging {
    async fn post_call_failure(
        &self,
        key: &UserAPIKeyAuth,
        request_data: &mut JsonMap,
        error: &(dyn Error + Send + Sync),
    ) {
        let raised = ProxyHookError::Other(error.to_string());
        let call = FailureCall {
            request_data,
            error: &raised,
            auth: key,
            key: FailureKey {
                request_route: None,
                team_id: team_id(key).map(str::to_owned),
                logged_key_metadata: JsonMap::new(),
            },
            error_type: None,
            route: None,
            traceback: None,
            logging: None,
        };
        // invoke_agent_a2a drops what the failure hook answers and builds its own JSON-RPC error
        let _replacement = post_call_failure_hook(&self.logging, call).await;
    }
}

// the route re-raises an HTTPException as it came, answers a BadRequestError with -32602 and the rest with -32603
pub(super) fn hook_failure(error: ProxyHookError) -> PortFailure {
    match error {
        ProxyHookError::Http { status, detail } => PortFailure::Http {
            status,
            detail: AgentJson::String(detail),
        },
        ProxyHookError::GuardrailRaised {
            message, status, ..
        } => PortFailure::Http {
            status,
            detail: AgentJson::String(message),
        },
        ProxyHookError::RejectedRequest { message, .. } => PortFailure::BadRequest { message },
        ProxyHookError::Provider {
            status: BAD_REQUEST,
            message,
        } => PortFailure::BadRequest { message },
        other @ (ProxyHookError::Proxy(_)
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::Provider { .. }
        | ProxyHookError::Other(_)) => PortFailure::Failed {
            message: other.to_string(),
        },
    }
}
