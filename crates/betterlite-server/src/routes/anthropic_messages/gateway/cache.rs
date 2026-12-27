use std::collections::BTreeMap;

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
use indexmap::IndexMap;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::routing::prompt_affinity::facts::{self, CatalogCacheFacts, CatalogFactsError};

pub(crate) struct GatewayCache {
    facts: Result<CatalogCacheFacts, CatalogFactsError>,
    policy: CachePolicy<'static>,
    pub(super) environment: BTreeMap<String, String>,
}

impl GatewayCache {
    pub(super) fn new(config: &Config, environment: &BTreeMap<String, String>) -> Self {
        Self {
            facts: facts::bundled_facts(),
            policy: facts::cache_policy(config, environment),
            environment: environment.clone(),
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
                policy: self.policy,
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
