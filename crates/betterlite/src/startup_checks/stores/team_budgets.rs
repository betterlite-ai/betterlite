use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cached_sessions::master::is_valid;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::InvalidationClock;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamRepository};
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::team_access::access::{TeamAccess, TeamRole};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::access_group_sync::team::sync_team_access_groups;
use betterlite_server_management::team_member_budgets::input::TEAM_MEMBER_BUDGET_ID;
use betterlite_server_management::team_member_budgets::ports::BudgetIdGenerator;
use betterlite_server_management::team_member_budgets::pure::{
    create_duration, generated_budget_id,
};
use betterlite_server_management::team_org_move::eviction::{
    MembershipCacheEviction,
    // ast-grep-ignore: no-long-names
    evict_created_membership_caches,
};
use betterlite_server_management::team_org_move::validate::member_user_ids;
use betterlite_server_management::team_update::error::TeamUpdateError;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::SecretString;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::startup_checks::stores::deadline::{
    deadline_budget, statement_timeout_millis, within_deadline,
};
use crate::startup_checks::stores::team_budget_rows::{BudgetChange, BudgetRows};
use crate::startup_checks::team_budgets::TeamMemberBudgetUpdater;

#[derive(Debug, thiserror::Error)]
#[error("{}", .0.message())]
pub(super) struct TeamUpdateFailure(TeamUpdateError);

struct TeamMembershipEviction<'deps> {
    invalidation: &'deps AuthInvalidation,
    inflight: &'deps MembershipInflight<MembershipLoad>,
}

#[async_trait]
impl MembershipCacheEviction for TeamMembershipEviction<'_> {
    async fn evict_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), InvalidationError> {
        self.invalidation
            .invalidate_team_member_spend(self.inflight, user_id, team_id, None)
            .await
    }
}

pub struct DatabaseTeamBudgets {
    pub database: DatabaseHandle,
    pub reset: BudgetResetSettings,
    pub zones: TimeZoneDatabase,
    pub clock: Arc<dyn InvalidationClock>,
    pub ids: Arc<dyn BudgetIdGenerator>,
    pub access: Arc<TeamAccess>,
    pub caller: TeamCaller,
    pub expected_admin_token: SecretString,
    pub invalidation: Arc<AuthInvalidation>,
    pub inflight: Arc<MembershipInflight<MembershipLoad>>,
    pub deadline_seconds: f64,
}

fn existing_budget_id(metadata: Option<&BTreeMap<String, JsonData>>) -> Option<&str> {
    let stored = metadata?;
    match stored.get(TEAM_MEMBER_BUDGET_ID) {
        Some(JsonData::String(budget_id)) => Some(budget_id.as_str()),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        )
        | None => None,
    }
}

impl DatabaseTeamBudgets {
    async fn load_authorized_team(&self, team_id: &str) -> Result<LiteLLMTeamTable, PortError> {
        let store = self.database.store.as_ref();
        let database = TeamDatabase {
            db: store,
            writer_db: store,
        };
        let deadline_seconds = self.deadline_seconds;
        let loaded = within_deadline("team budget find team", deadline_seconds, async move {
            TeamRepository {
                database,
                use_writer: true,
            }
            .find_by_id(team_id)
            .await
            .map_err(PortError::from_error)
        })
        .await
        .map_err(PortError::from_error)?;
        let Some(team) = loaded? else {
            if self.caller.user_role != Some(UserRole::ProxyAdmin) {
                return Err(PortError::from_error(TeamAccessError::Denied));
            }
            return Err(PortError::new(&format!(
                "Team not found, passed team_id={team_id}"
            )));
        };
        let role = within_deadline(
            "team budget authorization",
            deadline_seconds,
            self.access.strongest_role(&self.caller, &team.fields.base),
        )
        .await
        .map_err(PortError::from_error)?
        .map_err(PortError::from_error)?;
        match role {
            Some(TeamRole::ProxyAdmin | TeamRole::OrgAdmin) => Ok(team),
            Some(TeamRole::TeamAdmin) | None => Err(PortError::from_error(TeamAccessError::Denied)),
        }
    }

    fn rows(&self) -> BudgetRows<'_> {
        let actor = match self.caller.user_id.as_deref() {
            Some(user_id) if !user_id.is_empty() => user_id,
            Some(_) | None => LITELLM_PROXY_ADMIN_NAME,
        };
        BudgetRows {
            database: &self.database,
            reset: &self.reset,
            zones: &self.zones,
            now: self.clock.now(),
            actor,
            deadline_seconds: self.deadline_seconds,
        }
    }

    async fn sync_memberships(
        &self,
        team_id: &str,
        roster: &[Member],
        budget_id: &str,
    ) -> Result<(), PortError> {
        if roster.is_empty() {
            return Ok(());
        }
        let deadline_seconds = self.deadline_seconds;
        let user_ids = member_user_ids(roster);
        let members = user_ids.clone();
        let backfill = within_deadline(
            "team budget backfill memberships",
            deadline_seconds,
            async {
                let mut client = self.database.store.session().await.map_err(PortError::from_error)?;
                let transaction = client.transaction().await.map_err(PortError::from_error)?;
                let timeout_ms = statement_timeout_millis(
                    deadline_budget(
                        "team budget backfill memberships",
                        deadline_seconds,
                    )
                    .map_err(PortError::from_error)?,
                );
                let limits = format!(
                    "SET LOCAL statement_timeout = {timeout_ms}; SET LOCAL lock_timeout = {timeout_ms}"
                );
                transaction.batch_execute(&limits).await.map_err(PortError::from_error)?;
                transaction
                    .execute(
                        "INSERT INTO \"LiteLLM_TeamMembership\" (\"user_id\", \"team_id\", \"budget_id\") \
                         SELECT member.user_id, $1, $3 FROM unnest($2::TEXT[]) AS member(user_id) \
                         ON CONFLICT (\"user_id\", \"team_id\") DO NOTHING",
                        &[&team_id, &members, &budget_id],
                    )
                    .await
                    .map_err(PortError::from_error)?;
                transaction
                    .execute(
                        "UPDATE \"LiteLLM_TeamMembership\" SET \"budget_id\" = $2 WHERE \"team_id\" = $1 AND \"budget_id\" IS NULL",
                        &[&team_id, &budget_id],
                    )
                    .await
                    .map_err(PortError::from_error)?;
                transaction.commit().await.map_err(PortError::from_error)
            },
        )
        .await
        .map_err(PortError::from_error)?;
        backfill.map_err(|error| {
            PortError::from_error(TeamUpdateFailure(TeamUpdateError::plain(&error.message)))
        })?;
        if user_ids.is_empty() {
            return Ok(());
        }
        let eviction = TeamMembershipEviction {
            invalidation: self.invalidation.as_ref(),
            inflight: self.inflight.as_ref(),
        };
        within_deadline(
            "team budget evict memberships",
            deadline_seconds,
            // ast-grep-ignore: no-long-names
            evict_created_membership_caches(&user_ids, team_id, &eviction),
        )
        .await
        .map_err(PortError::from_error)?
        .map_err(PortError::from_error)
    }

    async fn publish_budget(
        &self,
        team_id: &str,
        metadata: BTreeMap<String, JsonData>,
    ) -> Result<(), PortError> {
        let now = self.clock.now();
        let deadline_seconds = self.deadline_seconds;
        let metadata_text =
            serde_json::to_string(&JsonData::Object(metadata)).map_err(PortError::from_error)?;
        let updated_team_id = within_deadline(
            "team budget metadata write",
            deadline_seconds,
            async {
                let mut client = self.database.store.session().await.map_err(PortError::from_error)?;
                let transaction = client.transaction().await.map_err(PortError::from_error)?;
                let timeout_ms = statement_timeout_millis(
                    deadline_budget("team budget metadata write", deadline_seconds)
                        .map_err(PortError::from_error)?,
                );
                let limits = format!(
                    "SET LOCAL statement_timeout = {timeout_ms}; SET LOCAL lock_timeout = {timeout_ms}"
                );
                transaction.batch_execute(&limits).await.map_err(PortError::from_error)?;
                let row = transaction
                    .query_opt(
                        "UPDATE \"LiteLLM_TeamTable\" SET \"metadata\" = $2::text::jsonb, \"updated_at\" = $3 WHERE \"team_id\" = $1 RETURNING \"team_id\"",
                        &[&team_id, &metadata_text, &now.naive_utc()],
                    )
                    .await
                    .map_err(PortError::from_error)?;
                let Some(row) = row else {
                    return Ok(None);
                };
                let updated: String = row.try_get(0).map_err(PortError::from_error)?;
                transaction.commit().await.map_err(PortError::from_error)?;
                Ok(Some(updated))
            },
        )
        .await
        .map_err(PortError::from_error)??;
        let Some(updated_team_id) = updated_team_id.filter(|updated| updated == team_id) else {
            return Err(PortError::new("Team doesn't exist. Got=None"));
        };
        let repository = TeamRepository {
            database: TeamDatabase {
                db: self.database.store.as_ref(),
                writer_db: self.database.store.as_ref(),
            },
            use_writer: true,
        };
        let team = within_deadline(
            "team budget metadata reread",
            deadline_seconds,
            repository.find_by_id(&updated_team_id),
        )
        .await
        .map_err(PortError::from_error)??
        .ok_or_else(|| PortError::new("Team doesn't exist. Got=None"))?;
        let synced = within_deadline(
            "team budget access group sync",
            deadline_seconds,
            sync_team_access_groups(
                self.database.store.as_ref(),
                self.invalidation.as_ref(),
                team_id,
            ),
        )
        .await
        .map_err(PortError::from_error)?
        .map_err(PortError::from_error);
        synced?;
        let mut cached = LiteLLMTeamTableCachedObj {
            team,
            last_refreshed_at: None,
        };
        within_deadline(
            "team budget cache refresh",
            deadline_seconds,
            self.invalidation.cache_team_object(team_id, &mut cached),
        )
        .await
        .map_err(PortError::from_error)?
        .map_err(PortError::from_error)
    }
}

#[async_trait]
impl TeamMemberBudgetUpdater for DatabaseTeamBudgets {
    async fn update_member_budget(
        &self,
        team_id: &str,
        max_budget_in_team: Option<Decimal>,
        admin_token: &SecretString,
    ) -> Result<(), PortError> {
        if !is_valid(admin_token, Some(&self.expected_admin_token)) {
            return Err(PortError::from_error(TeamAccessError::Denied));
        }
        let mut team = self.load_authorized_team(team_id).await?;
        let rows = self.rows();
        let Some(amount) = max_budget_in_team else {
            let existing = existing_budget_id(team.fields.base.metadata.as_ref());
            let Some(budget_id) = existing else {
                return Ok(());
            };
            rows.apply(BudgetChange::Update(budget_id, None)).await?;
            if !budget_id.is_empty() {
                self.sync_memberships(team_id, &team.fields.base.members_with_roles, budget_id)
                    .await?;
            }
            let metadata = team.fields.base.metadata.take().unwrap_or_default();
            return self.publish_budget(team_id, metadata).await;
        };
        if let Some(budget_id) = existing_budget_id(team.fields.base.metadata.as_ref()) {
            rows.apply(BudgetChange::Update(budget_id, Some(amount)))
                .await?;
            if !budget_id.is_empty() {
                let roster = &team.fields.base.members_with_roles;
                self.sync_memberships(team_id, roster, budget_id).await?;
            }
            let metadata = team.fields.base.metadata.take().unwrap_or_default();
            return self.publish_budget(team_id, metadata).await;
        }
        let hex = self.ids.hex();
        let created = generated_budget_id(team.fields.base.team_alias.as_deref(), &hex);
        let duration = create_duration(team.fields.base.budget_duration.as_deref(), None, false);
        rows.apply(BudgetChange::Create(&created, amount, duration))
            .await?;
        let roster = &team.fields.base.members_with_roles;
        self.sync_memberships(team_id, roster, &created).await?;
        let mut metadata = team.fields.base.metadata.take().unwrap_or_default();
        metadata.insert(TEAM_MEMBER_BUDGET_ID.to_owned(), JsonData::String(created));
        self.publish_budget(team_id, metadata).await
    }
}
