#![cfg(test)]

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use betterlite_db::postgres_store::session::PostgresStore;

// The static node answers the read of a tool named "policy", and without a database it keeps the shared error body.
#[tokio::test]
async fn policy_tool_answers_the_missing_database_body() {
    let response = super::policy_tool(State::<Option<Arc<PostgresStore>>>(None)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}
