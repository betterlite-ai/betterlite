use super::resolution::ScopeError;
use super::server_answers_to;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use http::StatusCode;
use serde::{Deserialize, Serialize};
use std::future::Future;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ErrorDetail {
    pub error: String,
}

#[derive(Debug, thiserror::Error)]
pub enum Denial {
    #[error("{detail:?}")]
    Forbidden { detail: ErrorDetail },
    #[error(transparent)]
    Probe(#[from] ScopeError),
}
impl Denial {
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::Forbidden { .. } => StatusCode::FORBIDDEN,
            Self::Probe(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

pub async fn denied_access<Pending>(
    requested: &[String],
    agent_id: Option<&str>,
    // The probe must use the same request scope and IP with only the agent binding removed.
    without_agent: Pending,
    policy: &PrefixPolicy,
) -> Denial
where
    Pending: Future<Output = Result<Vec<MCPServer>, ScopeError>>,
{
    if let Some(agent) = agent_id {
        let resolved = match without_agent.await {
            Ok(servers) => servers,
            Err(error) => return Denial::Probe(error),
        };
        if let Some(detail) = agent_denial(requested, agent, &resolved, policy) {
            return Denial::Forbidden { detail };
        }
    }
    Denial::Forbidden {
        detail: ErrorDetail {
            error: format!(
                "The key is not allowed to access the requested MCP servers: {}",
                requested.join(", ")
            ),
        },
    }
}

fn agent_denial(
    requested: &[String],
    agent: &str,
    resolved: &[MCPServer],
    policy: &PrefixPolicy,
) -> Option<ErrorDetail> {
    if let Some(name) = requested.iter().find(|name| {
        resolved
            .iter()
            .any(|server| server_answers_to(server, name, policy))
    }) {
        return Some(ErrorDetail {
            error: format!(
                "MCP server '{name}' is not available to this key: the key is bound to agent '{agent}', whose MCP grants do not include this server. Add the server to the agent's object_permission.mcp_servers (edit the agent in the Admin UI or PATCH /v1/agents/{agent}), or use a key that is not bound to the agent."
            ),
        });
    }
    if let Some(name) = requested.iter().find(|name| {
        resolved.iter().any(|server| {
            server
                .fields
                .access_groups
                .as_ref()
                .is_some_and(|groups| groups.contains(name))
        })
    }) {
        return Some(ErrorDetail {
            error: format!(
                "MCP access group '{name}' is not available to this key: the key is bound to agent '{agent}', whose MCP grants do not include it. Add the group to the agent's object_permission.mcp_access_groups (edit the agent in the Admin UI or PATCH /v1/agents/{agent}), or use a key that is not bound to the agent."
            ),
        });
    }
    None
}
