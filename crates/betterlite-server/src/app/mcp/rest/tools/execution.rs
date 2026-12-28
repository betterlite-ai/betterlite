use super::{Ports, tokens::rows};
use async_trait::async_trait;
use betterlite_mcp::client::tools::progress::ProgressHost;
use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_mcp::openapi_tools::output::OpenApiToolOutput;
use betterlite_mcp::openapi_tools::request_headers::OpenApiCallContext;
use betterlite_mcp::openapi_tools::tool::OpenApiToolError;
use betterlite_mcp::outbound_credentials::collaborators::OAuthTokenStore as _;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::tool_registry::handler::ToolHandlerError;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use betterlite_mcp::wire_compat::tool_outcome::{JsonResult, TextResult, ToolOutcome, WireCompat};
use betterlite_server_mcp::mcp::catalog_guard::headers::HeaderSanitizeContext;
use betterlite_server_mcp::mcp::managed_openapi::ManagedOpenApiError;
use betterlite_server_mcp::mcp::ops_auth::byok::{ByokChecks, DatabaseRead};
use betterlite_server_mcp::mcp::ops_execution::local::{LocalCall, LocalToolError, LocalTools};
use betterlite_server_mcp::mcp::ops_execution::managed::{ManagedCall, ManagedError, ManagedTools};
use betterlite_server_mcp::mcp::tool_call::ToolCall;
use betterlite_server_mcp::mcp::tool_call::ToolCalls;
use betterlite_server_mcp::mcp::tool_call::credentials::OAuthRead;
use betterlite_server_mcp::mcp::tool_call::error::{CallError, DispatchError};
use betterlite_server_mcp::mcp::tool_call::resolve::Lookup;
use secrecy::ExposeSecret as _;
use std::{collections::BTreeMap, convert::Infallible, sync::Arc};
#[async_trait]
impl LocalTools for &Ports {
    fn exposes(&self, name: &str) -> bool {
        self.mcp.core.registry.tools.get_tool(name).is_some()
    }
    async fn call(&self, request: LocalCall<'_>) -> Result<ToolOutcome, LocalToolError> {
        let tools = &self.mcp.core.registry.tools;
        let tool = tools
            .get_tool(request.name)
            .ok_or_else(|| LocalToolError::NotFound(request.name.to_owned()))?;
        let arguments = serde_json::to_value(request.arguments)
            .and_then(serde_json::from_value)
            .map_err(|error| LocalToolError::Failed(error.to_string()))?;
        let context = OpenApiCallContext {
            auth_header: request
                .context
                .mcp_auth_header
                .map(|value| value.expose_secret().to_owned()),
            extra_headers: BTreeMap::new(),
            resolved_auth_headers: BTreeMap::new(),
        };
        match tool.handler.call(&arguments, &context).await {
            Ok(OpenApiToolOutput::Text(text)) => Ok(ToolOutcome::Text(TextResult { text })),
            Ok(OpenApiToolOutput::Json {
                value,
                original_text,
            }) => Ok(ToolOutcome::Json(JsonResult {
                value,
                original_text,
            })),
            Err(ToolHandlerError::OpenApi(OpenApiToolError::UpstreamAuth {
                status,
                www_authenticate,
                server,
            })) => Err(LocalToolError::UpstreamAuth(UpstreamAuthError {
                status_code: status,
                www_authenticate,
                server_name: server,
            })),
            Err(error) => Err(LocalToolError::Failed(error.to_string())),
        }
    }
}
impl ProgressHost for Ports {
    type Error = Infallible;
    async fn report(&self, progress: f64, total: Option<f64>) -> Result<(), Infallible> {
        tracing::debug!(progress, ?total, "MCP tool progress");
        Ok(())
    }
}

fn oauth_reader(ports: &Ports) -> Box<OAuthRead> {
    let cache = Arc::clone(&ports.mcp.tokens.caches.oauth);
    Box::new(move |server, user| {
        let store = Arc::clone(&cache);
        Box::pin(async move {
            let token = store.fetch(user, &server.fields.server_id).await;
            let read = token.inspect_err(|error| tracing::warn!(%error, "MCP OAuth unavailable"));
            Ok(read.ok().flatten().map(|value| value.access_token))
        })
    })
}

fn tool_request<'call>(
    ports: &Ports,
    call: ManagedCall<'call>,
    headers: &'call HeaderSanitizeContext<'call>,
) -> ToolCall<'call, Ports> {
    let core = &ports.mcp.core;
    let hooks = Arc::clone(&ports.hooks);
    ToolCall {
        server_name: call.server_name,
        name: call.name,
        arguments: call.arguments.clone(),
        auth: call.context.auth,
        mcp_auth_header: call.context.mcp_auth_header,
        server_auth_headers: call.context.server_auth_headers,
        oauth2_headers: call.context.oauth2_headers,
        raw_headers: call.context.raw_headers,
        hooks: Some(hooks),
        logging: None,
        guardrail_context: call.guardrail_context,
        header_context: headers,
        client_ip: call.context.client_ip,
        root_path: call.context.root_path,
        progress: None,
        cancelled: core.health_sources.cancel.child_token(),
        wire_compat: WireCompat::Legacy,
    }
}
#[async_trait]
impl ManagedTools for &Ports {
    async fn call(&self, request: ManagedCall<'_>) -> Result<ToolCallResult, ManagedError> {
        let ports = *self;
        let core = &ports.mcp.core;
        let registry = &core.registry;
        let (servers, owners) = ports.routing().await;
        let store = rows(ports).map_err(|error| ManagedError::Failed(error.to_string()))?;
        let db = store.as_ref().map(|rows| DatabaseRead {
            rows,
            cipher: &registry.parts.cipher,
        });
        let oauth = oauth_reader(ports);
        let manager = ToolCalls {
            lookup: Lookup {
                registry: &servers,
                owners: &owners,
                policy: &registry.prefixes,
                stdio: &core.payload.stdio,
            },
            clients: &ports.upstream.clients,
            byok: byok(ports, db.as_ref(), request.context.root_path),
            oauth: oauth.as_ref(),
            limits: &ports.limits,
            registry: &registry.tools,
            runtime: Arc::clone(&ports.upstream.runtime),
            instructions: &ports.upstream.listing.instructions,
            tasks: registry.parts.tasks.clone(),
        };
        let headers = HeaderSanitizeContext::from(ports);
        let call = tool_request(ports, request, &headers);
        Box::pin(manager.call_tool(call, ports, &mut McpContext::default()))
            .await
            .map_err(managed_error)
    }
}

impl<'call> From<&'call Ports> for HeaderSanitizeContext<'call> {
    fn from(ports: &'call Ports) -> Self {
        let scan = &ports.scan;
        Self {
            upstream_credential_names: &scan.upstream_credential_names,
            identity_header_names: &scan.identity_header_names,
            custom_key_header_name: scan.custom_key_header_name.as_deref(),
            client_side_auth_header_name: &scan.client_side_auth_header_name,
        }
    }
}

pub(super) fn byok<'call, Store>(
    ports: &'call Ports,
    database: Option<&'call Store>,
    root_path: &'call str,
) -> ByokChecks<'call, Store> {
    let core = &ports.mcp.core;
    ByokChecks {
        database,
        cache: &core.registry.byok_credentials,
        proxy_base_url: core.settings.proxy_base_url.as_deref().unwrap_or_default(),
        root_path,
    }
}

fn managed_error(error: DispatchError<RestAccessError>) -> ManagedError {
    match error {
        DispatchError::Call(
            CallError::UpstreamAuth {
                status,
                www_authenticate,
                server,
            }
            | CallError::OpenApi(ManagedOpenApiError::UpstreamAuth {
                status,
                www_authenticate,
                server,
            }),
        ) => ManagedError::UpstreamAuth(UpstreamAuthError {
            status_code: status,
            www_authenticate,
            server_name: server,
        }),
        DispatchError::Call(failure) => ManagedError::Failed(failure.to_string()),
        DispatchError::Precheck(failure) => ManagedError::Failed(failure.to_string()),
    }
}
