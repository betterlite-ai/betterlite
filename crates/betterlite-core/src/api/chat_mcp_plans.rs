use std::error::Error as StdError;
use std::time::{Duration, SystemTimeError};

use betterlite_context::call_context::{CallContext, CallState};
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::mcp_tool_to_openai;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Json as ToolJson;
use indexmap::IndexMap;
use thiserror::Error;
use tokio::time::error::Elapsed;
use tokio::time::timeout;

use crate::api::api_boundaries::{ApiBoundariesInput, ApiLimitError, ItemsBoundary, JsonBoundary};
use crate::api::responses_mcp_discovery::McpToolListing;
use crate::api::responses_mcp_discovery::error::ResponsesMcpDiscoveryError;
use crate::api::responses_mcp_discovery::records::{
    ResponsesMcpDiscoveryInput, ResponsesMcpDiscoveryResult,
};
use crate::api::responses_mcp_discovery::service::ResponsesMcpDiscovery;
use crate::api::responses_mcp_selection::ports::{
    McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource,
};
use crate::api::responses_mcp_selection::served::served_mcp_path_names;
use crate::api::responses_mcp_selection::tools::{McpToolConfig, split_mcp_tools};
use crate::api::responses_mcp_tool_selection::should_auto_execute_tools;

use self::records::{CallMode, ChatMcpPlansInput, ChatMcpPlansResult, InitialCall, PlannedTool};

pub mod metadata;
pub mod records;
mod tests;
mod tests_support;

pub struct ChatMcpPlans<Listing, Permissions, Registry, Catalog> {
    pub discovery: ResponsesMcpDiscovery<Listing, Permissions, Registry>,
    pub catalog: Catalog,
    pub timeout: Duration,
}

#[derive(Debug, Error)]
pub enum ChatMcpPlanError<PortFailure>
where
    PortFailure: StdError + Send + Sync + 'static,
{
    #[error(transparent)]
    Limit(#[from] ApiLimitError),
    #[error(transparent)]
    Discovery(#[from] ResponsesMcpDiscoveryError<PortFailure>),
    #[error("MCP preparation exceeded the request deadline")]
    Timeout {
        #[source]
        source: Option<Elapsed>,
    },
    #[error("MCP request deadline has expired")]
    Expired(#[from] SystemTimeError),
}

impl<Listing, Permissions, Registry, Catalog> ChatMcpPlans<Listing, Permissions, Registry, Catalog>
where
    Listing: McpToolListing,
    Permissions: ToolsetPermissionSource,
    Registry: McpServerRegistry,
    Catalog: ToolsetCatalog,
{
    pub async fn prepare<Metadata, Client>(
        &self,
        input: &ChatMcpPlansInput<Listing::Auth>,
        context: &CallContext<'_, Metadata, Client>,
        boundary: JsonBoundary,
    ) -> Result<ChatMcpPlansResult<Listing::Auth>, ChatMcpPlanError<Listing::Error>>
    where
        Metadata: Sync,
        Client: Sync,
    {
        self.discovery
            .limits
            .check(ApiBoundariesInput::Json(boundary))?;
        for count in [
            input.messages.len(),
            input.tools.as_ref().map_or(0, Vec::len),
            input.mock_tool_calls.as_ref().map_or(0, Vec::len),
        ] {
            self.discovery
                .limits
                .check(ApiBoundariesInput::Items(ItemsBoundary {
                    known_count: count,
                }))?;
        }
        let state = *context.view().state;
        let wait = match state.deadline {
            Some(deadline) => deadline
                .duration_since(state.billing_time)?
                .min(self.timeout),
            None => self.timeout,
        };
        if wait.is_zero() {
            return Err(ChatMcpPlanError::Timeout { source: None });
        }
        timeout(wait, self.prepare_tools(input, state))
            .await
            .map_err(|source| ChatMcpPlanError::Timeout {
                source: Some(source),
            })?
    }

    async fn prepare_tools(
        &self,
        input: &ChatMcpPlansInput<Listing::Auth>,
        state: CallState,
    ) -> Result<ChatMcpPlansResult<Listing::Auth>, ChatMcpPlanError<Listing::Error>> {
        let tools = input.tools.as_deref().unwrap_or_default();
        let settings = &self.discovery.settings.tags;
        let policy = PrefixPolicy {
            separator: settings.separator.clone(),
            short_prefix_enabled: settings.short_prefix_enabled,
        };
        let served =
            served_mcp_path_names(tools, &self.discovery.registry, &self.catalog, &policy).await;
        let split = split_mcp_tools(tools, &served.names);
        let mut plan = direct(input, state);
        plan.diagnostics = served.diagnostics;
        if split.gateway_tools.is_empty() {
            return Ok(plan);
        }
        let automatic = auto_execute(&split.gateway_tools);
        let discovered = self.discover(input, split.gateway_tools).await?;
        self.discovery
            .limits
            .check(ApiBoundariesInput::Items(ItemsBoundary {
                known_count: discovered
                    .tools
                    .len()
                    .saturating_add(split.other_tools.len()),
            }))?;
        Ok(finish_plan(plan, discovered, split.other_tools, automatic))
    }
    async fn discover(
        &self,
        input: &ChatMcpPlansInput<Listing::Auth>,
        gateway_tools: Vec<McpToolConfig>,
    ) -> Result<
        ResponsesMcpDiscoveryResult<Listing::Auth>,
        ResponsesMcpDiscoveryError<Listing::Error>,
    > {
        let mut request = input.request.clone();
        request.model = Some(input.model.clone());
        self.discovery
            .discover(&ResponsesMcpDiscoveryInput {
                request,
                tools: input.tools.clone().unwrap_or_default(),
                gateway_tools,
                permission_context: input.permission_context.clone(),
            })
            .await
    }
}

fn direct<Auth>(input: &ChatMcpPlansInput<Auth>, state: CallState) -> ChatMcpPlansResult<Auth>
where
    Auth: Clone,
{
    ChatMcpPlansResult {
        initial: InitialCall {
            model: input.model.clone(),
            messages: input.messages.clone(),
            tools: input
                .tools
                .as_ref()
                .map(|tools| tools.iter().cloned().map(PlannedTool::Native).collect()),
            stream: input.stream,
            skip_mcp_handler: true,
            mock_tool_calls: input.mock_tool_calls.clone(),
            parameters: input.parameters.clone(),
        },
        request: input.request.clone(),
        follow_up: None,
        mode: CallMode::Direct,
        openai_tools: Vec::new(),
        discovery: None,
        call_state: state,
        diagnostics: Vec::new(),
    }
}

fn finish_plan<Auth>(
    mut plan: ChatMcpPlansResult<Auth>,
    discovered: ResponsesMcpDiscoveryResult<Auth>,
    native: Vec<McpToolConfig>,
    automatic: bool,
) -> ChatMcpPlansResult<Auth> {
    plan.openai_tools = discovered.tools.iter().map(mcp_tool_to_openai).collect();
    let mut tools: Vec<PlannedTool> = plan
        .openai_tools
        .iter()
        .cloned()
        .map(PlannedTool::Discovered)
        .collect();
    tools.extend(native.into_iter().map(PlannedTool::Native));
    plan.initial.tools = (!tools.is_empty()).then_some(tools);
    plan.initial.parameters.shift_remove("acompletion");
    if automatic {
        plan.mode = CallMode::Execute;
        let mut follow_up = plan.initial.clone();
        follow_up.mock_tool_calls = None;
        plan.follow_up = Some(follow_up);
    } else {
        plan.mode = CallMode::Metadata;
    }
    plan.diagnostics
        .extend(discovered.diagnostics.iter().cloned());
    plan.discovery = Some(discovered);
    plan
}

fn auto_execute(tools: &[McpToolConfig]) -> bool {
    let approvals = tools
        .iter()
        .map(|tool| {
            let approval = tool
                .extra
                .get("require_approval")
                .and_then(ToolJson::as_str);
            Json::Object(IndexMap::from([(
                "require_approval".to_owned(),
                approval.map_or(Json::Null, |value| Json::Text(value.to_owned())),
            )]))
        })
        .collect::<Vec<_>>();
    should_auto_execute_tools(&approvals)
}
