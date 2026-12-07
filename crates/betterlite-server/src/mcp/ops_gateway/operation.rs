use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::mcp_client_resources::types::GetPromptRequestParams;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::contracts::{AuthorizedToolCall, ProgressCallback};
use chrono::{DateTime, FixedOffset};
use url::Url;

use crate::mcp::hook_payloads::{GuardrailContext, ToolArguments};
use crate::mcp::ops_execution::types::RequestData;

// LiteLLM's GatewayOperation union: the Python overloads become one enum and execute matches on it
pub enum GatewayOperation {
    Discover,
    Authorized(AuthorizedCall),
    ListTools,
    CallTool(CallToolParams),
    ListPrompts,
    GetPrompt(GetPromptRequestParams),
    ListResources,
    ListResourceTemplates,
    ReadResource(Url),
}

pub struct CallToolParams {
    pub name: String,
    pub arguments: Option<ToolArguments>,
}

// LiteLLM's AuthorizedToolCall, with the wire JSON already decoded into the execution types
pub struct AuthorizedCall {
    pub name: String,
    pub arguments: ToolArguments,
    pub allowed_mcp_servers: Vec<MCPServer>,
    pub start_time: DateTime<FixedOffset>,
    pub host_progress_callback: Option<Arc<dyn ProgressSink>>,
    pub guardrail_context: Option<GuardrailContext>,
    pub logging_data: RequestData,
}

// The transport's progress callback: LiteLLM types it as a callable, Rust as a Send object the call may await
#[async_trait]
pub trait ProgressSink: Send + Sync {
    async fn report(&self, progress: f64, total: Option<f64>);
}

#[async_trait]
impl<Callback> ProgressSink for Callback
where
    Callback: ProgressCallback + Send + Sync + 'static,
{
    async fn report(&self, progress: f64, total: Option<f64>) {
        ProgressCallback::report(self, progress, total).await;
    }
}

impl AuthorizedCall {
    // B8190 hands the handler its wire shape, so the JSON members become the execution types here
    pub fn from_wire<Callback>(
        call: AuthorizedToolCall<Callback>,
    ) -> Result<Self, serde_json::Error>
    where
        Callback: ProgressCallback + Send + Sync + 'static,
    {
        let host_progress_callback: Option<Arc<dyn ProgressSink>> =
            match call.host_progress_callback {
                Some(callback) => Some(Arc::new(callback)),
                None => None,
            };
        Ok(Self {
            name: call.name,
            arguments: serde_json::from_value(serde_json::to_value(&call.arguments)?)?,
            allowed_mcp_servers: call.allowed_mcp_servers,
            start_time: call.start_time.fixed_offset(),
            host_progress_callback,
            guardrail_context: match &call.guardrail_context {
                Some(context) => Some(serde_json::from_value(serde_json::to_value(context)?)?),
                None => None,
            },
            logging_data: serde_json::from_value(serde_json::to_value(&call.logging_data)?)?,
        })
    }
}
