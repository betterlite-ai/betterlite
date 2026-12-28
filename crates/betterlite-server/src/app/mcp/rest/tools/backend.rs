mod tests;
use super::catalog::{catalog, denial, request, scope};
use super::direct::{Invocation, execute};
use super::logs::callback_data;
use super::tokens::{database, rows};
use super::{Ports, call, guard::Guard};
use crate::api::{request_intake::IntakeCaller, request_setup::prepare};
use crate::auth::master_database_auth::project;
use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Uri};
use betterlite_auth::master_database_auth::is_master_record;
use betterlite_core::api::mcp_client_resources::types::{
    GetPromptRequestParams, GetPromptResult, ReadResourceResult,
};
use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::faults::list_outcomes::AggregateToolListing;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_server_mcp::mcp::catalog_guard::types::MCPTool;
use betterlite_server_mcp::mcp::ops_auth::ServerAuth;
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
use betterlite_server_mcp::mcp::upstream_client::{Caller, ClientRequest as Request};
use secrecy::ExposeSecret as _;
use std::{fmt::Display, sync::Arc};
use url::Url;

fn failure<E: Display>(error: E) -> Error {
    Error::Other {
        error_type: "MCPError".to_owned(),
        message: error.to_string(),
    }
}
fn take_auth(call: &mut DetailCall<'_>) -> Option<AuthValue> {
    call.headers.auth.take().map(|value| match value {
        ServerAuth::Headers(map) => AuthValue::Headers(map),
        ServerAuth::Token(token) => AuthValue::Text(token),
    })
}
fn detail<'a>(call: DetailCall<'a>, token: Option<&'a AuthValue>, root: &'a str) -> Request<'a> {
    Request {
        server: call.server,
        mcp_auth_header: token,
        extra_headers: call.headers.extra.unwrap_or_default(),
        stdio_env: None,
        subject_token: None,
        caller: Caller {
            auth: call.auth,
            raw_headers: call.raw_headers,
            client_ip: call.client_ip,
            root_path: root,
        },
        protocol_override: None,
    }
}
macro_rules! discover {
    ($ports:ident, $method:ident, $call:ident, $input:ident) => {{
        let token = take_auth(&mut $call);
        let root = &$ports.upstream.clients.settings.scalar_root_path;
        let request = detail($call, token.as_ref(), root);
        $ports
            .discovery
            .$method(request, &mut McpContext::default(), $input)
            .await
            .map_err(failure)
    }};
}
// Both gateway entry points forward the same credentials, but only a logged call can omit arguments.
macro_rules! invoke {
    ($ports:ident, $variant:ident, $kind:ident, $call:ident, $server:expr, $guardrails:expr) => {{
        let input = Invocation::$variant($kind {
            name: $call.name,
            arguments: $call.arguments,
            allowed_servers: $call.allowed_servers,
            requested_server_id: $server,
            auth: $call.credentials.auth,
            mcp_auth_header: $call.credentials.mcp_auth_header.cloned(),
            server_auth_headers: $call.credentials.server_auth_headers,
            oauth2_headers: $call.credentials.oauth2_headers,
            raw_headers: $call.credentials.raw_headers,
            client_ip: $call.credentials.client_ip,
            root_path: &$ports.upstream.clients.settings.scalar_root_path,
            scalar_root_path: &$ports.upstream.clients.settings.scalar_root_path,
            guardrail_context: $guardrails,
            request_data: $call.request_data,
            wire_compat: $call.wire_compat,
            start_time: $call.start_time,
        });
        execute($ports, input).await.map_err(failure)
    }};
}
#[async_trait]
impl GatewayBackend for Ports {
    async fn list_tools(
        &self,
        call: ListingCall<'_>,
        _log: bool,
    ) -> Result<AggregateToolListing<MCPTool>, Error> {
        let store = rows(self).map_err(failure)?;
        let db = database(self, store.as_ref());
        let guard = Guard(Arc::clone(&self.hooks), call.headers.auth);
        let scan = self.scan().await;
        let raw = call.headers.raw.iter();
        let headers = raw
            .map(|(key, value)| (key.clone(), value.expose_secret().to_owned()))
            .collect();
        let logging = self.catalog_log(&guard, &headers, &scan);
        let ops = catalog(self, db.as_ref(), Some(&logging));
        let input = request(self, call);
        Box::pin(ops.tools(&input)).await.map_err(failure)
    }
    async fn discover(&self, kind: DiscoveryKind, call: ListingCall<'_>) -> DiscoveryItems {
        let ops = catalog(self, None, None);
        Box::pin(ops.discover(kind, &request(self, call))).await
    }
    async fn call_scope(&self, mut call: ScopedCall<'_>) -> Result<Vec<MCPServer>, Error> {
        call.client_ip = None;
        scope(self, call).await.map_err(failure)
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
        mut call: DetailCall<'_>,
        params: GetPromptRequestParams,
    ) -> Result<GetPromptResult, Error> {
        discover!(self, get_prompt, call, params)
    }
    async fn read_resource(
        &self,
        mut call: DetailCall<'_>,
        url: Url,
    ) -> Result<ReadResourceResult, Error> {
        discover!(self, read_resource, call, url)
    }
    async fn call_tool(
        &self,
        call: ToolCall<'_>,
        _progress: Option<&dyn ProgressSink>,
    ) -> Result<ToolCallResult, Error> {
        invoke!(self, Logged, CallToolRequest, call, None, None)
    }
    async fn execute_tool(
        &self,
        call: ExecuteCall<'_>,
        _progress: Option<&dyn ProgressSink>,
    ) -> Result<ToolCallResult, Error> {
        let server = call.requested_server_id.as_deref();
        invoke!(self, Direct, Call, call, server, call.guardrail_context)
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
            mcp_auth_header: None,
            mcp_servers: None,
            mcp_server_auth_headers: None,
            oauth2_headers: None,
            wire_compat: WireCompat::Legacy,
            protocol_version: None,
            diagnostics: None,
        };
        call::dispatch(self, context, call::Action::Forward(request))
            .await
            .map_err(failure)
    }
    async fn enrich_logging(&self, call: EnrichCall<'_>) -> Result<RequestData, Error> {
        let mut caller = IntakeCaller {
            server: Some(Arc::clone(&self.state)),
            auth: Some(project(call.auth, None, is_master_record(call.auth))),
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
        self.filter_headers(&mut caller.headers).await;
        let body = serde_json::to_vec(&call.body).map_err(failure)?;
        let result =
            prepare(&self.state, &caller, &body).map_err(|error| failure(error.message))?;
        Ok(callback_data(&result.data))
    }
}
