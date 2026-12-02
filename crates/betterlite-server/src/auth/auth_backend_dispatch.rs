use axum::body::Body;
use axum::http::{Extensions, HeaderMap, Request};
use betterlite_auth::auth_headers::mode;

use crate::auth::auth_identity::{
    AuthContext, CarriedStageInput, StageFailure, StageInput, carried_stage_input,
};
use crate::auth::oauth_tokens::{self, PreStage};
use crate::state::ServerState;

mod tests;

// An enabled OAuth backend answers before the credential gate; every other request keeps its credential and the main path's answer.
pub(crate) async fn run(
    state: &ServerState,
    headers: &HeaderMap,
    path: &str,
    extensions: &Extensions,
) -> Result<Option<AuthContext>, StageFailure> {
    let flags = mode::flags(&state.config.sections.auth_headers);
    let enabled = flags.enable_oauth2_auth.0
        || flags.enable_oauth2_proxy_auth.0
        || flags.enable_jwt_auth.0;
    if !enabled {
        return Ok(None);
    }
    match oauth_tokens::pre_stage(headers, path, extensions).await {
        PreStage::Skipped => Ok(None),
        PreStage::Authenticated(context) => Ok(Some(*context)),
        PreStage::Rejected(failure) => Err(failure),
    }
}

// The stage carries the identity the builder already resolved; B875 fills the enabled backends.
pub(crate) fn stage_input(
    _request: &Request<Body>,
    authenticated: Option<&AuthContext>,
) -> Result<StageInput, StageFailure> {
    Ok(StageInput::AuthBackendDispatch(Box::new(
        carried_stage_input(authenticated)?,
    )))
}

pub(crate) fn run_stage(input: &CarriedStageInput) -> Result<AuthContext, StageFailure> {
    Ok(input.context.clone())
}
