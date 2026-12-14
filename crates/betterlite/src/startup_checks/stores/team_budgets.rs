use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamRepository};
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_management::proxy_request_contracts::budget::BudgetNewRequest;
use betterlite_server_management::team_member_budgets::input::TEAM_MEMBER_BUDGET_ID;
use betterlite_server_management::team_member_budgets::pure::{
    create_duration, generated_budget_id,
};
use betterlite_server_spend::budget_api::caller::Caller;
use betterlite_server_spend::budget_api::postgres::PostgresBudgetStore;
use betterlite_server_spend::budget_api::service::BudgetContext;
use betterlite_server_spend::budget_api::values::{BudgetResetClock, ValuesMode};
use betterlite_server_spend::team_budget_source::team_default_budget_id;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::SecretString;
use uuid::Uuid;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::startup_checks::team_budgets::TeamMemberBudgetUpdater;

const TEAM_METADATA_SQL: &str = r#"UPDATE "LiteLLM_TeamTable"
    SET "metadata" = $2::text::jsonb, "updated_at" = CURRENT_TIMESTAMP
    WHERE "team_id" = $1"#;

const MEMBERSHIP_USER_IDS_SQL: &str =
    r#"SELECT "user_id" FROM "LiteLLM_TeamMembership" WHERE "team_id" = $1"#;

const MEMBERSHIP_CREATE_SQL: &str = r#"INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id", "budget_id")
    SELECT member.user_id, $1, $3 FROM unnest($2::TEXT[]) AS member(user_id)
    ON CONFLICT ("user_id", "team_id") DO NOTHING"#;

const MEMBERSHIP_HEAL_SQL: &str = r#"UPDATE "LiteLLM_TeamMembership"
    SET "budget_id" = $2 WHERE "team_id" = $1 AND "budget_id" IS NULL"#;

pub struct DatabaseTeamBudgets {
    database: DatabaseHandle,
    reset: BudgetResetSettings,
    zones: TimeZoneDatabase,
}

impl DatabaseTeamBudgets {
    #[must_use]
    pub const fn new(
        database: DatabaseHandle,
        reset: BudgetResetSettings,
        zones: TimeZoneDatabase,
    ) -> Self {
        Self {
            database,
            reset,
            zones,
        }
    }

    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, PortError> {
        let store = self.database.store.as_ref();
        TeamRepository {
            database: TeamDatabase {
                db: store,
                writer_db: store,
            },
            use_writer: true,
        }
        .find_by_id(team_id)
        .await
        .map_err(PortError::from_error)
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
            now: Utc::now(),
            settings: &self.reset,
            database: &self.zones,
        };
        BudgetContext {
            store: Some(&store),
            caller: &caller,
        }
        .write(mode, request, &clock)
        .await
        .map_err(PortError::from_error)?;
        Ok(())
    }

    async fn write_budget(
        &self,
        existing: Option<&str>,
        team: &LiteLLMTeamTable,
        amount: Decimal,
    ) -> Result<String, PortError> {
        let base = &team.fields.base;
        let (mode, budget_id, request) = match existing {
            Some(budget_id) => (
                ValuesMode::Update,
                budget_id.to_owned(),
                update_budget_request(budget_id, amount),
            ),
            None => {
                let hex = Uuid::new_v4().simple().to_string();
                let budget_id = generated_budget_id(base.team_alias.as_deref(), &hex);
                let duration = create_duration(base.budget_duration.as_deref(), None, false);
                let request =
                    budget_request(&budget_id, Some(Amount(amount)), duration, BTreeSet::new());
                (ValuesMode::Create, budget_id, request)
            }
        };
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

    async fn write_team_metadata(
        &self,
        team_id: &str,
        metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), PortError> {
        let text = serde_json::to_string(metadata).map_err(PortError::from_error)?;
        let client = self
            .database
            .store
            .session()
            .await
            .map_err(PortError::from_error)?;
        client
            .execute(TEAM_METADATA_SQL, &[&team_id, &text])
            .await
            .map_err(PortError::from_error)?;
        Ok(())
    }

    async fn existing_member_ids(&self, team_id: &str) -> Result<BTreeSet<String>, PortError> {
        let client = self
            .database
            .store
            .session()
            .await
            .map_err(PortError::from_error)?;
        let rows = client
            .query(MEMBERSHIP_USER_IDS_SQL, &[&team_id])
            .await
            .map_err(PortError::from_error)?;
        rows.into_iter()
            .map(|row| row.try_get::<_, String>(0).map_err(PortError::from_error))
            .collect()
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
        let existing = self.existing_member_ids(team_id).await?;
        let missing: BTreeSet<String> = roster
            .iter()
            .filter_map(|member| member.base.user_id.as_deref())
            .filter(|user_id| !existing.contains(*user_id))
            .map(str::to_owned)
            .collect();
        let client = self
            .database
            .store
            .session()
            .await
            .map_err(PortError::from_error)?;
        if !missing.is_empty() {
            let members: Vec<String> = missing.into_iter().collect();
            client
                .execute(MEMBERSHIP_CREATE_SQL, &[&team_id, &members, &budget_id])
                .await
                .map_err(PortError::from_error)?;
        }
        client
            .execute(MEMBERSHIP_HEAL_SQL, &[&team_id, &budget_id])
            .await
            .map_err(PortError::from_error)?;
        Ok(())
    }
}

#[async_trait]
impl TeamMemberBudgetUpdater for DatabaseTeamBudgets {
    async fn update_member_budget(
        &self,
        team_id: &str,
        max_budget_in_team: Option<Decimal>,
        _admin_token: &SecretString,
    ) -> Result<(), PortError> {
        let Some(team) = self.find_team(team_id).await? else {
            return Err(PortError::new(&format!(
                "Team not found, passed team_id={team_id}"
            )));
        };
        let base = &team.fields.base;
        let existing = team_default_budget_id(base.metadata.as_ref()).map(str::to_owned);
        let mut metadata = base.metadata.clone().unwrap_or_default();
        let Some(amount) = max_budget_in_team else {
            self.clear_budget(existing.as_deref()).await?;
            return Ok(());
        };
        let budget_id = self
            .write_budget(existing.as_deref(), &team, amount)
            .await?;
        metadata.insert(
            TEAM_MEMBER_BUDGET_ID.to_owned(),
            JsonData::String(budget_id.clone()),
        );
        self.write_team_metadata(team_id, &metadata).await?;
        if budget_id.is_empty() {
            return Ok(());
        }
        self.backfill_memberships(team_id, &base.members_with_roles, &budget_id)
            .await
    }
}

fn update_budget_request(budget_id: &str, amount: Decimal) -> BudgetNewRequest {
    let mut supplied = BTreeSet::new();
    supplied.insert(String::from("max_budget"));
    budget_request(budget_id, Some(Amount(amount)), None, supplied)
}

fn clear_budget_request(budget_id: &str) -> BudgetNewRequest {
    let mut supplied = BTreeSet::new();
    supplied.insert(String::from("max_budget"));
    budget_request(budget_id, None, None, supplied)
}

fn budget_request(
    budget_id: &str,
    max_budget: Option<Amount>,
    budget_duration: Option<String>,
    supplied: BTreeSet<String>,
) -> BudgetNewRequest {
    BudgetNewRequest {
        budget_id: Some(budget_id.to_owned()),
        max_budget,
        soft_budget: None,
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        tpd_limit: None,
        budget_duration,
        model_max_budget: None,
        budget_reset_at: None,
        supplied,
    }
}
