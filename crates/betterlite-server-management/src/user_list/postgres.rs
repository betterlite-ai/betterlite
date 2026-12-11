use async_trait::async_trait;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::rows::RowDecoder as _;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use super::UserListStore;
use super::error::UserListError;
use super::filter::{bind, predicate};
use super::query::UserListQuery;
use crate::key_query_plan::sql::SqlValue;

pub struct PostgresUserList<'store> {
    pub store: &'store PostgresStore,
}

impl PostgresUserList<'_> {
    async fn query(&self, sql: &str, values: &[SqlValue]) -> Result<Vec<Row>, DbError> {
        let session = self.store.session().await?;
        let params: Vec<&(dyn ToSql + Sync)> = values.iter().map(SqlValue::bind).collect();
        session.query(sql, &params).await.map_err(backend)
    }
}

#[async_trait]
impl UserListStore for PostgresUserList<'_> {
    async fn page(
        &self,
        query: &UserListQuery,
        order: &str,
    ) -> Result<Vec<LiteLLMUserTable>, UserListError> {
        let mut params = Vec::new();
        let filter = predicate(query, &mut params);
        let offset = query.page.saturating_sub(1).saturating_mul(query.page_size);
        let skip = bind(&mut params, SqlValue::BigInt(offset));
        let take = bind(&mut params, SqlValue::BigInt(query.page_size));
        let sql = format!(
            "SELECT row_to_json(u)::text FROM \"LiteLLM_UserTable\" u WHERE {filter} ORDER BY {order} OFFSET {skip} LIMIT {take}"
        );
        let rows = self.query(&sql, &params).await?;
        let mut users = Vec::with_capacity(rows.len());
        for row in rows {
            let text: String = row.try_get(0).map_err(backend)?;
            let mut user = LiteLLMUserTable::decode_row(&text)?;
            // Prisma returns stored timestamps as UTC even for timezone-free columns.
            for time in [
                &mut user.created_at,
                &mut user.updated_at,
                &mut user.budget_reset_at,
                &mut user.last_breach_check_at,
            ]
            .into_iter()
            .flatten()
            {
                *time = Timestamp::Aware(time.utc().fixed_offset());
            }
            users.push(user);
        }
        Ok(users)
    }

    async fn count(&self, query: &UserListQuery) -> Result<i64, UserListError> {
        let mut params = Vec::new();
        let filter = predicate(query, &mut params);
        let sql = format!("SELECT count(*) FROM \"LiteLLM_UserTable\" WHERE {filter}");
        let rows = self.query(&sql, &params).await?;
        let row = rows.first().ok_or(DbError::CreateNull)?;
        Ok(row.try_get(0).map_err(backend)?)
    }

    async fn key_count(&self, user_id: &str) -> Result<i64, UserListError> {
        let session = self.store.session().await?;
        let row = session.query_one(
            "SELECT count(*) FROM \"LiteLLM_VerificationToken\" WHERE \"user_id\" = $1 AND (\"team_id\" IS NULL OR \"team_id\" <> $2)",
            &[&user_id, &UI_TEAM_ID],
        ).await.map_err(backend)?;
        Ok(row.try_get(0).map_err(backend)?)
    }
}
