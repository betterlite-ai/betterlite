use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use betterlite_config::sections::prompt_cache_accounting::{CacheTtl, Settings, ttl_from_setting};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook, CacheControlOutcome, CacheControlRequest,
};
use betterlite_models::decisions::Json;
use betterlite_models::source::CatalogStore;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use betterlite_prompts::cache_defaults::CachePolicy;
use betterlite_prompts::cache_defaults::messages::{MessagesInjection, maybe_inject_cache_control};
use betterlite_prompts::cache_placement::system::SystemPrompt as CacheSystemPrompt;
use betterlite_prompts::message_content::Message;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use indexmap::IndexMap;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::routing::prompt_affinity::facts::CatalogCacheFacts;

const ENABLE_KEY: &str = "enable_anthropic_prompt_caching";
const TTL_KEY: &str = "anthropic_prompt_caching_ttl";

pub(crate) struct GatewayCache {
    // the live cost map; each call reads the prompt caching flags from the snapshot it loads
    model_cost: Arc<CatalogStore>,
    // the config file and environment values; a stored litellm_settings row replaces each one on the next call
    section: Settings,
    overrides: Arc<RuntimeOverrides>,
    pub(super) environment: BTreeMap<String, String>,
}

impl GatewayCache {
    pub(super) fn new(
        config: &Config,
        environment: &BTreeMap<String, String>,
        overrides: Arc<RuntimeOverrides>,
        model_cost: Arc<CatalogStore>,
    ) -> Self {
        Self {
            model_cost,
            section: config.sections.prompt_cache_accounting,
            overrides,
            environment: environment.clone(),
        }
    }

    // anthropic_cache_control_hook reads both module attributes per call: only a true enables, only "5m" or "1h" is a ttl
    fn policy(&self) -> CachePolicy<'static> {
        let enabled = self
            .overrides
            .current(ENABLE_KEY, &self.section.enabled, |stored| {
                Ok::<bool, Infallible>(matches!(stored, JsonValue::Bool(true)))
            });
        let ttl = self
            .overrides
            .current(TTL_KEY, &self.section.ttl, |stored| {
                Ok::<Option<CacheTtl>, Infallible>(stored.as_str().and_then(ttl_from_setting))
            });
        CachePolicy {
            global_enabled: enabled,
            ttl: ttl.map(CacheTtl::as_str),
        }
    }
}
impl CacheControlHook for GatewayCache {
    fn maybe_inject_cache_control(
        &self,
        request: CacheControlRequest<'_>,
    ) -> Result<CacheControlOutcome, MessagesExecuteError> {
        let facts = CatalogCacheFacts {
            map: Arc::clone(&self.model_cost.load().cost_map),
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
