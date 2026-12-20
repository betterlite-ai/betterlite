#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_core::agents::AgentResponse;
use betterlite_core::agents::json::AgentJson;
use betterlite_server_base::caller_identity::PROXY_ADMIN_ROLE;

use crate::agent_endpoints::agent_writes::tests::support::FakeFeature;
use crate::agent_endpoints::agent_writes::tests::support::FakeReads;
use crate::agent_endpoints::agent_writes::tests::support::FakeRegistry;
use crate::agent_endpoints::agent_writes::tests::support::FakeStore;
use crate::agent_endpoints::agent_writes::tests::support::FakeUrls;
use crate::agent_endpoints::agent_writes::tests::support::Reply;
use crate::agent_endpoints::agent_writes::tests::support::StoreFailure;
use crate::agent_endpoints::agent_writes::tests::support::caller;
use crate::agent_endpoints::agent_writes::tests::support::lock;
use crate::agent_endpoints::agent_writes::tests::support::send;
use crate::agent_endpoints::agent_writes::tests::support::state;

const AGENT_PATH: &str = "/v1/agents/agent-1";
const ADMIN: &str = PROXY_ADMIN_ROLE;
const STORED_AGENT: &str =
    r#"{"agent_id":"agent-1","agent_name":"stored-name","agent_card_params":{}}"#;

fn urls() -> Arc<FakeUrls> {
    Arc::new(FakeUrls::new())
}

fn allow() -> FakeFeature {
    FakeFeature { denial: false }
}

async fn delete(
    reads: Arc<FakeReads>,
    store: Arc<FakeStore>,
    registry: Arc<FakeRegistry>,
) -> Reply {
    let admin = caller(ADMIN, Some("admin-1"));
    let test_state = state(store, reads, urls(), registry, allow());
    send(test_state, "DELETE", AGENT_PATH, None, Some(&admin)).await
}

fn detail(reply: &Reply) -> String {
    let body = reply.json::<AgentJson>();
    body.pointer("/detail")
        .and_then(AgentJson::as_str)
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn delete_answers_404_with_the_in_db_text() {
    let fake_store = Arc::new(FakeStore::answering(
        serde_json::from_str(STORED_AGENT).unwrap(),
    ));
    let fake_registry = Arc::new(FakeRegistry::empty());
    let reply = delete(
        Arc::new(FakeReads::over(None)),
        Arc::clone(&fake_store),
        Arc::clone(&fake_registry),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(detail(&reply), "Agent with ID agent-1 not found in DB.");
    assert!(fake_store.records().deleted.is_empty());
    assert!(lock(&fake_registry.deregistered).is_empty());
}

#[tokio::test]
async fn delete_calls_the_store_then_deregisters_the_stored_name() {
    let fake_store = Arc::new(FakeStore::answering(
        serde_json::from_str(STORED_AGENT).unwrap(),
    ));
    let fake_registry = Arc::new(FakeRegistry::empty());
    let existing: AgentResponse = serde_json::from_str(STORED_AGENT).unwrap();
    let reply = delete(
        Arc::new(FakeReads::over(Some(existing))),
        Arc::clone(&fake_store),
        Arc::clone(&fake_registry),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body = reply.json::<AgentJson>();
    assert_eq!(
        body.pointer("/message")
            .and_then(AgentJson::as_str)
            .unwrap(),
        "Agent agent-1 deleted successfully"
    );
    let records = fake_store.records();
    assert_eq!(*records.deleted, vec![String::from("agent-1")]);
    assert_eq!(
        *lock(&fake_registry.deregistered),
        vec![String::from("stored-name")]
    );
}

#[tokio::test]
async fn delete_answers_a_store_failure_as_500_and_keeps_the_registry() {
    let failure = FakeStore::failing(
        serde_json::from_str(STORED_AGENT).unwrap(),
        StoreFailure::Database,
    );
    let fake_registry = Arc::new(FakeRegistry::empty());
    let existing: AgentResponse = serde_json::from_str(STORED_AGENT).unwrap();
    let reply = delete(
        Arc::new(FakeReads::over(Some(existing))),
        Arc::new(failure),
        Arc::clone(&fake_registry),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(lock(&fake_registry.deregistered).is_empty());
}

#[tokio::test]
async fn delete_answers_a_read_failure_as_500() {
    let fake_store = Arc::new(FakeStore::answering(
        serde_json::from_str(STORED_AGENT).unwrap(),
    ));
    let reply = delete(
        Arc::new(FakeReads::failing_row("the row read broke")),
        Arc::clone(&fake_store),
        Arc::new(FakeRegistry::empty()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(detail(&reply), "the row read broke");
    assert!(fake_store.records().deleted.is_empty());
}
