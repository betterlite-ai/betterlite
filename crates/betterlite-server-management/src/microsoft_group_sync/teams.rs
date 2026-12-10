use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::sso_types::records::MicrosoftServicePrincipalTeam;
use betterlite_db::budget_permission_rows::JsonData;

use crate::team_request_contracts::create::NewTeamRequest;

use super::SSO_HANDLER_KEY_ALIAS;
use super::defaults::{TeamDefaults, base_team_request, cast_default_team_params};
use super::error::GraphSyncError;

// new_team as the SSO path reaches it: B804's service behind a port, so a test can watch what it writes
#[async_trait]
pub trait SsoTeamService: Send + Sync {
    fn has_database(&self) -> bool;

    async fn team_exists(&self, team_id: &str) -> Result<bool, GraphSyncError>;

    async fn create_team(
        &self,
        request: &NewTeamRequest,
        caller: &UserAPIKeyAuth,
    ) -> Result<(), GraphSyncError>;
}

// ast-grep-ignore: no-long-names - LiteLLM names this method
pub async fn create_litellm_teams_from_service_principal_team_ids(
    service_principal_teams: &[MicrosoftServicePrincipalTeam],
    service: &dyn SsoTeamService,
    defaults: Option<TeamDefaults<'_>>,
) -> Result<(), GraphSyncError> {
    tracing::debug!(
        count = service_principal_teams.len(),
        "Creating Litellm Teams from Service Principal Teams"
    );
    for team in service_principal_teams {
        let Some(team_id) = team.principal_id.as_deref().filter(|id| !id.is_empty()) else {
            tracing::debug!(
                team_name = ?team.principal_display_name,
                "Skipping team creation because the service principal team has no principalId"
            );
            continue;
        };
        create_litellm_team_from_sso_group(
            team_id,
            team.principal_display_name.as_deref(),
            defaults,
            service,
        )
        .await?;
    }
    Ok(())
}

// ast-grep-ignore: no-long-names - LiteLLM names this method
pub async fn create_litellm_team_from_sso_group(
    team_id: &str,
    team_name: Option<&str>,
    defaults: Option<TeamDefaults<'_>>,
    service: &dyn SsoTeamService,
) -> Result<(), GraphSyncError> {
    if !service.has_database() {
        return Err(GraphSyncError::NoDatabase);
    }
    match create_team_inside_catch(team_id, team_name, defaults, service).await {
        Ok(()) => Ok(()),
        Err(error) => {
            tracing::error!("Error creating Litellm Team: {error}");
            Ok(())
        }
    }
}

async fn create_team_inside_catch(
    team_id: &str,
    team_name: Option<&str>,
    defaults: Option<TeamDefaults<'_>>,
    service: &dyn SsoTeamService,
) -> Result<(), GraphSyncError> {
    if service.team_exists(team_id).await? {
        tracing::debug!(team_id, team_name = ?team_name, "Team already exists");
        return Ok(());
    }
    let request = match defaults {
        Some(defaults) => cast_default_team_params(team_id, team_name, defaults)?,
        None => base_team_request(team_id, team_name)?,
    };
    let caller = sso_handler_caller()?;
    service.create_team(&request, &caller).await
}

// UserAPIKeyAuth(token="", key_alias=f"litellm.{MicrosoftSSOHandler.__name__}") with no other field
fn sso_handler_caller() -> Result<UserAPIKeyAuth, GraphSyncError> {
    let mut fields = BTreeMap::new();
    fields.insert("token".to_owned(), JsonData::String(String::new()));
    fields.insert(
        "key_alias".to_owned(),
        JsonData::String(SSO_HANDLER_KEY_ALIAS.to_owned()),
    );
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).map_err(GraphSyncError::from)
}
