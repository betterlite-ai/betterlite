use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;

use crate::api::responses_create::error::InterceptionError;
use crate::api::responses_create::interception::{DispatchArgs, FileSearchArgs};
use crate::api::responses_create_http::service::CreateLive;
use crate::api::responses_file_search_loop::ports::{ResponsesFollowUp, VectorStoreSearches};
use crate::api::responses_mcp_discovery::McpToolListing;
use crate::api::responses_mcp_discovery::records::ResponsesMcpDiscoveryInput;
use crate::api::responses_mcp_dispatch::execute::call_context;
use crate::api::responses_mcp_dispatch::records::{
    DispatchDiscovery, FileSearchCallParams, FileSearchDispatch, ResponsesMcpDispatchInput,
    ResponsesMcpStreaming,
};
use crate::api::responses_mcp_dispatch::{GatewayCreate, RefetchTools, ResponsesMcpDispatch};
use crate::api::responses_mcp_selection::ports::{
    McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource,
};
use crate::api::responses_mcp_selection::served::served_mcp_path_names;
use crate::api::responses_mcp_selection::tools::{McpToolConfig, split_mcp_tools};

use super::answer::discovery_input;
use super::{DispatchInterception, DispatchPolicy, input, live};

impl<Create, FollowUp, Searches, Listing, Permissions, Registry, Catalog, P>
    DispatchInterception<Create, FollowUp, Searches, Listing, Permissions, Registry, Catalog, P>
where
    Create: GatewayCreate,
    FollowUp: ResponsesFollowUp,
    Searches: VectorStoreSearches,
    Listing: McpToolListing<Auth = UserAPIKeyAuth>,
    Permissions: ToolsetPermissionSource,
    Registry: McpServerRegistry,
    Catalog: ToolsetCatalog,
    P: DispatchPolicy<Listing::Error>,
{
    // the dispatch over one file-search pair, borrowing the caller's own create and stream ports
    pub(super) fn service<'deps, F, S>(
        &'deps self,
        pair: (&'deps F, &'deps S),
    ) -> ResponsesMcpDispatch<'deps, Create, F, S, Self>
    where
        F: ResponsesFollowUp,
        S: VectorStoreSearches,
        Self: RefetchTools,
    {
        let (follow_up, searches) = pair;
        ResponsesMcpDispatch {
            create: &self.create,
            executor: self.executor.as_ref(),
            follow_up,
            searches,
            refetch: self,
            provider: Arc::clone(&self.provider),
            round_log: Arc::clone(&self.round_log),
            ids: Arc::clone(&self.ids),
            clock: Arc::clone(&self.clock),
            limits: self.limits,
            settings: self.settings.dispatch_settings(),
        }
    }

    fn policy(&self) -> PrefixPolicy {
        let tags = &self.discovery.settings.tags;
        PrefixPolicy {
            separator: tags.separator.clone(),
            short_prefix_enabled: tags.short_prefix_enabled,
        }
    }

    // the deployment's MCP logging facts, which B950's CallContext reads for header redaction and the proxy hooks
    fn logging(&self) -> input::DispatchLogging {
        input::DispatchLogging {
            proxy_logging: self.proxy_logging,
            key_header_name: self.key_header_name.clone(),
            upstream_header_names: self.upstream_header_names.clone(),
        }
    }

    // aresponses_api_with_mcp's front half: the served names, the split and the gateway listing (L203-L235)
    pub(super) async fn prepare(
        &self,
        args: &DispatchArgs<'_>,
    ) -> Result<ResponsesMcpDispatchInput, InterceptionError> {
        let configs = input::tool_configs(args.tools);
        let guardrails = input::guardrail_context(
            args.kwargs,
            &configs,
            args.metadata,
            args.model,
            &self.discovery.settings,
        )?;
        let served = self.served_names(&configs).await;
        let split = split_mcp_tools(&configs, &served);
        let auth = input::discovery_auth(args.kwargs)?;
        let request = input::discovery_request(args.kwargs, auth, args.model)?;
        let discovered = self
            .discovery
            .discover(&ResponsesMcpDiscoveryInput {
                request,
                tools: configs,
                gateway_tools: split.gateway_tools,
                permission_context: None,
            })
            .await
            .map_err(|error| InterceptionError::discovery(error, P::forbidden))?;
        let tags = input::tag_texts(&discovered.context.request_tags);
        let mut execution = input::execution(args.kwargs, tags, guardrails, self.logging())?;
        self.settings
            .principal(&mut execution.principal)
            .map_err(InterceptionError::caused_by)?;
        Ok(ResponsesMcpDispatchInput {
            request: input::dispatch_request(args),
            call: input::call_params(args),
            kwargs: args.kwargs.clone(),
            tools: input::request_tools(args.tools)?,
            served_names: served.into_iter().collect(),
            discovery: discovery_input(discovered),
            auth: input::streaming_auth(args.kwargs)?,
            execution,
            file_search: FileSearchDispatch::default(),
            skip_mcp_handler: false,
        })
    }

    // the emulated file search's own input: no gateway listing and no mcp branch behind it (L967-L1008)
    pub(super) async fn search_input(
        &self,
        args: &FileSearchArgs<'_>,
    ) -> Result<ResponsesMcpDispatchInput, InterceptionError> {
        let call = &args.call;
        let configs = input::tool_configs(call.tools);
        let served = self.served_names(&configs).await;
        let context = input::context(call.kwargs, &configs, &self.discovery.settings, call.model)?;
        let execution = input::execution(call.kwargs, Vec::new(), BTreeMap::new(), self.logging())?;
        Ok(ResponsesMcpDispatchInput {
            request: input::dispatch_request(call),
            call: input::call_params(call),
            kwargs: call.kwargs.clone(),
            tools: input::request_tools(call.tools)?,
            served_names: served.into_iter().collect(),
            discovery: DispatchDiscovery {
                context,
                tools: Vec::new(),
                tool_server_map: BTreeMap::new(),
            },
            auth: input::streaming_auth(call.kwargs)?,
            execution,
            file_search: FileSearchDispatch {
                has_file_search_tool: true,
                provider: None,
                use_chat_completions_api: args.use_chat_completions_api,
                call: FileSearchCallParams {
                    service_tier: args.service_tier.map(str::to_owned),
                    safety_identifier: args.safety_identifier.map(str::to_owned),
                    text_format: args.text_format.cloned(),
                    allowed_openai_params: args.allowed_openai_params.map(<[String]>::to_vec),
                },
            },
            skip_mcp_handler: true,
        })
    }

    async fn served_names(&self, configs: &[McpToolConfig]) -> BTreeSet<String> {
        let policy = self.policy();
        let served =
            served_mcp_path_names(configs, &self.discovery.registry, &self.toolsets, &policy).await;
        served.names
    }

    // the stream branch's iterator becomes the route's live body over B954's loop (main.py:264-L294)
    pub(super) fn live(
        &self,
        args: &DispatchArgs<'_>,
        streaming: ResponsesMcpStreaming,
        dispatch: &ResponsesMcpDispatchInput,
    ) -> Result<CreateLive, InterceptionError> {
        let context = call_context(dispatch).ok_or_else(|| InterceptionError {
            source: None,
            message: String::from("litellm_metadata must be a mapping to stream a gateway round"),
        })?;
        live::answer(
            streaming.round,
            live::LiveDeps {
                executor: &self.executor,
                context,
                limits: self.limits,
                timeout: self.timeout,
                setup: live::setup(args),
            },
        )
    }
}
