use std::sync::Arc;

use betterlite_auth::auth_end_users::object::EndUserRequest;
use betterlite_auth::auth_resource_grants::vector_store::VectorStoreCheckError;
use betterlite_auth::central_auth_checks::input::EndUserFetch;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use super::{
    assert_permission_rows, budget_config, execute_rows, key_with_object_permission,
    seed_collaborator_rows,
};
use crate::routes::tests::{ReplicaPair, state_for, state_over};
use crate::state::central_auth_checks::CentralPorts;
use crate::state::jwt_provisioning::build::{Built, build};

const SIDE_TEAM: &str = r#"
INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias") VALUES ('SIDE-team', 'SIDE alias');
"#;
const RAG_REQUEST: &str = r#"{"retrieval_config":{"vector_store_id":"vs-1"}}"#;

fn install(pair: Option<&ReplicaPair>) -> Arc<CentralPorts> {
    let state = state_for(&budget_config());
    let tasks = TaskTracker::new();
    state
        .virtual_key_auth
        .central_ports
        .install(&state, || pair.map(|db| db.stores.clone()), &tasks)
        .expect("the shared ports build")
}

// LiteLLM's get_team_object reads prisma_client.db, so a team only the replica holds answers until a probe marks it down; each id lives on one side, so the team cache cannot hide which side answered
#[tokio::test]
async fn team_lookup_reads_the_replica() {
    let pair = ReplicaPair::open().await;
    pair.seed(SIDE_TEAM).await;
    let ports = install(Some(&pair));
    let replica = ports
        .fetches
        .team("replica-team")
        .await
        .expect("the replica team reads")
        .expect("the replica holds the team");
    assert_eq!(
        replica.team.fields.base.team_alias.as_deref(),
        Some("replica alias")
    );
    pair.degrade();
    let writer = ports
        .fetches
        .team("writer-team")
        .await
        .expect("the writer team reads")
        .expect("the writer holds the team");
    assert_eq!(
        writer.team.fields.base.team_alias.as_deref(),
        Some("writer alias")
    );
    pair.close().await;
}

#[rstest]
#[case::healthy(false, "replica")]
#[case::degraded(true, "writer")]
#[tokio::test]
async fn restricted_end_user_registry_follows_the_budget_reader(
    #[case] degraded: bool,
    #[case] side: &str,
) {
    let pair = ReplicaPair::open().await;
    pair.seed(
        r#"INSERT INTO "LiteLLM_BudgetTable" (budget_id, max_budget, created_by, updated_by)
           VALUES ('SIDE', 5, 'seed', 'seed');
           INSERT INTO "LiteLLM_EndUserTable" (user_id, budget_id)
           VALUES ('SIDE-central', 'SIDE'), ('SIDE-jwt', 'SIDE')"#,
    )
    .await;
    let state = state_over(&budget_config(), Some(pair.stores.clone()));
    let ports = build(&state).unwrap();
    if degraded {
        pair.degrade();
    }
    assert_restricted_budgets(&ports, side).await;
    pair.close().await;
}

async fn assert_restricted_budgets(ports: &Built, side: &str) {
    let user = ports
        .central
        .fetches
        .end_user(EndUserFetch {
            end_user_id: &format!("{side}-central"),
            token_end_user_max_budget: None,
            key_end_user_budget_id: None,
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        user.litellm_budget_table.unwrap().budget_id.as_deref(),
        Some(side)
    );
    let jwt = ports
        .services
        .end_users
        .get_end_user_object(&EndUserRequest {
            end_user_id: Some(&format!("{side}-jwt")),
            key_end_user_budget_id: None,
            token_end_user_max_budget: None,
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        jwt.litellm_budget_table.unwrap().budget_id.as_deref(),
        Some(side)
    );
}

async fn assert_budget_spend(ports: &CentralPorts, tag: Decimal, group: Decimal) {
    let tags = ports
        .collaborators
        .tags
        .by_names(vec!["tag-a".to_owned()])
        .await
        .unwrap();
    assert_eq!(tags.first().unwrap().spend, tag);
    let groups = ports
        .collaborators
        .groups
        .by_names(vec!["group-a".to_owned()])
        .await
        .unwrap();
    assert_eq!(groups.first().unwrap().spend, Some(group));
}

#[tokio::test]
async fn revoked_vector_grant_is_denied() {
    let pair = ReplicaPair::open().await;
    let writer = pair.stores.writer.pool.as_ref().unwrap();
    let reader = pair.stores.reader.pool.as_ref().unwrap();
    seed_collaborator_rows(writer).await;
    seed_collaborator_rows(reader).await;
    execute_rows(
        writer,
        r#"
        UPDATE "LiteLLM_TagTable" SET spend = 4;
        UPDATE "LiteLLM_ModelAccessGroupBudgetTable" SET spend = 6;
    "#,
    )
    .await;
    execute_rows(
        reader,
        r#"UPDATE "LiteLLM_ObjectPermissionTable" SET vector_stores = ARRAY['vs-1', 'vs-2']"#,
    )
    .await;
    let ports = install(Some(&pair));
    assert_budget_spend(&ports, Decimal::new(15, 1), Decimal::new(35, 1)).await;
    assert_permission_rows(&ports).await;
    pair.degrade();
    assert_budget_spend(&ports, Decimal::new(4, 0), Decimal::new(6, 0)).await;
    assert_permission_rows(&ports).await;
    pair.close().await;
}

#[tokio::test]
async fn rag_with_key_permission_skips_vector_checks_without_a_database() {
    let ports = install(None);
    let key = key_with_object_permission("missing");
    let body: JsonObject = serde_json::from_str(RAG_REQUEST).unwrap();
    ports
        .collaborators
        .resources
        .check_vector_stores(&body, Some(&key), None)
        .await
        .expect("a deployment without a database skips vector store authorization");
}

#[rstest]
#[case::key("missing", "key_vector_store_access_denied")]
#[case::team("allowed", "team_vector_store_access_denied")]
#[tokio::test]
async fn missing_vector_grant_is_denied(#[case] permission_id: &str, #[case] error_type: &str) {
    let pair = ReplicaPair::open().await;
    pair.seed(
        r#"INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, vector_stores)
           VALUES ('allowed', ARRAY['vs-1'])"#,
    )
    .await;
    let ports = install(Some(&pair));
    let key = key_with_object_permission(permission_id);
    let team =
        serde_json::from_str(r#"{"team_id":"team-a","object_permission_id":"missing"}"#).unwrap();
    let body: JsonObject = serde_json::from_str(RAG_REQUEST).unwrap();
    let result = ports
        .collaborators
        .resources
        .check_vector_stores(&body, Some(&key), Some(&team))
        .await;
    assert!(matches!(
        result,
        Err(VectorStoreCheckError::Denied(denial))
            if denial.code == "401" && denial.error_type == error_type
    ));
    pair.close().await;
}

#[tokio::test]
async fn configured_writer_outage_preserves_vector_lookup_failure() {
    let pair = ReplicaPair::open().await;
    let ports = install(Some(&pair));
    pair.stores.writer.pool.as_ref().unwrap().close();
    let key = key_with_object_permission("missing");
    let resources = &ports.collaborators.resources;
    resources
        .check_vector_stores(&JsonObject::new(), Some(&key), None)
        .await
        .expect("no vector store was requested");
    let body: JsonObject = serde_json::from_str(RAG_REQUEST).unwrap();
    resources
        .check_vector_stores(&body, None, None)
        .await
        .expect("no permission row was referenced");
    let result = resources.check_vector_stores(&body, Some(&key), None).await;
    assert!(matches!(result, Err(VectorStoreCheckError::Lookup(_))));
    pair.close().await;
}

#[rstest]
#[case::replica(false, 7)]
#[case::degraded(true, 3)]
#[tokio::test]
async fn global_spend_chooses_the_store_on_cache_miss(#[case] degraded: bool, #[case] spend: i64) {
    let pair = ReplicaPair::open().await;
    pair.seed(
        r#"INSERT INTO "LiteLLM_UserTable" (user_id, spend)
                 VALUES ('litellm-proxy-budget', 7)"#,
    )
    .await;
    execute_rows(
        pair.stores.writer.pool.as_ref().unwrap(),
        r#"UPDATE "LiteLLM_UserTable" SET spend = 3"#,
    )
    .await;
    let ports = install(Some(&pair));
    if degraded {
        pair.degrade();
    }
    let total = ports.fetches.global_spend("sk-token").await.unwrap();
    assert_eq!(total, Some(Decimal::from(spend)));
    pair.close().await;
}
