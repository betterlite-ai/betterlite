use axum::http::{Method, StatusCode};

use super::support::{caller, empty_router, send};

const LIST: &str = "/policies/name/shared/versions";
const STATUS: &str = "/policies/v1/status";
const COMPARE: &str = "/policies/compare?version_a=v1&version_b=v2";
const ALL_VERSIONS: &str = "/policies/name/shared/all-versions";

#[tokio::test]
async fn list_without_a_database_answers_500() {
    let response = send(
        empty_router(),
        Method::GET,
        LIST,
        Some(&caller("alice")),
        None,
    )
    .await;

    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response.detail(), "Database not connected");
}

#[tokio::test]
async fn create_without_a_database_answers_500() {
    let response = send(
        empty_router(),
        Method::POST,
        LIST,
        Some(&caller("alice")),
        Some("{}"),
    )
    .await;

    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response.detail(), "Database not connected");
}

#[tokio::test]
async fn status_without_a_database_answers_500() {
    let response = send(
        empty_router(),
        Method::PUT,
        STATUS,
        Some(&caller("alice")),
        Some(r#"{"version_status": "published"}"#),
    )
    .await;

    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response.detail(), "Database not connected");
}

#[tokio::test]
async fn compare_without_a_database_answers_500() {
    let response = send(
        empty_router(),
        Method::GET,
        COMPARE,
        Some(&caller("alice")),
        None,
    )
    .await;

    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response.detail(), "Database not connected");
}

#[tokio::test]
async fn delete_without_a_database_answers_500() {
    let response = send(
        empty_router(),
        Method::DELETE,
        ALL_VERSIONS,
        Some(&caller("alice")),
        None,
    )
    .await;

    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response.detail(), "Database not connected");
}

#[tokio::test]
async fn read_routes_refuse_a_missing_caller() {
    let router = empty_router();
    let list = send(router.clone(), Method::GET, LIST, None, None).await;
    let compare = send(router.clone(), Method::GET, COMPARE, None, None).await;
    let delete = send(router, Method::DELETE, ALL_VERSIONS, None, None).await;

    assert_eq!(list.status, StatusCode::UNAUTHORIZED);
    assert_eq!(compare.status, StatusCode::UNAUTHORIZED);
    assert_eq!(delete.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn write_routes_refuse_a_missing_caller() {
    let router = empty_router();
    let create = send(router.clone(), Method::POST, LIST, None, Some("{}")).await;
    let status = send(
        router,
        Method::PUT,
        STATUS,
        None,
        Some(r#"{"version_status": "published"}"#),
    )
    .await;

    assert_eq!(create.status, StatusCode::UNAUTHORIZED);
    assert_eq!(status.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_caller_check_runs_before_the_body_decodes() {
    let response = send(empty_router(), Method::POST, LIST, None, Some("{")).await;

    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_bad_create_body_answers_422_before_the_database_check() {
    let response = send(
        empty_router(),
        Method::POST,
        LIST,
        Some(&caller("alice")),
        Some("{"),
    )
    .await;

    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = response.validation();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "json_invalid");
    assert_eq!(issues[0].loc, ["body"]);
    assert_eq!(issues[0].msg, "JSON decode error");
}

#[tokio::test]
async fn a_create_body_with_a_wrong_source_type_answers_422() {
    let response = send(
        empty_router(),
        Method::POST,
        LIST,
        Some(&caller("alice")),
        Some(r#"{"source_policy_id": 7}"#),
    )
    .await;

    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = response.validation();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "string_type");
    assert_eq!(issues[0].loc, ["body", "source_policy_id"]);
    assert_eq!(issues[0].msg, "Input should be a valid string");
}

#[tokio::test]
async fn a_bad_status_body_answers_422_before_the_database_check() {
    let response = send(
        empty_router(),
        Method::PUT,
        STATUS,
        Some(&caller("alice")),
        Some("{}"),
    )
    .await;

    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = response.validation();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "string_type");
    assert_eq!(issues[0].loc, ["body", "version_status"]);
    assert_eq!(issues[0].msg, "Input should be a valid string");
}

#[tokio::test]
async fn compare_without_query_parameters_answers_422() {
    let response = send(
        empty_router(),
        Method::GET,
        "/policies/compare",
        Some(&caller("alice")),
        None,
    )
    .await;

    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = response.validation();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "missing");
    assert_eq!(issues[0].loc, ["query", "version_a"]);
    assert_eq!(issues[0].msg, "Field required");
}

#[tokio::test]
async fn compare_with_one_query_parameter_answers_422() {
    let response = send(
        empty_router(),
        Method::GET,
        "/policies/compare?version_a=v1",
        Some(&caller("alice")),
        None,
    )
    .await;

    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = response.validation();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "missing");
    assert_eq!(issues[0].loc, ["query", "version_b"]);
    assert_eq!(issues[0].msg, "Field required");
}
