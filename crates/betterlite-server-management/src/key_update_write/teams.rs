use super::error::UpdateError;
use crate::key_limit_policy::checks::check_team_key_limits;
use crate::key_limit_policy::reads::KeyLimitReads;
use crate::key_limit_policy::request::KeyLimitRequest;
use crate::key_reassignment::team_change::{TeamChangeDeps, validate_key_team_change};
use async_trait::async_trait;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::management_routes::key_routes::KeyManagementRoute;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::key_team::can_execute_key_route;

pub struct TeamChange<'request> {
    pub existing: &'request LiteLLMVerificationToken,
    pub destination: &'request LiteLLMTeamTableCachedObj,
    pub caller: TeamCaller,
}

#[async_trait]
pub trait TeamChecks: Send + Sync {
    async fn lookup(&self, team_id: &str)
    -> Result<Option<LiteLLMTeamTableCachedObj>, UpdateError>;
    async fn permission(
        &self,
        caller: &TeamCaller,
        existing: &LiteLLMVerificationToken,
    ) -> Result<(), UpdateError>;
    async fn limits(
        &self,
        team: &LiteLLMTeamTableCachedObj,
        request: &KeyLimitRequest,
    ) -> Result<(), UpdateError>;
    async fn change(&self, request: TeamChange<'_>) -> Result<(), UpdateError>;
}

pub struct TeamServices<'deps> {
    pub lookup: &'deps TeamLookup,
    pub reads: &'deps dyn KeyLimitReads,
    pub change: TeamChangeDeps<'deps>,
}

#[async_trait]
impl TeamChecks for TeamServices<'_> {
    async fn lookup(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, UpdateError> {
        let request = TeamRequest {
            team_id,
            source: TeamSource::Writer,
            team_id_upsert: false,
        };
        Ok(Some(get_team_object(self.lookup, request).await?))
    }
    async fn permission(
        &self,
        caller: &TeamCaller,
        existing: &LiteLLMVerificationToken,
    ) -> Result<(), UpdateError> {
        can_execute_key_route(
            caller,
            KeyManagementRoute::KeyUpdate,
            existing.team_id.as_deref(),
            self.lookup,
        )
        .await?;
        Ok(())
    }
    async fn limits(
        &self,
        team: &LiteLLMTeamTableCachedObj,
        request: &KeyLimitRequest,
    ) -> Result<(), UpdateError> {
        check_team_key_limits(team, request, self.reads).await?;
        Ok(())
    }
    async fn change(&self, request: TeamChange<'_>) -> Result<(), UpdateError> {
        validate_key_team_change(
            request.existing,
            &request.destination.team,
            &request.caller,
            &self.change,
        )
        .await?;
        Ok(())
    }
}
