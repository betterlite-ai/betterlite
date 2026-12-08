use axum::body::{Body, Bytes};
use axum::http::Request;
use secrecy::{ExposeSecret as _, SecretString};
use subtle::ConstantTimeEq as _;

use crate::auth::auth_identity::credential_stages::{
    CredentialInput, CredentialStage, CredentialStep,
};
use crate::auth::auth_identity::{
    AuthContext, CarriedStageInput, StageFailure, StageInput, carried_stage_input,
};

pub mod rule;
mod tests;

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

pub struct CachedSessionsStep;

impl CredentialStep for CachedSessionsStep {
    const STAGE: CredentialStage = CredentialStage::CachedSessions;
    type Rule = rule::CachedSessionsRule;
    type Input = CarriedStageInput;

    // B052's stage input hands the earlier stages' caller to the slot unchanged
    fn stage_input(
        _request: &Request<Body>,
        authenticated: Option<&AuthContext>,
        _body: Option<&Bytes>,
    ) -> Result<StageInput, StageFailure> {
        let input = carried_stage_input(authenticated)?;
        Ok(StageInput::Credential(CredentialInput::CachedSessions(
            Box::new(input),
        )))
    }

    // B052's run body hands that caller on
    fn run_stage(input: &CarriedStageInput) -> Result<AuthContext, StageFailure> {
        Ok(input.context.clone())
    }
}
