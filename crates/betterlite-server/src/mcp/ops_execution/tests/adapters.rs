#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::read_to_string;
use std::io;
use std::sync::Arc;

use betterlite_config::sections::mcp_env_values::StdioPolicy;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::registry::tool_owner::ToolOwners;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use chrono::Utc;
use secrecy::SecretString;
use tracing::subscriber::set_default;

use super::support::{
    FakeLog, arguments_fixture, auth_fixture, json_fixture, plain_result, server_fixture,
};
use crate::mcp::ops_execution::helpers::{raw_header_map, user_id};
use crate::mcp::ops_execution::local::{LocalTools as _, NoLocalTools};
use crate::mcp::ops_execution::logging::{
    LogError, LogWindow, ToolCallLog, fire_mcp_tool_call_logging,
};
use crate::mcp::ops_execution::route::{RegistryRouting, Routing, resolve};
use crate::mcp::ops_execution::types::{
    RequestData, StandardLoggingMcpToolCall, mcp_session_id_from_headers,
};

struct LiveRegistry {
    srv: MCPServer,
    other: MCPServer,
    registry: ServerRegistry,
    owners: ToolOwners,
    policy: PrefixPolicy,
    stdio: StdioPolicy,
}

fn live_registry() -> LiveRegistry {
    let srv = server_fixture(
        r#"{"server_id":"srv-1","name":"srv","server_name":"srv","transport":"http"}"#,
    );
    let other = server_fixture(r#"{"server_id":"other-1","name":"other","transport":"http"}"#);
    LiveRegistry {
        srv: srv.clone(),
        other: other.clone(),
        registry: ServerRegistry::new(
            RegistrySettings {
                public_mcp_servers: Vec::new(),
                public_hub_strict: false,
                internal_ip_ranges: None,
            },
            vec![srv, other],
            Vec::new(),
        ),
        owners: ToolOwners {
            mapping: BTreeMap::from([("probe".to_owned(), "srv".to_owned())]),
        },
        policy: PrefixPolicy {
            separator: "::".to_owned(),
            short_prefix_enabled: false,
        },
        stdio: StdioPolicy {
            enabled: false,
            allowed_commands: BTreeSet::new(),
        },
    }
}

#[test]
fn registry_routing_lists_the_registry_and_prefixes() {
    let live = live_registry();
    let routing = RegistryRouting {
        registry: &live.registry,
        owners: &live.owners,
        prefixes: &live.policy,
        stdio: &live.stdio,
    };
    assert_eq!(routing.policy().separator, "::");
    let names: Vec<&str> = routing
        .registry_servers()
        .iter()
        .map(|server| server.fields.name.as_str())
        .collect();
    assert_eq!(names, ["srv", "other"]);
    assert!(
        routing
            .prefixes_of(&live.srv)
            .iter()
            .any(|prefix| prefix.as_str() == "srv")
    );
}

#[test]
fn registry_routing_resolves_tool_names() {
    let live = live_registry();
    let routing = RegistryRouting {
        registry: &live.registry,
        owners: &live.owners,
        prefixes: &live.policy,
        stdio: &live.stdio,
    };
    assert_eq!(
        routing
            .server_for_tool_name("probe")
            .map(|server| server.fields.name)
            .as_deref(),
        Some("srv")
    );
    assert_eq!(
        routing
            .server_for_tool_name("srv::probe")
            .map(|server| server.fields.name)
            .as_deref(),
        Some("srv")
    );
}

#[test]
fn registry_routing_owns_prefixes_and_exposes_tools() {
    let live = live_registry();
    let routing = RegistryRouting {
        registry: &live.registry,
        owners: &live.owners,
        prefixes: &live.policy,
        stdio: &live.stdio,
    };
    assert_eq!(
        routing
            .server_owning_prefix("srv::probe")
            .map(|server| server.fields.name)
            .as_deref(),
        Some("srv")
    );
    assert_eq!(routing.server_owning_prefix("probe"), None);
    assert!(routing.exposes_tool(&live.srv, "probe"));
    assert!(!routing.exposes_tool(&live.other, "probe"));
}

#[test]
fn raw_header_map_keeps_every_header() {
    let raw = vec![
        ("X-Test".to_owned(), SecretString::from("one".to_owned())),
        (
            "x-forwarded".to_owned(),
            SecretString::from("two".to_owned()),
        ),
    ];
    let mapped = raw_header_map(&raw);
    assert_eq!(mapped.get("X-Test").map(String::as_str), Some("one"));
    assert_eq!(mapped.get("x-forwarded").map(String::as_str), Some("two"));
    assert_eq!(mapped.len(), 2_usize);
}

#[test]
fn user_id_reads_the_authenticated_user() {
    let auth = auth_fixture(r#"{"user_id":"u1"}"#);
    assert_eq!(
        user_id::<io::Error>(Some(&auth))
            .expect("the identity resolves")
            .as_deref(),
        Some("u1")
    );
    assert_eq!(
        user_id::<io::Error>(None).expect("no auth means no user"),
        None
    );
}

#[test]
fn with_server_reads_the_mcp_info_text_fields() {
    let server = server_fixture(
        r#"{"server_id":"srv-1","name":"srv","transport":"http","mcp_info":{"server_name":"Srv","logo_url":"https://logo.test/srv.png"}}"#,
    );
    let arguments = arguments_fixture("{}");
    let metadata =
        StandardLoggingMcpToolCall::with_server("read", "srv", &arguments, None, &server);
    assert_eq!(metadata.mcp_server_name.as_deref(), Some("Srv"));
    assert_eq!(
        metadata.mcp_server_logo_url.as_deref(),
        Some("https://logo.test/srv.png")
    );
}

#[test]
fn session_id_header_is_read_and_empty_ignored() {
    let raw = vec![(
        "Mcp-Session-Id".to_owned(),
        SecretString::from("session-1".to_owned()),
    )];
    assert_eq!(
        mcp_session_id_from_headers(&raw).as_deref(),
        Some("session-1")
    );
    let empty = vec![(
        "mcp-session-id".to_owned(),
        SecretString::from(String::new()),
    )];
    assert_eq!(mcp_session_id_from_headers(&empty), None);
}

struct PlainLog;

impl ToolCallLog for PlainLog {}

#[test]
fn default_tool_call_log_has_no_call_details() {
    assert!(PlainLog.call_details().is_none());
}

#[tokio::test]
async fn logging_failure_is_a_warning() {
    let log = tempfile::NamedTempFile::new().expect("the log file opens");
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().expect("the log file reopens")))
        .finish();
    let guard = set_default(subscriber);
    let fake = FakeLog::default();
    fake.fail_records(LogError::Failed("disk full".to_owned()));
    let result = plain_result("kept");
    let window = LogWindow {
        start: Utc::now().fixed_offset(),
        end: Utc::now().fixed_offset(),
    };
    let request_data = RequestData::new();
    let returned = fire_mcp_tool_call_logging(&fake, result.clone(), window, None, &request_data)
        .await
        .expect("a logging failure does not change the result");
    drop(guard);
    assert_eq!(returned, result);
    let output = read_to_string(log.path()).expect("the log file reads");
    assert!(output.contains("MCP tool call logging failed"), "{output}");
}

#[test]
fn no_local_tools_exposes_nothing() {
    assert!(!NoLocalTools.exposes("read"));
}

struct PrefixCandidateRouting {
    policy: PrefixPolicy,
    requested: MCPServer,
    owner: MCPServer,
}

impl Routing for PrefixCandidateRouting {
    fn policy(&self) -> &PrefixPolicy {
        &self.policy
    }

    fn registry_servers(&self) -> Vec<&MCPServer> {
        vec![&self.requested]
    }

    fn prefixes_of(&self, _server: &MCPServer) -> Vec<String> {
        vec!["srv".to_owned()]
    }

    fn server_for_tool_name(&self, name: &str) -> Option<MCPServer> {
        if name == "srv-srv-probe" {
            return Some(self.owner.clone());
        }
        None
    }

    fn server_owning_prefix(&self, _name: &str) -> Option<MCPServer> {
        None
    }

    fn exposes_tool(&self, _server: &MCPServer, _tool_name: &str) -> bool {
        false
    }
}

#[test]
fn prefixed_candidates_finds_a_mismatched_owner() {
    let requested = server_fixture(r#"{"server_id":"srv-1","name":"srv","transport":"http"}"#);
    let owner = server_fixture(r#"{"server_id":"other-1","name":"other","transport":"http"}"#);
    let routing = PrefixCandidateRouting {
        policy: PrefixPolicy::default(),
        requested: requested.clone(),
        owner,
    };
    let allowed = [requested];
    let Err(error) = resolve(&routing, "srv-probe", &allowed, Some("srv-1")) else {
        panic!("the requested prefix resolves to another server");
    };
    assert_eq!(error.status, 403_u16);
    assert_eq!(
        error.detail["error"],
        json_fixture("\"tool_server_mismatch\"")
    );
}
