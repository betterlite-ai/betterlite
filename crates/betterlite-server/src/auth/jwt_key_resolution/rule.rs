use crate::auth::auth_identity::AuthContext;

#[derive(Clone, Debug)]
pub struct JwtKeyResolutionRule;

#[derive(Clone, Debug)]
pub struct JwtKeyResolutionStageInput {
    pub context: AuthContext,
}
