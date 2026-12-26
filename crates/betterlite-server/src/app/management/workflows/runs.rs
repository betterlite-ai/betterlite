use async_trait::async_trait;
use betterlite_db::auxiliary_repository::bindings::{WorkflowEvent, WorkflowMessage, WorkflowRun};
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use super::error::WorkflowTableError;
use super::rows::{EVENT_OBJECT, PostgresWorkflows, RUN_OBJECT, rows};
use crate::workflow_runs::models::{
    RunCreateData, RunUpdateData, RunWhere, SequenceRow, SequenceTable, StatusFilter,
    WorkflowRunRow,
};
use crate::workflow_runs::store::{StoreError, WorkflowRunStore};

// Prisma fills both uuid() defaults and both timestamps itself; the table has no default for updated_at
const CREATE_SQL: &str = r#"INSERT INTO "LiteLLM_WorkflowRun" AS r ("run_id", "session_id", "workflow_type", "created_by", "input", "metadata", "created_at", "updated_at") VALUES ($1, $2, $3, $4, $5::text::jsonb, $6::text::jsonb, now() AT TIME ZONE 'UTC', now() AT TIME ZONE 'UTC') RETURNING "#;

// an absent filter matches every row, and one status is the same set as a one-element in-list
const FIND_MANY_SQL: &str = r#" FROM "LiteLLM_WorkflowRun" AS r WHERE ($1::text IS NULL OR r."workflow_type" = $1::text) AND ($2::text[] IS NULL OR r."status" = ANY($2::text[])) AND ($3::text IS NULL OR r."created_by" = $3::text) ORDER BY r."created_at" DESC LIMIT $4"#;

const FIND_UNIQUE_SQL: &str = r#" FROM "LiteLLM_WorkflowRun" AS r WHERE r."run_id" = $1"#;

const LATEST_EVENT_SQL: &str = r#" FROM "LiteLLM_WorkflowEvent" AS latest WHERE latest."run_id" = r."run_id" ORDER BY latest."sequence_number" DESC LIMIT 1) AS entry"#;

// @updatedAt is Prisma's own write, so every update sets updated_at
const UPDATE_SQL: &str = r#"UPDATE "LiteLLM_WorkflowRun" AS r SET "status" = COALESCE($2::text, r."status"), "output" = COALESCE($3::text::jsonb, r."output"), "metadata" = COALESCE($4::text::jsonb, r."metadata"), "updated_at" = now() AT TIME ZONE 'UTC' WHERE r."run_id" = $1 RETURNING "#;

const EVENT_SEQUENCE_SQL: &str = r#"SELECT "sequence_number" FROM "LiteLLM_WorkflowEvent" WHERE "run_id" = $1 ORDER BY "sequence_number" DESC LIMIT 1"#;

const MESSAGE_SEQUENCE_SQL: &str = r#"SELECT "sequence_number" FROM "LiteLLM_WorkflowMessage" WHERE "run_id" = $1 ORDER BY "sequence_number" DESC LIMIT 1"#;

#[async_trait]
impl WorkflowRunStore for PostgresWorkflows {
    async fn create(&self, data: &RunCreateData) -> Result<WorkflowRunRow, StoreError> {
        let run_id = Uuid::new_v4().to_string();
        let session_id = Uuid::new_v4().to_string();
        let params: [&(dyn ToSql + Sync); 6] = [
            &run_id,
            &session_id,
            &data.workflow_type,
            &data.created_by,
            &data.input,
            &data.metadata,
        ];
        let sql = format!("{CREATE_SQL}{RUN_OBJECT}::text");
        let mut created: Vec<WorkflowRunRow> =
            rows(self.access(WorkflowRun)?.write, &sql, &params).await?;
        Ok(created.pop().ok_or(WorkflowTableError::MissingRow)?)
    }

    async fn find_many(
        &self,
        filter: &RunWhere,
        take: u8,
    ) -> Result<Vec<WorkflowRunRow>, StoreError> {
        let statuses = filter.status.as_ref().map(|status| match status {
            StatusFilter::Equals(single) => vec![single.clone()],
            StatusFilter::In(several) => several.clone(),
        });
        let limit = i64::from(take);
        let params: [&(dyn ToSql + Sync); 4] =
            [&filter.workflow_type, &statuses, &filter.created_by, &limit];
        let sql = format!("SELECT {RUN_OBJECT}::text{FIND_MANY_SQL}");
        Ok(rows(self.access(WorkflowRun)?.read, &sql, &params).await?)
    }

    async fn find_unique(&self, run_id: &str) -> Result<Option<WorkflowRunRow>, StoreError> {
        let sql = format!("SELECT {RUN_OBJECT}::text{FIND_UNIQUE_SQL}");
        let mut found: Vec<WorkflowRunRow> =
            rows(self.access(WorkflowRun)?.read, &sql, &[&run_id]).await?;
        Ok(found.pop())
    }

    // include={"events": {"order_by": {"sequence_number": "desc"}, "take": 1}}
    async fn find_unique_with_latest_event(
        &self,
        run_id: &str,
    ) -> Result<Option<WorkflowRunRow>, StoreError> {
        let sql = format!(
            "SELECT ({RUN_OBJECT} || jsonb_build_object('events', (SELECT COALESCE(jsonb_agg({EVENT_OBJECT}), '[]'::jsonb) FROM (SELECT *{LATEST_EVENT_SQL})))::text{FIND_UNIQUE_SQL}"
        );
        let mut found: Vec<WorkflowRunRow> =
            rows(self.access(WorkflowRun)?.read, &sql, &[&run_id]).await?;
        Ok(found.pop())
    }

    async fn update(
        &self,
        run_id: &str,
        data: &RunUpdateData,
    ) -> Result<Option<WorkflowRunRow>, StoreError> {
        let status = data.status.as_ref().map(ToString::to_string);
        let params: [&(dyn ToSql + Sync); 4] = [&run_id, &status, &data.output, &data.metadata];
        let sql = format!("{UPDATE_SQL}{RUN_OBJECT}::text");
        let mut updated: Vec<WorkflowRunRow> =
            rows(self.access(WorkflowRun)?.write, &sql, &params).await?;
        Ok(updated.pop())
    }

    async fn latest_sequence(
        &self,
        run_id: &str,
        table: SequenceTable,
    ) -> Result<Option<SequenceRow>, StoreError> {
        let (access, sql) = match table {
            SequenceTable::Events => (self.access(WorkflowEvent)?, EVENT_SEQUENCE_SQL),
            SequenceTable::Messages => (self.access(WorkflowMessage)?, MESSAGE_SEQUENCE_SQL),
        };
        let client = access
            .read
            .session()
            .await
            .map_err(WorkflowTableError::Database)?;
        let found = client
            .query_opt(sql, &[&run_id])
            .await
            .map_err(WorkflowTableError::Query)?;
        let Some(row) = found else {
            return Ok(None);
        };
        let sequence_number: i32 = row.try_get(0).map_err(WorkflowTableError::Query)?;
        Ok(Some(SequenceRow { sequence_number }))
    }
}
