#![cfg(test)]
use super::super::alerts::CatalogAlerts;
use super::super::catalog::{Logging, guard_catalog};
use super::support::record;
use super::{Delivery, Sender};
use crate::mcp::catalog_guard::guard::{GuardrailCallContext, GuardrailFailure, GuardrailHook};
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_prompts::arguments::json::Object;
use std::collections::BTreeMap;
use std::sync::Mutex;

struct Hook;
impl GuardrailHook for Hook {
    async fn pre_call_hook(
        &self,
        context: GuardrailCallContext<'_>,
    ) -> Result<Option<BTreeMap<String, JsonValue>>, GuardrailFailure> {
        assert_eq!(context.description, "override");
        Err(GuardrailFailure {
            exception_type: "Blocked".to_owned(),
            exception_message: "unsafe".to_owned(),
            detail_error: None,
        })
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
    let tools = vec![
        McpTool {
            name: "search".to_owned(),
            description: Some("upstream".to_owned()),
            input_schema: Some(Object::new()),
            extra: Object::new(),
        },
        McpTool {
            name: "added".to_owned(),
            description: Some("upstream".to_owned()),
            input_schema: Some(Object::new()),
            extra: Object::new(),
        },
    ];
    assert!(
        guard_catalog(
            &server,
            tools.clone(),
            &PrefixPolicy::default(),
            Some(&logging)
        )
        .await
        .unwrap()
        .is_empty()
    );
    {
        let messages = sender.messages.lock().unwrap();
        assert_eq!(messages.len(), 2);
        assert!(messages.first().unwrap().contains("drifted"));
        assert!(messages.last().unwrap().contains("blocked"));
    }
    assert!(
        guard_catalog(&server, tools, &PrefixPolicy::default(), Some(&logging))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(sender.messages.lock().unwrap().len(), 2);
}
