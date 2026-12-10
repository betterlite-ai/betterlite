#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_auth::agent_identity::legacy::LEGACY_IDENTITY_MESSAGE;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::{AgentConfig, PatchAgentRequest};
use betterlite_server_base::caller_identity::PROXY_ADMIN_ROLE;
use rstest::rstest;

use super::body::ExistingWriteBody as _;

use crate::agent_endpoints::agent_writes::tests::support::FakeFeature;
use crate::agent_endpoints::agent_writes::tests::support::FakeReads;
use crate::agent_endpoints::agent_writes::tests::support::FakeRegistry;
use crate::agent_endpoints::agent_writes::tests::support::FakeStore;
use crate::agent_endpoints::agent_writes::tests::support::FakeUrls;
use crate::agent_endpoints::agent_writes::tests::support::PROXY_BASE;
use crate::agent_endpoints::agent_writes::tests::support::Reply;
use crate::agent_endpoints::agent_writes::tests::support::caller;
use crate::agent_endpoints::agent_writes::tests::support::core_agent;
use crate::agent_endpoints::agent_writes::tests::support::lock;
use crate::agent_endpoints::agent_writes::tests::support::send;
use crate::agent_endpoints::agent_writes::tests::support::state;

const AGENT_PATH: &str = "/v1/agents/agent-1";
const ADMIN: &str = PROXY_ADMIN_ROLE;
const OLD_AGENT: &str = r#"{"agent_id":"agent-1","agent_name":"old-name","agent_card_params":{}}"#;
const BOUND_AGENT: &str = r#"{"agent_id":"agent-1","agent_name":"old-name","agent_card_params":{},"identity":{"agent_id":"agent-1","provider":"microsoft_entra","tenant_id":"00000000-0000-0000-0000-000000000001","client_id":"00000000-0000-0000-0000-000000000002","issuer":"https://login.microsoftonline.com/00000000-0000-0000-0000-000000000001/v2.0","revision":"rev-1"}}"#;
const IDENTITY_BODY: &str = r#"{"agent_name":"new-name","identity":{"provider":"microsoft_entra","tenant_id":"00000000-0000-0000-0000-000000000001","client_id":"00000000-0000-0000-0000-000000000002"},"litellm_params":{"identity":{"provider":"microsoft_entra"}}}"#;
const RENAME_CARD_BODY: &str = r#"{"agent_name":"new-name","agent_card_params":{"protocolVersion":"1.0","url":"http://upstream.test/"}}"#;
const RENAME_BODY: &str = r#"{"agent_name":"renamed"}"#;
const NAMELESS_CARD_BODY: &str =
    r#"{"agent_card_params":{"protocolVersion":"1.0","url":"http://upstream.test/"}}"#;
const NAMED_CARD_BODY: &str = r#"{"agent_name":"renamed","agent_card_params":{"protocolVersion":"0.3.0-rc1","url":"http://upstream.test/"}}"#;
const LEGACY_BODY: &str =
    r#"{"agent_name":"new-name","litellm_params":{"identity":{"provider":"microsoft_entra"}}}"#;

fn store(result: &str) -> Arc<FakeStore> {
    Arc::new(FakeStore::answering(serde_json::from_str(result).unwrap()))
}

fn renamed_store() -> Arc<FakeStore> {
    Arc::new(FakeStore::answering(core_agent("agent-1", "new-name")))
}

fn reads(existing: Option<&str>) -> Arc<FakeReads> {
    Arc::new(FakeReads::over(
        existing.map(|text| serde_json::from_str(text).unwrap()),
    ))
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

async fn write(
    method: &str,
    body: &str,
    reads: Arc<FakeReads>,
    store: Arc<FakeStore>,
    registry: Arc<FakeRegistry>,
) -> Reply {
    let admin = caller(ADMIN, Some("admin-1"));
    let test_state = state(store, reads, urls(), registry, allow());
    send(test_state, method, AGENT_PATH, Some(body), Some(&admin)).await
}

fn detail(reply: &Reply) -> String {
    let body = reply.json::<AgentJson>();
    body.pointer("/detail")
        .and_then(AgentJson::as_str)
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn put_answers_404_before_the_identity_check() {
    let fake_store = store(OLD_AGENT);
    let fake_registry = registry();
    let reply = write(
        "PUT",
        IDENTITY_BODY,
        reads(None),
        Arc::clone(&fake_store),
        Arc::clone(&fake_registry),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(detail(&reply), "Agent with ID agent-1 not found");
    assert!(fake_store.records().updated.is_empty());
    assert!(lock(&fake_registry.deregistered).is_empty());
}

#[tokio::test]
async fn patch_answers_404_with_the_same_text() {
    let reply = write(
        "PATCH",
        RENAME_BODY,
        reads(None),
        store(OLD_AGENT),
        registry(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(detail(&reply), "Agent with ID agent-1 not found");
}

#[rstest]
#[case::put("PUT")]
#[case::patch("PATCH")]
#[tokio::test]
async fn put_and_patch_validate_the_identity_against_the_stored_binding(#[case] method: &str) {
    let fake_store = store(OLD_AGENT);
    let reply = write(
        method,
        RENAME_BODY,
        reads(Some(BOUND_AGENT)),
        Arc::clone(&fake_store),
        registry(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{method}");
    assert_eq!(
        detail(&reply),
        "Configure trusted JWT issuer and audience validation for this Entra tenant first",
        "{method}"
    );
    assert!(fake_store.records().updated.is_empty(), "{method}");
    assert!(fake_store.records().patched.is_empty(), "{method}");
}

#[tokio::test]
async fn put_merges_the_card_and_swaps_the_registry_entry_by_the_old_name() {
    let fake_store = renamed_store();
    let fake_registry = registry();
    let reply = write(
        "PUT",
        RENAME_CARD_BODY,
        reads(Some(OLD_AGENT)),
        Arc::clone(&fake_store),
        Arc::clone(&fake_registry),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let records = fake_store.records();
    let updated = records.updated.first().unwrap();
    assert_eq!(updated.agent_id, "agent-1");
    assert_eq!(updated.updated_by, "admin-1");
    assert_eq!(updated.agent.agent_name, "new-name");
    let card = updated.agent.agent_card_params.as_ref().unwrap();
    let value = serde_json::to_value(card).unwrap();
    assert_eq!(
        value.pointer("/name").and_then(AgentJson::as_str).unwrap(),
        "new-name"
    );
    assert_eq!(
        value
            .pointer("/provider/url")
            .and_then(AgentJson::as_str)
            .unwrap(),
        PROXY_BASE
    );
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(records);
    assert_eq!(
        *lock(&fake_registry.deregistered),
        vec![String::from("old-name")]
    );
    let registered = lock(&fake_registry.registered);
    assert_eq!(registered.len(), 1);
    assert_eq!(registered.first().unwrap().agent_name, "new-name");
}

#[tokio::test]
async fn patch_without_a_card_keeps_the_stored_card() {
    let fake_store = store(OLD_AGENT);
    let fake_registry = registry();
    let reply = write(
        "PATCH",
        RENAME_BODY,
        reads(Some(OLD_AGENT)),
        Arc::clone(&fake_store),
        Arc::clone(&fake_registry),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let records = fake_store.records();
    let patched = records.patched.first().unwrap();
    assert_eq!(patched.agent_id, "agent-1");
    assert!(patched.agent.agent_card_params.is_none());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(records);
    assert_eq!(
        *lock(&fake_registry.deregistered),
        vec![String::from("old-name")]
    );
}

#[tokio::test]
async fn patch_with_a_nameless_card_leaves_the_card_name_out() {
    let fake_store = store(OLD_AGENT);
    let reply = write(
        "PATCH",
        NAMELESS_CARD_BODY,
        reads(Some(OLD_AGENT)),
        Arc::clone(&fake_store),
        registry(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let records = fake_store.records();
    let patched = records.patched.first().unwrap();
    let card = patched.agent.agent_card_params.as_ref().unwrap();
    let value = serde_json::to_value(card).unwrap();
    assert!(value.pointer("/name").is_none());
    assert_eq!(
        value.pointer("/url").and_then(AgentJson::as_str).unwrap(),
        "http://upstream.test/"
    );
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(records);
}

#[tokio::test]
async fn patch_merges_a_card_under_the_requested_agent_name() {
    let fake_store = store(OLD_AGENT);
    let reply = write(
        "PATCH",
        NAMED_CARD_BODY,
        reads(Some(OLD_AGENT)),
        Arc::clone(&fake_store),
        registry(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let records = fake_store.records();
    let patched = records.patched.first().unwrap();
    let card = patched.agent.agent_card_params.as_ref().unwrap();
    let value = serde_json::to_value(card).unwrap();
    assert_eq!(
        value.pointer("/name").and_then(AgentJson::as_str).unwrap(),
        "renamed"
    );
    assert_eq!(
        value
            .pointer("/protocolVersion")
            .and_then(AgentJson::as_str)
            .unwrap(),
        "0.3"
    );
    assert_eq!(
        value.pointer("/url").and_then(AgentJson::as_str).unwrap(),
        "http://upstream.test/"
    );
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(records);
}

#[tokio::test]
async fn a_failed_registry_write_answers_500_after_the_deregistration() {
    let fake_store = store(OLD_AGENT);
    let mut failing_registry = FakeRegistry::empty();
    failing_registry.register_failure = true;
    let fake_registry = Arc::new(failing_registry);
    let reply = write(
        "PUT",
        RENAME_CARD_BODY,
        reads(Some(OLD_AGENT)),
        fake_store,
        Arc::clone(&fake_registry),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        *lock(&fake_registry.deregistered),
        vec![String::from("old-name")]
    );
}

#[tokio::test]
async fn patch_without_a_caller_id_stores_unknown_as_the_updater() {
    let fake_store = store(OLD_AGENT);
    let admin = caller(ADMIN, None);
    let test_state = state(
        Arc::clone(&fake_store),
        reads(Some(OLD_AGENT)),
        urls(),
        registry(),
        allow(),
    );
    let reply = send(
        test_state,
        "PATCH",
        AGENT_PATH,
        Some(RENAME_BODY),
        Some(&admin),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        fake_store.records().patched.first().unwrap().updated_by,
        "unknown"
    );
}

#[test]
fn the_legacy_identity_is_the_litellm_params_map_on_both_bodies() {
    let config: AgentConfig = serde_json::from_str(LEGACY_BODY).unwrap();
    assert!(config.legacy_identity().unwrap().contains_key("identity"));
    let patch: PatchAgentRequest = serde_json::from_str(LEGACY_BODY).unwrap();
    assert!(patch.legacy_identity().unwrap().contains_key("identity"));
    let plain_config: AgentConfig = serde_json::from_str(RENAME_BODY).unwrap();
    assert!(plain_config.legacy_identity().is_none());
    let plain_patch: PatchAgentRequest = serde_json::from_str(RENAME_BODY).unwrap();
    assert!(plain_patch.legacy_identity().is_none());
}

#[rstest]
#[case::put("PUT")]
#[case::patch("PATCH")]
#[tokio::test]
async fn put_and_patch_reject_the_legacy_identity_after_the_stored_identity_check(
    #[case] method: &str,
) {
    let fake_store = store(OLD_AGENT);
    let reply = write(
        method,
        LEGACY_BODY,
        reads(Some(OLD_AGENT)),
        Arc::clone(&fake_store),
        registry(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{method}");
    assert_eq!(detail(&reply), LEGACY_IDENTITY_MESSAGE, "{method}");
    assert!(fake_store.records().updated.is_empty(), "{method}");
    assert!(fake_store.records().patched.is_empty(), "{method}");
}
