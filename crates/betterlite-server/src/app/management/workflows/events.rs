use async_trait::async_trait;
use betterlite_db::postgres_store::session::DbSession;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use super::error::WorkflowTableError;
use super::rows::{EVENT_OBJECT, MESSAGE_OBJECT, PostgresWorkflows, decode_rows};
use crate::workflow_events::models::{EventCreateData, MessageCreateData};
use crate::workflow_events::store::{WorkflowEventStore, WriteError};
use crate::workflow_runs::models::{WorkflowEventRow, WorkflowMessageRow, WorkflowRunStatus};
use crate::workflow_runs::store::StoreError;

const INSERT_EVENT_SQL: &str = r#"INSERT INTO "LiteLLM_WorkflowEvent" AS e ("event_id", "run_id", "event_type", "step_name", "sequence_number", "data", "created_at") VALUES ($1, $2, $3, $4, $5, $6::text::jsonb, now() AT TIME ZONE 'UTC') RETURNING "#;

const INSERT_MESSAGE_SQL: &str = r#"INSERT INTO "LiteLLM_WorkflowMessage" AS m ("message_id", "run_id", "role", "content", "sequence_number", "session_id", "created_at") VALUES ($1, $2, $3, $4, $5, $6, now() AT TIME ZONE 'UTC') RETURNING "#;

const RUN_STATUS_SQL: &str = r#"UPDATE "LiteLLM_WorkflowRun" SET "status" = $2, "updated_at" = now() AT TIME ZONE 'UTC' WHERE "run_id" = $1"#;

const EVENTS_SQL: &str = r#" FROM "LiteLLM_WorkflowEvent" AS e WHERE e."run_id" = $1 ORDER BY e."sequence_number" ASC LIMIT $2"#;

const MESSAGES_SQL: &str = r#" FROM "LiteLLM_WorkflowMessage" AS m WHERE m."run_id" = $1 ORDER BY m."sequence_number" ASC LIMIT $2"#;

// the (run_id, sequence_number) unique index refuses a number a concurrent append committed first
fn insert_failure(source: tokio_postgres::Error) -> WorkflowTableError {
    if source.code() == Some(&SqlState::UNIQUE_VIOLATION) {
        WorkflowTableError::SequenceTaken(source)
    } else {
        WorkflowTableError::Query(source)
    }
}

// the event row of the transaction, numbered by the sequence the handler read before it began
async fn insert_event(
    transaction: &DbSession<'_>,
    data: &EventCreateData,
) -> Result<WorkflowEventRow, WorkflowTableError> {
    let event_id = Uuid::new_v4().to_string();
    let params: [&(dyn ToSql + Sync); 6] = [
        &event_id,
        &data.run_id,
        &data.event_type,
        &data.step_name,
        &data.sequence_number,
        &data.data,
    ];
    let sql = format!("{INSERT_EVENT_SQL}{EVENT_OBJECT}::text");
    let inserted = transaction
        .query(&sql, &params)
        .await
        .map_err(insert_failure)?;
    let mut events: Vec<WorkflowEventRow> = decode_rows(&inserted)?;
    events.pop().ok_or(WorkflowTableError::MissingRow)
}

#[async_trait]
impl WorkflowEventStore for PostgresWorkflows {
    // prisma_client.db.tx(): the event insert and the status update commit together or not at all
    async fn append_event(
        &self,
        data: &EventCreateData,
        new_status: Option<WorkflowRunStatus>,
    ) -> Result<WorkflowEventRow, WriteError> {
        let mut client = self
            .store
            .session()
            .await
            .map_err(WorkflowTableError::Database)?;
        let transaction = client
            .transaction()
            .await
            .map_err(WorkflowTableError::Query)?;
        let event = insert_event(&transaction, data).await?;
        if let Some(status) = new_status {
            let status_text = status.to_string();
            transaction
                .execute(RUN_STATUS_SQL, &[&data.run_id, &status_text])
                .await
                .map_err(WorkflowTableError::Query)?;
        }
        transaction
            .commit()
            .await
            .map_err(WorkflowTableError::Query)?;
        Ok(event)
    }

    async fn append_message(
        &self,
        data: &MessageCreateData,
    ) -> Result<WorkflowMessageRow, WriteError> {
        let client = self
            .store
            .session()
            .await
            .map_err(WorkflowTableError::Database)?;
        let message_id = Uuid::new_v4().to_string();
        let params: [&(dyn ToSql + Sync); 6] = [
            &message_id,
            &data.run_id,
            &data.role,
            &data.content,
            &data.sequence_number,
            &data.session_id,
        ];
        let sql = format!("{INSERT_MESSAGE_SQL}{MESSAGE_OBJECT}::text");
        let inserted = client.query(&sql, &params).await.map_err(insert_failure)?;
        let mut messages: Vec<WorkflowMessageRow> = decode_rows(&inserted)?;
        Ok(messages.pop().ok_or(WorkflowTableError::MissingRow)?)
    }

    async fn events_for_run(
        &self,
        run_id: &str,
        take: u16,
    ) -> Result<Vec<WorkflowEventRow>, StoreError> {
        let limit = i64::from(take);
        let sql = format!("SELECT {EVENT_OBJECT}::text{EVENTS_SQL}");
        Ok(self.rows(&sql, &[&run_id, &limit]).await?)
    }

    async fn messages_for_run(
        &self,
        run_id: &str,
        take: u16,
    ) -> Result<Vec<WorkflowMessageRow>, StoreError> {
        let limit = i64::from(take);
        let sql = format!("SELECT {MESSAGE_OBJECT}::text{MESSAGES_SQL}");
        Ok(self.rows(&sql, &[&run_id, &limit]).await?)
    }
}
