use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::prompt_cache_accounting::{CacheTtl, Settings, ttl_from_setting};
use betterlite_config::types::Config;
use betterlite_context::anthropic_catalog_lookup::{RawCatalog, exact_capability};
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook, CacheControlOutcome, CacheControlRequest,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::source::CatalogStore;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use betterlite_prompts::cache_accounting::dialect::ModelFacts;
use betterlite_prompts::cache_defaults::messages::{MessagesInjection, maybe_inject_cache_control};
use betterlite_prompts::cache_defaults::{CacheFacts, CachePolicy};
use betterlite_prompts::cache_placement::system::SystemPrompt as CacheSystemPrompt;
use betterlite_prompts::message_content::Message;
use betterlite_provider::anthropic_dispatch::gateway::runtime::raw_catalog;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use indexmap::IndexMap;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

struct CallFacts<'call> {
    raw: &'call RawCatalog,
    map: &'call ModelCostMap,
}

#[derive(Deserialize)]
struct Provider {
    litellm_provider: String,
}

impl ModelFacts for CallFacts<'_> {
    fn cache_breakpoint_flag(&self, model: &str) -> Option<bool> {
        exact_capability(self.raw, model, "supports_prompt_cache_breakpoint")
            .ok()
            .flatten()
    }

    fn provider(&self, model: &str) -> Option<String> {
        if let Some((prefix, _name)) = model.split_once('/')
            && matches!(
                prefix,
                "anthropic" | "azure_ai" | "bedrock" | "openai" | "vertex_ai"
            )
        {
            return Some(prefix.to_owned());
        }
        let entry = self.map.entries.get(model)?;
        let record: Provider = serde_json::from_str(entry.get()).ok()?;
        Some(record.litellm_provider)
    }
}

impl CacheFacts for CallFacts<'_> {
    fn supports_prompt_caching(&self, model: &str, _provider: &str) -> bool {
        let suffix = model.rsplit('/').next().unwrap_or(model);
        [model, suffix]
            .into_iter()
            .find_map(|name| {
                exact_capability(self.raw, name, "supports_prompt_caching")
                    .ok()
                    .flatten()
            })
            .unwrap_or(false)
    }
}

pub(crate) struct GatewayCache {
    model_cost: Arc<CatalogStore>,
    raw: Arc<CatalogDerived<RawCatalog>>,
    startup: Settings,
    overrides: Arc<RuntimeOverrides>,
    pub(super) environment: BTreeMap<String, String>,
}

impl GatewayCache {
    pub(super) fn new(
        config: &Config,
        environment: &BTreeMap<String, String>,
        overrides: Arc<RuntimeOverrides>,
        model_cost: Arc<CatalogStore>,
        raw: Arc<CatalogDerived<RawCatalog>>,
    ) -> Self {
        Self {
            model_cost,
            raw,
            startup: config.sections.prompt_cache_accounting,
            overrides,
            environment: environment.clone(),
        }
    }

    fn policy(&self) -> CachePolicy<'static> {
        let global_enabled = self
            .overrides
            .get("enable_anthropic_prompt_caching")
            .filter(|value| !value.is_null())
            .map_or(self.startup.enabled, |value| value.as_bool() == Some(true));
        // Deleting the field stores null, clearing even an environment-provided TTL.
        let ttl = self
            .overrides
            .get("anthropic_prompt_caching_ttl")
            .map_or(self.startup.ttl, |value| {
                value.as_str().and_then(ttl_from_setting)
            });
        CachePolicy {
            global_enabled,
            ttl: ttl.map(CacheTtl::as_str),
        }
    }
}

impl CacheControlHook for GatewayCache {
    fn maybe_inject_cache_control(
        &self,
        request: CacheControlRequest<'_>,
    ) -> Result<CacheControlOutcome, MessagesExecuteError> {
        let snapshot = self.model_cost.load();
        let raw = raw_catalog(&self.raw, &snapshot);
        let facts = CallFacts {
            raw: &raw,
            map: &snapshot.cost_map,
        };
        let messages: Vec<Message> = as_json(request.messages)?;
        let system: Option<CacheSystemPrompt> = as_json(request.system)?;
        let tools: Option<Vec<PromptJson>> = as_json(request.tools)?;
        let mut params: PromptObject = as_json(&*request.kwargs)?;
        let placed = maybe_inject_cache_control(
            MessagesInjection {
                messages: &messages,
                system: system.as_ref(),
                params: &mut params,
                model: Some(request.model),
                custom_llm_provider: request.custom_llm_provider,
                tools: tools.as_deref(),
                api_base: request.api_base,
                global_api_base: None,
                environment: &self.environment,
                policy: self.policy(),
            },
            &facts,
        )
        .map_err(|error| raised(error.to_string()))?;
        let injected_messages = as_json(&placed.messages)?;
        let injected_system: Option<Json> = as_json(placed.system.as_ref())?;
        let injected_params: IndexMap<String, Json> = as_json(&params)?;
        *request.kwargs = injected_params;
        Ok(CacheControlOutcome {
            messages: injected_messages,
            system: injected_system,
        })
    }
}

fn as_json<T, U>(value: T) -> Result<U, MessagesExecuteError>
where
    T: Serialize,
    U: DeserializeOwned,
{
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(|error| raised(error.to_string()))
}

fn raised(message: String) -> MessagesExecuteError {
    MessagesExecuteError::Raised(Box::new(RaisedException {
        class: String::from("Exception"),
        message,
        status: None,
        kind: None,
        param: None,
        code: None,
    }))
}
