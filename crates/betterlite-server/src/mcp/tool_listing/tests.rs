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
    assert_eq!(owners.mapping["search"], "my alias");
    assert_eq!(owners.mapping["my_alias-search"], "my alias");
    assert_eq!(owners.mapping["configured-search"], "my alias");
    assert_eq!(owners.mapping["srv-search"], "my alias");
    assert_eq!(owners.mapping["xyz-search"], "my alias");
    assert_eq!(owners.mapping.len(), 6);
}

use super::alerts::{AlertRequest, AlertSender, AlertType, CatalogAlerts};
use super::error::{Failure, ListingError, map_failure};
use crate::mcp::catalog_guard::CatalogAlert;
use crate::mcp::upstream_client::ClientError;
use betterlite_mcp::discovery_slots::error::DiscoveryUnavailable;
use betterlite_mcp::faults::list_outcomes::{ListCarrier, ListFaultCategory, ServerListFault};
use betterlite_mcp::wire_compat::errors::{HttpException, ServerListError, UpstreamAuthError};
use std::collections::BTreeMap;
use std::io;
use std::sync::Mutex;
use tokio::sync::Notify;

enum Delivery<'call> {
    Success,
    Failed,
    Delayed {
        started: &'call Notify,
        release: &'call Notify,
    },
}

struct Sender<'call> {
    messages: Mutex<Vec<(AlertType, String)>>,
    delivery: Delivery<'call>,
}
impl AlertSender for Sender<'_> {
    type Error = io::Error;
    async fn send(&self, request: AlertRequest<'_>) -> Result<(), io::Error> {
        assert_eq!(request.level, "Medium");
        assert!(request.metadata.is_empty());
        self.messages
            .lock()
            .unwrap()
            .push((request.alert_type, request.message.to_owned()));
        match &self.delivery {
            Delivery::Failed => Err(io::Error::other("offline")),
            Delivery::Delayed { started, release } if request.message == "old" => {
                started.notify_one();
                release.notified().await;
                Err(io::Error::other("delayed failure"))
            }
            Delivery::Success | Delivery::Delayed { .. } => Ok(()),
        }
    }
}

#[tokio::test]
async fn alerts_deduplicate_and_forget() {
    let alerts = CatalogAlerts::default();
    let sender = Sender {
        messages: Mutex::new(Vec::new()),
        delivery: Delivery::Success,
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
        [
            (kind, "old message".to_owned()),
            (kind, "new message".to_owned())
        ]
    );
    alerts.report(("id", "name"), kind, None, &sender).await;
    alerts
        .report(("id", "name"), kind, Some(&new), &sender)
        .await;
    assert_eq!(sender.messages.lock().unwrap().len(), 3);
}

#[rstest]
#[case::same_key("id", AlertType::PinnedToolsChanged, 1)]
#[case::other_server("other", AlertType::PinnedToolsChanged, 2)]
#[case::other_type("id", AlertType::ToolDescriptionBlocked, 2)]
#[tokio::test]
async fn alert_keys_are_independent(
    #[case] id: &str,
    #[case] kind: AlertType,
    #[case] count: usize,
) {
    let alerts = CatalogAlerts::default();
    let sender = Sender {
        messages: Mutex::new(Vec::new()),
        delivery: Delivery::Success,
    };
    let alert = CatalogAlert {
        signature: "shared".to_owned(),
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
        .report((id, "name"), kind, Some(&alert), &sender)
        .await;
    assert_eq!(sender.messages.lock().unwrap().len(), count);
}

#[tokio::test]
async fn alert_failure_is_retried() {
    let alerts = CatalogAlerts::default();
    let sender = Sender {
        messages: Mutex::new(Vec::new()),
        delivery: Delivery::Failed,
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
    let ListingError::Failed { carrier, .. } = map_failure(source, "server", bridge);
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
    let ListingError::Failed { carrier, .. } = map_failure(source, "new", bridge);
    assert_eq!(
        carrier,
        ListCarrier::UpstreamAuth {
            status_code: 403,
            www_authenticate: challenge.map(str::to_owned),
            server_name: "original".to_owned()
        }
    );
}

#[rstest]
#[case::http(Failure::Http(HttpException { status_code: 429, detail: "rate".to_owned(), headers: BTreeMap::new() }), 429)]
#[case::discovery(
    Failure::Client(ClientError::Discovery(DiscoveryUnavailable::ChangedRepeatedly)),
    503
)]
fn non_auth_http_is_internal(#[case] source: Failure, #[case] status: u16) {
    let ListingError::Failed { carrier, .. } = map_failure(source, "server", false);
    assert_eq!(
        carrier,
        ListCarrier::ServerList {
            fault: ServerListFault {
                tag: ListFaultCategory::Internal,
                status_code: Some(status)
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
    let ListingError::Failed { carrier, .. } = map_failure(source, "new", true);
    assert_eq!(
        carrier,
        ListCarrier::ServerList {
            fault,
            server_name: "original".to_owned()
        }
    );
}

use betterlite_mcp::client::cleanup::failure::ReadTimeout;
use betterlite_mcp::client::cleanup::http_client::ResponseHead;
use betterlite_mcp::client::http_transport::error::McpHttpError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::client::sessions::stream::StreamFailure;
use http::{HeaderMap, HeaderValue};
use std::sync::Arc;

#[rstest]
#[case::runtime(false)]
#[case::stream(true)]
fn sdk_status_survives_wrappers(#[case] stream: bool) {
    let mut headers = HeaderMap::new();
    headers.insert(
        "www-authenticate",
        HeaderValue::from_static("Bearer step-up"),
    );
    let sdk = Arc::new(SdkError::Http(Arc::new(McpHttpError::Status(Box::new(
        ResponseHead {
            status: 403,
            headers,
            capture: None,
        },
    )))));
    let session = if stream {
        SessionError::Stream(Arc::new(StreamFailure::Http(sdk)))
    } else {
        SessionError::Runtime(sdk)
    };
    let ListingError::Failed { carrier, .. } =
        map_failure(Failure::Session(session), "native", false);
    assert_eq!(
        carrier,
        ListCarrier::UpstreamAuth {
            status_code: 403,
            www_authenticate: Some("Bearer step-up".to_owned()),
            server_name: "native".to_owned()
        }
    );
}

#[rstest]
#[case::read_timeout(Failure::Session(SessionError::ReadTimeout(ReadTimeout { message: "timeout".to_owned() })), ListFaultCategory::Timeout)]
#[case::io_connection(
    Failure::Session(SessionError::Runtime(Arc::new(SdkError::Io(Arc::new(
        io::Error::from(io::ErrorKind::ConnectionReset)
    ))))),
    ListFaultCategory::Unreachable
)]
#[case::io_other(
    Failure::Session(SessionError::Runtime(Arc::new(SdkError::Io(Arc::new(
        io::Error::from(io::ErrorKind::NotFound)
    ))))),
    ListFaultCategory::Internal
)]
#[case::cancel(Failure::Session(SessionError::Cancelled), ListFaultCategory::Internal)]
#[case::connection(
    Failure::Connection(io::Error::from(io::ErrorKind::ConnectionReset)),
    ListFaultCategory::Unreachable
)]
#[case::other(
    Failure::Session(SessionError::Runtime(Arc::new(SdkError::SessionClosed))),
    ListFaultCategory::Internal
)]
fn classified_failures(#[case] source: Failure, #[case] tag: ListFaultCategory) {
    let ListingError::Failed { carrier, .. } = map_failure(source, "native", false);
    assert_eq!(
        carrier,
        ListCarrier::ServerList {
            fault: ServerListFault {
                tag,
                status_code: None
            },
            server_name: "native".to_owned()
        }
    );
}

mod pipeline;
mod support;

#[tokio::test]
async fn old_failure_keeps_new_alert() {
    let alerts = CatalogAlerts::default();
    let started = Notify::new();
    let release = Notify::new();
    let sender = Sender {
        delivery: Delivery::Delayed {
            started: &started,
            release: &release,
        },
        messages: Mutex::new(Vec::new()),
    };
    let old = CatalogAlert {
        signature: "old".to_owned(),
        message: "old".to_owned(),
    };
    let new = CatalogAlert {
        signature: "new".to_owned(),
        message: "new".to_owned(),
    };
    let kind = AlertType::PinnedToolsChanged;
    let replace = async {
        started.notified().await;
        alerts
            .report(("id", "name"), kind, Some(&new), &sender)
            .await;
        release.notify_one();
    };
    tokio::join!(
        alerts.report(("id", "name"), kind, Some(&old), &sender),
        replace
    );
    alerts
        .report(("id", "name"), kind, Some(&new), &sender)
        .await;
    assert_eq!(
        *sender.messages.lock().unwrap(),
        [(kind, "old".to_owned()), (kind, "new".to_owned())]
    );
}
mod catalog;
mod signing;

mod credentials;
mod diagnostics;
mod native;

mod error_sources;
mod transport;
