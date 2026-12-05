#![cfg(test)]
#[path = "fixtures/native_discovery.rs"]
mod discovery;
#[path = "fixtures/native_tools.rs"]
mod tools;
use self::discovery::{Failure, manager};
use self::tools::listing;
use super::fixtures::REQUEST;
use super::server;
use crate::mcp::catalog_guard::types::MCPTool;
use crate::mcp::ops_auth::{PreparedHeaders, ServerAuth};
use crate::mcp::ops_listing::backend::{
    Backend as _, DiscoveryItems, DiscoveryKind, Native, ServerCall,
};
use crate::mcp::upstream_auth::Headers;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use rstest::rstest;
use secrecy::SecretString;

fn call<'record>(
    record: &'record MCPServer,
    auth: Option<ServerAuth>,
    extra: Option<Headers>,
) -> ServerCall<'record, 'static> {
    ServerCall {
        server: record,
        request: &REQUEST,
        headers: PreparedHeaders { auth, extra },
    }
}
fn server_auth(map: bool) -> ServerAuth {
    if map {
        ServerAuth::Headers(Headers::from([(
            "Authorization".to_owned(),
            SecretString::from("Bearer token"),
        )]))
    } else {
        ServerAuth::Token(SecretString::from("token"))
    }
}
fn check_tool(found: &[MCPTool]) {
    assert_eq!(found.len(), 1);
    assert_eq!(found.first().unwrap().name, "team-one-search");
    assert!(
        found
            .first()
            .unwrap()
            .description
            .as_deref()
            .unwrap()
            .contains("upstream")
    );
}
fn names(items: DiscoveryItems, kind: DiscoveryKind) -> Vec<String> {
    match kind {
        DiscoveryKind::Prompts => items.prompts.into_iter().map(|item| item.name).collect(),
        DiscoveryKind::Resources => items.resources.into_iter().map(|item| item.name).collect(),
        DiscoveryKind::Templates => items.templates.into_iter().map(|item| item.name).collect(),
    }
}
#[rstest]
#[case::token(false)]
#[case::headers(true)]
#[tokio::test]
async fn native_tools_prefix_and_auth(#[case] map: bool) {
    let mut record = server();
    record.fields.url = Some("https://upstream.test/mcp".to_owned());
    record.fields.auth_type = Some(MCPAuth::BearerToken);
    record.fields.is_byok = true;
    let service = listing(vec![record.clone()]);
    let discovery = manager(Failure::None);
    let native = Native {
        tools: &service,
        discovery: &discovery,
        logging: None,
    };
    let trace = Headers::from([("X-Trace".to_owned(), SecretString::from("trace"))]);
    let found = native
        .tools(
            call(&record, Some(server_auth(map)), Some(trace)),
            &mut McpContext::default(),
        )
        .await
        .unwrap();
    check_tool(&found);
    let calls = service.fetcher.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls.first().unwrap()["Authorization"], "Bearer token");
    assert_eq!(calls.first().unwrap()["X-Trace"], "trace");
    assert!(native.exposes(&record, "team-one-search"));
    assert!(native.exposes(&record, "search"));
    assert!(!native.exposes(&record, "missing"));
}
#[rstest]
#[case::prompts(DiscoveryKind::Prompts)]
#[case::resources(DiscoveryKind::Resources)]
#[case::templates(DiscoveryKind::Templates)]
#[tokio::test]
async fn native_discovery_prefixes(#[case] kind: DiscoveryKind) {
    let mut record = server();
    record.fields.url = Some("https://upstream.test/mcp".to_owned());
    let service = listing(vec![record.clone()]);
    let discovery = manager(Failure::None);
    let native = Native {
        tools: &service,
        discovery: &discovery,
        logging: None,
    };
    let extra = Headers::from([("x-extra".to_owned(), SecretString::from("passed"))]);
    let auth = ServerAuth::Token(SecretString::from("token"));
    let items = native
        .discover(kind, call(&record, Some(auth), Some(extra)))
        .await;
    assert_eq!(names(items, kind), ["team-one-item"]);
    assert!(
        discovery
            .clients
            .observed
            .lock()
            .unwrap()
            .contains(&("x-extra".to_owned(), "passed".to_owned()))
    );
}
#[rstest]
#[case::create(Failure::Create)]
#[case::fingerprint(Failure::Fingerprint)]
#[case::call(Failure::Call)]
#[tokio::test]
async fn native_discovery_failure(#[case] failure: Failure) {
    let mut record = server();
    record.fields.url = Some("https://upstream.test/mcp".to_owned());
    let service = listing(vec![record.clone()]);
    let discovery = manager(failure);
    let native = Native {
        tools: &service,
        discovery: &discovery,
        logging: None,
    };
    let items = native
        .discover(DiscoveryKind::Prompts, call(&record, None, None))
        .await;
    assert!(items.prompts.is_empty());
}
