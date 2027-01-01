pub mod catalog;
pub mod error;
mod router;
mod runtime;
mod tests;
pub mod tool;

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use betterlite_mcp::wire_compat::result_conversion::GatewayTool;
use betterlite_openai::chat::{ChatMessage, MessageContent, Role};
use futures_util::future::join_all;
use tokio::sync::Mutex;

use self::catalog::ToolCatalog;
use self::error::{
    FilterStage, SemanticFilterError, ToolFilterContextWindowError, is_context_window_error,
};
use self::router::ToolRouter;
use self::tool::SemanticTool;
use crate::mcp::search_handlers::ports::RouterEmbedders;

// Upstream names kept for parity: build_router_from_mcp_registry ports _build_router's fetch loop, and the request path ports _has_tools_missing_from_index and _ensure_tools_indexed, which return early if nothing is missing. _extract_tool_info defaults a missing description to the tool name, and _name_matches_canonical ends_with the canonical name and accepts either separator `_` or `-`.

#[derive(Clone, Debug, PartialEq)]
pub struct SemanticFilterSettings {
    pub embedding_model: String,
    pub top_k: usize,
    pub similarity_threshold: f64,
    pub prefix_separator: String,
    pub enabled: bool,
}

impl SemanticFilterSettings {
    #[must_use]
    pub fn new(embedding_model: String) -> Self {
        Self {
            embedding_model,
            top_k: 10_usize,
            similarity_threshold: 0.3_f64,
            prefix_separator: String::from("-"),
            enabled: true,
        }
    }
}

// LiteLLMRouterEncoder's two router calls: SemanticRouter's blocking __call__ runs Router.embedding, its async add runs Router.aembedding
#[derive(Clone)]
pub struct FilterEncoders {
    pub embedding: Arc<dyn RouterEmbedders>,
    pub aembedding: Arc<dyn RouterEmbedders>,
}

// a read-only copy of what the filter holds: the settings it runs with and its router state
#[derive(Clone, Debug, PartialEq)]
pub struct FilterStatus {
    pub settings: SemanticFilterSettings,
    pub router_built: bool,
    pub context_window_error: Option<String>,
}

struct FilterState {
    tool_router: Option<ToolRouter>,
    tool_names: BTreeSet<String>,
    context_window_error: Option<String>,
}

pub struct SemanticMCPToolFilter {
    pub(crate) settings: SemanticFilterSettings,
    encoders: FilterEncoders,
    state: Mutex<FilterState>,
    index_sync_lock: Mutex<()>,
}

impl fmt::Debug for SemanticMCPToolFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SemanticMCPToolFilter")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl SemanticMCPToolFilter {
    #[must_use]
    pub fn new(settings: SemanticFilterSettings, encoders: FilterEncoders) -> Self {
        Self {
            settings,
            encoders,
            state: Mutex::new(FilterState {
                tool_router: None,
                tool_names: BTreeSet::new(),
                context_window_error: None,
            }),
            index_sync_lock: Mutex::new(()),
        }
    }

    #[must_use]
    pub async fn status(&self) -> FilterStatus {
        let state = self.state.lock().await;
        FilterStatus {
            settings: self.settings.clone(),
            router_built: state.tool_router.is_some(),
            context_window_error: state.context_window_error.clone(),
        }
    }

    // _is_mcp_tool: a named tool in the tool map, which a failed build still filled; an unnamed one never counts, even when the registry listed one
    pub async fn indexes_tool(&self, name: &str) -> bool {
        if name.is_empty() {
            return false;
        }
        self.state.lock().await.tool_names.contains(name)
    }

    // LiteLLM's build_router_from_mcp_registry: no auth, every registry server in parallel, no tools means no router, and an encoding failure leaves tool_router None while a context window failure is remembered.
    pub async fn build_router_from_mcp_registry(
        &self,
        catalog: &dyn ToolCatalog,
    ) -> Result<(), SemanticFilterError> {
        let server_ids = catalog.server_ids().await;
        if server_ids.is_empty() {
            tracing::warn!("MCP semantic tool filter found an empty registry");
            self.state.lock().await.tool_router = None;
            return Ok(());
        }
        let tools = fetch_all_tools(catalog, &server_ids).await;
        if tools.is_empty() {
            tracing::warn!("No MCP tools found in registry");
            self.state.lock().await.tool_router = None;
            return Ok(());
        }
        tracing::info!(
            tool_count = tools.len(),
            server_count = server_ids.len(),
            "Fetched MCP tools for semantic filtering"
        );
        match runtime::install_tools(self, &tools).await {
            Ok(()) => Ok(()),
            Err(error) => {
                tracing::error!(error = %error, "Failed to build router from MCP registry");
                Err(error)
            }
        }
    }

    // LiteLLM's filter_tools: the early returns run in this order, and a remembered build failure raises even for a blank query
    pub async fn filter_tools<T>(
        &self,
        query: &str,
        available_tools: &[T],
        top_k: Option<usize>,
    ) -> Result<Vec<T>, ToolFilterContextWindowError>
    where
        T: SemanticTool + Clone + Send + Sync,
    {
        if !self.settings.enabled {
            return Ok(available_tools.to_vec());
        }
        if available_tools.is_empty() {
            return Ok(available_tools.to_vec());
        }
        let stored_error = {
            let state = self.state.lock().await;
            state.context_window_error.clone()
        };
        if let Some(original_error) = stored_error {
            return Err(ToolFilterContextWindowError::new(
                &self.settings.embedding_model,
                FilterStage::Build,
                original_error,
            ));
        }
        if query.trim().is_empty() {
            return Ok(available_tools.to_vec());
        }
        runtime::apply(
            self,
            query,
            available_tools,
            top_k.unwrap_or(self.settings.top_k),
        )
        .await
    }

    // LiteLLM's extract_user_query: messages in reverse, the last user message, its string content or the text blocks of its list content joined with spaces; a user message with no string or list content is skipped.
    #[must_use]
    pub fn extract_user_query(&self, messages: &[ChatMessage]) -> String {
        for message in messages.iter().rev() {
            if message.role != Role::User {
                continue;
            }
            match &message.content {
                Some(MessageContent::Text(text)) => return text.clone(),
                Some(MessageContent::Parts(parts)) => {
                    let texts: Vec<&str> = parts
                        .iter()
                        .filter(|part| part.kind == "text")
                        .filter_map(|part| part.fields.get("text").and_then(|text| text.as_str()))
                        .collect();
                    return texts.join(" ");
                }
                None => {}
            }
        }
        String::new()
    }
}

async fn fetch_all_tools(catalog: &dyn ToolCatalog, server_ids: &[String]) -> Vec<GatewayTool> {
    let fetches = server_ids
        .iter()
        .map(|server_id| catalog.tools_for_server(server_id));
    join_all(fetches).await.into_iter().flatten().collect()
}

fn filter_failed<T>(
    filter: &SemanticMCPToolFilter,
    available: &[T],
    error: &SemanticFilterError,
) -> Result<Vec<T>, ToolFilterContextWindowError>
where
    T: Clone,
{
    if is_context_window_error(error) {
        tracing::error!(error = %error, "Semantic tool filter embedding exceeded its context window");
        return Err(ToolFilterContextWindowError::new(
            &filter.settings.embedding_model,
            FilterStage::Request,
            error.to_string(),
        ));
    }
    tracing::error!(error = %error, "Semantic tool filter failed");
    Ok(available.to_vec())
}
