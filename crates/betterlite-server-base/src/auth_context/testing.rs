use std::collections::BTreeMap;

use betterlite_auth::auth_key_lookup::KeyLookupOutcome;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use secrecy::SecretString;

use super::{AuthContext, key_context, master_key_context};

pub const MASTER_TEXT: &str = "master";

pub const HASHED_KEY: &str = "hashed-key";

// the route tests' admin caller, shared by every server crate's tests through the testing feature
#[must_use]
#[expect(
    clippy::panic,
    reason = "a test fixture under cfg(any(test, feature)), which clippy's allow-panic-in-tests does not see as test code"
)]
pub fn master_caller() -> AuthContext {
    let master = SecretString::from(MASTER_TEXT.to_owned());
    let Ok(Some(context)) = master_key_context(Some(&master), &master) else {
        panic!("the master key authenticates");
    };
    context
}

#[must_use]
#[expect(
    clippy::expect_used,
    reason = "a test fixture under cfg(any(test, feature)), which clippy's allow-expect-in-tests does not see as test code"
)]
pub fn caller_through_key_stage(fields: &str) -> AuthContext {
    let decoded: BTreeMap<String, JsonData> =
        serde_json::from_str(fields).expect("the key fields are a JSON object");
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("the key fixture builds");
    key_context(&KeyLookupOutcome {
        auth,
        hashed_token: HASHED_KEY.to_owned(),
    })
}
