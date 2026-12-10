use betterlite_auth::identity::EntraIdentityConfig;
use betterlite_core::agents::{AgentConfig, PatchAgentRequest};

use super::error::AgentWriteError;
use crate::agent_endpoints::identity_admin::validate::{IdentityField, IdentityRequest};

// The request key can be missing, null or set, and B4781 validates the three differently.
pub(crate) fn identity_request_from_config(
    agent: &AgentConfig,
) -> Result<IdentityRequest, AgentWriteError> {
    Ok(IdentityRequest {
        identity: identity_field(agent.identity.as_ref())?,
        execution_mode: agent.execution_mode.clone(),
    })
}

pub(crate) fn identity_request_from_patch(
    agent: &PatchAgentRequest,
) -> Result<IdentityRequest, AgentWriteError> {
    Ok(IdentityRequest {
        identity: identity_field(agent.identity.as_ref())?,
        execution_mode: agent.execution_mode.clone(),
    })
}

fn identity_field(
    identity: Option<&Option<EntraIdentityConfig>>,
) -> Result<IdentityField, AgentWriteError> {
    match identity {
        None => Ok(IdentityField::Absent),
        Some(None) => Ok(IdentityField::Null),
        Some(Some(config)) => {
            let value = serde_json::to_value(config).map_err(AgentWriteError::IdentityJson)?;
            Ok(IdentityField::Value(value))
        }
    }
}

mod tests;
