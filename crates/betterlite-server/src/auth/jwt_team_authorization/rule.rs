use crate::auth::auth_identity::AuthContext;
use crate::state::jwt_team_authorization::Services;
use betterlite_auth::jwt_claims::settings::JwtAuthSettings;
use betterlite_auth::jwt_team_authorization::selection::RequestFacts;
use betterlite_auth::jwt_team_authorization::{Authorization, AuthorizationInput};
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_team_authorization::Settings as Policy;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct JwtTeamAuthorizationRule;

// B053 supplies verified claims and the identity/admin stage's decisions, never unverified request data.
#[derive(Clone, Debug)]
pub struct VerifiedIdentity {
    pub input: AuthorizationInput,
    pub claim_settings: JwtAuthSettings,
    pub trusted_issuers: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Work {
    pub identity: VerifiedIdentity,
    pub services: Arc<Services>,
    pub settings: Settings,
    pub policy: Policy,
    pub request: RequestFacts,
    pub max_recurse_depth: i64,
}

#[derive(Clone, Debug)]
pub struct JwtTeamAuthorizationStageInput {
    pub context: AuthContext,
    pub work: Option<Work>,
    pub authorization: Option<Authorization>,
}
