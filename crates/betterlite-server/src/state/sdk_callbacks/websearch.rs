pub mod adapter;
mod agentic;
pub mod caller;
pub mod capabilities;
pub mod error;
pub mod runner;
pub mod search;
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::websearch_request_hooks::Settings;
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_native_execute::seams::{
    PreRequestHook, SearchRequest, SearchShortCircuit,
};
use betterlite_core::routes::CallType;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::registry::error::RegistryError;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Object;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::{DeploymentHook, HookError};
use betterlite_websearch::anthropic_followup::plan::AnthropicFollowup;
use betterlite_websearch::chat_responses_followup::ChatResponsesFollowup;
use betterlite_websearch::chat_responses_followup::search::SearchExecutor;
use betterlite_websearch::loop_eligibility::WebSearchInterceptionState;
use betterlite_websearch::websearch_request_hooks::WebSearchInterceptionLogger;
use indexmap::IndexMap;

use super::BuildInputs;
use super::list::SdkCallbackEntry;
use error::CallbackError;
use search::{RouterSearch, SearchParts};

pub const CALLBACK_NAME: &str = "websearch_interception";

// LiteLLM's two request hooks share one rewrite, told apart by the hook that asked
#[derive(Clone, Copy)]
enum Rewrite {
    Deployment(Option<CallType>),
    Request,
}

// One WebSearchInterceptionLogger: B4116's hooks, B4117's gate, B4115's search and B4118's plan dispatcher over B4119's builders
pub struct WebSearchCallback {
    logger: WebSearchInterceptionLogger,
    gate: WebSearchInterceptionState,
    search: Arc<RouterSearch>,
    followup: AnthropicFollowup,
}

pub fn build(inputs: &BuildInputs<'_>) -> Result<SdkCallbackEntry, RegistryError> {
    let settings = inputs.config.sections.websearch_request_hooks.clone();
    let parts = SearchParts::new(inputs.config, inputs.shared);
    Ok(entry(settings, &parts))
}

// initialize_from_proxy_config's logger, already resolved by the config section, with every view over one object
#[must_use]
pub fn entry(settings: Settings, parts: &SearchParts) -> SdkCallbackEntry {
    let search = Arc::new(RouterSearch {
        enabled_providers: settings.enabled_providers.clone(),
        search_tool_name: settings.search_tool_name.clone(),
        parts: parts.clone(),
    });
    let executor: Arc<dyn SearchExecutor> = Arc::<RouterSearch>::clone(&search);
    let callback = Arc::new(WebSearchCallback {
        gate: WebSearchInterceptionState {
            enabled_providers: Some(settings.enabled_providers.clone()),
        },
        logger: WebSearchInterceptionLogger::from(settings),
        search,
        followup: AnthropicFollowup {
            followup: ChatResponsesFollowup { search: executor },
        },
    });
    SdkCallbackEntry {
        name: CALLBACK_NAME.to_owned(),
        deployment: Some(Arc::<WebSearchCallback>::clone(&callback)),
        agentic: Some(Arc::<WebSearchCallback>::clone(&callback)),
        pre_request: Some(Arc::<WebSearchCallback>::clone(&callback)),
        search: Some(callback),
    }
}

impl WebSearchCallback {
    fn rewritten(
        &self,
        kwargs: &RequestMap,
        rewrite: Rewrite,
    ) -> Result<Option<RequestMap>, CallbackError> {
        let input: Object = serde_json::to_value(kwargs).and_then(serde_json::from_value)?;
        let output = match rewrite {
            Rewrite::Deployment(call_type) => self
                .logger
                .async_pre_call_deployment_hook(&input, call_type),
            Rewrite::Request => self.logger.async_pre_request_hook(&input),
        }?;
        let Some(converted) = output else {
            return Ok(None);
        };
        Ok(Some(
            serde_json::to_value(converted).and_then(serde_json::from_value)?,
        ))
    }
}

impl CallbackLogger for WebSearchCallback {
    fn callback_name(&self) -> &str {
        CALLBACK_NAME
    }
}

#[async_trait]
impl DeploymentHook for WebSearchCallback {
    async fn pre_call_deployment_hook(
        &self,
        request: &mut RequestMap,
        call_type: Option<CallType>,
    ) -> Result<Option<RequestMap>, HookError> {
        self.rewritten(request, Rewrite::Deployment(call_type))
            .map_err(HookError::from)
    }
}

#[async_trait]
impl PreRequestHook for WebSearchCallback {
    fn callback_name(&self) -> &str {
        CALLBACK_NAME
    }

    async fn pre_request(
        &self,
        _model: &str,
        _messages: &[Json],
        kwargs: &mut IndexMap<String, Json>,
    ) -> Result<Option<IndexMap<String, Json>>, MessagesExecuteError> {
        self.rewritten(kwargs, Rewrite::Request)
            .map_err(MessagesExecuteError::from)
    }
}

#[async_trait]
impl SearchShortCircuit for WebSearchCallback {
    fn callback_name(&self) -> &str {
        CALLBACK_NAME
    }

    async fn try_short_circuit_search(
        &self,
        request: &SearchRequest<'_>,
    ) -> Result<Option<Json>, MessagesExecuteError> {
        self.search
            .short_circuit(request)
            .await
            .map_err(MessagesExecuteError::from)
    }
}
