#![cfg(test)]

use axum::Extension;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::table_ops::rows::RowDecoder as _;
use betterlite_models::decisions::Json as WireJson;
use betterlite_server_management::user_list::error::UserListError;
use rstest::rstest;
use serde_json::json;
use tower::ServiceExt as _;

use super::{failure, routes};
use crate::auth_context::testing::master_caller;
use crate::routes::tests::{empty_config, state_for};

#[rstest]
#[case::missing_database(UserListError::NoDatabase, 500)]
#[case::forbidden(UserListError::Forbidden, 403)]
#[case::intersection(UserListError::Organization, 403)]
#[case::column(UserListError::SortColumn, 400)]
#[case::order(UserListError::SortOrder, 400)]
#[tokio::test]
async fn handler_error_envelope(#[case] error: UserListError, #[case] status: u16) {
    let state = state_for(&empty_config());
    let response = failure(&state, &HeaderMap::new(), &error);
    assert_eq!(response.status().as_u16(), status);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/json"
    );
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::to_value(serde_json::from_slice::<WireJson>(&body).unwrap()).unwrap(),
        json!({"detail":{"error":error.to_string()}})
    );
}

#[tokio::test]
async fn invalid_row_error_envelope() {
    let state = state_for(&empty_config());
    let row_error = LiteLLMUserTable::decode_row(r#"{"user_id":null}"#).unwrap_err();
    let response = failure(&state, &HeaderMap::new(), &UserListError::Row(row_error));
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::to_value(serde_json::from_slice::<WireJson>(&body).unwrap()).unwrap(),
        json!({"error":{"message":"Internal server error","type":"internal_server_error"}})
    );
}

#[rstest]
#[case::unauthenticated(false, "/user/list?page=0", 401)]
#[case::binding_before_database(true, "/user/list?page=0", 422)]
#[case::database_before_sort(true, "/user/list?sort_by=invalid", 500)]
#[tokio::test]
async fn authentication_and_query_order(
    #[case] authenticated: bool,
    #[case] path: &str,
    #[case] status: u16,
) {
    let state = state_for(&empty_config());
    let router = routes(&state);
    let app = if authenticated {
        router.layer(Extension(master_caller()))
    } else {
        router
    };
    let response = app
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), status);
}
