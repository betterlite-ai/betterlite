use axum::http::StatusCode;
use tracing::Level;

use super::Fixture;
use super::support::{
    LogBuffer, RecordingCache, ScriptedReload, access_groups, answer, capture_logs, names,
};
use crate::model_group_write::delete::delete_access_group;

const SHARED_BUDGET: &str = r#"
INSERT INTO "LiteLLM_BudgetTable"
    ("budget_id", "created_by", "updated_by")
    VALUES ('budget-1', 'seed', 'seed');
INSERT INTO "LiteLLM_ProxyModelTable"
    ("model_id", "model_name", "litellm_params", "model_info", "created_by", "updated_by")
    VALUES ('d1', 'alpha', '{}', '{"access_groups": ["alpha"]}', 'seed', 'seed'),
           ('d2', 'beta', '{}', '{"access_groups": ["alpha"]}', 'seed', 'seed');
INSERT INTO "LiteLLM_ModelAccessGroupBudgetTable"
    ("access_group_name", "spend", "budget_id", "created_by", "updated_by")
    VALUES ('alpha', 1.5, 'budget-1', 'seed', 'seed');
"#;

const TAG_ONLY: &str = r#"
INSERT INTO "LiteLLM_ProxyModelTable"
    ("model_id", "model_name", "litellm_params", "model_info", "created_by", "updated_by")
    VALUES ('d1', 'alpha', '{}', '{"access_groups": ["alpha"]}', 'seed', 'seed'),
           ('d2', 'beta', '{}', '{"access_groups": ["alpha"]}', 'seed', 'seed');
"#;

const BETA_ONLY: &str = r#"
INSERT INTO "LiteLLM_BudgetTable"
    ("budget_id", "created_by", "updated_by")
    VALUES ('budget-2', 'seed', 'seed');
INSERT INTO "LiteLLM_ProxyModelTable"
    ("model_id", "model_name", "litellm_params", "model_info", "created_by", "updated_by")
    VALUES ('d1', 'alpha', '{}', '{"access_groups": ["beta"]}', 'seed', 'seed');
"#;

#[tokio::test]
async fn delete_strips_before_budget() {
    let fixture = Fixture::seeded(SHARED_BUDGET).await;
    let database = fixture.database();
    let cache = RecordingCache::new(fixture.operations());
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let (logs, guard) = capture_logs(Level::DEBUG);
    let response = delete_access_group("alpha", Some(&database), &cache, &reload)
        .await
        .expect("the deleted group");
    drop(guard);
    assert!(
        logs.contents().contains("Deleting access group: alpha"),
        "the handler logs the group name"
    );
    assert_eq!(response.models_updated, 2);
    assert_eq!(
        fixture.operations().list(),
        names(&[
            "deployments_read",
            "deployments_read",
            "deployment_write:d1",
            "deployment_write:d2",
            "budget_delete:alpha",
            "evict:model_access_group:alpha",
            "evict:model_access_group_registry",
            "snapshot",
            "clear_cache",
        ])
    );
    let rows = fixture.rows().await;
    assert_eq!(access_groups(&rows[0]), Vec::<String>::new());
    assert_eq!(access_groups(&rows[1]), Vec::<String>::new());
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn delete_missing_before_strips() {
    let fixture = Fixture::seeded(TAG_ONLY).await;
    let database = fixture.database();
    let cache = RecordingCache::new(fixture.operations());
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let missing = delete_access_group("absent", Some(&database), &cache, &reload)
        .await
        .expect_err("the absent group");
    let refusal = answer(missing);
    assert_eq!(refusal.status, StatusCode::NOT_FOUND);
    assert_eq!(refusal.message, "Access group 'absent' not found");
    assert_eq!(
        fixture.operations().list(),
        names(&["deployments_read"]),
        "the existence check writes nothing"
    );
    let rows = fixture.rows().await;
    assert_eq!(access_groups(&rows[0]), names(&["alpha"]));
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn degraded_delete_preserves_strips() {
    let fixture = Fixture::seeded(TAG_ONLY).await;
    let database = fixture.database();
    let cache = RecordingCache::new(fixture.operations());
    let reload = ScriptedReload::new(fixture.operations(), &["d1", "d2"], None, Some(&[]));
    let (logs, guard) = capture_logs(Level::INFO);
    let degraded = delete_access_group("alpha", Some(&database), &cache, &reload)
        .await
        .expect_err("the degraded reload");
    drop(guard);
    let refusal = answer(degraded);
    assert_eq!(refusal.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        refusal.message,
        "Access group 'alpha' was saved to the database, but model id(s) ['d1', 'd2'] that this pod was serving are no longer live after the reload it triggered. Other pods reload on their own interval. Check server logs for 'Error upserting deployment' for the cause."
    );
    assert!(
        !logs.contents().contains("Successfully deleted"),
        "the success log waits for the verdict"
    );
    let rows = fixture.rows().await;
    assert_eq!(access_groups(&rows[0]), Vec::<String>::new());
    assert_eq!(access_groups(&rows[1]), Vec::<String>::new());
    drop(database);
    fixture.teardown().await;
}

async fn shared_budget_survives_link_delete() {
    let fixture = Fixture::seeded(SHARED_BUDGET).await;
    let database = fixture.database();
    let cache = RecordingCache::new(fixture.operations());
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    delete_access_group("alpha", Some(&database), &cache, &reload)
        .await
        .expect("the deleted group");
    assert_eq!(
        fixture.budget_groups().await,
        Vec::<String>::new(),
        "the link row is dropped"
    );
    assert_eq!(
        fixture
            .column(r#"SELECT budget_id FROM "LiteLLM_BudgetTable" ORDER BY budget_id"#)
            .await,
        names(&["budget-1"]),
        "the shared budget row stays"
    );
    drop(database);
    fixture.teardown().await;
}

async fn budget_delete_without_link_row() {
    let other = Fixture::seeded(BETA_ONLY).await;
    let other_database = other.database();
    let other_cache = RecordingCache::new(other.operations());
    let other_reload = ScriptedReload::new(other.operations(), &[], None, None);
    delete_access_group("beta", Some(&other_database), &other_cache, &other_reload)
        .await
        .expect("the group without a link row");
    assert!(
        other
            .operations()
            .list()
            .contains(&"budget_delete:beta".to_owned()),
        "the budget delete and its eviction run even with no row"
    );
    assert!(
        other
            .operations()
            .list()
            .contains(&"evict:model_access_group_registry".to_owned())
    );
    assert_eq!(
        other
            .column(r#"SELECT budget_id FROM "LiteLLM_BudgetTable" ORDER BY budget_id"#)
            .await,
        names(&["budget-2"])
    );
    drop(other_database);
    other.teardown().await;
}

#[tokio::test]
async fn delete_shared_budget_survives() {
    shared_budget_survives_link_delete().await;
    budget_delete_without_link_row().await;
}

async fn assert_budget_failure_state(fixture: &Fixture, logs: &LogBuffer) {
    let rows = fixture.rows().await;
    assert_eq!(access_groups(&rows[0]), Vec::<String>::new());
    assert_eq!(access_groups(&rows[1]), Vec::<String>::new());
    assert_eq!(
        fixture.budget_groups().await,
        names(&["alpha"]),
        "the link row survives because the injected delete failed"
    );
    assert!(
        logs.contents()
            .contains("Error deleting access group 'alpha': budget delete failed")
    );
}

#[tokio::test]
async fn delete_budget_failure_keeps_strips() {
    let fixture = Fixture::seeded(SHARED_BUDGET).await;
    fixture.fail_next_budget_delete("budget delete failed");
    let database = fixture.database();
    let cache = RecordingCache::new(fixture.operations());
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let (logs, guard) = capture_logs(Level::ERROR);
    let failure = delete_access_group("alpha", Some(&database), &cache, &reload)
        .await
        .expect_err("the failed budget delete");
    drop(guard);
    let answer = answer(failure);
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        answer.message,
        "Failed to delete access group: budget delete failed"
    );
    assert_eq!(
        fixture.operations().list(),
        names(&[
            "deployments_read",
            "deployments_read",
            "deployment_write:d1",
            "deployment_write:d2",
            "budget_delete:alpha",
        ]),
        "no eviction, snapshot or reload runs after the budget failure"
    );
    assert_budget_failure_state(&fixture, &logs).await;
    drop(database);
    fixture.teardown().await;
}

#[tokio::test]
async fn delete_response() {
    let fixture = Fixture::seeded(TAG_ONLY).await;
    let database = fixture.database();
    let cache = RecordingCache::new(fixture.operations());
    let reload = ScriptedReload::new(fixture.operations(), &[], None, None);
    let response = delete_access_group("alpha", Some(&database), &cache, &reload)
        .await
        .expect("the deleted group");
    assert_eq!(response.access_group, "alpha");
    assert_eq!(response.models_updated, 2);
    assert_eq!(
        response.message,
        "Access group 'alpha' deleted successfully"
    );
    let text = serde_json::to_string(&response).expect("the response serializes");
    assert_eq!(
        text,
        r#"{"access_group":"alpha","models_updated":2,"message":"Access group 'alpha' deleted successfully"}"#
    );
    drop(database);
    fixture.teardown().await;
}
