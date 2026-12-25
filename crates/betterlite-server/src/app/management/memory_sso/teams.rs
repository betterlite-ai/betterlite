use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_management::microsoft_group_sync::adapter::group_team_principal;
use betterlite_server_management::microsoft_group_sync::error::GraphSyncError;
use betterlite_server_management::microsoft_group_sync::teams::SsoTeamService;
use betterlite_server_management::team_create::postgres::team_exists;
use betterlite_server_management::team_request_contracts::create::NewTeamRequest;

use crate::routes::team_create::call_service;
use crate::routes::team_create::engine::Engine;

// create_litellm_team_from_sso_group runs new_team itself, so a group's team goes through /team/new's engine
pub(super) struct GroupTeams {
    pub(super) engine: Arc<Engine>,
}

#[async_trait]
impl SsoTeamService for GroupTeams {
    fn has_database(&self) -> bool {
        self.engine.stores.is_some()
    }

    async fn team_exists(&self, team_id: &str) -> Result<bool, GraphSyncError> {
        let Some(stores) = &self.engine.stores else {
            return Ok(false);
        };
        team_exists(&stores.writer, team_id)
            .await
            .map_err(GraphSyncError::from)
    }

    async fn create_team(
        &self,
        request: &NewTeamRequest,
        caller: &UserAPIKeyAuth,
    ) -> Result<(), GraphSyncError> {
        let principal = group_team_principal(caller);
        call_service(&self.engine, request, caller, &principal, None)
            .await
            .map(drop)
            .map_err(GraphSyncError::from)
    }
}
