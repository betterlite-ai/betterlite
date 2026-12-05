#![cfg(test)]

use super::merge::{aggregate_server_key, filter_permissions, merge_tools};
use super::{Operations, logging::Disabled};
use crate::mcp::catalog_guard::types::MCPTool;
use crate::mcp::ops_scoping::denial::Denial;
use betterlite_mcp::faults::list_outcomes::{ServerListOk, ServerOutcome};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use rstest::rstest;

fn server() -> MCPServer {
    serde_json::from_str(
        r#"{"server_id":"internal","name":"internal","alias":"team-one","transport":"http"}"#,
    )
    .unwrap()
}

fn tool(name: &str) -> MCPTool {
    let mut result: MCPTool = serde_json::from_str(r#"{"name":"","inputSchema":{}}"#).unwrap();
    name.clone_into(&mut result.name);
    result
}

fn operations(fake: &Fake) -> Operations<Fake, Fake, Fake, Disabled> {
    Operations {
        source: fake.clone(),
        credentials: fake.clone(),
        access: fake.clone(),
        log: Disabled,
        prefixes: PrefixPolicy::default(),
        timeout: Duration::from_secs(5),
    }
}

#[rstest]
#[case::unrestricted(None, vec!["team-one-read", "team-one-write"])]
#[case::empty(Some(vec![]), vec![])]
#[case::bare(Some(vec!["read"]), vec!["team-one-read"])]
#[case::prefixed_is_not_bare(Some(vec!["team-one-read"]), vec![])]
fn permissions_strip_whole_prefix(#[case] allowed: Option<Vec<&str>>, #[case] expected: Vec<&str>) {
    let names = allowed.map(|values| values.into_iter().map(str::to_owned).collect::<Vec<_>>());
    let mut tools = vec![tool("team-one-read"), tool("team-one-write")];
    filter_permissions(
        &mut tools,
        &server(),
        &PrefixPolicy::default(),
        names.as_deref(),
    );
    assert_eq!(
        tools
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn outcome_keys_use_display_prefix() {
    let mut record = server();
    let mut policy = PrefixPolicy::default();
    assert_eq!(aggregate_server_key(&record, &policy), "team-one");
    record.fields.short_prefix = Some("xyz".to_owned());
    policy.short_prefix_enabled = true;
    assert_eq!(aggregate_server_key(&record, &policy), "xyz");
    policy.short_prefix_enabled = false;
    record.fields.alias = None;
    assert_eq!(aggregate_server_key(&record, &policy), "internal");
    record.fields.server_id.clear();
    assert_eq!(aggregate_server_key(&record, &policy), "unknown");
}

#[test]
fn duplicate_tools_keep_order() {
    let record = server();
    let outcome = ServerOutcome::Ok(ServerListOk { tool_count: 1 });
    let merged = merge_tools(vec![
        (
            aggregate_server_key(&record, &PrefixPolicy::default()),
            vec![tool("same")],
            outcome.clone(),
        ),
        (
            aggregate_server_key(&record, &PrefixPolicy::default()),
            vec![tool("same"), tool("last")],
            ServerOutcome::Ok(ServerListOk { tool_count: 2 }),
        ),
    ]);
    assert_eq!(
        merged
            .tools
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        ["same", "same", "last"]
    );
    assert_eq!(
        merged.outcomes,
        vec![(
            "team-one".to_owned(),
            ServerOutcome::Ok(ServerListOk { tool_count: 2 })
        )]
    );
}

mod access;
mod credentials;
#[path = "tests/fixtures/support.rs"]
mod fixtures;
mod logging;
mod native;

use self::fixtures::{Fake, Mode, REQUEST};
use super::backend::DiscoveryKind;
use crate::mcp::ops_auth::PreparedHeaders;
use crate::mcp::ops_listing::credentials::{CredentialError, Credentials};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::credential_contracts::errors::CredError;
use betterlite_mcp::faults::list_outcomes::{ListFaultCategory, ServerListFault};
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::time::Duration;
use tokio::time::Instant;

struct FailingCredentials;
impl Credentials for FailingCredentials {
    type Prefetched = ();
    async fn prefetch(&self, _servers: &[MCPServer], _auth: Option<&UserAPIKeyAuth>) {}
    fn resolve(
        &self,
        _server: &MCPServer,
        _auth: Option<&UserAPIKeyAuth>,
        _prefetched: &(),
        _headers: &mut PreparedHeaders,
    ) -> impl Future<Output = Result<(), CredentialError>> + Send {
        ready(Err(CredentialError::Spec(CredError::UnsupportedMode(
            "fixture credential failure".to_owned(),
        ))))
    }
}

#[rstest]
#[case::auth(Mode::Http(401), ListFaultCategory::AuthRequired, Some(401))]
#[case::forbidden(Mode::Http(403), ListFaultCategory::Forbidden, Some(403))]
#[case::internal(Mode::Http(500), ListFaultCategory::Internal, Some(500))]
#[case::timeout(Mode::Slow, ListFaultCategory::Timeout, None)]
#[case::panic(Mode::Panic, ListFaultCategory::Internal, None)]
#[tokio::test(start_paused = true)]
async fn failed_server_keeps_healthy(
    #[case] mode: Mode,
    #[case] tag: ListFaultCategory,
    #[case] status_code: Option<u16>,
) {
    let mut fake = Fake::default();
    let mut second = server();
    second.fields.server_id = "other".to_owned();
    second.fields.alias = Some("second".to_owned());
    fake.servers.push(second);
    fake.modes.insert("internal".to_owned(), mode);
    let listing = operations(&fake).tools(&REQUEST).await.unwrap();
    assert_eq!(
        listing
            .tools
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        ["second-read", "second-write"]
    );
    assert_eq!(
        listing.outcomes,
        vec![
            (
                "team-one".to_owned(),
                ServerOutcome::Fault(ServerListFault { tag, status_code })
            ),
            (
                "second".to_owned(),
                ServerOutcome::Ok(ServerListOk { tool_count: 2 })
            )
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn servers_run_together() {
    let mut fake = Fake::default();
    let mut second = server();
    second.fields.server_id = "second".to_owned();
    second.fields.alias = Some("second".to_owned());
    fake.servers.push(second);
    let started = Instant::now();
    let listing = operations(&fake).tools(&REQUEST).await.unwrap();
    assert_eq!(started.elapsed(), Duration::from_secs(2));
    assert_eq!(
        listing
            .tools
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        [
            "team-one-read",
            "team-one-write",
            "second-read",
            "second-write"
        ]
    );
}

#[rstest]
#[case::display(false, "shown")]
#[case::proxy(true, "team-one-read")]
#[tokio::test(start_paused = true)]
async fn filters_before_display(#[case] proxy: bool, #[case] expected: &str) {
    let mut fake = Fake {
        allowed: Some(vec!["read".to_owned(), "write".to_owned()]),
        ..Fake::default()
    };
    let record = fake.servers.first_mut().unwrap();
    record.fields.disallowed_tools = Some(vec!["write".to_owned()]);
    record.fields.tool_name_to_display_name =
        Some(BTreeMap::from([("read".to_owned(), "shown".to_owned())]));
    let mut input = REQUEST;
    input.proxy_mode = proxy;
    let listing = operations(&fake).tools(&input).await.unwrap();
    assert_eq!(listing.tools.len(), 1);
    assert_eq!(listing.tools.first().unwrap().name, expected);
    assert_eq!(listing.tools.first().unwrap().meta.is_some(), proxy);
    assert_eq!(
        listing.outcomes,
        vec![(
            "team-one".to_owned(),
            ServerOutcome::Ok(ServerListOk { tool_count: 1 })
        )]
    );
}

#[tokio::test(start_paused = true)]
async fn empty_permissions_hide_tools() {
    let mut fake = Fake {
        allowed: Some(Vec::new()),
        ..Fake::default()
    };
    let listing = operations(&fake).tools(&REQUEST).await.unwrap();
    assert!(listing.tools.is_empty());
    assert_eq!(
        listing.outcomes,
        vec![(
            "team-one".to_owned(),
            ServerOutcome::Ok(ServerListOk { tool_count: 0 })
        )]
    );
    fake.scope_status = 503;
    let failed = operations(&fake).tools(&REQUEST).await.unwrap();
    assert_eq!(
        failed.outcomes,
        vec![(
            "team-one".to_owned(),
            ServerOutcome::Fault(ServerListFault {
                tag: ListFaultCategory::Internal,
                status_code: None
            })
        )]
    );
}

#[tokio::test(start_paused = true)]
async fn scope_failure_policy() {
    let mut fake = Fake {
        scope_status: 403,
        ..Fake::default()
    };
    let error = operations(&fake).tools(&REQUEST).await.unwrap_err();
    assert!(matches!(
        error,
        super::error::Error::Scope(Denial::Forbidden { .. })
    ));
    fake.scope_status = 500;
    let listing = operations(&fake).tools(&REQUEST).await.unwrap();
    assert!(listing.tools.is_empty());
    assert!(listing.outcomes.is_empty());
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn warmup_tracks_requested_tool() {
    let fake = Fake::default();
    let engine = operations(&fake);
    let input = REQUEST;
    let record = fake.servers.first().unwrap();
    engine.warm_up(None, "read", &fake.servers, &input).await;
    engine.warm_up(Some(record), "read", &[], &input).await;
    assert!(fake.calls.lock().unwrap().is_empty());
    engine
        .warm_up(Some(record), "read", &fake.servers, &input)
        .await;
    engine
        .warm_up(Some(record), "read", &fake.servers, &input)
        .await;
    assert_eq!(*fake.calls.lock().unwrap(), ["internal"]);
    engine
        .warm_up(Some(record), "different", &fake.servers, &input)
        .await;
    assert_eq!(*fake.calls.lock().unwrap(), ["internal", "internal"]);
}

#[tokio::test(start_paused = true)]
async fn failed_warmup_is_retryable() {
    let mut fake = Fake::default();
    fake.modes.insert("internal".to_owned(), Mode::Http(401));
    let engine = operations(&fake);
    let record = fake.servers.first().unwrap();
    engine
        .warm_up(Some(record), "read", &fake.servers, &REQUEST)
        .await;
    engine
        .warm_up(Some(record), "read", &fake.servers, &REQUEST)
        .await;
    assert_eq!(*fake.calls.lock().unwrap(), ["internal", "internal"]);
    fake.scope_status = 500;
    operations(&fake)
        .warm_up(Some(record), "read", &fake.servers, &REQUEST)
        .await;
    assert_eq!(fake.calls.lock().unwrap().len(), 2);
}

#[rstest]
#[case::prompts(DiscoveryKind::Prompts)]
#[case::resources(DiscoveryKind::Resources)]
#[case::templates(DiscoveryKind::Templates)]
#[tokio::test]
async fn discovery_keeps_healthy(#[case] kind: DiscoveryKind) {
    let mut fake = Fake::default();
    let mut second = server();
    second.fields.server_id = "second".to_owned();
    fake.servers.push(second);
    fake.modes.insert("internal".to_owned(), Mode::Panic);
    let items = operations(&fake).discover(kind, &REQUEST).await;
    let count = match kind {
        DiscoveryKind::Prompts => items.prompts.len(),
        DiscoveryKind::Resources => items.resources.len(),
        DiscoveryKind::Templates => items.templates.len(),
    };
    assert_eq!(count, 1);
    assert_eq!(*fake.calls.lock().unwrap(), ["internal", "second"]);
    fake.scope_status = 403;
    let denied = operations(&fake).discover(kind, &REQUEST).await;
    assert!(denied.prompts.is_empty());
    assert!(denied.resources.is_empty());
    assert!(denied.templates.is_empty());
}

#[tokio::test(start_paused = true)]
async fn credential_failure_empties_listing() {
    let fake = Fake::default();
    let engine = Operations {
        source: fake.clone(),
        credentials: FailingCredentials,
        access: fake.clone(),
        log: Disabled,
        prefixes: PrefixPolicy::default(),
        timeout: Duration::from_secs(5),
    };
    let listing = engine.tools(&REQUEST).await.unwrap();
    assert!(listing.tools.is_empty());
    assert!(listing.outcomes.is_empty());
    assert!(fake.calls.lock().unwrap().is_empty());
}
