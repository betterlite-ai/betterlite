use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cached_sessions::master::is_valid;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::InvalidationClock;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::decoder::decode_team_record;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::team_access::access::{TeamAccess, TeamRole};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::access_group_sync::cache::invalidate_access_group_caches;
use betterlite_server_management::access_group_sync::team::reconcile_team_access_groups;
use betterlite_server_management::team_member_budgets::input::TEAM_MEMBER_BUDGET_ID;
use betterlite_server_management::team_member_budgets::ports::BudgetIdGenerator;
use betterlite_server_management::team_member_budgets::pure::{
    create_duration, generated_budget_id,
};
use betterlite_server_management::team_models::store::{PostgresTeamModels, TeamModelStore as _};
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::SecretString;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::startup_checks::stores::deadline::{begin_write, within_deadline};
use crate::startup_checks::stores::team_budget_rows::{
    BudgetChange, BudgetRows, existing_budget_id,
};
use crate::startup_checks::stores::team_memberships::sync_memberships;
use crate::startup_checks::team_budgets::TeamMemberBudgetUpdater;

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

#[derive(Clone, Copy)]
enum TeamRead {
    Authorize,
    Refresh,
}

impl DatabaseTeamBudgets {
    async fn read_team(
        &self,
        team_id: &str,
        purpose: TeamRead,
    ) -> Result<LiteLLMTeamTable, PortError> {
        let models = PostgresTeamModels {
            store: self.database.store.as_ref(),
        };
        let operation = match purpose {
            TeamRead::Authorize => "team budget find team",
            TeamRead::Refresh => "team budget metadata reread",
        };
        let record = within_deadline(operation, self.deadline_seconds, models.find_team(team_id))
            .await
            .map_err(PortError::from_error)?
            .map_err(PortError::from_error)?;
        let decoded = decode_team_record(record.as_ref()).map_err(PortError::from_error)?;
        if matches!(purpose, TeamRead::Refresh) {
            return decoded.ok_or_else(|| PortError::new("Team doesn't exist. Got=None"));
        }
        let Some(team) = decoded else {
            if self.caller.user_role != Some(UserRole::ProxyAdmin) {
                return Err(PortError::from_error(TeamAccessError::Denied));
            }
            let message = format!("Team not found, passed team_id={team_id}");
            return Err(PortError::new(&message));
        };
        let role = within_deadline(
            "team budget authorization",
            self.deadline_seconds,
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

    async fn publish_budget(
        &self,
        team_id: &str,
        metadata: BTreeMap<String, JsonData>,
    ) -> Result<(), PortError> {
        let metadata_text =
            serde_json::to_string(&JsonData::Object(metadata)).map_err(PortError::from_error)?;
        let persisted = update_team_metadata(
            &self.database,
            team_id,
            &metadata_text,
            self.clock.now(),
            self.deadline_seconds,
        )
        .await?;
        if persisted.as_deref() != Some(team_id) {
            return Err(PortError::new("Team doesn't exist. Got=None"));
        }
        let team = self.read_team(team_id, TeamRead::Refresh).await?;
        self.sync_access_groups(team_id).await?;
        let mut cached = LiteLLMTeamTableCachedObj {
            team,
            last_refreshed_at: None,
        };
        within_deadline(
            "team budget cache refresh",
            self.deadline_seconds,
            self.invalidation.cache_team_object(team_id, &mut cached),
        )
        .await
        .map_err(PortError::from_error)?
        .map_err(PortError::from_error)
    }

    async fn sync_access_groups(&self, team_id: &str) -> Result<(), PortError> {
        let operation = "team budget access group sync";
        within_deadline(operation, self.deadline_seconds, async {
            let affected = {
                let mut client = self
                    .database
                    .store
                    .session()
                    .await
                    .map_err(PortError::from_error)?;
                let transaction =
                    begin_write(&mut client, operation, self.deadline_seconds).await?;
                let groups = reconcile_team_access_groups(&transaction, team_id)
                    .await
                    .map_err(PortError::from_error)?;
                transaction.commit().await.map_err(PortError::from_error)?;
                groups
            };
            invalidate_access_group_caches(self.invalidation.as_ref(), &affected)
                .await
                .map_err(PortError::from_error)
        })
        .await
        .map_err(PortError::from_error)?
    }
}

async fn update_team_metadata(
    database: &DatabaseHandle,
    team_id: &str,
    metadata_text: &str,
    now: DateTime<Utc>,
    deadline_seconds: f64,
) -> Result<Option<String>, PortError> {
    let operation = "team budget metadata write";
    let sql = r#"UPDATE "LiteLLM_TeamTable" SET "metadata" = $2::text::jsonb,
        "updated_at" = $3 WHERE "team_id" = $1 RETURNING "team_id""#;
    within_deadline(operation, deadline_seconds, async {
        let mut client = database
            .store
            .session()
            .await
            .map_err(PortError::from_error)?;
        let transaction = begin_write(&mut client, operation, deadline_seconds).await?;
        let record = transaction
            .query_opt(sql, &[&team_id, &metadata_text, &now.naive_utc()])
            .await
            .map_err(PortError::from_error)?;
        let Some(row) = record else {
            return Ok(None);
        };
        let updated: String = row.try_get(0).map_err(PortError::from_error)?;
        transaction.commit().await.map_err(PortError::from_error)?;
        Ok(Some(updated))
    })
    .await
    .map_err(PortError::from_error)?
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
        let mut team = self.read_team(team_id, TeamRead::Authorize).await?;
        let rows = self.rows();
        let Some(amount) = max_budget_in_team else {
            let existing = existing_budget_id(team.fields.base.metadata.as_ref());
            let Some(budget_id) = existing else {
                return Ok(());
            };
            rows.apply(BudgetChange::Update(budget_id, None)).await?;
            let metadata = team.fields.base.metadata.take().unwrap_or_default();
            return self.publish_budget(team_id, metadata).await;
        };
        if let Some(budget_id) = existing_budget_id(team.fields.base.metadata.as_ref()) {
            rows.apply(BudgetChange::Update(budget_id, Some(amount)))
                .await?;
            if !budget_id.is_empty() {
                let roster = &team.fields.base.members_with_roles;
                sync_memberships(self, team_id, roster, budget_id).await?;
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
        sync_memberships(self, team_id, roster, &created).await?;
        let mut metadata = team.fields.base.metadata.take().unwrap_or_default();
        metadata.insert(TEAM_MEMBER_BUDGET_ID.to_owned(), JsonData::String(created));
        self.publish_budget(team_id, metadata).await
    }
}
