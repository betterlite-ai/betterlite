use async_trait::async_trait;
use betterlite_auth::agent_policy::ManagedAgentContext;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::jwt_db_teams::ResolvedTeam;
use betterlite_auth::jwt_provisioning::objects::ObjectRequest;
use betterlite_auth::jwt_team_authorization::Authorization;
use betterlite_auth::jwt_team_authorization::selection::RequestFacts;
use secrecy::SecretString;

use super::result::BuilderResult;

pub struct TeamRequest {
    pub claims: TypedValue,
    pub identity: ObjectRequest,
    pub team: ResolvedTeam,
    pub token: SecretString,
    pub agent_id: Option<String>,
    pub managed: Option<ManagedAgentContext>,
    pub provisioning: Option<bool>,
}

#[async_trait]
pub trait TeamStage: Send + Sync {
    async fn authorize(
        &self,
        input: TeamRequest,
        request: &RequestFacts,
    ) -> Result<BuilderResult, Box<AuthFailure>>;
}

#[must_use]
pub fn builder_result(authorized: Authorization) -> BuilderResult {
    BuilderResult {
        is_proxy_admin: authorized.is_proxy_admin,
        team_id: authorized.team.team_id,
        team_object: authorized.team.team,
        user_id: authorized.objects.effective_user_id,
        user_email: authorized.user_email,
        user_object: authorized.objects.user,
        org_id: authorized.org_id,
        end_user_id: authorized.end_user_id,
        token: authorized.token,
        team_membership: authorized.team.membership,
        claims: authorized.claims,
        agent_id: authorized.agent_id,
        managed: authorized.managed,
    }
}
