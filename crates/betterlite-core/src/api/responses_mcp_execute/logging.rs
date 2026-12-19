use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_models::decisions::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::api::request_destination::RequestData;

use super::error::ExecuteError;

#[derive(Debug, Default, Clone)]
pub struct LogRequest {
    pub data: RequestData,
    pub start: Option<DateTime<Utc>>,
    pub route: &'static str,
}

#[async_trait]
pub trait ExecutionLog: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
    fn new_call_id(&self) -> String;
    async fn initialize(
        &self,
        request: &LogRequest,
    ) -> Result<Option<Box<dyn ToolLog>>, ExecuteError>;
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolMetadata {
    pub name: String,
    pub arguments: BTreeMap<String, Json>,
    pub namespaced_tool_name: String,
    #[serde(flatten)]
    pub server: ServerMetadata,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ServerMetadata {
    #[serde(
        rename = "mcp_server_name",
        alias = "server_name",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<String>,
    #[serde(
        rename = "mcp_server_logo_url",
        alias = "logo_url",
        skip_serializing_if = "Option::is_none"
    )]
    pub logo_url: Option<String>,
    #[serde(
        rename = "mcp_server_cost_info",
        skip_serializing_if = "Option::is_none"
    )]
    pub cost_info: Option<Json>,
}

#[async_trait]
pub trait ToolLog: Send + Sync {
    fn model_call_details(&self) -> RequestData;
    fn set_tool_metadata(&self, metadata: ToolMetadata);
    async fn pre_call(&self, request: &LogRequest) -> Result<(), ExecuteError>;
    async fn post_call(&self, result: &CallToolResult) -> Result<(), ExecuteError>;
    async fn post_mcp_tool_call(
        &self,
        result: CallToolResult,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<CallToolResult, ExecuteError>;
    async fn success(
        &self,
        result: &CallToolResult,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<(), ExecuteError>;
}
