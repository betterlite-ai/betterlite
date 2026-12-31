use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::responses_create::error::{
    InterceptionError, ListingFailure, RoundError,
};
use betterlite_core::api::responses_create::interception::CreateInterception;
use betterlite_core::api::responses_file_search_loop::ports::{SearchRequest, VectorStoreSearches};
use betterlite_core::api::responses_mcp_discovery::{
    AllowedServersRequest, McpToolListing, ToolListingRequest, ToolsetLookup, ToolsetLookupRequest,
    service::ResponsesMcpDiscovery,
};
use betterlite_core::api::responses_mcp_dispatch::{
    gateway_ports::{GatewayFollowUp, GatewayPortError, OwnedMcpExecute},
    interception::{DispatchInterception, DispatchPolicy},
    records::DispatchSettings,
};
use betterlite_core::api::responses_mcp_stream_round::log::NoLog;
use betterlite_core::api::vector_search_execution::config::{Params, SearchQuery};
use betterlite_core::api::vector_store_search::service::{Entry, SearchCall};
use betterlite_core::routes::CallType;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_mcp::{server_record::MCPServer, tools::schemas::McpTool};
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use betterlite_sdk::mcp_loop::responses_ports::ResponsesMcpPorts;
use rust_decimal::Decimal;

use super::continuation::{ContinuationError, logging};
use super::dispatch::environment;
use super::provider::Provider;
use crate::app::mcp::llm_tools::McpLlmTools;
use crate::app::mcp::state::McpState;
use crate::shared_ports::vector_search::{SearchError, ServerVectorSearch};
use crate::state::ServerState;

pub(super) struct RouteSearches<'state> {
    pub(super) server: &'state ServerState,
    pub(super) search: ServerVectorSearch<'state>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum RouteSearchError {
    #[error("could not initialize search logging")]
    Logging(#[from] ContinuationError),
    #[error(transparent)]
    Search(#[from] SearchError),
    #[error("invalid vector store search response")]
    Response(#[from] ResponseRewriteError),
}

#[async_trait]
impl VectorStoreSearches for RouteSearches<'_> {
    type Error = RouteSearchError;

    async fn asearch(
        &self,
        request: SearchRequest<'_>,
    ) -> Result<VectorStoreSearchResponse, Self::Error> {
        let query = SearchQuery::Text(request.query.to_owned());
        let params = Params::new();
        let call = SearchCall {
            vector_store_id: request.vector_store_id,
            query: &query,
            optional: &params,
            kwargs: &params,
            extra_headers: None,
            extra_body: None,
            timeout: None,
            custom_llm_provider: None,
            executor: None,
            entry: Entry::Asynchronous,
        };
        let mut state = logging(self.server, "", CallType::Asearch, None)?;
        let env = environment(self.server, state.start_time);
        let mut log = LogContext {
            state: &mut state,
            env: &env,
        };
        let answer = self.search.search(&call, &mut log).await?;
        Ok(transcode(&answer)?)
    }
}

// Only the policy for a dispatch with GatewayFollowUp changes. Keep the existing listing and its key together.
pub(super) struct SearchListing(McpLlmTools);

#[async_trait]
impl McpToolListing for SearchListing {
    type Auth = UserAPIKeyAuth;
    type Error = <McpLlmTools as McpToolListing>::Error;

    fn has_database(&self) -> bool {
        self.0.has_database()
    }

    async fn list_tools(
        &self,
        request: &ToolListingRequest<'_, Self::Auth>,
    ) -> Result<Vec<McpTool>, Self::Error> {
        self.0.list_tools(request).await
    }

    async fn allowed_servers(
        &self,
        request: &AllowedServersRequest<'_, Self::Auth>,
    ) -> Result<Vec<MCPServer>, Self::Error> {
        self.0.allowed_servers(request).await
    }

    async fn lookup_toolset(
        &self,
        request: &ToolsetLookupRequest<'_, Self::Auth>,
    ) -> Result<ToolsetLookup, Self::Error> {
        self.0.lookup_toolset(request).await
    }
}

type FollowFailure = GatewayPortError<RoundError>;

// GatewayFollowUp uses the SDK's error conversion. Mixed tool requests still use the gateway's admission policy.
impl DispatchPolicy<RoundError, FollowFailure> for SearchListing {
    const CREATE: fn(RoundError) -> RoundError =
        <McpLlmTools as DispatchPolicy<RoundError, InterceptionError>>::CREATE;
    const FOLLOW: fn(FollowFailure) -> RoundError =
        <ResponsesMcpPorts as DispatchPolicy<RoundError, FollowFailure>>::FOLLOW;

    fn listing(error: Self::Error) -> ListingFailure {
        <McpLlmTools as DispatchPolicy<RoundError, InterceptionError>>::listing(error)
    }

    fn principal(&self, facts: &mut PrincipalFacts) -> Result<(), ResponseRewriteError> {
        <McpLlmTools as DispatchPolicy<RoundError, InterceptionError>>::principal(&self.0, facts)
    }
}

pub(super) fn discovery(
    tools: &McpLlmTools,
    limits: ApiLimits,
) -> ResponsesMcpDiscovery<SearchListing, McpLlmTools, McpLlmTools> {
    let listing = SearchListing(tools.clone());
    ResponsesMcpDiscovery::new(
        listing,
        tools.clone(),
        tools.clone(),
        tools.settings.clone(),
        limits,
    )
}

pub(super) async fn interception<'call>(
    provider: &'call Provider,
    pair: (GatewayFollowUp<'call, Provider>, RouteSearches<'call>),
) -> impl CreateInterception<()> + 'call {
    let area = McpState::shared(&provider.server);
    let mut tools: McpLlmTools = McpLlmTools::from_state(&provider.server);
    tools.snapshot(&area).await;
    tools.key = Some(Arc::new(provider.auth.clone()));
    let limits = ApiLimits::default();
    let timeout = provider.deployment.timeout;
    let (id, now) = (area.id, area.now);
    let execution = Arc::new(tools.clone());
    let executor = OwnedMcpExecute {
        port: Arc::<McpLlmTools>::clone(&execution),
        logging: execution,
        settings: tools.execution,
        limits,
        prefixes: area.core.registry.prefixes.clone(),
        timeout,
    };
    DispatchInterception {
        search: Some(pair),
        create: provider.clone(),
        provider: Arc::new(provider.clone()),
        discovery: discovery(&tools, limits),
        settings: DispatchSettings {
            client_side_auth_header_name: tools.settings.header_name.clone(),
        },
        key_header_name: tools.scan.custom_key_header_name.clone(),
        upstream_header_names: tools.scan.upstream_credential_names.clone(),
        toolsets: tools,
        proxy_logging: true,
        executor: Arc::new(executor),
        round_log: Arc::new(NoLog),
        ids: Arc::new(move || id().simple().to_string()),
        clock: Arc::new(move || Decimal::from(now().timestamp())),
        limits,
        timeout,
    }
}
