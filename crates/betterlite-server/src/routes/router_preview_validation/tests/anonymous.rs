#![cfg(test)]

use super::{AVAILABILITY, Body, StatusCode, VALIDATION, empty_config, post, rstest, state_for};

#[rstest]
#[case::validate(VALIDATION)]
#[case::availability(AVAILABILITY)]
#[tokio::test]
async fn router_preview_validation_boundaries(#[case] path: &'static str) {
    let result = post(&state_for(&empty_config()), None, path, Body::from("{")).await;
    assert_eq!(result.status(), StatusCode::UNAUTHORIZED);
}
