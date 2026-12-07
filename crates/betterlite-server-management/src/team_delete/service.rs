use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::prometheus::budget_gauges::gauge::GaugeField;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_prometheus::collector_factory::collector::Collector;
use futures_util::future::join_all;
use secrecy::ExposeSecret as _;
use serde::Serialize;

use super::archive::{DeletedTeam, deleted_records};
use super::audit::{TeamAuditEntry, TeamDeleteAudit, team_audit_value};
use super::cache::{JwtCacheKeys, TeamDeleteCache};
use super::error::{TeamDeleteError, TeamDeleteRejection};
use super::identity::{email_only_member_emails, member_user_ids};
use super::ports::{TeamDeleteTables, TeamModelDeletion};
use crate::bulk_team_removal::caller::RemovalCaller;
use crate::bulk_team_removal::removal::writes::key_tokens;
use crate::key_archive::clock::ArchiveClock;
use crate::team_membership_effects::metric::emit_team_members_metric;
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess};

pub struct TeamDelete<'deps, Gauge: Collector> {
    pub tables: &'deps dyn TeamDeleteTables,
    pub models: &'deps dyn TeamModelDeletion,
    pub access: &'deps TeamAccess,
    pub jwt: &'deps dyn JwtCacheKeys,
    pub audit: &'deps dyn TeamDeleteAudit,
    pub cache: &'deps dyn TeamDeleteCache,
    pub gauge: Option<&'deps GaugeField<Gauge>>,
    pub labels: LabelSource<'deps>,
    pub clock: &'deps dyn ArchiveClock,
}

#[derive(Debug, Clone, Serialize)]
pub struct TeamDeleteResult {
    pub deleted_teams: Vec<String>,
}

impl<Gauge: Collector + Send + Sync> TeamDelete<'_, Gauge> {
    pub async fn delete_teams(
        &self,
        team_ids: &[String],
        auth: &UserAPIKeyAuth,
        litellm_changed_by: Option<&str>,
    ) -> Result<TeamDeleteResult, TeamDeleteError> {
        let caller = RemovalCaller::from_auth(auth).map_err(TeamDeleteError::Caller)?;
        let teams = self.load_teams(team_ids, &caller).await?;
        self.persist_deleted_records(&teams, &caller, litellm_changed_by)
            .await?;
        self.schedule_team_audits(team_ids, &caller, litellm_changed_by)
            .await?;
        let keys = self.tables.team_keys(team_ids).await?;
        let jwt_cache_keys = self.jwt.cache_keys(&key_tokens(&keys)).await?;
        if !keys.is_empty() {
            let identity = caller.identity();
            self.tables
                .archive_keys(&keys, &identity, litellm_changed_by, self.clock)
                .await?;
        }
        self.tables.delete_team_keys(team_ids).await?;
        if !keys.is_empty() {
            self.audit.schedule_key_deleted(
                &keys,
                &caller.key_event_caller(),
                litellm_changed_by,
            )?;
        }
        self.cache.delete_key_objects(&key_tokens(&keys)).await;
        self.cache.evict_jwt_keys(&jwt_cache_keys).await;
        self.models.delete_team_models(team_ids).await?;
        for team_id in team_ids {
            self.tables.strip_user_reference(team_id).await?;
        }
        self.tables.delete_memberships(team_ids).await?;
        let member_ids = self.resolve_member_user_ids(&teams).await?;
        self.tables.delete_teams_and_resweep(team_ids).await?;
        let result = TeamDeleteResult {
            deleted_teams: team_ids.to_vec(),
        };
        self.invalidate_team_cache(&teams).await;
        self.invalidate_member_cache(&member_ids).await?;
        self.emit_and_sync(&teams).await?;
        Ok(result)
    }

    // LiteLLM catches every find_unique failure as a missing team, but model validation happens outside it
    async fn load_teams(
        &self,
        team_ids: &[String],
        caller: &RemovalCaller,
    ) -> Result<Vec<LiteLLMTeamTable>, TeamDeleteError> {
        let mut teams = Vec::with_capacity(team_ids.len());
        for team_id in team_ids {
            let team = match self.tables.find_team(team_id).await {
                Ok(Some(team)) => team,
                Ok(None) | Err(TeamQueryError::Database { .. }) => {
                    return Err(TeamDeleteRejection::TeamNotFound {
                        team_id: team_id.clone(),
                    }
                    .into());
                }
                Err(error) => return Err(TeamDeleteError::from(error)),
            };
            let allowed = self
                .access
                .allows(&caller.team_caller(), &team.fields.base, &TEAM_OR_ORG_ADMIN)
                .await?;
            if !allowed {
                return Err(TeamDeleteRejection::Forbidden.into());
            }
            teams.push(team);
        }
        Ok(teams)
    }

    async fn persist_deleted_records(
        &self,
        teams: &[LiteLLMTeamTable],
        caller: &RemovalCaller,
        litellm_changed_by: Option<&str>,
    ) -> Result<(), TeamDeleteError> {
        let deleted_at = self.clock.now();
        let deleted_by_api_key = caller
            .api_key
            .as_ref()
            .map(|api_key| api_key.expose_secret());
        let mut entries = Vec::with_capacity(teams.len());
        for team in teams {
            entries.push(DeletedTeam {
                team,
                deleted_at,
                deleted_by: caller.user_id.as_deref(),
                deleted_by_api_key,
                litellm_changed_by,
            });
        }
        let records = deleted_records(&entries)?;
        if records.is_empty() {
            return Ok(());
        }
        self.tables.archive_teams(&records).await
    }

    async fn schedule_team_audits(
        &self,
        team_ids: &[String],
        caller: &RemovalCaller,
        litellm_changed_by: Option<&str>,
    ) -> Result<(), TeamDeleteError> {
        if !self.audit.is_enabled() {
            return Ok(());
        }
        let identity = caller.identity();
        for team_id in team_ids {
            let Some(team) = self.tables.find_team_for_audit(team_id).await? else {
                continue;
            };
            let before_value = team_audit_value(&team)?;
            self.audit.schedule_team_deleted(&TeamAuditEntry {
                object_id: team_id,
                before_value: &before_value,
                litellm_changed_by,
                caller: &identity,
                litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME),
            });
        }
        Ok(())
    }

    async fn resolve_member_user_ids(
        &self,
        teams: &[LiteLLMTeamTable],
    ) -> Result<Vec<(String, Vec<String>)>, TeamDeleteError> {
        let mut resolved = Vec::with_capacity(teams.len());
        for team in teams {
            let emails = email_only_member_emails(team);
            let users = if emails.is_empty() {
                Vec::new()
            } else {
                let requested: Vec<String> = emails.into_iter().collect();
                self.tables.users_by_emails(&requested).await?
            };
            resolved.push((
                team.fields.base.team_id.clone(),
                member_user_ids(team, &users),
            ));
        }
        Ok(resolved)
    }

    // _invalidate_deleted_team_cache: every eviction runs, and no failure is left for the route to raise
    async fn invalidate_team_cache(&self, teams: &[LiteLLMTeamTable]) {
        let evictions = teams.iter().map(|team| {
            self.cache.delete_team_object(
                &team.fields.base.team_id,
                team.fields.base.team_alias.as_deref(),
            )
        });
        join_all(evictions).await;
    }

    // _invalidate_deleted_team_member_cache: the user ids are evicted first, then the spend state of each
    async fn invalidate_member_cache(
        &self,
        member_ids: &[(String, Vec<String>)],
    ) -> Result<(), TeamDeleteError> {
        for (team_id, user_ids) in member_ids {
            self.cache.evict_member_objects(user_ids).await;
            let spend = user_ids
                .iter()
                .map(|user_id| self.cache.invalidate_member_spend(user_id, team_id));
            for outcome in join_all(spend).await {
                outcome?;
            }
        }
        Ok(())
    }

    async fn emit_and_sync(&self, teams: &[LiteLLMTeamTable]) -> Result<(), TeamDeleteError> {
        for team in teams {
            emit_team_members_metric(
                self.gauge,
                self.labels,
                &team.fields.base.team_id,
                team.fields.base.team_alias.as_deref(),
                &[],
            );
            self.tables
                .sync_access_groups(&team.fields.base.team_id)
                .await?;
        }
        Ok(())
    }
}
