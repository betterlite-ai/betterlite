#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_core::agents::json::AgentJson;
use betterlite_server_base::caller_identity::PROXY_ADMIN_ROLE;
use uuid::Uuid;

use crate::agent_credentials::REDACTED_BY_LITELM;
use crate::agent_endpoints::agent_writes::tests::support::FakeFeature;
use crate::agent_endpoints::agent_writes::tests::support::FakeReads;
use crate::agent_endpoints::agent_writes::tests::support::FakeRegistry;
use crate::agent_endpoints::agent_writes::tests::support::FakeStore;
use crate::agent_endpoints::agent_writes::tests::support::FakeUrls;
use crate::agent_endpoints::agent_writes::tests::support::PROXY_BASE;
use crate::agent_endpoints::agent_writes::tests::support::Reply;
use crate::agent_endpoints::agent_writes::tests::support::StoreFailure;
use crate::agent_endpoints::agent_writes::tests::support::caller;
use crate::agent_endpoints::agent_writes::tests::support::core_agent;
use crate::agent_endpoints::agent_writes::tests::support::lock;
use crate::agent_endpoints::agent_writes::tests::support::send;
use crate::agent_endpoints::agent_writes::tests::support::state;

const POST_PATH: &str = "/v1/agents";
const ADMIN: &str = PROXY_ADMIN_ROLE;
const PLAIN_BODY: &str = r#"{"agent_name":"writer"}"#;
const CARD_BODY: &str = r#"{"agent_name":"writer","agent_card_params":{"protocolVersion":"1.0","name":"Card Agent","description":"d","url":"http://upstream.test/","version":"1.0.0","defaultInputModes":["text"],"defaultOutputModes":["text"],"capabilities":{"streaming":true},"skills":[]}}"#;
const IDENTITY_BODY: &str = r#"{"agent_name":"writer","identity":{"provider":"microsoft_entra","tenant_id":"00000000-0000-0000-0000-000000000001","client_id":"00000000-0000-0000-0000-000000000002"},"litellm_params":{"identity":{"provider":"microsoft_entra"}}}"#;
const LEGACY_BODY: &str =
    r#"{"agent_name":"writer","litellm_params":{"identity":{"provider":"microsoft_entra"}}}"#;
const UNSUPPORTED_CARD: &str = r#"{"agent_name":"writer","agent_card_params":{"protocolVersion":"2.0","url":"http://upstream.test/"}}"#;
const GUARDED_RESULT: &str = r#"{"agent_id":"agent-1","agent_name":"writer","agent_card_params":{},"kill_switch":{"url":"https://hooks.example.com/stop","auth":{"type":"bearer","token":"secret-token"}}}"#;

fn store(result: &str) -> Arc<FakeStore> {
    Arc::new(FakeStore::answering(serde_json::from_str(result).unwrap()))
}

fn plain_store() -> Arc<FakeStore> {
    Arc::new(FakeStore::answering(core_agent("agent-1", "writer")))
}

fn reads() -> Arc<FakeReads> {
    Arc::new(FakeReads::over(None))
}

fn urls() -> Arc<FakeUrls> {
    Arc::new(FakeUrls::new())
}

fn registry() -> Arc<FakeRegistry> {
    Arc::new(FakeRegistry::empty())
}

fn allow() -> FakeFeature {
    FakeFeature { denial: false }
}

async fn post(
    body: &str,
    user_id: Option<&str>,
    store: Arc<FakeStore>,
    registry: Arc<FakeRegistry>,
) -> Reply {
    let admin = caller(ADMIN, user_id);
    let test_state = state(store, reads(), urls(), registry, allow());
    send(test_state, "POST", POST_PATH, Some(body), Some(&admin)).await
}

#[tokio::test]
async fn create_validates_the_identity_before_the_legacy_params() {
    let fake_store = plain_store();
    let reply = post(
        IDENTITY_BODY,
        Some("admin-1"),
        Arc::clone(&fake_store),
        registry(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let body = reply.json::<AgentJson>();
    assert_eq!(
        body.pointer("/detail").and_then(AgentJson::as_str).unwrap(),
        "Configure trusted JWT issuer and audience validation for this Entra tenant first"
    );
    assert!(fake_store.records().added.is_empty());
}

#[tokio::test]
async fn create_rejects_the_legacy_identity_after_a_valid_identity_request() {
    let fake_store = plain_store();
    let reply = post(
        LEGACY_BODY,
        Some("admin-1"),
        Arc::clone(&fake_store),
        registry(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let body = reply.json::<AgentJson>();
    assert_eq!(
        body.pointer("/detail").and_then(AgentJson::as_str).unwrap(),
        "litellm_params.identity is not supported: bind an Entra application through the top-level identity field"
    );
    assert!(fake_store.records().added.is_empty());
}

#[tokio::test]
async fn create_answers_the_name_conflict_before_any_write() {
    let fake_store = plain_store();
    let reply = post(
        PLAIN_BODY,
        Some("admin-1"),
        Arc::clone(&fake_store),
        Arc::new(FakeRegistry::holding("writer")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let body = reply.json::<AgentJson>();
    assert_eq!(
        body.pointer("/detail").and_then(AgentJson::as_str).unwrap(),
        "Agent with name writer already exists"
    );
    assert!(fake_store.records().added.is_empty());
}

#[tokio::test]
async fn create_pre_generates_the_agent_id_and_merges_the_card() {
    let fake_store = plain_store();
    let reply = post(
        CARD_BODY,
        Some("admin-1"),
        Arc::clone(&fake_store),
        registry(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let records = fake_store.records();
    let added = records.added.first().unwrap();
    let generated = added.agent_id.clone().unwrap();
    assert_eq!(Uuid::parse_str(&generated).unwrap().get_version_num(), 4);
    let card = added.agent.agent_card_params.as_ref().unwrap();
    let value = serde_json::to_value(card).unwrap();
    assert_eq!(
        value.pointer("/name").and_then(AgentJson::as_str).unwrap(),
        "Card Agent"
    );
    assert_eq!(
        value
            .pointer("/provider/url")
            .and_then(AgentJson::as_str)
            .unwrap(),
        PROXY_BASE
    );
    assert_eq!(
        value.pointer("/url").and_then(AgentJson::as_str).unwrap(),
        "http://upstream.test/"
    );
    assert!(value.get("supportedInterfaces").is_none());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(records);
}

#[tokio::test]
async fn create_without_a_card_stores_no_id_and_no_card() {
    let fake_store = plain_store();
    let reply = post(
        PLAIN_BODY,
        Some("admin-1"),
        Arc::clone(&fake_store),
        registry(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let records = fake_store.records();
    let added = records.added.first().unwrap();
    assert!(added.agent_id.is_none());
    assert!(added.agent.agent_card_params.is_none());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(records);
}

#[tokio::test]
async fn create_answers_the_unsupported_protocol_version() {
    let fake_store = plain_store();
    let reply = post(
        UNSUPPORTED_CARD,
        Some("admin-1"),
        Arc::clone(&fake_store),
        registry(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let body = reply.json::<AgentJson>();
    assert_eq!(
        body.pointer("/detail").and_then(AgentJson::as_str).unwrap(),
        "Unsupported protocolVersion '2.0'. Supported versions: 0.3, 1.0."
    );
    assert!(fake_store.records().added.is_empty());
}

#[tokio::test]
async fn create_stores_the_caller_id_or_unknown_as_the_creator() {
    let fake_store = plain_store();
    let reply = post(
        PLAIN_BODY,
        Some("admin-1"),
        Arc::clone(&fake_store),
        registry(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        fake_store.records().added.first().unwrap().created_by,
        "admin-1"
    );
    let anonymous_store = plain_store();
    let anonymous_reply = post(PLAIN_BODY, None, Arc::clone(&anonymous_store), registry()).await;
    assert_eq!(anonymous_reply.status, StatusCode::OK);
    assert_eq!(
        anonymous_store.records().added.first().unwrap().created_by,
        "unknown"
    );
}

#[tokio::test]
async fn create_registers_the_stored_result_and_answers_it_redacted() {
    let fake_store = store(GUARDED_RESULT);
    let fake_registry = registry();
    let reply = post(
        PLAIN_BODY,
        Some("admin-1"),
        Arc::clone(&fake_store),
        Arc::clone(&fake_registry),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let registered = lock(&fake_registry.registered);
    assert_eq!(registered.len(), 1);
    assert_eq!(registered.first().unwrap().agent_name, "writer");
    let body = reply.json::<AgentJson>();
    assert_eq!(
        body.pointer("/agent_id")
            .and_then(AgentJson::as_str)
            .unwrap(),
        "agent-1"
    );
    assert_eq!(
        body.pointer("/kill_switch/auth/token")
            .and_then(AgentJson::as_str)
            .unwrap(),
        REDACTED_BY_LITELM
    );
}

#[tokio::test]
async fn create_answers_200_when_the_registry_record_cannot_be_built() {
    let fake_store = plain_store();
    let mut fake_registry = FakeRegistry::empty();
    fake_registry.register_failure = true;
    let reply = post(
        PLAIN_BODY,
        Some("admin-1"),
        Arc::clone(&fake_store),
        Arc::new(fake_registry),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(fake_store.records().added.len(), 1);
}

#[tokio::test]
async fn create_answers_a_store_conflict_as_409() {
    let failure = FakeStore::failing(core_agent("agent-1", "writer"), StoreFailure::Conflict);
    let reply = post(PLAIN_BODY, Some("admin-1"), Arc::new(failure), registry()).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
}
