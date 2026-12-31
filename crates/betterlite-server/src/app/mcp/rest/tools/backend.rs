mod tests;
use super::{
    LiveScope, Ports, call,
    catalog::{request, scope},
    direct::{Invocation, execute},
    guard::{Guard, catalog_log},
    logs::callback_data,
    pre_call::filter_headers,
    scoped_catalog,
    tokens::{Database, rows},
};
use crate::api::mcp_rest_tool_execution::ports::ToolCallLogs as _;
use crate::api::{request_intake::IntakeCaller, request_setup::prepare};
use crate::auth::master_database_auth::project;
use crate::proxy_logging::failure_ports::{factory::StateLoggingFactory, runtime::failure_runtime};
use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Uri};
use betterlite_auth::master_database_auth::is_master_record;
use betterlite_core::api::mcp_client_resources::types::{
    GetPromptRequestParams, GetPromptResult, ReadResourceResult,
};
use betterlite_logging::logging_state::updates::update_environment_variables;
use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::faults::list_outcomes::AggregateToolListing;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_sdk::call_setup::function_setup::environment::setup_environment;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::catalog_guard::types::MCPTool;
use betterlite_server_mcp::mcp::ops_auth::ServerAuth;
use betterlite_server_mcp::mcp::ops_execution::call::CallToolRequest as LoggedCall;
use betterlite_server_mcp::mcp::ops_execution::logging::ToolCallLog;
use betterlite_server_mcp::mcp::ops_execution::types::{Call, RequestData};
use betterlite_server_mcp::mcp::ops_execution::virtual_dispatch::VirtualCall;
use betterlite_server_mcp::mcp::ops_gateway::backend::{
    DetailCall, EnrichCall, ExecuteCall, GatewayBackend, ListingCall, ScopedCall, ToolCall,
};
use betterlite_server_mcp::mcp::ops_gateway::context::OperationContext;
use betterlite_server_mcp::mcp::ops_gateway::error::GatewayError as Error;
use betterlite_server_mcp::mcp::ops_gateway::operation::ProgressSink;
use betterlite_server_mcp::mcp::ops_listing::backend::{DiscoveryItems, DiscoveryKind};
use betterlite_server_mcp::mcp::ops_listing::{error::OperationsError, logging::Disabled};
use betterlite_server_mcp::mcp::ops_scoping::denial::Denial;
use betterlite_server_mcp::mcp::upstream_client::{Caller, ClientRequest as Request};
use secrecy::ExposeSecret as _;
use std::{fmt::Display, sync::Arc};
use url::Url;

fn failure<E>(error: E) -> Error
where
    E: Display,
{
    Error::Other {
        error_type: "MCPError".to_owned(),
        message: error.to_string(),
    }
}
fn scope_failure(denied: Denial) -> Error {
    match denied {
        Denial::Forbidden { detail } => {
            serde_json::to_value(detail).map_or_else(failure, |value| Error::Http {
                status: 403,
                detail: value,
            })
        }
        Denial::Probe(error) => failure(error),
    }
}
fn take_auth(call: &mut DetailCall<'_>) -> Option<AuthValue> {
    call.headers.auth.take().map(|value| match value {
        ServerAuth::Headers(map) => AuthValue::Headers(map),
        ServerAuth::Token(token) => AuthValue::Text(token),
    })
}
fn detail<'req>(
    call: DetailCall<'req>,
    token: Option<&'req AuthValue>,
    root: &'req str,
) -> Request<'req> {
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
    ($ports:ident, $variant:ident, $kind:ident, $call:ident, $server:expr, $guardrails:expr, $root:expr, $log:expr, $progress:expr) => {{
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
            root_path: $root,
            scalar_root_path: &$ports.upstream.clients.settings.scalar_root_path,
            guardrail_context: $guardrails,
            request_data: $call.request_data,
            wire_compat: $call.wire_compat,
            start_time: $call.start_time,
        });
        execute($ports, input, $log, $progress).await
    }};
}
type CatalogReply = Result<AggregateToolListing<MCPTool>, Error>;
type ToolReply = Result<ToolCallResult, Error>;
type Progress<'call> = Option<&'call dyn ProgressSink>;
type VirtualReply = Result<Option<CallToolResult>, Error>;
type ResourceReply = Result<ReadResourceResult, Error>;

#[async_trait]
impl GatewayBackend for Ports {
    async fn list_tools(&self, call: ListingCall<'_>, _log: bool) -> CatalogReply {
        let root = &self.upstream.clients.settings.scalar_root_path;
        self.list_at_root(call, root).await
    }
    async fn list_at_root(&self, call: ListingCall<'_>, root: &str) -> CatalogReply {
        let store = rows(self).map_err(failure)?;
        let cipher = &self.mcp.core.registry.parts.cipher;
        let db = store.as_ref().map(|rows| Database { rows, cipher });
        let guard = Guard(Arc::clone(&self.hooks), call.headers.auth);
        let scan = self.scan().await;
        let expanded = call
            .headers
            .raw
            .iter()
            .map(|(key, value)| (key.clone(), value.expose_secret().to_owned()));
        let headers = expanded.collect();
        let logging = catalog_log(self, &guard, &headers, &scan);
        let ops = scoped_catalog(self, db.as_ref(), Some(&logging), root, Disabled);
        let input = request(root, call);
        Box::pin(ops.tools(&input)).await.map_err(|error| {
            if let OperationsError::Scope(denied) = error {
                scope_failure(denied)
            } else {
                failure(error)
            }
        })
    }
    async fn discover(&self, kind: DiscoveryKind, call: ListingCall<'_>) -> DiscoveryItems {
        let root = &self.upstream.clients.settings.scalar_root_path;
        let ops = scoped_catalog(self, None, None, root, Disabled);
        Box::pin(ops.discover(kind, &request(root, call))).await
    }
    async fn call_scope(&self, mut call: ScopedCall<'_>) -> Result<Vec<MCPServer>, Error> {
        call.client_ip = None;
        scope(self, call).await.map_err(failure)
    }
    async fn request_scope(&self, call: ScopedCall<'_>) -> Result<Vec<MCPServer>, Error> {
        LiveScope(self).resolve(&call).await.map_err(failure)
    }
    async fn denial(&self, call: ScopedCall<'_>) -> Error {
        scope_failure(LiveScope(self).denial(&call).await)
    }
    async fn get_prompt(
        &self,
        mut call: DetailCall<'_>,
        params: GetPromptRequestParams,
    ) -> Result<GetPromptResult, Error> {
        discover!(self, get_prompt, call, params)
    }
    async fn read_resource(&self, mut call: DetailCall<'_>, url: Url) -> ResourceReply {
        discover!(self, read_resource, call, url)
    }
    async fn call_tool(&self, call: ToolCall<'_>, progress: Progress<'_>) -> ToolReply {
        let root = &self.upstream.clients.settings.scalar_root_path;
        let runtime = Arc::new(failure_runtime(&self.state).map_err(failure)?);
        let factory = StateLoggingFactory { runtime };
        let data = callback_data(call.request_data);
        let payload = convert(&data).map_err(failure)?;
        let mut state = factory
            .logging_state("call_mcp_tool", &(self.call_id)().to_string(), &payload)
            .map_err(failure)?;
        state.start_time = call.start_time;
        let environment = setup_environment(state.model.clone(), &data);
        update_environment_variables(&mut state, &environment.litellm_params, environment.update)
            .map_err(failure)?;
        state.model_call_details.extend(data);
        let log = self.call_log(state, call.request_data);
        let handle = Some(log.logging());
        invoke!(
            self, Logged, LoggedCall, call, None, None, root, handle, progress
        )
        .map_err(call::tool_failure)
    }
    async fn execute_tool(&self, call: ExecuteCall<'_>, progress: Progress<'_>) -> ToolReply {
        let root = &self.upstream.clients.settings.scalar_root_path;
        let id = call.requested_server_id.as_deref();
        let guard = call.guardrail_context;
        invoke!(self, Direct, Call, call, id, guard, root, None, progress)
            .map_err(call::tool_failure)
    }
    async fn execute_with_log(
        &self,
        call: ExecuteCall<'_>,
        root: &str,
        log: Option<&dyn ToolCallLog>,
    ) -> ToolReply {
        let id = call.requested_server_id.as_deref();
        let guard = call.guardrail_context;
        invoke!(self, Direct, Call, call, id, guard, root, log, None).map_err(Error::from)
    }
    async fn dispatch_virtual(&self, call: VirtualCall<'_>) -> VirtualReply {
        let context = OperationContext {
            user_api_key_auth: call.auth.cloned(),
            raw_headers: call.raw_headers.to_vec(),
            client_ip: call.client_ip.map(str::to_owned),
            mcp_proxy_mode: call.mcp_proxy_mode,
            mcp_auth_header: None,
            mcp_servers: None,
            mcp_server_auth_headers: None,
            oauth2_headers: None,
            wire_compat: WireCompat::Legacy,
            protocol_version: None,
            diagnostics: None,
        };
        let action = call::Action::Forward(call);
        Box::pin(call::dispatch(self, context, action))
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
        filter_headers(self, &mut caller.headers).await;
        let body = serde_json::to_vec(&call.body).map_err(failure)?;
        let result =
            prepare(&self.state, &caller, &body).map_err(|error| failure(error.message))?;
        Ok(callback_data(&result.data))
    }
}

// GatewayOperations owns its generic backend, while the routes keep one set of indices and hooks.
macro_rules! borrowed_backend {
    ($($method:ident($($name:ident: $arg:ty),*) -> $reply:ty;)+) => {
        #[async_trait]
        impl GatewayBackend for &Ports {
            $(async fn $method(&self, $($name: $arg),*) -> $reply {
                <Ports as GatewayBackend>::$method(*self, $($name),*).await
            })+
        }
    };
}

borrowed_backend! {
    list_tools(call: ListingCall<'_>, log: bool) -> CatalogReply;
    list_at_root(call: ListingCall<'_>, root: &str) -> CatalogReply;
    discover(kind: DiscoveryKind, call: ListingCall<'_>) -> DiscoveryItems;
    call_scope(call: ScopedCall<'_>) -> Result<Vec<MCPServer>, Error>;
    request_scope(call: ScopedCall<'_>) -> Result<Vec<MCPServer>, Error>;
    denial(call: ScopedCall<'_>) -> Error;
    get_prompt(call: DetailCall<'_>, params: GetPromptRequestParams) -> Result<GetPromptResult, Error>;
    read_resource(call: DetailCall<'_>, url: Url) -> ResourceReply;
    call_tool(call: ToolCall<'_>, progress: Progress<'_>) -> ToolReply;
    execute_tool(call: ExecuteCall<'_>, progress: Progress<'_>) -> ToolReply;
    execute_with_log(call: ExecuteCall<'_>, root: &str, log: Option<&dyn ToolCallLog>) -> ToolReply;
    dispatch_virtual(call: VirtualCall<'_>) -> VirtualReply;
    enrich_logging(call: EnrichCall<'_>) -> Result<RequestData, Error>;
}
