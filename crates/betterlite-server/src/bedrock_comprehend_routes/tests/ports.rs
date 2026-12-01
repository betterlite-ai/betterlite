use std::time::SystemTime;

use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_bedrock::embedding_call::Clock as _;

use super::super::ports::{SystemClock, caller_failure};

#[test]
fn ports_the_system_clock_reads_the_wall_clock() {
    assert!(SystemClock.now() > SystemTime::UNIX_EPOCH);
}

#[test]
fn ports_a_caller_that_cannot_be_read_answers_500() {
    let response = caller_failure(&AuthError::NonStringApiKey);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}
