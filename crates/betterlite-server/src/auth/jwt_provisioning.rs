use crate::auth::auth_identity::credential_stages::{CredentialStage, CredentialStep};

pub mod rule;
mod tests;

pub struct JwtProvisioningStep;

impl CredentialStep for JwtProvisioningStep {
    const STAGE: CredentialStage = CredentialStage::JwtProvisioning;
    type Rule = rule::JwtProvisioningRule;
    type Input = rule::JwtProvisioningStageInput;
}
