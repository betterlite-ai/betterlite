use betterlite_db::database_availability::policy::AllowRequestsOnOutage;
use betterlite_db::identity_rows::OptionalPayload;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use rust_decimal::Decimal;

use crate::auth_org_lookup::error::{OrgLookupError, as_auth_failure};
use crate::auth_org_lookup::organization::OrgLookup;
use crate::auth_policy_support::org::inherit_org_identity;
use crate::auth_prefetch::rows::CachedProject;
use crate::budget_admission_handoff::overlay::{
    KeyDefaultBudgetSource, apply_key_default_budget, key_default_budget_gate,
};
use crate::budget_primitives::carried::carry_team_and_user;
use crate::resolved_key::auth::UserAPIKeyAuth;
use crate::user_roles::UserRole;

use super::error::CentralChecksError;

// carry_team_and_user_budget_state, then _inherit_org_identity, in that order and before every other stamp
pub async fn carry_and_inherit(
    token: &mut UserAPIKeyAuth,
    team: Option<&LiteLLMTeamTableCachedObj>,
    user: Option<&LiteLLMUserTable>,
    org: &OrgLookup,
    outage: &AllowRequestsOnOutage,
) -> Result<(), CentralChecksError> {
    carry_team_and_user(token, team.map(|cached| &cached.team), user);
    inherit_org_identity(token, team.map(|cached| &cached.team), org, outage)
        .await
        .map_err(|error| org_failure(&error))
}

fn org_failure(error: &OrgLookupError) -> CentralChecksError {
    CentralChecksError::Failure(Box::new(as_auth_failure(error)))
}

// A PROXY_ADMIN token keeps its role even when the fetched row says something else: common_checks reads the row
pub fn replace_proxy_admin(token: &UserAPIKeyAuth, user: &mut Option<LiteLLMUserTable>) {
    if token.extra.user_role != Some(UserRole::ProxyAdmin) {
        return;
    }
    let spend = user.as_ref().map_or(Decimal::ZERO, |row| row.spend);
    let user_id = admin_user_id(token);
    *user = Some(admin_row(user_id, spend));
}

// user_api_key_auth_obj.user_id or litellm_proxy_admin_name: an empty id counts as absent, as Python's or does
fn admin_user_id(token: &UserAPIKeyAuth) -> String {
    token
        .view
        .token
        .user_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .map_or_else(|| LITELLM_PROXY_ADMIN_NAME.to_owned(), str::to_owned)
}

fn admin_row(user_id: String, spend: Decimal) -> LiteLLMUserTable {
    LiteLLMUserTable {
        user_id,
        user_alias: None,
        team_id: None,
        sso_user_id: None,
        organization_id: None,
        object_permission_id: None,
        password: None,
        password_reset_required: None,
        last_breach_check_at: None,
        teams: Vec::new(),
        user_role: Some(UserRole::ProxyAdmin.to_string()),
        max_budget: None,
        spend,
        user_email: None,
        models: Vec::new(),
        metadata: None,
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        budget_duration: None,
        budget_reset_at: None,
        allowed_cache_controls: Vec::new(),
        policies: Vec::new(),
        model_spend: OptionalPayload::default(),
        model_max_budget: OptionalPayload::default(),
        created_at: None,
        updated_at: None,
        organization_memberships: None,
        object_permission: None,
    }
}

// user_api_key_auth_obj.project_metadata/project_alias = project_object.metadata/project_alias
pub fn copy_project(token: &mut UserAPIKeyAuth, project: Option<&CachedProject>) {
    let Some(project) = project else {
        return;
    };
    token
        .view
        .project_metadata
        .clone_from(&project.project.metadata);
    token
        .view
        .project_alias
        .clone_from(&project.project.project_alias);
}

// _apply_key_end_user_default_budget_to_token, only where end_user_id, the key budget id and the database all exist
pub async fn overlay_budget(
    token: &mut UserAPIKeyAuth,
    end_user: Option<&LiteLLMEndUserTable>,
    end_user_id: Option<&str>,
    database: bool,
    source: &dyn KeyDefaultBudgetSource,
) -> Result<(), CentralChecksError> {
    if !end_user_id.is_some_and(|id| !id.is_empty()) || !database {
        return Ok(());
    }
    let Some(gate) = key_default_budget_gate(token) else {
        return Ok(());
    };
    apply_key_default_budget(
        token,
        end_user,
        &gate.budget_id,
        source,
        gate.keep_token_limits,
    )
    .await
    .map_err(|error| CentralChecksError::other(error.to_string()))
}
