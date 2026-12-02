use std::collections::BTreeMap;

use super::GatewaySetupError;
use betterlite_config::types::Config;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook, CacheControlOutcome, CacheControlRequest,
};
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use betterlite_prompts::cache_accounting::dialect::ModelFacts;
use betterlite_prompts::cache_defaults::messages::{MessagesInjection, maybe_inject_cache_control};
use betterlite_prompts::cache_defaults::{CacheFacts, CachePolicy};
use betterlite_prompts::cache_placement::system::SystemPrompt as CacheSystemPrompt;
use betterlite_prompts::message_content::Message;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde::Serialize;
use serde::de::DeserializeOwned;

const BREAKPOINT_FLAG: &str = "supports_prompt_cache_breakpoint";
const PROMPT_CACHING_FLAG: &str = "supports_prompt_caching";
const PROVIDER_KEY: &str = "litellm_provider";
const GLOBAL_FLAG_ENV: &str = "LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING";
const PREFIX_PROVIDERS: [&str; 5] = ["anthropic", "azure_ai", "bedrock", "openai", "vertex_ai"];
pub(crate) struct GatewayCache {
    map: Result<ModelCostMap, GatewaySetupError>,
    global_enabled: bool,
    ttl: Option<&'static str>,
    pub(super) environment: BTreeMap<String, String>,
}

impl GatewayCache {
    pub(super) fn new(config: &Config) -> Self {
        let map = (BundledCatalog::default().asset)()
            .map_err(GatewaySetupError::Asset)
            .and_then(|bytes| ModelCostMap::parse(&bytes).map_err(GatewaySetupError::CostMap));
        let global_enabled = config
            .environment_variables
            .get(GLOBAL_FLAG_ENV)
            .and_then(|value| value.as_ref())
            .is_some_and(|secret| secret.expose_secret().to_lowercase() == "true");
        Self {
            map,
            global_enabled,
            ttl: config
                .sections
                .prompt_cache_accounting
                .ttl
                .map(|ttl| ttl.as_str()),
            environment: super::host::environment(config),
        }
    }
}
impl CacheControlHook for GatewayCache {
    fn maybe_inject_cache_control(
        &self,
        request: CacheControlRequest<'_>,
    ) -> Result<CacheControlOutcome, MessagesExecuteError> {
        let map = self
            .map
            .as_ref()
            .map_err(|error| raised(error.to_string()))?;
        let facts = GatewayCacheFacts { map };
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
                policy: CachePolicy {
                    global_enabled: self.global_enabled,
                    ttl: self.ttl,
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

struct GatewayCacheFacts<'map> {
    map: &'map ModelCostMap,
}
impl GatewayCacheFacts<'_> {
    fn value<T: DeserializeOwned>(&self, model: &str, name: &str) -> Option<T> {
        let raw = self.map.entries.get(model)?;
        let parsed: PromptJson = serde_json::from_str(raw.get()).ok()?;
        let PromptJson::Object(fields) = parsed else {
            return None;
        };
        serde_json::to_value(fields.get(name)?)
            .ok()
            .and_then(|value| serde_json::from_value(value).ok())
    }
}

impl ModelFacts for GatewayCacheFacts<'_> {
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
impl CacheFacts for GatewayCacheFacts<'_> {
    fn supports_prompt_caching(&self, model: &str, _provider: &str) -> bool {
        let suffix = model.rsplit('/').next().unwrap_or(model);
        [model, suffix]
            .into_iter()
            .find_map(|key| self.value(key, PROMPT_CACHING_FLAG))
            .unwrap_or(false)
    }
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
