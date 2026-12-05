#![cfg(test)]
use super::super::{ListingRequest, catalog::guard_catalog, error::ListingError};
use super::support::{listing, record};
use betterlite_db::mcp_stored_contracts::MCPTransport;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::faults::list_outcomes::{ListCarrier, ListFaultCategory, ServerListFault};
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::McpTool;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::time::Duration;

#[tokio::test(start_paused = true)]
async fn concurrent_order_and_headers() {
    let mut slow = record("");
    slow.fields.url = Some("https://upstream.test/slow".to_owned());
    slow.fields.alias = Some("first".to_owned());
    let mut failed = slow.clone();
    failed.fields.server_id = "failed".to_owned();
    failed.fields.url = Some("https://upstream.test/fail".to_owned());
    let mut fast = record("");
    fast.fields.server_id = "fast".to_owned();
    fast.fields.alias = Some("last".to_owned());
    let service = listing(vec![slow, failed, fast]);
    let global = AuthValue::Headers(BTreeMap::from([(
        "Authorization".to_owned(),
        SecretString::from("Bearer global"),
    )]));
    let mut request = ListingRequest::default();
    request.mcp_auth_header = Some(&global);
    request
        .extra_headers
        .insert("X-Trace".to_owned(), SecretString::from("trace"));
    let headers = BTreeMap::from([(
        "first".to_owned(),
        BTreeMap::from([("X-Specific".to_owned(), SecretString::from("per-server"))]),
    )]);
    let allowed = [
        "s".to_owned(),
        "missing".to_owned(),
        "failed".to_owned(),
        "fast".to_owned(),
    ];
    let tools = service.list_tools(&allowed, &headers, &request).await;
    assert_eq!(
        tools
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        ["first-search", "last-search"]
    );
    {
        let calls = service.fetcher.calls.lock().unwrap();
        assert_eq!(
            calls.first().unwrap().get("X-Specific").unwrap(),
            "per-server"
        );
        assert_eq!(
            calls.last().unwrap().get("Authorization").unwrap(),
            "Bearer global"
        );
        assert_eq!(calls.last().unwrap().get("X-Trace").unwrap(), "trace");
    }
    assert_eq!(
        service.instructions.0.lock().unwrap().get("fast").unwrap(),
        "initialize instructions"
    );
    assert!(service.get_tools_for_server("missing").await.is_empty());
    assert!(service.get_tools_for_server("failed").await.is_empty());
    assert_eq!(service.get_tools_for_server("fast").await.len(), 1);
}

#[tokio::test]
async fn static_headers_and_stdio_gate() {
    let server = record(r#", "static_headers":{"X-Test":"static"}"#);
    let mut service = listing(vec![server.clone()]);
    let mut request = ListingRequest::default();
    request
        .extra_headers
        .insert("X-Test".to_owned(), SecretString::from("caller"));
    let tools = service
        .server_tools(&server, &request, &mut McpContext::default())
        .await
        .unwrap();
    assert_eq!(tools.first().unwrap().name, "s-search");
    assert_eq!(
        service
            .fetcher
            .calls
            .lock()
            .unwrap()
            .first()
            .unwrap()
            .get("X-Test")
            .unwrap(),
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
    service.clients.settings.stdio.enabled = true;
    stdio.fields.command = Some("blocked-command".to_owned());
    stdio.fields.args = Some(Vec::new());
    let ListingError::Failed { carrier, source: _ } = service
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
    let ListingError::Failed { carrier, source: _ } = service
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
        vec![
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
        ],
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
        vec![McpTool {
            name: "search".to_owned(),
            description: Some("upstream".to_owned()),
            input_schema: Some(Object::new()),
            extra: Object::new(),
        }],
        &PrefixPolicy::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        absent,
        [McpTool {
            name: "search".to_owned(),
            description: Some("upstream".to_owned()),
            input_schema: Some(Object::new()),
            extra: Object::new()
        }]
    );
    let empty = record(r#", "pinned_tools":{}"#);
    assert!(
        guard_catalog(
            &empty,
            vec![McpTool {
                name: "search".to_owned(),
                description: Some("upstream".to_owned()),
                input_schema: Some(Object::new()),
                extra: Object::new()
            }],
            &PrefixPolicy::default(),
            None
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
    let mut request = ListingRequest::default();
    request.add_prefix = add_prefix;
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
    let ListingError::Failed { carrier, source: _ } = service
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
