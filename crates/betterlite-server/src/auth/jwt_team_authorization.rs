use crate::auth::auth_identity::credential_stages::{CredentialStage, CredentialStep};

pub mod rule;
mod tests;

pub struct JwtTeamAuthorizationStep;

impl CredentialStep for JwtTeamAuthorizationStep {
    const STAGE: CredentialStage = CredentialStage::JwtTeamAuthorization;
    type Rule = rule::JwtTeamAuthorizationRule;
    type Input = rule::JwtTeamAuthorizationStageInput;
}
