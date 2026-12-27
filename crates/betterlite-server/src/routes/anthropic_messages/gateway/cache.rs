use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use betterlite_config::sections::prompt_cache_accounting::{CacheTtl, Settings, ttl_from_setting};
use betterlite_config::types::Config;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook, CacheControlOutcome, CacheControlRequest,
};
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use betterlite_prompts::cache_defaults::CachePolicy;
use betterlite_prompts::cache_defaults::messages::{MessagesInjection, maybe_inject_cache_control};
use betterlite_prompts::cache_placement::system::SystemPrompt as CacheSystemPrompt;
use betterlite_prompts::message_content::Message;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use indexmap::IndexMap;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::GatewayMessagesDispatch;
use crate::routing::prompt_affinity::facts::{self, CatalogCacheFacts, CatalogFactsError};

pub(crate) struct GatewayCache {
    facts: Result<CatalogCacheFacts, CatalogFactsError>,
    startup: Settings,
    overrides: OnceLock<Arc<RuntimeOverrides>>,
    pub(super) environment: BTreeMap<String, String>,
}

impl GatewayMessagesDispatch {
    #[must_use]
    pub(crate) fn with_cache_overrides(self, overrides: &Arc<RuntimeOverrides>) -> Self {
        self.parts
            .cache
            .overrides
            .get_or_init(|| Arc::clone(overrides));
        self
    }
}

impl GatewayCache {
    pub(super) fn new(config: &Config, environment: &BTreeMap<String, String>) -> Self {
        Self {
            facts: facts::bundled_facts(),
            startup: config.sections.prompt_cache_accounting,
            overrides: OnceLock::new(),
            environment: environment.clone(),
        }
    }

    fn policy(&self) -> CachePolicy<'static> {
        let stored = |key| {
            self.overrides
                .get()?
                .get(key)
                .filter(|value| !value.is_null())
        };
        let global_enabled = stored("enable_anthropic_prompt_caching")
            .map_or(self.startup.enabled, |value| value.as_bool() == Some(true));
        let ttl = stored("anthropic_prompt_caching_ttl").map_or(self.startup.ttl, |value| {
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
        let facts = self
            .facts
            .as_ref()
            .map_err(|error| raised(error.to_string()))?;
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
            facts,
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
