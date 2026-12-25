#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::api::request_destination::RequestData;
use async_trait::async_trait;
use betterlite_config::sections::responses_mcp_execute::Settings;
use betterlite_mcp::client::tools::result::{CallToolResult, ContentBlock, TextContent};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_prompts::arguments::json::Object;
use chrono::{DateTime, Utc};
use tokio::time::sleep;

use crate::api::api_boundaries::ApiLimits;
use crate::api::request_principal_metadata::PrincipalFacts;
use crate::api::responses_mcp_execute::error::ExecuteError;
use crate::api::responses_mcp_execute::logging::{ExecutionLog, LogRequest, ToolLog, ToolMetadata};
use crate::api::responses_mcp_execute::records::{CallContext, ToolRequest};
use crate::api::responses_mcp_execute::{McpToolExecution, ResponsesMcpExecute};
use crate::api::responses_parameters::mcp_headers::McpHeaders;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fault {
    None,
    NoLogger,
    Initialize,
    Pre,
    Post,
    Callback,
    Success,
    Hook,
    FailureHook,
    Pii,
    Guardrail,
    Transport,
    Slow,
}

pub(super) struct Script {
    pub(super) events: Arc<Mutex<Vec<String>>>,
    pub(super) response: CallToolResult,
    pub(super) denied: bool,
    pub(super) fault: Fault,
    pub(super) server: Option<MCPServer>,
    pub(super) resolved: String,
    pub(super) metadata: Arc<Mutex<Vec<ToolMetadata>>>,
    pub(super) requests: Mutex<Vec<LogRequest>>,
    pub(super) hook_data: Mutex<Vec<RequestData>>,
    pub(super) received_headers: Mutex<Vec<McpHeaders>>,
    pub(super) successes: Arc<Mutex<Vec<CallToolResult>>>,
}

pub(super) fn scripted(response: &str) -> Script {
    Script {
        events: Arc::new(Mutex::new(Vec::new())),
        response: serde_json::from_str(response).unwrap(),
        denied: false,
        fault: Fault::NoLogger,
        server: None,
        resolved: "server-tool".to_owned(),
        metadata: Arc::new(Mutex::new(Vec::new())),
        requests: Mutex::new(Vec::new()),
        received_headers: Mutex::new(Vec::new()),
        hook_data: Mutex::new(Vec::new()),
        successes: Arc::new(Mutex::new(Vec::new())),
    }
}

impl Script {
    pub(super) fn service(&self) -> ResponsesMcpExecute<'_> {
        ResponsesMcpExecute {
            port: self,
            logging: self,
            settings: Settings::default(),
            limits: ApiLimits::default(),
            prefixes: PrefixPolicy::default(),
            timeout: Duration::from_secs(2),
        }
    }
}

#[async_trait]
impl McpToolExecution for Script {
    async fn get_mcp_server_by_name(&self, name: &str) -> Result<Option<MCPServer>, ExecuteError> {
        self.events.lock().unwrap().push(format!("lookup:{name}"));
        Ok(self.server.clone())
    }
    async fn get_server_from_tool_name(
        &self,
        name: &str,
    ) -> Result<Option<MCPServer>, ExecuteError> {
        self.events.lock().unwrap().push(format!("fallback:{name}"));
        Ok(None)
    }
    async fn resolve_display_name(
        &self,
        name: &str,
        _server: &MCPServer,
    ) -> Result<String, ExecuteError> {
        self.events.lock().unwrap().push(format!("resolve:{name}"));
        Ok(self.resolved.clone())
    }
    async fn call_tool(&self, call: &ToolRequest<'_>) -> Result<CallToolResult, ExecuteError> {
        self.events.lock().unwrap().push(format!(
            "call:{}:{}:{}",
            call.server_name,
            call.name,
            serde_json::to_string(call.arguments).unwrap()
        ));
        self.requests
            .lock()
            .unwrap()
            .push(call.request_data.clone());
        self.received_headers
            .lock()
            .unwrap()
            .push(call.headers.clone());
        if self.fault == Fault::Slow {
            sleep(Duration::from_secs(3)).await;
        }
        if self.fault == Fault::Pii {
            return Err(ExecuteError::Pii {
                entity: "email".to_owned(),
                guardrail: "privacy".to_owned(),
            });
        }
        if self.fault == Fault::Guardrail {
            return Err(ExecuteError::Guardrail {
                guardrail: "privacy".to_owned(),
            });
        }
        if self.fault == Fault::Transport {
            return Err(ExecuteError::Transport {
                source: io::Error::other("secret-value"),
            });
        }
        if self.denied {
            Err(ExecuteError::Http { status: 403 })
        } else {
            Ok(self.response.clone())
        }
    }
    async fn post_mcp_call_hook(
        &self,
        data: &RequestData,
        _context: &CallContext,
        response: CallToolResult,
    ) -> Result<CallToolResult, ExecuteError> {
        self.hook_data.lock().unwrap().push(data.clone());
        self.events.lock().unwrap().push("post".to_owned());
        if self.fault == Fault::Hook {
            Err(ExecuteError::Http { status: 403 })
        } else {
            Ok(response)
        }
    }
    async fn post_call_failure_hook(
        &self,
        call: &LogRequest,
        _context: &CallContext,
        _failure: &ExecuteError,
        traceback_limit: i64,
    ) -> Result<(), ExecuteError> {
        self.events
            .lock()
            .unwrap()
            .push(format!("failure:{}:{traceback_limit}", call.route));
        if self.fault == Fault::FailureHook {
            Err(ExecuteError::Logging)
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl ExecutionLog for Script {
    fn now(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(1, 0).unwrap()
    }
    fn new_call_id(&self) -> String {
        "log-call".to_owned()
    }
    async fn initialize(
        &self,
        request: &LogRequest,
    ) -> Result<Option<Box<dyn ToolLog>>, ExecuteError> {
        self.events.lock().unwrap().push("initialize".to_owned());
        if self.fault == Fault::Initialize {
            return Err(ExecuteError::Logging);
        }
        if self.fault == Fault::NoLogger {
            return Ok(None);
        }
        Ok(Some(Box::new(Logger {
            data: request.data.clone(),
            events: Arc::clone(&self.events),
            metadata: Arc::clone(&self.metadata),
            fault: self.fault,
            successes: Arc::clone(&self.successes),
        })))
    }
}

struct Logger {
    data: RequestData,
    events: Arc<Mutex<Vec<String>>>,
    metadata: Arc<Mutex<Vec<ToolMetadata>>>,
    fault: Fault,
    successes: Arc<Mutex<Vec<CallToolResult>>>,
}

impl Logger {
    fn record(&self, event: &str, failure: Fault) -> Result<(), ExecuteError> {
        self.events
            .lock()
            .map_err(|_poisoned| ExecuteError::Logging)?
            .push(event.to_owned());
        if self.fault == failure {
            Err(ExecuteError::Logging)
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl ToolLog for Logger {
    fn model_call_details(&self) -> RequestData {
        self.data.clone()
    }
    fn set_tool_metadata(&self, metadata: ToolMetadata) {
        self.metadata.lock().unwrap().push(metadata);
    }
    async fn pre_call(&self, request: &LogRequest) -> Result<(), ExecuteError> {
        assert!(request.data.contains_key("arguments"));
        self.record("pre", Fault::Pre)
    }
    async fn post_call(&self, _result: &CallToolResult) -> Result<(), ExecuteError> {
        self.record("log-post", Fault::Post)
    }
    async fn post_mcp_tool_call(
        &self,
        mut result: CallToolResult,
        _start: DateTime<Utc>,
        _end: DateTime<Utc>,
    ) -> Result<CallToolResult, ExecuteError> {
        self.record("callback", Fault::Callback)?;
        result.content = vec![ContentBlock::Text(TextContent {
            text: "rewritten".to_owned(),
            extra: Object::new(),
        })];
        Ok(result)
    }
    async fn success(
        &self,
        result: &CallToolResult,
        _start: DateTime<Utc>,
        _end: DateTime<Utc>,
    ) -> Result<(), ExecuteError> {
        self.successes.lock().unwrap().push(result.clone());
        self.record("success", Fault::Success)
    }
}

pub(super) fn context() -> CallContext {
    CallContext {
        auth: None,
        principal: PrincipalFacts::default(),
        call_id: None,
        trace_id: None,
        tags: Vec::new(),
        guardrail_context: BTreeMap::new(),
        proxy_logging: true,
        key_header_name: None,
        upstream_header_names: Vec::new(),
    }
}

pub(super) fn headers() -> McpHeaders {
    McpHeaders {
        auth_header: None,
        server_auth_headers: None,
        oauth2_headers: None,
        raw_headers: None,
    }
}
