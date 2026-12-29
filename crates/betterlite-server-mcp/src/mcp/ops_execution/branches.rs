use std::error::Error as StdError;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::client::tools::result::{
    CallToolResult, ContentBlock, TextContent, ToolCallResult,
};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::result_conversion::complete_call_tool_result;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_prompts::arguments::json::Object;
use secrecy::SecretString;

use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_auth::byok::CredentialRead;
use crate::mcp::ops_execution::calls::CallContext;
use crate::mcp::ops_execution::error::{ExecutionError, ToolResult};
use crate::mcp::ops_execution::execute::Operations;
use crate::mcp::ops_execution::guardrails::PostCallGuardrails;
use crate::mcp::ops_execution::helpers::server_name;
use crate::mcp::ops_execution::hooks::HookDispatch as _;
use crate::mcp::ops_execution::local::{LocalCall, LocalToolError, LocalTools};
use crate::mcp::ops_execution::logging::ToolCallLog;
use crate::mcp::ops_execution::managed::{ManagedCall, ManagedError, ManagedTools};
use crate::mcp::ops_execution::route::{Routed, Routing};
use crate::mcp::ops_execution::types::Call;
use crate::mcp::ops_execution::warm_up::ToolWarmUp;

// What _execute_mcp_tool's branch selection hands to the chosen handler
pub(super) struct BranchCall<'call> {
    pub call: &'call Call<'call>,
    pub routed: &'call Routed,
    pub header: Option<SecretString>,
}

// LiteLLM's local, legacy and managed branches, plus the response conversion each returns
#[async_trait]
pub(super) trait BranchDispatch<Access>
where
    Access: StdError + Send + Sync + 'static,
{
    async fn local_branch(&self, branch: BranchCall<'_>) -> ToolResult<Access>;
    async fn legacy_branch(&self, branch: BranchCall<'_>) -> ToolResult<Access>;
    async fn local_arguments(
        &self,
        call: &Call<'_>,
        routed: &Routed,
        server: &MCPServer,
    ) -> Result<ToolArguments, ExecutionError<Access>>;
    async fn local_response(&self, request: LocalCall<'_>, wire: WireCompat) -> ToolResult<Access>;
}

#[async_trait]
impl<Route, Managed, Local, Post, Log, Warm, Store, Access> BranchDispatch<Access>
    for Operations<'_, Route, Managed, Local, Post, Log, Warm, Store, Access>
where
    Route: Routing,
    Managed: ManagedTools,
    Local: LocalTools,
    Post: PostCallGuardrails,
    Log: ToolCallLog,
    Warm: ToolWarmUp,
    Store: CredentialRead,
    Access: StdError + Send + Sync + 'static,
{
    async fn local_branch(&self, branch: BranchCall<'_>) -> ToolResult<Access> {
        let Some(server) = branch.routed.mcp_server.as_ref() else {
            return Err(ExecutionError::server_unavailable(&branch.routed.name));
        };
        let arguments = self
            .local_arguments(branch.call, branch.routed, server)
            .await?;
        let request = LocalCall {
            context: CallContext::from_call(branch.call, branch.header),
            name: &branch.routed.name,
            arguments,
            server: Some(server),
        };
        self.local_response(request, branch.call.wire_compat).await
    }

    // The fallback only checks when the bare name is registered, and it resolves no upstream auth, as LiteLLM's legacy path does not
    async fn legacy_branch(&self, branch: BranchCall<'_>) -> ToolResult<Access> {
        let BranchCall {
            call,
            routed,
            header,
        } = branch;
        let name = routed.original_tool_name.as_str();
        if !self.local.exposes(name) {
            let request = LocalCall {
                context: CallContext::from_call(call, header),
                name,
                arguments: call.arguments.clone(),
                server: None,
            };
            return self.local_response(request, call.wire_compat).await;
        }
        let Some(server) = call
            .allowed_servers
            .iter()
            .find(|server| server.fields.name == routed.server_name)
        else {
            return Err(ExecutionError::server_unavailable(name));
        };
        let arguments = self.local_arguments(call, routed, server).await?;
        let request = LocalCall {
            context: CallContext::from_call(call, header),
            name,
            arguments,
            server: None,
        };
        self.local_response(request, call.wire_compat).await
    }

    async fn local_arguments(
        &self,
        call: &Call<'_>,
        routed: &Routed,
        server: &MCPServer,
    ) -> Result<ToolArguments, ExecutionError<Access>> {
        let resolved = server_name(server, &routed.server_name);
        self.hooked_arguments(call, server, &routed.original_tool_name, resolved)
            .await
    }

    async fn local_response(&self, request: LocalCall<'_>, wire: WireCompat) -> ToolResult<Access> {
        match self.local.call(request).await {
            Ok(outcome) => Ok(ToolCallResult::Complete(complete_call_tool_result(
                outcome, wire,
            ))),
            Err(LocalToolError::NotFound(name)) => Err(ExecutionError::http(
                404,
                JsonValue::String(format!("Tool '{name}' not found")),
            )),
            Err(LocalToolError::UpstreamAuth(error)) => Err(ExecutionError::UpstreamAuth(error)),
            Err(LocalToolError::Failed(message)) => Ok(ToolCallResult::Complete(CallToolResult {
                content: vec![ContentBlock::Text(TextContent {
                    text: format!("Error: {message}"),
                    extra: Object::new(),
                })],
                is_error: true,
                structured_content: None,
                meta: None,
            })),
        }
    }
}

pub(super) fn managed_request<Access>(
    branch: BranchCall<'_>,
) -> Result<ManagedCall<'_>, ExecutionError<Access>>
where
    Access: StdError + Send + Sync + 'static,
{
    let BranchCall {
        call,
        routed,
        header,
    } = branch;
    let Some(server) = routed.mcp_server.as_ref() else {
        return Err(ExecutionError::server_unavailable(&routed.name));
    };
    Ok(ManagedCall {
        context: CallContext::from_call(call, header),
        server_name: server_name(server, &routed.server_name),
        name: &routed.original_tool_name,
        arguments: call.arguments,
        guardrail_context: call.guardrail_context,
    })
}

pub(super) fn managed_error<Access>(error: ManagedError) -> ExecutionError<Access>
where
    Access: StdError + Send + Sync + 'static,
{
    match error {
        ManagedError::Dispatch(error) => dispatch_error(*error),
        ManagedError::UpstreamAuth(upstream) => ExecutionError::UpstreamAuth(upstream),
        ManagedError::Failed(message) => ExecutionError::internal("MCPError", message),
    }
}

use crate::mcp::managed_openapi::ManagedOpenApiError;
use crate::mcp::tool_call::error::{CallError, DispatchError};
use crate::mcp::tool_precheck::error::PreCheckError;
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::upstream_auth::AuthError;
use betterlite_mcp::outbound_credentials::adapter::errors::raise_public;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;

fn dispatch_error<Access>(error: DispatchError<RestAccessError>) -> ExecutionError<Access>
where
    Access: StdError + Send + Sync + 'static,
{
    match error {
        DispatchError::Precheck(PreCheckError::Check(check))
        | DispatchError::Call(CallError::Check(check)) => {
            ExecutionError::from_precheck(PreCheckError::Check(check))
        }
        DispatchError::Precheck(PreCheckError::Access(error)) => access_error(error),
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
        ) => ExecutionError::UpstreamAuth(UpstreamAuthError {
            status_code: status,
            www_authenticate,
            server_name: server,
        }),
        DispatchError::Call(CallError::Hook(hook)) => ExecutionError::Guardrail(hook),
        DispatchError::Call(CallError::Client(client)) => {
            ExecutionError::from_http(McpHttpError::from(client.response()))
        }
        DispatchError::Call(CallError::Spec(source) | CallError::Auth(AuthError::Spec(source))) => {
            ExecutionError::from_http(McpHttpError::from(raise_public(&source)))
        }
        DispatchError::Call(failure) => call_error(&failure),
    }
}
fn call_error<Access>(error: &CallError) -> ExecutionError<Access>
where
    Access: StdError + Send + Sync + 'static,
{
    if let CallError::NotFound(_) = error {
        return ExecutionError::http(404, JsonValue::String(error.to_string()));
    }
    match error.http_response() {
        Ok(Some(response)) => ExecutionError::from_http(response),
        Ok(None) => ExecutionError::internal("MCPError", error.to_string()),
        Err(source) => ExecutionError::internal("SerializationError", source.to_string()),
    }
}

fn access_error<Access>(error: RestAccessError) -> ExecutionError<Access>
where
    Access: StdError + Send + Sync + 'static,
{
    match error {
        RestAccessError::Http { status, detail } => ExecutionError::http(
            status,
            serde_json::to_value(detail).unwrap_or(JsonValue::Null),
        ),
        RestAccessError::Port(message) => ExecutionError::internal("RestAccessError", message),
    }
}
