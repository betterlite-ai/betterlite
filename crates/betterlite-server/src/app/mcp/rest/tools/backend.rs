use super::Ports;
use super::call;
use super::catalog::{catalog, denial, request, scope};
use super::direct::{Invocation, execute};
use super::subjects::identity;
use super::tokens::rows;
use crate::api::{request_intake::IntakeCaller, request_setup::prepare};
use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Uri};
use betterlite_core::api::mcp_client_resources::types::{
    GetPromptRequestParams, GetPromptResult, ReadResourceResult,
};
use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::faults::list_outcomes::AggregateToolListing;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::catalog_guard::types::MCPTool;
use betterlite_server_mcp::mcp::ops_auth::ServerAuth;
use betterlite_server_mcp::mcp::ops_auth::byok::DatabaseRead;
use betterlite_server_mcp::mcp::ops_execution::call::CallToolRequest;
use betterlite_server_mcp::mcp::ops_execution::types::{Call, RequestData};
use betterlite_server_mcp::mcp::ops_execution::virtual_dispatch::VirtualCall;
use betterlite_server_mcp::mcp::ops_gateway::backend::{
    DetailCall, EnrichCall, ExecuteCall, GatewayBackend, ListingCall, ScopedCall, ToolCall,
};
use betterlite_server_mcp::mcp::ops_gateway::context::OperationContext;
use betterlite_server_mcp::mcp::ops_gateway::error::GatewayError as Error;
use betterlite_server_mcp::mcp::ops_gateway::operation::ProgressSink;
use betterlite_server_mcp::mcp::ops_listing::backend::{DiscoveryItems, DiscoveryKind};
use betterlite_server_mcp::mcp::ops_scoping::denial::Denial;
use betterlite_server_mcp::mcp::upstream_client::{Caller, ClientRequest};
use secrecy::ExposeSecret as _;
use std::{fmt::Display, sync::Arc};
use url::Url;

fn failure<E: Display>(error: E) -> Error {
    Error::Other {
        error_type: "MCPError".to_owned(),
        message: error.to_string(),
    }
}
fn auth(call: &DetailCall<'_>) -> Option<AuthValue> {
    call.headers.auth.as_ref().map(|value| match value {
        ServerAuth::Headers(map) => AuthValue::Headers(map.clone()),
        ServerAuth::Token(token) => AuthValue::Text(token.clone()),
    })
}
fn detail<'a>(call: DetailCall<'a>, token: &'a Option<AuthValue>) -> ClientRequest<'a> {
    ClientRequest {
        server: call.server,
        mcp_auth_header: token.as_ref(),
        extra_headers: call.headers.extra.unwrap_or_default(),
        stdio_env: None,
        subject_token: None,
        caller: Caller {
            auth: call.auth,
            raw_headers: call.raw_headers,
            client_ip: call.client_ip,
            root_path: "",
        },
        protocol_override: None,
    }
}
#[async_trait]
impl GatewayBackend for Ports {
    async fn list_tools(
        &self,
        call: ListingCall<'_>,
        _log: bool,
    ) -> Result<AggregateToolListing<MCPTool>, Error> {
        let store = rows(self).map_err(failure)?;
        let db = store.as_ref().map(|rows| DatabaseRead {
            rows,
            cipher: &self.mcp.core.registry.parts.cipher,
        });
        let ops = catalog(self, db.as_ref());
        Box::pin(ops.tools(&request(call))).await.map_err(failure)
    }
    async fn discover(&self, kind: DiscoveryKind, call: ListingCall<'_>) -> DiscoveryItems {
        let ops = catalog(self, None);
        Box::pin(ops.discover(kind, &request(call))).await
    }
    async fn call_scope(&self, call: ScopedCall<'_>) -> Result<Vec<MCPServer>, Error> {
        let input = ScopedCall {
            client_ip: None,
            ..call
        };
        scope(self, input).await.map_err(failure)
    }
    async fn request_scope(&self, call: ScopedCall<'_>) -> Result<Vec<MCPServer>, Error> {
        scope(self, call).await.map_err(failure)
    }
    async fn denial(&self, call: ScopedCall<'_>) -> Error {
        let denied = denial(self, call).await;
        match denied {
            Denial::Forbidden { detail } => Error::Http {
                status: 403,
                detail: serde_json::json!({"error":detail.error}),
            },
            Denial::Probe(error) => failure(error),
        }
    }
    async fn get_prompt(
        &self,
        call: DetailCall<'_>,
        params: GetPromptRequestParams,
    ) -> Result<GetPromptResult, Error> {
        let token = auth(&call);
        self.discovery
            .get_prompt(detail(call, &token), &mut McpContext::default(), params)
            .await
            .map_err(failure)
    }
    async fn read_resource(
        &self,
        call: DetailCall<'_>,
        url: Url,
    ) -> Result<ReadResourceResult, Error> {
        let token = auth(&call);
        self.discovery
            .read_resource(detail(call, &token), &mut McpContext::default(), url)
            .await
            .map_err(failure)
    }
    async fn call_tool(
        &self,
        call: ToolCall<'_>,
        _progress: Option<&dyn ProgressSink>,
    ) -> Result<ToolCallResult, Error> {
        let c = call.credentials;
        let input = CallToolRequest {
            name: call.name,
            arguments: call.arguments,
            allowed_servers: call.allowed_servers,
            requested_server_id: None,
            auth: c.auth,
            mcp_auth_header: c.mcp_auth_header.cloned(),
            server_auth_headers: c.server_auth_headers,
            oauth2_headers: c.oauth2_headers,
            raw_headers: c.raw_headers,
            client_ip: c.client_ip,
            root_path: "",
            scalar_root_path: "",
            guardrail_context: None,
            request_data: call.request_data,
            wire_compat: call.wire_compat,
            start_time: call.start_time,
        };
        execute(self, Invocation::Logged(input))
            .await
            .map_err(failure)
    }
    async fn execute_tool(
        &self,
        input: ExecuteCall<'_>,
        _progress: Option<&dyn ProgressSink>,
    ) -> Result<ToolCallResult, Error> {
        let c = input.credentials;
        let call = Call {
            name: input.name,
            arguments: input.arguments,
            allowed_servers: input.allowed_servers,
            requested_server_id: input.requested_server_id.as_deref(),
            auth: c.auth,
            mcp_auth_header: c.mcp_auth_header.cloned(),
            server_auth_headers: c.server_auth_headers,
            oauth2_headers: c.oauth2_headers,
            raw_headers: c.raw_headers,
            client_ip: c.client_ip,
            root_path: "",
            scalar_root_path: "",
            guardrail_context: input.guardrail_context,
            request_data: input.request_data,
            wire_compat: input.wire_compat,
            start_time: input.start_time,
        };

        execute(self, Invocation::Direct(call))
            .await
            .map_err(failure)
    }
    async fn dispatch_virtual(
        &self,
        request: VirtualCall<'_>,
    ) -> Result<Option<CallToolResult>, Error> {
        let context = OperationContext {
            user_api_key_auth: request.auth.cloned(),
            raw_headers: request.raw_headers.to_vec(),
            client_ip: request.client_ip.map(str::to_owned),
            mcp_proxy_mode: request.mcp_proxy_mode,
            ..OperationContext::default()
        };
        call::dispatch(self, context, call::Action::Forward(request))
            .await
            .map_err(failure)
    }
    async fn enrich_logging(&self, call: EnrichCall<'_>) -> Result<RequestData, Error> {
        let mut caller = IntakeCaller {
            server: Some(Arc::clone(&self.state)),
            auth: Some(identity(call.auth)),
            uri: Uri::from_static("/mcp-rest/tools/call"),
            headers: HeaderMap::new(),
            host: None,
            client_host: call.client_ip.map(str::to_owned),
            event_recorder: None,
            tasks: None,
        };
        for (name, value) in call.raw_headers {
            caller.headers.append(
                HeaderName::try_from(name.as_str()).map_err(failure)?,
                HeaderValue::try_from(value.expose_secret()).map_err(failure)?,
            );
        }
        let body = serde_json::to_vec(&call.body).map_err(failure)?;
        let result =
            prepare(&self.state, &caller, &body).map_err(|error| failure(error.message))?;
        Ok(result.data)
    }
}
