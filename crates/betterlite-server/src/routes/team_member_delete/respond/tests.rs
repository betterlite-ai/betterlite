#![cfg(test)]

use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_server_management::member_request_contracts::MemberContractError;
use betterlite_server_management::team_member_delete::error::{
    MemberDeleteError, MemberDeleteRejection,
};

use super::{facts, internal_error, rejection_response, respond_error, unprocessable};

async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn unprocessable_answers_422_with_the_validation_detail() {
    let error = MemberContractError::Validation {
        message: "team_id is required".to_owned(),
    };
    let response = unprocessable(&error);
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body_text(response).await,
        r#"{"detail":"team_id is required"}"#
    );
}

#[tokio::test]
async fn respond_error_maps_a_rejection_with_its_detail() {
    let error = MemberDeleteError::Rejection(MemberDeleteRejection::MissingTeamId);
    let response = respond_error(&error);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_text(response).await,
        r#"{"detail":{"error":"No team id passed in"}}"#
    );
}

#[tokio::test]
async fn respond_error_maps_an_internal_failure_to_its_envelope() {
    let response = respond_error(&MemberDeleteError::MissingRow);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_text(response).await;
    assert!(body.contains(r#""type":"internal_server_error""#));
    assert!(body.contains(r#""code":"500""#));
}

#[tokio::test]
async fn rejection_response_uses_the_rejection_status() {
    let forbidden = MemberDeleteRejection::Forbidden {
        route: "/team/member_delete",
        team_id: "team-1".to_owned(),
    };
    assert_eq!(
        rejection_response(&forbidden).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        rejection_response(&MemberDeleteRejection::NoDatabase).status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        rejection_response(&MemberDeleteRejection::UserNotInTeam).status(),
        StatusCode::BAD_REQUEST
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
    let rejection = MemberDeleteError::Rejection(MemberDeleteRejection::MissingTeamId);
    let rejection_facts = facts(&rejection);
    assert_eq!(rejection_facts.class_name, "HTTPException");
    assert_eq!(rejection_facts.status_code, Some(400));
    assert_eq!(
        rejection_facts.message.as_deref(),
        Some("No team id passed in")
    );
    let forbidden = MemberDeleteError::Rejection(MemberDeleteRejection::Forbidden {
        route: "/team/member_delete",
        team_id: "team-1".to_owned(),
    });
    assert_eq!(facts(&forbidden).status_code, Some(403));
    let missing_database = MemberDeleteError::Rejection(MemberDeleteRejection::NoDatabase);
    assert_eq!(facts(&missing_database).status_code, Some(500));
    let missing_row = facts(&MemberDeleteError::MissingRow);
    assert_eq!(missing_row.class_name, "InternalServerError");
    assert_eq!(missing_row.status_code, Some(500));
    assert!(missing_row.message.is_some());
}
