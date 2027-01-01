use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_mcp_discovery::records::{
    DiscoveryRequest, ResponsesMcpDiscoveryInput,
};
use betterlite_core::api::responses_mcp_discovery::service::ResponsesMcpDiscovery;
use betterlite_core::api::responses_mcp_selection::served::served_names;
use betterlite_core::api::responses_mcp_selection::tools::{
    McpToolConfig, proxy_path_names, split_mcp_tools,
};
use betterlite_sdk::router_single_calls::RouterSingleCalls;
use betterlite_server_mcp::mcp::semantic_filter::{
    FilterEncoders, SemanticFilterSettings, SemanticMCPToolFilter,
};
use betterlite_server_ops::hooks::mcp_semantic_filter::index::FilterIndex;
use betterlite_server_ops::hooks::mcp_semantic_filter::{
    SemanticFilterError, SemanticFilterRuntime, SemanticToolFilterSettings, SemanticToolIndex,
};
use serde::Deserialize as _;

use super::llm_tools::McpLlmTools;
use super::state::McpState;
use super::upstream::McpUpstream;
use super::upstream::listing::Listing;
use crate::app::inference::router_calls::encoder::{EncoderCall, RouterEncoder};
use crate::app::inference::router_calls::router_calls;
use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;

mod tests;

const NO_ROUTER: &str = "llm_router is None";

// The proxy's router and MCP manager behind the semantic filter. The cell that holds it lives in Shared, so it keeps handles and never the ServerState.
pub(crate) struct GatewayFilterRuntime {
    router: Arc<RouterHandle>,
    single: Arc<RouterSingleCalls>,
    upstream: Arc<McpUpstream>,
    area: Arc<McpState>,
    tools: McpLlmTools,
}

impl GatewayFilterRuntime {
    fn build(state: &Arc<ServerState>) -> Result<Self, String> {
        let calls = router_calls(state).map_err(|error| error.to_string())?;
        let area = McpState::shared(state);
        let upstream = area
            .upstream
            .as_ref()
            .map(Arc::clone)
            .map_err(|error| error.to_string())?;
        Ok(Self {
            router: Arc::clone(&state.shared.router),
            single: calls.single,
            upstream,
            tools: McpLlmTools::from_state(state),
            area,
        })
    }

    // the registry as it is now, since a database reload can add or drop servers between requests
    async fn gateway(&self) -> McpLlmTools {
        let mut gateway = self.tools.clone();
        gateway.snapshot(&self.area).await;
        gateway
    }

    // _gateway_served_names; a toolset lookup that fails logs at debug and serves nothing, as _toolset_exists does
    async fn served(&self, gateway: &McpLlmTools, names: BTreeSet<String>) -> BTreeSet<String> {
        let prefixes = &self.area.core.registry.prefixes;
        let served = served_names(names, gateway, gateway, prefixes).await;
        for diagnostic in &served.diagnostics {
            tracing::debug!("{}", diagnostic.message);
        }
        served.names
    }

    // initialize_from_config's SemanticMCPToolFilter: always enabled, over LiteLLMRouterEncoder's blocking and async router calls
    fn filter(&self, settings: &SemanticToolFilterSettings) -> SemanticMCPToolFilter {
        SemanticMCPToolFilter::new(
            SemanticFilterSettings {
                embedding_model: settings.embedding_model.clone(),
                top_k: settings.top_k,
                similarity_threshold: settings.similarity_threshold,
                prefix_separator: self.area.core.settings.prefix_separator.clone(),
                enabled: true,
            },
            FilterEncoders {
                embedding: Arc::new(RouterEncoder {
                    single: Arc::clone(&self.single),
                    call: EncoderCall::Embedding,
                }),
                aembedding: Arc::new(RouterEncoder {
                    single: Arc::clone(&self.single),
                    call: EncoderCall::Aembedding,
                }),
            },
        )
    }
}

// the hook passes only the caller, so no header, tag or trace id reaches the listing
fn discovery_input(
    caller: &UserAPIKeyAuth,
    gateway_tools: Vec<McpToolConfig>,
) -> ResponsesMcpDiscoveryInput<UserAPIKeyAuth> {
    ResponsesMcpDiscoveryInput {
        request: DiscoveryRequest {
            secret_fields: None,
            user_api_key_auth: Some(caller.clone()),
            metadata: None,
            litellm_metadata: None,
            litellm_params: None,
            proxy_server_request: None,
            litellm_trace_id: None,
            litellm_call_id: None,
            model: None,
            guardrails: None,
            guardrail_config: None,
        },
        tools: Vec::new(),
        gateway_tools,
        permission_context: None,
    }
}

#[async_trait]
impl SemanticFilterRuntime for GatewayFilterRuntime {
    async fn build_index(
        &self,
        settings: &SemanticToolFilterSettings,
    ) -> Result<Arc<dyn SemanticToolIndex>, SemanticFilterError> {
        // a router the database sync installs after startup counts for the next build
        if self.router.get().is_none() {
            tracing::warn!("Cannot initialize semantic filter: llm_router is None");
            return Err(SemanticFilterError::Failed(NO_ROUTER.to_owned()));
        }
        let filter = self.filter(settings);
        let listing: &Listing = &self.upstream.listing;
        filter
            .build_router_from_mcp_registry(listing)
            .await
            .map_err(|error| SemanticFilterError::Failed(error.to_string()))?;
        Ok(Arc::new(FilterIndex { filter }))
    }

    // _expand_mcp_tools: the gateway references become the caller's tools in the responses shape, without null fields
    async fn expand_mcp_tools(
        &self,
        tools: &[JsonValue],
        user_api_key_dict: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonValue>, SemanticFilterError> {
        let configs = tools
            .iter()
            .map(McpToolConfig::deserialize)
            .collect::<Result<Vec<McpToolConfig>, serde_json::Error>>()
            .map_err(|error| SemanticFilterError::Failed(error.to_string()))?;
        let mut gateway = self.gateway().await;
        gateway.key = Some(Arc::new(user_api_key_dict.clone()));
        let served = self.served(&gateway, proxy_path_names(&configs)).await;
        let split = split_mcp_tools(&configs, &served);
        if split.gateway_tools.is_empty() {
            return Ok(Vec::new());
        }
        let settings = gateway.settings.clone();
        let discovery = ResponsesMcpDiscovery::new(
            gateway.clone(),
            gateway.clone(),
            gateway,
            settings,
            ApiLimits::default(),
        );
        let input = discovery_input(user_api_key_dict, split.gateway_tools);
        let found = Box::pin(discovery.discover_to_openai(&input))
            .await
            .map_err(|error| SemanticFilterError::Failed(error.to_string()))?;
        found
            .openai_tools
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<JsonValue>, serde_json::Error>>()
            .map_err(|error| SemanticFilterError::Failed(error.to_string()))
    }

    async fn served_mcp_names(&self, names: BTreeSet<String>) -> BTreeSet<String> {
        let gateway = self.gateway().await;
        self.served(&gateway, names).await
    }
}

// LiteLLM builds the filter and runs the first reload before it accepts requests, so the builds the lifespan asked for run here, before the listener opens
pub(crate) async fn start(state: &Arc<ServerState>) {
    let slot = &state.shared.semantic_filter;
    match GatewayFilterRuntime::build(state) {
        Ok(runtime) => slot.runtime.install(Arc::new(runtime), slot).await,
        Err(reason) => {
            tracing::error!("The MCP semantic tool filter runtime could not start: {reason}");
            slot.runtime.fail(reason, slot);
        }
    }
}
