mod header;
mod initialize;
mod metadata;
mod pre_call;
mod tests;
mod tools;

use std::collections::BTreeSet;
use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use serde::Deserialize;

pub const DEFAULT_EMBEDDING_MODEL: &str = "text-embedding-3-small";
pub const DEFAULT_TOP_K: usize = 10_usize;
pub const DEFAULT_SIMILARITY_THRESHOLD: f64 = 0.3_f64;
pub const MAX_TOOLS_HEADER_LENGTH: usize = 150_usize;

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

impl Debug for SemanticToolFilterHook {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("SemanticToolFilterHook")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl SemanticToolFilterHook {
    #[must_use]
    pub const fn new(
        settings: SemanticToolFilterSettings,
        index: Arc<dyn SemanticToolIndex>,
        runtime: Arc<dyn SemanticFilterRuntime>,
    ) -> Self {
        Self {
            settings,
            index,
            runtime,
        }
    }
}
