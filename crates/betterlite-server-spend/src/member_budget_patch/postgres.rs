use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::DbSession;
use betterlite_db::resource_repository::budget::BudgetRepository;
use betterlite_db::resource_repository::table::{KeyFilter, RowWrite};
use betterlite_redis::config_sync::table_actions::TableActions as _;

use crate::member_budget_patch::error::MemberBudgetError;
use crate::member_budget_patch::ports::{BudgetTable, BudgetWriteTx};
use crate::member_budget_patch::record::BudgetRecord;

const FIND_SQL: &str =
    "SELECT row_to_json(t)::text FROM \"LiteLLM_BudgetTable\" AS t WHERE t.\"budget_id\" = $1";
const DISCONNECT_SQL: &str = "UPDATE \"LiteLLM_TeamMembership\" SET \"budget_id\" = NULL WHERE \"user_id\" = $1 AND \"team_id\" = $2";
const CONNECT_SQL: &str = "INSERT INTO \"LiteLLM_TeamMembership\" AS t (\"user_id\", \"team_id\", \"budget_id\") VALUES ($1, $2, $3) ON CONFLICT (\"user_id\", \"team_id\") DO UPDATE SET \"budget_id\" = EXCLUDED.\"budget_id\"";

fn decode_record(row: &JsonData) -> Result<BudgetRecord, MemberBudgetError> {
    let text = serde_json::to_string(row).map_err(MemberBudgetError::Encode)?;
    serde_json::from_str(&text).map_err(MemberBudgetError::Decode)
}

fn quoted_columns(data: &BTreeMap<String, JsonData>) -> Vec<String> {
    data.keys()
        .map(|name| format!("\"{}\"", name.replace('"', "\"\"")))
        .collect()
}

// Only the columns the create data names, so the table defaults still fill created_at and updated_at.
fn insert_statement(columns: &[String]) -> String {
    let values: Vec<String> = columns.iter().map(|column| format!("r.{column}")).collect();
    format!(
        "INSERT INTO \"LiteLLM_BudgetTable\" AS t ({}) SELECT {} FROM \
         jsonb_populate_record(NULL::\"LiteLLM_BudgetTable\", $1::text::jsonb) AS r \
         RETURNING row_to_json(t)::text",
        columns.join(", "),
        values.join(", ")
    )
}

// The columns a patch sets, plus updated_at, which Prisma maintains on every update.
fn update_statement(columns: &[String]) -> String {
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

// The B725 repository table, which handle_budget_for_entity creates through without the /budget guards.
pub struct RepositoryBudgetTable<'db> {
    client: PrismaClient<'db>,
}

impl<'db> RepositoryBudgetTable<'db> {
    #[must_use]
    pub const fn new(client: PrismaClient<'db>) -> Self {
        Self { client }
    }
}

#[async_trait]
impl BudgetTable for RepositoryBudgetTable<'_> {
    async fn find_unique(
        &self,
        budget_id: &str,
    ) -> Result<Option<BudgetRecord>, MemberBudgetError> {
        let table = BudgetRepository::new(Some(self.client))
            .table()
            .map_err(MemberBudgetError::Access)?;
        let mut rows = table
            .actions
            .find::<BudgetRecord>(KeyFilter::Equal(budget_id))
            .await
            .map_err(MemberBudgetError::Table)?;
        Ok(rows.pop())
    }

    async fn create(
        &self,
        data: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRecord, MemberBudgetError> {
        let table = BudgetRepository::new(Some(self.client))
            .table()
            .map_err(MemberBudgetError::Access)?;
        let row = table
            .create(RowWrite(data))
            .await
            .map_err(MemberBudgetError::Table)?;
        decode_record(&row)
    }

    async fn update(
        &self,
        budget_id: &str,
        data: BTreeMap<String, JsonData>,
    ) -> Result<(), MemberBudgetError> {
        let table = BudgetRepository::new(Some(self.client))
            .table()
            .map_err(MemberBudgetError::Access)?;
        let row = table
            .update(RowWrite(data), budget_id.to_owned())
            .await
            .map_err(MemberBudgetError::Table)?;
        if row.is_none() {
            return Err(MemberBudgetError::MissingRow);
        }
        Ok(())
    }
}

// The caller's transaction, so a member patch commits or rolls back with the rest of B1227's write.
pub struct PostgresBudgetTx<'tx, 'client> {
    session: &'tx DbSession<'client>,
}

impl<'tx, 'client> PostgresBudgetTx<'tx, 'client> {
    #[must_use]
    pub const fn new(session: &'tx DbSession<'client>) -> Self {
        Self { session }
    }
}

#[async_trait]
impl BudgetTable for PostgresBudgetTx<'_, '_> {
    async fn find_unique(
        &self,
        budget_id: &str,
    ) -> Result<Option<BudgetRecord>, MemberBudgetError> {
        let row = self
            .session
            .query_opt(FIND_SQL, &[&budget_id])
            .await
            .map_err(MemberBudgetError::Query)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let text: String = row.try_get(0).map_err(MemberBudgetError::Query)?;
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
        let sql = insert_statement(&columns);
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
        let sql = update_statement(&columns);
        let row = self
            .session
            .query_opt(&sql, &[&json, &budget_id])
            .await
            .map_err(MemberBudgetError::Query)?;
        if row.is_none() {
            return Err(MemberBudgetError::MissingRow);
        }
        Ok(())
    }
}

#[async_trait]
impl BudgetWriteTx for PostgresBudgetTx<'_, '_> {
    async fn disconnect_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), MemberBudgetError> {
        let affected = self
            .session
            .execute(DISCONNECT_SQL, &[&user_id, &team_id])
            .await
            .map_err(MemberBudgetError::Query)?;
        if affected == 0 {
            return Err(MemberBudgetError::MissingRow);
        }
        Ok(())
    }

    async fn connect_membership(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: &str,
    ) -> Result<(), MemberBudgetError> {
        self.session
            .execute(CONNECT_SQL, &[&user_id, &team_id, &budget_id])
            .await
            .map_err(MemberBudgetError::Query)?;
        Ok(())
    }
}
