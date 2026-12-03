use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::mcp::server_admin::error::Issue;

// LiteLLM's Query(min_length=MCP_GATEWAY_SESSION_ID_PREFIX_LENGTH) bound
pub(crate) const SESSION_ID_PREFIX_MIN_LENGTH: usize = 8;

// types/mcp.py MCPGatewaySession: one live stateful session held by this proxy worker
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct MCPGatewaySession {
    pub(crate) session_id_prefix: String,
    #[serde(default)]
    pub(crate) client_name: Option<String>,
    #[serde(default)]
    pub(crate) client_version: Option<String>,
    #[serde(default)]
    pub(crate) user_id: Option<String>,
    #[serde(default)]
    pub(crate) user_email: Option<String>,
    #[serde(default)]
    pub(crate) key_alias: Option<String>,
    #[serde(default)]
    pub(crate) team_id: Option<String>,
    #[serde(default)]
    pub(crate) team_alias: Option<String>,
    #[serde(default)]
    pub(crate) client_ip: Option<String>,
    pub(crate) idle_seconds: f64,
    pub(crate) in_flight_requests: i64,
}

// types/mcp.py MCPGatewaySessionGroupCount: one label of the by_client or by_user grouping
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct MCPGatewaySessionGroupCount {
    #[serde(default)]
    pub(crate) label: Option<String>,
    pub(crate) count: i64,
}

// types/mcp.py MCPGatewaySessionsResponse: the worker's report, grouped by client and by user
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct MCPGatewaySessionsResponse {
    pub(crate) worker_pid: i64,
    pub(crate) total_sessions: i64,
    #[serde(default)]
    pub(crate) by_client: Vec<MCPGatewaySessionGroupCount>,
    #[serde(default)]
    pub(crate) by_user: Vec<MCPGatewaySessionGroupCount>,
    #[serde(default)]
    pub(crate) sessions: Vec<MCPGatewaySession>,
}

// types/mcp.py MCPGatewaySessionsTerminateResponse: the sessions an admin force-closed
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SessionsTerminateResponse {
    pub(crate) worker_pid: i64,
    pub(crate) terminated_sessions: i64,
    #[serde(default)]
    pub(crate) sessions: Vec<MCPGatewaySession>,
}

// The two optional query selectors DELETE /v1/mcp/sessions accepts
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionSelectors {
    pub(crate) session_id_prefix: Option<String>,
    pub(crate) user_id: Option<String>,
}

// FastAPI's issues for a query that failed validation; the list stays inside this module
pub struct SelectorRefusal {
    issues: Vec<Issue>,
}

impl SelectorRefusal {
    pub(crate) fn into_issues(self) -> Vec<Issue> {
        self.issues
    }
}

// FastAPI validates both Query declarations before the endpoint runs, prefix first, and a repeated parameter keeps its last value
pub fn decode_selectors(raw: &str) -> Result<SessionSelectors, SelectorRefusal> {
    let values: BTreeMap<String, String> = form_urlencoded::parse(raw.as_bytes())
        .into_owned()
        .collect();
    let session_id_prefix = values.get("session_id_prefix").cloned();
    let user_id = values.get("user_id").cloned();
    let mut issues = Vec::new();
    if session_id_prefix
        .as_ref()
        .is_some_and(|value| value.chars().count() < SESSION_ID_PREFIX_MIN_LENGTH)
    {
        issues.push(Issue {
            kind: "string_too_short",
            loc: vec![String::from("query"), String::from("session_id_prefix")],
            msg: format!("String should have at least {SESSION_ID_PREFIX_MIN_LENGTH} characters"),
        });
    }
    if user_id.as_deref() == Some("") {
        issues.push(Issue {
            kind: "string_too_short",
            loc: vec![String::from("query"), String::from("user_id")],
            msg: String::from("String should have at least 1 character"),
        });
    }
    if !issues.is_empty() {
        return Err(SelectorRefusal { issues });
    }
    Ok(SessionSelectors {
        session_id_prefix,
        user_id,
    })
}
