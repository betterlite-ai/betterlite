use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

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

use self::error::StartError;
use super::llm_tools::McpLlmTools;
use super::state::McpState;
use super::upstream::McpUpstream;
use super::upstream::listing::Listing;
use crate::app::inference::router_calls::encoder::{EncoderCall, RouterEncoder};
use crate::app::inference::router_calls::router_calls;
use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;

pub mod error;
mod tests;

const NO_ROUTER: &str = "llm_router is None";
const GONE: &str = "the server state is gone";

// The proxy's router and MCP manager behind the semantic filter. The cell that holds it lives in Shared, whose logging the router calls reach, so every handle is weak.
pub(crate) struct GatewayFilterRuntime {
    router: Weak<RouterHandle>,
    single: Weak<RouterSingleCalls>,
    upstream: Weak<McpUpstream>,
    area: Weak<McpState>,
    tools: McpLlmTools,
}

impl GatewayFilterRuntime {
    fn build(state: &Arc<ServerState>) -> Result<Self, StartError> {
        let calls = router_calls(state)?;
        let area = McpState::shared(state);
        let upstream = area.upstream.as_ref().map_err(Arc::clone)?;
        Ok(Self {
            router: Arc::downgrade(&state.shared.router),
            single: Arc::downgrade(&calls.single),
            upstream: Arc::downgrade(upstream),
            area: Arc::downgrade(&area),
            tools: McpLlmTools::from_state(state),
        })
    }

    // the registry as it is now, since a database reload can add or drop servers between requests; None once the server is gone
    async fn gateway(&self) -> Option<(McpLlmTools, Arc<McpState>)> {
        let area = self.area.upgrade()?;
        let mut gateway = self.tools.clone();
        gateway.snapshot(&area).await;
        Some((gateway, area))
    }

    // initialize_from_config's SemanticMCPToolFilter: always enabled, over LiteLLMRouterEncoder's blocking and async router calls
    fn filter(
        &self,
        settings: &SemanticToolFilterSettings,
        area: &McpState,
    ) -> SemanticMCPToolFilter {
        SemanticMCPToolFilter::new(
            SemanticFilterSettings {
                embedding_model: settings.embedding_model.clone(),
                top_k: settings.top_k,
                similarity_threshold: settings.similarity_threshold,
                prefix_separator: area.core.settings.prefix_separator.clone(),
                enabled: true,
            },
            FilterEncoders {
                embedding: Arc::new(RouterEncoder {
                    single: Weak::clone(&self.single),
                    call: EncoderCall::Embedding,
                }),
                aembedding: Arc::new(RouterEncoder {
                    single: Weak::clone(&self.single),
                    call: EncoderCall::Aembedding,
                }),
            },
        )
    }
}

// _gateway_served_names; a toolset lookup that fails logs at debug and serves nothing, as _toolset_exists does
async fn gateway_served_names(
    gateway: &McpLlmTools,
    area: &McpState,
    names: BTreeSet<String>,
) -> BTreeSet<String> {
    let prefixes = &area.core.registry.prefixes;
    let served = served_names(names, gateway, gateway, prefixes).await;
    for diagnostic in &served.diagnostics {
        tracing::debug!("{}", diagnostic.message);
    }
    served.names
}

// _process_mcp_tools_to_openai_format for the caller alone: the hook passes no header, tag or trace id, and each tool is dumped without null fields
async fn discovered(
    gateway: McpLlmTools,
    caller: &UserAPIKeyAuth,
    gateway_tools: Vec<McpToolConfig>,
) -> Result<Vec<JsonValue>, SemanticFilterError> {
    let input = ResponsesMcpDiscoveryInput {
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
    };
    let settings = gateway.settings.clone();
    let discovery = ResponsesMcpDiscovery::new(
        gateway.clone(),
        gateway.clone(),
        gateway,
        settings,
        ApiLimits::default(),
    );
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

#[async_trait]
impl SemanticFilterRuntime for GatewayFilterRuntime {
    async fn build_index(
        &self,
        settings: &SemanticToolFilterSettings,
    ) -> Result<Arc<dyn SemanticToolIndex>, SemanticFilterError> {
        // a router the database sync installs after startup counts for the next build
        if self
            .router
            .upgrade()
            .is_none_or(|router| router.get().is_none())
        {
            tracing::warn!("Cannot initialize semantic filter: llm_router is None");
            return Err(SemanticFilterError::Failed(NO_ROUTER.to_owned()));
        }
        let (Some(area), Some(upstream)) = (self.area.upgrade(), self.upstream.upgrade()) else {
            return Err(SemanticFilterError::Failed(GONE.to_owned()));
        };
        let filter = self.filter(settings, &area);
        let listing: &Listing = &upstream.listing;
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
        let (mut gateway, area) = self
            .gateway()
            .await
            .ok_or_else(|| SemanticFilterError::Failed(GONE.to_owned()))?;
        gateway.key = Some(Arc::new(user_api_key_dict.clone()));
        let served = gateway_served_names(&gateway, &area, proxy_path_names(&configs)).await;
        let split = split_mcp_tools(&configs, &served);
        if split.gateway_tools.is_empty() {
            return Ok(Vec::new());
        }
        Box::pin(discovered(gateway, user_api_key_dict, split.gateway_tools)).await
    }

    async fn served_mcp_names(&self, names: BTreeSet<String>) -> BTreeSet<String> {
        match self.gateway().await {
            Some((gateway, area)) => gateway_served_names(&gateway, &area, names).await,
            None => BTreeSet::new(),
        }
    }
}

// LiteLLM builds the filter and runs the first reload before it accepts requests, so the builds the lifespan asked for run here, before the listener opens
pub(crate) async fn start(state: &Arc<ServerState>) {
    let slot = &state.shared.semantic_filter;
    match GatewayFilterRuntime::build(state) {
        Ok(runtime) => slot.runtime.install(Arc::new(runtime), slot).await,
        Err(error) => {
            tracing::error!("The MCP semantic tool filter runtime could not start: {error}");
            slot.runtime.fail(error.to_string(), slot);
        }
    }
}
