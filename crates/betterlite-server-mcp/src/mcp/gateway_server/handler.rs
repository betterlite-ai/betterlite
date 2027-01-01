mod context;
mod dispatch;
mod params;
mod progress;
mod results;
mod tests;

use std::future::{Future, ready};

use betterlite_logging::otel::plumbing::context::context_slots::RequestTraceContext;
use betterlite_logging::otel::proxy_runtime::slot::enter_message_slot;
use opentelemetry::{Context, context::FutureExt as _};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, DiscoverResult, ErrorCode, ErrorData,
    GetPromptRequestParams, GetPromptResponse, InitializeRequestParams, InitializeResult,
    ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult, ListToolsResult,
    PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse, ServerConfig,
};
use rmcp::service::{MaybeSendFuture, RequestContext};
use rmcp::{RoleServer, ServerHandler};

use self::context::{operation_context, session_version};
use self::dispatch::{Listing, Request, execute, list_with, request_with};
use self::results::{
    discover_result, gateway_error, get_prompt, list_prompts, list_resource_templates,
    list_resources, list_tools, read_resource, tool_call,
};
use super::init_options::{information, initialize_result};
use super::{GatewayServer, OperationsPort, convert, invalid_request_params};
use crate::mcp::message_tracing::{MessageTrace, MessageTraceScope, meta_carrier};
use crate::mcp::ops_gateway::error::{GatewayError, http_detail_message};
use crate::mcp::ops_gateway::operation::{CallToolParams, GatewayOperation};

// Only tools/list and tools/call consume the message's trace.
async fn traced<F>(context: &RequestContext<RoleServer>, operation: F) -> F::Output
where
    F: Future,
{
    let message = context.extensions.get::<MessageTrace>();
    let carrier = meta_carrier(Some(&context.meta.0));
    if message.is_none() && carrier.is_none() {
        return operation.await;
    }
    let live = message
        .and_then(|snapshot| snapshot.context.clone())
        .unwrap_or_else(Context::current);
    let mut trace = RequestTraceContext::default();
    let scope = MessageTraceScope::enter(&mut trace, carrier, message);
    enter_message_slot(scope.as_ref().clone(), live, operation).await
}

impl<Operations> ServerHandler for GatewayServer<Operations>
where
    Operations: OperationsPort,
{
    fn get_info(&self) -> ServerConfig {
        information(&self.overrides)
    }

    fn initialize(
        &self,
        mut request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<InitializeResult, ErrorData>> + MaybeSendFuture + '_ {
        // rmcp moves params._meta into the request extensions; the policy validates it as part of params
        request.meta = Some(context.meta.clone());
        let outcome = initialize_result(&self.policy, &request, &self.overrides);
        // the SDK's session speaks the negotiated revision from here on, whatever the client asked for
        if let Ok(result) = &outcome {
            let mut peer_info = request;
            peer_info.protocol_version = result.protocol_version.clone();
            context.peer.set_peer_info(peer_info);
        }
        ready(outcome)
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
            .with_context(Context::current_with_value(context))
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
        let input = operation_context(&self.auth, &self.context, &version);
        let listing = execute(self, &context, GatewayOperation::ListTools, &input);
        match traced(&context, listing).await {
            Ok(result) => list_tools(result),
            Err(error @ GatewayError::Mcp { .. }) => Err(gateway_error(&error)),
            Err(GatewayError::Http { detail, .. }) => Err(ErrorData::new(
                ErrorCode::INVALID_REQUEST,
                http_detail_message(&detail),
                None,
            )),
            Err(
                error @ (GatewayError::Execution(_)
                | GatewayError::UpstreamAuth(_)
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
        let operation_context = operation_context(&self.auth, &self.context, &version);
        let operation = GatewayOperation::CallTool(CallToolParams {
            name: request.name.to_string(),
            arguments: convert(&request.arguments).map_err(|_error| invalid_request_params())?,
        });
        let call = execute(self, &context, operation, &operation_context);
        let result = traced(&context, call)
            .await
            .map_err(|error| gateway_error(&error))?;
        tool_call(result)
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        list_with(self, &context, Listing::Prompts, list_prompts).await
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        get_prompt(request_with(self, &context, &Request::Prompt(&request)).await?)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        list_with(self, &context, Listing::Resources, list_resources).await
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        list_with(self, &context, Listing::Templates, list_resource_templates).await
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        read_resource(request_with(self, &context, &Request::Resource(&request)).await?)
    }
}
