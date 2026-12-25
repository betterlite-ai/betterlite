use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::prompt_cache_accounting::CacheTtl;
use betterlite_config::types::Config;
use betterlite_models::catalog::{BundledCatalog, CatalogError};
use betterlite_models::model_metadata_resolution::names::{ModelCostMap, ModelCostMapError};
use betterlite_prompts::arguments::json::Json as PromptJson;
use betterlite_prompts::cache_accounting::dialect::ModelFacts;
use betterlite_prompts::cache_defaults::{CacheFacts, CachePolicy};
use serde::de::DeserializeOwned;
use thiserror::Error;

const BREAKPOINT_FLAG: &str = "supports_prompt_cache_breakpoint";
const PROMPT_CACHING_FLAG: &str = "supports_prompt_caching";
const PROVIDER_KEY: &str = "litellm_provider";
const GLOBAL_FLAG_ENV: &str = "LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING";
const PREFIX_PROVIDERS: [&str; 5] = ["anthropic", "azure_ai", "bedrock", "openai", "vertex_ai"];

#[derive(Debug, Error)]
pub enum CatalogFactsError {
    #[error("the bundled catalog could not be read")]
    Asset(#[source] CatalogError),
    #[error("the model cost map is invalid")]
    CostMap(#[source] ModelCostMapError),
}

// the cost map facts the router's prompt caching check and the anthropic messages gateway both read
pub struct CatalogCacheFacts {
    pub(crate) map: Arc<ModelCostMap>,
}

impl CatalogCacheFacts {
    fn value<T>(&self, model: &str, name: &str) -> Option<T>
    where
        T: DeserializeOwned,
    {
        let raw = self.map.entries.get(model)?;
        let parsed: PromptJson = serde_json::from_str(raw.get()).ok()?;
        let PromptJson::Object(fields) = parsed else {
            return None;
        };
        let value = serde_json::to_value(fields.get(name)?).ok()?;
        serde_json::from_value(value).ok()
    }
}

pub fn bundled_facts() -> Result<CatalogCacheFacts, CatalogFactsError> {
    let bytes = (BundledCatalog::default().asset)().map_err(CatalogFactsError::Asset)?;
    let map = ModelCostMap::parse(&bytes).map_err(CatalogFactsError::CostMap)?;
    Ok(CatalogCacheFacts { map: Arc::new(map) })
}

// LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING is true only for the text true in any case, and the ttl comes from anthropic_prompt_caching_ttl
#[must_use]
pub fn cache_policy(
    config: &Config,
    environment: &BTreeMap<String, String>,
) -> CachePolicy<'static> {
    CachePolicy {
        global_enabled: environment
            .get(GLOBAL_FLAG_ENV)
            .is_some_and(|value| value.to_lowercase() == "true"),
        ttl: config
            .sections
            .prompt_cache_accounting
            .ttl
            .map(CacheTtl::as_str),
    }
}

impl ModelFacts for CatalogCacheFacts {
    fn cache_breakpoint_flag(&self, model: &str) -> Option<bool> {
        self.value(model, BREAKPOINT_FLAG)
    }

    fn provider(&self, model: &str) -> Option<String> {
        if let Some((prefix, _rest)) = model.split_once('/')
            && PREFIX_PROVIDERS.contains(&prefix)
        {
            return Some(prefix.to_owned());
        }
        self.value(model, PROVIDER_KEY)
    }
}

impl CacheFacts for CatalogCacheFacts {
    fn supports_prompt_caching(&self, model: &str, _provider: &str) -> bool {
        let suffix = model.rsplit('/').next().unwrap_or(model);
        [model, suffix]
            .into_iter()
            .find_map(|key| self.value(key, PROMPT_CACHING_FLAG))
            .unwrap_or(false)
    }
}
