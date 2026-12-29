use std::error::Error as StdError;

use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_mcp::server_record::MCPServer;
use secrecy::SecretString;

use crate::mcp::catalog_guard::headers::HeaderSanitizeContext;
use crate::mcp::ops_auth::byok::{ByokChecks, CredentialRead, Lookup};
use crate::mcp::ops_auth::subject::{SubjectScope, challenge_missing_subject};
use crate::mcp::ops_execution::branches::{
    BranchCall, BranchDispatch as _, managed_error, managed_request,
};
use crate::mcp::ops_execution::call::{CallDispatch as _, CallToolRequest};
use crate::mcp::ops_execution::error::{ExecutionError, ToolResult};
use crate::mcp::ops_execution::guardrails::PostCallGuardrails;
use crate::mcp::ops_execution::helpers::{byok_challenge, header_input, resolve_for_call, user_id};
use crate::mcp::ops_execution::local::LocalTools;
use crate::mcp::ops_execution::logging::ToolCallLog;
use crate::mcp::ops_execution::managed::ManagedTools;
use crate::mcp::ops_execution::route::{
    Routed, Routing, needs_warm_up, resolve, standard_logging_call,
};
use crate::mcp::ops_execution::types::{
    Call, StandardLoggingMcpToolCall, mcp_server_cost_info, mcp_session_id_from_headers,
};
use crate::mcp::ops_execution::warm_up::ToolWarmUp;
use crate::mcp::tool_precheck::checks::KeyTeamToolAccess;
use crate::mcp::tool_precheck::hooks::McpGuardrailHooks;
use crate::mcp::tool_precheck::records::RequestLogger;

pub struct Operations<'deps, Route, Managed, Local, Post, Log, Warm, Store, Access> {
    pub routing: Route,
    pub managed: Managed,
    pub local: Local,
    pub post: Post,
    pub log: Log,
    pub warm_up: Warm,
    pub byok: ByokChecks<'deps, Store>,
    pub access: &'deps dyn KeyTeamToolAccess<Error = Access>,
    pub hooks: Option<&'deps dyn McpGuardrailHooks>,
    pub request_logger: Option<&'deps dyn RequestLogger>,
    pub header_context: &'deps HeaderSanitizeContext<'deps>,
}

impl<Route, Managed, Local, Post, Log, Warm, Store, Access>
    Operations<'_, Route, Managed, Local, Post, Log, Warm, Store, Access>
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
    pub async fn execute_mcp_tool(&self, call: Call<'_>) -> ToolResult<Access> {
        // Warm the authorized prefix before checking for collisions with a discovered bare name.
        let mut target = resolve(&self.routing, call.name, call.allowed_servers, None)
            .map_err(ExecutionError::from_http)?;
        target.requested_server = call.requested_server_id.and_then(|id| {
            call.allowed_servers
                .iter()
                .find(|server| server.fields.server_id == id)
                .cloned()
        });
        target.first_call_target = target
            .first_call_target
            .or_else(|| target.requested_server.clone());
        self.preflight(&call, &target).await?;
        let routed = resolve_for_call(&self.routing, &call).map_err(ExecutionError::from_http)?;
        let mut metadata = standard_logging_call(
            &self.routing,
            &routed.original_tool_name,
            call.arguments,
            &routed.server_name,
            mcp_session_id_from_headers(call.raw_headers),
        );
        self.log
            .set_tool_metadata(&metadata, &format!("MCP: {}", routed.name));
        let header = self.prepare_server(&call, &routed, &mut metadata).await?;
        let response = self.dispatch(&call, &routed, header).await?;
        match response {
            ToolCallResult::InputRequired(result) => Ok(ToolCallResult::InputRequired(result)),
            ToolCallResult::Complete(result) => self.guarded(&call, result).await,
        }
    }

    pub async fn call_mcp_tool(&self, request: CallToolRequest<'_>) -> ToolResult<Access> {
        let call = match request.to_call() {
            Ok(call) => call,
            Err(error) => {
                self.fire_failure(&request, &error).await;
                return Err(error);
            }
        };
        match self.execute_mcp_tool(call).await {
            Ok(ToolCallResult::InputRequired(result)) => {
                self.log.suppress_completed_success();
                Ok(ToolCallResult::InputRequired(result))
            }
            Ok(ToolCallResult::Complete(result)) => {
                let logged = self.logged_success(&request, result).await?;
                Ok(ToolCallResult::Complete(logged))
            }
            Err(error) => {
                self.fire_failure(&request, &error).await;
                Err(error)
            }
        }
    }

    async fn preflight(
        &self,
        call: &Call<'_>,
        routed: &Routed,
    ) -> Result<(), ExecutionError<Access>> {
        let headers = header_input(call);
        challenge_missing_subject(
            &SubjectScope {
                server: routed.first_call_target.as_ref(),
                requested: routed.requested_server.as_ref(),
                allowed: call.allowed_servers,
                root_path: call.root_path,
                scalar_root_path: call.scalar_root_path,
            },
            &headers,
        )
        .map_err(ExecutionError::from_subject)?;
        if let Some(server) = routed.first_call_target.as_ref()
            && needs_warm_up(
                &self.routing,
                Some(server),
                &routed.first_call_tool_name,
                call.allowed_servers,
            )
        {
            self.warm_up
                .list_before_call(
                    server,
                    &routed.first_call_tool_name,
                    call.allowed_servers,
                    &headers,
                )
                .await;
        }
        Ok(())
    }

    async fn prepare_server(
        &self,
        call: &Call<'_>,
        routed: &Routed,
        metadata: &mut StandardLoggingMcpToolCall,
    ) -> Result<Option<SecretString>, ExecutionError<Access>> {
        let Some(server) = routed.mcp_server.as_ref() else {
            return Ok(call.mcp_auth_header.clone());
        };
        metadata.mcp_server_cost_info = mcp_server_cost_info(server);
        self.log
            .set_tool_metadata(metadata, &format!("MCP: {}", routed.name));
        self.byok_header(server, call).await
    }

    async fn dispatch(
        &self,
        call: &Call<'_>,
        routed: &Routed,
        header: Option<SecretString>,
    ) -> ToolResult<Access> {
        let branch = BranchCall {
            call,
            routed,
            header,
        };
        if self.local.exposes(&routed.name) {
            return self.local_branch(branch).await;
        }
        if routed.mcp_server.is_some() {
            let request = managed_request(branch)?;
            return self.managed.call(request).await.map_err(managed_error);
        }
        self.legacy_branch(branch).await
    }

    async fn byok_header(
        &self,
        server: &MCPServer,
        call: &Call<'_>,
    ) -> Result<Option<SecretString>, ExecutionError<Access>> {
        if !server.fields.is_byok {
            return Ok(call.mcp_auth_header.clone());
        }
        let user = user_id(call.auth)?;
        if call.mcp_auth_header.is_some() {
            self.byok
                .check(server, user.as_deref())
                .await
                .map_err(|error| ExecutionError::from_byok(&error))?;
            return Ok(call.mcp_auth_header.clone());
        }
        match self.byok.lookup(server, user.as_deref()).await {
            Ok(Lookup::NotRequired) => Ok(None),
            Ok(Lookup::Credential(Some(credential))) => Ok(Some(credential)),
            Ok(Lookup::Credential(None) | Lookup::IdentityMissing | Lookup::Unavailable) => {
                Err(byok_challenge(&self.byok, server))
            }
            Err(error) => Err(ExecutionError::from_byok(&error)),
        }
    }

    // LiteLLM's _run_post_mcp_call_guardrails: it may rewrite the result or reject the call
    async fn guarded(&self, call: &Call<'_>, result: CallToolResult) -> ToolResult<Access> {
        let request_data = self.log.call_details().unwrap_or(call.request_data);
        let guarded = self
            .post
            .post_mcp_call(result, request_data, call.auth)
            .await
            .map_err(ExecutionError::Guardrail)?;
        Ok(ToolCallResult::Complete(guarded))
    }
}
