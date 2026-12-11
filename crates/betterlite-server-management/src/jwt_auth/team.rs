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

// authorize_jwt's team stage input: the validated claim identity and the team seed the RBAC block may have set.
pub struct TeamRequest {
    pub claims: TypedValue,
    pub identity: ObjectRequest,
    pub team: ResolvedTeam,
    pub token: SecretString,
    pub agent_id: Option<String>,
    pub managed: Option<ManagedAgentContext>,
    pub provisioning: Option<bool>,
}

// B877's authorize behind one typed seam, so the builder's team half is composed rather than rebuilt.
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

// The response the stage owes when no implementation is installed: a named server error, never a pass-through.
pub struct MissingTeamStage;

#[async_trait]
impl TeamStage for MissingTeamStage {
    async fn authorize(
        &self,
        _input: TeamRequest,
        _request: &RequestFacts,
    ) -> Result<BuilderResult, Box<AuthFailure>> {
        Err(betterlite_auth::auth_backend_dispatch::errors::missing(
            "the JWT auth path needs its team authorization stage but none was installed",
        ))
    }
}
