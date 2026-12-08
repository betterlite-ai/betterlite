mod context;
mod params;
mod progress;
mod results;
mod tests;

use betterlite_logging::otel::plumbing::context::context_slots::RequestTraceContext;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, DiscoverResult, ErrorCode, ErrorData,
    GetPromptRequestParams, GetPromptResponse, InitializeRequestParams, InitializeResult,
    ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult, ListToolsResult,
    PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler};

use self::context::{ensure_not_proxy, operation_context, session_version};
use self::params::{prompt_params, resource_url};
use self::progress::host_progress;
use self::results::{
    discover_result, gateway_error, get_prompt, list_prompts, list_resource_templates,
    list_resources, list_tools, read_resource, tool_call,
};
use super::init_options::{information, initialize_result};
use super::{GatewayServer, OperationsPort, convert, invalid_request_params};
use crate::mcp::message_tracing::{MessageTrace, MessageTraceScope, meta_carrier};
use crate::mcp::ops_gateway::error::{GatewayError, http_detail_message};
use crate::mcp::ops_gateway::operation::{CallToolParams, GatewayOperation};

impl<Operations> ServerHandler for GatewayServer<Operations>
where
    Operations: OperationsPort,
{
    fn get_info(&self) -> ServerConfig {
        information(&self.overrides)
    }

    async fn initialize(
        &self,
        mut request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, ErrorData> {
        // rmcp moves params._meta into the request extensions; the policy validates it as part of params
        request.meta = Some(context.meta.clone());
        let result = initialize_result(&self.policy, &request, &self.overrides)?;
        // the SDK's session speaks the negotiated revision from here on, whatever the client asked for
        let mut peer_info = request;
        peer_info.protocol_version = result.protocol_version.clone();
        context.peer.set_peer_info(peer_info);
        Ok(result)
    }

    // server/discover: never rejected in proxy mode, and the one method without a progress callback
    async fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, ErrorData> {
        let version = session_version(&self.policy, &context)?;
        let operation_context = operation_context(&self.auth, &self.context, &version);
        let result = self
            .operations
            .execute(GatewayOperation::Discover, &operation_context, None)
            .await
            .map_err(|error| gateway_error(&error))?;
        discover_result(result)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let version = session_version(&self.policy, &context)?;
        // tools/list and tools/call are the only methods that read the envelope's trace
        let mut trace = RequestTraceContext::default();
        let _scope = MessageTraceScope::enter(
            &mut trace,
            meta_carrier(Some(&context.meta.0)),
            context.extensions.get::<MessageTrace>(),
        );
        let operation_context = operation_context(&self.auth, &self.context, &version);
        let progress = host_progress(&context);
        match self
            .operations
            .execute(GatewayOperation::ListTools, &operation_context, progress)
            .await
        {
            Ok(result) => list_tools(result),
            Err(error @ GatewayError::Mcp { .. }) => Err(gateway_error(&error)),
            Err(GatewayError::Http { detail, .. }) => Err(ErrorData::new(
                ErrorCode::INVALID_REQUEST,
                http_detail_message(&detail),
                None,
            )),
            Err(
                error @ (GatewayError::UpstreamAuth { .. }
                | GatewayError::Guardrail(_)
                | GatewayError::Other { .. }),
            ) => {
                tracing::error!("Error in list_tools endpoint: {error}");
                Ok(ListToolsResult::with_all_items(Vec::new()))
            }
        }
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let version = session_version(&self.policy, &context)?;
        let mut trace = RequestTraceContext::default();
        let _scope = MessageTraceScope::enter(
            &mut trace,
            meta_carrier(Some(&context.meta.0)),
            context.extensions.get::<MessageTrace>(),
        );
        let operation_context = operation_context(&self.auth, &self.context, &version);
        let operation = GatewayOperation::CallTool(CallToolParams {
            name: request.name.to_string(),
            arguments: convert(&request.arguments).map_err(|_error| invalid_request_params())?,
        });
        let progress = host_progress(&context);
        let result = self
            .operations
            .execute(operation, &operation_context, progress)
            .await
            .map_err(|error| gateway_error(&error))?;
        tool_call(result)
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        let version = session_version(&self.policy, &context)?;
        ensure_not_proxy(self.context.proxy_mode)?;
        let operation_context = operation_context(&self.auth, &self.context, &version);
        let progress = host_progress(&context);
        match self
            .operations
            .execute(GatewayOperation::ListPrompts, &operation_context, progress)
            .await
        {
            Ok(result) => list_prompts(result),
            Err(error) => {
                tracing::error!("Error in list_prompts endpoint: {error}");
                Ok(ListPromptsResult::default())
            }
        }
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        let version = session_version(&self.policy, &context)?;
        ensure_not_proxy(self.context.proxy_mode)?;
        let operation_context = operation_context(&self.auth, &self.context, &version);
        let operation = GatewayOperation::GetPrompt(prompt_params(&request)?);
        let progress = host_progress(&context);
        let result = self
            .operations
            .execute(operation, &operation_context, progress)
            .await
            .map_err(|error| gateway_error(&error))?;
        get_prompt(result)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let version = session_version(&self.policy, &context)?;
        ensure_not_proxy(self.context.proxy_mode)?;
        let operation_context = operation_context(&self.auth, &self.context, &version);
        let progress = host_progress(&context);
        match self
            .operations
            .execute(
                GatewayOperation::ListResources,
                &operation_context,
                progress,
            )
            .await
        {
            Ok(result) => list_resources(result),
            Err(error) => {
                tracing::error!("Error in list_resources endpoint: {error}");
                Ok(ListResourcesResult::default())
            }
        }
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        let version = session_version(&self.policy, &context)?;
        ensure_not_proxy(self.context.proxy_mode)?;
        let operation_context = operation_context(&self.auth, &self.context, &version);
        let progress = host_progress(&context);
        match self
            .operations
            .execute(
                GatewayOperation::ListResourceTemplates,
                &operation_context,
                progress,
            )
            .await
        {
            Ok(result) => list_resource_templates(result),
            Err(error) => {
                tracing::error!("Error in list_resource_templates endpoint: {error}");
                Ok(ListResourceTemplatesResult::default())
            }
        }
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let version = session_version(&self.policy, &context)?;
        ensure_not_proxy(self.context.proxy_mode)?;
        let operation_context = operation_context(&self.auth, &self.context, &version);
        let progress = host_progress(&context);
        let result = self
            .operations
            .execute(
                GatewayOperation::ReadResource(resource_url(&request.uri)?),
                &operation_context,
                progress,
            )
            .await
            .map_err(|error| gateway_error(&error))?;
        read_resource(result)
    }
}
