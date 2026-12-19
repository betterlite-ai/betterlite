#![cfg(test)]

use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_auth::identity::{AgentIdentityFailure, FailureCode};
use betterlite_core::agents::json::AgentJson;
use betterlite_db::postgres_store::errors::DbError;
use rstest::rstest;

use super::AgentWriteError;
use crate::agent_endpoints::agent_writes::card::AgentCardMergeError;
use crate::agent_endpoints::agent_writes::registry::AgentWriteRegistryError;
use crate::agent_endpoints::identity_admin::error::{Detail, IdentityAdminError};
use crate::agent_persistence::error::AgentPersistenceError;

async fn answer(error: AgentWriteError) -> (StatusCode, AgentJson) {
    let response = error.into_response();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn detail(body: &AgentJson) -> String {
    body.pointer("/detail")
        .and_then(AgentJson::as_str)
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn a_persistence_conflict_answers_409_with_its_text() {
    let error = AgentWriteError::Persistence(AgentPersistenceError::Conflict(
        "Agent name or Entra application is already registered",
    ));
    let (status, body) = answer(error).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        detail(&body),
        "Agent name or Entra application is already registered"
    );
}

#[rstest]
#[case(FailureCode::IdentityDenied, StatusCode::BAD_REQUEST)]
#[case(FailureCode::PolicyUnavailable, StatusCode::SERVICE_UNAVAILABLE)]
#[tokio::test]
async fn identity_failures_split_on_the_policy_code(
    #[case] code: FailureCode,
    #[case] expected: StatusCode,
) {
    let message = String::from("the identity did not pass");
    let error =
        AgentWriteError::Persistence(AgentPersistenceError::Identity(AgentIdentityFailure {
            code,
            message: message.clone(),
        }));
    let (status, body) = answer(error).await;
    assert_eq!(status, expected);
    assert_eq!(detail(&body), message);
}

#[tokio::test]
async fn any_other_persistence_failure_answers_500_with_its_display() {
    let error =
        AgentWriteError::Persistence(AgentPersistenceError::Database(DbError::NoDbConnected));
    let (status, body) = answer(error).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        detail(&body),
        "No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys"
    );
}

#[tokio::test]
async fn a_name_conflict_is_400_and_a_missing_agent_is_404() {
    let (status, body) = answer(AgentWriteError::NameConflict {
        detail: String::from("Agent with name writer already exists"),
    })
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(detail(&body), "Agent with name writer already exists");
    let (missing_status, missing_body) = answer(AgentWriteError::NotFound {
        detail: String::from("Agent with ID agent-1 not found in DB."),
    })
    .await;
    assert_eq!(missing_status, StatusCode::NOT_FOUND);
    assert_eq!(
        detail(&missing_body),
        "Agent with ID agent-1 not found in DB."
    );
}

#[tokio::test]
async fn the_database_and_payload_failures_answer_their_statuses() {
    let (database_status, database_body) = answer(AgentWriteError::NoDatabase {
        detail: "Prisma client not initialized",
    })
    .await;
    assert_eq!(database_status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(detail(&database_body), "Prisma client not initialized");
    let (payload_status, payload_body) = answer(AgentWriteError::PayloadTooLarge).await;
    assert_eq!(payload_status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(detail(&payload_body), "the request body is too large");
    let (redaction_status, redaction_body) = answer(AgentWriteError::EmptyRedaction).await;
    assert_eq!(redaction_status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        detail(&redaction_body),
        "the agent response could not be built"
    );
    let source = serde_json::from_str::<u32>("not a number").unwrap_err();
    let (identity_status, identity_body) = answer(AgentWriteError::IdentityJson(source)).await;
    assert_eq!(identity_status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        detail(&identity_body),
        "the identity request could not be built"
    );
}

#[tokio::test]
async fn a_card_convert_failure_answers_500_with_its_text() {
    let source = serde_json::from_str::<u32>("not a number").unwrap_err();
    let error = AgentWriteError::Card(AgentCardMergeError::Convert(source));
    let (status, body) = answer(error).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(detail(&body), "the agent card could not be converted");
}

#[tokio::test]
async fn only_the_failures_inside_the_route_body_are_unexpected() {
    assert!(
        !AgentWriteError::Persistence(AgentPersistenceError::Conflict("taken")).is_unexpected()
    );
    assert!(
        !AgentWriteError::NameConflict {
            detail: String::from("taken"),
        }
        .is_unexpected()
    );
    assert!(
        !AgentWriteError::NotFound {
            detail: String::from("missing"),
        }
        .is_unexpected()
    );
    assert!(!AgentWriteError::PayloadTooLarge.is_unexpected());
    assert!(!AgentWriteError::UnreadableCaller.is_unexpected());
    assert!(
        !AgentWriteError::NoDatabase {
            detail: "Prisma client not initialized",
        }
        .is_unexpected()
    );
    assert!(
        AgentWriteError::Persistence(AgentPersistenceError::Database(DbError::NoDbConnected))
            .is_unexpected()
    );
    assert!(AgentWriteError::EmptyRedaction.is_unexpected());
    assert!(AgentWriteError::Registry(AgentWriteRegistryError::Shape).is_unexpected());
}

#[tokio::test]
async fn an_identity_admin_error_keeps_its_status_and_object_detail() {
    let error = IdentityAdminError {
        status: 403,
        detail: Detail::Object {
            error: String::from(
                "Only proxy admins can create, update, or delete agents. Your role=internal_user",
            ),
        },
    };
    let response = error.into_response();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: AgentJson = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        body.pointer("/detail/error")
            .and_then(AgentJson::as_str)
            .unwrap(),
        "Only proxy admins can create, update, or delete agents. Your role=internal_user"
    );
}
