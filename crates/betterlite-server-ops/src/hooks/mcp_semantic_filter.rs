mod header;
pub mod index;
mod metadata;
mod pre_call;
mod tests;
pub mod tools;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_mcp_selection::tools::{McpToolConfig, should_use_mcp_gateway};
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use serde::Deserialize;

use self::header::truncate_csv_at_name;
use self::pre_call::{expand_branch, plain_branch};
use self::tools::{mcp_config, metadata_variable_name, tools_array};

pub const DEFAULT_EMBEDDING_MODEL: &str = "text-embedding-3-small";
pub const DEFAULT_TOP_K: usize = 10_usize;
pub const DEFAULT_SIMILARITY_THRESHOLD: f64 = 0.3_f64;
pub const MAX_TOOLS_HEADER_LENGTH: usize = 150_usize;

const STATS: &str = "litellm_semantic_filter_stats";
const FILTER_TOOLS: &str = "litellm_semantic_filter_tools";
const FILTER_HEADER: &str = "x-litellm-semantic-filter";
const FILTER_TOOLS_HEADER: &str = "x-litellm-semantic-filter-tools";

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct SemanticToolFilterConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub embedding_model: Option<String>,
    #[serde(default)]
    pub top_k: Option<i64>,
    #[serde(default)]
    pub similarity_threshold: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SemanticToolFilterSettings {
    pub enabled: bool,
    pub embedding_model: String,
    pub top_k: usize,
    pub similarity_threshold: f64,
}

impl SemanticToolFilterConfig {
    #[must_use]
    pub fn resolve(&self) -> SemanticToolFilterSettings {
        SemanticToolFilterSettings {
            enabled: self.enabled.unwrap_or(false),
            embedding_model: self
                .embedding_model
                .clone()
                .unwrap_or_else(|| DEFAULT_EMBEDDING_MODEL.to_owned()),
            top_k: self.top_k.map_or(DEFAULT_TOP_K, |value| {
                usize::try_from(value).unwrap_or_default()
            }),
            similarity_threshold: self
                .similarity_threshold
                .unwrap_or(DEFAULT_SIMILARITY_THRESHOLD),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SemanticFilterError {
    #[error("{0}")]
    ContextWindow(String),
    #[error("{0}")]
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ContextWindowError {
    pub message: String,
}

#[async_trait]
pub trait SemanticToolIndex: Send + Sync {
    fn extract_user_query(&self, messages: &[JsonValue]) -> String;

    async fn filter_tool_names(
        &self,
        query: &str,
        available: &[JsonValue],
    ) -> Result<Vec<String>, SemanticFilterError>;

    async fn indexes_tool(&self, name: &str) -> bool;

    async fn is_ready(&self) -> bool;
}

#[async_trait]
pub trait SemanticFilterRuntime: Send + Sync {
    async fn build_index(
        &self,
        settings: &SemanticToolFilterSettings,
    ) -> Result<Arc<dyn SemanticToolIndex>, SemanticFilterError>;

    async fn expand_mcp_tools(
        &self,
        tools: &[JsonValue],
        user_api_key_dict: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonValue>, SemanticFilterError>;

    async fn served_mcp_names(&self, names: BTreeSet<String>) -> BTreeSet<String>;
}

pub struct SemanticToolFilterHook {
    pub settings: SemanticToolFilterSettings,
    pub index: Arc<dyn SemanticToolIndex>,
    pub runtime: Arc<dyn SemanticFilterRuntime>,
}

impl SemanticToolFilterHook {
    pub async fn pre_call(
        &self,
        user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        call_type: HookCallType,
    ) -> Result<(), ContextWindowError> {
        if !matches!(
            call_type,
            HookCallType::Known(
                CallType::Completion | CallType::Acompletion | CallType::Aresponses
            )
        ) {
            tracing::debug!(?call_type, "Skipping semantic filter for call type");
            return Ok(());
        }
        let Some(request_tools) = tools_array(data) else {
            tracing::debug!("No tools in request, skipping semantic filter");
            return Ok(());
        };
        let tools = request_tools.to_vec();
        let configs: Vec<McpToolConfig> = tools.iter().map(mcp_config).collect();
        if should_use_mcp_gateway(&configs) {
            expand_branch(self, user_api_key_dict, data, &tools, &configs).await
        } else {
            plain_branch(self, data, &tools).await
        }
    }

    pub async fn initialize_from_config(
        config: Option<&SemanticToolFilterConfig>,
        runtime: Option<&Arc<dyn SemanticFilterRuntime>>,
    ) -> Option<Arc<Self>> {
        let Some(config_block) = config else {
            tracing::debug!("Semantic tool filter not enabled in config");
            return None;
        };
        if config_block.enabled != Some(true) {
            tracing::debug!("Semantic tool filter not enabled in config");
            return None;
        }
        let Some(filter_runtime) = runtime else {
            tracing::warn!("Cannot initialize semantic filter: llm_router is None");
            return None;
        };
        let settings = config_block.resolve();
        match filter_runtime.build_index(&settings).await {
            Ok(index) => {
                tracing::info!(
                    "MCP Semantic Tool Filter enabled: embedding_model={}, top_k={}, similarity_threshold={}",
                    settings.embedding_model,
                    settings.top_k,
                    settings.similarity_threshold
                );
                Some(Arc::new(Self {
                    settings,
                    index,
                    runtime: Arc::clone(filter_runtime),
                }))
            }
            Err(error) => {
                tracing::error!("Failed to initialize MCP semantic tool filter: {error}");
                None
            }
        }
    }

    #[must_use]
    pub fn response_headers(data: &JsonMap) -> BTreeMap<String, String> {
        let mut headers = BTreeMap::new();
        let Some(JsonValue::Object(metadata)) = data.get(metadata_variable_name(data)) else {
            return headers;
        };
        let Some(JsonValue::String(stats)) = metadata.get(STATS) else {
            return headers;
        };
        if stats.is_empty() {
            return headers;
        }
        headers.insert(FILTER_HEADER.to_owned(), stats.clone());
        let csv = metadata
            .get(FILTER_TOOLS)
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let safe = truncate_csv_at_name(csv, MAX_TOOLS_HEADER_LENGTH);
        if !safe.is_empty() {
            headers.insert(FILTER_TOOLS_HEADER.to_owned(), safe);
        }
        headers
    }
}
