use crate::auth::auth_identity::AuthContext;

#[derive(Clone, Debug)]
pub struct JwtTeamAuthorizationRule;

#[derive(Clone, Debug)]
pub struct JwtTeamAuthorizationStageInput {
    pub context: AuthContext,
}
