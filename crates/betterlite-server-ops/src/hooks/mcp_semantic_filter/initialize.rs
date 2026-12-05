use std::sync::Arc;

use super::{SemanticFilterRuntime, SemanticToolFilterConfig, SemanticToolFilterHook};

impl SemanticToolFilterHook {
    pub async fn initialize_from_config(
        config: Option<&SemanticToolFilterConfig>,
        runtime: Option<&Arc<dyn SemanticFilterRuntime>>,
    ) -> Option<Arc<Self>> {
        let Some(config) = config else {
            tracing::debug!("Semantic tool filter not enabled in config");
            return None;
        };
        if config.enabled != Some(true) {
            tracing::debug!("Semantic tool filter not enabled in config");
            return None;
        }
        let Some(runtime) = runtime else {
            tracing::warn!("Cannot initialize semantic filter: llm_router is None");
            return None;
        };
        let settings = config.resolve();
        match runtime.build_index(&settings).await {
            Ok(index) => {
                tracing::info!(
                    "MCP Semantic Tool Filter enabled: embedding_model={}, top_k={}, similarity_threshold={}",
                    settings.embedding_model,
                    settings.top_k,
                    settings.similarity_threshold
                );
                Some(Arc::new(Self::new(settings, index, Arc::clone(runtime))))
            }
            Err(error) => {
                tracing::error!("Failed to initialize MCP semantic tool filter: {error}");
                None
            }
        }
    }
}
