use std::collections::BTreeMap;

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

const BREAKPOINT_FLAG: &str = "supports_prompt_cache_breakpoint";
const PROMPT_CACHING_FLAG: &str = "supports_prompt_caching";
const PROVIDER_KEY: &str = "litellm_provider";
const GLOBAL_FLAG_ENV: &str = "LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING";
const PREFIX_PROVIDERS: [&str; 5] = ["anthropic", "azure_ai", "bedrock", "openai", "vertex_ai"];

// B4125's cache-control injection, over the bundled model cost map and the route's global caching settings.
pub(crate) struct GatewayCache {
    map: Result<ModelCostMap, String>,
    global_enabled: bool,
    ttl: Option<&'static str>,
    pub(super) environment: BTreeMap<String, String>,
}

impl GatewayCache {
    pub(super) fn new(config: &Config) -> Self {
        let map = (BundledCatalog::default().asset)()
            .map_err(|error| error.to_string())
            .and_then(|bytes| ModelCostMap::parse(&bytes).map_err(|error| error.to_string()));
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
            .map_err(|message| raised(message.clone()))?;
        let facts = GatewayCacheFacts { map };
        let messages: Vec<Message> = serde_json::to_value(request.messages)
            .and_then(serde_json::from_value)
            .map_err(|error| raised(error.to_string()))?;
        let system: Option<CacheSystemPrompt> = serde_json::to_value(request.system)
            .and_then(serde_json::from_value)
            .map_err(|error| raised(error.to_string()))?;
        let tools: Option<Vec<PromptJson>> = serde_json::to_value(request.tools)
            .and_then(serde_json::from_value)
            .map_err(|error| raised(error.to_string()))?;
        let mut params: PromptObject = serde_json::to_value(&*request.kwargs)
            .and_then(serde_json::from_value)
            .map_err(|error| raised(error.to_string()))?;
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
        let messages = serde_json::to_value(&placed.messages)
            .and_then(serde_json::from_value)
            .map_err(|error| raised(error.to_string()))?;
        let system: Option<Json> = serde_json::to_value(placed.system.as_ref())
            .and_then(serde_json::from_value)
            .map_err(|error| raised(error.to_string()))?;
        let params: IndexMap<String, Json> = serde_json::to_value(&params)
            .and_then(serde_json::from_value)
            .map_err(|error| raised(error.to_string()))?;
        *request.kwargs = params;
        Ok(CacheControlOutcome { messages, system })
    }
}

struct GatewayCacheFacts<'map> {
    map: &'map ModelCostMap,
}

impl GatewayCacheFacts<'_> {
    fn flag(&self, model: &str, name: &str) -> Option<bool> {
        let raw = self.map.entries.get(model)?;
        let parsed: PromptJson = serde_json::from_str(raw.get()).ok()?;
        match parsed {
            PromptJson::Object(fields) => match fields.get(name)? {
                PromptJson::Bool(flag) => Some(*flag),
                PromptJson::Null
                | PromptJson::Number(_)
                | PromptJson::Text(_)
                | PromptJson::List(_)
                | PromptJson::Object(_) => None,
            },
            PromptJson::Null
            | PromptJson::Bool(_)
            | PromptJson::Number(_)
            | PromptJson::Text(_)
            | PromptJson::List(_) => None,
        }
    }
}

impl ModelFacts for GatewayCacheFacts<'_> {
    fn cache_breakpoint_flag(&self, model: &str) -> Option<bool> {
        self.flag(model, BREAKPOINT_FLAG)
    }

    fn provider(&self, model: &str) -> Option<String> {
        if let Some((prefix, _rest)) = model.split_once('/')
            && PREFIX_PROVIDERS.contains(&prefix)
        {
            return Some(prefix.to_owned());
        }
        let raw = self.map.entries.get(model)?;
        let parsed: PromptJson = serde_json::from_str(raw.get()).ok()?;
        match parsed {
            PromptJson::Object(fields) => match fields.get(PROVIDER_KEY)? {
                PromptJson::Text(text) => Some(text.clone()),
                PromptJson::Null
                | PromptJson::Bool(_)
                | PromptJson::Number(_)
                | PromptJson::List(_)
                | PromptJson::Object(_) => None,
            },
            PromptJson::Null
            | PromptJson::Bool(_)
            | PromptJson::Number(_)
            | PromptJson::Text(_)
            | PromptJson::List(_) => None,
        }
    }
}

impl CacheFacts for GatewayCacheFacts<'_> {
    fn supports_prompt_caching(&self, model: &str, _provider: &str) -> bool {
        let suffix = model.rsplit('/').next().unwrap_or(model);
        [model, suffix]
            .into_iter()
            .find_map(|key| self.flag(key, PROMPT_CACHING_FLAG))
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
