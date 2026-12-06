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
use rstest::rstest;

use super::activity_error;
use super::daily_activity;
use super::organization_metadata;
use super::pages_failure;
use super::query;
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
        "{\"detail\":[{\"type\":\"int_parsing\",\"loc\":[\"query\",\"page\"],\"msg\":\"Input should be a valid integer, unable to parse string as an integer\"},{\"type\":\"int_parsing\",\"loc\":[\"query\",\"page_size\"],\"msg\":\"Input should be a valid integer, unable to parse string as an integer\"}]}"
    );
}

#[rstest]
#[case::leading_zero("page=007")]
#[case::negative("page=-7")]
#[case::plus_sign("page=%2B7")]
#[case::underscore("page=1_0")]
#[case::zero_fraction("page=7.0")]
#[case::size_zero_fraction("page_size=7.0")]
#[tokio::test]
async fn pydantic_integer_forms_reach_the_pagination_parameters(#[case] raw_query: &str) {
    let response = daily_activity(
        State(None),
        Some(Extension(master_caller())),
        RawQuery(Some(raw_query.to_owned())),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_text(response).await;
    assert!(body.contains(CommonProxyErrors::DbNotConnectedError.as_str()));
}

#[rstest]
#[case::fraction("page=7.5")]
#[case::empty_fraction("page=7.")]
#[case::no_whole("page=.0")]
#[case::leading_underscore("page=_7")]
#[case::trailing_underscore("page=7_")]
#[case::double_underscore("page=1__0")]
#[case::exponent("page=1e3")]
#[tokio::test]
async fn forms_pydantic_refuses_answer_int_parsing(#[case] raw_query: &str) {
    let response = daily_activity(
        State(None),
        Some(Extension(master_caller())),
        RawQuery(Some(raw_query.to_owned())),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_text(response).await;
    assert!(body.contains("\"loc\":[\"query\",\"page\"]"));
}

#[rstest]
#[case::above_page("page=9223372036854775808", "\"loc\":[\"query\",\"page\"]")]
#[case::below_page("page=-9223372036854775809", "\"loc\":[\"query\",\"page\"]")]
#[case::below_page_size("page_size=-9223372036854775809", "\"loc\":[\"query\",\"page_size\"]")]
#[tokio::test]
async fn pagination_outside_the_64_bit_range_answers_int_parsing(
    #[case] raw_query: &str,
    #[case] location: &str,
) {
    let response = daily_activity(
        State(None),
        Some(Extension(master_caller())),
        RawQuery(Some(raw_query.to_owned())),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_text(response).await;
    assert!(body.contains(location));
}

#[rstest]
#[case::page_max("page=9223372036854775807")]
#[case::page_min("page=-9223372036854775808")]
#[case::page_size_max("page_size=9223372036854775807")]
#[tokio::test]
async fn the_signed_64_bit_edges_are_accepted(#[case] raw_query: &str) {
    let response = daily_activity(
        State(None),
        Some(Extension(master_caller())),
        RawQuery(Some(raw_query.to_owned())),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_text(response).await;
    assert!(body.contains(CommonProxyErrors::DbNotConnectedError.as_str()));
}

#[test]
fn a_repeated_parameter_keeps_its_last_value() {
    let decoded = query::decode_query(Some("page=1&page=2&model=first&model=second"));
    assert_eq!(decoded.page, Some(2));
    assert_eq!(
        decoded.values.get("model").map(String::as_str),
        Some("second")
    );
    assert!(decoded.invalid.is_empty());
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
