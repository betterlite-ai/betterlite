use std::collections::BTreeMap;
use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_user_writes::json_text::{SerdeJsonEncoder, jsonify_object};
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::DbSession;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::user_repository::projection::decode_user_record;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use crate::member_row_write::error::MemberRowWriteError;
use crate::member_row_write::ports::MemberTableWrites;

const EMAIL_SQL: &str =
    "SELECT row_to_json(u)::text FROM \"LiteLLM_UserTable\" u WHERE u.\"user_email\" = $1";
const APPEND_SQL: &str = "UPDATE \"LiteLLM_UserTable\" AS u SET \"teams\" = array_append(u.\"teams\", $2) WHERE u.\"user_id\" = $1 AND NOT ($2 = ANY(u.\"teams\"))";
const MEMBERSHIP_SQL: &str = "WITH target AS (INSERT INTO \"LiteLLM_TeamMembership\" AS t (\"user_id\", \"team_id\", \"budget_id\") VALUES ($1, $2, $3) ON CONFLICT (\"user_id\", \"team_id\") DO UPDATE SET \"user_id\" = EXCLUDED.\"user_id\" RETURNING t.*) SELECT (to_jsonb(target) || jsonb_build_object('litellm_budget_table', (SELECT to_jsonb(budget.*) FROM \"LiteLLM_BudgetTable\" AS budget WHERE budget.\"budget_id\" = target.\"budget_id\")))::text FROM target";

// the create keys get_new_internal_user_defaults, its teams assignment and a jsonified create can produce
const USER_COLUMNS: [&str; 10] = [
    "budget_duration",
    "max_budget",
    "metadata",
    "model_max_budget",
    "model_spend",
    "models",
    "teams",
    "user_email",
    "user_id",
    "user_role",
];
const JSON_COLUMNS: [&str; 3] = ["metadata", "model_max_budget", "model_spend"];

// _user_table, _team_membership_table and _find_users_by_email over the caller's one transaction connection.
pub(super) struct SessionMemberTables<'session, 'client> {
    pub(super) session: &'session DbSession<'client>,
}

impl SessionMemberTables<'_, '_> {
    async fn user_row(
        &self,
        sql: &str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
        let Some(row) = self
            .session
            .query_opt(sql, parameters)
            .await
            .map_err(backend::<Infallible>)?
        else {
            return Ok(None);
        };
        decode_row(&row).map(Some)
    }

    async fn write_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
        let (sql, payload) = user_insert(create)?;
        let parameters: [&(dyn ToSql + Sync); 1] = [&payload];
        self.user_row(&sql, &parameters).await
    }
}

#[async_trait]
impl MemberTableWrites for SessionMemberTables<'_, '_> {
    fn session(&self) -> Option<&DbSession<'_>> {
        Some(self.session)
    }

    async fn upsert_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
        self.write_user(create).await
    }

    // _create_user_row jsonifies the data before the transaction's upsert reads it.
    async fn create_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
        self.write_user(&jsonify_object(create, &SerdeJsonEncoder))
            .await
    }

    async fn find_users_by_email(
        &self,
        email: &str,
    ) -> Result<Vec<LiteLLMUserTable>, MemberRowWriteError> {
        let rows = self
            .session
            .query(EMAIL_SQL, &[&email])
            .await
            .map_err(backend::<Infallible>)?;
        rows.iter().map(decode_row).collect()
    }

    async fn append_team_if_absent(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), MemberRowWriteError> {
        self.session
            .execute(APPEND_SQL, &[&user_id, &team_id])
            .await
            .map_err(backend::<Infallible>)?;
        Ok(())
    }

    async fn upsert_membership(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: Option<&str>,
    ) -> Result<LiteLLMTeamMembership, MemberRowWriteError> {
        let found = self
            .session
            .query_opt(MEMBERSHIP_SQL, &[&user_id, &team_id, &budget_id])
            .await
            .map_err(backend::<Infallible>)?;
        let Some(row) = found else {
            return Err(MemberRowWriteError::MissingRow {
                field: "membership",
            });
        };
        let text: String = row.try_get(0).map_err(backend::<Infallible>)?;
        serde_json::from_str(&text).map_err(MemberRowWriteError::Membership)
    }
}

fn decode_row(row: &Row) -> Result<LiteLLMUserTable, MemberRowWriteError> {
    let text: String = row.try_get(0).map_err(backend::<Infallible>)?;
    let found = decode_user_record(text.as_bytes())?;
    found.ok_or(MemberRowWriteError::MissingRow { field: "user" })
}

// the INSERT the transaction path runs: only the columns the create map names, so the table's defaults still apply.
fn user_insert(
    create: &BTreeMap<String, JsonData>,
) -> Result<(String, String), MemberRowWriteError> {
    let mut columns = Vec::with_capacity(create.len());
    let mut reads = Vec::with_capacity(create.len());
    for name in create.keys() {
        if !USER_COLUMNS.contains(&name.as_str()) {
            return Err(MemberRowWriteError::Column {
                field: name.clone(),
            });
        }
        columns.push(format!("\"{name}\""));
        // a JSON column's value is bound as JSON and cast back, so a jsonified create string still lands as JSON
        let read = if JSON_COLUMNS.contains(&name.as_str()) {
            format!("(populated.\"{name}\")::text::jsonb")
        } else {
            format!("populated.\"{name}\"")
        };
        reads.push(read);
    }
    // a create map always serializes, and Membership is the port's only serde payload variant
    let payload = serde_json::to_string(&JsonData::Object(create.clone()))
        .map_err(MemberRowWriteError::Membership)?;
    let sql = format!(
        "INSERT INTO \"LiteLLM_UserTable\" AS stored ({}) SELECT {} FROM jsonb_populate_record(NULL::\"LiteLLM_UserTable\", $1::text::jsonb) AS populated ON CONFLICT (\"user_id\") DO UPDATE SET \"user_id\" = EXCLUDED.\"user_id\" RETURNING row_to_json(stored)::text",
        columns.join(", "),
        reads.join(", ")
    );
    Ok((sql, payload))
}
