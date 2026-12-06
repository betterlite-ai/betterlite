use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::prometheus::budget_gauges::gauge::GaugeField;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_prometheus::collector_factory::collector::Collector;
use serde::Serialize;

use super::audit::DeletedKeyAudit;
use super::deletion::{DeletionOutcome, MemberDeleteSession};
use super::error::{MemberDeleteError, MemberDeleteRejection};
use super::membership::MembershipAudit;
use super::request::MemberDeleteInput;
use crate::bulk_team_removal::caller::RemovalCaller;
use crate::bulk_team_removal::removal::writes::key_tokens;
use crate::team_membership_effects::audit::TeamMembershipAudit;
use crate::team_membership_effects::metric::emit_team_members_metric;
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess};

pub struct TeamMemberDelete<'deps, Gauge: Collector> {
    pub session: Option<&'deps dyn MemberDeleteSession>,
    pub access: &'deps TeamAccess,
    pub jwt: &'deps dyn JwtMappingSource,
    pub audit: Option<&'deps dyn DeletedKeyAudit>,
    pub membership_audit: Option<&'deps dyn MembershipAudit>,
    pub invalidation: &'deps AuthInvalidation,
    pub inflight: &'deps MembershipInflight<()>,
    pub gauge: Option<&'deps GaugeField<Gauge>>,
    pub labels: LabelSource<'deps>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TeamMemberDeleteResult {
    pub team: LiteLLMTeamTable,
    pub before_members: Vec<Member>,
    pub after_members: Vec<Member>,
}

impl<Gauge: Collector + Send + Sync> TeamMemberDelete<'_, Gauge> {
    pub async fn delete_member(
        &self,
        input: &MemberDeleteInput,
        auth: &UserAPIKeyAuth,
    ) -> Result<TeamMemberDeleteResult, MemberDeleteError> {
        let Some(session) = self.session else {
            return Err(MemberDeleteError::Rejection(
                MemberDeleteRejection::NoDatabase,
            ));
        };
        let team_id = team_id_and_identity(input).map_err(MemberDeleteError::Rejection)?;
        let (caller, mut team) = self.authorize(session, team_id, auth).await?;
        let outcome = session
            .delete_member(team_id, &input.address(), &caller.identity(), self.jwt)
            .await?;
        team.fields.base.members_with_roles = outcome.after_members.clone();
        self.apply_post_commit(team_id, &team, &outcome, &caller)
            .await?;
        self.schedule_membership_audit(&team, &outcome, &caller)?;
        Ok(TeamMemberDeleteResult {
            team,
            before_members: outcome.before_members,
            after_members: outcome.after_members,
        })
    }

    async fn authorize(
        &self,
        session: &dyn MemberDeleteSession,
        team_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<(RemovalCaller, LiteLLMTeamTable), MemberDeleteError> {
        let caller = RemovalCaller::from_auth(auth).map_err(MemberDeleteError::Caller)?;
        let Some(team) = session.find_team(team_id).await? else {
            return Err(MemberDeleteError::Rejection(
                MemberDeleteRejection::UnknownTeam(team_id.to_owned()),
            ));
        };
        let allowed = self
            .access
            .allows(&caller.team_caller(), &team.fields.base, &TEAM_OR_ORG_ADMIN)
            .await?;
        if !allowed {
            return Err(MemberDeleteError::Rejection(
                MemberDeleteRejection::Forbidden {
                    route: "/team/member_delete",
                    team_id: team_id.to_owned(),
                },
            ));
        }
        Ok((caller, team))
    }

    async fn apply_post_commit(
        &self,
        team_id: &str,
        team: &LiteLLMTeamTable,
        outcome: &DeletionOutcome,
        caller: &RemovalCaller,
    ) -> Result<(), MemberDeleteError> {
        self.schedule_key_audit(outcome, caller)?;
        self.invalidation
            .delete_cache_team_object(team_id, team.fields.base.team_alias.as_deref())
            .await;
        self.invalidation
            .delete_cache_key_objects(&key_tokens(&outcome.deleted_keys))
            .await;
        self.invalidation
            .transport
            .evict_and_broadcast(&outcome.jwt_mapping_cache_keys, self.invalidation)
            .await;
        self.invalidation
            .transport
            .evict_and_broadcast(&outcome.deleted_user_ids, self.invalidation)
            .await;
        for user_id in &outcome.deleted_user_ids {
            self.invalidation
                .invalidate_team_member_spend(self.inflight, user_id, team_id, None)
                .await?;
        }
        emit_team_members_metric(
            self.gauge,
            self.labels,
            &team.fields.base.team_id,
            team.fields.base.team_alias.as_deref(),
            &team.fields.base.members_with_roles,
        );
        Ok(())
    }

    fn schedule_key_audit(
        &self,
        outcome: &DeletionOutcome,
        caller: &RemovalCaller,
    ) -> Result<(), MemberDeleteError> {
        let Some(audit) = self.audit else {
            return Ok(());
        };
        if outcome.deleted_keys.is_empty() {
            return Ok(());
        }
        audit.schedule_deleted(&outcome.deleted_keys, &caller.key_event_caller())
    }

    fn schedule_membership_audit(
        &self,
        team: &LiteLLMTeamTable,
        outcome: &DeletionOutcome,
        caller: &RemovalCaller,
    ) -> Result<(), MemberDeleteError> {
        let Some(membership_audit) = self.membership_audit else {
            return Ok(());
        };
        let identity = caller.identity();
        membership_audit.schedule(&TeamMembershipAudit {
            team_id: &team.fields.base.team_id,
            team_alias: team.fields.base.team_alias.as_deref(),
            before_members: &outcome.before_members,
            after_members: &outcome.after_members,
            caller: &identity,
            litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME),
        })?;
        Ok(())
    }
}

fn team_id_and_identity(input: &MemberDeleteInput) -> Result<&str, MemberDeleteRejection> {
    let Some(team_id) = input.team_id.as_deref() else {
        return Err(MemberDeleteRejection::MissingTeamId);
    };
    if input.user_id.is_none() && input.user_email.is_none() {
        return Err(MemberDeleteRejection::MissingIdentity);
    }
    Ok(team_id)
}
