#![cfg(test)]

use super::{
    AVAILABILITY, Body, StatusCode, VALIDATION, caller_through_key_stage, empty_config,
    master_caller, post, rstest, state_for, to_bytes,
};
use axum::body::Bytes;
use futures_util::{FutureExt as _, stream::pending};
use std::convert::Infallible;
use tokio::time::{Duration, advance, timeout};

const NON_OBJECT: &str =
    r#"{"detail":[{"type":"value_error","loc":["body"],"msg":"Input should be an object"}]}"#;
const MISSING_BODY: &str =
    r#"{"detail":[{"type":"missing","loc":["body"],"msg":"Field required"}]}"#;

#[rstest]
#[case::missing(VALIDATION, "{}", r#"{"detail":[{"type":"missing","loc":["body","complexity_router_config"],"msg":"Field required"}]}"#)]
#[case::before_lookup(VALIDATION, r#"{"team_id":"t"}"#, r#"{"detail":[{"type":"missing","loc":["body","complexity_router_config"],"msg":"Field required"}]}"#)]
#[case::syntax(
    VALIDATION,
    "{",
    r#"{"detail":[{"type":"json_invalid","loc":["body",1],"msg":"JSON decode error"}]}"#
)]
#[case::wrong_team(AVAILABILITY, r#"{"team_id":42}"#, r#"{"detail":[{"type":"string_type","loc":["body","team_id"],"msg":"Input should be a valid string"}]}"#)]
#[case::array(AVAILABILITY, "[null,null,{}]", NON_OBJECT)]
#[case::malformed_array(
    AVAILABILITY,
    "[",
    r#"{"detail":[{"type":"json_invalid","loc":["body",1],"msg":"JSON decode error"}]}"#
)]
#[case::validation_null(VALIDATION, "null", NON_OBJECT)]
#[case::availability_null(AVAILABILITY, " \tnull\r\n", NON_OBJECT)]
#[case::validation_empty(VALIDATION, "", MISSING_BODY)]
#[case::availability_empty(AVAILABILITY, "", MISSING_BODY)]
#[tokio::test]
async fn router_preview_validation_boundaries(
    #[case] path: &'static str,
    #[case] body: &'static str,
    #[case] expected: &str,
) {
    let caller = caller_through_key_stage(r#"{"user_id":"me","user_role":"internal_user"}"#);
    let response = post(
        &state_for(&empty_config()),
        Some(caller),
        path,
        Body::from(body),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        to_bytes(response.into_body(), 1024).await.unwrap(),
        expected
    );
}

#[rstest]
#[case::validation(VALIDATION)]
#[case::availability(AVAILABILITY)]
#[tokio::test(start_paused = true)]
async fn router_preview_validation_behaviors(#[case] path: &'static str) {
    let server = state_for(&empty_config());
    let body = Body::from_stream(pending::<Result<Bytes, Infallible>>());
    let mut request = Box::pin(post(&server, Some(master_caller()), path, body));
    assert!(request.as_mut().now_or_never().is_none());
    advance(Duration::from_secs(29)).await;
    assert!(request.as_mut().now_or_never().is_none());
    let response = timeout(Duration::from_secs(2), request).await.unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
}
