use std::sync::Arc;

use async_trait::async_trait;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_config::ui_settings::UiSettingsDict;

use crate::ui_settings_state::cache::UI_SETTINGS_CACHE_KEY;
use crate::ui_settings_state::values::decision_object;

use super::ports::UiSettingsCache;

// user_api_key_cache: the DualCache every worker already shares.
pub struct DualUiSettingsCache<Memory: MemoryCacheOps> {
    pub cache: Arc<DualCache<Memory>>,
}

#[async_trait]
impl<Memory: MemoryCacheOps> UiSettingsCache for DualUiSettingsCache<Memory> {
    async fn store(&self, settings: &UiSettingsDict, ttl: f64) {
        self.cache
            .async_set_cache(
                UI_SETTINGS_CACHE_KEY,
                &decision_object(settings),
                CacheOptions {
                    ttl: Some(ttl),
                    local_only: false,
                    refresh_ttl: false,
                },
            )
            .await;
    }
}
