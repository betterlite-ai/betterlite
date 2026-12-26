use std::sync::Arc;

use async_trait::async_trait;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_config::sections::prompt_affinity as section;
use betterlite_core::message_utilities::prompt_cache_checks::PromptCacheSettings;
use betterlite_logging::logging_metadata::base64::{Base64Error, Base64Truncator};
use betterlite_models::decisions::Json;
use betterlite_models::source::CatalogStore;
use betterlite_prompts::cache_defaults::CacheFacts;
use betterlite_router::prompt_affinity::cache::{PIN_TTL_SECONDS, PinCache};
use betterlite_router::prompt_affinity::service::{
    InjectionDefaults, PromptAffinityDependencies, TokenGate,
};
use thiserror::Error;

pub mod facts;
pub(crate) mod tests;

#[derive(Debug, Error)]
pub enum PromptAffinityError {
    #[error("MAX_BASE64_LENGTH_FOR_LOGGING is not a usable placeholder length")]
    Base64(#[from] Base64Error),
}

// The dependencies the router assembles once: its caches, token counter, model facts and config.
pub struct PromptAffinityInputs<Memory: MemoryCacheOps> {
    pub cache: Arc<DualCache<Memory>>,
    pub gate: Arc<dyn TokenGate>,
    pub facts: Arc<dyn CacheFacts + Send + Sync>,
    // the server's live cost map, which the check loads per request
    pub model_cost: Arc<CatalogStore>,
    pub settings: PromptCacheSettings,
    pub defaults: InjectionDefaults,
}

// PromptCachingDeploymentCheck(cache=self.cache): what the one check is built from, the placeholder limit resolved
pub fn dependencies<Memory>(
    section: &section::Settings,
    inputs: PromptAffinityInputs<Memory>,
) -> Result<PromptAffinityDependencies, PromptAffinityError>
where
    Memory: MemoryCacheOps + 'static,
{
    // MAX_BASE64_LENGTH_FOR_LOGGING of 0 or below turns truncation off
    let limit = usize::try_from(section.maximum_base64_length).unwrap_or(0);
    Ok(PromptAffinityDependencies {
        pins: Arc::new(DualCachePins {
            cache: inputs.cache,
        }),
        gate: inputs.gate,
        facts: inputs.facts,
        model_cost: inputs.model_cost,
        settings: inputs.settings,
        truncator: Base64Truncator::new(limit)?,
        defaults: inputs.defaults,
    })
}

pub struct DualCachePins<Memory: MemoryCacheOps> {
    pub cache: Arc<DualCache<Memory>>,
}

// PromptCachingCache: the pin write carries PROMPT_CACHE_PIN_TTL_SECONDS, and the read walks the keys newest first
#[async_trait]
impl<Memory: MemoryCacheOps + 'static> PinCache for DualCachePins<Memory> {
    async fn store(&self, key: &str, value: &Json) {
        let options = CacheOptions {
            ttl: Some(PIN_TTL_SECONDS),
            local_only: false,
            refresh_ttl: false,
        };
        self.cache.async_set_cache(key, value, options).await;
    }

    async fn read(&self, keys: &[String]) -> Vec<Option<Json>> {
        let mut values = Vec::with_capacity(keys.len());
        for key in keys {
            values.push(self.cache.async_get_cache(key, false).await);
        }
        values
    }
}
