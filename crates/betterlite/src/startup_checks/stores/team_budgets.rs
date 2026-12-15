use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cached_sessions::master::is_valid;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::InvalidationClock;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamRepository};
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_base::team_access::access::{TeamAccess, TeamRole};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::proxy_request_contracts::budget::BudgetNewRequest;
use betterlite_server_management::team_member_budgets::input::TEAM_MEMBER_BUDGET_ID;
use betterlite_server_management::team_member_budgets::ports::BudgetIdGenerator;
use betterlite_server_management::team_member_budgets::pure::{
    create_duration, generated_budget_id,
};
use betterlite_server_management::team_org_move::eviction::{
    AuthMembershipEviction,
    // ast-grep-ignore: no-long-names
    evict_created_membership_caches,
};
use betterlite_server_management::team_org_move::validate::member_user_ids;
use betterlite_server_management::team_update::steps::backfill_member_budget_rows;
use betterlite_server_spend::budget_api::caller::Caller;
use betterlite_server_spend::budget_api::postgres::PostgresBudgetStore;
use betterlite_server_spend::budget_api::service::BudgetContext;
use betterlite_server_spend::budget_api::values::{BudgetResetClock, ValuesMode};
use betterlite_server_spend::team_budget_source::team_default_budget_id;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::SecretString;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::startup_checks::stores::deadline::within_deadline;
use crate::startup_checks::stores::team_budget_requests::{
    budget_request, clear_budget_request, update_budget_request,
};
use crate::startup_checks::team_budgets::TeamMemberBudgetUpdater;

const TEAM_METADATA_SQL: &str = r#"UPDATE "LiteLLM_TeamTable"
    SET "metadata" = $2::text::jsonb, "updated_at" = CURRENT_TIMESTAMP
    WHERE "team_id" = $1"#;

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
    pub inflight: Arc<MembershipInflight<()>>,
    pub deadline_seconds: f64,
}

impl DatabaseTeamBudgets {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, PortError> {
        let store = self.database.store.as_ref();
        let database = TeamDatabase {
            db: store,
            writer_db: store,
        };
        within_deadline("team budget find team", self.deadline_seconds, async move {
            TeamRepository {
                database,
                use_writer: true,
            }
            .find_by_id(team_id)
            .await
            .map_err(PortError::from_error)
        })
        .await
        .map_err(PortError::from_error)?
    }

    async fn load_authorized_team(&self, team_id: &str) -> Result<LiteLLMTeamTable, PortError> {
        let Some(team) = self.find_team(team_id).await? else {
            if self.caller.user_role != Some(UserRole::ProxyAdmin) {
                return Err(PortError::from_error(TeamAccessError::Denied));
            }
            return Err(PortError::new(&format!(
                "Team not found, passed team_id={team_id}"
            )));
        };
        let role = self
            .access
            .strongest_role(&self.caller, &team.fields.base)
            .await
            .map_err(PortError::from_error)?;
        match role {
            Some(TeamRole::ProxyAdmin | TeamRole::OrgAdmin) => Ok(team),
            Some(TeamRole::TeamAdmin) | None => Err(PortError::from_error(TeamAccessError::Denied)),
        }
    }

    async fn write_member_budget(
        &self,
        team: &LiteLLMTeamTable,
        amount: Decimal,
    ) -> Result<String, PortError> {
        let existing = team_default_budget_id(team.fields.base.metadata.as_ref());
        self.write_budget(existing, team, amount).await
    }

    async fn write_budget(
        &self,
        existing: Option<&str>,
        team: &LiteLLMTeamTable,
        amount: Decimal,
    ) -> Result<String, PortError> {
        let base = &team.fields.base;
        let (mode, budget_id, request) = existing.map_or_else(
            || {
                let hex = self.ids.hex();
                let budget_id = generated_budget_id(base.team_alias.as_deref(), &hex);
                let duration = create_duration(base.budget_duration.as_deref(), None, false);
                let request =
                    budget_request(&budget_id, Some(Amount(amount)), duration, BTreeSet::new());
                (ValuesMode::Create, budget_id, request)
            },
            |budget_id| {
                (
                    ValuesMode::Update,
                    budget_id.to_owned(),
                    update_budget_request(budget_id, amount),
                )
            },
        );
        self.submit_budget(mode, request).await?;
        Ok(budget_id)
    }

    async fn clear_budget(&self, existing: Option<&str>) -> Result<(), PortError> {
        let Some(budget_id) = existing else {
            return Ok(());
        };
        self.submit_budget(ValuesMode::Update, clear_budget_request(budget_id))
            .await
    }

    async fn submit_budget(
        &self,
        mode: ValuesMode,
        request: BudgetNewRequest,
    ) -> Result<(), PortError> {
        let store = PostgresBudgetStore::new(Arc::clone(&self.database.store));
        let caller = Caller {
            user_id: None,
            user_role: None,
            admin_view: true,
        };
        let clock = BudgetResetClock {
            now: self.clock.now(),
            settings: &self.reset,
            database: &self.zones,
        };
        within_deadline("team budget submit", self.deadline_seconds, async move {
            BudgetContext {
                store: Some(&store),
                caller: &caller,
            }
            .write(mode, request, &clock)
            .await
            .map(|_row| ())
            .map_err(PortError::from_error)
        })
        .await
        .map_err(PortError::from_error)?
    }

    async fn write_team_metadata(
        &self,
        team_id: &str,
        metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), PortError> {
        let text = serde_json::to_string(metadata).map_err(PortError::from_error)?;
        let store = Arc::clone(&self.database.store);
        within_deadline(
            "team budget metadata write",
            self.deadline_seconds,
            async move {
                let client = store.session().await.map_err(PortError::from_error)?;
                client
                    .execute(TEAM_METADATA_SQL, &[&team_id, &text])
                    .await
                    .map_err(PortError::from_error)?;
                Ok::<(), PortError>(())
            },
        )
        .await
        .map_err(PortError::from_error)?
    }

    async fn backfill_memberships(
        &self,
        team_id: &str,
        roster: &[Member],
        budget_id: &str,
    ) -> Result<(), PortError> {
        if roster.is_empty() {
            return Ok(());
        }
        let store = Arc::clone(&self.database.store);
        let backfilled = within_deadline(
            "team budget backfill memberships",
            self.deadline_seconds,
            async move { backfill_member_budget_rows(&store, team_id, roster, budget_id).await },
        )
        .await
        .map_err(PortError::from_error)?;
        backfilled.map_err(|error| PortError::new(error.message()))
    }

    async fn evict_memberships(&self, team_id: &str, roster: &[Member]) -> Result<(), PortError> {
        let user_ids = member_user_ids(roster);
        if user_ids.is_empty() {
            return Ok(());
        }
        let eviction = AuthMembershipEviction {
            invalidation: self.invalidation.as_ref(),
            inflight: self.inflight.as_ref(),
        };
        let evicted = within_deadline(
            "team budget evict memberships",
            self.deadline_seconds,
            // ast-grep-ignore: no-long-names
            evict_created_membership_caches(&user_ids, team_id, &eviction),
        )
        .await
        .map_err(PortError::from_error)?;
        evicted.map_err(PortError::from_error)
    }

    async fn publish_budget(
        &self,
        team_id: &str,
        mut team: LiteLLMTeamTable,
        budget_id: String,
    ) -> Result<(), PortError> {
        let mut metadata = team.fields.base.metadata.take().unwrap_or_default();
        metadata.insert(
            TEAM_MEMBER_BUDGET_ID.to_owned(),
            JsonData::String(budget_id),
        );
        self.write_team_metadata(team_id, &metadata).await?;
        team.fields.base.metadata = Some(metadata);
        let mut cached = LiteLLMTeamTableCachedObj {
            team,
            last_refreshed_at: None,
        };
        self.invalidation
            .cache_team_object(team_id, &mut cached)
            .await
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
        let team = self.load_authorized_team(team_id).await?;
        let Some(amount) = max_budget_in_team else {
            let existing = team_default_budget_id(team.fields.base.metadata.as_ref());
            return self.clear_budget(existing).await;
        };
        let budget_id = self.write_member_budget(&team, amount).await?;
        if budget_id.is_empty() {
            return self.publish_budget(team_id, team, budget_id).await;
        }
        let roster = &team.fields.base.members_with_roles;
        self.backfill_memberships(team_id, roster, &budget_id)
            .await?;
        self.evict_memberships(team_id, roster).await?;
        self.publish_budget(team_id, team, budget_id).await
    }
}
