use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_db::budget_permission_rows::JsonData;

use super::support::{Reply, TestApp, TestDatabase, assert_number, caller, json};

const PERMISSION_TABLE: &str = "LiteLLM_ObjectPermissionTable";
const BUDGET_TABLE: &str = "LiteLLM_BudgetTable";
const ORGANIZATION_TABLE: &str = "LiteLLM_OrganizationTable";
const WRITE_ALL: &str =
    r#"{"organization_alias":"renamed","max_budget":7,"object_permission":{"mcp_servers":["s2"]}}"#;

#[tokio::test]
async fn v2_tx_write_order() {
    let app = TestApp::start().await;
    let db = app.db();
    db.seed_budget("budget-1", 5.0).await;
    db.seed_organization("org-1", "existing", None).await;
    db.clear_write_log().await;
    let reply = app.patch(Some(caller("editor")), "org-1", WRITE_ALL).await;
    assert_eq!(reply.status, StatusCode::OK);
    let expected = vec![
        String::from(PERMISSION_TABLE),
        String::from(BUDGET_TABLE),
        String::from(ORGANIZATION_TABLE),
    ];
    assert_eq!(db.write_log().await, expected);
    app.close().await;
}

// the upsert's update path: an existing permission row keeps its id and takes the merged record
#[tokio::test]
async fn v2_permission_upsert_merges_existing() {
    let app = TestApp::start().await;
    let db = app.db();
    db.seed_budget("budget-1", 5.0).await;
    db.seed_organization("org-1", "existing", Some("perm-1"))
        .await;
    db.seed_permission("perm-1", &["old"]).await;
    let reply = app
        .patch(
            Some(caller("editor")),
            "org-1",
            r#"{"object_permission":{"mcp_servers":["new"]}}"#,
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.field("object_permission_id"), json(r#""perm-1""#));
    let stored = db.permission_row("perm-1").await.unwrap();
    assert_eq!(stored["mcp_servers"], json(r#"["new"]"#));
    app.close().await;
}

#[tokio::test]
async fn v2_budget_null_and_reset() {
    let app = TestApp::start().await;
    let db = app.db();
    db.seed_budget("budget-1", 5.0).await;
    db.seed_organization("org-1", "existing", None).await;
    let body = r#"{"max_budget":null,"budget_duration":"2d"}"#;
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_eq!(reply.status, StatusCode::OK);
    let budget = db.budget_row("budget-1").await.unwrap();
    assert_eq!(budget["max_budget"], JsonData::Null);
    assert_eq!(budget["budget_duration"], json(r#""2d""#));
    assert_eq!(budget["budget_reset_at"], json(r#""2026-01-03T00:00:00""#));
    assert_number(&budget["tpm_limit"], 10.0);
    let included = budget_table(&reply);
    assert_eq!(included["max_budget"], JsonData::Null);
    let cleared = app
        .patch(
            Some(caller("editor")),
            "org-1",
            r#"{"budget_duration":null}"#,
        )
        .await;
    assert_eq!(cleared.status, StatusCode::OK);
    let cleared_budget = db.budget_row("budget-1").await.unwrap();
    assert_eq!(cleared_budget["budget_duration"], JsonData::Null);
    assert_eq!(cleared_budget["budget_reset_at"], JsonData::Null);
    app.close().await;
}

#[tokio::test]
async fn v2_budget_fields_written() {
    let app = TestApp::start().await;
    let db = app.db();
    db.seed_budget("budget-1", 5.0).await;
    db.seed_organization("org-1", "existing", None).await;
    let body = r#"{"soft_budget":2.5,"max_parallel_requests":4,"rpm_limit":7,"tpm_limit":3,"model_max_budget":{"gpt-4":{"budget_limit":10}}}"#;
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_eq!(reply.status, StatusCode::OK);
    let budget = db.budget_row("budget-1").await.unwrap();
    assert_number(&budget["soft_budget"], 2.5);
    assert_number(&budget["max_parallel_requests"], 4.0);
    assert_number(&budget["rpm_limit"], 7.0);
    assert_number(&budget["tpm_limit"], 3.0);
    assert_number(&budget["max_budget"], 5.0);
    // the budget writer stores the mapping as an object, the way Prisma's Json column holds it
    assert_eq!(
        budget["model_max_budget"],
        json(r#"{"gpt-4":{"budget_limit":10}}"#)
    );
    let included = budget_table(&reply);
    assert_eq!(
        included["model_max_budget"],
        json(r#"{"gpt-4":{"budget_limit":10}}"#)
    );
    app.close().await;
}

fn budget_table(reply: &Reply) -> BTreeMap<String, JsonData> {
    let JsonData::Object(table) = reply.field("litellm_budget_table") else {
        panic!("litellm_budget_table is an object");
    };
    table
}

#[tokio::test]
async fn v2_missing_budget_aborts() {
    let app = TestApp::start().await;
    let db = app.db();
    db.seed_orphan_organization("org-1").await;
    db.clear_write_log().await;
    let body = r#"{"max_budget":1,"organization_alias":"renamed","object_permission":{"mcp_servers":["s1"]}}"#;
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let stored = db.organization_row("org-1").await.unwrap();
    assert_eq!(stored["organization_alias"], json(r#""existing""#));
    assert_eq!(stored["updated_by"], json(r#""seed""#));
    assert_eq!(db.permission_count().await, 0);
    assert_eq!(db.write_log().await, Vec::<String>::new());
    app.close().await;
}

#[tokio::test]
async fn v2_each_write_failure_rolls_back() {
    let app = TestApp::start().await;
    let db = app.db();
    db.seed_budget("budget-1", 5.0).await;
    db.seed_organization("org-1", "existing", None).await;
    db.clear_write_log().await;
    let permission_boom =
        r#"{"object_permission":{"mcp_servers":["boom"]},"organization_alias":"moved"}"#;
    assert_failure(
        &app.patch(Some(caller("editor")), "org-1", permission_boom)
            .await,
    );
    assert_untouched(db).await;
    let budget_boom = r#"{"object_permission":{"mcp_servers":["ok"]},"max_budget":500,"organization_alias":"moved"}"#;
    assert_failure(
        &app.patch(Some(caller("editor")), "org-1", budget_boom)
            .await,
    );
    assert_untouched(db).await;
    let organization_boom = r#"{"object_permission":{"mcp_servers":["ok"]},"max_budget":7,"organization_alias":"boom"}"#;
    assert_failure(
        &app.patch(Some(caller("editor")), "org-1", organization_boom)
            .await,
    );
    assert_untouched(db).await;
    app.close().await;
}

fn assert_failure(reply: &Reply) {
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
}

async fn assert_untouched(db: &TestDatabase) {
    let stored = db.organization_row("org-1").await.unwrap();
    assert_eq!(stored["organization_alias"], json(r#""existing""#));
    assert_eq!(stored["updated_by"], json(r#""seed""#));
    assert_eq!(db.permission_count().await, 0);
    let budget = db.budget_row("budget-1").await.unwrap();
    assert_number(&budget["max_budget"], 5.0);
    assert_eq!(budget["updated_by"], json(r#""seed""#));
    assert_eq!(db.write_log().await, Vec::<String>::new());
}

#[tokio::test]
async fn v2_no_postcommit_invalidation() {
    let app = TestApp::start().await;
    let db = app.db();
    db.seed_budget("budget-1", 5.0).await;
    db.seed_organization("org-1", "existing", None).await;
    db.clear_write_log().await;
    let reply = app.patch(Some(caller("editor")), "org-1", WRITE_ALL).await;
    assert_eq!(reply.status, StatusCode::OK);
    // exactly the three transactional writes, and nothing on any table after the commit
    assert_eq!(db.write_log().await.len(), 3);
    assert_eq!(reply.text("organization_alias"), "renamed");
    assert_eq!(reply.text("updated_by"), "editor");
    let stored = db.organization_row("org-1").await.unwrap();
    assert_eq!(stored["organization_alias"], json(r#""renamed""#));
    assert_eq!(stored["updated_by"], json(r#""editor""#));
    app.close().await;
}
