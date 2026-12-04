use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use chrono::{DateTime, Utc};

use crate::api::request_principal_metadata::PrincipalFacts;
use crate::api::responses_parameters::mcp_headers::McpHeaders;

use super::logging::{LogRequest, ToolLog};

pub struct CallContext {
    pub auth: Option<UserAPIKeyAuth>,
    pub principal: PrincipalFacts,
    pub call_id: Option<String>,
    pub trace_id: Option<String>,
    pub tags: Vec<String>,
    pub guardrail_context: BTreeMap<String, Json>,
    pub proxy_logging: bool,
    pub key_header_name: Option<String>,
    pub upstream_header_names: Vec<String>,
}

pub struct ToolRequest<'call> {
    pub server_name: &'call str,
    pub name: &'call str,
    pub arguments: &'call BTreeMap<String, Json>,
    pub headers: &'call McpHeaders,
    pub context: &'call CallContext,
    pub request_data: &'call LogRequest,
    pub logger: Option<&'call dyn ToolLog>,
}

pub(super) struct PreparedCall {
    pub name: String,
    pub call_id: Option<String>,
    pub server_name: String,
    pub arguments: BTreeMap<String, Json>,
    pub sanitized_name: String,
    pub server: Option<MCPServer>,
    pub start: DateTime<Utc>,
}
