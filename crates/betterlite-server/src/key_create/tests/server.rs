use std::collections::BTreeMap;

use betterlite_auth::auth_limit_inputs::error::AuthLimitInputsError;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;

use crate::key_create::error::KeyCreateError;
use crate::key_create::server::{enforce_batch_limits, enforce_output_token_estimates};
use crate::key_create::tests::support::request;

#[test]
fn estimate_metadata_requires_an_admin() {
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).expect("an auth");
    let data = request(r#"{"metadata": {"default_estimated_output_tokens": 100}}"#);
    let result = enforce_output_token_estimates(&auth, &data);
    assert!(matches!(
        result,
        Err(KeyCreateError::Estimate(
            AuthLimitInputsError::EstimateAdminOnly { .. }
        ))
    ));
}

#[test]
fn batch_metadata_requires_an_admin() {
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).expect("an auth");
    let data = request(r#"{"metadata": {"batch_enqueued_token_limit": 100}}"#);
    let error = enforce_batch_limits(&auth, &data).unwrap_err();
    let (status, _) = error.failure().expect("a caller status");
    assert_eq!(status, 403_u16);
    assert!(matches!(
        error,
        KeyCreateError::Estimate(AuthLimitInputsError::BatchLimitAdminOnly { .. })
    ));
}

#[test]
fn batch_metadata_is_allowed_for_an_admin() {
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        "user_role".to_owned(),
        JsonData::String("proxy_admin".to_owned()),
    )])))
    .expect("an admin auth");
    let data = request(r#"{"metadata": {"batch_enqueued_token_limit": 100}}"#);
    enforce_batch_limits(&auth, &data).unwrap();
}

#[test]
fn batch_guard_ignores_a_request_without_metadata() {
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).expect("an auth");
    let data = request("{}");
    enforce_batch_limits(&auth, &data).unwrap();
}
