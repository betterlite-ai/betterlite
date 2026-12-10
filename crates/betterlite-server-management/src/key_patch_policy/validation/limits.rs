use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_base::team_access::caller::TeamCaller;

use super::super::deps::PatchDeps;
use super::super::errors::http_text;
use super::super::object_permission::validate_mcp_servers;
use crate::key_limit_policy::request::KeyLimitRequest;
use crate::key_management::error::CaughtFailure;
use crate::key_patch_fields::accessors::is_different_team;
use crate::key_regenerate::error::http_error;

// The team, access-group, project and org limit reads, then the team move and the MCP normalization.
pub(super) async fn check_limits(
    data: &mut UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
    team_caller: &TeamCaller,
    is_proxy_admin: bool,
) -> Result<(), CaughtFailure> {
    let team_obj = check_team(data, existing, deps, is_proxy_admin).await?;
    check_access_groups(data, deps, team_obj.as_ref(), team_caller)?;
    check_project_limits(data, existing, deps).await?;
    check_org(data, deps, is_proxy_admin).await?;
    check_team_move(data, existing, deps, team_obj.as_ref(), team_caller).await?;
    normalize_permission(data, team_obj.as_ref(), existing, deps, is_proxy_admin).await?;
    Ok(())
}

async fn check_team(
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
    is_proxy_admin: bool,
) -> Result<Option<LiteLLMTeamTableCachedObj>, CaughtFailure> {
    let request_team = data
        .base
        .base
        .team_id
        .as_ref()
        .and_then(Option::as_ref)
        .map(String::as_str);
    let Some(team_id) = request_team.or(existing.team_id.as_deref()) else {
        return Ok(None);
    };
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
        let limits = KeyLimitRequest::from(data);
        deps.checks.team_key_limits(team, &limits).await?;
    }
    Ok(found)
}

fn check_access_groups(
    data: &UpdateKeyRequest,
    deps: &PatchDeps<'_>,
    team: Option<&LiteLLMTeamTableCachedObj>,
    team_caller: &TeamCaller,
) -> Result<(), CaughtFailure> {
    let access_group_ids = data
        .base
        .key_fields
        .access_group_ids
        .as_ref()
        .and_then(Option::as_ref)
        .map(Vec::as_slice);
    deps.checks
        .access_groups(team_caller, team, access_group_ids)
}

async fn check_project_limits(
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
) -> Result<(), CaughtFailure> {
    let supplied = data.update.project_id.is_some();
    let project = if supplied {
        data.update
            .project_id
            .as_ref()
            .and_then(Option::as_ref)
            .map(String::as_str)
    } else {
        existing.project_id.as_deref()
    };
    // LiteLLM's models default is [] rather than None, so only an explicit null turns the gate off.
    let models_null = data.base.base.models.as_ref().is_some_and(Option::is_none);
    let budget_supplied = data
        .base
        .base
        .max_budget
        .as_ref()
        .and_then(Option::as_ref)
        .is_some();
    if let Some(project_id) = project
        && (!models_null || budget_supplied)
    {
        let limits = KeyLimitRequest::from(data);
        deps.checks.project_key_limits(project_id, &limits).await?;
    }
    Ok(())
}

async fn check_org(
    data: &UpdateKeyRequest,
    deps: &PatchDeps<'_>,
    is_proxy_admin: bool,
) -> Result<(), CaughtFailure> {
    check_org_assignment(data, deps, is_proxy_admin).await?;
    check_org_limits(data, deps).await
}

async fn check_org_assignment(
    data: &UpdateKeyRequest,
    deps: &PatchDeps<'_>,
    is_proxy_admin: bool,
) -> Result<(), CaughtFailure> {
    let request_org = data
        .update
        .organization_id
        .as_ref()
        .and_then(Option::as_ref)
        .map(String::as_str);
    let existing_org_id: Option<&str> = None;
    if let Some(organization_id) = request_org
        && Some(organization_id) != existing_org_id
        && !is_proxy_admin
    {
        deps.checks
            .org_assignment(deps.caller.user_id.as_deref(), organization_id)
            .await?;
    }
    Ok(())
}

async fn check_org_limits(
    data: &UpdateKeyRequest,
    deps: &PatchDeps<'_>,
) -> Result<(), CaughtFailure> {
    let request_org = data
        .update
        .organization_id
        .as_ref()
        .and_then(Option::as_ref)
        .map(String::as_str);
    let tpm_limit = data.base.base.tpm_limit.as_ref().and_then(Option::as_ref);
    let rpm_limit = data.base.base.rpm_limit.as_ref().and_then(Option::as_ref);
    let tpm_type = data
        .base
        .key_fields
        .tpm_limit_type
        .as_ref()
        .and_then(Option::as_ref);
    let rpm_type = data
        .base
        .key_fields
        .rpm_limit_type
        .as_ref()
        .and_then(Option::as_ref);
    let throughput_changed = request_org.is_some()
        || tpm_limit.is_some()
        || rpm_limit.is_some()
        || tpm_type.is_some()
        || rpm_type.is_some();
    let existing_org_id: Option<&str> = None;
    if let Some(organization_id) = request_org.or(existing_org_id)
        && throughput_changed
    {
        let Some(organization) = deps.checks.fresh_org(organization_id).await? else {
            return Err(http_text(
                400,
                format!("Organization not found for organization_id={organization_id}"),
            ));
        };
        let limits = KeyLimitRequest::from(data);
        deps.checks.org_key_limits(&organization, &limits).await?;
    }
    Ok(())
}

async fn check_team_move(
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
    team_obj: Option<&LiteLLMTeamTableCachedObj>,
    team_caller: &TeamCaller,
) -> Result<(), CaughtFailure> {
    let request_team = data
        .base
        .base
        .team_id
        .as_ref()
        .and_then(Option::as_ref)
        .map(String::as_str);
    if !is_different_team(request_team, existing.team_id.as_deref()) {
        return Ok(());
    }
    if !deps.llm_router_present {
        return Err(http_error(
            400,
            String::from(
                "LLM router not found. Please set it up by passing in a valid config.yaml or adding models via the UI.",
            ),
        ));
    }
    let Some(team) = team_obj else {
        return Err(http_error(
            500,
            String::from("Team object not found for team change validation"),
        ));
    };
    deps.checks
        .team_change(existing, &team.team, team_caller)
        .await
}

async fn normalize_permission(
    data: &mut UpdateKeyRequest,
    team_obj: Option<&LiteLLMTeamTableCachedObj>,
    existing: &LiteLLMVerificationToken,
    deps: &PatchDeps<'_>,
    is_proxy_admin: bool,
) -> Result<(), CaughtFailure> {
    if data.base.object_permission().is_none() {
        return Ok(());
    }
    let normalized = validate_mcp_servers(data, team_obj, existing, deps, is_proxy_admin).await?;
    if let Some(permission) = normalized {
        data.base.base.object_permission = Some(Some(permission));
    }
    Ok(())
}
