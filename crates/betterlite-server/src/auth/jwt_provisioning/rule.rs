use crate::auth::auth_identity::AuthContext;

#[derive(Clone, Debug)]
pub struct JwtProvisioningRule;

#[derive(Clone, Debug)]
pub struct JwtProvisioningStageInput {
    pub context: AuthContext,
}
