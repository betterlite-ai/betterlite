use super::direct::{Invocation, execute};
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
use betterlite_core::api::responses_mcp_discovery::records::{
    DiscoveryRequest, DiscoverySettings, McpRequestContext,
};
use betterlite_core::api::responses_mcp_selection::records::SelectionSettings;
use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::hook_payloads::{GuardrailContext, ToolArguments};
use betterlite_server_mcp::mcp::ops_execution::types::Call;
use betterlite_server_mcp::mcp::ops_execution::virtual_dispatch::{
    VirtualCall, VirtualError, VirtualToolCall, VirtualTools as _, dispatch_virtual_mcp_tool,
};
use betterlite_server_mcp::mcp::ops_gateway::context::OperationContext;
use betterlite_server_mcp::mcp::search_handlers::types::{
    CallerScope, HandlerContext, McpRequestScope,
};
use chrono::Utc;
use std::{collections::BTreeMap, fmt::Display};
use tokio::sync::OnceCell;

fn failure<E: Display>(error: E) -> Failure {
    Failure::Internal {
        error_type: "MCPToolCallError".to_owned(),
        message: error.to_string(),
    }
}
#[async_trait]
impl ToolCallPorts for Ports {
    fn reject_client(&self, headers: &RawHeaders, auth: &Auth) -> Result<(), RestAccessError> {
        ToolListPorts::reject_client(self, headers, auth)
    }
    fn resolve_guardrail_context(&self, data: &Object) -> GuardrailContext {
        let settings = DiscoverySettings {
            header_name: self.scan.client_side_auth_header_name.clone(),
            tags: SelectionSettings::default(),
        };
        let resolved = convert::<_, DiscoveryRequest<serde::de::IgnoredAny>>(data)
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
        let input = Call::from(call);
        execute(self, Invocation::Direct(input)).await
    }
    async fn virtual_search(&self, call: VirtualSearchCall<'_>) -> Result<CallToolResult, Failure> {
        let context = gateway_context(call.auth, call.mcp, call.oauth2_headers, call.client_ip);
        dispatch(self, context, Action::Search(call))
            .await?
            .ok_or_else(|| failure("missing search reply"))
    }
    async fn virtual_tool_call(
        &self,
        call: VirtualToolCallRequest<'_>,
    ) -> Result<CallToolResult, Failure> {
        let context = gateway_context(call.auth, call.mcp, call.oauth2_headers, call.client_ip);
        dispatch(self, context, Action::Tool(call))
            .await?
            .ok_or_else(|| failure("missing tool reply"))
    }
}
impl<'call> From<ExecuteToolCall<'call>> for Call<'call> {
    fn from(input: ExecuteToolCall<'call>) -> Self {
        Self {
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
            root_path: "",
            scalar_root_path: "",
            guardrail_context: Some(input.guardrail_context),
            request_data: input.request_data,
            wire_compat: WireCompat::Legacy,
            start_time: input.start_time,
        }
    }
}
pub(super) enum Action<'a> {
    Search(VirtualSearchCall<'a>),
    Tool(VirtualToolCallRequest<'a>),
    Forward(VirtualCall<'a>),
}
pub(super) async fn dispatch(
    ports: &Ports,
    context: OperationContext,
    action: Action<'_>,
) -> Result<Option<CallToolResult>, Failure> {
    let (data, guardrails) = match &action {
        Action::Tool(call) => (call.request_data.clone(), Some(call.guardrail_context)),
        Action::Forward(_) | Action::Search(_) => (ToolArguments::new(), None),
    };
    let ops = Gateway {
        backend: ports,
        context,
        servers: OnceCell::new(),
        data,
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
    let auth = key_identity(key);
    let caller = CallerScope {
        user_id: auth.user_id,
        team_id: auth.team_id,
        role: auth.user_role,
        end_user_id: None,
        api_key_hash: None,
    };
    let tools = Virtual {
        context: HandlerContext {
            caller: &caller,
            ports: &subjects,
            scope: &McpRequestScope::default(),
            settings: &subjects.settings,
            operations: &ops,
        },
        guardrails,
    };
    invoke(&tools, &ops, action).await
}
async fn invoke(
    tools: &Virtual<'_>,
    ops: &Gateway<'_>,
    action: Action<'_>,
) -> Result<Option<CallToolResult>, Failure> {
    let mut args = ToolArguments::new();
    let result = match action {
        Action::Forward(call) => dispatch_virtual_mcp_tool(tools, ops, call).await,
        Action::Search(call) => {
            args.insert("query".to_owned(), Json::Text(call.query.to_owned()));
            args.extend(call.top_k.map(|k| ("top_k".to_owned(), k.clone())));
            let request = VirtualCall {
                name: call.tool_name,
                arguments: Some(&args),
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
            tools
                .tool_call(input)
                .await
                .map(Some)
                .map_err(VirtualError::Handler)
        }
    };
    result.map_err(|error| match error {
        VirtualError::Handler(handler) => Failure::Http {
            status: handler.status_code().as_u16(),
            detail: serde_json::json!(handler.to_string()),
            headers: BTreeMap::new(),
        },
        other @ (VirtualError::Log(_) | VirtualError::MissingAuth | VirtualError::Build(_)) => {
            failure(other)
        }
    })
}
