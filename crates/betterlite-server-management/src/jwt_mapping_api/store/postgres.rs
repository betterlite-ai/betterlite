use std::convert::Infallible;
use std::sync::Arc;

use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use chrono::NaiveDateTime;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;

use super::super::error::JwtMappingStoreError;
use super::super::types::{CreateJwtMapping, JwtMappingChange, JwtMappingRow};
use super::JwtMappingStore;

const INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_JWTKeyMapping"
    ("id", "jwt_issuer", "jwt_claim_name", "jwt_claim_value", "token", "description", "created_by", "updated_by")
    VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
    RETURNING "id", "jwt_issuer", "jwt_claim_name", "jwt_claim_value", "token", "description", "is_active", "created_at", "updated_at", "created_by", "updated_by""#;

const SELECT_ONE_SQL: &str = r#"SELECT "id", "jwt_issuer", "jwt_claim_name", "jwt_claim_value", "token", "description", "is_active", "created_at", "updated_at", "created_by", "updated_by"
    FROM "LiteLLM_JWTKeyMapping" WHERE "id" = $1"#;

const SELECT_PAGE_SQL: &str = r#"SELECT "id", "jwt_issuer", "jwt_claim_name", "jwt_claim_value", "token", "description", "is_active", "created_at", "updated_at", "created_by", "updated_by"
    FROM "LiteLLM_JWTKeyMapping" ORDER BY "created_at" DESC OFFSET $1 LIMIT $2"#;

const DELETE_SQL: &str = r#"DELETE FROM "LiteLLM_JWTKeyMapping" WHERE "id" = $1"#;
const COUNT_SQL: &str = r#"SELECT COUNT(*)::bigint FROM "LiteLLM_JWTKeyMapping""#;

pub struct PostgresJwtMappings {
    pub store: Arc<PostgresStore>,
}

fn classify(error: tokio_postgres::Error) -> JwtMappingStoreError {
    let unique = error.code() == Some(&SqlState::UNIQUE_VIOLATION);
    let foreign = error.code() == Some(&SqlState::FOREIGN_KEY_VIOLATION);
    let classified = Box::new(backend::<Infallible>(error));
    if unique {
        return JwtMappingStoreError::Unique(classified);
    }
    if foreign {
        return JwtMappingStoreError::ForeignKey(classified);
    }
    JwtMappingStoreError::Database(classified)
}

fn decode_row(row: &tokio_postgres::Row) -> Result<JwtMappingRow, JwtMappingStoreError> {
    let created_at: NaiveDateTime = row.try_get(7).map_err(JwtMappingStoreError::Row)?;
    let updated_at: NaiveDateTime = row.try_get(8).map_err(JwtMappingStoreError::Row)?;
    Ok(JwtMappingRow {
        id: row.try_get(0).map_err(JwtMappingStoreError::Row)?,
        jwt_issuer: row.try_get(1).map_err(JwtMappingStoreError::Row)?,
        jwt_claim_name: row.try_get(2).map_err(JwtMappingStoreError::Row)?,
        jwt_claim_value: row.try_get(3).map_err(JwtMappingStoreError::Row)?,
        token: row.try_get(4).map_err(JwtMappingStoreError::Row)?,
        description: row.try_get(5).map_err(JwtMappingStoreError::Row)?,
        is_active: row.try_get(6).map_err(JwtMappingStoreError::Row)?,
        created_at: created_at.and_utc(),
        updated_at: updated_at.and_utc(),
        created_by: row.try_get(9).map_err(JwtMappingStoreError::Row)?,
        updated_by: row.try_get(10).map_err(JwtMappingStoreError::Row)?,
    })
}

fn session_error(error: DbError) -> JwtMappingStoreError {
    JwtMappingStoreError::Database(Box::new(error))
}

fn bind<'value>(
    parameters: &mut Vec<&'value (dyn ToSql + Sync)>,
    value: &'value (dyn ToSql + Sync),
) -> String {
    parameters.push(value);
    format!("${}", parameters.len())
}

#[async_trait::async_trait]
impl JwtMappingStore for PostgresJwtMappings {
    async fn create(&self, new: CreateJwtMapping) -> Result<JwtMappingRow, JwtMappingStoreError> {
        let client = self.store.session().await.map_err(session_error)?;
        let parameters: [&(dyn ToSql + Sync); 8] = [
            &new.id,
            &new.jwt_issuer,
            &new.jwt_claim_name,
            &new.jwt_claim_value,
            &new.token,
            &new.description,
            &new.created_by,
            &new.updated_by,
        ];
        let row = client
            .query_one(INSERT_SQL, &parameters)
            .await
            .map_err(classify)?;
        decode_row(&row)
    }

    async fn find_unique(&self, id: &str) -> Result<Option<JwtMappingRow>, JwtMappingStoreError> {
        let client = self.store.session().await.map_err(session_error)?;
        let parameters: [&(dyn ToSql + Sync); 1] = [&id];
        let row = client
            .query_opt(SELECT_ONE_SQL, &parameters)
            .await
            .map_err(classify)?;
        match row.as_ref() {
            Some(stored) => Ok(Some(decode_row(stored)?)),
            None => Ok(None),
        }
    }

    async fn update(
        &self,
        id: &str,
        change: JwtMappingChange,
    ) -> Result<Option<JwtMappingRow>, JwtMappingStoreError> {
        let client = self.store.session().await.map_err(session_error)?;
        let mut parameters: Vec<&(dyn ToSql + Sync)> = Vec::new();
        parameters.push(&id);
        parameters.push(&change.updated_by);
        let mut sql = String::from(
            r#"UPDATE "LiteLLM_JWTKeyMapping" SET "updated_at" = CURRENT_TIMESTAMP, "updated_by" = $2"#,
        );
        if let Some(issuer) = &change.jwt_issuer {
            sql.push_str(", \"jwt_issuer\" = ");
            sql.push_str(&bind(&mut parameters, issuer));
        }
        if let Some(description) = &change.description {
            sql.push_str(", \"description\" = ");
            sql.push_str(&bind(&mut parameters, description));
        }
        if let Some(is_active) = &change.is_active {
            sql.push_str(", \"is_active\" = ");
            sql.push_str(&bind(&mut parameters, is_active));
        }
        if let Some(token) = &change.token {
            sql.push_str(", \"token\" = ");
            sql.push_str(&bind(&mut parameters, token));
        }
        sql.push_str(" WHERE \"id\" = $1 RETURNING \"id\", \"jwt_issuer\", \"jwt_claim_name\", \"jwt_claim_value\", \"token\", \"description\", \"is_active\", \"created_at\", \"updated_at\", \"created_by\", \"updated_by\"");
        let row = client
            .query_opt(&sql, &parameters)
            .await
            .map_err(classify)?;
        match row.as_ref() {
            Some(stored) => Ok(Some(decode_row(stored)?)),
            None => Ok(None),
        }
    }

    async fn delete(&self, id: &str) -> Result<(), JwtMappingStoreError> {
        let client = self.store.session().await.map_err(session_error)?;
        let parameters: [&(dyn ToSql + Sync); 1] = [&id];
        client
            .execute(DELETE_SQL, &parameters)
            .await
            .map_err(classify)?;
        Ok(())
    }

    async fn find_many(
        &self,
        skip: i64,
        take: i64,
    ) -> Result<Vec<JwtMappingRow>, JwtMappingStoreError> {
        let client = self.store.session().await.map_err(session_error)?;
        let parameters: [&(dyn ToSql + Sync); 2] = [&skip, &take];
        let rows = client
            .query(SELECT_PAGE_SQL, &parameters)
            .await
            .map_err(classify)?;
        let mut found = Vec::with_capacity(rows.len());
        for row in &rows {
            found.push(decode_row(row)?);
        }
        Ok(found)
    }

    async fn count(&self) -> Result<i64, JwtMappingStoreError> {
        let client = self.store.session().await.map_err(session_error)?;
        let row = client.query_one(COUNT_SQL, &[]).await.map_err(classify)?;
        row.try_get(0).map_err(JwtMappingStoreError::Row)
    }
}
