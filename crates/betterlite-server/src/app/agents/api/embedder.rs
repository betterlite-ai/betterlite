use std::sync::Arc;

use betterlite_semantic::Embedder;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::management_effects::wrapper::default_management_auth;
use betterlite_server_mcp::agent_endpoints::search::AgentEmbedders;

use crate::app::inference::router_calls::embedder::RouterEmbedder;
use crate::proxy_router::handle::RouterHandle;

// Agent search embeds through inference's router_embedder, so the caller's key runs the pre-call hooks first.
pub struct InferenceAgentEmbedders {
    pub router: Arc<RouterHandle>,
    pub embedder: RouterEmbedder,
}

impl AgentEmbedders for InferenceAgentEmbedders {
    fn embedder_for(
        &self,
        embedding_model: &str,
        caller: &AuthContext,
    ) -> Option<Box<dyn Embedder>> {
        // search_agents answers not configured while llm_router is None, before it builds the embedder
        self.router.get()?;
        // the list route built this auth from the same principal before it searched, so it cannot fail here
        let key = default_management_auth(caller.principal.source_key.0.as_ref()).ok()?;
        Some(Box::new(self.embedder.embedder(embedding_model, key)))
    }
}
