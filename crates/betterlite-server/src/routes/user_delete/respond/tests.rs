#![cfg(test)]

use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_server_management::user_delete::error::{UserDeleteError, UserDeleteRejection};

use super::{facts, internal_error, rejection_response, respond_error};

async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn not_found() -> UserDeleteError {
    UserDeleteError::Rejection(UserDeleteRejection::UserNotFound {
        user_id: String::from("u1"),
    })
}

#[tokio::test]
async fn respond_error_maps_a_rejection_with_its_detail() {
    let response = respond_error(&not_found());
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_text(response).await,
        r#"{"detail":{"error":"User not found, passed user_id=u1"}}"#
    );
}

#[tokio::test]
async fn respond_error_maps_a_database_failure_to_the_envelope() {
    let response = respond_error(&UserDeleteError::Database(DbError::NoDbConnected));
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_text(response).await;
    assert!(body.contains(r#""type":"internal_server_error""#));
    assert!(body.contains(r#""code":"500""#));
}

#[tokio::test]
async fn rejection_response_uses_the_rejection_status() {
    assert_eq!(
        rejection_response(&UserDeleteRejection::OutsideScope {
            user_id: String::from("u1"),
        })
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        rejection_response(&UserDeleteRejection::NoUserIds).status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        rejection_response(&UserDeleteRejection::NoDatabase).status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        rejection_response(&UserDeleteRejection::UserNotFound {
            user_id: String::from("u1"),
        })
        .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn internal_error_answers_the_openai_envelope() {
    let response = internal_error();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_text(response).await;
    assert!(body.contains("Internal Server Error"));
    assert!(body.contains(r#""code":"500""#));
}

#[test]
fn facts_read_the_rejection_class_and_status() {
    let rejection = facts(&not_found());
    assert_eq!(rejection.class_name, "HTTPException");
    assert_eq!(rejection.status_code, Some(404));
    assert_eq!(
        rejection.message.as_deref(),
        Some("User not found, passed user_id=u1")
    );
    assert_eq!(
        facts(&UserDeleteError::Rejection(UserDeleteRejection::NoUserIds)).status_code,
        Some(400)
    );
    assert_eq!(
        facts(&UserDeleteError::Rejection(UserDeleteRejection::NoDatabase)).status_code,
        Some(500)
    );
    let database = facts(&UserDeleteError::Database(DbError::NoDbConnected));
    assert_eq!(database.class_name, "InternalServerError");
    assert_eq!(database.status_code, Some(500));
    assert!(database.message.is_some());
}
