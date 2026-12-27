use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_server_management::team_activity::error::TeamActivityError;
use rstest::rstest;

use crate::daily_activity_common::error::DailyActivityScopeError;
use crate::daily_activity_entities::EntityScopeError;
use crate::daily_activity_export::error::ExportError;
use crate::daily_activity_scopes::build::ScopesError;

#[rstest]
#[case::missing_user(
    TeamActivityError::UserNotFound { user_id: "alice".to_owned() },
    StatusCode::NOT_FOUND,
    r#"{"detail":{"error":"User= alice not found"}}"#
)]
#[case::membership(
    TeamActivityError::TeamMembership { team_id: "ops".to_owned() },
    StatusCode::NOT_FOUND,
    r#"{"detail":{"error":"User does not belong to Team= ops. Call `/user/info` to see user's teams"}}"#
)]
#[case::bad_request(
    TeamActivityError::BadRequest { message: "invalid filter".to_owned() },
    StatusCode::BAD_REQUEST,
    r#"{"detail":{"error":"invalid filter"}}"#
)]
#[case::read_failure(
    TeamActivityError::Internal { message: "read failed".to_owned() },
    StatusCode::INTERNAL_SERVER_ERROR,
    r#"{"detail":{"error":"Failed to fetch analytics: read failed"}}"#
)]
#[tokio::test]
async fn team_scope_error_body(
    #[case] failure: TeamActivityError,
    #[case] status: StatusCode,
    #[case] expected: &str,
) {
    let entity = EntityScopeError::from(ScopesError::Team(failure));
    let error = ExportError::from_scope(DailyActivityScopeError::from(entity));
    assert_eq!(error.status_code(), status.as_u16());
    let response = error.into_response();
    assert_eq!(response.status(), status);
    let body = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(body, expected);
}
