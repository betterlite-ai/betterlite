use std::collections::BTreeMap;
use std::error::Error as StdError;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::client::tools::result::{
    CallToolResult, ContentBlock, TextContent, ToolCallResult,
};
use betterlite_mcp::oauth_resource::challenge::byok_www_authenticate;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::result_conversion::complete_call_tool_result;
use betterlite_prompts::arguments::json::Object;
use secrecy::{ExposeSecret as _, SecretString};

use crate::mcp::catalog_guard::headers::HeaderSanitizeContext;
use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_auth::HeaderInput;
use crate::mcp::ops_auth::byok::{ByokChecks, ByokError, ChallengeDetail, CredentialRead, Lookup};
use crate::mcp::ops_auth::subject::{SubjectScope, challenge_missing_subject};
use crate::mcp::ops_execution::error::ExecutionError;
use crate::mcp::ops_execution::guardrails::PostCallGuardrails;
use crate::mcp::ops_execution::local::{LocalCall, LocalToolError, LocalTools};
use crate::mcp::ops_execution::logging::ToolCallLog;
use crate::mcp::ops_execution::managed::{ManagedCall, ManagedError, ManagedTools};
use crate::mcp::ops_execution::route::{
    Routed, Routing, needs_warm_up, resolve, standard_logging_call, tool_allowed,
};
use crate::mcp::ops_execution::types::{
    Call, StandardLoggingMcpToolCall, mcp_server_cost_info, mcp_session_id_from_headers,
};
use crate::mcp::ops_execution::warm_up::ToolWarmUp;
use crate::mcp::tool_precheck::checks::KeyTeamToolAccess;
use crate::mcp::tool_precheck::hooks::McpGuardrailHooks;
use crate::mcp::tool_precheck::records::RequestLogger;
use crate::mcp::tool_precheck::{PreCallCheck, PreCallHookResult, pre_call_check};
use crate::mcp::upstream_auth::RawHeaders;
use crate::mcp::upstream_client::resolution::identity;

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

struct PreCallRequest<'call> {
    server: &'call MCPServer,
    name: &'call str,
    server_name: &'call str,
    arguments: &'call ToolArguments,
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
    pub async fn execute_mcp_tool(
        &self,
        call: Call<'_>,
    ) -> Result<ToolCallResult, ExecutionError<Access>> {
        let routed = self.route(&call)?;
        self.preflight(&call, &routed).await?;
        let mut metadata = self.metadata(&call, &routed);
        let header = self.prepare_server(&call, &routed, &mut metadata).await?;
        let response = self.dispatch(&call, &routed, header).await?;
        self.finish(&call, response).await
    }

    fn route(&self, call: &Call<'_>) -> Result<Routed, ExecutionError<Access>> {
        let routed = resolve(
            &self.routing,
            call.name,
            call.allowed_servers,
            call.requested_server_id,
        )
        .map_err(ExecutionError::from_http)?;
        if !routed.server_name.is_empty()
            && !tool_allowed(call.allowed_servers, &routed.server_name)
        {
            return Err(ExecutionError::user_not_allowed());
        }
        Ok(routed)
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
        .map_err(|error| ExecutionError::from_subject(&error))?;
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

    fn metadata(&self, call: &Call<'_>, routed: &Routed) -> StandardLoggingMcpToolCall {
        let metadata = standard_logging_call(
            &self.routing,
            &routed.original_tool_name,
            call.arguments,
            &routed.server_name,
            mcp_session_id_from_headers(call.raw_headers),
        );
        self.log
            .set_tool_metadata(&metadata, &format!("MCP: {}", routed.name));
        metadata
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
    ) -> Result<ToolCallResult, ExecutionError<Access>> {
        if self.local.exposes(&routed.name) {
            return self.local_branch(call, routed, header).await;
        }
        if routed.mcp_server.is_some() {
            return self.managed_branch(call, routed, header).await;
        }
        self.legacy_branch(call, routed, header).await
    }

    async fn local_branch(
        &self,
        call: &Call<'_>,
        routed: &Routed,
        header: Option<SecretString>,
    ) -> Result<ToolCallResult, ExecutionError<Access>> {
        let Some(server) = routed.mcp_server.as_ref() else {
            return Err(ExecutionError::server_unavailable(&routed.name));
        };
        let server_name = server_name(server, &routed.server_name);
        let arguments = self
            .hooked_arguments(call, server, &routed.original_tool_name, &server_name)
            .await?;
        self.local_response(call, Some(server), &routed.name, &arguments, header)
            .await
    }

    async fn managed_branch(
        &self,
        call: &Call<'_>,
        routed: &Routed,
        header: Option<SecretString>,
    ) -> Result<ToolCallResult, ExecutionError<Access>> {
        let Some(server) = routed.mcp_server.as_ref() else {
            return Err(ExecutionError::server_unavailable(&routed.name));
        };
        self.managed_response(
            call,
            &server_name(server, &routed.server_name),
            &routed.original_tool_name,
            call.arguments,
            header,
        )
        .await
    }

    async fn legacy_branch(
        &self,
        call: &Call<'_>,
        routed: &Routed,
        header: Option<SecretString>,
    ) -> Result<ToolCallResult, ExecutionError<Access>> {
        if !self.local.exposes(&routed.original_tool_name) {
            return self
                .local_response(
                    call,
                    None,
                    &routed.original_tool_name,
                    call.arguments,
                    header,
                )
                .await;
        }
        let Some(server) = call
            .allowed_servers
            .iter()
            .find(|server| server.fields.name == routed.server_name)
        else {
            return Err(ExecutionError::server_unavailable(
                &routed.original_tool_name,
            ));
        };
        let arguments = self
            .hooked_arguments(
                call,
                server,
                &routed.original_tool_name,
                &routed.server_name,
            )
            .await?;
        self.local_response(call, None, &routed.original_tool_name, &arguments, header)
            .await
    }

    async fn hooked_arguments(
        &self,
        call: &Call<'_>,
        server: &MCPServer,
        name: &str,
        server_name: &str,
    ) -> Result<ToolArguments, ExecutionError<Access>> {
        let hook = self
            .pre_call(
                call,
                PreCallRequest {
                    server,
                    name,
                    server_name,
                    arguments: call.arguments,
                },
            )
            .await?;
        Ok(hook.arguments.unwrap_or_else(|| call.arguments.clone()))
    }

    async fn pre_call(
        &self,
        call: &Call<'_>,
        request: PreCallRequest<'_>,
    ) -> Result<PreCallHookResult, ExecutionError<Access>> {
        let raw = raw_header_map(call.raw_headers);
        pre_call_check(PreCallCheck {
            name: request.name,
            arguments: request.arguments,
            server_name: request.server_name,
            auth: call.auth,
            hooks: self.hooks,
            access: self.access,
            server: request.server,
            prefix_policy: self.routing.policy().clone(),
            raw_headers: &raw,
            header_context: self.header_context,
            logging: self.request_logger,
            guardrail_context: call.guardrail_context,
        })
        .await
        .map_err(ExecutionError::from_precheck)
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

    async fn local_response(
        &self,
        call: &Call<'_>,
        server: Option<&MCPServer>,
        name: &str,
        arguments: &ToolArguments,
        header: Option<SecretString>,
    ) -> Result<ToolCallResult, ExecutionError<Access>> {
        let outcome = self
            .local
            .call(LocalCall {
                name,
                arguments,
                server,
                auth: call.auth,
                mcp_auth_header: header,
                server_auth_headers: call.server_auth_headers,
                oauth2_headers: call.oauth2_headers,
                raw_headers: call.raw_headers,
                client_ip: call.client_ip,
                root_path: call.root_path,
            })
            .await;
        match outcome {
            Ok(tool_outcome) => Ok(ToolCallResult::Complete(complete_call_tool_result(
                tool_outcome,
                call.wire_compat,
            ))),
            Err(LocalToolError::NotFound(name)) => Err(ExecutionError::tool_not_found(&name)),
            Err(LocalToolError::UpstreamAuth(error)) => Err(ExecutionError::UpstreamAuth(error)),
            Err(LocalToolError::Failed(message)) => {
                Ok(ToolCallResult::Complete(local_error_result(&message)))
            }
        }
    }

    async fn managed_response(
        &self,
        call: &Call<'_>,
        server_name: &str,
        name: &str,
        arguments: &ToolArguments,
        header: Option<SecretString>,
    ) -> Result<ToolCallResult, ExecutionError<Access>> {
        self.managed
            .call(ManagedCall {
                server_name,
                name,
                arguments,
                auth: call.auth,
                mcp_auth_header: header,
                server_auth_headers: call.server_auth_headers,
                oauth2_headers: call.oauth2_headers,
                raw_headers: call.raw_headers,
                client_ip: call.client_ip,
                root_path: call.root_path,
                guardrail_context: call.guardrail_context,
            })
            .await
            .map_err(|error| match error {
                ManagedError::UpstreamAuth(error) => ExecutionError::UpstreamAuth(error),
                ManagedError::Failed(message) => ExecutionError::internal("MCPError", message),
            })
    }

    async fn finish(
        &self,
        call: &Call<'_>,
        response: ToolCallResult,
    ) -> Result<ToolCallResult, ExecutionError<Access>> {
        match response {
            ToolCallResult::InputRequired(result) => Ok(ToolCallResult::InputRequired(result)),
            ToolCallResult::Complete(result) => {
                let request_data = self.log.call_details().unwrap_or(call.request_data);
                let guarded = self
                    .post
                    .post_mcp_call(result, request_data, call.auth)
                    .await
                    .map_err(ExecutionError::Guardrail)?;
                Ok(ToolCallResult::Complete(guarded))
            }
        }
    }
}

fn header_input<'call>(call: &'call Call<'_>) -> HeaderInput<'call> {
    HeaderInput {
        per_server: call.server_auth_headers,
        fallback: call.mcp_auth_header.as_ref(),
        oauth: call.oauth2_headers,
        raw: call.raw_headers,
        auth: call.auth,
        scope: Some(call.allowed_servers),
    }
}

fn raw_header_map(raw: &RawHeaders) -> BTreeMap<String, String> {
    raw.iter()
        .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
        .collect()
}

fn server_name<'call>(server: &'call MCPServer, routed_name: &'call str) -> &'call str {
    if routed_name.is_empty() {
        &server.fields.name
    } else {
        routed_name
    }
}

fn user_id<Access: StdError + Send + Sync + 'static>(
    auth: Option<&UserAPIKeyAuth>,
) -> Result<Option<String>, ExecutionError<Access>> {
    match auth {
        None => Ok(None),
        Some(value) => identity(Some(value))
            .map(|identity| identity.user)
            .map_err(|error| ExecutionError::internal("JSONDecodeError", error.to_string())),
    }
}

fn byok_challenge<Store: CredentialRead, Access: StdError + Send + Sync + 'static>(
    checks: &ByokChecks<'_, Store>,
    server: &MCPServer,
) -> ExecutionError<Access> {
    let error = ByokError::Challenge {
        status: 401,
        detail: ChallengeDetail {
            error: "byok_auth_required",
            server_id: server.fields.server_id.clone(),
            server_name: server
                .fields
                .server_name
                .clone()
                .unwrap_or_else(|| server.fields.name.clone()),
            message: "No stored credential found for this BYOK server. Complete the OAuth authorization flow to provide your API key.",
        },
        www_authenticate: Some(byok_www_authenticate(
            checks.proxy_base_url,
            checks.root_path,
        )),
    };
    ExecutionError::from_byok(&error)
}

fn local_error_result(message: &str) -> CallToolResult {
    CallToolResult {
        content: vec![ContentBlock::Text(TextContent {
            text: format!("Error: {message}"),
            extra: Object::new(),
        })],
        is_error: true,
        structured_content: None,
        meta: None,
    }
}
