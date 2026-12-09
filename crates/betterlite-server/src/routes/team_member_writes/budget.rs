use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::DbSession;
use betterlite_server_management::member_row_write::error::MemberRowWriteError;
use betterlite_server_management::member_row_write::ports::{
    MemberBudgetRequest, MemberBudgetSelection,
};
use betterlite_server_management::team_member_writes::error::MemberWriteError;
use betterlite_server_management::team_member_writes::ports::{
    MemberBudgetUpsert, MemberBudgetWrite,
};
use betterlite_server_spend::budget_api::values::BudgetResetClock;
use betterlite_server_spend::member_budget_patch::error::MemberBudgetError;
use betterlite_server_spend::member_budget_patch::patch::{
    MemberBudgetPatchSource, member_budget_patch,
};
use betterlite_server_spend::member_budget_patch::ports::{BudgetTable, BudgetWriteTx};
use betterlite_server_spend::member_budget_patch::record::BudgetRecord;
use betterlite_server_spend::member_budget_patch::resolve::{
    NewMemberBudgetRequest, resolve_member_budget_id,
};
use betterlite_server_spend::member_budget_patch::upsert::{
    MembershipTarget, upsert_budget_and_membership,
};
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;

const FIND_SQL: &str =
    "SELECT row_to_json(t)::text FROM \"LiteLLM_BudgetTable\" AS t WHERE t.\"budget_id\" = $1";
const DISCONNECT_SQL: &str = "UPDATE \"LiteLLM_TeamMembership\" SET \"budget_id\" = NULL WHERE \"user_id\" = $1 AND \"team_id\" = $2";
const CONNECT_SQL: &str = "INSERT INTO \"LiteLLM_TeamMembership\" AS t (\"user_id\", \"team_id\", \"budget_id\") VALUES ($1, $2, $3) ON CONFLICT (\"user_id\", \"team_id\") DO UPDATE SET \"budget_id\" = EXCLUDED.\"budget_id\"";

fn quoted_columns(data: &BTreeMap<String, JsonData>) -> Vec<String> {
    data.keys()
        .map(|name| format!("\"{}\"", name.replace('"', "\"\"")))
        .collect()
}

// Which statement a write takes: a create fills only the named columns, an update also stamps updated_at.
#[derive(Clone, Copy)]
enum WriteMode {
    Insert,
    Update,
}

fn write_statement(mode: WriteMode, columns: &[String]) -> String {
    match mode {
        WriteMode::Insert => {
            let values: Vec<String> = columns.iter().map(|column| format!("r.{column}")).collect();
            format!(
                "INSERT INTO \"LiteLLM_BudgetTable\" AS t ({}) SELECT {} FROM \
                 jsonb_populate_record(NULL::\"LiteLLM_BudgetTable\", $1::text::jsonb) AS r \
                 RETURNING row_to_json(t)::text",
                columns.join(", "),
                values.join(", ")
            )
        }
        WriteMode::Update => {
            let mut assignments: Vec<String> = columns
                .iter()
                .map(|column| format!("{column} = r.{column}"))
                .collect();
            assignments.push(String::from("\"updated_at\" = now()"));
            format!(
                "UPDATE \"LiteLLM_BudgetTable\" AS t SET {} FROM \
                 jsonb_populate_record(NULL::\"LiteLLM_BudgetTable\", $1::text::jsonb) AS r \
                 WHERE t.\"budget_id\" = $2 RETURNING row_to_json(t)::text",
                assignments.join(", ")
            )
        }
    }
}

// B862's transaction table over the caller's session, so the patch commits or rolls back with the role write.
struct TransactionBudgets<'session, 'client> {
    session: &'session DbSession<'client>,
}

impl TransactionBudgets<'_, '_> {
    async fn write_membership(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: Option<&str>,
    ) -> Result<(), MemberBudgetError> {
        let Some(linked_id) = budget_id else {
            let affected = self
                .session
                .execute(DISCONNECT_SQL, &[&user_id, &team_id])
                .await
                .map_err(MemberBudgetError::Query)?;
            if affected == 0 {
                return Err(MemberBudgetError::MissingRow);
            }
            return Ok(());
        };
        self.session
            .execute(CONNECT_SQL, &[&user_id, &team_id, &linked_id])
            .await
            .map_err(MemberBudgetError::Query)?;
        Ok(())
    }
}

#[async_trait]
impl BudgetTable for TransactionBudgets<'_, '_> {
    async fn find_unique(
        &self,
        budget_id: &str,
    ) -> Result<Option<BudgetRecord>, MemberBudgetError> {
        let row = self
            .session
            .query_opt(FIND_SQL, &[&budget_id])
            .await
            .map_err(MemberBudgetError::Query)?;
        let Some(stored) = row else {
            return Ok(None);
        };
        let text: String = stored.try_get(0).map_err(MemberBudgetError::Query)?;
        serde_json::from_str(&text)
            .map(Some)
            .map_err(MemberBudgetError::Decode)
    }

    async fn create(
        &self,
        mut data: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRecord, MemberBudgetError> {
        // generate_id: Prisma inserts a fresh uuid only when the create data names no budget_id.
        data.entry("budget_id".to_owned())
            .or_insert_with(|| JsonData::String(uuid::Uuid::new_v4().to_string()));
        let columns = quoted_columns(&data);
        let sql = write_statement(WriteMode::Insert, &columns);
        let json =
            serde_json::to_string(&JsonData::Object(data)).map_err(MemberBudgetError::Encode)?;
        let row = self
            .session
            .query_one(&sql, &[&json])
            .await
            .map_err(MemberBudgetError::Query)?;
        let text: String = row.try_get(0).map_err(MemberBudgetError::Query)?;
        serde_json::from_str(&text).map_err(MemberBudgetError::Decode)
    }

    async fn update(
        &self,
        budget_id: &str,
        data: BTreeMap<String, JsonData>,
    ) -> Result<(), MemberBudgetError> {
        let columns = quoted_columns(&data);
        let json =
            serde_json::to_string(&JsonData::Object(data)).map_err(MemberBudgetError::Encode)?;
        let sql = write_statement(WriteMode::Update, &columns);
        let row = self
            .session
            .query_opt(&sql, &[&json, &budget_id])
            .await
            .map_err(MemberBudgetError::Query)?;
        let Some(_row) = row else {
            return Err(MemberBudgetError::MissingRow);
        };
        Ok(())
    }
}

#[async_trait]
impl BudgetWriteTx for TransactionBudgets<'_, '_> {
    async fn disconnect_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), MemberBudgetError> {
        self.write_membership(user_id, team_id, None).await
    }

    async fn connect_membership(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: &str,
    ) -> Result<(), MemberBudgetError> {
        self.write_membership(user_id, team_id, Some(budget_id))
            .await
    }
}

// member_budget_patch plus _upsert_budget_and_membership inside the update's own transaction.
pub(super) struct SpendMemberBudgetWrite<'deps> {
    pub reset: &'deps BudgetResetSettings,
    pub database: &'deps TimeZoneDatabase,
}

#[async_trait]
impl MemberBudgetWrite for SpendMemberBudgetWrite<'_> {
    async fn upsert(
        &self,
        session: &DbSession<'_>,
        request: &MemberBudgetUpsert<'_>,
    ) -> Result<(), MemberWriteError> {
        let source = MemberBudgetPatchSource::from_provided(request.provided).map_err(|error| {
            MemberWriteError::Internal {
                message: error.to_string(),
            }
        })?;
        let patch = member_budget_patch(&source);
        let clock = BudgetResetClock {
            now: Utc::now(),
            settings: self.reset,
            database: self.database,
        };
        // team_member_update passes no shared budget ids, so only the team default makes a row shared.
        let shared: BTreeSet<String> = BTreeSet::new();
        let target = MembershipTarget {
            team_id: request.team_id,
            user_id: request.user_id,
            existing_budget_id: request.existing_budget_id,
            team_default_budget_id: request.team_default_budget_id,
            shared_budget_ids: &shared,
        };
        let transaction = TransactionBudgets { session };
        upsert_budget_and_membership(&transaction, &target, request.actor, &patch, &clock)
            .await
            .map_err(|error| MemberWriteError::Internal {
                message: error.to_string(),
            })
    }
}

// B862's member budget selection, whose only caller here is the locked add transaction.
pub(super) struct SpendBudgetSelection<'deps> {
    pub reset: &'deps BudgetResetSettings,
    pub database: &'deps TimeZoneDatabase,
}

#[async_trait]
impl MemberBudgetSelection for SpendBudgetSelection<'_> {
    async fn resolve<'call>(
        &self,
        request: &'call MemberBudgetRequest<'call>,
        session: Option<&'call DbSession<'call>>,
    ) -> Result<Option<String>, MemberRowWriteError> {
        // _process_team_members always resolves inside its transaction; a caller without one has no table.
        let Some(database_session) = session else {
            return Err(MemberRowWriteError::Budget(Box::new(
                MemberBudgetError::MissingRow,
            )));
        };
        let clock = BudgetResetClock {
            now: Utc::now(),
            settings: self.reset,
            database: self.database,
        };
        let new_request = NewMemberBudgetRequest {
            max_budget_in_team: request.max_budget_in_team,
            allowed_models: request.allowed_models,
            budget_duration: request.budget_duration,
            default_team_budget_id: request.default_team_budget_id,
        };
        let transaction = TransactionBudgets {
            session: database_session,
        };
        resolve_member_budget_id(
            &transaction,
            Some(&transaction),
            &new_request,
            request.actor,
            &clock,
        )
        .await
        .map_err(|error| MemberRowWriteError::Budget(Box::new(error)))
    }
}
