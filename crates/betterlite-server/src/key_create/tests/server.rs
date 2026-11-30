use std::collections::BTreeMap;

use betterlite_auth::auth_limit_inputs::error::AuthLimitInputsError;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};

use crate::key_create::error::KeyCreateError;
use crate::key_create::server::enforce_output_token_estimates;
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
