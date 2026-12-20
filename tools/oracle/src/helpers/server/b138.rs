use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_ops::hooks::mcp_semantic_filter::{
    SemanticFilterError, SemanticFilterRuntime, SemanticToolFilterConfig,
    SemanticToolFilterSettings, SemanticToolIndex,
};
use betterlite_server_ops::hooks::semantic_filter_proxy::SemanticFilterSlot;
use betterlite_server_ops::hooks::semantic_filter_proxy::startup::initialize_semantic_tool_filter;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::runtime::Builder;

mod tests;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    litellm_settings: LitellmSettings,
    router: bool,
}

#[derive(Debug, Deserialize)]
struct LitellmSettings {
    #[serde(default)]
    mcp_semantic_tool_filter: Option<SemanticToolFilterConfig>,
}

#[derive(Debug, Serialize)]
struct Answer {
    registered: usize,
    embedding_model: Option<String>,
    top_k: Option<usize>,
    similarity_threshold: Option<f64>,
}

// LiteLLM's helper process has an empty MCP registry, so the startup build stops at "MCP registry is empty"
struct EmptyRegistry;

#[async_trait]
impl SemanticFilterRuntime for EmptyRegistry {
    async fn build_index(
        &self,
        _settings: &SemanticToolFilterSettings,
    ) -> Result<Arc<dyn SemanticToolIndex>, SemanticFilterError> {
        let index: Arc<dyn SemanticToolIndex> = Arc::new(EmptyRegistry);
        Ok(index)
    }

    async fn expand_mcp_tools(
        &self,
        _tools: &[Value],
        _user_api_key_dict: &UserAPIKeyAuth,
    ) -> Result<Vec<Value>, SemanticFilterError> {
        Ok(Vec::new())
    }

    async fn served_mcp_names(&self, _names: BTreeSet<String>) -> BTreeSet<String> {
        BTreeSet::new()
    }
}

#[async_trait]
impl SemanticToolIndex for EmptyRegistry {
    fn extract_user_query(&self, _messages: &[Value]) -> String {
        String::new()
    }

    async fn filter_tool_names(
        &self,
        _query: &str,
        _available: &[Value],
    ) -> Result<Vec<String>, SemanticFilterError> {
        Ok(Vec::new())
    }

    async fn indexes_tool(&self, _name: &str) -> bool {
        false
    }

    async fn is_ready(&self) -> bool {
        false
    }
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let router: Option<Arc<dyn SemanticFilterRuntime>> = input
            .router
            .then(|| -> Arc<dyn SemanticFilterRuntime> { Arc::new(EmptyRegistry) });
        let slot = SemanticFilterSlot::default();
        let settings = input.litellm_settings.mcp_semantic_tool_filter.as_ref();
        runtime.block_on(initialize_semantic_tool_filter(
            settings,
            router.as_ref(),
            &slot,
        ));
        let answer = slot.current().map_or(
            Answer {
                registered: 0_usize,
                embedding_model: None,
                top_k: None,
                similarity_threshold: None,
            },
            |hook| Answer {
                registered: 1_usize,
                embedding_model: Some(hook.settings.embedding_model.clone()),
                top_k: Some(hook.settings.top_k),
                similarity_threshold: Some(hook.settings.similarity_threshold),
            },
        );
        Ok(serde_json::to_value(answer)?)
    }
}
