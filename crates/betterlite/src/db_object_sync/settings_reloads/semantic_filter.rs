use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_server_ops::db_settings_reload::ports::{
    SemanticFilterConfig, SemanticFilterReload,
};
use betterlite_server_ops::hooks::mcp_semantic_filter::{
    SemanticFilterRuntime, SemanticToolFilterConfig, SemanticToolFilterHook,
};

#[derive(Default)]
pub(super) struct SemanticFilterSlotReload {
    held: RwLock<Option<Arc<SemanticToolFilterHook>>>,
}

#[async_trait]
impl SemanticFilterReload<Arc<dyn SemanticFilterRuntime>> for SemanticFilterSlotReload {
    fn is_ready(&self) -> bool {
        self.held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    async fn rebuild(
        &self,
        config: &SemanticFilterConfig,
        router: Option<&Arc<dyn SemanticFilterRuntime>>,
    ) -> bool {
        *self.held.write().unwrap_or_else(PoisonError::into_inner) = None;
        if !config.enabled {
            return false;
        }
        let tool_config = SemanticToolFilterConfig {
            enabled: Some(true),
            embedding_model: config.embedding_model.clone(),
            top_k: config.top_k,
            similarity_threshold: config.similarity_threshold,
        };
        let Some(hook) =
            SemanticToolFilterHook::initialize_from_config(Some(&tool_config), router).await
        else {
            return false;
        };
        *self.held.write().unwrap_or_else(PoisonError::into_inner) = Some(hook);
        true
    }
}
