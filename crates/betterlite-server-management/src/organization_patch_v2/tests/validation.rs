use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use rstest::rstest;

use crate::organization_patch_v2::error::NO_ACCESS_DETAIL;
use crate::organization_patch_v2::store::PostgresPatchWrites;

use super::support::{ACTOR_MISSING, Calls, TestApp, assert_refused, caller, json};

const INVALID_DURATION: &str =
    "invalid budget_duration: use a format like '1h', '24h', '7d', or '30d'";
const EMPTY_PERMISSION: &str = "object_permission cannot be an empty object; send null to clear it, or a non-empty object to set grants";

#[rstest]
#[case::budget_id(r#"{"budget_id":"x"}"#, "Extra inputs are not permitted")]
#[case::spend(r#"{"spend":1}"#, "Extra inputs are not permitted")]
#[case::organization_id(r#"{"organization_id":"x"}"#, "Extra inputs are not permitted")]
#[case::updated_by(r#"{"updated_by":"x"}"#, "Extra inputs are not permitted")]
#[case::not_an_object(
    "[1]",
    "Input should be a valid dictionary or object to extract fields from"
)]
#[tokio::test]
async fn v2_schema_unknown_fields(#[case] body: &str, #[case] message: &str) {
    let access = Calls::denying("editor");
    let state_access = Arc::clone(&access);
    let app = TestApp::with_unwired_store(state_access);
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.validation_detail(), message);
    assert_eq!(access.verified(), Vec::<String>::new());
}

#[tokio::test]
async fn v2_schema_all_known_fields_decode() {
    let app = TestApp::with_unwired_store(Calls::denying("editor"));
    let body = r#"{"organization_alias":"a","models":[],"metadata":{},"tpm_limit":0,"rpm_limit":0,"max_budget":0,"soft_budget":0,"max_parallel_requests":0,"model_max_budget":{},"budget_duration":"1d","object_permission":{"models":[]}}"#;
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_refused(&reply, 403, NO_ACCESS_DETAIL);
}

#[tokio::test]
async fn v2_database_and_actor_order() {
    let missing_database = TestApp::without_database(Calls::without_actor())
        .patch(Some(caller("editor")), "org-1", "{}")
        .await;
    assert_refused(
        &missing_database,
        500,
        CommonProxyErrors::DbNotConnectedError.as_str(),
    );

    let missing_actor = TestApp::with_unwired_store(Calls::without_actor())
        .patch(Some(caller("editor")), "org-1", "{}")
        .await;
    assert_refused(&missing_actor, 400, ACTOR_MISSING);

    let access = Calls::denying("");
    let state_access = Arc::clone(&access);
    let app = TestApp::with_unwired_store(state_access);
    let empty_caller = app.patch(Some(caller("")), "org-1", "{}").await;
    assert_refused(&empty_caller, 403, NO_ACCESS_DETAIL);
    assert_eq!(access.verified(), vec![String::from("org-1")]);
}

#[rstest]
#[case::max_budget_negative(
    r#"{"max_budget":-1}"#,
    422,
    "max_budget must be a non-negative finite number. Received: -1"
)]
#[case::soft_budget_negative(
    r#"{"soft_budget":-2.5}"#,
    422,
    "soft_budget must be a non-negative finite number. Received: -2.5"
)]
#[case::zero_passes(r#"{"max_budget":0,"soft_budget":0}"#, 403, NO_ACCESS_DETAIL)]
#[case::nulls_pass(r#"{"max_budget":null,"soft_budget":null}"#, 403, NO_ACCESS_DETAIL)]
#[tokio::test]
async fn v2_budget_numeric_matrix(#[case] body: &str, #[case] status: u16, #[case] message: &str) {
    let app = TestApp::with_unwired_store(Calls::denying("editor"));
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_refused(&reply, status, message);
}

#[rstest]
#[case::max_budget_checked_first(
    r#"{"max_budget":-1,"soft_budget":-2}"#,
    "max_budget must be a non-negative finite number. Received: -1"
)]
#[tokio::test]
async fn v2_budget_check_order(#[case] body: &str, #[case] message: &str) {
    let app = TestApp::with_unwired_store(Calls::denying("editor"));
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_refused(&reply, 422, message);
}

// serde_json refuses NaN/Infinity at parse time, unlike Python; this task records that as a deviation
#[rstest]
#[case::nan(r#"{"max_budget":NaN}"#)]
#[case::infinity(r#"{"max_budget":Infinity}"#)]
#[case::negative_infinity(r#"{"max_budget":-Infinity}"#)]
#[tokio::test]
async fn v2_nonfinite_literal_refused(#[case] body: &str) {
    let app = TestApp::with_unwired_store(Calls::denying("editor"));
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(reply.validation_detail().contains("at line 1 column"));
}

// serde refuses a value past Decimal's range before the handler; this task records that deviation too
#[rstest]
#[case::max_positive(r#"{"max_budget":1e30}"#)]
#[case::max_negative(r#"{"max_budget":-1e30}"#)]
#[case::soft_negative(r#"{"soft_budget":-1e30}"#)]
#[tokio::test]
async fn v2_budget_beyond_decimal_range_refused(#[case] body: &str) {
    let app = TestApp::with_unwired_store(Calls::denying("editor"));
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        reply
            .validation_detail()
            .contains("Scale exceeds the maximum precision allowed: 30 > 28")
    );
}

#[rstest]
#[case::tpm_negative(
    r#"{"tpm_limit":-1}"#,
    422,
    "tpm_limit must be non-negative. Received: -1"
)]
#[case::rpm_negative(
    r#"{"rpm_limit":-1}"#,
    422,
    "rpm_limit must be non-negative. Received: -1"
)]
#[case::parallel_negative(
    r#"{"max_parallel_requests":-1}"#,
    422,
    "max_parallel_requests must be non-negative. Received: -1"
)]
#[case::zero_passes(
    r#"{"tpm_limit":0,"rpm_limit":0,"max_parallel_requests":0}"#,
    403,
    NO_ACCESS_DETAIL
)]
#[tokio::test]
async fn v2_integer_limit_matrix(#[case] body: &str, #[case] status: u16, #[case] message: &str) {
    let app = TestApp::with_unwired_store(Calls::denying("editor"));
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_refused(&reply, status, message);
}

#[rstest]
#[case::tpm_checked_first(
    r#"{"tpm_limit":-1,"rpm_limit":-1,"max_parallel_requests":-1}"#,
    "tpm_limit must be non-negative. Received: -1"
)]
#[case::rpm_before_parallel(
    r#"{"rpm_limit":-1,"max_parallel_requests":-1}"#,
    "rpm_limit must be non-negative. Received: -1"
)]
#[tokio::test]
async fn v2_integer_limit_order(#[case] body: &str, #[case] message: &str) {
    let app = TestApp::with_unwired_store(Calls::denying("editor"));
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_refused(&reply, 422, message);
}

#[rstest]
#[case::invalid(r#"{"budget_duration":"abc"}"#)]
#[case::zero(r#"{"budget_duration":"0d"}"#)]
#[case::two_months(r#"{"budget_duration":"2mo"}"#)]
#[tokio::test]
async fn v2_duration_error(#[case] body: &str) {
    let app = TestApp::with_unwired_store(Calls::denying("editor"));
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_refused(&reply, 422, INVALID_DURATION);
}

#[rstest]
#[case::valid(r#"{"budget_duration":"1d"}"#)]
#[case::null(r#"{"budget_duration":null}"#)]
#[tokio::test]
async fn v2_duration_accepted(#[case] body: &str) {
    let app = TestApp::with_unwired_store(Calls::denying("editor"));
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_refused(&reply, 403, NO_ACCESS_DETAIL);
}

#[rstest]
#[case::not_a_number(
    r#"{"model_max_budget":{"gpt-4":{"budget_limit":"abc"}}}"#,
    "Invalid model_max_budget: gpt-4.budget_limit must be a number. Example of valid model_max_budget: https://docs.litellm.ai/docs/proxy/users"
)]
#[case::not_an_object(
    r#"{"model_max_budget":{"gpt-4":"five"}}"#,
    "Invalid model_max_budget: gpt-4 must map to an object. Example of valid model_max_budget: https://docs.litellm.ai/docs/proxy/users"
)]
#[tokio::test]
async fn v2_model_budget_value_error(#[case] body: &str, #[case] message: &str) {
    let app = TestApp::with_unwired_store(Calls::denying("editor"));
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_refused(&reply, 422, message);
}

#[rstest]
#[case::empty(r#"{"model_max_budget":{}}"#)]
#[case::null(r#"{"model_max_budget":null}"#)]
#[tokio::test]
async fn v2_model_budget_not_validated_when_falsey(#[case] body: &str) {
    let app = TestApp::with_unwired_store(Calls::denying("editor"));
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_refused(&reply, 403, NO_ACCESS_DETAIL);
}

#[rstest]
#[case::max_budget(
    r#"{"max_budget":-1,"model_max_budget":{"gpt-4":{"budget_limit":"abc"}}}"#,
    "max_budget must be a non-negative finite number. Received: -1"
)]
#[tokio::test]
async fn v2_numeric_before_model_budget(#[case] body: &str, #[case] message: &str) {
    let app = TestApp::with_unwired_store(Calls::denying("editor"));
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_refused(&reply, 422, message);
}

#[rstest]
#[case::alias(
    r#"{"organization_alias":null}"#,
    422,
    "organization_alias cannot be cleared; it is required"
)]
#[case::alias_null_before_models_null(
    r#"{"organization_alias":null,"models":null}"#,
    422,
    "organization_alias cannot be cleared; it is required"
)]
#[case::empty_alias(r#"{"organization_alias":""}"#, 403, NO_ACCESS_DETAIL)]
#[case::models(
    r#"{"models":null}"#,
    422,
    "models cannot be set to null; send [] to clear it"
)]
#[case::empty_models(r#"{"models":[]}"#, 403, NO_ACCESS_DETAIL)]
#[case::models_null_before_empty_permission(
    r#"{"models":null,"object_permission":{}}"#,
    422,
    "models cannot be set to null; send [] to clear it"
)]
#[case::permission_empty(r#"{"object_permission":{}}"#, 422, EMPTY_PERMISSION)]
#[case::permission_null(r#"{"object_permission":null}"#, 403, NO_ACCESS_DETAIL)]
#[tokio::test]
async fn v2_clear_token_matrix(#[case] body: &str, #[case] status: u16, #[case] message: &str) {
    let app = TestApp::with_unwired_store(Calls::denying("editor"));
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_refused(&reply, status, message);
}

#[rstest]
#[case::empty_list_grant(r#"{"object_permission":{"models":[]}}"#)]
#[case::empty_servers_grant(r#"{"object_permission":{"mcp_servers":[]}}"#)]
#[case::false_flag_grant(r#"{"object_permission":{"mcp_tool_search_enabled":false}}"#)]
#[tokio::test]
async fn v2_permission_empty_vs_empty_grant(#[case] body: &str) {
    let app = TestApp::with_unwired_store(Calls::denying("editor"));
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_refused(&reply, 403, NO_ACCESS_DETAIL);
}

#[rstest]
#[case::models_null_is_empty(r#"{"object_permission":{"models":null}}"#)]
#[case::toolsets_null_is_empty(r#"{"object_permission":{"mcp_toolsets":null}}"#)]
#[tokio::test]
async fn v2_permission_null_fields_are_empty(#[case] body: &str) {
    let app = TestApp::with_unwired_store(Calls::denying("editor"));
    let reply = app.patch(Some(caller("editor")), "org-1", body).await;
    assert_refused(&reply, 422, EMPTY_PERMISSION);
}

#[tokio::test]
async fn v2_validation_before_scope() {
    let access = Calls::denying("editor");
    let state_access = Arc::clone(&access);
    let app = TestApp::with_unwired_store(state_access);
    let refused = app
        .patch(Some(caller("editor")), "org-1", r#"{"max_budget":-1}"#)
        .await;
    assert_refused(
        &refused,
        422,
        "max_budget must be a non-negative finite number. Received: -1",
    );
    assert_eq!(access.verified(), Vec::<String>::new());
    let scoped = app.patch(Some(caller("editor")), "org-1", "{}").await;
    assert_refused(&scoped, 403, NO_ACCESS_DETAIL);
    assert_eq!(access.verified(), vec![String::from("org-1")]);
}

#[tokio::test]
async fn v2_actor_before_field_validation() {
    let app = TestApp::with_unwired_store(Calls::without_actor());
    let refused = app
        .patch(Some(caller("editor")), "org-1", r#"{"max_budget":-1}"#)
        .await;
    assert_refused(&refused, 400, ACTOR_MISSING);
    // the typed body is decoded before the handler, so a schema refusal still comes first
    let schema_refusal = app
        .patch(Some(caller("editor")), "org-1", r#"{"nonsense":1}"#)
        .await;
    assert_eq!(schema_refusal.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn v2_permission_prepare_failure_is_internal() {
    let app = TestApp::start().await;
    let db = app.db();
    db.seed_budget("budget-1", 5.0).await;
    db.seed_organization("org-1", "existing", None).await;
    db.execute(r#"DROP TABLE "LiteLLM_ObjectPermissionTable""#, &[])
        .await;
    let reply = app
        .patch(
            Some(caller("editor")),
            "org-1",
            r#"{"object_permission":{"mcp_servers":["s1"]}}"#,
        )
        .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.field("error"),
        json(r#"{"message":"Internal server error","type":"internal_server_error"}"#)
    );
    app.close().await;
}

#[tokio::test]
async fn v2_missing_after_scope() {
    let access = Calls::allowing("editor");
    let state_access = Arc::clone(&access);
    let app = TestApp::start_with(state_access, Arc::new(PostgresPatchWrites)).await;
    let reply = app.patch(Some(caller("editor")), "org-404", "{}").await;
    assert_refused(
        &reply,
        404,
        "Organization not found for organization_id=org-404",
    );
    assert_eq!(access.verified(), vec![String::from("org-404")]);
    assert_eq!(app.db().write_log().await, Vec::<String>::new());
    app.close().await;
}
