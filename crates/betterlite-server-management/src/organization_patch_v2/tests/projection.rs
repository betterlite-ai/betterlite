use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_db::budget_permission_rows::JsonData;

use super::support::{
    Calls, InspectingWrites, Reply, TestApp, TestDatabase, assert_number, caller, json,
};

async fn seed_full(app: &TestApp) {
    let db = app.db();
    db.seed_budget("budget-1", 5.0).await;
    db.seed_organization("org-1", "existing", Some("perm-1"))
        .await;
    db.seed_permission("perm-1", &["s1"]).await;
    db.seed_membership("user-1", "org-1").await;
    db.seed_team("team-1", "org-1", r#"{"from":"stored"}"#)
        .await;
    db.set_metadata_text("org-1", r#"{"a":1}"#).await;
}

#[tokio::test]
async fn v2_omitted_fields_retained() {
    let app = TestApp::start().await;
    seed_full(&app).await;
    let reply = app.patch(Some(caller("editor")), "org-1", "{}").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text("organization_alias"), "existing");
    assert_eq!(reply.field("models"), json(r#"["gpt-4"]"#));
    assert_eq!(reply.field("metadata"), json(r#"{"a":1}"#));
    assert_eq!(reply.text("updated_by"), "editor");
    assert_eq!(reply.field("object_permission_id"), json(r#""perm-1""#));
    assert_includes(&reply);
    assert_stored_retained(app.db()).await;
    app.close().await;
}

fn assert_includes(reply: &Reply) {
    let JsonData::Array(members) = reply.field("members") else {
        panic!("members is a list: {body}", body = reply.body);
    };
    assert_eq!(members.len(), 1);
    let JsonData::Array(teams) = reply.field("teams") else {
        panic!("teams is a list: {body}", body = reply.body);
    };
    assert_eq!(teams.len(), 1);
    let JsonData::Object(team) = &teams[0] else {
        panic!("a team is an object");
    };
    assert_eq!(team["team_id"], json(r#""team-1""#));
    assert_eq!(team["organization_id"], json(r#""org-1""#));
    // the stored team metadata was JSON text, and the response declares an object
    assert_eq!(team["metadata"], json(r#"{"from":"stored"}"#));
    let JsonData::Object(budget) = reply.field("litellm_budget_table") else {
        panic!("litellm_budget_table is an object");
    };
    assert_number(&budget["max_budget"], 5.0);
}

async fn assert_stored_retained(db: &TestDatabase) {
    let stored = db.organization_row("org-1").await.unwrap();
    assert_eq!(stored["organization_alias"], json(r#""existing""#));
    assert_eq!(stored["models"], json(r#"["gpt-4"]"#));
    assert_eq!(stored["updated_by"], json(r#""editor""#));
    let budget = db.budget_row("budget-1").await.unwrap();
    assert_eq!(budget["updated_by"], json(r#""seed""#));
    assert_number(&budget["max_budget"], 5.0);
}

#[tokio::test]
async fn v2_models_replace() {
    let app = TestApp::start().await;
    let db = app.db();
    db.seed_budget("budget-1", 5.0).await;
    db.seed_organization("org-1", "existing", None).await;
    let reply = app
        .patch(Some(caller("editor")), "org-1", r#"{"models":["gpt-5"]}"#)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.field("models"), json(r#"["gpt-5"]"#));
    let stored = db.organization_row("org-1").await.unwrap();
    assert_eq!(stored["models"], json(r#"["gpt-5"]"#));
    app.close().await;
}

#[tokio::test]
async fn v2_metadata_replaces() {
    let app = TestApp::start().await;
    let db = app.db();
    db.seed_budget("budget-1", 5.0).await;
    db.seed_organization("org-1", "existing", None).await;
    db.set_metadata_text("org-1", r#"{"a":1,"keep":true}"#)
        .await;
    let reply = app
        .patch(Some(caller("editor")), "org-1", r#"{"metadata":{"b":2}}"#)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.field("metadata"), json(r#"{"b":2}"#));
    assert_eq!(stored_metadata(db, "org-1").await, json(r#"{"b":2}"#));
    let cleared = app
        .patch(Some(caller("editor")), "org-1", r#"{"metadata":null}"#)
        .await;
    assert_eq!(cleared.status, StatusCode::OK);
    assert_eq!(cleared.field("metadata"), json("{}"));
    assert_eq!(stored_metadata(db, "org-1").await, json("{}"));
    app.close().await;
}

async fn stored_metadata(db: &TestDatabase, organization_id: &str) -> JsonData {
    let stored = db.organization_row(organization_id).await.unwrap();
    match &stored["metadata"] {
        JsonData::String(text) => serde_json::from_str(text).unwrap(),
        other @ (JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::Array(_)
        | JsonData::Object(_)) => other.clone(),
    }
}

#[tokio::test]
async fn v2_permission_prepare_before_tx() {
    let writes = InspectingWrites::new();
    let state_writes = Arc::clone(&writes);
    let app = TestApp::start_with(Calls::allowing("editor"), state_writes).await;
    let db = app.db();
    db.seed_budget("budget-1", 5.0).await;
    db.seed_organization("org-1", "existing", Some("perm-1"))
        .await;
    db.seed_permission("perm-1", &["old"]).await;
    db.clear_write_log().await;
    let body = r#"{"object_permission":{"mcp_servers":["new"]}}"#;
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let observation = writes.take();
    let record = observation.permission_record.unwrap();
    assert_eq!(record["object_permission_id"], json(r#""perm-1""#));
    assert_eq!(record["mcp_servers"], json(r#"["new"]"#));
    // the record was prepared, and the stored row is still the old one
    assert_eq!(observation.stored_servers, vec![String::from("old")]);
    assert_eq!(
        observation.organization_write["object_permission_id"],
        json(r#""perm-1""#)
    );
    assert_eq!(
        observation.organization_write["updated_by"],
        json(r#""editor""#)
    );
    assert!(observation.budget_write.is_none());
    assert_eq!(db.write_log().await, Vec::<String>::new());
    app.close().await;
}

#[tokio::test]
async fn v2_permission_null_unlinks() {
    let app = TestApp::start().await;
    let db = app.db();
    db.seed_budget("budget-1", 5.0).await;
    db.seed_organization("org-1", "existing", Some("perm-1"))
        .await;
    db.seed_permission("perm-1", &["s1"]).await;
    let reply = app
        .patch(
            Some(caller("editor")),
            "org-1",
            r#"{"object_permission":null}"#,
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.field("object_permission_id"), JsonData::Null);
    let stored = db.organization_row("org-1").await.unwrap();
    assert_eq!(stored["object_permission_id"], JsonData::Null);
    let orphan = db.permission_row("perm-1").await.unwrap();
    assert_eq!(orphan["mcp_servers"], json(r#"["s1"]"#));
    app.close().await;
}

#[tokio::test]
async fn v2_empty_patch_updates_actor() {
    let app = TestApp::start().await;
    let db = app.db();
    db.seed_budget("budget-1", 5.0).await;
    db.seed_organization("org-1", "existing", None).await;
    let before = db.organization_row("org-1").await.unwrap();
    let reply = app.patch(Some(caller("editor")), "org-1", "{}").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text("updated_by"), "editor");
    let after = db.organization_row("org-1").await.unwrap();
    assert_eq!(after["updated_by"], json(r#""editor""#));
    assert_ne!(after["updated_at"], before["updated_at"]);
    let budget: BTreeMap<String, JsonData> = db.budget_row("budget-1").await.unwrap();
    assert_eq!(budget["updated_by"], json(r#""seed""#));
    app.close().await;
}
