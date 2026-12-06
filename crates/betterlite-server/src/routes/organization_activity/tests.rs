#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::Extension;
use axum::extract::RawQuery;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_analytics::canonical_date::InvalidDateRange;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_server_management::organization_activity::DailyActivityFailure;
use betterlite_server_management::organization_activity::error::OrganizationActivityError;
use betterlite_server_spend::daily_activity::pages::error::PagesError;

use super::activity_error;
use super::daily_activity;
use super::organization_metadata;
use super::pages_failure;
use crate::auth_context::testing::master_caller;

async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn an_unauthenticated_caller_is_refused_before_the_query_is_read() {
    let response = daily_activity(State(None), None, RawQuery(Some("page=seven".to_owned()))).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = body_text(response).await;
    assert!(body.contains("\"type\":\"auth_error\""));
}

#[tokio::test]
async fn an_invalid_page_answers_int_parsing_422() {
    let response = daily_activity(
        State(None),
        Some(Extension(master_caller())),
        RawQuery(Some("page=seven".to_owned())),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_text(response).await;
    assert!(body.contains("\"type\":\"int_parsing\""));
    assert!(body.contains("\"loc\":[\"query\",\"page\"]"));
    assert!(body.contains(
        "\"msg\":\"Input should be a valid integer, unable to parse string as an integer\""
    ));
}

#[tokio::test]
async fn every_invalid_pagination_parameter_gets_its_own_int_parsing_issue() {
    let response = daily_activity(
        State(None),
        Some(Extension(master_caller())),
        RawQuery(Some("page_size=eight&page=seven".to_owned())),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_text(response).await;
    assert_eq!(
        body,
        "{\"detail\":[{\"type\":\"int_parsing\",\"loc\":[\"query\",\"page\"],\"msg\":\"Input should be a valid integer, unable to parse string as an integer\",\"input\":\"seven\"},{\"type\":\"int_parsing\",\"loc\":[\"query\",\"page_size\"],\"msg\":\"Input should be a valid integer, unable to parse string as an integer\",\"input\":\"eight\"}]}"
    );
}

#[tokio::test]
async fn a_missing_database_answers_500() {
    let response = daily_activity(
        State(None),
        Some(Extension(master_caller())),
        RawQuery(None),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_text(response).await;
    assert!(body.contains(CommonProxyErrors::DbNotConnectedError.as_str()));
}

#[tokio::test]
async fn a_pool_less_database_answers_500_from_the_handler() {
    let database = Arc::new(PostgresStore { pool: None });
    let response = daily_activity(
        State(Some(database)),
        Some(Extension(master_caller())),
        RawQuery(None),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_text(response).await;
    assert!(body.contains("\"type\":\"internal_server_error\""));
    assert!(body.contains("\"code\":\"500\""));
}

#[tokio::test]
async fn activity_failures_keep_their_status_and_detail() {
    let forbidden = activity_error(OrganizationActivityError::Forbidden {
        organization_id: "org-a".to_owned(),
    });
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    let forbidden_body = body_text(forbidden).await;
    assert_eq!(
        forbidden_body,
        "{\"detail\":{\"error\":\"User is not org_admin for Organization= org-a.\"}}"
    );
    let invalid = activity_error(OrganizationActivityError::Activity(
        DailyActivityFailure::InvalidDate {
            reason: "Invalid date range: end_date must be on or after start_date".to_owned(),
        },
    ));
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    let invalid_body = body_text(invalid).await;
    assert_eq!(
        invalid_body,
        "{\"detail\":{\"error\":\"Invalid date range: end_date must be on or after start_date\"}}"
    );
}

#[tokio::test]
async fn repository_failures_answer_500() {
    let missing = activity_error(OrganizationActivityError::DatabaseNotConnected);
    assert_eq!(missing.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let missing_body = body_text(missing).await;
    assert!(missing_body.contains(CommonProxyErrors::DbNotConnectedError.as_str()));
    let failed = activity_error(OrganizationActivityError::Database(DbError::NoDbConnected));
    assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let failed_body = body_text(failed).await;
    assert!(failed_body.contains("\"type\":\"internal_server_error\""));
}

#[tokio::test]
async fn pages_failure_keeps_the_date_reason_and_wraps_the_rest() {
    let date_failure = pages_failure(PagesError::DateRange(InvalidDateRange {
        reason: "Invalid date range: start_date must be on or before end_date".to_owned(),
    }));
    let DailyActivityFailure::InvalidDate { reason } = date_failure else {
        panic!("the date range failure becomes the 400 failure");
    };
    assert_eq!(
        reason,
        "Invalid date range: start_date must be on or before end_date"
    );
    let overflow = pages_failure(PagesError::Overflow);
    assert!(matches!(overflow, DailyActivityFailure::Failed { .. }));
}

#[tokio::test]
async fn organization_metadata_carries_the_alias_and_a_null() {
    let mut metadata = BTreeMap::new();
    metadata.insert("org-a".to_owned(), Some("Alpha".to_owned()));
    metadata.insert("org-b".to_owned(), None);
    let entity_metadata = organization_metadata(&metadata);
    let alpha = entity_metadata.get("org-a").unwrap();
    assert_eq!(
        alpha.get("organization_alias"),
        Some(&DecisionJson::Text("Alpha".to_owned()))
    );
    let beta = entity_metadata.get("org-b").unwrap();
    assert_eq!(beta.get("organization_alias"), Some(&DecisionJson::Null));
}
