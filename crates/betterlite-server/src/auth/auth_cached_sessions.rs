use axum::body::Body;
use axum::http::Request;
use secrecy::{ExposeSecret as _, SecretString};
use subtle::ConstantTimeEq as _;

use crate::auth::auth_identity::{
    AuthContext, CarriedStageInput, StageFailure, StageInput, carried_stage_input,
};

mod tests;

// A miss leaves the resolved key and end-user state absent; only this credential fact enters B2326.
pub(crate) fn session(presented: Option<&SecretString>, master: Option<&SecretString>) -> bool {
    let (Some(key), Some(configured)) = (presented, master) else {
        return false;
    };
    bool::from(
        key.expose_secret()
            .as_bytes()
            .ct_eq(configured.expose_secret().as_bytes()),
    )
}

// The stage carries the identity the builder already resolved; B876 fills the cached-session branches.
pub(crate) fn stage_input(
    _request: &Request<Body>,
    authenticated: Option<&AuthContext>,
) -> Result<StageInput, StageFailure> {
    Ok(StageInput::AuthCachedSessions(Box::new(
        carried_stage_input(authenticated)?,
    )))
}

pub(crate) fn run_stage(input: &CarriedStageInput) -> Result<AuthContext, StageFailure> {
    Ok(input.context.clone())
}
