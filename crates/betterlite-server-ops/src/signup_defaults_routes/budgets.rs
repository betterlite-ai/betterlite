use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::{budget_reset::BudgetResetSettings, team_fields::Settings};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_management::proxy_request_contracts::user::NewUserRequestTeam;
use betterlite_server_management::team_fields::rows::GeneralSettingsMap;
use betterlite_server_management::team_request_contracts::update::UpdateTeamRequest;
use betterlite_server_management::team_update::{
    effects::TeamUpdateEffects,
    error::TeamUpdateError,
    execute::{TeamUpdateCaller, TeamUpdateSettings, update_team},
};
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use serde::Serialize;
use std::sync::Arc;

#[async_trait]
pub trait TeamBudgets: Send + Sync {
    async fn update(
        &self,
        team: &NewUserRequestTeam,
        caller: &Principal,
    ) -> Result<(), TeamUpdateError>;
}

pub struct MemberBudgets {
    pub effects: Arc<dyn TeamUpdateEffects>,
    pub general: GeneralSettingsMap,
    pub fields: Settings,
    pub reset: BudgetResetSettings,
    pub timezone: TimeZoneDatabase,
    pub now: fn() -> DateTime<Utc>,
}

#[derive(Serialize)]
struct BudgetRequest<'team> {
    team_id: &'team str,
    team_member_budget: Option<Amount>,
}

#[async_trait]
impl TeamBudgets for MemberBudgets {
    async fn update(
        &self,
        team: &NewUserRequestTeam,
        caller: &Principal,
    ) -> Result<(), TeamUpdateError> {
        let auth = caller
            .source_key
            .0
            .as_ref()
            .ok_or_else(|| TeamUpdateError::http(401, "caller identity is missing"))?;
        let body = BudgetRequest {
            team_id: &team.team_id,
            team_member_budget: team.max_budget_in_team,
        };
        let raw: JsonData = serde_json::from_slice(
            &serde_json::to_vec(&body)
                .map_err(|error| TeamUpdateError::plain(&error.to_string()))?,
        )
        .map_err(|error| TeamUpdateError::plain(&error.to_string()))?;
        let request = UpdateTeamRequest::from_value(&raw)?;
        let actor = TeamUpdateCaller {
            auth,
            principal: caller,
            litellm_changed_by: None,
        };
        let settings = TeamUpdateSettings {
            general: &self.general,
            team_fields: &self.fields,
            budget_reset: &self.reset,
            database_tz: &self.timezone,
            now: (self.now)(),
        };
        update_team(request, &actor, &settings, self.effects.as_ref()).await?;
        Ok(())
    }
}
