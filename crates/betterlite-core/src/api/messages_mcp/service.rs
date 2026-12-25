use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;

use crate::api::api_boundaries::{ApiBoundariesInput, ApiLimits, ItemsBoundary};
use crate::api::messages_fake_stream::MessagesFakeStream;
use crate::api::messages_native_call::records::McpExpansionCall;
use crate::api::messages_native_execute::entry::MessagesEntryResult;
use crate::api::request_model_overrides::diagnostics::DiagnosticLevel;
use crate::api::responses_mcp_discovery::McpToolListing;
use crate::api::responses_mcp_discovery::records::{
    ResponsesMcpDiscoveryInput, ResponsesMcpDiscoveryResult,
};
use crate::api::responses_mcp_discovery::service::ResponsesMcpDiscovery;
use crate::api::responses_mcp_execute::records::CallContext;
use crate::api::responses_mcp_execute::{ResponsesMcpExecute, ResponsesMcpExecuteInput};
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_selection::ports::{
    McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource,
};
use crate::api::responses_mcp_selection::records::{
    ResponsesMcpSelectionInput, ResponsesMcpSelectionResult, SelectionDiagnostic,
};
use crate::api::responses_mcp_selection::selection::ResponsesMcpSelection;
use crate::api::responses_mcp_selection::tools::McpToolConfig;
use crate::api::responses_mcp_tool_selection::{McpToolCall, should_auto_execute_tools};
use crate::api::responses_parameters::mcp_headers::McpHeaders;

use super::context::call_context;
use super::conversation;
use super::entry::entry_request;
use super::error::MessagesMcpError;
use super::seams::MessagesMcpCalls;
use super::tools::{encoded, parse_tools, tool_definitions};
use super::{MAX_MCP_TOOL_USE_ITERATIONS, MessagesMcpBody, MessagesMcpInput, MessagesMcpResult};

// The expansion over B948's selector, B949's discovery and B950's executor.
pub struct MessagesMcp<'service, Registry, Catalog, Permissions, Listing> {
    pub selection: &'service ResponsesMcpSelection<Registry, Catalog, Permissions>,
    pub discovery: &'service ResponsesMcpDiscovery<Listing, Permissions, Registry>,
    pub execute: &'service ResponsesMcpExecute<'service>,
    pub calls: &'service dyn MessagesMcpCalls,
    pub limits: ApiLimits,
}

// one round's inputs: the forwarded call, its tool list, and B950's routing and logging facts
struct Expansion<'round> {
    call: &'round McpExpansionCall,
    tools: Option<Vec<Json>>,
    tool_server_map: &'round BTreeMap<String, String>,
    headers: &'round McpHeaders,
    context: &'round CallContext,
}

impl<Registry, Catalog, Permissions, Listing>
    MessagesMcp<'_, Registry, Catalog, Permissions, Listing>
where
    Registry: McpServerRegistry,
    Catalog: ToolsetCatalog,
    Permissions: ToolsetPermissionSource,
    Listing: McpToolListing<Auth = UserAPIKeyAuth>,
{
    pub async fn run(
        &self,
        input: &MessagesMcpInput,
    ) -> Result<MessagesMcpResult, MessagesMcpError<Listing::Error>> {
        let configs = parse_tools(input.call.call.tools.as_deref())?;
        let selection_input = ResponsesMcpSelectionInput {
            tools: configs.clone(),
            fetched_tools: Vec::new(),
            allowed_servers: Vec::new(),
            resolved_toolset_ids: Vec::new(),
            resolved_mcp_servers: Vec::new(),
            permission_context: input.permission_context.clone(),
            parent_request: None,
        };
        let selected = self.selection.select(&selection_input).await?;
        if selected.split.gateway_tools.is_empty() {
            return self.pass_through(input, selected).await;
        }
        Box::pin(self.expand(input, &configs, selected)).await
    }

    async fn pass_through(
        &self,
        input: &MessagesMcpInput,
        selected: ResponsesMcpSelectionResult,
    ) -> Result<MessagesMcpResult, MessagesMcpError<Listing::Error>> {
        let call = &input.call.call;
        let tools = call.tools.clone().filter(|tools| !tools.is_empty());
        let messages = conversation::MessageList {
            caller: call.messages.clone(),
            generated: Vec::new(),
        };
        let body = self
            .call_entry(&input.call, &messages, tools, call.stream)
            .await?;
        Ok(MessagesMcpResult {
            body,
            diagnostics: selected.diagnostics,
        })
    }

    async fn expand(
        &self,
        input: &MessagesMcpInput,
        configs: &[McpToolConfig],
        selected: ResponsesMcpSelectionResult,
    ) -> Result<MessagesMcpResult, MessagesMcpError<Listing::Error>> {
        let discovered = Box::pin(self.discover(input, configs, &selected)).await?;
        let mut diagnostics = selected.diagnostics;
        diagnostics.extend(discovered.diagnostics);
        let tools = tool_definitions(&discovered.tools, &selected.split.other_tools)?;
        // _should_auto_execute_tools reads only require_approval; authorization and headers never leave SecretValue
        let references = selected
            .split
            .gateway_tools
            .iter()
            .map(|tool| encoded(&tool.extra))
            .collect::<Result<Vec<Json>, MessagesMcpError<Listing::Error>>>()?;
        if !should_auto_execute_tools(&references) {
            let call = &input.call;
            let messages = conversation::MessageList {
                caller: call.call.messages.clone(),
                generated: Vec::new(),
            };
            let body = self
                .call_entry(call, &messages, tools, call.call.stream)
                .await?;
            return Ok(MessagesMcpResult { body, diagnostics });
        }
        let context = call_context(&discovered.context, input);
        let expansion = Expansion {
            call: &input.call,
            tools,
            tool_server_map: &discovered.tool_server_map,
            headers: &discovered.context.headers,
            context: &context,
        };
        self.tool_loop(expansion, input.call.call.messages.clone(), diagnostics)
            .await
    }

    async fn discover(
        &self,
        input: &MessagesMcpInput,
        configs: &[McpToolConfig],
        selected: &ResponsesMcpSelectionResult,
    ) -> Result<ResponsesMcpDiscoveryResult<UserAPIKeyAuth>, MessagesMcpError<Listing::Error>> {
        let mut request = input.discovery.clone();
        request.model = Some(input.call.call.model.clone());
        let discovery_input = ResponsesMcpDiscoveryInput {
            request,
            tools: configs.to_vec(),
            gateway_tools: selected.split.gateway_tools.clone(),
            permission_context: input.permission_context.clone(),
        };
        Ok(self.discovery.discover(&discovery_input).await?)
    }

    async fn tool_loop(
        &self,
        expansion: Expansion<'_>,
        caller_messages: Vec<Json>,
        mut diagnostics: Vec<SelectionDiagnostic>,
    ) -> Result<MessagesMcpResult, MessagesMcpError<Listing::Error>> {
        let messages = conversation::MessageList {
            caller: caller_messages,
            generated: Vec::new(),
        };
        let first = self
            .call_response(expansion.call, &messages, expansion.tools.clone())
            .await?;
        let (response, rounds) = self.run_rounds(&expansion, messages, first).await?;
        if rounds == MAX_MCP_TOOL_USE_ITERATIONS {
            diagnostics.push(cap_diagnostic(&expansion.call.call.model));
        }
        let body = if expansion.call.call.stream {
            MessagesMcpBody::Stream(Box::new(MessagesFakeStream::new(&response)?))
        } else {
            MessagesMcpBody::Response(response)
        };
        Ok(MessagesMcpResult { body, diagnostics })
    }

    // the rounds mcp_handler.py runs after the first response, ending on the response it returns
    async fn run_rounds(
        &self,
        expansion: &Expansion<'_>,
        mut messages: conversation::MessageList,
        mut response: Json,
    ) -> Result<(Json, usize), MessagesMcpError<Listing::Error>> {
        let mut rounds: usize = 0;
        while rounds < MAX_MCP_TOOL_USE_ITERATIONS {
            if conversation::stop_reason(&response) != Some(conversation::TOOL_USE) {
                break;
            }
            let calls = conversation::tool_use_calls(&response);
            if calls.is_empty() {
                break;
            }
            let results = self.tool_results(expansion, &calls).await?;
            if results.is_empty() {
                break;
            }
            messages
                .generated
                .push(conversation::assistant_message(&response));
            messages
                .generated
                .push(conversation::tool_result_message(&results));
            response = self
                .call_response(expansion.call, &messages, expansion.tools.clone())
                .await?;
            rounds = rounds.saturating_add(1);
        }
        Ok((response, rounds))
    }

    async fn tool_results(
        &self,
        expansion: &Expansion<'_>,
        calls: &[McpToolCall],
    ) -> Result<Vec<McpToolResult>, MessagesMcpError<Listing::Error>> {
        let executed = self
            .execute
            .execute(&ResponsesMcpExecuteInput {
                tool_server_map: expansion.tool_server_map,
                tool_calls: calls,
                headers: expansion.headers,
                context: expansion.context,
            })
            .await?;
        Ok(executed.tool_results)
    }

    async fn call_entry(
        &self,
        expansion: &McpExpansionCall,
        messages: &conversation::MessageList,
        tools: Option<Vec<Json>>,
        stream: bool,
    ) -> Result<MessagesMcpBody, MessagesMcpError<Listing::Error>> {
        let encoded = messages.encode()?;
        self.limits.check(ApiBoundariesInput::Items(ItemsBoundary {
            known_count: encoded.len(),
        }))?;
        if let Some(tool_list) = &tools {
            self.limits.check(ApiBoundariesInput::Items(ItemsBoundary {
                known_count: tool_list.len(),
            }))?;
        }
        let request = entry_request(expansion, encoded, tools, stream)?;
        match self.calls.call(request).await? {
            MessagesEntryResult::Response(response) => Ok(MessagesMcpBody::Response(response)),
            MessagesEntryResult::Stream(stream_body) => Ok(MessagesMcpBody::Stream(stream_body)),
            MessagesEntryResult::None => Err(MessagesMcpError::NoResult),
        }
    }

    // the loop's calls never stream, so a stream body here means the provider broke the contract
    async fn call_response(
        &self,
        expansion: &McpExpansionCall,
        messages: &conversation::MessageList,
        tools: Option<Vec<Json>>,
    ) -> Result<Json, MessagesMcpError<Listing::Error>> {
        let entry = self.call_entry(expansion, messages, tools, false).await?;
        let MessagesMcpBody::Response(response) = entry else {
            return Err(MessagesMcpError::UnexpectedStream);
        };
        Ok(response)
    }
}

fn cap_diagnostic(model: &str) -> SelectionDiagnostic {
    let message = format!(
        "MCP tool loop hit its {MAX_MCP_TOOL_USE_ITERATIONS} iteration cap for model {model}; returning the last response"
    );
    SelectionDiagnostic {
        level: DiagnosticLevel::Warning.as_str(),
        message,
    }
}
