use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_base::team_access::caller::TeamCaller;

use super::super::deps::PatchDeps;
use super::super::errors::{http_error, http_text};
use super::super::object_permission::validate_mcp_servers;
use crate::key_limit_policy::request::KeyLimitRequest;
use crate::key_management::error::CaughtFailure;
use crate::key_patch_fields::accessors::is_different_team;

// The team, access-group, project and org limit reads, then the team move and the MCP normalization.
pub(super) async fn check_limits(
    data: &mut UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
    team_caller: &TeamCaller,
    is_proxy_admin: bool,
) -> Result<(), CaughtFailure> {
    let request_team = data.base.base.team_id.as_ref().and_then(Option::as_ref);
    let request_project = data.update.project_id.as_ref().and_then(Option::as_ref);
    let project_supplied = data.update.project_id.is_some();
    let request_max_budget = data
        .base
        .base
        .max_budget
        .as_ref()
        .and_then(Option::as_ref)
        .map(|amount| amount.0);

    let mut team_obj: Option<LiteLLMTeamTableCachedObj> = None;
    if let Some(team_id) = request_team.or(existing.team_id.as_deref()) {
        let found = deps.checks.fresh_team(team_id).await?;
        if found.is_none()
            && let Some(requested_team) = request_team
            && !is_proxy_admin
        {
            return Err(http_text(
                400,
                format!(
                    "Team not found for team_id={requested_team}. Non-admin users cannot set keys to non-existent teams."
                ),
            ));
        }
        if let Some(team) = found.as_ref() {
            let limits = KeyLimitRequest::from(&*data);
            deps.checks.team_key_limits(team, &limits).await?;
        }
        team_obj = found;
    }

    let access_group_ids = data
        .base
        .key_fields
        .access_group_ids
        .as_ref()
        .and_then(Option::as_ref)
        .map(Vec::as_slice);
    deps.checks
        .access_groups(team_caller, team_obj.as_ref(), access_group_ids)?;

    let project_to_check = if project_supplied {
        request_project
    } else {
        existing.project_id.as_deref()
    };
    let models_supplied = data
        .base
        .base
        .models
        .as_ref()
        .and_then(Option::as_ref)
        .is_some();
    if let Some(project_id) = project_to_check
        && (models_supplied || request_max_budget.is_some())
    {
        let limits = KeyLimitRequest::from(&*data);
        deps.checks.project_key_limits(project_id, &limits).await?;
    }

    let request_org = data
        .update
        .organization_id
        .as_ref()
        .and_then(Option::as_ref);
    let existing_org_id: Option<&str> = None;
    if let Some(organization_id) = request_org
        && Some(organization_id) != existing_org_id
        && !is_proxy_admin
    {
        deps.checks
            .org_assignment(deps.caller.user_id.as_deref(), organization_id)
            .await?;
    }
    let throughput_changed = request_org.is_some()
        || data
            .base
            .base
            .tpm_limit
            .as_ref()
            .and_then(Option::as_ref)
            .is_some()
        || data
            .base
            .base
            .rpm_limit
            .as_ref()
            .and_then(Option::as_ref)
            .is_some()
        || data
            .base
            .key_fields
            .tpm_limit_type
            .as_ref()
            .and_then(Option::as_ref)
            .is_some()
        || data
            .base
            .key_fields
            .rpm_limit_type
            .as_ref()
            .and_then(Option::as_ref)
            .is_some();
    if let Some(organization_id) = request_org.or(existing_org_id)
        && throughput_changed
    {
        let Some(organization) = deps.checks.fresh_org(organization_id).await? else {
            return Err(http_text(
                400,
                format!("Organization not found for organization_id={organization_id}"),
            ));
        };
        let limits = KeyLimitRequest::from(&*data);
        deps.checks.org_key_limits(&organization, &limits).await?;
    }

    if is_different_team(request_team, existing.team_id.as_deref()) {
        if !deps.llm_router_present {
            return Err(http_error(
                400,
                String::from(
                    "LLM router not found. Please set it up by passing in a valid config.yaml or adding models via the UI.",
                ),
            ));
        }
        let Some(team) = team_obj.as_ref() else {
            return Err(http_error(
                500,
                String::from("Team object not found for team change validation"),
            ));
        };
        deps.checks
            .team_change(existing, &team.team, team_caller)
            .await?;
    }

    if data.base.object_permission().is_some() {
        let normalized =
            validate_mcp_servers(data, team_obj.as_ref(), existing, deps, is_proxy_admin).await?;
        if let Some(permission) = normalized {
            data.base.base.object_permission = Some(Some(permission));
        }
    }
    Ok(())
}
