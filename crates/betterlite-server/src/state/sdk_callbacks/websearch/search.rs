use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::tls::TlsPolicy;
use betterlite_config::types::Config;
use betterlite_context::agentic_loop_plan::JsonMap;
use betterlite_context::core_settings::CoreSettings;
use betterlite_core::api::messages_native_execute::seams::SearchRequest;
use betterlite_http::proxy::pool::ClientPool;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_prompts::message_content::Message;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_router::search_tool_routing::entry::SearchToolEntry;
use betterlite_server_ops::search_call_routes::ports::SearchToolSource as _;
use betterlite_websearch::call_transformation::outcome::SearchResult;
use betterlite_websearch::chat_responses_followup::search::SearchExecutor;
use betterlite_websearch::execution::WebSearchExecution;
use betterlite_websearch::execution::search::unclassified;
use betterlite_websearch::execution::short_circuit::ShortCircuitRequest;
use betterlite_websearch::records::RichWebSearchInput;
use betterlite_websearch::search_tool_access::authorization::SearchToolAuthorizer;
use betterlite_websearch::search_tool_access::hook_kwargs::SearchHookKwargs;
use betterlite_websearch::search_tool_access::tool_selection::SearchToolConfig;
use betterlite_websearch::tools::Tool;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde_json::value::to_raw_value;

use super::caller::{Caller, CallerGrants, CallerMetadata, caller};
use super::capabilities::NativeSearch;
use super::error::CallbackError;
use super::runner::{LiveRunner, RunnerParts};
use crate::app::inference::search_routes::tools::RouterSearchTools;
use crate::proxy_router::handle::RouterHandle;
use crate::state::shared::Shared;

type Execution = WebSearchExecution<LiveRunner, CallerGrants, CallerMetadata, NativeSearch>;

// the process-wide parts every websearch entry shares; the router is the live handle, so a tool added later is found
#[derive(Clone)]
pub struct SearchParts {
    pub router: Arc<RouterHandle>,
    pub runner: LiveRunner,
    pub capabilities: NativeSearch,
}

impl SearchParts {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let http = &shared.http;
        let parts = RunnerParts {
            pool: ClientPool::new(1, http.limits),
            tls: TlsPolicy::resolve(config, &shared.environment, None),
            core: CoreSettings::load(config, &shared.environment),
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH),
            proxy: Arc::clone(&http.policy),
            network_mock: http.network_mock,
            secrets: shared.live_secrets.clone(),
            environment: shared.environment.clone(),
        };
        Self {
            router: Arc::clone(&shared.router),
            runner: LiveRunner {
                parts: Arc::new(parts),
            },
            capabilities: NativeSearch {
                registry: Arc::new(JSONProviderRegistry::load()),
            },
        }
    }
}

// B4115's execution assembled per search from the router's current tools and the caller in the hook kwargs
pub struct RouterSearch {
    pub enabled_providers: Vec<String>,
    pub search_tool_name: Option<String>,
    pub parts: SearchParts,
}

impl RouterSearch {
    fn execution(&self, kwargs: &JsonMap) -> Result<Execution, CallbackError> {
        let Caller { grants, metadata } = caller(kwargs)?;
        let source = RouterSearchTools {
            router: Arc::clone(&self.parts.router),
        };
        let search_tools = source
            .entries()?
            .iter()
            .map(search_tool_config)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(WebSearchExecution {
            enabled_providers: Some(self.enabled_providers.clone()),
            search_tool_name: self.search_tool_name.clone(),
            search_tools: Some(search_tools),
            runner: self.parts.runner.clone(),
            authorizer: SearchToolAuthorizer {
                grants_port: grants,
            },
            metadata_source: metadata,
            capabilities: self.parts.capabilities.clone(),
        })
    }

    pub async fn short_circuit(
        &self,
        request: &SearchRequest<'_>,
    ) -> Result<Option<Json>, CallbackError> {
        let messages: Vec<Message> =
            serde_json::to_value(request.messages).and_then(serde_json::from_value)?;
        let tools: Option<Vec<Tool>> = request
            .tools
            .map(|listed| serde_json::to_value(listed).and_then(serde_json::from_value))
            .transpose()?;
        let encoded = serde_json::to_string(request.kwargs)?;
        let kwargs: JsonMap = serde_json::from_str(&encoded)?;
        let hook_kwargs: SearchHookKwargs = serde_json::from_str(&encoded)?;
        let short = ShortCircuitRequest {
            model: request.model,
            messages: &messages,
            tools: tools.as_deref(),
            custom_llm_provider: request.provider,
        };
        let answered = self
            .execution(&kwargs)?
            .try_short_circuit_search(&short, Some(&hook_kwargs))
            .await;
        let Some(response) = answered else {
            return Ok(None);
        };
        Ok(Some(
            serde_json::to_value(response).and_then(serde_json::from_value)?,
        ))
    }
}

#[async_trait]
impl SearchExecutor for RouterSearch {
    async fn execute_search(
        &self,
        query: &str,
        kwargs: &JsonMap,
        rich: Option<RichWebSearchInput>,
    ) -> SearchResult {
        let prepared = serde_json::to_string(kwargs)
            .and_then(|encoded| serde_json::from_str::<SearchHookKwargs>(&encoded))
            .map_err(CallbackError::from)
            .and_then(|hook_kwargs| Ok((self.execution(kwargs)?, hook_kwargs)));
        let (execution, hook_kwargs) = match prepared {
            Ok(found) => found,
            Err(error) => return SearchResult::Failed(unclassified(error.to_string())),
        };
        match execution
            .execute_search(query, Some(&hook_kwargs), rich.as_ref())
            .await
        {
            Ok((text, response)) => SearchResult::Succeeded { text, response },
            Err(failure) => SearchResult::Failed(failure),
        }
    }
}

// update_router_search_tools' dict: the provider apart, the tool's own credentials and every other parameter
pub(super) fn search_tool_config(
    entry: &SearchToolEntry,
) -> Result<SearchToolConfig, serde_json::Error> {
    let params = &entry.litellm_params;
    let mut litellm_params = IndexMap::new();
    if let Some(key) = &params.api_key {
        litellm_params.insert("api_key".to_owned(), to_raw_value(key.expose_secret())?);
    }
    if let Some(base) = &params.api_base {
        litellm_params.insert("api_base".to_owned(), to_raw_value(base)?);
    }
    for (name, value) in &params.extra {
        litellm_params.insert(name.clone(), to_raw_value(value)?);
    }
    Ok(SearchToolConfig {
        search_tool_name: entry.search_tool_name.clone(),
        search_provider: params.search_provider.clone(),
        litellm_params,
    })
}
