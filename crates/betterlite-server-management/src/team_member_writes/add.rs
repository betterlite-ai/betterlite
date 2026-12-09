use std::collections::BTreeSet;
use std::slice;

use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::prometheus::budget_gauges::gauge::GaugeField;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_prometheus::collector_factory::collector::Collector;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::management_guards::duration::validate_budget_duration;
use betterlite_server_base::team_access::access::TeamAccess;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;

use crate::bulk_team_removal::caller::RemovalCaller;
use crate::member_identity::identity::requested_members;
use crate::member_identity::populate::populate_member_identity;
use crate::member_identity::provisioning::{
    check_member_provisioning, existing_member_user_ids, pre_existing_user_ids,
};
use crate::member_identity::tables::MemberIdentityTables;
use crate::member_request_contracts::members::{OneOrMany, TeamMemberAddRequest};
use crate::team_member_delete::membership::MembershipAudit;
use crate::team_member_identity::duplicates::team_member_add_duplication_check; // ast-grep-ignore: no-long-names - LiteLLM's name, B807 defines it
use crate::team_member_identity::permissions::{
    AddPermissions,
    validate_team_member_add_permissions, // ast-grep-ignore: no-long-names - LiteLLM's name, B807 defines it
};
use crate::team_member_identity::validation::team_call_validation_checks;
use crate::team_member_resets::ports::ResetTeams;
use crate::team_member_writes::audit::CreatedUserAudit;
use crate::team_member_writes::error::MemberWriteError;
use crate::team_member_writes::ports::{
    MemberAddSession, MemberAdditionResult, TeamCacheEviction, UserCacheEviction,
};
use crate::team_member_writes::response::TeamAddMemberResponse;
use crate::team_membership_effects::audit::TeamMembershipAudit;
use crate::team_membership_effects::metric::emit_team_members_metric;
use crate::team_org_move::eviction::{
    MembershipCacheEviction,
    evict_created_membership_caches, // ast-grep-ignore: no-long-names - LiteLLM's name, B805 defines it
};

// team_member_add's collaborators, every read and side effect behind a port.
pub struct TeamMemberAdd<'deps, Gauge: Collector> {
    pub session: Option<&'deps dyn MemberAddSession>,
    pub identity: &'deps dyn MemberIdentityTables,
    pub lookup: &'deps dyn ResetTeams,
    pub access: &'deps TeamAccess,
    pub available_teams: Option<&'deps [String]>,
    pub created_audit: &'deps dyn CreatedUserAudit,
    pub membership_audit: &'deps dyn MembershipAudit,
    pub team_cache: &'deps dyn TeamCacheEviction,
    pub user_cache: &'deps dyn UserCacheEviction,
    pub membership_eviction: &'deps dyn MembershipCacheEviction,
    pub gauge: Option<&'deps GaugeField<Gauge>>,
    pub labels: LabelSource<'deps>,
    pub reset: &'deps BudgetResetSettings,
    pub database: &'deps TimeZoneDatabase,
}

// The populated request and the user ids the add must not audit as created.
struct PreparedAdd {
    request: TeamMemberAddRequest,
    pre_existing: BTreeSet<String>,
}

impl<Gauge: Collector + Send + Sync> TeamMemberAdd<'_, Gauge> {
    pub async fn add_members(
        &self,
        request: &TeamMemberAddRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<TeamAddMemberResponse, MemberWriteError> {
        self.validate(request)?;
        let mut team = self.lookup.team(&request.team_id).await?.team;
        // ast-grep-ignore: no-long-names - LiteLLM's name, B807 defines it
        team_member_add_duplication_check(&request.member, &team.fields.base.members_with_roles)?;
        let caller = RemovalCaller::from_auth(auth)?;
        self.check_permissions(request, &team, &caller).await?;
        let members_before = team.fields.base.members_with_roles.clone();
        let prepared = self.prepare(request, auth).await?;
        let addition = self.commit(&prepared.request, &mut team, auth).await?;
        self.evict(&request.team_id, &addition).await?;
        emit_team_members_metric(
            self.gauge,
            self.labels,
            &request.team_id,
            addition.team.fields.base.team_alias.as_deref(),
            &addition.team.fields.base.members_with_roles,
        );
        let caller_identity = caller.identity();
        self.audit(
            &members_before,
            &addition,
            &caller_identity,
            &prepared.pre_existing,
        )?;
        Ok(TeamAddMemberResponse {
            team: addition.team,
            updated_users: addition.updated_users,
            updated_team_memberships: addition.updated_team_memberships,
        })
    }

    // team_call_validation_checks, then validate_budget_duration, both before any database read
    fn validate(&self, request: &TeamMemberAddRequest) -> Result<(), MemberWriteError> {
        team_call_validation_checks(
            self.session.is_some(),
            Some(request.team_id.as_str()),
            Some(&request.member),
        )?;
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

    async fn check_permissions(
        &self,
        request: &TeamMemberAddRequest,
        team: &LiteLLMTeamTable,
        caller: &RemovalCaller,
    ) -> Result<(), MemberWriteError> {
        let team_caller = caller.team_caller();
        // ast-grep-ignore: no-long-names - LiteLLM's name, B807 defines it
        validate_team_member_add_permissions(
            self.access,
            &AddPermissions {
                team: &team.fields.base,
                request,
                caller: &team_caller,
                available_teams: self.available_teams,
            },
        )
        .await?;
        Ok(())
    }

    // _resolve_existing_member_user_ids, _validate_member_user_id_provisioning and the in-place population
    async fn prepare(
        &self,
        request: &TeamMemberAddRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<PreparedAdd, MemberWriteError> {
        let requested: Vec<Member> = requested_members(request).into_iter().cloned().collect();
        let caller_supplied = caller_supplied_user_ids(&requested);
        let existing = existing_member_user_ids(&requested, self.identity).await?;
        check_member_provisioning(&requested, &existing, auth)?;
        let populated_request = populate_request(request, self.identity).await?;
        let populated: Vec<Member> = requested_members(&populated_request)
            .into_iter()
            .cloned()
            .collect();
        let pre_existing = pre_existing_user_ids(&populated, &caller_supplied, &existing);
        Ok(PreparedAdd {
            request: populated_request,
            pre_existing,
        })
    }

    async fn commit(
        &self,
        request: &TeamMemberAddRequest,
        team: &mut LiteLLMTeamTable,
        auth: &UserAPIKeyAuth,
    ) -> Result<MemberAdditionResult, MemberWriteError> {
        let Some(session) = self.session else {
            return Err(MemberWriteError::Detail {
                status: 500_u16,
                message: String::from("No db connected"),
            });
        };
        session.add(request, team, auth).await
    }

    // delete_cache_team_object, then evict_and_broadcast over sorted user ids, then the membership caches
    async fn evict(
        &self,
        team_id: &str,
        addition: &MemberAdditionResult,
    ) -> Result<(), MemberWriteError> {
        self.team_cache
            .delete_team_object(team_id, addition.team.fields.base.team_alias.as_deref())
            .await;
        let mut user_ids: Vec<String> = addition
            .updated_users
            .iter()
            .map(|user| user.user_id.clone())
            .collect();
        user_ids.sort();
        self.user_cache.evict_users(&user_ids).await;
        let membership_ids: Vec<String> = addition
            .updated_team_memberships
            .iter()
            .map(|membership| membership.user_id.clone())
            .collect();
        // ast-grep-ignore: no-long-names - LiteLLM's name, B805 defines it
        evict_created_membership_caches(&membership_ids, team_id, self.membership_eviction)
            .await
            .map_err(MemberWriteError::from)
    }

    // _schedule_team_member_add_audit_logs: created users first, then the roster record
    fn audit(
        &self,
        members_before: &[Member],
        addition: &MemberAdditionResult,
        caller: &CallerIdentity,
        pre_existing: &BTreeSet<String>,
    ) -> Result<(), MemberWriteError> {
        for user in &addition.updated_users {
            if pre_existing.contains(&user.user_id) {
                continue;
            }
            self.created_audit
                .schedule(user, caller, Some(LITELLM_PROXY_ADMIN_NAME))?;
        }
        self.membership_audit
            .schedule(&TeamMembershipAudit {
                team_id: addition.team.fields.base.team_id.as_str(),
                team_alias: addition.team.fields.base.team_alias.as_deref(),
                before_members: members_before,
                after_members: &addition.team.fields.base.members_with_roles,
                caller,
                litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME),
            })
            .map_err(|source| MemberWriteError::Internal {
                message: source.to_string(),
            })
    }
}

// frozenset(member.user_id for member in requested_members if member.user_id is not None)
fn caller_supplied_user_ids(members: &[Member]) -> BTreeSet<String> {
    members
        .iter()
        .filter_map(|member| member.base.user_id.clone())
        .collect()
}

// _validate_and_populate_member_user_info mutates every member in place, before the locked add runs.
async fn populate_request(
    request: &TeamMemberAddRequest,
    identity: &dyn MemberIdentityTables,
) -> Result<TeamMemberAddRequest, MemberWriteError> {
    let mut populated = request.clone();
    let population = match &mut populated.member {
        OneOrMany::One(member) => slice::from_mut(member),
        OneOrMany::Many(members) => members.as_mut_slice(),
    };
    for member in population.iter_mut() {
        *member = populate_member_identity(member, identity).await?;
    }
    Ok(populated)
}
