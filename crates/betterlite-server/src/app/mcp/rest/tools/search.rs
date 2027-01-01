mod tests;
use crate::app::inference::router_calls::embedder::{RouterEmbedder, router_embedder};
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::state::ServerState;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::types::Config;
use betterlite_semantic::{Embedder, SemanticTextIndex};
use betterlite_server_mcp::mcp::search_handlers::ports::{RouterEmbedders, SearchSettings};
use betterlite_server_mcp::mcp::tool_search::settings::{
    MCPToolSearchSettings, MCPToolSearchSettingsError as SettingsError,
};
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use std::sync::Arc;
use tokio::sync::Mutex;

const MCP_TOOL_SEARCH: &str = "mcp_tool_search";

struct CallerEmbedders(RouterEmbedder, UserAPIKeyAuth);
impl RouterEmbedders for CallerEmbedders {
    fn embedder(&self, embedding_model: &str) -> Box<dyn Embedder> {
        Box::new(self.0.embedder(embedding_model, self.1.clone()))
    }
}

pub struct RequestSearch<'call> {
    config: &'call Config,
    overrides: &'call RuntimeOverrides,
    index: &'call Mutex<SemanticTextIndex>,
    embeddings: Option<CallerEmbedders>,
}

impl<'call> RequestSearch<'call> {
    pub fn for_caller(
        state: &'call Arc<ServerState>,
        caller: &UserAPIKeyAuth,
        index: &'call Mutex<SemanticTextIndex>,
    ) -> Result<Self, RouterCallsError> {
        let embeddings = match state.shared.router.get() {
            Some(_) => Some(CallerEmbedders(router_embedder(state)?, caller.clone())),
            None => None,
        };
        Ok(Self {
            config: &state.config,
            overrides: &state.shared.config_sync.runtime_overrides,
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
        let skills = &self.config.sections.claude_skill_write;
        skills.skill_search_embedding_model.as_deref()
    }
    fn mcp_tool_search_settings(&self) -> Result<MCPToolSearchSettings, SettingsError> {
        // tool_search.py validates litellm.mcp_tool_search per call, and a stored row replaces the config value there
        let configured = &self.config.sections.search_settings.mcp_tool_search;
        let settings: Result<MCPToolSearchSettings, serde_json::Error> =
            self.overrides.get(MCP_TOOL_SEARCH).map_or_else(
                || serde_json::to_value(configured).and_then(serde_json::from_value),
                serde_json::from_value,
            );
        settings.map_err(|error| {
            use SettingsError::{SimilarityThresholdOutOfRange, TopKOutOfRange};
            if error.to_string() == SimilarityThresholdOutOfRange.to_string() {
                SimilarityThresholdOutOfRange
            } else {
                TopKOutOfRange
            }
        })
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
