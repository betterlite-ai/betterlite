use std::collections::BTreeMap;
use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::{DbSession, PostgresStore};
use betterlite_db::team_repository::repository::TeamRepository;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use super::super::contracts::{MembershipData, RosterData, TeamAssignment, TeamWrite};
use super::super::error::BulkWriteError;
use super::super::ports::{BudgetRow, MemberBudgetResolver, RosterTransaction, TeamRosterSession};
use super::super::roster::team_transaction;
use super::{fault_error, team_error};
use crate::access_group_sync::team::TEAM_ADVISORY_LOCK_SQL;

const FIND_BUDGET_SQL: &str =
    r#"SELECT "budget_id" FROM "LiteLLM_BudgetTable" WHERE "budget_id" = $1"#;
const INSERT_MEMBERSHIPS_SQL: &str = r#"INSERT INTO "LiteLLM_TeamMembership" ("team_id", "user_id", "budget_id") SELECT src."team_id", src."user_id", src."budget_id" FROM jsonb_to_recordset($1::jsonb) AS src("team_id" TEXT, "user_id" TEXT, "budget_id" TEXT) ON CONFLICT ("user_id", "team_id") DO NOTHING"#;
const WRITE_ROSTER_SQL: &str = r#"UPDATE "LiteLLM_TeamTable" SET "members_with_roles" = to_jsonb($2::TEXT), "updated_at" = (NOW() AT TIME ZONE 'UTC') WHERE "team_id" = $1"#;

pub struct PostgresTeamRoster {
    pub store: PostgresStore,
}

#[async_trait]
impl TeamRosterSession for PostgresTeamRoster {
    async fn write_team(
        &self,
        team: &LiteLLMTeamTable,
        members: &[TeamAssignment],
        budgets: &dyn MemberBudgetResolver,
    ) -> Result<TeamWrite, BulkWriteError> {
        let mut client = self
            .store
            .session()
            .await
            .map_err(|error| fault_error(&error))?;
        let transaction = client
            .transaction()
            .await
            .map_err(|source| fault_error(&backend::<Infallible>(source)))?;
        let tables = PostgresRosterTx {
            session: &transaction,
        };
        let write = team_transaction(&tables, team, members, budgets).await?;
        transaction
            .commit()
            .await
            .map_err(|source| fault_error(&backend::<Infallible>(source)))?;
        Ok(write)
    }
}

struct PostgresRosterTx<'session, 'client> {
    session: &'session DbSession<'client>,
}

#[async_trait]
impl RosterTransaction for PostgresRosterTx<'_, '_> {
    async fn lock_team(&self, team_id: &str) -> Result<(), BulkWriteError> {
        self.session
            .query(TEAM_ADVISORY_LOCK_SQL, &[&team_id])
            .await
            .map_err(|source| fault_error(&backend::<Infallible>(source)))?;
        Ok(())
    }

    async fn locked_roster(&self, team_id: &str) -> Result<Option<Vec<Member>>, BulkWriteError> {
        TeamRepository::get_members_with_roles_locked(self.session, team_id)
            .await
            .map_err(team_error)
    }

    async fn find_budget(&self, budget_id: &str) -> Result<Option<BudgetRow>, BulkWriteError> {
        let row = self
            .session
            .query_opt(FIND_BUDGET_SQL, &[&budget_id])
            .await
            .map_err(|source| fault_error(&backend::<Infallible>(source)))?;
        let Some(found) = row else {
            return Ok(None);
        };
        let stored_budget_id: String = found
            .try_get(0)
            .map_err(|source| fault_error(&backend::<Infallible>(source)))?;
        Ok(Some(BudgetRow {
            budget_id: stored_budget_id,
        }))
    }

    async fn create_budget(
        &self,
        data: &BTreeMap<String, JsonData>,
    ) -> Result<BudgetRow, BulkWriteError> {
        let mut fields = data.clone();
        fields.insert(
            "budget_id".to_owned(),
            JsonData::String(uuid::Uuid::new_v4().to_string()),
        );
        let columns: Vec<String> = fields
            .keys()
            .map(|name| format!("\"{}\"", name.replace('"', "\"\"")))
            .collect();
        let values: Vec<String> = columns.iter().map(|column| format!("r.{column}")).collect();
        let sql = format!(
            "INSERT INTO \"LiteLLM_BudgetTable\" ({}) SELECT {} FROM \
             jsonb_populate_record(NULL::\"LiteLLM_BudgetTable\", $1::text::jsonb) AS r \
             RETURNING \"budget_id\"",
            columns.join(", "),
            values.join(", ")
        );
        let json = serde_json::to_string(&JsonData::Object(fields)).map_err(|error| {
            BulkWriteError::Payload {
                message: error.to_string(),
            }
        })?;
        let row = self
            .session
            .query_one(&sql, &[&json])
            .await
            .map_err(|source| fault_error(&backend::<Infallible>(source)))?;
        let budget_id: String = row
            .try_get(0)
            .map_err(|source| fault_error(&backend::<Infallible>(source)))?;
        Ok(BudgetRow { budget_id })
    }

    async fn insert_memberships(&self, rows: &[MembershipData]) -> Result<(), BulkWriteError> {
        let json = serde_json::to_string(rows).map_err(|error| BulkWriteError::Payload {
            message: error.to_string(),
        })?;
        self.session
            .execute(INSERT_MEMBERSHIPS_SQL, &[&json])
            .await
            .map_err(|source| fault_error(&backend::<Infallible>(source)))?;
        Ok(())
    }

    async fn rewrite_roster(
        &self,
        team_id: &str,
        roster: &RosterData,
    ) -> Result<(), BulkWriteError> {
        self.session
            .execute(WRITE_ROSTER_SQL, &[&team_id, &roster.members_with_roles])
            .await
            .map_err(|source| fault_error(&backend::<Infallible>(source)))?;
        Ok(())
    }
}
