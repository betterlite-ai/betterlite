use std::sync::{Mutex, PoisonError};

use betterlite_config::sections::prompt_cache_accounting::{CacheTtl, Settings};
use betterlite_context::anthropic_catalog_lookup::exact_capability;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook, CacheControlOutcome, CacheControlRequest,
};
use betterlite_core::api::messages_reasoning_route::seams::{
    ProviderLookup, ProviderResolution as _,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_capability_predicates::{
    CapabilityPredicates as _, CapabilityRequest, NamedCapability,
};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use betterlite_prompts::cache_accounting::dialect::ModelFacts;
use betterlite_prompts::cache_defaults::messages::{MessagesInjection, maybe_inject_cache_control};
use betterlite_prompts::cache_defaults::{CacheFacts, CachePolicy};
use betterlite_prompts::cache_placement::system::SystemPrompt as CacheSystemPrompt;
use betterlite_prompts::message_content::Message;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::host::AnthropicMessagesHost;

pub struct CacheInjection<'call> {
    pub host: &'call AnthropicMessagesHost,
    pub keys: &'call Mutex<ModelCostKeys>,
    pub settings: Settings,
}

struct CallFacts<'call> {
    host: &'call AnthropicMessagesHost,
    keys: &'call Mutex<ModelCostKeys>,
}

#[derive(Deserialize)]
struct Provider {
    litellm_provider: String,
}

impl CallFacts<'_> {
    // Resolve bare aliases before family rules, keeping an explicit provider prefix authoritative.
    fn catalog_name<'name>(&'name self, model: &'name str) -> &'name str {
        if model.contains('/') {
            return model;
        }
        self.host
            .catalog
            .lookup
            .get(model)
            .map_or(model, AsRef::as_ref)
    }
}

impl ModelFacts for CallFacts<'_> {
    fn cache_breakpoint_flag(&self, model: &str) -> Option<bool> {
        let name = self.catalog_name(model);
        exact_capability(&self.host.source, name, "supports_prompt_cache_breakpoint")
            .ok()
            .flatten()
    }

    fn provider(&self, model: &str) -> Option<String> {
        let lookup = ProviderLookup {
            model: Some(self.catalog_name(model)),
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        };
        if let Some(target) = self.host.resolve(&lookup) {
            return Some(target.provider);
        }
        // A gateway reload can supply raw rows missing from the routing catalog.
        let entry = self.host.map.entries.get(model)?;
        let record: Provider = serde_json::from_str(entry.get()).ok()?;
        Some(record.litellm_provider)
    }
}

impl CacheFacts for CallFacts<'_> {
    fn supports_prompt_caching(&self, model: &str, provider: &str) -> bool {
        let resolution = self.host.resolution();
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        let mut capabilities = self.host.capabilities(&mut keys, &resolution);
        let request = CapabilityRequest {
            model,
            custom_llm_provider: Some(provider),
        };
        let key = NamedCapability::PromptCaching.key();
        // Without live metadata or HF reads each lookup finishes on its first poll.
        let supported = capabilities
            .supports_factory(&request, key)
            .now_or_never()
            .unwrap_or(false);
        if supported || self.host.map.entries.contains_key(model) {
            return supported;
        }
        // Only an unexpanded alias needs its canonical row, and a qualified opt-out still wins.
        let Some(canonical) = self.host.catalog.lookup.get(model) else {
            return false;
        };
        if capabilities
            .is_explicitly_disabled_factory(&request, key)
            .now_or_never()
            .unwrap_or(true)
        {
            return false;
        }
        let fallback = CapabilityRequest {
            model: canonical,
            ..request
        };
        capabilities
            .supports_factory(&fallback, key)
            .now_or_never()
            .unwrap_or(false)
    }
}

impl CacheControlHook for CacheInjection<'_> {
    fn maybe_inject_cache_control(
        &self,
        request: CacheControlRequest<'_>,
    ) -> Result<CacheControlOutcome, MessagesExecuteError> {
        let facts = CallFacts {
            host: self.host,
            keys: self.keys,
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
                environment: &self.host.environment,
                policy: CachePolicy {
                    global_enabled: self.settings.enabled,
                    ttl: self.settings.ttl.map(CacheTtl::as_str),
                },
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
