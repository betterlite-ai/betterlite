#![cfg(test)]
use super::super::{ListingRequest, catalog::guard_catalog, error::ListingError};
use super::support::{assert_listing_headers, concurrent_service, listing, record, upstream_tools};
use crate::mcp::upstream_client::Caller;
use betterlite_db::mcp_stored_contracts::MCPTransport;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::faults::list_outcomes::{ListCarrier, ListFaultCategory, ServerListFault};
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::time::Duration;

#[tokio::test(start_paused = true)]
async fn concurrent_order_and_headers() {
    let service = concurrent_service();
    let global = AuthValue::Headers(BTreeMap::from([(
        "Authorization".to_owned(),
        SecretString::from("Bearer global"),
    )]));
    let request = ListingRequest {
        mcp_auth_header: Some(&global),
        extra_headers: BTreeMap::from([("X-Trace".to_owned(), SecretString::from("trace"))]),
        add_prefix: true,
        caller: Caller {
            auth: None,
            raw_headers: &[],
            client_ip: None,
            root_path: "",
        },
        oauth2_headers: None,
        logging: None,
    };
    let headers = BTreeMap::from([(
        "first".to_owned(),
        BTreeMap::from([("X-Specific".to_owned(), SecretString::from("per-server"))]),
    )]);
    let allowed = ["s", "missing", "failed", "fast"].map(str::to_owned);
    let tools = service.list_tools(&allowed, &headers, &request).await;
    assert_eq!(
        tools
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        ["first-search", "last-search"]
    );
    assert_listing_headers(&service);
    assert!(service.get_tools_for_server("missing").await.is_empty());
    assert!(service.get_tools_for_server("failed").await.is_empty());
    assert_eq!(service.get_tools_for_server("fast").await.len(), 1);
}

#[tokio::test]
async fn static_headers_and_stdio_gate() {
    let server = record(r#", "static_headers":{"X-Test":"static"}"#);
    let mut service = listing(vec![server.clone()]);
    let request = ListingRequest {
        extra_headers: BTreeMap::from([("X-Test".to_owned(), SecretString::from("caller"))]),
        mcp_auth_header: None,
        add_prefix: true,
        caller: Caller {
            auth: None,
            raw_headers: &[],
            client_ip: None,
            root_path: "",
        },
        oauth2_headers: None,
        logging: None,
    };
    let tools = service
        .server_tools(&server, &request, &mut McpContext::default())
        .await
        .unwrap();
    assert_eq!(tools.first().unwrap().name, "s-search");
    assert_eq!(
        service.fetcher.calls.lock().unwrap().first().unwrap()["X-Test"],
        "static"
    );
    let mut stdio = server.clone();
    stdio.fields.transport = MCPTransport::Stdio;
    service.clients.settings.stdio.enabled = false;
    assert!(
        service
            .server_tools(&stdio, &request, &mut McpContext::default())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(service.fetcher.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn stdio_command_is_rejected() {
    let mut stdio = record("");
    stdio.fields.transport = MCPTransport::Stdio;
    let service = listing(vec![stdio.clone()]);
    let request = ListingRequest::default();
    stdio.fields.command = Some("blocked-command".to_owned());
    stdio.fields.args = Some(Vec::new());
    let ListingError::Failed { carrier, .. } = service
        .server_tools(&stdio, &request, &mut McpContext::default())
        .await
        .unwrap_err();
    assert_eq!(
        carrier,
        ListCarrier::UpstreamAuth {
            status_code: 403,
            www_authenticate: None,
            server_name: "sample".to_owned()
        }
    );
}

#[tokio::test(start_paused = true)]
async fn timeout_is_a_fault() {
    let mut server = record("");
    server.fields.url = Some("https://upstream.test/slow".to_owned());
    let mut service = listing(vec![server.clone()]);
    service.timeout = Duration::from_secs(1);
    let ListingError::Failed { carrier, .. } = service
        .server_tools(
            &server,
            &ListingRequest::default(),
            &mut McpContext::default(),
        )
        .await
        .unwrap_err();
    assert!(service.instructions.0.lock().unwrap().is_empty());
    assert!(service.owners.lock().unwrap().mapping.is_empty());
    assert_eq!(
        carrier,
        ListCarrier::ServerList {
            fault: ServerListFault {
                tag: ListFaultCategory::Timeout,
                status_code: None
            },
            server_name: "sample".to_owned()
        }
    );
}

#[tokio::test]
async fn pin_then_override_without_log() {
    let server = record(
        r#", "pinned_tools":{"search":{"description":"pinned","input_schema":{}}},"tool_name_to_description":{"search":"override"}"#,
    );
    let guarded = guard_catalog(
        &server,
        upstream_tools(&["search", "added"]),
        &PrefixPolicy::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(guarded.len(), 1);
    assert_eq!(
        guarded.first().unwrap().description.as_deref(),
        Some("override")
    );
    let absent = guard_catalog(
        &record(""),
        upstream_tools(&["search"]),
        &PrefixPolicy::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(absent, upstream_tools(&["search"]));
    let empty = record(r#", "pinned_tools":{}"#);
    assert!(
        guard_catalog(
            &empty,
            upstream_tools(&["search"]),
            &PrefixPolicy::default(),
            None,
        )
        .await
        .unwrap()
        .is_empty()
    );
}

use betterlite_mcp::openapi_tools::output::OpenApiToolOutput;
use betterlite_mcp::openapi_tools::request_headers::OpenApiCallContext;
use betterlite_mcp::outbound_credentials::collaborators::BoxFuture;
use betterlite_mcp::tool_registry::handler::{ToolHandler, ToolHandlerError};
use betterlite_prompts::arguments::json::Object;
use rstest::rstest;
use std::sync::Arc;

struct Handler;
impl ToolHandler for Handler {
    fn call<'call>(
        &'call self,
        _arguments: &'call Object,
        _context: &'call OpenApiCallContext,
    ) -> BoxFuture<'call, Result<OpenApiToolOutput, ToolHandlerError>> {
        Box::pin(async {
            Err(ToolHandlerError::Failed(
                "listing must not call tools".to_owned(),
            ))
        })
    }
}

#[rstest]
#[case::full(true, "my_alias-search")]
#[case::bare(false, "search")]
#[tokio::test]
async fn openapi_names_guarded_once(#[case] add_prefix: bool, #[case] expected: &str) {
    let mut server = record(
        r#", "alias":"my alias", "spec_path":"api.json", "pinned_tools":{"search":{"description":"pinned","input_schema":{}}}"#,
    );
    let service = listing(vec![server.clone()]);
    service.local_tools.register_tool(
        "my_alias-search",
        "upstream",
        Object::new(),
        Arc::new(Handler),
    );
    service
        .local_tools
        .register_tool("my_alias-added", "hidden", Object::new(), Arc::new(Handler));
    service.local_tools.register_tool(
        "other-search",
        "unrelated",
        Object::new(),
        Arc::new(Handler),
    );
    let request = ListingRequest {
        add_prefix,
        mcp_auth_header: None,
        extra_headers: BTreeMap::new(),
        caller: Caller {
            auth: None,
            raw_headers: &[],
            client_ip: None,
            root_path: "",
        },
        oauth2_headers: None,
        logging: None,
    };
    let tools = service
        .server_tools(&server, &request, &mut McpContext::default())
        .await
        .unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools.first().unwrap().name, expected);
    assert_eq!(
        tools.first().unwrap().description.as_deref(),
        Some("pinned")
    );
    assert!(service.fetcher.calls.lock().unwrap().is_empty());
    assert!(service.owners.lock().unwrap().mapping.is_empty());
    server.fields.transport = MCPTransport::Stdio;
    server.fields.command = Some("blocked-command".to_owned());
    server.fields.args = Some(Vec::new());
    let ListingError::Failed { carrier, .. } = service
        .server_tools(&server, &request, &mut McpContext::default())
        .await
        .unwrap_err();
    assert_eq!(
        carrier,
        ListCarrier::UpstreamAuth {
            status_code: 403,
            www_authenticate: None,
            server_name: "sample".to_owned()
        }
    );
}

#[tokio::test]
async fn stale_listing_after_removal() {
    let service = listing(Vec::new());
    let server = record("");
    let tools = service
        .server_tools(
            &server,
            &ListingRequest::default(),
            &mut McpContext::default(),
        )
        .await
        .unwrap();
    assert_eq!(tools.first().unwrap().name, "s-search");
    assert!(service.owners.lock().unwrap().mapping.is_empty());
}
