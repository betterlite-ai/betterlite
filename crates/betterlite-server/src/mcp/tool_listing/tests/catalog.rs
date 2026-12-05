#![cfg(test)]
use super::super::alerts::{AlertType, CatalogAlerts};
use super::super::catalog::{CatalogLogging, Logging, guard_catalog};
use super::support::{record, upstream_tools};
use super::{Delivery, Sender};
use crate::mcp::catalog_guard::guard::{GuardrailCallContext, GuardrailFailure, GuardrailHook};
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Mutex;

struct Hook;
impl GuardrailHook for Hook {
    fn pre_call_hook(
        &self,
        context: GuardrailCallContext<'_>,
    ) -> impl Future<Output = Result<Option<BTreeMap<String, JsonValue>>, GuardrailFailure>> + Send
    {
        assert_eq!(context.description, "override");
        ready(Err(GuardrailFailure {
            exception_type: "Blocked".to_owned(),
            exception_message: "unsafe".to_owned(),
            detail_error: None,
        }))
    }
}

#[tokio::test]
async fn logged_catalog_reports_and_scans() {
    let server = record(
        r#", "pinned_tools":{"search":{"description":"pinned","input_schema":{}}},"tool_name_to_description":{"search":"override"}"#,
    );
    let sender = Sender {
        messages: Mutex::new(Vec::new()),
        delivery: Delivery::Success,
    };
    let alerts = CatalogAlerts::default();
    let headers = BTreeMap::new();
    let logging = Logging {
        alerts: &alerts,
        hook: &Hook,
        sender: &sender,
        caller: None,
        headers: &headers,
        identity_headers: &[],
        credential_headers: &[],
        custom_key_header: None,
        client_auth_header: "x-litellm-api-key",
    };
    assert_guarded_catalog(&server, &logging, &sender).await;
    assert_guarded_catalog(&server, &logging, &sender).await;
}

async fn assert_guarded_catalog(
    server: &MCPServer,
    logging: &dyn CatalogLogging,
    sender: &Sender<'_>,
) {
    assert!(
        guard_catalog(
            server,
            upstream_tools(&["search", "added"]),
            &PrefixPolicy::default(),
            Some(logging),
        )
        .await
        .unwrap()
        .is_empty()
    );
    let messages = sender.messages.lock().unwrap().clone();
    assert_eq!(messages.len(), 2);
    let (drift_type, drift_message) = messages.first().unwrap();
    assert_eq!(*drift_type, AlertType::PinnedToolsChanged);
    assert!(drift_message.contains("drifted"));
    let (blocked_type, blocked_message) = messages.last().unwrap();
    assert_eq!(*blocked_type, AlertType::ToolDescriptionBlocked);
    assert!(blocked_message.contains("blocked"));
}
