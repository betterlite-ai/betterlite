use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_access::allowed::is_agent_allowed;
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_redis::request_batch::lock;
use betterlite_server_mcp::agent_endpoints::a2a_routes::ports::{AgentFinder, AgentGate};
use opentelemetry::Context;

use super::setup::Setup;
use crate::app::agents::services::ServerAccess;
use crate::app::agents::services::access_groups::ServerAccessGroupReads;
use crate::registry_read_through::Resync;
use crate::registry_read_through::lookup::get_agent_with_read_through;

// _get_agent: the registry by id, then by name, and the read-through only when both miss
#[async_trait]
impl<Resyncs> AgentFinder for ServerAccessGroupReads<Resyncs>
where
    Resyncs: Resync + 'static,
{
    async fn agent(&self, agent_id: &str) -> Option<AgentResponse> {
        get_agent_with_read_through(self, self.read_through.as_ref(), agent_id)
            .await
            .inspect(|agent| {
                if let Some(setup) = Context::current().get::<Setup>() {
                    *lock(&setup.agent) = Some(agent.clone());
                }
            })
    }
}

// AgentRequestHandler.is_agent_allowed over the process's one access resolver
pub struct A2aAccess {
    pub access: Arc<ServerAccess>,
}

#[async_trait]
impl AgentGate for A2aAccess {
    async fn is_allowed(
        &self,
        agent_id: &str,
        key: &UserAPIKeyAuth,
    ) -> Result<bool, AgentAccessError> {
        is_agent_allowed(self.access.as_ref(), agent_id, Some(key)).await
    }
}
