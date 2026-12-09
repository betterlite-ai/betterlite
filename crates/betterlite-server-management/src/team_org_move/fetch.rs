use betterlite_auth::user_roles::UserRole;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::member_request_contracts::organization::OrganizationTableWithMembers;
use crate::organization_read::read::OrganizationReadStore;
use crate::team_org_move::auto_add::OrganizationMemberAdd;
// ast-grep-ignore: no-long-names - LiteLLM's function name, so the update route reads the same as its Python
use crate::team_org_move::auto_add::auto_add_team_members_to_organization;
use crate::team_org_move::error::TeamOrgMoveError;
use crate::team_org_move::validate::{TeamOrgMoveRouter, validate_team_org_change};

pub struct OrganizationFetch<'deps> {
    pub organizations: &'deps dyn OrganizationReadStore,
    pub members: &'deps dyn OrganizationMemberAdd,
}

// ast-grep-ignore: no-long-names - LiteLLM's function name, so the update route reads the same as its Python
pub async fn fetch_and_validate_organization(
    organization_id: &str,
    existing_team_row: &LiteLLMTeamTable,
    user_role: Option<UserRole>,
    router: Option<&TeamOrgMoveRouter<'_>>,
    fetch: &OrganizationFetch<'_>,
) -> Result<OrganizationTableWithMembers, TeamOrgMoveError> {
    // the router check runs before the organization read, so a proxy without models never queries the database
    let Some(active_router) = router else {
        return Err(TeamOrgMoveError::NoLlmRouter);
    };
    let found = fetch
        .organizations
        .find_organization(organization_id)
        .await?;
    let Some(organization) = found else {
        return Err(TeamOrgMoveError::OrganizationNotFound(
            organization_id.to_owned(),
        ));
    };
    let is_proxy_admin = user_role == Some(UserRole::ProxyAdmin);
    validate_team_org_change(
        existing_team_row,
        &organization,
        active_router,
        is_proxy_admin,
    )?;
    if is_proxy_admin {
        // ast-grep-ignore: no-long-names - LiteLLM's function name
        auto_add_team_members_to_organization(existing_team_row, &organization, fetch.members)
            .await;
    }
    Ok(organization)
}
