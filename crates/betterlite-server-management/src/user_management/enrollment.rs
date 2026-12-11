use async_trait::async_trait;
use betterlite_config::sections::default_user_teams::{
    DefaultTeam, DefaultTeamRecord, DefaultTeamRole,
};
use betterlite_server_base::key_fields::decode::decode_group;
use serde::Deserialize;

use super::error::CreateError;
use super::fields::{FieldError, Fields};
use super::{CreateEffects, CreateRun};
use crate::default_user_teams::enrollment::add_new_user_to_default_team;
use crate::member_request_contracts::members::OneOrMany;
use crate::proxy_request_contracts::user::{NewUserRequest, NewUserTeams, TeamUserRole};
use crate::user_fields::membership::{
    TeamAddCall, TeamAddError, TeamMemberAdder, add_user_to_organizations, add_user_to_team,
};
use crate::user_fields::projections::fetch_user_team_ids;

#[derive(Deserialize)]
pub struct Enrollment {
    pub team_id: Option<String>,
    pub organizations: Option<Vec<String>>,
    #[serde(skip)]
    pub teams: Option<Vec<DefaultTeam>>,
}

#[derive(Deserialize)]
struct GeneratedUser {
    user_id: Option<String>,
}

pub fn selection(
    request: &NewUserRequest,
    defaults: Option<&[DefaultTeam]>,
) -> Option<Vec<DefaultTeam>> {
    match &request.teams {
        None => defaults.map(<[DefaultTeam]>::to_vec),
        Some(NewUserTeams::Ids(ids)) => Some(ids.iter().cloned().map(DefaultTeam::Id).collect()),
        Some(NewUserTeams::Records(records)) => Some(
            records
                .iter()
                .map(|record| {
                    DefaultTeam::Record(DefaultTeamRecord {
                        team_id: record.team_id.clone(),
                        max_budget_in_team: record.max_budget_in_team.map(|amount| amount.0),
                        user_role: match record.user_role {
                            TeamUserRole::User => DefaultTeamRole::User,
                            TeamUserRole::Admin => DefaultTeamRole::Admin,
                        },
                    })
                })
                .collect(),
        ),
    }
}

pub async fn enroll<Effects>(
    run: &CreateRun<'_, Effects>,
    request: &NewUserRequest,
    plan: &Enrollment,
    response: &Fields,
) -> Result<Option<Vec<String>>, CreateError<Effects::Error>>
where
    Effects: CreateEffects,
{
    let generated: GeneratedUser = decode_group(response).map_err(FieldError::from)?;
    let selected = plan.team_id.is_some() || plan.teams.is_some();
    let attached = if selected {
        let user_id = generated
            .user_id
            .as_deref()
            .ok_or(CreateError::MissingUserId)?;
        match (&plan.team_id, &plan.teams) {
            (Some(team_id), _) => {
                let adder = EmailAdder {
                    inner: run.team_adder,
                    email: request.user_email.as_deref(),
                };
                add_user_to_team(&adder, user_id, team_id, run.auth).await?;
            }
            (None, Some(teams)) => {
                add_new_user_to_default_team(
                    run.team_adder,
                    user_id,
                    request.user_email.as_deref(),
                    run.auth,
                    teams,
                )
                .await;
            }
            (None, None) => {}
        }
        Some(fetch_user_team_ids(run.team_rows, user_id).await?)
    } else {
        None
    };
    if let (Some(organizations), Some(user_id)) = (&plan.organizations, &generated.user_id) {
        add_user_to_organizations(run.org_adder, user_id, organizations, run.auth).await;
    }
    Ok(attached)
}

struct EmailAdder<'call> {
    inner: &'call dyn TeamMemberAdder,
    email: Option<&'call str>,
}

#[async_trait]
impl TeamMemberAdder for EmailAdder<'_> {
    async fn add_member(&self, call: &TeamAddCall<'_>) -> Result<(), TeamAddError> {
        let mut request = call.request.clone();
        match &mut request.member {
            OneOrMany::One(member) => member.base.user_email = self.email.map(str::to_owned),
            OneOrMany::Many(members) => {
                for member in members {
                    member.base.user_email = self.email.map(str::to_owned);
                }
            }
        }
        self.inner
            .add_member(&TeamAddCall {
                request: &request,
                caller: call.caller,
            })
            .await
    }
}
