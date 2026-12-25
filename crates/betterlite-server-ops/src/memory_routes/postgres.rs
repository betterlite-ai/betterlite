use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamQueryError, TeamRepository};
use betterlite_db::team_rows::team::TeamBase;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use super::table::{MemoryChanges, MemoryPage, MemoryTable, NewMemory};
use super::where_sql::render;
use crate::memory_records::access::TeamRows;
use crate::memory_records::filter::MemoryWhere;
use crate::memory_records::models::MemoryRow;
use crate::memory_records::store::{MemoryLookupError, MemoryRows};

const SELECT_SQL: &str = r#"SELECT row_to_json(m)::text FROM "LiteLLM_MemoryTable" AS m"#;

const COUNT_SQL: &str = r#"SELECT count(*) FROM "LiteLLM_MemoryTable""#;

// Prisma fills the uuid() default itself, so the table has no column default for memory_id
const INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_MemoryTable" AS m ("memory_id", "key", "value", "metadata", "user_id", "team_id", "created_by", "updated_by") VALUES ($1, $2, $3, $4::text::jsonb, $5, $6, $7, $7) RETURNING row_to_json(m)::text"#;

// @updatedAt is Prisma's own write, so the update sets updated_at itself
const UPDATE_SQL: &str = r#"UPDATE "LiteLLM_MemoryTable" AS m SET "value" = COALESCE($2::text, m."value"), "metadata" = CASE WHEN $3::text IS NULL THEN m."metadata" ELSE $3::text::jsonb END, "updated_by" = $4, "updated_at" = now() AT TIME ZONE 'UTC' WHERE m."memory_id" = $1 RETURNING row_to_json(m)::text"#;

const DELETE_SQL: &str = r#"DELETE FROM "LiteLLM_MemoryTable" AS m WHERE m."memory_id" = $1 RETURNING row_to_json(m)::text"#;

// MemoryRepository(prisma_client).table and the TeamRepository read of the write check, over one store
pub struct PostgresMemory {
    pub store: PostgresStore,
}

impl PostgresMemory {
    // every statement but the count answers its rows as row_to_json text
    async fn rows(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<MemoryRow>, TableError> {
        let client = self.store.session().await?;
        let found = client
            .query(sql, params)
            .await
            .map_err(|source| TableError::Database(backend(source)))?;
        let mut rows = Vec::with_capacity(found.len());
        for row in &found {
            let text: String = row
                .try_get(0)
                .map_err(|source| TableError::Database(backend(source)))?;
            rows.push(serde_json::from_str(&text).map_err(TableError::Row)?);
        }
        Ok(rows)
    }
}

fn bound(values: &[String]) -> Vec<&(dyn ToSql + Sync)> {
    let mut params: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(values.len());
    for value in values {
        params.push(value);
    }
    params
}

// no filter is find_many without a where, every row of the table
fn where_clause(filter: Option<&MemoryWhere>) -> (String, Vec<String>) {
    let mut values = Vec::new();
    let Some(found) = filter else {
        return (String::new(), values);
    };
    let clause = format!(" WHERE {}", render(found, &mut values));
    (clause, values)
}

#[async_trait]
impl MemoryRows for PostgresMemory {
    async fn newest_memory_row(
        &self,
        filter: &MemoryWhere,
    ) -> Result<Option<MemoryRow>, MemoryLookupError> {
        let page = MemoryPage { skip: 0, take: 1 };
        let mut rows = self.find_page(Some(filter), page).await?;
        Ok(rows.pop())
    }
}

#[async_trait]
impl MemoryTable for PostgresMemory {
    async fn create(&self, row: &NewMemory) -> Result<MemoryRow, TableError> {
        let memory_id = Uuid::new_v4().to_string();
        let params: [&(dyn ToSql + Sync); 7] = [
            &memory_id,
            &row.key,
            &row.value,
            &row.metadata,
            &row.user_id,
            &row.team_id,
            &row.author,
        ];
        let mut created = self.rows(INSERT_SQL, &params).await?;
        created.pop().ok_or(TableError::MissingRow)
    }

    async fn count(&self, filter: Option<&MemoryWhere>) -> Result<i64, TableError> {
        let (clause, values) = where_clause(filter);
        let sql = format!("{COUNT_SQL}{clause}");
        let client = self.store.session().await?;
        let total = client
            .query_one(&sql, &bound(&values))
            .await
            .map_err(|source| TableError::Database(backend(source)))?;
        total
            .try_get(0)
            .map_err(|source| TableError::Database(backend(source)))
    }

    async fn find_page(
        &self,
        filter: Option<&MemoryWhere>,
        page: MemoryPage,
    ) -> Result<Vec<MemoryRow>, TableError> {
        let (clause, values) = where_clause(filter);
        // skip and take are integers the route computed, so they go into the text without a parameter
        let sql = format!(
            "{SELECT_SQL}{clause} ORDER BY m.\"updated_at\" DESC OFFSET {} LIMIT {}",
            page.skip, page.take
        );
        self.rows(&sql, &bound(&values)).await
    }

    async fn update(
        &self,
        memory_id: &str,
        changes: &MemoryChanges,
    ) -> Result<Option<MemoryRow>, TableError> {
        let params: [&(dyn ToSql + Sync); 4] = [
            &memory_id,
            &changes.value,
            &changes.metadata,
            &changes.updated_by,
        ];
        let mut updated = self.rows(UPDATE_SQL, &params).await?;
        Ok(updated.pop())
    }

    async fn delete(&self, memory_id: &str) -> Result<Option<MemoryRow>, TableError> {
        let mut deleted = self.rows(DELETE_SQL, &[&memory_id]).await?;
        Ok(deleted.pop())
    }
}

#[async_trait]
impl TeamRows for PostgresMemory {
    // memory_endpoints.py reads the team through TeamRepository's reader, as TeamRows does for a repository
    async fn find_team(&self, team_id: &str) -> Result<Option<TeamBase<String>>, TeamQueryError> {
        let teams = TeamRepository {
            database: TeamDatabase {
                db: &self.store,
                writer_db: &self.store,
            },
            use_writer: false,
        };
        teams.find_team(team_id).await
    }
}
