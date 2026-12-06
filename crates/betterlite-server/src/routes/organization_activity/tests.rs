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
use betterlite_auth::auth_identity::records::CredentialRef;
use betterlite_auth::auth_identity::records::NetworkContext;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_auth::auth_identity::records::UserIdentity;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::auth_identity::roles::PrincipalType;
use betterlite_auth::auth_identity::roles::Role;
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
use crate::auth::auth_identity::AuthContext;

fn principal(user_id: &str, roles: &[Role]) -> Principal {
    Principal {
        principal_type: PrincipalType::Human,
        subject: user_id.to_owned(),
        issuer: None,
        audience: Vec::new(),
        user: Some(UserIdentity {
            id: user_id.to_owned(),
            external_id: None,
            user_name: None,
            email: None,
            display_name: None,
        }),
        organization: None,
        teams: Vec::new(),
        project: None,
        end_user: None,
        roles: roles.to_vec(),
        scopes: Vec::new(),
        auth_method: AuthMethod::ApiKey,
        credential_ref: CredentialRef::default(),
        network: NetworkContext::default(),
        source_key: SourceKey::default(),
    }
}

fn caller(user_id: &str) -> Extension<AuthContext> {
    Extension(AuthContext {
        principal: principal(user_id, &[]),
    })
}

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
        Some(caller("user-1")),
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
async fn a_missing_database_answers_500() {
    let response = daily_activity(State(None), Some(caller("user-1")), RawQuery(None)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_text(response).await;
    assert!(body.contains(CommonProxyErrors::DbNotConnectedError.as_str()));
}

#[tokio::test]
async fn a_pool_less_database_answers_500_from_the_handler() {
    let database = Arc::new(PostgresStore { pool: None });
    let response = daily_activity(
        State(Some(database)),
        Some(caller("user-1")),
        RawQuery(None),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_text(response).await;
    assert!(body.contains("\"type\":\"internal_server_error\""));
    assert!(body.contains("\"code\":\"500\""));
}

#[tokio::test]
async fn a_forbidden_scope_answers_403_with_the_litellm_detail() {
    let response = activity_error(OrganizationActivityError::Forbidden {
        organization_id: "org-a".to_owned(),
    });
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = body_text(response).await;
    assert_eq!(
        body,
        "{\"detail\":{\"error\":\"User is not org_admin for Organization= org-a.\"}}"
    );
}

#[tokio::test]
async fn an_invalid_date_answers_400_with_the_reason() {
    let response = activity_error(OrganizationActivityError::Activity(
        DailyActivityFailure::InvalidDate {
            reason: "Invalid date range: end_date must be on or after start_date".to_owned(),
        },
    ));
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_text(response).await;
    assert_eq!(
        body,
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
