#![cfg(test)]

mod database;
mod effects;
mod scoped;
mod transactions;

use super::routes;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;
use crate::state::audit_sink::Slot as AuditSinkSlot;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::auth_context::{AuthContext, master_key_context};
use betterlite_server_management::management_envelopes::ProblemDetail;
use rstest::rstest;
use secrecy::SecretString;
use std::sync::Arc;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

async fn request(state: &Arc<ServerState>, action: &str, body: &str) -> (StatusCode, String) {
    let master = SecretString::from("master");
    let caller = master_key_context(Some(&master), &master).unwrap().unwrap();
    authorized(state, action, body, caller).await
}

async fn authorized(
    state: &Arc<ServerState>,
    action: &str,
    body: &str,
    caller: AuthContext,
) -> (StatusCode, String) {
    let tasks = TaskTracker::new();
    // the shared pipeline spawns the key audit rows, so they finish on the tracker the test drains
    AuditSinkSlot::parts_with_tracker(state, &tasks);
    let app = routes(state)
        .layer(Extension(caller))
        .layer(Extension(tasks.clone()));
    let result = send(app, action, body).await;
    tasks.close();
    tasks.wait().await;
    result
}

async fn send(app: Router, action: &str, body: &str) -> (StatusCode, String) {
    let response = app
        .oneshot(
            Request::post(format!("/management/v1/teams/team/members/{action}"))
                .header("litellm-changed-by", "delegate")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[rstest]
#[case::delete("bulk_delete")]
#[case::update("bulk_update")]
#[tokio::test]
async fn missing_database_is_a_problem(#[case] action: &str) {
    let state = state_for(&empty_config());
    let (status, body) = request(&state, action, r#"{"members":[{"user_id":"u"}]}"#).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let problem: ProblemDetail = serde_json::from_str(&body).unwrap();
    assert_eq!(problem.r#type, "urn:litellm:error:database-not-connected");
    assert_eq!(problem.title, "Database not connected");
    assert_eq!(
        problem.detail,
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

#[rstest]
#[case::empty(r#"{"members":[]}"#)]
#[case::missing_identity(r#"{"members":[{}]}"#)]
#[case::both_identities(r#"{"members":[{"user_id":"u","user_email":"e"}]}"#)]
#[case::role(r#"{"members":[{"user_id":"u","role":"admin"}]}"#)]
#[case::outer_field(r#"{"members":[{"user_id":"u"}],"extra":1}"#)]
#[case::malformed("{")]
#[tokio::test]
async fn validation_precedes_database(
    #[values("bulk_delete", "bulk_update")] action: &str,
    #[case] body: &str,
) {
    let state = state_for(&empty_config());
    assert_eq!(
        request(&state, action, body).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[rstest]
#[case::delete("bulk_delete")]
#[case::update("bulk_update")]
#[tokio::test]
async fn unknown_query_is_a_problem(#[case] action: &str) {
    let state = state_for(&empty_config());
    let query = format!("{action}?extra=1");
    let (status, body) = request(&state, &query, r#"{"members":[{"user_id":"u"}]}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("unknown-query-parameter"));
}

#[rstest]
#[case::maximum(500, StatusCode::SERVICE_UNAVAILABLE)]
#[case::too_many(501, StatusCode::UNPROCESSABLE_ENTITY)]
#[tokio::test]
async fn member_count_is_bounded(
    #[values("bulk_delete", "bulk_update")] action: &str,
    #[case] count: usize,
    #[case] expected: StatusCode,
) {
    let state = state_for(&empty_config());
    let members = vec![r#"{"user_id":"u"}"#; count].join(",");
    let body = format!("{{\"members\":[{members}]}}");
    assert_eq!(request(&state, action, &body).await.0, expected);
}

#[tokio::test]
async fn duration_is_validated() {
    let state = state_for(&empty_config());
    assert_eq!(
        request(
            &state,
            "bulk_update",
            r#"{"members":[{"user_id":"u","budget_duration":"invalid"}]}"#
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[rstest]
#[case::delete("bulk_delete")]
#[case::update("bulk_update")]
#[tokio::test]
async fn missing_auth_is_rejected(#[case] action: &str) {
    let state = state_for(&empty_config());
    assert_eq!(
        send(routes(&state), action, "{}").await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn completion_names_and_failures() {
    use super::{Input, error::ActionError};
    use betterlite_server_management::bulk_team_removal::error::BulkRemovalError;
    use betterlite_server_management::team_request_contracts::bulk_members::{
        BulkBudgetUpdateRequest, BulkTeamMemberDeleteRequest,
    };
    let delete = Input::Delete(BulkTeamMemberDeleteRequest {
        members: Vec::new(),
    });
    let update = Input::Update(BulkBudgetUpdateRequest {
        members: Vec::new(),
    });
    assert_eq!(delete.function(), "bulk_delete_team_members_action");
    assert_eq!(update.function(), "bulk_update_team_member_budgets_action");
    assert_eq!(delete.failure(), "Failed to remove team members.");
    assert_eq!(update.failure(), "Failed to update team member budgets.");
    let problem = ActionError::Delete(BulkRemovalError::MissingRow).response(delete.failure());
    assert_eq!(problem.0.status, 500);
    assert_eq!(problem.0.title, "Internal server error");
    assert_eq!(problem.0.r#type, "urn:litellm:error:internal-server-error");
    assert_eq!(problem.0.detail, "Failed to remove team members.");
}

#[rstest]
#[case::outer(
    "bulk_delete",
    r#"{"members":[{"user_id":"first"}],"extra":1}"#,
    "extra: unknown field `extra`, expected `members`"
)]
#[case::role(
    "bulk_update",
    r#"{"members":[{"user_id":"first","role":"admin"}]}"#,
    "role: unknown field `role`, expected one of `user_id`, `user_email`, `max_budget_in_team`, `tpm_limit`, `rpm_limit`, `budget_duration`, `allowed_models`"
)]
#[tokio::test]
async fn body_diagnostics_are_native(
    #[case] action: &str,
    #[case] body: &str,
    #[case] detail: &str,
) {
    let state = state_for(&empty_config());
    let (status, response) = request(&state, action, body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let problem: ProblemDetail = serde_json::from_str(&response).unwrap();
    assert_eq!(problem.r#type, "urn:litellm:error:invalid-request-body");
    assert_eq!(problem.detail, detail);
}
