use super::credentials::{
    OAuthRead, OpenApiAuthInput, byok_header, resolve_openapi_upstream_auth, stored_oauth_headers,
};
use super::error::{CallError, DispatchError};
use super::limits::CallLimits;
use super::regular::regular;
use super::resolve::resolve_server;
use super::tasks::{DuringTask, gather, timed};
use super::{ToolCall, ToolCalls};
use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::managed_openapi::{ManagedOpenApiCall, call};
use crate::mcp::ops_auth::byok::CredentialRead;
use crate::mcp::tool_precheck::checks::KeyTeamToolAccess;
use crate::mcp::tool_precheck::during::{DuringHookCall, spawn_during_hook_task};
use crate::mcp::tool_precheck::{PreCallCheck, PreCallHookResult, pre_call_check};
use crate::mcp::upstream_auth::Headers;
use crate::mcp::upstream_auth::openapi::{ServerAuth, resolve_openapi_tool_auth};
use crate::mcp::upstream_client::resolution::identity;
use crate::mcp::upstream_client::{Caller, UpstreamClients};
use betterlite_mcp::client::tools::progress::ProgressHost;
use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_mcp::openapi_tools::request_headers::OpenApiCallContext;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_health::instructions::ServerInstructions;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tool_registry::registry::ToolRegistry;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_prompts::arguments::json::Object;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::sync::Arc;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};
impl<Store: CredentialRead, Instructions: ServerInstructions + Sync>
    ToolCalls<'_, Store, Instructions>
{
    pub async fn call_tool<Host, Access>(
        &self,
        mut request: ToolCall<'_, Host>,
        access: &dyn KeyTeamToolAccess<Error = Access>,
        context: &mut McpContext,
    ) -> Result<ToolCallResult, DispatchError<Access>>
    where
        Host: ProgressHost + Sync,
        Access: StdError + Send + Sync + 'static,
    {
        let server = resolve_server(&self.lookup, request.server_name, request.name)?;
        let principal = identity(request.auth).map_err(CallError::from)?;
        request.mcp_auth_header = byok_header(
            &self.byok,
            server,
            principal.user.as_deref(),
            request.mcp_auth_header.as_ref(),
        )
        .await?;
        let hook = precheck(self.lookup.policy, &request, server, access).await?;
        if let Some(arguments) = hook.arguments {
            request.arguments = arguments;
        }
        let during = during_task(&self.tasks, &request)?;
        Ok(dispatch_ready(
            self,
            &request,
            server,
            (hook.extra_headers.as_ref(), during),
            context,
        )
        .await?)
    }
}
async fn dispatch_ready<Store, Instructions, Host>(
    calls: &ToolCalls<'_, Store, Instructions>,
    request: &ToolCall<'_, Host>,
    server: &MCPServer,
    extra: (Option<&Headers>, Option<DuringTask>),
    context: &mut McpContext,
) -> Result<ToolCallResult, CallError>
where
    Store: Sync,
    Instructions: ServerInstructions + Sync,
    Host: ProgressHost + Sync,
{
    let oauth =
        stored_oauth_headers(calls.oauth, server, request.oauth2_headers, request.auth).await?;
    if server.fields.spec_path.is_some() {
        let operation = async {
            let resolved =
                context_values((calls.clients, calls.oauth), request, server, context).await?;
            openapi(
                (calls.registry, calls.limits, calls.lookup.policy),
                (request.name, &request.arguments, request.wire_compat),
                server,
                &resolved,
            )
            .await
        };
        let seconds = server
            .fields
            .timeout
            .unwrap_or(calls.clients.settings.timeout.as_secs_f64());
        if extra.0.is_some_and(|headers| !headers.is_empty()) {
            tracing::warn!(
                "pre_mcp_call hook returned extra_headers for OpenAPI-backed MCP server '{}' \u{2014} header injection is not supported for OpenAPI servers; headers will be ignored. Use SSE/HTTP transport to enable hook header injection.",
                request.server_name
            );
        }
        Ok(timed(seconds, gather(extra.1, operation)).await?)
    } else {
        let result = regular(
            calls,
            request,
            server,
            (oauth.as_ref(), extra.0, extra.1),
            context,
        )
        .await?;
        Ok(result)
    }
}
async fn precheck<Host, Access>(
    policy: &PrefixPolicy,
    request: &ToolCall<'_, Host>,
    server: &MCPServer,
    access: &dyn KeyTeamToolAccess<Error = Access>,
) -> Result<PreCallHookResult, DispatchError<Access>>
where
    Host: ProgressHost + Sync,
    Access: StdError + Send + Sync + 'static,
{
    let raw = request
        .raw_headers
        .iter()
        .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
        .collect();
    Ok(pre_call_check(PreCallCheck {
        name: request.name,
        arguments: &request.arguments,
        server_name: request.server_name,
        auth: request.auth,
        hooks: request.hooks.as_deref(),
        access,
        server,
        prefix_policy: policy.clone(),
        raw_headers: &raw,
        header_context: request.header_context,
        logging: request.logging.as_deref(),
        guardrail_context: request.guardrail_context,
    })
    .await?)
}
fn during_task<Host>(
    tasks: &TaskTracker,
    request: &ToolCall<'_, Host>,
) -> Result<Option<DuringTask>, CallError>
where
    Host: ProgressHost,
{
    let Some(hooks) = &request.hooks else {
        return Ok(None);
    };
    let task = spawn_during_hook_task(
        DuringHookCall {
            name: request.name,
            arguments: &request.arguments,
            server_name: request.server_name,
            auth: request.auth,
            hooks: Arc::clone(hooks),
            logging: request.logging.as_ref().map(Arc::clone),
            guardrail_context: request.guardrail_context,
        },
        tasks,
    )?;
    Ok(Some(AbortOnDropHandle::new(task)))
}
async fn openapi(
    services: (&ToolRegistry, &CallLimits, &PrefixPolicy),
    (name, arguments, wire): (&str, &ToolArguments, WireCompat),
    server: &MCPServer,
    context: &OpenApiCallContext,
) -> Result<ToolCallResult, CallError> {
    let converted: Object = serde_json::from_slice(&serde_json::to_vec(arguments)?)?;
    invoke_openapi(
        services.0,
        services.1,
        ManagedOpenApiCall {
            server,
            tool_name: name,
            arguments: &converted,
            context,
            prefix_policy: services.2,
        },
        wire,
    )
    .await
}
async fn invoke_openapi(
    registry: &ToolRegistry,
    limits: &CallLimits,
    input: ManagedOpenApiCall<'_>,
    wire: WireCompat,
) -> Result<ToolCallResult, CallError> {
    let semaphore = limits.semaphore(
        &input.server.fields.server_id,
        input.server.fields.max_concurrent_requests,
    )?;
    let _permit = match semaphore {
        Some(value) => Some(value.acquire_owned().await?),
        None => None,
    };
    Ok(ToolCallResult::Complete(call(registry, input, wire).await?))
}
async fn context_values<Host>(
    credentials: (&UpstreamClients, &OAuthRead),
    request: &ToolCall<'_, Host>,
    server: &MCPServer,
    context: &mut McpContext,
) -> Result<OpenApiCallContext, CallError>
where
    Host: ProgressHost + Sync,
{
    let selected = request
        .server_auth_headers
        .map_or(ServerAuth::Selected(None), ServerAuth::ByAlias);
    let auth = resolve_openapi_tool_auth(
        server,
        request.mcp_auth_header.as_ref(),
        selected,
        request.raw_headers,
        request.auth,
    )?;
    let (resolved, forwarded) = resolve_openapi_upstream_auth(
        credentials.0,
        credentials.1,
        OpenApiAuthInput {
            server,
            oauth: request.oauth2_headers,
            credential: auth.credential.as_ref(),
            forwarded: auth.forwarded,
            caller: Caller {
                auth: request.auth,
                raw_headers: request.raw_headers,
                client_ip: request.client_ip,
                root_path: request.root_path,
            },
        },
        context,
    )
    .await?;
    Ok(OpenApiCallContext {
        auth_header: auth
            .authorization
            .map(|value| value.expose_secret().to_owned()),
        extra_headers: expose_headers(forwarded),
        resolved_auth_headers: expose_headers(resolved),
    })
}
fn expose_headers(headers: Option<Headers>) -> BTreeMap<String, String> {
    headers
        .unwrap_or_default()
        .into_iter()
        .map(|(name, value)| (name, value.expose_secret().to_owned()))
        .collect()
}
