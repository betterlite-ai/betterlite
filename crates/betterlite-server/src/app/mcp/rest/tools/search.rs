mod tests;

use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::types::Config;
use betterlite_semantic::{Embedder, SemanticTextIndex};
use betterlite_server_mcp::mcp::search_handlers::ports::{RouterEmbedders, SearchSettings};
use betterlite_server_mcp::mcp::tool_search::settings::{
    MCPToolSearchSettings, MCPToolSearchSettingsError,
};
use tokio::sync::Mutex;

use crate::app::inference::router_calls::embedder::{RouterEmbedder, router_embedder};
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::state::ServerState;

#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error("could not initialize the MCP search embedder")]
    Router(#[from] RouterCallsError),
    #[error("invalid litellm_settings.mcp_tool_search: {0}")]
    Settings(#[from] serde_json::Error),
}

struct CallerEmbedders {
    router: RouterEmbedder,
    caller: UserAPIKeyAuth,
}

impl RouterEmbedders for CallerEmbedders {
    fn embedder(&self, embedding_model: &str) -> Box<dyn Embedder> {
        Box::new(self.router.embedder(embedding_model, self.caller.clone()))
    }
}

pub struct RequestSearch<'call> {
    config: &'call Config,
    tool_settings: MCPToolSearchSettings,
    index: &'call Mutex<SemanticTextIndex>,
    embeddings: Option<CallerEmbedders>,
}

impl<'call> RequestSearch<'call> {
    pub fn for_caller(
        state: &'call Arc<ServerState>,
        caller: &UserAPIKeyAuth,
        index: &'call Mutex<SemanticTextIndex>,
    ) -> Result<Self, SearchError> {
        let config = &state.config;
        let settings = &config.sections.search_settings.mcp_tool_search;
        let embeddings = if state.shared.router.get().is_some() {
            Some(CallerEmbedders {
                router: router_embedder(state)?,
                caller: caller.clone(),
            })
        } else {
            None
        };
        Ok(Self {
            config,
            tool_settings: serde_json::from_value(serde_json::to_value(settings)?)?,
            index,
            embeddings,
        })
    }
}

impl SearchSettings for RequestSearch<'_> {
    fn agent_embedding_model(&self) -> Option<&str> {
        self.config.sections.agent_search.embedding_model.as_deref()
    }

    fn skill_embedding_model(&self) -> Option<&str> {
        self.config
            .sections
            .claude_skill_write
            .skill_search_embedding_model
            .as_deref()
    }

    fn mcp_tool_search_settings(
        &self,
    ) -> Result<MCPToolSearchSettings, MCPToolSearchSettingsError> {
        Ok(self.tool_settings.clone())
    }

    fn llm_router(&self) -> Option<&dyn RouterEmbedders> {
        self.embeddings
            .as_ref()
            .map(|value| -> &dyn RouterEmbedders { value })
    }

    fn mcp_search_index(&self) -> &Mutex<SemanticTextIndex> {
        self.index
    }
}
