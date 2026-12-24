#![cfg(test)]

use super::{
    AVAILABILITY, Body, StatusCode, VALIDATION, caller_through_key_stage, empty_config, post,
    rstest, state_for, to_bytes,
};

#[rstest]
#[case::missing(VALIDATION, "{}", r#"{"detail":[{"type":"missing","loc":["body","complexity_router_config"],"msg":"Field required"}]}"#)]
#[case::before_lookup(VALIDATION, r#"{"team_id":"t"}"#, r#"{"detail":[{"type":"missing","loc":["body","complexity_router_config"],"msg":"Field required"}]}"#)]
#[case::syntax(
    VALIDATION,
    "{",
    r#"{"detail":[{"type":"json_invalid","loc":["body",1],"msg":"JSON decode error"}]}"#
)]
#[case::wrong_team(AVAILABILITY, r#"{"team_id":42}"#, r#"{"detail":[{"type":"string_type","loc":["body","team_id"],"msg":"Input should be a valid string"}]}"#)]
#[case::array(
    AVAILABILITY,
    "[null,null,{}]",
    r#"{"detail":[{"type":"value_error","loc":["body"],"msg":"Input should be an object"}]}"#
)]
#[case::malformed_array(
    AVAILABILITY,
    "[",
    r#"{"detail":[{"type":"json_invalid","loc":["body",1],"msg":"JSON decode error"}]}"#
)]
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
