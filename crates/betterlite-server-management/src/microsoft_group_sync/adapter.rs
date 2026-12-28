use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use crate::team_create::service::{
    TeamCreateCall, TeamCreatePorts, TeamCreateSettings, create_team,
};
use crate::team_request_contracts::create::NewTeamRequest;

use super::error::GraphSyncError;
use super::teams::SsoTeamService;

// create_litellm_team_from_sso_group calls new_team with the proxy admin key, so the creator is that key's principal
#[must_use]
pub fn group_team_principal(caller: &UserAPIKeyAuth) -> Principal {
    principal_from_key(
        caller,
        Projection {
            auth_method: AuthMethod::ApiKey,
            issuer: None,
            subject_fallback: None,
            scopes: &[],
            credential_ref: None,
            network: None,
        },
    )
}

// B804's team service under the caller SSOAuthenticationHandler.create_litellm_team_from_sso_group builds
pub struct TeamCreateSsoService<'ports, 'settings> {
    pub ports: &'ports TeamCreatePorts<'ports>,
    pub settings: &'settings TeamCreateSettings<'settings>,
}

#[async_trait]
impl SsoTeamService for TeamCreateSsoService<'_, '_> {
    // PostgresTeamCreate is the only backend and has_database always answers true, so no test can tell the two apart
    #[cfg_attr(test, mutants::skip)]
    fn has_database(&self) -> bool {
        self.ports.backend.has_database()
    }

    async fn team_exists(&self, team_id: &str) -> Result<bool, GraphSyncError> {
        self.ports
            .backend
            .team_exists(team_id)
            .await
            .map_err(GraphSyncError::from)
    }

    async fn create_team(
        &self,
        request: &NewTeamRequest,
        caller: &UserAPIKeyAuth,
    ) -> Result<(), GraphSyncError> {
        let principal = group_team_principal(caller);
        create_team(
            self.ports,
            self.settings,
            TeamCreateCall {
                request,
                caller,
                principal: &principal,
                litellm_changed_by: None,
            },
        )
        .await
        .map(drop)
        .map_err(GraphSyncError::from)
    }
}
