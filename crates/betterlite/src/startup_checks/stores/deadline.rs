use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_db::postgres_store::deadline::{deadline_budget, statement_timeout_millis};
use deadpool_postgres::{Client, Transaction};

pub(super) async fn begin_write<'client>(
    client: &'client mut Client,
    operation: &'static str,
    deadline_seconds: f64,
) -> Result<Transaction<'client>, PortError> {
    let limit = deadline_budget(operation, deadline_seconds).map_err(PortError::from_error)?;
    let timeout_ms = statement_timeout_millis(limit);
    let transaction = client.transaction().await.map_err(PortError::from_error)?;
    let timeout = format!("{timeout_ms}ms");
    transaction
        .query_one(
            "SELECT \
                set_config('statement_timeout', CASE \
                    WHEN current_setting('statement_timeout')::interval = interval '0' \
                      OR current_setting('statement_timeout')::interval > $1::text::interval \
                    THEN $1 ELSE current_setting('statement_timeout') END, true), \
                set_config('lock_timeout', CASE \
                    WHEN current_setting('lock_timeout')::interval = interval '0' \
                      OR current_setting('lock_timeout')::interval > $1::text::interval \
                    THEN $1 ELSE current_setting('lock_timeout') END, true)",
            &[&timeout],
        )
        .await
        .map_err(PortError::from_error)?;
    Ok(transaction)
}
