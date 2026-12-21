use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_session_history::{SessionLog, SpendLogQuery};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use tokio_postgres::Row;

mod tests;

pub struct PostgresSessionLogs {
    pub store: PostgresStore,
}

impl SpendLogQuery for PostgresSessionLogs {
    async fn session_logs(
        &self,
        sql: &'static str,
        request_id: &str,
    ) -> Result<Vec<SessionLog>, TableError> {
        let client = self.store.session().await?;
        let rows = client
            .query(sql, &[&request_id])
            .await
            .map_err(|source| TableError::Database(backend(source)))?;
        let mut logs = Vec::with_capacity(rows.len());
        for row in &rows {
            logs.push(session_log(row)?);
        }
        Ok(logs)
    }
}

// request_id is the only other column the session replay keeps
fn session_log(row: &Row) -> Result<SessionLog, TableError> {
    let session_id: Option<String> = row
        .try_get("session_id")
        .map_err(|source| TableError::Database(backend(source)))?;
    let request_id: String = row
        .try_get("request_id")
        .map_err(|source| TableError::Database(backend(source)))?;
    let mut columns = IndexMap::new();
    columns.insert("request_id".to_owned(), Json::Text(request_id));
    Ok(SessionLog {
        session_id,
        proxy_server_request: json_column(row, "proxy_server_request")?,
        metadata: json_column(row, "metadata")?,
        response: json_column(row, "response")?,
        columns,
    })
}

fn json_column(row: &Row, column: &str) -> Result<Option<Json>, TableError> {
    let stored: Option<JsonValue> = row
        .try_get(column)
        .map_err(|source| TableError::Database(backend(source)))?;
    stored
        .map(serde_json::from_value::<Json>)
        .transpose()
        .map_err(TableError::Row)
}
