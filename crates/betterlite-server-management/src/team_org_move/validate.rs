use std::collections::BTreeMap;

use betterlite_auth::auth_model_patterns::ALL_PROXY_MODELS;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::ProviderInference;
use betterlite_auth::auth_model_patterns::view::ModelAccessView;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::org::can_org_access_model;
use betterlite_config::sections::database_reencryption::DEFAULT_RECURSE_DEPTH;
use betterlite_db::budget_permission_rows::{LiteLLMBudgetTable, OrganizationMembership};
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use rust_decimal::Decimal;

use crate::member_request_contracts::organization::OrganizationTableWithMembers;
use crate::team_org_move::error::TeamOrgMoveError;

// the router facts can_org_access_model reads, as the update route supplies them
pub struct TeamOrgMoveRouter<'router> {
    pub view: &'router dyn ModelAccessView,
    pub global_model_aliases: &'router BTreeMap<String, String>,
    pub provider: &'router dyn ProviderInference,
}

// _member_user_ids: a Prisma JSON column keeps the string user_ids, and the empty string, duplicates and order stay
#[must_use]
pub fn member_user_ids(members: &[Member]) -> Vec<String> {
    members
        .iter()
        .filter_map(|member| member.base.user_id.clone())
        .collect()
}

// validate_team_org_change: an unchanged organization passes, then the org's model scope, budget, membership and rate ceilings
pub fn validate_team_org_change(
    team: &LiteLLMTeamTable,
    organization: &OrganizationTableWithMembers,
    router: &TeamOrgMoveRouter<'_>,
    is_proxy_admin: bool,
) -> Result<bool, TeamOrgMoveError> {
    if team.fields.base.organization_id == organization.table.organization_id {
        return Ok(true);
    }
    check_org_models(&team.fields.base.models, &organization.table, router)?;
    check_budget(
        team.fields.base.max_budget,
        organization.table.litellm_budget_table.as_ref(),
    )?;
    if !is_proxy_admin {
        check_org_membership(&team.fields.base.members_with_roles, &organization.members)?;
    }
    let budget = organization.table.litellm_budget_table.as_ref();
    check_tpm(
        team.fields.base.tpm_limit,
        budget.and_then(|table| table.tpm_limit),
    )?;
    check_rpm(
        team.fields.base.rpm_limit,
        budget.and_then(|table| table.rpm_limit),
    )?;
    Ok(true)
}

fn check_org_models(
    team_models: &[String],
    organization: &OrganizationTable,
    router: &TeamOrgMoveRouter<'_>,
) -> Result<(), TeamOrgMoveError> {
    if organization.models.is_empty()
        || organization
            .models
            .iter()
            .any(|model| model == ALL_PROXY_MODELS)
    {
        return Ok(());
    }
    if team_models.is_empty() {
        return Err(TeamOrgMoveError::AllProxyModelsDenied);
    }
    for model in team_models {
        check_one_model(model, organization, router)?;
    }
    Ok(())
}

fn check_one_model(
    model: &str,
    organization: &OrganizationTable,
    router: &TeamOrgMoveRouter<'_>,
) -> Result<(), TeamOrgMoveError> {
    let aliases = BTreeMap::new();
    let context = ModelAccessContext {
        view: Some(router.view),
        global_model_aliases: router.global_model_aliases,
        compaction: None,
        provider: router.provider,
        max_recurse_depth: DEFAULT_RECURSE_DEPTH,
    };
    let requested = RequestedModels::One(model.to_owned());
    can_org_access_model(&requested, Some(organization), &aliases, &context)?;
    Ok(())
}

fn check_budget(
    team_budget: Option<Decimal>,
    organization: Option<&LiteLLMBudgetTable>,
) -> Result<(), TeamOrgMoveError> {
    let Some(team_limit) = team_budget else {
        return Ok(());
    };
    let Some(organization_limit) = organization.and_then(|budget| budget.max_budget) else {
        return Ok(());
    };
    if team_limit > organization_limit {
        return Err(TeamOrgMoveError::MaxBudgetExceeded {
            team: team_limit,
            organization: organization_limit,
        });
    }
    Ok(())
}

fn check_org_membership(
    team_members: &[Member],
    organization_members: &[OrganizationMembership],
) -> Result<(), TeamOrgMoveError> {
    let missing: Vec<Option<String>> = team_members
        .iter()
        .map(|member| member.base.user_id.clone())
        .filter(|user_id| user_id.as_deref() != Some(LITELLM_PROXY_ADMIN_NAME))
        .filter(|user_id| {
            !user_id.as_deref().is_some_and(|id| {
                organization_members
                    .iter()
                    .any(|membership| membership.user_id == id)
            })
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(TeamOrgMoveError::MembersNotInOrganization(missing))
}

fn check_tpm(
    team_limit: Option<i64>,
    organization_limit: Option<i64>,
) -> Result<(), TeamOrgMoveError> {
    let Some(team_tpm) = team_limit.filter(|limit| *limit != 0) else {
        return Ok(());
    };
    let Some(organization_tpm) = organization_limit.filter(|limit| *limit != 0) else {
        return Ok(());
    };
    if team_tpm > organization_tpm {
        return Err(TeamOrgMoveError::TpmLimitExceeded {
            team: team_tpm,
            organization: organization_tpm,
        });
    }
    Ok(())
}

fn check_rpm(
    team_limit: Option<i64>,
    organization_limit: Option<i64>,
) -> Result<(), TeamOrgMoveError> {
    let Some(team_rpm) = team_limit.filter(|limit| *limit != 0) else {
        return Ok(());
    };
    let Some(organization_rpm) = organization_limit.filter(|limit| *limit != 0) else {
        return Ok(());
    };
    if team_rpm > organization_rpm {
        return Err(TeamOrgMoveError::RpmLimitExceeded {
            team: team_rpm,
            organization: organization_rpm,
        });
    }
    Ok(())
}
