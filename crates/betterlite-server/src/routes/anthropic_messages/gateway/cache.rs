use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::prompt_cache_accounting::{CacheTtl, Settings, ttl_from_setting};
use betterlite_context::anthropic_catalog_lookup::exact_capability;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook, CacheControlOutcome, CacheControlRequest,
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
use betterlite_provider::anthropic_dispatch::gateway::runtime::LiveCostMap;
use betterlite_provider::api::messages_native_prepare::anthropic_send::host::AnthropicMessagesHost;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::host::{self, GatewayHost};

struct CallFacts<'call> {
    host: &'call AnthropicMessagesHost,
    keys: &'call Mutex<ModelCostKeys>,
}

#[derive(Deserialize)]
struct Provider {
    litellm_provider: String,
}

impl ModelFacts for CallFacts<'_> {
    fn cache_breakpoint_flag(&self, model: &str) -> Option<bool> {
        exact_capability(&self.host.source, model, "supports_prompt_cache_breakpoint")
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
        let entry = self.host.map.entries.get(model)?;
        let record: Provider = serde_json::from_str(entry.get()).ok()?;
        Some(record.litellm_provider)
    }
}

impl CacheFacts for CallFacts<'_> {
    fn supports_prompt_caching(&self, model: &str, provider: &str) -> bool {
        let resolution = host::resolution(self.host);
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        let mut capabilities = host::capabilities(self.host, &mut keys, &resolution);
        let request = CapabilityRequest {
            model,
            custom_llm_provider: Some(provider),
        };
        // Without live metadata or HF reads the lookup finishes on its first poll.
        capabilities
            .supports_factory(&request, NamedCapability::PromptCaching.key())
            .now_or_never()
            .unwrap_or(false)
    }
}

pub(super) struct GatewayCache {
    pub(super) startup: Settings,
    pub(super) overrides: Arc<RuntimeOverrides>,
    pub(super) environment: BTreeMap<String, String>,
    // the snapshot's alias-expanded map, whose case-folded key index lives until the next swap
    pub(super) cost: Arc<LiveCostMap>,
}

impl GatewayCache {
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

impl CacheControlHook for GatewayHost {
    fn maybe_inject_cache_control(
        &self,
        request: CacheControlRequest<'_>,
    ) -> Result<CacheControlOutcome, MessagesExecuteError> {
        let facts = CallFacts {
            host: &self.anthropic,
            keys: &self.cache.cost.keys,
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
                environment: &self.cache.environment,
                policy: self.cache.policy(),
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
