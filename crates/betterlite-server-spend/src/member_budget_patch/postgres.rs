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

// The B725 repository table, which handle_budget_for_entity creates through without the /budget guards.
pub struct RepositoryBudgetTable<'db> {
    pub(crate) client: PrismaClient<'db>,
}

#[async_trait]
impl BudgetTable for RepositoryBudgetTable<'_> {
    async fn find_unique(
        &self,
        budget_id: &str,
    ) -> Result<Option<BudgetRecord>, MemberBudgetError> {
        BudgetRepository::new(Some(self.client))
            .table()
            .map_err(MemberBudgetError::Access)?
            .actions
            .find::<BudgetRecord>(KeyFilter::Equal(budget_id))
            .await
            .map_err(MemberBudgetError::Table)
            .map(|mut rows| rows.pop())
    }

    async fn create(
        &self,
        data: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRecord, MemberBudgetError> {
        let row = BudgetRepository::new(Some(self.client))
            .table()
            .map_err(MemberBudgetError::Access)?
            .create(RowWrite(data))
            .await
            .map_err(MemberBudgetError::Table)?;
        serde_json::from_str(&serde_json::to_string(&row).map_err(MemberBudgetError::Encode)?)
            .map_err(MemberBudgetError::Decode)
    }

    async fn update(
        &self,
        budget_id: &str,
        data: BTreeMap<String, JsonData>,
    ) -> Result<(), MemberBudgetError> {
        BudgetRepository::new(Some(self.client))
            .table()
            .map_err(MemberBudgetError::Access)?
            .update(RowWrite(data), budget_id.to_owned())
            .await
            .map_err(MemberBudgetError::Table)?
            .ok_or(MemberBudgetError::MissingRow)
            .map(|_| ())
    }
}

// The caller's transaction, so a member patch commits or rolls back with the rest of B1227's write.
pub struct PostgresBudgetTx<'tx, 'client> {
    pub(crate) session: &'tx DbSession<'client>,
}

impl PostgresBudgetTx<'_, '_> {
    // A connect upserts the member's budget; a disconnect clears it and must find the membership row.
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
impl BudgetWriteTx for PostgresBudgetTx<'_, '_> {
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
