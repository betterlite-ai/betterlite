use axum::http::StatusCode;
use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;

use super::support::{
    CacheCall, Calls, Config, DB_NOT_CONNECTED, DELETE_ROLE, JwtMode, TestApp, assert_refused,
    json, row_organization_id,
};

fn administrator() -> Config {
    Config::new(Calls::with_role("admin", Some("proxy_admin")))
}

#[rstest]
#[case::no_role(None)]
#[case::empty_role(Some(""))]
#[case::internal_user(Some("internal_user"))]
#[case::uppercase_admin(Some("PROXY_ADMIN"))]
#[tokio::test]
async fn delete_role_matrix(#[case] role: Option<&str>) {
    let app = TestApp::start(Config::new(Calls::with_role("user-1", role))).await;
    let reply = app.delete(r#"{"organization_ids":[]}"#).await;
    assert_refused(&reply, 401, DELETE_ROLE);
    app.close().await;
}

#[tokio::test]
async fn delete_body_validated_before_role() {
    // FastAPI validates the typed body before the handler and therefore before the role check
    let app = TestApp::start(Config::new(Calls::with_role(
        "user-1",
        Some("internal_user"),
    )))
    .await;
    let reply = app.delete("{}").await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let JsonData::Array(issues) = reply.field("detail") else {
        panic!("the validation body lists issues: {}", reply.body);
    };
    assert_eq!(issues.len(), 1);
    let JsonData::Object(issue) = &issues[0] else {
        panic!("the validation issue is an object: {}", reply.body);
    };
    assert_eq!(issue["type"], json(r#""missing""#));
    assert_eq!(issue["loc"], json(r#"["body","organization_ids"]"#));
    app.close().await;
}

#[tokio::test]
async fn delete_database_before_role() {
    // the caller is no proxy admin, so a role check before the database would answer 401 instead
    let app = TestApp::without_database(Calls::allowing("editor"));
    let reply = app.delete(r#"{"organization_ids":["org-1"]}"#).await;
    assert_refused(&reply, 500, DB_NOT_CONNECTED);
    app.close().await;
}

#[tokio::test]
async fn delete_empty_list() {
    let app = TestApp::start(administrator()).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;

    let reply = app.delete(r#"{"organization_ids":[]}"#).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.body, "[]");
    assert!(app.db().organization_exists("org-1").await);
    app.close().await;
}

#[tokio::test]
async fn delete_ordered_rows() {
    let app = TestApp::start(administrator()).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;
    app.db()
        .seed_organization("org-2", "existing", r#"{"a":1}"#)
        .await;
    app.db()
        .seed_organization("org-3", "existing", r#"{"a":1}"#)
        .await;

    let reply = app
        .delete(r#"{"organization_ids":["org-3","org-1","org-2"]}"#)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let ids: Vec<String> = reply.array().iter().map(row_organization_id).collect();
    assert_eq!(ids, ["org-3", "org-1", "org-2"]);
    assert!(!app.db().organization_exists("org-1").await);
    assert!(!app.db().organization_exists("org-2").await);
    assert!(!app.db().organization_exists("org-3").await);
    app.close().await;
}

#[tokio::test]
async fn delete_duplicate_id() {
    let app = TestApp::start(administrator()).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "first", r#"{"a":1}"#)
        .await;
    app.db()
        .seed_organization("org-2", "second", r#"{"b":2}"#)
        .await;

    // the first occurrence deletes the row; the second then finds nothing
    let reply = app
        .delete(r#"{"organization_ids":["org-1","org-1"]}"#)
        .await;
    assert_refused(&reply, 404, "Organization=org-1 not found");
    assert!(!app.db().organization_exists("org-1").await);
    assert!(app.db().organization_exists("org-2").await);
    app.close().await;
}

#[tokio::test]
async fn delete_none_vs_repository_error() {
    let app = TestApp::start(administrator()).await;

    // a missing row comes back as None and becomes the legacy 404
    let missing_reply = app.delete(r#"{"organization_ids":["missing"]}"#).await;
    assert_refused(&missing_reply, 404, "Organization=missing not found");

    // a repository failure is not that branch: it is the shared unhandled 500
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;
    app.db().fail("organization-delete").await;
    let failure_reply = app.delete(r#"{"organization_ids":["org-1"]}"#).await;
    failure_reply.assert_internal();
    assert!(app.db().organization_exists("org-1").await);
    app.close().await;
}

#[tokio::test]
async fn delete_retains_shared_rows() {
    let app = TestApp::start(administrator()).await;
    let db = app.db();
    db.seed_budget("budget-1").await;
    db.seed_permission("perm-1", &["a"]).await;
    db.seed_organization_linked("org-1", "first", r#"{"a":1}"#, ("budget-1", Some("perm-1")))
        .await;
    db.seed_organization("org-2", "second", r#"{"b":2}"#).await;
    db.seed_user("user-1").await;
    db.seed_membership("user-1", "org-1").await;
    db.seed_team("team-1", "org-1").await;
    db.seed_team("team-2", "org-2").await;
    db.seed_token("hash-1", "org-1").await;
    db.seed_token("hash-2", "org-2").await;

    let reply = app.delete(r#"{"organization_ids":["org-1"]}"#).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(!db.organization_exists("org-1").await);
    assert!(db.organization_exists("org-2").await);
    assert!(!db.team_exists("team-1").await);
    assert!(db.team_exists("team-2").await);
    assert_eq!(db.membership_count().await, 0);
    assert!(db.user_exists("user-1").await);
    assert_eq!(db.token_count().await, 1);
    assert_eq!(
        db.token_organizations().await,
        vec![Some(String::from("org-2"))]
    );
    assert!(db.budget_row("budget-1").await.is_some());
    assert!(db.permission_row("perm-1").await.is_some());
    assert_eq!(
        db.organization_row("org-2").await.unwrap()["object_permission_id"],
        JsonData::Null
    );
    app.close().await;
}

#[tokio::test]
async fn org_key_cache_sequence() {
    let app = TestApp::start(administrator().jwt(JwtMode::Mapped)).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;
    app.db().seed_token("hash-1", "org-1").await;
    app.db().seed_token("hash-2", "org-1").await;

    let reply = app.delete(r#"{"organization_ids":["org-1"]}"#).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

    let jwt = app.jwt.as_ref().unwrap();
    let mapping_reads = jwt.calls();
    assert_eq!(mapping_reads.len(), 1);
    let mut hashed = mapping_reads[0].clone();
    hashed.sort();
    assert_eq!(hashed, ["hash-1", "hash-2"]);
    // the mapping read saw the token rows before they were deleted
    assert_eq!(jwt.token_counts(), vec![2]);

    let cache_calls = app.cache.calls();
    assert_eq!(cache_calls.len(), 2);
    let CacheCall::Objects(objects) = &cache_calls[0] else {
        panic!("the key objects are evicted first: {cache_calls:?}");
    };
    let mut sorted = objects.clone();
    sorted.sort();
    assert_eq!(sorted, ["hash-1", "hash-2"]);
    assert_eq!(
        cache_calls[1],
        CacheCall::Mappings(vec![String::from("jwt_key_mapping:iss:sub:u1")])
    );
    assert_eq!(app.db().token_count().await, 0);
    app.close().await;
}

#[tokio::test]
async fn org_key_empty_set() {
    let app = TestApp::start(administrator().jwt(JwtMode::Mapped)).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;

    let reply = app.delete(r#"{"organization_ids":["org-1"]}"#).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    // an empty token set never asks the mapping source, but both evictions still run in order
    assert!(app.jwt.as_ref().unwrap().calls().is_empty());
    assert_eq!(
        app.cache.calls(),
        vec![
            CacheCall::Objects(Vec::new()),
            CacheCall::Mappings(Vec::new())
        ]
    );
    app.close().await;
}

#[tokio::test]
async fn org_key_failure_stops_later_steps() {
    let app = TestApp::start(administrator().jwt(JwtMode::Failing)).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;
    app.db().seed_team("team-1", "org-1").await;
    app.db().seed_user("user-1").await;
    app.db().seed_membership("user-1", "org-1").await;
    app.db().seed_token("hash-1", "org-1").await;

    let reply = app.delete(r#"{"organization_ids":["org-1"]}"#).await;
    reply.assert_internal();
    // teams and memberships were already deleted; the failed mapping read leaves the keys and org
    assert!(!app.db().team_exists("team-1").await);
    assert_eq!(app.db().membership_count().await, 0);
    assert_eq!(app.db().token_count().await, 1);
    assert!(app.db().organization_exists("org-1").await);
    assert!(app.cache.calls().is_empty());
    app.close().await;
}

#[tokio::test]
async fn org_key_delete_failure_stops_eviction() {
    let app = TestApp::start(administrator().jwt(JwtMode::Empty)).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;
    app.db().seed_team("team-1", "org-1").await;
    app.db().seed_user("user-1").await;
    app.db().seed_membership("user-1", "org-1").await;
    app.db().seed_token("hash-1", "org-1").await;
    app.db().fail("token-delete").await;

    let reply = app.delete(r#"{"organization_ids":["org-1"]}"#).await;
    reply.assert_internal();
    // the failed token delete stops before either cache eviction
    assert_eq!(app.db().token_count().await, 1);
    assert!(app.db().organization_exists("org-1").await);
    assert!(app.cache.calls().is_empty());
    app.close().await;
}

#[tokio::test]
async fn later_org_failure_preserves_prior_deletions() {
    let app = TestApp::start(administrator()).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "first", r#"{"a":1}"#)
        .await;
    app.db()
        .seed_organization("org-2", "second", r#"{"b":2}"#)
        .await;
    app.db().seed_team("team-1", "org-1").await;
    app.db().seed_team("team-2", "org-2").await;
    app.db().seed_token("hash-1", "org-1").await;
    app.db().seed_token("hash-2", "org-2").await;
    app.db().fail_on("organization-delete", "org-2").await;

    let reply = app
        .delete(r#"{"organization_ids":["org-1","org-2"]}"#)
        .await;
    reply.assert_internal();
    // the first organization is gone and the second lost its teams and keys before its own delete failed
    assert!(!app.db().organization_exists("org-1").await);
    assert!(app.db().organization_exists("org-2").await);
    assert!(!app.db().team_exists("team-1").await);
    assert!(!app.db().team_exists("team-2").await);
    assert_eq!(app.db().token_count().await, 0);
    app.close().await;
}

#[tokio::test]
async fn org_key_hashes_scoped_to_organization() {
    let app = TestApp::start(administrator().jwt(JwtMode::Mapped)).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "first", r#"{"a":1}"#)
        .await;
    app.db()
        .seed_organization("org-2", "second", r#"{"b":2}"#)
        .await;
    app.db().seed_token("hash-1", "org-1").await;
    app.db().seed_token("hash-2", "org-2").await;

    let reply = app.delete(r#"{"organization_ids":["org-1"]}"#).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

    // the deleted organization's hashes alone reach the mapping source and the key cache
    let mapping_reads = app.jwt.as_ref().unwrap().calls();
    assert_eq!(mapping_reads, vec![vec![String::from("hash-1")]]);
    let cache_calls = app.cache.calls();
    assert_eq!(
        cache_calls[0],
        CacheCall::Objects(vec![String::from("hash-1")])
    );
    assert_eq!(app.db().token_count().await, 1);
    app.close().await;
}
