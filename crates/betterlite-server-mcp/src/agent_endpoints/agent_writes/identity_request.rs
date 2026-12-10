use betterlite_auth::identity::{EntraIdentityConfig, ExecutionMode};
use betterlite_core::agents::{AgentConfig, PatchAgentRequest};

use super::error::AgentWriteError;
use crate::agent_endpoints::identity_admin::validate::{IdentityField, IdentityRequest};

pub(crate) fn identity_request_from_config(
    agent: &AgentConfig,
) -> Result<IdentityRequest, AgentWriteError> {
    let identity = agent.identity.as_ref();
    let execution_mode = agent.execution_mode.clone();
    identity_request(identity, execution_mode)
}

pub(crate) fn identity_request_from_patch(
    agent: &PatchAgentRequest,
) -> Result<IdentityRequest, AgentWriteError> {
    let identity = agent.identity.as_ref();
    let execution_mode = agent.execution_mode.clone();
    identity_request(identity, execution_mode)
}

// The request key can be missing, null or set, and B4781 validates the three differently.
fn identity_request(
    identity: Option<&Option<EntraIdentityConfig>>,
    execution_mode: Option<ExecutionMode>,
) -> Result<IdentityRequest, AgentWriteError> {
    let field = match identity {
        None => IdentityField::Absent,
        Some(None) => IdentityField::Null,
        Some(Some(config)) => IdentityField::Value(
            serde_json::to_value(config).map_err(AgentWriteError::IdentityJson)?,
        ),
    };
    Ok(IdentityRequest {
        identity: field,
        execution_mode,
    })
}

mod tests;
