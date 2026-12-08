#![cfg(test)]

use axum::http::StatusCode;
use betterlite_models::decisions::Json;

use super::{ReadFailure, TrustRejection};

#[test]
fn a_trust_rejection_carries_the_status_and_detail_litellm_raises() {
    let rejection = TrustRejection {
        status: StatusCode::FORBIDDEN,
        detail: Json::Text("blocked".to_owned()),
    };
    assert_eq!(rejection.status, StatusCode::FORBIDDEN);
    assert_eq!(rejection.detail, Json::Text("blocked".to_owned()));
    assert_eq!(rejection.clone(), rejection);
}

#[test]
fn a_credential_read_failure_says_why() {
    assert_eq!(
        ReadFailure::NoDatabase.to_string(),
        "no database is configured"
    );
    assert_eq!(
        ReadFailure::Failed.to_string(),
        "the credential read failed"
    );
}
