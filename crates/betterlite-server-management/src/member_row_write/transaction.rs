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
use tokio_postgres::types::ToSql;

use crate::member_row_write::error::MemberRowWriteError;
use crate::member_row_write::ports::MemberTableWrites;
use crate::member_row_write::rows::{APPEND_SQL, EMAIL_SQL, MEMBERSHIP_SQL};
use crate::member_row_write::user_create::user_insert;

// _user_table, _team_membership_table and _find_users_by_email when the caller supplied its transaction.
pub struct TransactionMemberTables<'transaction, 'client> {
    pub(super) session: &'transaction DbSession<'client>,
}

impl TransactionMemberTables<'_, '_> {
    async fn insert_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
        let insert = user_insert(create)?;
        let columns: Vec<String> = insert
            .columns
            .iter()
            .map(|name| format!("\"{name}\""))
            .collect();
        let sql = format!(
            "INSERT INTO \"LiteLLM_UserTable\" AS r ({}) VALUES ({}) ON CONFLICT (\"user_id\") DO UPDATE SET \"user_id\" = EXCLUDED.\"user_id\" RETURNING row_to_json(r)::text",
            columns.join(", "),
            insert.placeholders().join(", ")
        );
        let mut parameters: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(insert.parameters.len());
        for parameter in &insert.parameters {
            parameters.push(parameter.value.as_ref());
        }
        let found = self
            .session
            .query_opt(&sql, &parameters)
            .await
            .map_err(backend::<Infallible>)?;
        let Some(row) = found else {
            return Ok(None);
        };
        let text: String = row.try_get(0).map_err(backend::<Infallible>)?;
        decode_user_record(text.as_bytes())?
            .ok_or(MemberRowWriteError::MissingRow { field: "user" })
            .map(Some)
    }

    async fn write_membership(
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

#[async_trait]
impl MemberTableWrites for TransactionMemberTables<'_, '_> {
    fn session(&self) -> Option<&DbSession<'_>> {
        Some(self.session)
    }

    async fn upsert_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
        self.insert_user(create).await
    }

    // _create_user_row jsonifies the data before the transaction's upsert reads it.
    async fn create_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
        self.insert_user(&jsonify_object(create, &SerdeJsonEncoder))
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
        let mut users = Vec::with_capacity(rows.len());
        for row in &rows {
            let text: String = row.try_get(0).map_err(backend::<Infallible>)?;
            users.push(
                decode_user_record(text.as_bytes())?
                    .ok_or(MemberRowWriteError::MissingRow { field: "user" })?,
            );
        }
        Ok(users)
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
        self.write_membership(user_id, team_id, budget_id).await
    }
}
