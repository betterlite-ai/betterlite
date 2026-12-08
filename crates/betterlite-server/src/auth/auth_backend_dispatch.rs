use axum::body::{Body, Bytes};
use axum::http::{Extensions, HeaderMap, Request};
use betterlite_auth::auth_headers::mode;

use crate::auth::auth_identity::credential_stages::{
    CredentialInput, CredentialStage, CredentialStep,
};
use crate::auth::auth_identity::{
    AuthContext, CarriedStageInput, StageFailure, StageInput, carried_stage_input,
};
use crate::auth::oauth_tokens::{self, PreStage};
use crate::state::ServerState;

pub mod rule;
mod tests;

pub(crate) async fn run(
    state: &ServerState,
    headers: &HeaderMap,
    path: &str,
    extensions: &Extensions,
) -> Result<Option<AuthContext>, StageFailure> {
    let flags = mode::flags(&state.config.sections.auth_headers);
    let enabled =
        flags.enable_oauth2_auth.0 || flags.enable_oauth2_proxy_auth.0 || flags.enable_jwt_auth.0;
    if !enabled {
        return Ok(None);
    }
    match oauth_tokens::pre_stage(headers, path, extensions).await {
        PreStage::Skipped => Ok(None),
        PreStage::Authenticated(context) => Ok(Some(*context)),
        PreStage::Rejected(failure) => Err(failure),
    }
}

pub struct BackendDispatchStep;

impl CredentialStep for BackendDispatchStep {
    const STAGE: CredentialStage = CredentialStage::BackendDispatch;
    type Rule = rule::BackendDispatchRule;
    type Input = CarriedStageInput;

    // B052's stage input hands the earlier stages' caller to the slot unchanged
    fn stage_input(
        _request: &Request<Body>,
        authenticated: Option<&AuthContext>,
        _body: Option<&Bytes>,
    ) -> Result<StageInput, StageFailure> {
        let input = carried_stage_input(authenticated)?;
        Ok(StageInput::Credential(CredentialInput::BackendDispatch(
            Box::new(input),
        )))
    }

    // B052's run body hands that caller on
    fn run_stage(input: &CarriedStageInput) -> Result<AuthContext, StageFailure> {
        Ok(input.context.clone())
    }
}
