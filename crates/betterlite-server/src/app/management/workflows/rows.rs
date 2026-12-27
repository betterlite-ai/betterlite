use std::sync::Arc;

use betterlite_db::auxiliary_repository::bindings::{WorkflowEvent, WorkflowMessage};
use betterlite_db::auxiliary_repository::repository::{
    PrismaTableRepository, TableAccess, TableBinding, TableError,
};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_redis::config_sync::publish::PublishChange;
use serde::de::DeserializeOwned;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use super::error::WorkflowTableError;
use crate::workflow_runs::models::{WorkflowEventRow, WorkflowMessageRow};
use crate::workflow_runs::store::StoreError;

// Prisma writes DateTime columns as UTC wall time, so each one reads back with its UTC offset
pub(super) const RUN_OBJECT: &str = r#"jsonb_build_object('run_id', r."run_id", 'session_id', r."session_id", 'workflow_type', r."workflow_type", 'status', r."status", 'created_by', r."created_by", 'created_at', r."created_at" AT TIME ZONE 'UTC', 'updated_at', r."updated_at" AT TIME ZONE 'UTC', 'input', r."input", 'output', r."output", 'metadata', r."metadata")"#;

pub(super) const EVENT_OBJECT: &str = r#"jsonb_build_object('event_id', entry."event_id", 'run_id', entry."run_id", 'event_type', entry."event_type", 'step_name', entry."step_name", 'sequence_number', entry."sequence_number", 'data', entry."data", 'created_at', entry."created_at" AT TIME ZONE 'UTC')"#;

pub(super) const MESSAGE_OBJECT: &str = r#"jsonb_build_object('message_id', entry."message_id", 'run_id', entry."run_id", 'role', entry."role", 'content', entry."content", 'sequence_number', entry."sequence_number", 'session_id', entry."session_id", 'created_at', entry."created_at" AT TIME ZONE 'UTC')"#;

pub(super) trait HistoryTable: TableBinding {
    type Row: DeserializeOwned;
    const OBJECT: &'static str;
}

impl HistoryTable for WorkflowEvent {
    type Row = WorkflowEventRow;
    const OBJECT: &'static str = EVENT_OBJECT;
}

impl HistoryTable for WorkflowMessage {
    type Row = WorkflowMessageRow;
    const OBJECT: &'static str = MESSAGE_OBJECT;
}

pub(super) struct PostgresWorkflows {
    pub(super) stores: RoutedStores,
    pub(super) publish: PublishChange<TableError>,
}

impl PostgresWorkflows {
    pub(super) fn access<Table>(&self, table: Table) -> Result<TableAccess<'_>, WorkflowTableError>
    where
        Table: TableBinding,
    {
        PrismaTableRepository::new(Some(self.stores.client()), Arc::clone(&self.publish), table)
            .access()
            .map_err(WorkflowTableError::Database)
    }

    pub(super) async fn run_rows<Table>(
        &self,
        table: Table,
        run_id: &str,
        take: u16,
    ) -> Result<Vec<Table::Row>, StoreError>
    where
        Table: HistoryTable,
    {
        let limit = i64::from(take);
        let name = Table::TABLE;
        let object = Table::OBJECT;
        let sql = format!(
            r#"SELECT {object}::text FROM "{name}" AS entry WHERE entry.run_id = $1 ORDER BY entry.sequence_number ASC LIMIT $2"#
        );
        Ok(rows(self.access(table)?.read, &sql, &[&run_id, &limit]).await?)
    }
}

pub(super) async fn rows<Decoded>(
    store: &PostgresStore,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Vec<Decoded>, WorkflowTableError>
where
    Decoded: DeserializeOwned,
{
    let client = store.session().await?;
    let found = client.query(sql, params).await?;
    decode_rows(&found)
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
