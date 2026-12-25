#![cfg(test)]

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Bytes, to_bytes};
use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::response::IntoResponse as _;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::team_models::decode::decode_request;
use betterlite_server_management::team_models::error::TeamModelsError;
use betterlite_server_management::team_models::request::TeamModelsRequest;
use rstest::rstest;

use crate::auth::route_match::{RouteMatchError, admit};
use crate::management_effects::wrapper::NoEffects;

use super::error::RouteError;
use super::{ADD_PATH, DELETE_PATH, Operation, TeamModelsState, run, team_model_handler};

fn state() -> Arc<TeamModelsState> {
    Arc::new(TeamModelsState {
        database: None,
        access: None,
        body_settings: RequestBodySettings::default(),
        limits: ApiLimits::default(),
        effects: NoEffects,
    })
}

fn caller() -> AuthContext {
    let principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"user","roles":[],"auth_method":"api_key"}"#,
    )
    .expect("the test principal");
    AuthContext { principal }
}

fn request(models: &[&str]) -> TeamModelsRequest {
    TeamModelsRequest {
        team_id: String::from("team-1"),
        models: models.iter().map(|model| String::from(*model)).collect(),
    }
}

#[test]
fn paths_select_their_operation() {
    assert!(matches!(Operation::for_path(ADD_PATH), Operation::Add));
    assert!(matches!(
        Operation::for_path(DELETE_PATH),
        Operation::Delete
    ));
}

#[test]
fn the_wrapper_call_names_the_litellm_writes() {
    assert_eq!(Operation::Add.function_name(), "team_model_add");
    assert_eq!(Operation::Delete.function_name(), "team_model_delete");
}

#[test]
fn the_route_match_stage_admits_both_writes() {
    admit(ADD_PATH, "POST").unwrap();
    admit(DELETE_PATH, "POST").unwrap();
    assert!(matches!(
        admit("/team/model/add/extra", "POST"),
        Err(RouteMatchError::Unrecognized)
    ));
}

#[tokio::test]
async fn handlers_require_auth() {
    let add = Box::pin(team_model_handler(
        State(Arc::clone(&state())),
        None,
        Uri::from_static(ADD_PATH),
        Bytes::from_static(b"{}"),
    ))
    .await;
    assert_eq!(add.status(), StatusCode::UNAUTHORIZED);
    let delete = Box::pin(team_model_handler(
        State(Arc::clone(&state())),
        None,
        Uri::from_static(DELETE_PATH),
        Bytes::from_static(b"{}"),
    ))
    .await;
    assert_eq!(delete.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_missing_database_answers_the_declared_500() {
    let error = run(&state(), &caller(), request(&["gpt-4"]), Operation::Add)
        .await
        .unwrap_err();
    assert!(matches!(
        &error,
        RouteError::Models(TeamModelsError::NoDatabase)
    ));
    assert_eq!(
        error.to_string(),
        "No db connected",
        "the route keeps LiteLLM's detail text"
    );
}

#[test]
fn facts_name_the_declared_failures() {
    let forbidden = RouteError::Models(TeamModelsError::Forbidden).facts();
    assert_eq!(forbidden.class_name, "HTTPException");
    assert_eq!(forbidden.status_code, Some(403_u16));
    assert_eq!(forbidden.response_status_code, Some(403_u16));
    assert_eq!(
        forbidden.message.as_deref(),
        Some("Only proxy admin or team admin can modify team models")
    );
    assert!(forbidden.class.is_none());
    let unexpected = RouteError::Models(TeamModelsError::AccessLookup).facts();
    assert_eq!(unexpected.class_name, "Exception");
    assert_eq!(unexpected.status_code, None);
    assert_eq!(unexpected.response_status_code, None);
}

#[tokio::test]
async fn declared_failures_keep_the_detail_body() {
    let response = RouteError::Models(TeamModelsError::NoDatabase).into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body");
    assert_eq!(body.as_ref(), br#"{"detail":{"error":"No db connected"}}"#);
    let not_found = RouteError::Models(TeamModelsError::TeamNotFound {
        team_id: String::from("team-1"),
    })
    .into_response();
    assert_eq!(not_found.status(), StatusCode::NOT_FOUND);
    let missing_body = to_bytes(not_found.into_body(), usize::MAX)
        .await
        .expect("the body");
    assert_eq!(
        missing_body.as_ref(),
        br#"{"detail":{"error":"Team not found, passed team_id=team-1"}}"#
    );
}

#[tokio::test]
async fn internal_errors_answer_the_unhandled_handler_body() {
    let response = RouteError::Models(TeamModelsError::AccessLookup).into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body");
    assert_eq!(
        body.as_ref(),
        br#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
    );
}

#[rstest]
fn replays_the_team_models_request_corpus(
    #[files("fuzz/corpus/team_models_request/*")] path: PathBuf,
) {
    let bytes = fs::read(path).unwrap();
    drop(decode_request(&bytes));
}
