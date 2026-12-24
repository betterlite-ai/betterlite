use std::sync::Arc;

use betterlite_db::postgres_store::session::PostgresStore;
use serde::de::DeserializeOwned;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use super::error::WorkflowTableError;
use crate::workflow_runs::store::StoreError;

// Prisma writes DateTime columns as UTC wall time, so each one reads back with its UTC offset
pub(super) const RUN_OBJECT: &str = r#"jsonb_build_object('run_id', r."run_id", 'session_id', r."session_id", 'workflow_type', r."workflow_type", 'status', r."status", 'created_by', r."created_by", 'created_at', r."created_at" AT TIME ZONE 'UTC', 'updated_at', r."updated_at" AT TIME ZONE 'UTC', 'input', r."input", 'output', r."output", 'metadata', r."metadata")"#;

pub(super) const EVENT_OBJECT: &str = r#"jsonb_build_object('event_id', e."event_id", 'run_id', e."run_id", 'event_type', e."event_type", 'step_name', e."step_name", 'sequence_number', e."sequence_number", 'data', e."data", 'created_at', e."created_at" AT TIME ZONE 'UTC')"#;

pub(super) const MESSAGE_OBJECT: &str = r#"jsonb_build_object('message_id', m."message_id", 'run_id', m."run_id", 'role', m."role", 'content', m."content", 'sequence_number', m."sequence_number", 'session_id', m."session_id", 'created_at', m."created_at" AT TIME ZONE 'UTC')"#;

// WorkflowRunRepository, WorkflowEventRepository and WorkflowMessageRepository over the one shared store
pub(super) struct PostgresWorkflows {
    pub(super) store: Arc<PostgresStore>,
}

impl PostgresWorkflows {
    pub(super) async fn rows<Decoded>(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Decoded>, WorkflowTableError>
    where
        Decoded: DeserializeOwned,
    {
        let client = self.store.session().await?;
        let found = client.query(sql, params).await?;
        decode_rows(&found)
    }

    // a run's events or messages, oldest first, at most take of them
    pub(super) async fn run_rows<Decoded>(
        &self,
        object: &str,
        from: &str,
        run_id: &str,
        take: u16,
    ) -> Result<Vec<Decoded>, StoreError>
    where
        Decoded: DeserializeOwned,
    {
        let limit = i64::from(take);
        let sql = format!("SELECT {object}::text{from}");
        Ok(self.rows(&sql, &[&run_id, &limit]).await?)
    }
}

// every statement answers one JSON text column per row
pub(super) fn decode_rows<Decoded>(found: &[Row]) -> Result<Vec<Decoded>, WorkflowTableError>
where
    Decoded: DeserializeOwned,
{
    let mut decoded = Vec::with_capacity(found.len());
    for row in found {
        let text: String = row.try_get(0)?;
        decoded.push(serde_json::from_str(&text).map_err(WorkflowTableError::Row)?);
    }
    Ok(decoded)
}
