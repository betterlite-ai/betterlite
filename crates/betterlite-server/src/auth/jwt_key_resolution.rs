use crate::auth::auth_identity::credential_stages::{CredentialStage, CredentialStep};

pub mod rule;
mod tests;

pub struct JwtKeyResolutionStep;

impl CredentialStep for JwtKeyResolutionStep {
    const STAGE: CredentialStage = CredentialStage::JwtKeyResolution;
    type Rule = rule::JwtKeyResolutionRule;
    type Input = rule::JwtKeyResolutionStageInput;
}
