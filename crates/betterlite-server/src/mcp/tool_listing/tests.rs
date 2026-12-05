#![cfg(test)]

use super::names::prefix_tools;
use betterlite_mcp::registry::tool_owner::ToolOwners;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::McpTool;
use rstest::rstest;

#[rstest]
#[case::prefixed(true, "my_alias-search")]
#[case::bare(false, "search")]
fn names_and_routing(#[case] add_prefix: bool, #[case] expected: &str) {
    let server: MCPServer = serde_json::from_str(
        r#"{"server_id":"srv","name":"display","transport":"http","alias":"my alias","server_name":"configured","short_prefix":"xyz"}"#,
    ).unwrap();
    let tool: McpTool = serde_json::from_str(
        r#"{"name":"search","description":"find","inputSchema":{"type":"object"},"title":"Search"}"#,
    ).unwrap();
    let mut owners = ToolOwners::default();
    let tools = prefix_tools(
        &[tool],
        &server,
        &PrefixPolicy::default(),
        add_prefix,
        &mut owners,
    )
    .unwrap();
    assert_eq!(tools.first().unwrap().name, expected);
    assert_eq!(tools.first().unwrap().title.as_deref(), Some("Search"));
    assert_eq!(owners.mapping.get("search").unwrap(), "my alias");
    assert_eq!(owners.mapping.get("my_alias-search").unwrap(), "my alias");
    assert_eq!(owners.mapping.get("configured-search").unwrap(), "my alias");
    assert_eq!(owners.mapping.get("srv-search").unwrap(), "my alias");
    assert_eq!(owners.mapping.get("xyz-search").unwrap(), "my alias");
    assert_eq!(owners.mapping.len(), 6);
}

use super::alerts::{AlertRequest, AlertSender, AlertType, CatalogAlerts};
use super::error::{Failure, ListingError, map_failure};
use crate::mcp::catalog_guard::CatalogAlert;
use betterlite_mcp::faults::list_outcomes::{ListCarrier, ListFaultCategory, ServerListFault};
use betterlite_mcp::wire_compat::errors::{HttpException, ServerListError, UpstreamAuthError};
use std::collections::BTreeMap;
use std::io;
use std::sync::Mutex;

struct Sender {
    messages: Mutex<Vec<String>>,
    fail: bool,
}
impl AlertSender for Sender {
    type Error = io::Error;
    async fn send(&self, request: AlertRequest<'_>) -> Result<(), io::Error> {
        assert_eq!(request.level, "Medium");
        assert!(request.metadata.is_empty());
        self.messages
            .lock()
            .unwrap()
            .push(request.message.to_owned());
        if self.fail {
            Err(io::Error::other("offline"))
        } else {
            Ok(())
        }
    }
}

#[tokio::test]
async fn alerts_deduplicate_and_forget() {
    let alerts = CatalogAlerts::default();
    let sender = Sender {
        messages: Mutex::new(Vec::new()),
        fail: false,
    };
    let old = CatalogAlert {
        signature: "old".to_owned(),
        message: "old message".to_owned(),
    };
    let new = CatalogAlert {
        signature: "new".to_owned(),
        message: "new message".to_owned(),
    };
    let kind = AlertType::PinnedToolsChanged;
    alerts
        .report(("id", "name"), kind, Some(&old), &sender)
        .await;
    alerts
        .report(("id", "name"), kind, Some(&old), &sender)
        .await;
    alerts
        .report(("id", "name"), kind, Some(&new), &sender)
        .await;
    alerts.forget(&("id".to_owned(), kind), Some("old"));
    alerts
        .report(("id", "name"), kind, Some(&new), &sender)
        .await;
    assert_eq!(
        *sender.messages.lock().unwrap(),
        ["old message", "new message"]
    );
    alerts.report(("id", "name"), kind, None, &sender).await;
    alerts
        .report(("id", "name"), kind, Some(&new), &sender)
        .await;
    alerts
        .report(("other", "name"), kind, Some(&new), &sender)
        .await;
    alerts
        .report(
            ("id", "name"),
            AlertType::ToolDescriptionBlocked,
            Some(&new),
            &sender,
        )
        .await;
    assert_eq!(sender.messages.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn alert_failure_is_retried() {
    let alerts = CatalogAlerts::default();
    let sender = Sender {
        messages: Mutex::new(Vec::new()),
        fail: true,
    };
    let alert = CatalogAlert {
        signature: "drift".to_owned(),
        message: "changed".to_owned(),
    };
    alerts
        .report(
            ("id", "name"),
            AlertType::PinnedToolsChanged,
            Some(&alert),
            &sender,
        )
        .await;
    alerts
        .report(
            ("id", "name"),
            AlertType::PinnedToolsChanged,
            Some(&alert),
            &sender,
        )
        .await;
    assert_eq!(sender.messages.lock().unwrap().len(), 2);
    assert_eq!(
        AlertType::PinnedToolsChanged.as_str(),
        "mcp_pinned_tools_changed"
    );
    assert_eq!(
        AlertType::ToolDescriptionBlocked.as_str(),
        "mcp_tool_description_blocked"
    );
}

#[rstest]
#[case::unauthorized(401, false, "WWW-Authenticate", Some("Bearer upstream"))]
#[case::forbidden(403, false, "www-authenticate", Some("Bearer upstream"))]
#[case::bridge(401, true, "WWW-Authenticate", None)]
fn http_auth_mapping(
    #[case] status: u16,
    #[case] bridge: bool,
    #[case] header: &str,
    #[case] challenge: Option<&str>,
) {
    let source = Failure::Http(HttpException {
        status_code: status,
        detail: "denied".to_owned(),
        headers: BTreeMap::from([(header.to_owned(), "Bearer upstream".to_owned())]),
    });
    let ListingError::Failed { carrier, source: _ } = map_failure(source, "server", bridge);
    assert_eq!(
        carrier,
        ListCarrier::UpstreamAuth {
            status_code: status,
            www_authenticate: challenge.map(str::to_owned),
            server_name: "server".to_owned()
        }
    );
}

#[rstest]
#[case::plain(false, Some("Bearer upstream"))]
#[case::bridge(true, None)]
fn auth_carrier_preserved(#[case] bridge: bool, #[case] challenge: Option<&str>) {
    let source = Failure::UpstreamAuth(UpstreamAuthError {
        status_code: 403,
        www_authenticate: Some("Bearer upstream".to_owned()),
        server_name: "original".to_owned(),
    });
    let ListingError::Failed { carrier, source: _ } = map_failure(source, "new", bridge);
    assert_eq!(
        carrier,
        ListCarrier::UpstreamAuth {
            status_code: 403,
            www_authenticate: challenge.map(str::to_owned),
            server_name: "original".to_owned()
        }
    );
}

#[test]
fn non_auth_http_is_internal() {
    let source = Failure::Http(HttpException {
        status_code: 429,
        detail: "rate".to_owned(),
        headers: BTreeMap::new(),
    });
    let ListingError::Failed { carrier, source: _ } = map_failure(source, "server", false);
    assert_eq!(
        carrier,
        ListCarrier::ServerList {
            fault: ServerListFault {
                tag: ListFaultCategory::Internal,
                status_code: Some(429)
            },
            server_name: "server".to_owned()
        }
    );
}

#[test]
fn list_fault_passes_through() {
    let fault = ServerListFault {
        tag: ListFaultCategory::Unreachable,
        status_code: Some(502),
    };
    let source = Failure::ServerList(ServerListError {
        fault,
        server_name: "original".to_owned(),
    });
    let ListingError::Failed { carrier, source: _ } = map_failure(source, "new", true);
    assert_eq!(
        carrier,
        ListCarrier::ServerList {
            fault,
            server_name: "original".to_owned()
        }
    );
}
