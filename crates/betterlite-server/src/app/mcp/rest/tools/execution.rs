use super::direct::routing;
use super::tokens::{Database, reveal, rows};
use super::{Ports, ScanSettings, guard::CallHooks};
use async_trait::async_trait;
use betterlite_core::api::messages_compaction::convert::prompt_json;
use betterlite_mcp::client::tools::progress::ProgressHost;
use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_mcp::openapi_tools::output::OpenApiToolOutput;
use betterlite_mcp::openapi_tools::request_headers::OpenApiCallContext;
use betterlite_mcp::openapi_tools::tool::OpenApiToolError;
use betterlite_mcp::outbound_credentials::adapter::errors::raise_public;
use betterlite_mcp::outbound_credentials::collaborators::OAuthTokenStore as _;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::tool_registry::handler::ToolHandlerError;
use betterlite_mcp::wire_compat::errors::{HttpException, UpstreamAuthError};
use betterlite_mcp::wire_compat::tool_outcome::{JsonResult, TextResult, ToolOutcome, WireCompat};
use betterlite_server_mcp::mcp::catalog_guard::headers::HeaderSanitizeContext;
use betterlite_server_mcp::mcp::managed_openapi::ManagedOpenApiError;
use betterlite_server_mcp::mcp::ops_auth::byok::ByokChecks;
use betterlite_server_mcp::mcp::ops_execution::error::ExecutionError;
use betterlite_server_mcp::mcp::ops_execution::local::{LocalCall, LocalToolError, LocalTools};
use betterlite_server_mcp::mcp::ops_execution::managed::{ManagedCall, ManagedError, ManagedTools};
use betterlite_server_mcp::mcp::ops_gateway::operation::ProgressSink;
use betterlite_server_mcp::mcp::tool_call::credentials::{
    OAuthRead, OpenApiAuthInput, resolve_openapi_upstream_auth,
};
use betterlite_server_mcp::mcp::tool_call::error::{CallError, DispatchError};
use betterlite_server_mcp::mcp::tool_call::resolve::Lookup;
use betterlite_server_mcp::mcp::tool_call::{ToolCall, ToolCalls};
use betterlite_server_mcp::mcp::tool_precheck::error::PreCheckError;
use betterlite_server_mcp::mcp::transport_checks::McpHttpError;
use betterlite_server_mcp::mcp::upstream_auth::{
    AuthError,
    openapi::{ServerAuth, resolve_openapi_tool_auth},
};
use betterlite_server_mcp::mcp::upstream_client::Caller;
use futures_util::FutureExt as _;
use secrecy::ExposeSecret as _;
use std::{collections::BTreeMap, convert::Infallible, future::Future, sync::Arc};
use tokio::sync::OnceCell;
async fn local_auth(ports: &Ports, call: &LocalCall<'_>) -> Result<OpenApiCallContext, CallError> {
    let source = &call.context;
    let token = source.mcp_auth_header.as_ref();
    let mut context = OpenApiCallContext::default();
    let authorization = if let Some(server) = call.server {
        let caller = Caller {
            auth: source.auth,
            client_ip: source.client_ip,
            root_path: source.root_path,
            raw_headers: source.raw_headers,
        };
        let headers = source
            .server_auth_headers
            .map_or(ServerAuth::Selected(None), ServerAuth::ByAlias);
        let auth =
            resolve_openapi_tool_auth(server, token, headers, caller.raw_headers, caller.auth)?;
        let input = OpenApiAuthInput {
            server,
            caller,
            oauth: source.oauth2_headers,
            credential: auth.credential.as_ref(),
            forwarded: auth.forwarded,
        };
        let clients = &ports.upstream.clients;
        let reader = oauth_reader(ports);
        let mut mcp = McpContext::default();
        let (resolved, extra) =
            resolve_openapi_upstream_auth(clients, reader.as_ref(), input, &mut mcp).await?;
        context.extra_headers = reveal(&extra.unwrap_or_default());
        context.resolved_auth_headers = reveal(&resolved.unwrap_or_default());
        auth.authorization
    } else {
        source.mcp_auth_header.clone()
    };
    context.auth_header = authorization.map(|value| value.expose_secret().to_owned());
    Ok(context)
}

fn local_auth_error(error: CallError) -> ExecutionError<RestAccessError> {
    let response = if let CallError::Client(client) = error {
        client.response()
    } else if let CallError::Spec(source) | CallError::Auth(AuthError::Spec(source)) = error {
        raise_public(&source)
    } else {
        HttpException {
            status_code: 500,
            detail: "MCP credential resolution failed".to_owned(),
            headers: BTreeMap::new(),
        }
    };
    ExecutionError::from_http(McpHttpError::from(response))
}

pub(super) struct Local<'request> {
    pub(super) ports: &'request Ports,
    pub(super) failure: OnceCell<ExecutionError<RestAccessError>>,
}

#[async_trait]
impl LocalTools for Local<'_> {
    fn exposes(&self, name: &str) -> bool {
        self.ports.mcp.core.registry.tools.get_tool(name).is_some()
    }
    async fn call(&self, request: LocalCall<'_>) -> Result<ToolOutcome, LocalToolError> {
        let tools = &self.ports.mcp.core.registry.tools;
        let tool = tools
            .get_tool(request.name)
            .ok_or_else(|| LocalToolError::NotFound(request.name.to_owned()))?;
        let context = local_auth(self.ports, &request).await.map_err(|error| {
            // NotFound stops dispatch inside the shared port. REST returns the saved HTTP failure.
            let _saved = self.failure.set(local_auth_error(error));
            LocalToolError::NotFound(request.name.to_owned())
        })?;
        let arguments = request
            .arguments
            .iter()
            .map(|(name, value)| (name.clone(), prompt_json(value)))
            .collect();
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
pub(super) struct Progress<'call>(pub(super) &'call dyn ProgressSink);

impl ProgressHost for Progress<'_> {
    type Error = Infallible;
    fn report(
        &self,
        progress: f64,
        total: Option<f64>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        tracing::debug!(progress, ?total, "MCP tool progress");
        self.0.report(progress, total).map(Ok)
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
    managed: &'call Managed<'call>,
    call: ManagedCall<'call>,
    headers: &'call HeaderSanitizeContext<'call>,
) -> ToolCall<'call, Progress<'call>> {
    let core = &managed.ports.mcp.core;
    ToolCall {
        server_name: call.server_name,
        name: call.name,
        arguments: call.arguments.clone(),
        auth: call.context.auth,
        mcp_auth_header: call.context.mcp_auth_header,
        server_auth_headers: call.context.server_auth_headers,
        oauth2_headers: call.context.oauth2_headers,
        raw_headers: call.context.raw_headers,
        hooks: Some(Arc::<CallHooks>::clone(managed.hooks)),
        logging: managed.hooks.logger.as_ref().map(Arc::clone),
        guardrail_context: call.guardrail_context,
        header_context: headers,
        client_ip: call.context.client_ip,
        root_path: call.context.root_path,
        progress: managed.sink.as_ref(),
        cancelled: core.health_sources.cancel.child_token(),
        wire_compat: WireCompat::Legacy,
    }
}
pub(super) struct Managed<'call> {
    pub ports: &'call Ports,
    pub hooks: &'call Arc<CallHooks>,
    pub sink: Option<Progress<'call>>,
}
#[async_trait]
impl ManagedTools for Managed<'_> {
    async fn call(&self, request: ManagedCall<'_>) -> Result<ToolCallResult, ManagedError> {
        let ports = self.ports;
        let core = &ports.mcp.core;
        let registry = &core.registry;
        let (servers, owners) = routing(ports).await;
        let store = rows(ports).map_err(|error| {
            ManagedError::Dispatch(Box::new(DispatchError::Precheck(PreCheckError::Access(
                error,
            ))))
        })?;
        let cipher = &registry.parts.cipher;
        let db = store.as_ref().map(|rows| Database { rows, cipher });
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
        let scan = ports.scan().await;
        let headers = HeaderSanitizeContext::from(&scan);
        let call = tool_request(self, request, &headers);
        Box::pin(manager.call_tool(call, ports, &mut McpContext::default()))
            .await
            .map_err(managed_error)
    }
}

impl<'call> From<&'call ScanSettings> for HeaderSanitizeContext<'call> {
    fn from(scan: &'call ScanSettings) -> Self {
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

pub(super) fn managed_error(error: DispatchError<RestAccessError>) -> ManagedError {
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
        failure @ (DispatchError::Call(_) | DispatchError::Precheck(_)) => {
            ManagedError::Dispatch(Box::new(failure))
        }
    }
}
