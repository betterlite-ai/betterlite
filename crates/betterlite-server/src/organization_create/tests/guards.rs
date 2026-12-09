use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use rstest::rstest;
use tower::ServiceExt as _;

use super::support::{
    Reply, TestApp, admin_caller, assert_number, key_caller, master_caller, parsed,
};
use crate::auth::auth_identity::AuthContext;
use crate::routes::router;
use crate::routes::tests::state_for;

const DEFAULT_BODY: &str = r#"{"organization_alias":"acme"}"#;
const DB_NOT_CONNECTED: &str = CommonProxyErrors::DbNotConnectedError.as_str();

fn assert_created_defaults(reply: &Reply) {
    assert_eq!(reply.field("models"), JsonData::Array(Vec::new()));
    // the created row carries the metadata column's {} default, not a null
    assert_eq!(reply.field("metadata"), JsonData::Object(BTreeMap::new()));
    assert_eq!(reply.field("object_permission"), JsonData::Null);
    assert_eq!(reply.field("object_permission_id"), JsonData::Null);
    assert_eq!(reply.field("users"), JsonData::Null);
    assert!(matches!(reply.field("spend"), JsonData::Number(_)));
    assert!(matches!(reply.field("model_spend"), JsonData::Object(_)));
    assert!(matches!(reply.field("created_at"), JsonData::String(_)));
    assert!(matches!(reply.field("updated_at"), JsonData::String(_)));
}

#[tokio::test]
async fn create_request_defaults() {
    let app = TestApp::start().await;
    let reply = app.post(master_caller(), DEFAULT_BODY).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_created_defaults(&reply);
    let organization_id = reply.text_field("organization_id");
    uuid::Uuid::parse_str(&organization_id).unwrap();
    let budget_id = reply.text_field("budget_id");
    uuid::Uuid::parse_str(&budget_id).unwrap();
    assert_eq!(reply.text_field("organization_alias"), "acme");
    assert_eq!(reply.text_field("created_by"), "default_user_id");
    assert_eq!(reply.text_field("updated_by"), "default_user_id");
    assert_created_budget(&app, &reply, &budget_id).await;

    let organization = app
        .database
        .organization_row(&organization_id)
        .await
        .unwrap();
    assert_eq!(organization["budget_id"], JsonData::String(budget_id));
    app.close().await;
}

async fn assert_created_budget(app: &TestApp, reply: &Reply, budget_id: &str) {
    let budget = app.database.budget_row(budget_id).await.unwrap();
    assert_eq!(budget["max_budget"], JsonData::Null);
    assert_eq!(budget["soft_budget"], JsonData::Null);
    assert_eq!(
        budget["created_by"],
        JsonData::String(String::from("default_user_id"))
    );
    assert_eq!(budget["allowed_models"], JsonData::Array(Vec::new()));

    let JsonData::Object(table) = reply.field("litellm_budget_table") else {
        panic!("the created budget table is nested in the response");
    };
    assert_eq!(table["budget_id"], JsonData::String(budget_id.to_owned()));
    assert_eq!(table["max_budget"], JsonData::Null);
    assert_eq!(table["allowed_models"], JsonData::Array(Vec::new()));
}

const INHERITED_BODY: &str = r#"{
        "organization_alias": "acme",
        "models": ["gpt-4"],
        "max_budget": 12.5,
        "soft_budget": 3,
        "max_parallel_requests": 4,
        "tpm_limit": 5,
        "rpm_limit": 6,
        "tpd_limit": 7,
        "model_max_budget": {"gpt-4": 9},
        "budget_duration": "1d",
        "allowed_models": ["gpt-4"],
        "temp_budget_increase": 2,
        "temp_budget_expiry": "2026-01-02T03:04:05+00:00"
    }"#;

#[tokio::test]
async fn inherited_budget_fields_preserved() {
    let app = TestApp::start().await;
    let reply = app.post(admin_caller(Some("u1")), INHERITED_BODY).await;
    assert_eq!(reply.status, StatusCode::OK);
    let budget_id = reply.text_field("budget_id");
    assert_inherited_budget_row(&app, &budget_id).await;
    assert_inherited_budget_table(&reply);
    app.close().await;
}

async fn assert_inherited_budget_row(app: &TestApp, budget_id: &str) {
    let budget = app.database.budget_row(budget_id).await.unwrap();
    assert_number(&budget["max_budget"], 12.5_f64);
    assert_number(&budget["soft_budget"], 3.0_f64);
    assert_number(&budget["max_parallel_requests"], 4.0_f64);
    assert_number(&budget["tpm_limit"], 5.0_f64);
    assert_number(&budget["rpm_limit"], 6.0_f64);
    assert_number(&budget["tpd_limit"], 7.0_f64);
    assert_number(&budget["temp_budget_increase"], 2.0_f64);
    assert_eq!(
        budget["budget_duration"],
        JsonData::String(String::from("1d"))
    );
    assert_eq!(
        budget["allowed_models"],
        JsonData::Array(vec![JsonData::String(String::from("gpt-4"))])
    );
    // the jsonified mapping columns are stored as JSON text, like every LiteLLM Prisma Json write
    let JsonData::String(model_max_budget) = &budget["model_max_budget"] else {
        panic!("model_max_budget is jsonified into the row");
    };
    assert_eq!(
        serde_json::from_str::<JsonData>(model_max_budget).unwrap(),
        parsed(r#"{"gpt-4":9}"#)
    );
}

fn assert_inherited_budget_table(reply: &Reply) {
    let JsonData::Object(table) = reply.field("litellm_budget_table") else {
        panic!("the created budget table is nested in the response");
    };
    assert_eq!(table["model_max_budget"], parsed(r#"{"gpt-4":9}"#));
    assert_eq!(
        table["budget_duration"],
        JsonData::String(String::from("1d"))
    );
    // the nested table echoes the request's money and limit columns, not only the stored row
    assert_number(&table["max_budget"], 12.5_f64);
    assert_number(&table["soft_budget"], 3.0_f64);
    assert_number(&table["temp_budget_increase"], 2.0_f64);
    assert_eq!(table["max_parallel_requests"], parsed("4"));
    assert_eq!(table["tpm_limit"], parsed("5"));
}

enum GuardCase {
    DatabaseMissing,
    RoleBeforeRouter,
    RouterBeforeBudget,
    BudgetAfterRouter,
}

#[rstest]
#[case::database_missing_before_role(GuardCase::DatabaseMissing, 500, DB_NOT_CONNECTED)]
#[case::role_before_router(
    GuardCase::RoleBeforeRouter,
    401,
    "Only admins can create orgs. Your role is = internal_user"
)]
#[case::router_before_budget(GuardCase::RouterBeforeBudget, 500, "No models configured on proxy")]
#[case::budget_after_router(
    GuardCase::BudgetAfterRouter,
    400,
    "max_budget must be a non-negative finite number. Received: -1"
)]
#[tokio::test]
async fn create_guard_order(#[case] case: GuardCase, #[case] status: u16, #[case] message: &str) {
    let (app, caller, body) = guard_app(&case).await;
    let reply = app.post(caller, &body).await;
    assert_eq!(reply.status, StatusCode::from_u16(status).unwrap());
    assert_eq!(reply.detail_error(), message);
    app.close().await;
}

async fn guard_app(case: &GuardCase) -> (TestApp, AuthContext, String) {
    match case {
        GuardCase::DatabaseMissing => {
            // a non-admin caller proves the database check runs before the role check
            let app = TestApp::start_with(|state| state.database = None).await;
            (
                app,
                key_caller(Some("u1"), Some("internal_user"), &[]),
                String::from(DEFAULT_BODY),
            )
        }
        GuardCase::RoleBeforeRouter => {
            let app = TestApp::start_with(|state| state.router_configured = false).await;
            (
                app,
                key_caller(Some("u1"), Some("internal_user"), &[]),
                String::from(DEFAULT_BODY),
            )
        }
        GuardCase::RouterBeforeBudget => {
            let app = TestApp::start_with(|state| state.router_configured = false).await;
            (
                app,
                master_caller(),
                String::from(r#"{"organization_alias":"acme","max_budget":-1}"#),
            )
        }
        GuardCase::BudgetAfterRouter => {
            let app = TestApp::start().await;
            (
                app,
                master_caller(),
                String::from(r#"{"organization_alias":"acme","max_budget":-1}"#),
            )
        }
    }
}

#[rstest]
#[case::proxy_admin(Some("proxy_admin"), 200, "")]
#[case::proxy_admin_viewer(
    Some("proxy_admin_viewer"),
    401,
    "Only admins can create orgs. Your role is = proxy_admin_viewer"
)]
#[case::internal_user(
    Some("internal_user"),
    401,
    "Only admins can create orgs. Your role is = internal_user"
)]
#[case::org_admin(
    Some("org_admin"),
    401,
    "Only admins can create orgs. Your role is = org_admin"
)]
#[case::missing_role(None, 401, "Only admins can create orgs. Your role is = None")]
#[tokio::test]
async fn create_role_matrix(
    #[case] role: Option<&str>,
    #[case] status: u16,
    #[case] message: &str,
) {
    let app = TestApp::start().await;
    let caller = key_caller(Some("u1"), role, &[]);
    let reply = app.post(caller, DEFAULT_BODY).await;
    assert_eq!(reply.status, StatusCode::from_u16(status).unwrap());
    if status == 200 {
        assert_eq!(reply.text_field("organization_alias"), "acme");
    } else {
        assert_eq!(reply.detail_error(), message);
        assert_eq!(app.database.organization_count().await, 0);
    }
    app.close().await;
}

#[rstest]
#[case::max_budget_negative(
    r#"{"organization_alias":"a","max_budget":-1}"#,
    400,
    "max_budget must be a non-negative finite number. Received: -1"
)]
#[case::max_budget_zero(r#"{"organization_alias":"a","max_budget":0}"#, 200, "")]
#[case::max_budget_infinite(
    r#"{"organization_alias":"a","max_budget":1e400}"#,
    400,
    "max_budget must be a non-negative finite number. Received: inf"
)]
#[case::max_budget_negative_infinite(
    r#"{"organization_alias":"a","max_budget":-1e400}"#,
    400,
    "max_budget must be a non-negative finite number. Received: -inf"
)]
#[case::soft_budget_negative(
    r#"{"organization_alias":"a","soft_budget":-2.5}"#,
    400,
    "soft_budget must be a non-negative finite number. Received: -2.5"
)]
#[case::soft_budget_zero(r#"{"organization_alias":"a","soft_budget":0}"#, 200, "")]
#[case::max_budget_out_of_range(
    r#"{"organization_alias":"a","max_budget":1e30}"#,
    400,
    "max_budget must be a number the budget table can store. Received: 1e+30"
)]
#[case::temp_budget_out_of_range(
    r#"{"organization_alias":"a","temp_budget_increase":1e30}"#,
    400,
    "temp_budget_increase must be a number the budget table can store. Received: 1e+30"
)]
#[case::max_checked_before_soft(
    r#"{"organization_alias":"a","max_budget":-1,"soft_budget":-1}"#,
    400,
    "max_budget must be a non-negative finite number. Received: -1"
)]
#[tokio::test]
async fn create_budget_number_matrix(
    #[case] body: &str,
    #[case] status: u16,
    #[case] message: &str,
) {
    let app = TestApp::start().await;
    let reply = app.post(master_caller(), body).await;
    assert_eq!(reply.status, StatusCode::from_u16(status).unwrap());
    if status == 200 {
        assert_eq!(app.database.budget_count().await, 1);
    } else {
        assert_eq!(reply.detail_error(), message);
        assert_eq!(app.database.budget_count().await, 0);
    }
    app.close().await;
}

#[tokio::test]
async fn native_organization_routes_without_license() {
    let app = TestApp::start().await;
    let allowed = app.post(master_caller(), DEFAULT_BODY).await;
    assert_eq!(allowed.status, StatusCode::OK);
    assert_eq!(app.database.organization_count().await, 1);
    // the only refusal left is the handler's own admin check, never the enterprise license answer
    let refused = app
        .post(
            key_caller(Some("u1"), Some("internal_user"), &[]),
            DEFAULT_BODY,
        )
        .await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        refused.detail_error(),
        "Only admins can create orgs. Your role is = internal_user"
    );
    app.close().await;
}

#[tokio::test]
async fn production_router_reaches_the_creation_handler() {
    // the handler's role guard answers before any database read, so the URL only has to open the proxy pool
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  database_url: postgresql://seed:seed@127.0.0.1:1/betterlite\n")
    .unwrap();
    let application = router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    )
    .layer(Extension(key_caller(
        Some("u1"),
        Some("internal_user"),
        &[],
    )));
    let response = application
        .oneshot(
            Request::post("/organization/new")
                .header("content-type", "application/json")
                .body(Body::from(DEFAULT_BODY))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let reply = Reply {
        status,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    };
    // the route-match gate admits the path, so the handler's own admin check answers the non-admin
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.detail_error(),
        "Only admins can create orgs. Your role is = internal_user"
    );
}

#[tokio::test]
async fn create_nonfinite_literal_rejected() {
    let app = TestApp::start().await;
    let reply = app
        .post(
            master_caller(),
            r#"{"organization_alias":"acme","max_budget":NaN}"#,
        )
        .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    // the body never becomes a request, so no budget or organization row is written
    assert_eq!(app.database.budget_count().await, 0);
    assert_eq!(app.database.organization_count().await, 0);
    app.close().await;
}
