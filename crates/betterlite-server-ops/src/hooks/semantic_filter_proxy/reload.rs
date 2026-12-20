use std::sync::Arc;

use async_trait::async_trait;

use super::SemanticFilterSlot;
use crate::db_settings_reload::ports::{SemanticFilterConfig, SemanticFilterReload};
use crate::hooks::mcp_semantic_filter::{
    SemanticFilterRuntime, SemanticToolFilterConfig, SemanticToolFilterHook,
};

#[async_trait]
impl SemanticFilterReload<Arc<dyn SemanticFilterRuntime>> for SemanticFilterSlot {
    // LiteLLM skips the rebuild only when a held hook's filter has its tool router built
    async fn is_ready(&self) -> bool {
        let Some(hook) = self.current() else {
            return false;
        };
        hook.index.is_ready().await
    }

    // remove_callbacks_by_type runs before the enabled check, so a disabled block leaves no hook
    async fn rebuild(
        &self,
        config: &SemanticFilterConfig,
        router: Option<&Arc<dyn SemanticFilterRuntime>>,
    ) -> bool {
        let _removed = self.remove_all();
        if !config.enabled {
            return false;
        }
        let block = SemanticToolFilterConfig {
            enabled: Some(true),
            embedding_model: config.embedding_model.clone(),
            top_k: config.top_k,
            similarity_threshold: config.similarity_threshold,
        };
        match SemanticToolFilterHook::initialize_from_config(Some(&block), router).await {
            Some(hook) => self.add(hook),
            None => false,
        }
    }
}
