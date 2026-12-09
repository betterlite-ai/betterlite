use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::management_guards::duration::validate_budget_duration;
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess};
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;

use crate::bulk_team_removal::caller::RemovalCaller;
use crate::member_request_contracts::members::TeamMemberUpdateRequest;
use crate::team_fields::rows::GeneralSettingsMap;
use crate::team_info::response::{TeamBudgetPolicy, TeamInfoResponse};
use crate::team_info::source::TeamInfoStore;
use crate::team_info::{NoSpendCache, TeamInfoRequest, team_info};
use crate::team_member_delete::membership::MembershipAudit;
use crate::team_member_writes::error::MemberWriteError;
use crate::team_member_writes::ports::{
    MemberBudgetWrite, MemberUpdateInput, MemberUpdateOutcome, MemberUpdatePlan,
    MemberUpdateSession,
};
use crate::team_member_writes::response::TeamMemberUpdateResponse;
use crate::team_membership_effects::audit::TeamMembershipAudit;
use crate::team_org_move::eviction::MembershipCacheEviction;

// member_budget_patch's seven request fields: a patch is nonempty exactly when the body set one.
pub const MEMBER_BUDGET_REQUEST_FIELDS: [&str; 7] = [
    "max_budget_in_team",
    "tpm_limit",
    "rpm_limit",
    "budget_duration",
    "allowed_models",
    "temp_budget_increase",
    "temp_budget_expiry",
];

// team_member_update's collaborators; the role write and the budget patch share one session port.
pub struct TeamMemberUpdate<'deps> {
    pub session: Option<&'deps dyn MemberUpdateSession>,
    pub info: Option<&'deps dyn TeamInfoStore>,
    pub access: &'deps TeamAccess,
    pub general_settings: &'deps GeneralSettingsMap,
    pub budget_policy: &'deps dyn TeamBudgetPolicy,
    pub runtime: BudgetRuntime<'deps>,
    pub reset: &'deps BudgetResetSettings,
    pub database: &'deps TimeZoneDatabase,
    pub budget: &'deps dyn MemberBudgetWrite,
    pub invalidation: &'deps dyn MembershipCacheEviction,
    pub membership_audit: &'deps dyn MembershipAudit,
}

// Everything the post-commit effects read, named once so each step stays within clippy's argument cap.
struct Update<'call, 'input> {
    input: &'call MemberUpdateInput<'input>,
    team_id: &'call str,
    user_id: &'call str,
    info: &'call TeamInfoResponse,
    caller: &'call RemovalCaller,
}

impl TeamMemberUpdate<'_> {
    pub async fn update_member(
        &self,
        input: &MemberUpdateInput<'_>,
        auth: &UserAPIKeyAuth,
    ) -> Result<TeamMemberUpdateResponse, MemberWriteError> {
        let session = self.session.ok_or_else(missing_database)?;
        let team_id = input.team_id.ok_or_else(missing_team_id)?;
        let request = input.request;
        self.validate_request(request)?;
        let team = session
            .find_team(team_id)
            .await?
            .ok_or_else(|| missing_team(team_id))?;
        let caller = RemovalCaller::from_auth(auth)?;
        self.check_access(&team, &caller, team_id).await?;
        let info = self.read_team_info(team_id, auth).await?;
        let user_id = resolve_user_id(request, &info).ok_or_else(|| missing_user(request))?;
        let update = Update {
            input,
            team_id,
            user_id: &user_id,
            info: &info,
            caller: &caller,
        };
        let outcome = self.write(session, &update, auth).await?;
        self.finish(&update, &outcome).await?;
        Ok(TeamMemberUpdateResponse::echo(team_id, user_id, request))
    }

    fn validate_request(&self, request: &TeamMemberUpdateRequest) -> Result<(), MemberWriteError> {
        if request.base.user_id.is_none() && request.base.user_email.is_none() {
            return Err(MemberWriteError::Detail {
                status: 400_u16,
                message: String::from("Either user_id or user_email needs to be passed in"),
            });
        }
        let now = Utc::now();
        validate_budget_duration(
            request.budget_duration.as_deref(),
            StatusCode::BAD_REQUEST,
            self.reset,
            ResetClocks {
                reset_now: now,
                calendar_now: now,
                calendar_timezone: None,
            },
            self.database,
        )?;
        Ok(())
    }

    async fn check_access(
        &self,
        team: &LiteLLMTeamTable,
        caller: &RemovalCaller,
        team_id: &str,
    ) -> Result<(), MemberWriteError> {
        let team_caller = caller.team_caller();
        if self
            .access
            .allows(&team_caller, &team.fields.base, &TEAM_OR_ORG_ADMIN)
            .await?
        {
            return Ok(());
        }
        Err(MemberWriteError::Detail {
            status: 403_u16,
            message: format!(
                "Call not allowed. User not proxy admin OR team admin. route=/team/member_delete, team_id={team_id}"
            ),
        })
    }

    async fn read_team_info(
        &self,
        team_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<TeamInfoResponse, MemberWriteError> {
        let request = TeamInfoRequest {
            team_id: Some(team_id),
            key_limit: None,
            caller: auth,
            access: self.access,
            general_settings: self.general_settings,
            budget_policy: self.budget_policy,
            runtime: self.runtime,
        };
        Ok(team_info(request, self.info, None::<&NoSpendCache>).await?)
    }

    async fn write(
        &self,
        session: &dyn MemberUpdateSession,
        update: &Update<'_, '_>,
        auth: &UserAPIKeyAuth,
    ) -> Result<MemberUpdateOutcome, MemberWriteError> {
        let request = update.input.request;
        let existing_budget_id = identified_budget_id(update.info, update.user_id);
        let team_default_budget_id = self
            .budget_policy
            .default_budget_id(update.info.team_info.base.metadata.as_ref());
        let plan = MemberUpdatePlan {
            team_id: update.team_id,
            user_id: update.user_id,
            user_email: request.base.user_email.as_deref(),
            role: request.role.clone(),
            existing_budget_id: existing_budget_id.as_deref(),
            team_default_budget_id,
            provided: update.input.provided,
            actor: auth.user_id.as_deref().unwrap_or(""),
        };
        session.update(&plan, self.budget).await
    }

    async fn finish(
        &self,
        update: &Update<'_, '_>,
        outcome: &MemberUpdateOutcome,
    ) -> Result<(), MemberWriteError> {
        if has_budget_patch(update.input.provided) {
            self.invalidation
                .evict_membership(update.user_id, update.team_id)
                .await?;
        }
        let Some(change) = &outcome.role_change else {
            return Ok(());
        };
        self.membership_audit
            .schedule(&TeamMembershipAudit {
                team_id: update.team_id,
                team_alias: update.info.team_info.base.team_alias.as_deref(),
                before_members: &change.before_members,
                after_members: &change.after_members,
                caller: &update.caller.identity(),
                litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME),
            })
            .map_err(|source| MemberWriteError::Internal {
                message: source.to_string(),
            })
    }
}

fn missing_database() -> MemberWriteError {
    MemberWriteError::Detail {
        status: 500_u16,
        message: String::from("No db connected"),
    }
}

fn missing_team_id() -> MemberWriteError {
    MemberWriteError::Detail {
        status: 400_u16,
        message: String::from("No team id passed in"),
    }
}

fn missing_team(team_id: &str) -> MemberWriteError {
    MemberWriteError::Detail {
        status: 400_u16,
        message: format!("Team id={team_id} does not exist in db"),
    }
}

// LiteLLM answers 400 when neither the request nor the roster names the member to update.
fn missing_user(request: &TeamMemberUpdateRequest) -> MemberWriteError {
    MemberWriteError::Detail {
        status: 400_u16,
        message: format!("User id doesn't exist in team table. Data={request:?}"),
    }
}

// A nonnull requested user_id wins, including the empty string; otherwise the first exact email match.
fn resolve_user_id(request: &TeamMemberUpdateRequest, info: &TeamInfoResponse) -> Option<String> {
    if let Some(user_id) = &request.base.user_id {
        return Some(user_id.clone());
    }
    let email = request.base.user_email.as_deref()?;
    info.team_info
        .base
        .members_with_roles
        .iter()
        .find(|member| member.user_email.as_deref() == Some(email))
        .and_then(|member| member.user_id.clone())
}

// The first membership row for the user decides the existing budget id, even when it is null.
fn identified_budget_id(info: &TeamInfoResponse, user_id: &str) -> Option<String> {
    info.team_memberships
        .iter()
        .find(|membership| membership.user_id == user_id)
        .and_then(|membership| membership.budget_id.clone())
}

// member_budget_patch is nonempty exactly when the body carried one of its request fields.
fn has_budget_patch(provided: &BTreeMap<String, JsonData>) -> bool {
    provided
        .keys()
        .any(|name| MEMBER_BUDGET_REQUEST_FIELDS.contains(&name.as_str()))
}
