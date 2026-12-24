use tokio_util::task::TaskTracker;

use super::budget_config;
use crate::routes::tests::{ReplicaPair, state_for};

const SIDE_TEAM: &str = r#"
INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias") VALUES ('SIDE-team', 'SIDE alias');
"#;

// LiteLLM's get_team_object reads prisma_client.db, so a team only the replica holds answers until a probe marks it down; each id lives on one side, so the team cache cannot hide which side answered
#[tokio::test]
async fn team_lookup_reads_the_replica() {
    let pair = ReplicaPair::open().await;
    pair.seed(SIDE_TEAM).await;
    let state = state_for(&budget_config());
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(&state, || Some(pair.stores.clone()), &tasks)
        .expect("the shared ports build over the routed stores");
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
