use std::sync::Arc;

use betterlite_auth::auth_resource_grants::vector_store::VectorStoreCheckError;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use super::{budget_config, execute_rows, key_with_object_permission, seed_collaborator_rows};
use crate::routes::tests::{ReplicaPair, state_for};
use crate::state::central_auth_checks::CentralPorts;

const SIDE_TEAM: &str = r#"
INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias") VALUES ('SIDE-team', 'SIDE alias');
"#;

fn install(pair: &ReplicaPair) -> Arc<CentralPorts> {
    let state = state_for(&budget_config());
    let tasks = TaskTracker::new();
    state
        .virtual_key_auth
        .central_ports
        .install(&state, || Some(pair.stores.clone()), &tasks)
        .expect("the shared ports build over the routed stores")
}

// LiteLLM's get_team_object reads prisma_client.db, so a team only the replica holds answers until a probe marks it down; each id lives on one side, so the team cache cannot hide which side answered
#[tokio::test]
async fn team_lookup_reads_the_replica() {
    let pair = ReplicaPair::open().await;
    pair.seed(SIDE_TEAM).await;
    let ports = install(&pair);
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
async fn budget_rows_and_vector_permissions_follow_the_shared_reader_flag() {
    let pair = ReplicaPair::open().await;
    let writer = pair.stores.writer.pool.as_ref().unwrap();
    seed_collaborator_rows(writer).await;
    seed_collaborator_rows(pair.stores.reader.pool.as_ref().unwrap()).await;
    execute_rows(
        writer,
        r#"
        UPDATE "LiteLLM_TagTable" SET spend = 4;
        UPDATE "LiteLLM_ModelAccessGroupBudgetTable" SET spend = 6;
        UPDATE "LiteLLM_ObjectPermissionTable" SET vector_stores = ARRAY['vs-2'];
    "#,
    )
    .await;
    let ports = install(&pair);
    let token = key_with_object_permission("perm-1");
    let body: JsonObject =
        serde_json::from_str(r#"{"retrieval_config":{"vector_store_id":"vs-1"}}"#).unwrap();
    let resources = &ports.collaborators.resources;
    assert_budget_spend(&ports, Decimal::new(15, 1), Decimal::new(35, 1)).await;
    resources
        .check_vector_stores(&body, Some(&token), None)
        .await
        .unwrap();
    pair.degrade();
    assert_budget_spend(&ports, Decimal::new(4, 0), Decimal::new(6, 0)).await;
    assert!(matches!(
        resources
            .check_vector_stores(&body, Some(&token), None)
            .await,
        Err(VectorStoreCheckError::Denied(_))
    ));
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
    let ports = install(&pair);
    if degraded {
        pair.degrade();
    }
    let total = ports.fetches.global_spend("sk-token").await.unwrap();
    assert_eq!(total, Some(Decimal::from(spend)));
    pair.close().await;
}
