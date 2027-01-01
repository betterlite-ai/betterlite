use super::direct::{Invocation, execute, missing_env};
use super::virtual_tools::{Gateway, Virtual, gateway_context};
use super::{Ports, search::RequestSearch, subjects::Subjects};
use crate::api::mcp_rest_tool_execution::failure::ToolCallFailure as Failure;
use crate::api::mcp_rest_tool_execution::ports::{
    ExecuteToolCall, ToolCallPorts, VirtualSearchCall, VirtualToolCallRequest,
};
use crate::api::mcp_rest_tools::ports::ToolListPorts;
use crate::auth::master_database_auth::project;
use async_trait::async_trait;
use betterlite_auth::master_database_auth::is_master_record;
use betterlite_auth::{auth_key_lookup::key_identity, resolved_key::auth::UserAPIKeyAuth as Auth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_mcp_discovery::records::{
    DiscoveryRequest, DiscoverySettings, McpRequestContext,
};
use betterlite_core::api::responses_mcp_selection::records::SelectionSettings;
use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::rest_access::error::RestAccessError as Error;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_mcp::mcp::hook_payloads::{GuardrailContext, ToolArguments};
use betterlite_server_mcp::mcp::ops_execution::error::ExecutionError;
use betterlite_server_mcp::mcp::ops_execution::logging::LogError;
use betterlite_server_mcp::mcp::ops_execution::types::Call;
use betterlite_server_mcp::mcp::ops_execution::virtual_dispatch::{
    VirtualCall, VirtualError, VirtualToolCall, VirtualTools as _, dispatch_virtual_mcp_tool,
};
use betterlite_server_mcp::mcp::ops_gateway::{context::OperationContext, error::GatewayError};
use betterlite_server_mcp::mcp::search_handlers::error::SearchHandlerError;
use betterlite_server_mcp::mcp::search_handlers::types::{
    CallerScope, HandlerContext, McpRequestScope,
};
use chrono::Utc;
use serde::de::IgnoredAny;
use std::{collections::BTreeMap, fmt::Display};
use tokio::sync::OnceCell;

pub(super) fn failure<E>(error: E) -> Failure
where
    E: Display,
{
    Failure::Internal {
        error_type: "MCPToolCallError".to_owned(),
        message: error.to_string(),
    }
}

// Only transport calls turn these failures into MCP tool results. REST needs the original headers.
pub(super) fn tool_failure(error: ExecutionError<Error>) -> GatewayError {
    if let ExecutionError::Internal { source, .. } = &error
        && let Some(details) = missing_env(source)
    {
        return GatewayError::Other {
            error_type: "MCPMissingUserEnvVarsError".to_owned(),
            message: details.to_string(),
        };
    }
    let response = match error {
        ExecutionError::Http { response, .. } => response,
        ExecutionError::PreCheck(_) => {
            let Some(response) = error.http_response() else {
                return GatewayError::from(error);
            };
            response
        }
        ExecutionError::Guardrail(hook) | ExecutionError::Log(LogError::Guardrail(hook)) => {
            let ProxyHookError::Http { status, .. } = hook else {
                return GatewayError::Guardrail(hook);
            };
            return http_failure(status, Failure::from(hook));
        }
        ExecutionError::Access(access @ Error::Http { status, .. }) => {
            return http_failure(status, Failure::from_access(access));
        }
        ExecutionError::Internal { .. }
        | ExecutionError::UpstreamAuth(_)
        | ExecutionError::Access(Error::Port(_))
        | ExecutionError::Cancelled
        | ExecutionError::Log(_) => return GatewayError::from(error),
    };
    GatewayError::Http {
        status: response.status,
        detail: response.detail,
    }
}

fn http_failure(status: u16, failure: Failure) -> GatewayError {
    let detail = if let Failure::Http { detail, .. } = failure {
        detail
    } else {
        JsonValue::Null
    };
    GatewayError::Http { status, detail }
}

type VirtualReply = Result<CallToolResult, Failure>;
type DispatchReply = Result<Option<CallToolResult>, Failure>;

#[async_trait]
impl ToolCallPorts for Ports {
    async fn reject_client(&self, headers: &RawHeaders, auth: &Auth) -> Result<(), Error> {
        ToolListPorts::reject_client(self, headers, auth).await
    }
    fn resolve_guardrail_context(&self, data: &Object) -> GuardrailContext {
        let settings = DiscoverySettings {
            header_name: self.scan.client_side_auth_header_name.clone(),
            tags: SelectionSettings::default(),
        };
        let resolved = convert::<_, DiscoveryRequest<IgnoredAny>>(data)
            .map_err(failure)
            .and_then(|input| McpRequestContext::resolve(&input, &[], &settings).map_err(failure));
        resolved
            .map(|value| GuardrailContext {
                model: value.guardrail_context.model,
                metadata: value.guardrail_context.metadata,
            })
            .inspect_err(|error| tracing::warn!(%error,"invalid MCP metadata"))
            .unwrap_or_default()
    }
    async fn execute_mcp_tool(&self, call: ExecuteToolCall<'_>) -> Result<ToolCallResult, Failure> {
        let root = &self.upstream.clients.settings.scalar_root_path;
        let input = Invocation::Direct(direct(&call, root));
        execute(self, input, Some(call.log), None)
            .await
            .map_err(|error| Failure::from(&error))
    }
    async fn virtual_search(&self, call: VirtualSearchCall<'_>) -> VirtualReply {
        let context = gateway_context(call.auth, call.mcp, call.oauth2_headers, call.client_ip);
        Box::pin(dispatch(self, context, Action::Search(call)))
            .await?
            .ok_or_else(|| failure("missing search reply"))
    }
    async fn virtual_tool_call(&self, call: VirtualToolCallRequest<'_>) -> VirtualReply {
        let context = gateway_context(call.auth, call.mcp, call.oauth2_headers, call.client_ip);
        Box::pin(dispatch(self, context, Action::Tool(call)))
            .await?
            .ok_or_else(|| failure("missing tool reply"))
    }
}
pub(super) fn direct<'call>(input: &ExecuteToolCall<'call>, root_path: &'call str) -> Call<'call> {
    Call {
        name: input.name,
        arguments: input.arguments,
        allowed_servers: input.allowed_servers,
        requested_server_id: Some(input.requested_server_id),
        auth: input.auth,
        mcp_auth_header: input.mcp_auth_header.cloned(),
        server_auth_headers: Some(input.server_auth_headers),
        oauth2_headers: input.oauth2_headers,
        raw_headers: input.raw_headers,
        client_ip: input.client_ip,
        root_path: input.root.unwrap_or(root_path),
        scalar_root_path: root_path,
        guardrail_context: Some(input.guardrail_context),
        request_data: input.request_data,
        wire_compat: WireCompat::Legacy,
        start_time: input.start_time,
    }
}
pub(super) enum Action<'call> {
    Search(VirtualSearchCall<'call>),
    Tool(VirtualToolCallRequest<'call>),
    Forward(VirtualCall<'call>),
}
pub(super) async fn dispatch(
    ports: &Ports,
    context: OperationContext,
    action: Action<'_>,
) -> DispatchReply {
    let (root, tool) = match &action {
        Action::Tool(call) => (call.root, Some(call)),
        Action::Search(call) => (call.root, None),
        Action::Forward(_) => (None, None),
    };
    let ops = Gateway {
        root: root.unwrap_or(&ports.upstream.clients.settings.scalar_root_path),
        log: tool.map(|call| call.log.logging()),
        backend: ports,
        context,
        servers: OnceCell::new(),
        data: tool
            .map(|call| call.request_data.clone())
            .unwrap_or_default(),
    };
    let Some(key) = &ops.context.user_api_key_auth else {
        return Err(failure("missing caller"));
    };
    let settings = RequestSearch::for_caller(&ports.state, key, &ports.index).map_err(failure)?;
    let subjects = Subjects {
        auth: project(key, None, is_master_record(key)),
        ports,
        key,
        settings,
        agents: OnceCell::new(),
        skills: OnceCell::new(),
    };
    let tools = Virtual {
        context: HandlerContext {
            caller: &caller_scope(key),
            ports: &subjects,
            scope: &McpRequestScope::default(),
            settings: &subjects.settings,
            operations: &ops,
        },
        guardrails: tool.map(|call| call.guardrail_context),
    };
    invoke(&tools, &ops, action).await
}

fn caller_scope(key: &Auth) -> CallerScope {
    let identity = key_identity(key);
    CallerScope {
        user_id: identity.user_id,
        team_id: identity.team_id,
        role: identity.user_role,
        end_user_id: None,
        api_key_hash: None,
    }
}
async fn invoke(tools: &Virtual<'_>, ops: &Gateway<'_>, action: Action<'_>) -> DispatchReply {
    let mut arguments = ToolArguments::new();
    let response = match action {
        Action::Forward(call) => dispatch_virtual_mcp_tool(tools, ops, call).await,
        Action::Search(call) => {
            arguments.insert("query".to_owned(), Json::Text(call.query.to_owned()));
            arguments.extend(call.top_k.map(|count| ("top_k".to_owned(), count.clone())));
            let request = VirtualCall {
                name: call.tool_name,
                arguments: Some(&arguments),
                auth: Some(call.auth),
                raw_headers: &ops.context.raw_headers,
                client_ip: call.client_ip,
                mcp_proxy_mode: false,
                start_time: Utc::now().fixed_offset(),
            };
            dispatch_virtual_mcp_tool(tools, ops, request).await
        }
        Action::Tool(call) => {
            let input = VirtualToolCall {
                tool_name: call.tool_name,
                arguments: &convert(call.arguments)?,
                logging: Some(call.log.logging()),
            };
            let result = tools.tool_call(input).await;
            result.map(Some).map_err(VirtualError::Handler)
        }
    };
    response.map_err(|error| match error {
        VirtualError::Handler(handler) => Failure::from(handler),
        other @ (VirtualError::Build(_) | VirtualError::Log(_) | VirtualError::MissingAuth) => {
            failure(other)
        }
    })
}

impl From<SearchHandlerError> for Failure {
    fn from(handler: SearchHandlerError) -> Self {
        if let SearchHandlerError::Port(port) = &handler
            && let Some(error) = port.gateway.as_deref()
        {
            match error {
                GatewayError::Execution(source) => return Self::from(source.as_ref()),
                GatewayError::Http { status, detail } => {
                    return Self::Http {
                        status: *status,
                        detail: detail.clone(),
                        headers: BTreeMap::new(),
                    };
                }
                GatewayError::Guardrail(hook) => return Self::from(hook.clone()),
                GatewayError::UpstreamAuth(challenge) => {
                    return Self::UpstreamAuth(challenge.clone());
                }
                GatewayError::Mcp { .. } | GatewayError::Other { .. } => {}
            }
        }
        Self::Http {
            status: handler.status_code().as_u16(),
            detail: JsonValue::String(handler.detail()),
            headers: BTreeMap::new(),
        }
    }
}
