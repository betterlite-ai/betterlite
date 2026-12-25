#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::mcp_toolset_storage::MCPToolset;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::decisions::Json;
use chrono::{DateTime, Utc};

use crate::api::messages_native_call::records::SKIP_MCP_KEY;
use crate::api::messages_native_execute::entry::{MessagesEntryRequest, MessagesEntryResult};
use crate::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use crate::api::request_destination::RequestData;
use crate::api::responses_mcp_discovery::{
    AllowedServersRequest, McpToolListing, ToolListingRequest, ToolsetLookup, ToolsetLookupRequest,
};
use crate::api::responses_mcp_execute::McpToolExecution;
use crate::api::responses_mcp_execute::error::ExecuteError;
use crate::api::responses_mcp_execute::logging::{ExecutionLog, LogRequest, ToolLog};
use crate::api::responses_mcp_execute::records::{CallContext, ToolRequest};
use crate::api::responses_mcp_selection::ports::{
    McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource,
};

use super::super::seams::MessagesMcpCalls;

const CONTAINER_KEY: &str = "container";

#[derive(Debug, Clone, PartialEq)]
pub(super) struct CallView {
    pub(super) model: String,
    pub(super) max_tokens: i64,
    pub(super) messages: Vec<Json>,
    pub(super) tools: Option<Vec<Json>>,
    pub(super) stream: bool,
    pub(super) temperature: Option<Json>,
    pub(super) metadata: Option<Json>,
    pub(super) container: Option<Json>,
    pub(super) skip_mcp: Option<Json>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Effect {
    pub(super) server_name: String,
    pub(super) name: String,
    pub(super) arguments: BTreeMap<String, Json>,
    pub(super) guardrail_context: BTreeMap<String, Json>,
}

pub(super) struct Harness {
    replies: Mutex<VecDeque<Json>>,
    calls: Mutex<Vec<CallView>>,
    effects: Mutex<Vec<Effect>>,
    failures: Mutex<usize>,
    pub(super) servers: Vec<MCPServer>,
    pub(super) result: CallToolResult,
    pub(super) status: Option<u16>,
}

impl Harness {
    pub(super) fn new(servers: Vec<MCPServer>, result: CallToolResult, replies: Vec<Json>) -> Self {
        Self {
            replies: Mutex::new(VecDeque::from(replies)),
            calls: Mutex::new(Vec::new()),
            effects: Mutex::new(Vec::new()),
            failures: Mutex::new(0),
            servers,
            result,
            status: None,
        }
    }

    pub(super) fn calls(&self) -> Vec<CallView> {
        lock(&self.calls).clone()
    }

    pub(super) fn effects(&self) -> Vec<Effect> {
        lock(&self.effects).clone()
    }

    pub(super) fn failures(&self) -> usize {
        *lock(&self.failures)
    }
}

#[async_trait]
impl MessagesMcpCalls for Harness {
    async fn call(
        &self,
        request: MessagesEntryRequest,
    ) -> Result<MessagesEntryResult, MessagesExecuteError> {
        let view = CallView {
            model: request.model,
            max_tokens: request.max_tokens,
            messages: request.messages,
            tools: request.tools,
            stream: request.stream.unwrap_or(false),
            temperature: request.temperature,
            metadata: request.metadata,
            container: request.kwargs.get(CONTAINER_KEY).cloned(),
            skip_mcp: request.kwargs.get(SKIP_MCP_KEY).cloned(),
        };
        lock(&self.calls).push(view);
        let scripted = lock(&self.replies).pop_front();
        scripted.map_or_else(
            || {
                Err(MessagesExecuteError::Raised(Box::new(RaisedException {
                    class: "Unscripted".to_owned(),
                    message: "the harness ran out of scripted replies".to_owned(),
                    status: None,
                    kind: None,
                    param: None,
                    code: None,
                })))
            },
            |reply| Ok(MessagesEntryResult::Response(reply)),
        )
    }
}

#[async_trait]
impl McpToolExecution for Harness {
    async fn get_mcp_server_by_name(&self, name: &str) -> Result<Option<MCPServer>, ExecuteError> {
        Ok(self
            .servers
            .iter()
            .find(|server| answers_to(server, name))
            .cloned())
    }

    async fn get_server_from_tool_name(
        &self,
        _name: &str,
    ) -> Result<Option<MCPServer>, ExecuteError> {
        Ok(None)
    }

    async fn resolve_display_name(
        &self,
        name: &str,
        _server: &MCPServer,
    ) -> Result<String, ExecuteError> {
        Ok(name.to_owned())
    }

    async fn call_tool(&self, call: &ToolRequest<'_>) -> Result<CallToolResult, ExecuteError> {
        lock(&self.effects).push(Effect {
            server_name: call.server_name.to_owned(),
            name: call.name.to_owned(),
            arguments: call.arguments.clone(),
            guardrail_context: call.context.guardrail_context.clone(),
        });
        self.status.map_or_else(
            || Ok(self.result.clone()),
            |status| Err(ExecuteError::Http { status }),
        )
    }

    async fn post_mcp_call_hook(
        &self,
        _data: &RequestData,
        _context: &CallContext,
        response: CallToolResult,
    ) -> Result<CallToolResult, ExecuteError> {
        Ok(response)
    }

    async fn post_call_failure_hook(
        &self,
        _call: &LogRequest,
        _context: &CallContext,
        _failure: &ExecuteError,
        _traceback_limit: i64,
    ) -> Result<(), ExecuteError> {
        let mut count = lock(&self.failures);
        *count = count.saturating_add(1);
        drop(count);
        Ok(())
    }
}

#[async_trait]
impl ExecutionLog for Harness {
    fn now(&self) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH
    }

    fn new_call_id(&self) -> String {
        "harness-call".to_owned()
    }

    async fn initialize(
        &self,
        _request: &LogRequest,
    ) -> Result<Option<Box<dyn ToolLog>>, ExecuteError> {
        Ok(None)
    }
}

pub(super) struct TestListing {
    fetched: Vec<McpTool>,
    allowed: Vec<MCPServer>,
}

impl TestListing {
    pub(super) fn new(fetched: Vec<McpTool>, allowed: Vec<MCPServer>) -> Self {
        Self { fetched, allowed }
    }
}

#[async_trait]
impl McpToolListing for TestListing {
    type Auth = UserAPIKeyAuth;
    type Error = ScriptError;

    fn has_database(&self) -> bool {
        false
    }

    async fn list_tools(
        &self,
        _request: &ToolListingRequest<'_, UserAPIKeyAuth>,
    ) -> Result<Vec<McpTool>, ScriptError> {
        Ok(self.fetched.clone())
    }

    async fn allowed_servers(
        &self,
        _request: &AllowedServersRequest<'_, UserAPIKeyAuth>,
    ) -> Result<Vec<MCPServer>, ScriptError> {
        Ok(self.allowed.clone())
    }

    async fn lookup_toolset(
        &self,
        _request: &ToolsetLookupRequest<'_, UserAPIKeyAuth>,
    ) -> Result<ToolsetLookup, ScriptError> {
        Ok(ToolsetLookup::Missing)
    }
}

pub(super) struct TestCatalog;

#[async_trait]
impl ToolsetCatalog for TestCatalog {
    type Error = ScriptError;

    fn has_database(&self) -> bool {
        false
    }

    async fn toolset_by_name_cached(&self, _name: &str) -> Result<Option<MCPToolset>, ScriptError> {
        Ok(None)
    }
}

pub(super) struct TestPermissions;

#[async_trait]
impl ToolsetPermissionSource for TestPermissions {
    type Error = ScriptError;

    async fn resolve_toolset_permissions(
        &self,
        _toolset_ids: &[String],
    ) -> Result<BTreeMap<String, Vec<String>>, ScriptError> {
        Ok(BTreeMap::new())
    }
}

pub(super) struct TestRegistry {
    servers: Vec<MCPServer>,
}

impl TestRegistry {
    pub(super) fn new(servers: Vec<MCPServer>) -> Self {
        Self { servers }
    }
}

impl McpServerRegistry for TestRegistry {
    fn registered_servers(&self) -> Vec<MCPServer> {
        self.servers.clone()
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the test port failed")]
pub(super) struct ScriptError;

fn answers_to(server: &MCPServer, name: &str) -> bool {
    let fields = &server.fields;
    fields.alias.as_deref() == Some(name)
        || fields.server_name.as_deref() == Some(name)
        || fields.name == name
}

pub(super) fn json(source: &str) -> Json {
    serde_json::from_str(source).expect("the fixture is valid JSON")
}

pub(super) fn server(source: &str) -> MCPServer {
    serde_json::from_str(source).expect("the fixture is a registered server")
}

pub(super) fn tool(source: &str) -> McpTool {
    serde_json::from_str(source).expect("the fixture is an MCP tool")
}

pub(super) fn tool_result(source: &str) -> CallToolResult {
    serde_json::from_str(source).expect("the fixture is a tool result")
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => PoisonError::into_inner(poisoned),
    }
}
