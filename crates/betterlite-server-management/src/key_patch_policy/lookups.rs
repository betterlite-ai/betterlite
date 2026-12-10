use betterlite_auth::auth_org_lookup::error::OrgLookupError;
use betterlite_auth::auth_org_lookup::organization::{OrgId, OrgLookup, get_org_object};
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;

use crate::key_management::error::CaughtFailure;
use crate::key_regenerate::error::{exception, team_failure};

// get_team_object(check_db_only=True): a confirmed absence is None so the policy's own 400/500 can answer.
pub async fn look_up_team(
    teams: &TeamLookup,
    team_id: &str,
) -> Result<Option<LiteLLMTeamTableCachedObj>, CaughtFailure> {
    let request = TeamRequest {
        team_id,
        source: TeamSource::Writer,
        team_id_upsert: false,
    };
    match get_team_object(teams, request).await {
        Ok(team) => Ok(Some(team)),
        Err(TeamLookupError::TeamNotFound { .. }) => Ok(None),
        Err(error) => Err(team_failure(&error)),
    }
}

// get_org_object: a confirmed absence is None so the policy's own 400 can answer.
pub async fn look_up_org(
    orgs: &OrgLookup,
    organization_id: &str,
) -> Result<Option<OrganizationTable>, CaughtFailure> {
    let org_id = OrgId::Text(organization_id.to_owned());
    match get_org_object(orgs, org_id, false).await {
        Ok(organization) => Ok(organization),
        Err(OrgLookupError::NotFound { .. }) => Ok(None),
        Err(error) => Err(exception(error.to_string())),
    }
}
