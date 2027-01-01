#![cfg(test)]

use betterlite_auth::admitted_user::{ReadFault, UserReads};
use betterlite_auth::auth_cache::keys::USER_NO_MCP_PERMISSION;
use betterlite_auth::ui_session_identity::UiSessionTeams;
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_mcp::auth::object_permission_hydration::reads::{
    CachedLink, ObjectPermissionReads, OrgPermissionLink,
};
use betterlite_mcp::auth::object_permission_hydration::record::AGENT_NO_PERMISSION_SENTINEL;
use betterlite_models::decisions::Json;
use rstest::rstest;

use super::super::Grants;
use super::super::tests::FIXTURES;
use super::LookupError;
use crate::routes::tests::{ReplicaPair, empty_config, state_over};

#[tokio::test]
async fn session_ports_report_the_absent_database() {
    let grants = Grants::new(&state_over(&empty_config(), None));
    let input = grants.inputs().await.unwrap();
    let models = input.models();
    let reads = &input.policy(&models);
    assert!(!ObjectPermissionReads::has_database(&reads));
    assert!(!UiSessionTeams::has_database(&input.callers.users));
    assert!(!UserReads::has_database(&input.callers.users));
    assert!(reads.server_rows().is_none());
    let fault = reads
        .user_object_permission_link("alice", true)
        .await
        .unwrap_err();
    assert!(matches!(fault, LookupError::User(ReadFault::Refused)));
    assert_eq!(
        reads.agent_object_permission_link("bot").await.unwrap(),
        None
    );
}

#[tokio::test]
async fn links_use_the_shared_auth_cache() {
    let state = state_over(&empty_config(), None);
    state
        .shared
        .auth_cache
        .update_cache_ttl(Some(75.0_f64), None);
    let grants = Grants::new(&state);
    let input = grants.inputs().await.unwrap();
    let models = input.models();
    let reads = &input.policy(&models);

    let ttl = reads.management_ttl();
    assert_eq!(ttl.to_bits(), 75.0_f64.to_bits());
    let name = "user_object_permission_id:alice";
    assert_eq!(
        reads.cached_link(name).await.unwrap(),
        CachedLink::NoUsableLink
    );
    reads.store_link(name, "", ttl).await.unwrap();
    assert_eq!(
        reads.cached_link(name).await.unwrap(),
        CachedLink::NoUsableLink
    );
    reads.store_link(name, "own", ttl).await.unwrap();
    assert_eq!(
        reads.cached_link(name).await.unwrap(),
        CachedLink::Id("own".to_owned())
    );
    assert_eq!(
        state.shared.auth_cache.get(name, true),
        Some(Json::Text(String::from("own")))
    );
}

#[rstest]
#[case::user("user_object_permission_id:alice", USER_NO_MCP_PERMISSION)]
#[case::agent("agent_object_permission_id:bot", AGENT_NO_PERMISSION_SENTINEL)]
#[tokio::test]
async fn cached_markers_mean_no_permission(#[case] key: &str, #[case] marker: &str) {
    let grants = Grants::new(&state_over(&empty_config(), None));
    let input = grants.inputs().await.unwrap();
    let models = input.models();
    let reads = &input.policy(&models);
    reads.store_link(key, marker, 75.0_f64).await.unwrap();
    assert_eq!(
        reads.cached_link(key).await.unwrap(),
        CachedLink::NoPermission
    );
}

#[tokio::test]
async fn permission_links_expire_with_the_supplied_ttl() {
    let grants = Grants::new(&state_over(&empty_config(), None));
    let input = grants.inputs().await.unwrap();
    let models = input.models();
    let reads = &input.policy(&models);
    let long = "user_object_permission_id:alice";
    let short = "user_object_permission_id:bob";
    reads.store_link(long, "own", 600.0_f64).await.unwrap();
    reads.store_link(short, "other", 60.0_f64).await.unwrap();
    let memory = grants.cache.cache.in_memory_cache_for(long);
    let entries = memory.ttl_entries().unwrap();
    let expiry = |name: &str| entries.iter().find(|(key, _)| key == name).unwrap().1;
    assert!(expiry(long) > expiry(short));
}

#[tokio::test]
async fn session_lookup_reads_the_named_user_and_team() {
    let pair = ReplicaPair::open().await;
    pair.seed(FIXTURES).await;
    pair.seed(r#"INSERT INTO "LiteLLM_UserTable" (user_id) VALUES ('unassigned')"#)
        .await;
    let grants = Grants::new(&state_over(&empty_config(), Some(pair.stores.clone())));
    let input = grants.inputs().await.unwrap();
    let models = input.models();
    let reads = &input.policy(&models);
    assert!(ObjectPermissionReads::has_database(&reads));
    assert!(UiSessionTeams::has_database(&input.callers.users));
    assert!(UserReads::has_database(&input.callers.users));
    let users = &input.callers.users;
    let row = users.user_by_id("alice", true).await.unwrap().unwrap();
    assert_eq!(
        users.user_teams("alice", true).await.unwrap(),
        Some(row.teams)
    );
    let linked = reads
        .user_object_permission_link("alice", true)
        .await
        .unwrap();
    assert_eq!(linked.as_deref(), Some("own"));
    let absent = reads
        .user_object_permission_link("unassigned", true)
        .await
        .unwrap();
    assert_eq!(absent, None);
    let own = reads.permission("own", true).await.unwrap().unwrap();
    assert_eq!(own.object_permission_id, "own");
    let fault = reads.permission("missing", true).await.unwrap_err();
    assert!(matches!(fault, LookupError::Permission(_)));
    let team = reads
        .team_permission("current", true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(team.object_permission_id, "team");
    pair.close().await;
}

#[tokio::test]
async fn ceiling_links_come_from_their_principals() {
    let pair = ReplicaPair::open().await;
    pair.seed(FIXTURES).await;
    pair.seed(r#"
        INSERT INTO "LiteLLM_BudgetTable" (budget_id,created_by,updated_by) VALUES ('b','test','test');
        INSERT INTO "LiteLLM_OrganizationTable" (organization_id,organization_alias,budget_id,models,created_by,updated_by,object_permission_id)
            VALUES ('org','Org','b','{}','test','test','team');
        INSERT INTO "LiteLLM_AgentsTable" (agent_id,agent_name,agent_card_params,created_by,updated_by,object_permission_id)
            VALUES ('bot','bot','{}','test','test','other');
        INSERT INTO "LiteLLM_EndUserTable" (user_id,blocked,object_permission_id) VALUES ('end',FALSE,'own');
    "#).await;
    let grants = Grants::new(&state_over(&empty_config(), Some(pair.stores.clone())));
    let input = grants.inputs().await.unwrap();
    let models = input.models();
    let reads = &input.policy(&models);
    assert_eq!(
        reads.org_object_permission_link("org").await.unwrap(),
        OrgPermissionLink::Named("team".to_owned())
    );
    assert_eq!(
        reads.org_object_permission_link("absent").await.unwrap(),
        OrgPermissionLink::NoPermission
    );
    assert_eq!(
        reads
            .agent_object_permission_link("bot")
            .await
            .unwrap()
            .as_deref(),
        Some("other")
    );
    let end = reads.end_user_entitlement("end").await.unwrap().unwrap();
    assert_eq!(end.object_permission_id.as_deref(), Some("own"));
    pair.close().await;
}
