use axum::http::StatusCode;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;

use crate::member_request_contracts::organization::OrganizationTableUpdate;

use super::super::update::update_fields;
use super::support::{
    ACCESS_DENIED, ACTOR_MISSING, BUDGET_REFUSED_BODY, BudgetMode, Calls, Config, DB_NOT_CONNECTED,
    TestApp, assert_number, assert_refused, json,
};

async fn refused_amount(app: &TestApp, body: &str, message: &str) {
    let reply = app.patch(body).await;
    assert_refused(&reply, 400, message);
}

#[tokio::test]
async fn legacy_database_before_body() {
    let app = TestApp::without_database(Calls::allowing("user-1"));
    let reply = app.patch(r#"{"organization_id":"org-1"}"#).await;
    assert_refused(&reply, 500, DB_NOT_CONNECTED);
    assert_eq!(app.nested.calls(), 0);
    assert!(app.access.verified().is_empty());
}

#[tokio::test]
async fn legacy_actor_required() {
    let app = TestApp::start(Config::new(Calls::without_actor())).await;
    let reply = app.patch(r#"{"organization_id":"org-1"}"#).await;
    assert_refused(&reply, 400, ACTOR_MISSING);
    assert_eq!(app.nested.calls(), 0);
    app.close().await;

    // an empty user id passes the None check and becomes the stored actor
    let empty_actor_app = TestApp::start(Config::new(Calls::allowing(""))).await;
    empty_actor_app.db().seed_budget("budget-1").await;
    empty_actor_app
        .db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;
    let empty_actor_reply = empty_actor_app
        .patch(r#"{"organization_id":"org-1"}"#)
        .await;
    assert_eq!(
        empty_actor_reply.status,
        StatusCode::OK,
        "{}",
        empty_actor_reply.body
    );
    let row = empty_actor_app
        .db()
        .organization_row("org-1")
        .await
        .unwrap();
    assert_eq!(row["updated_by"], JsonData::String(String::new()));
    empty_actor_app.close().await;
}

#[tokio::test]
async fn legacy_bad_body_boundary() {
    let app = TestApp::start(Config::new(Calls::allowing("user-1"))).await;
    app.patch("{").await.assert_internal();
    app.patch("").await.assert_internal();
    app.patch("[]").await.assert_internal();
    app.patch("null").await.assert_internal();
    app.patch("42").await.assert_internal();
    app.patch(r#"{"organization_id":"org-1","organization_alias":{"nested":true}}"#)
        .await
        .assert_internal();
    assert_eq!(app.nested.calls(), 1);
    assert!(app.access.verified().is_empty());
    app.close().await;
}

#[tokio::test]
async fn legacy_numeric_budget_errors() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;

    refused_amount(
        &app,
        r#"{"organization_id":"org-1","max_budget":-1}"#,
        "max_budget must be a non-negative finite number. Received: -1",
    )
    .await;
    refused_amount(
        &app,
        r#"{"organization_id":"org-1","soft_budget":-2.5}"#,
        "soft_budget must be a non-negative finite number. Received: -2.5",
    )
    .await;
    // max_budget is checked before soft_budget
    refused_amount(
        &app,
        r#"{"organization_id":"org-1","max_budget":-1,"soft_budget":-2}"#,
        "max_budget must be a non-negative finite number. Received: -1",
    )
    .await;
    assert!(app.budget.requests().is_empty());
    app.close().await;
}

#[tokio::test]
async fn legacy_numeric_budget_received_text() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;

    // the check reads the request's own text, so an overflow literal still reports itself
    refused_amount(
        &app,
        r#"{"organization_id":"org-1","max_budget":1e400}"#,
        "max_budget must be a non-negative finite number. Received: 1e400",
    )
    .await;
    refused_amount(
        &app,
        r#"{"organization_id":"org-1","max_budget":-0.0001}"#,
        "max_budget must be a non-negative finite number. Received: -0.0001",
    )
    .await;
    assert!(app.budget.requests().is_empty());
    app.close().await;
}

#[tokio::test]
async fn legacy_zero_budget_passes() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;

    // zero and negative zero pass the check and reach the budget write
    let negative_zero = app
        .patch(r#"{"organization_id":"org-1","max_budget":-0.0}"#)
        .await;
    assert_eq!(
        negative_zero.status,
        StatusCode::OK,
        "{}",
        negative_zero.body
    );
    let zero = app
        .patch(r#"{"organization_id":"org-1","max_budget":0}"#)
        .await;
    assert_eq!(zero.status, StatusCode::OK, "{}", zero.body);

    let requests = app.budget.requests();
    assert_eq!(requests.len(), 2);
    assert_number(&requests[0]["max_budget"], -0.0);
    assert_number(&requests[1]["max_budget"], 0.0);
    assert_eq!(
        app.budget.subjects(),
        vec![String::from("editor"), String::from("editor")]
    );
    app.close().await;
}

#[tokio::test]
async fn legacy_actor_override() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;

    let explicit_reply = app
        .patch(
            r#"{"organization_id":"org-1","organization_alias":"renamed","updated_by":"audit-bot","max_budget":5}"#,
        )
        .await;
    assert_eq!(
        explicit_reply.status,
        StatusCode::OK,
        "{}",
        explicit_reply.body
    );
    assert_eq!(explicit_reply.text("updated_by"), "audit-bot");
    assert_eq!(
        app.db().organization_row("org-1").await.unwrap()["updated_by"],
        json(r#""audit-bot""#)
    );
    assert_eq!(app.budget.subjects(), vec![String::from("editor")]);
    assert_number(&app.budget.requests()[0]["max_budget"], 5.0);

    // with no actor in the body the authenticated caller fills it in
    let default_reply = app
        .patch(r#"{"organization_id":"org-1","organization_alias":"renamed-again"}"#)
        .await;
    assert_eq!(
        default_reply.status,
        StatusCode::OK,
        "{}",
        default_reply.body
    );
    assert_eq!(default_reply.text("updated_by"), "editor");
    app.close().await;
}

#[tokio::test]
async fn legacy_id_presence() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    assert_refused(&app.patch("{}").await, 400, "organization_id is required");
    assert_refused(
        &app.patch(r#"{"organization_id":null}"#).await,
        400,
        "organization_id is required",
    );
    assert!(app.access.verified().is_empty());

    // an empty id is not null, so it reaches the access check and then the lookup
    let reply = app.patch(r#"{"organization_id":""}"#).await;
    reply.assert_internal();
    assert_eq!(app.access.verified(), vec![String::new()]);
    app.close().await;
}

#[tokio::test]
async fn legacy_scope_before_lookup() {
    let app = TestApp::start(Config::new(Calls::denying("editor"))).await;
    let reply = app
        .patch(r#"{"organization_id":"missing","organization_alias":"x"}"#)
        .await;
    assert_refused(&reply, 403, ACCESS_DENIED);
    assert_eq!(app.access.verified(), vec![String::from("missing")]);
    assert!(app.budget.requests().is_empty());
    app.close().await;
}

#[tokio::test]
async fn legacy_missing_row_error() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    let reply = app
        .patch(r#"{"organization_id":"missing","organization_alias":"x","max_budget":5}"#)
        .await;
    // the legacy route has no 404 for this: the ValueError becomes the shared 500
    reply.assert_internal();
    assert_eq!(app.access.verified(), vec![String::from("missing")]);
    assert!(app.budget.requests().is_empty());
    app.close().await;
}

#[tokio::test]
async fn legacy_metadata_merge_depth() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization(
            "org-1",
            "existing",
            r#"{"keep":"old","nested":{"a":1,"b":2},"replace":1}"#,
        )
        .await;

    let reply = app
        .patch(
            r#"{"organization_id":"org-1","metadata":{"nested":{"a":9,"b":null},"replace":{"deep":true},"fresh":"new","gone":null}}"#,
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let expected =
        json(r#"{"keep":"old","nested":{"a":9,"b":null},"replace":{"deep":true},"fresh":"new"}"#);
    assert_eq!(reply.field("metadata"), expected);
    assert_eq!(app.db().metadata("org-1").await, expected);
    app.close().await;
}

#[tokio::test]
async fn legacy_metadata_numeric_strings() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization_object(
            "org-1",
            "existing",
            r#"{"count":1,"rate":0.5,"keep":"text","nested":{"count":"1"},"list":["1"]}"#,
        )
        .await;

    let reply = app
        .patch(
            r#"{"organization_id":"org-1","metadata":{"count":"2","rate":"1.5","flag":"3","keep":"new","list":["4"],"nested":{"count":"5"}}}"#,
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let expected =
        json(r#"{"count":2,"rate":1.5,"keep":"new","flag":3,"list":["4"],"nested":{"count":"5"}}"#);
    assert_eq!(reply.field("metadata"), expected);
    assert_eq!(app.db().metadata("org-1").await, expected);
    app.close().await;
}

#[tokio::test]
async fn legacy_null_does_not_clear() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"keep":"old","second":"two"}"#)
        .await;

    let null_reply = app
        .patch(r#"{"organization_id":"org-1","metadata":{"keep":null}}"#)
        .await;
    assert_eq!(null_reply.status, StatusCode::OK, "{}", null_reply.body);
    assert_eq!(
        null_reply.field("metadata"),
        json(r#"{"keep":"old","second":"two"}"#)
    );

    let empty_reply = app
        .patch(r#"{"organization_id":"org-1","metadata":{}}"#)
        .await;
    assert_eq!(empty_reply.status, StatusCode::OK, "{}", empty_reply.body);
    assert_eq!(
        empty_reply.field("metadata"),
        json(r#"{"keep":"old","second":"two"}"#)
    );
    assert_eq!(
        app.db().metadata("org-1").await,
        json(r#"{"keep":"old","second":"two"}"#)
    );

    let alias_reply = app
        .patch(r#"{"organization_id":"org-1","organization_alias":null}"#)
        .await;
    assert_eq!(alias_reply.status, StatusCode::OK, "{}", alias_reply.body);
    assert_eq!(
        alias_reply.field("organization_alias"),
        json(r#""existing""#)
    );
    app.close().await;
}

#[tokio::test]
async fn legacy_permission_wrapper_result() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    app.db().seed_budget("budget-1").await;
    app.db().seed_permission("perm-1", &["a"]).await;
    app.db()
        .seed_organization_with_permission("org-1", "existing", r#"{"a":1}"#, "perm-1")
        .await;

    // the existing permission row is reused, not replaced
    let reused_reply = app
        .patch(r#"{"organization_id":"org-1","object_permission":{"mcp_servers":["b"]}}"#)
        .await;
    assert_eq!(reused_reply.status, StatusCode::OK, "{}", reused_reply.body);
    assert_eq!(reused_reply.text("object_permission_id"), "perm-1");
    assert_eq!(
        app.db().permission_row("perm-1").await.unwrap()["mcp_servers"],
        json(r#"["b"]"#)
    );
    assert_eq!(app.db().permission_count().await, 1);

    // an explicit empty grant is kept, not dropped like a null
    let empty_grant_reply = app
        .patch(r#"{"organization_id":"org-1","object_permission":{"mcp_servers":[]}}"#)
        .await;
    assert_eq!(
        empty_grant_reply.status,
        StatusCode::OK,
        "{}",
        empty_grant_reply.body
    );
    assert_eq!(
        app.db().permission_row("perm-1").await.unwrap()["mcp_servers"],
        json("[]")
    );
    app.close().await;
}

#[tokio::test]
async fn legacy_permission_created_when_absent() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-2", "second", r#"{"b":2}"#)
        .await;

    // an organization with no permission record gets a new one
    let created_reply = app
        .patch(r#"{"organization_id":"org-2","object_permission":{"mcp_servers":["c"]}}"#)
        .await;
    assert_eq!(
        created_reply.status,
        StatusCode::OK,
        "{}",
        created_reply.body
    );
    let created = created_reply.text("object_permission_id");
    assert!(!created.is_empty());
    assert_eq!(
        app.db().permission_row(&created).await.unwrap()["mcp_servers"],
        json(r#"["c"]"#)
    );
    assert_eq!(app.db().permission_count().await, 1);
    app.close().await;
}

#[tokio::test]
async fn legacy_explicit_budget_fields() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;

    let reply = app
        .patch(r#"{"organization_id":"org-1","max_budget":5,"tpm_limit":null}"#)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

    let requests = app.budget.requests();
    assert_eq!(requests.len(), 1);
    let keys: Vec<&str> = requests[0].keys().map(String::as_str).collect();
    assert_eq!(keys, ["budget_id", "max_budget", "tpm_limit"]);
    assert_eq!(requests[0]["budget_id"], json(r#""budget-1""#));
    assert_number(&requests[0]["max_budget"], 5.0);
    // an explicit null is supplied even though the value is absent
    assert_eq!(requests[0]["tpm_limit"], JsonData::Null);
    app.close().await;
}

#[tokio::test]
async fn legacy_no_budget_skips_write() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    app.db().seed_budget("budget-1").await;
    app.db().seed_budget("").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;
    app.db()
        .seed_organization_on("org-2", "second", r#"{"b":2}"#, "")
        .await;

    let alias_reply = app
        .patch(r#"{"organization_id":"org-1","organization_alias":"renamed"}"#)
        .await;
    assert_eq!(alias_reply.status, StatusCode::OK, "{}", alias_reply.body);
    assert!(app.budget.requests().is_empty());

    // an empty budget id is falsy, so the supplied amount is not written anywhere
    let amount_reply = app
        .patch(r#"{"organization_id":"org-2","max_budget":5}"#)
        .await;
    assert_eq!(amount_reply.status, StatusCode::OK, "{}", amount_reply.body);
    assert!(app.budget.requests().is_empty());
    assert_eq!(
        app.db().organization_row("org-2").await.unwrap()["budget_id"],
        json(r#""""#)
    );
    app.close().await;
}

#[tokio::test]
async fn legacy_budget_id_not_relinked() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    app.db().seed_budget("budget-1").await;
    app.db().seed_budget("budget-2").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;

    let reply = app
        .patch(r#"{"organization_id":"org-1","budget_id":"budget-2"}"#)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.text("budget_id"), "budget-1");
    assert_eq!(
        app.db().organization_row("org-1").await.unwrap()["budget_id"],
        json(r#""budget-1""#)
    );
    assert!(app.budget.requests().is_empty());
    app.close().await;
}

#[tokio::test]
async fn legacy_management_field_hoisted_to_metadata() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;

    let hoisted = app
        .patch(r#"{"organization_id":"org-1","temp_budget_increase":5,"max_budget":3}"#)
        .await;
    assert_eq!(hoisted.status, StatusCode::OK, "{}", hoisted.body);
    assert_eq!(
        hoisted.field("metadata"),
        json(r#"{"a":1,"temp_budget_increase":5}"#)
    );
    let hoisted_keys: Vec<&str> = app.budget.requests()[0]
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(hoisted_keys, ["budget_id", "max_budget"]);

    // a null management value is not hoisted, so it stays an explicit budget field
    let nulled = app
        .patch(r#"{"organization_id":"org-1","temp_budget_increase":null}"#)
        .await;
    assert_eq!(nulled.status, StatusCode::OK, "{}", nulled.body);
    let nulled_keys: Vec<&str> = app.budget.requests()[1]
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(nulled_keys, ["budget_id", "temp_budget_increase"]);
    app.close().await;
}

#[tokio::test]
async fn legacy_permission_survives_budget_failure() {
    let app =
        TestApp::start(Config::new(Calls::allowing("editor")).budget(BudgetMode::Refuse)).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;

    let reply = app
        .patch(r#"{"organization_id":"org-1","object_permission":{"mcp_servers":["new"]},"max_budget":5}"#)
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    // the budget route's own refusal reaches the caller unchanged
    assert_eq!(reply.body, BUDGET_REFUSED_BODY);
    // the permission row was written before the budget write refused
    assert_eq!(
        app.db().permission_servers().await,
        vec![json(r#"["new"]"#)]
    );
    let row = app.db().organization_row("org-1").await.unwrap();
    assert_eq!(row["object_permission_id"], JsonData::Null);
    assert_eq!(row["updated_by"], json(r#""seed""#));
    assert_eq!(row["organization_alias"], json(r#""existing""#));
    app.close().await;
}

#[tokio::test]
async fn legacy_budget_survives_org_failure() {
    let app =
        TestApp::start(Config::new(Calls::allowing("editor")).budget(BudgetMode::Persist)).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;
    app.db().fail_on("organization-update", "org-1").await;

    let reply = app
        .patch(r#"{"organization_id":"org-1","max_budget":7}"#)
        .await;
    reply.assert_internal();
    assert_eq!(app.db().budget_updated_by("budget-1").await, "budget-port");
    assert_number(&app.budget.requests()[0]["max_budget"], 7.0);
    let row = app.db().organization_row("org-1").await.unwrap();
    assert_eq!(row["updated_by"], json(r#""seed""#));
    assert_eq!(row["organization_alias"], json(r#""existing""#));
    app.close().await;
}

#[tokio::test]
async fn legacy_response_includes_relations() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    let db = app.db();
    db.seed_budget("budget-1").await;
    db.seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;
    db.seed_user("user-1").await;
    db.seed_membership("user-1", "org-1").await;
    db.seed_team("team-1", "org-1").await;

    let reply = app
        .patch(r#"{"organization_id":"org-1","organization_alias":"renamed"}"#)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let JsonData::Array(team_values) = reply.field("teams") else {
        panic!("teams is an array: {}", reply.body);
    };
    assert_eq!(team_values.len(), 1);
    let JsonData::Object(first_team) = &team_values[0] else {
        panic!("a team row is an object: {}", reply.body);
    };
    assert_eq!(first_team["team_id"], json(r#""team-1""#));
    let JsonData::Array(member_values) = reply.field("members") else {
        panic!("members is an array: {}", reply.body);
    };
    assert_eq!(member_values.len(), 1);
    let JsonData::Object(first_member) = &member_values[0] else {
        panic!("a member row is an object: {}", reply.body);
    };
    assert_eq!(first_member["user_id"], json(r#""user-1""#));
    let JsonData::Object(budget_table) = reply.field("litellm_budget_table") else {
        panic!("the budget table is an object: {}", reply.body);
    };
    assert_eq!(budget_table["budget_id"], json(r#""budget-1""#));
    app.close().await;
}

#[tokio::test]
async fn legacy_permission_failure_is_internal() {
    let app = TestApp::start(Config::new(Calls::allowing("editor"))).await;
    app.db().seed_budget("budget-1").await;
    app.db()
        .seed_organization("org-1", "existing", r#"{"a":1}"#)
        .await;
    app.db().fail("permission-insert").await;

    let reply = app
        .patch(r#"{"organization_id":"org-1","object_permission":{"mcp_servers":["x"]}}"#)
        .await;
    reply.assert_internal();
    assert_eq!(app.db().permission_count().await, 0);
    assert_eq!(
        app.db().organization_row("org-1").await.unwrap()["updated_by"],
        json(r#""seed""#)
    );
    app.close().await;
}

#[test]
fn update_payload_drops_absent_fields() {
    let document: Json = serde_json::from_str(r#"{"organization_id":"org-1"}"#).unwrap();
    let data = OrganizationTableUpdate::from_value(&document).unwrap();
    let payload = update_fields(&data, None, String::from("editor")).unwrap();
    assert!(!payload.contains_key("organization_alias"));
    assert_eq!(
        payload["updated_by"],
        JsonData::String(String::from("editor"))
    );
}
