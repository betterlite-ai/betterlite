use std::convert::Infallible;
use std::error::Error as StdError;
use std::fmt;
use std::io;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::key_user_writes::retry::WriteClock;
use betterlite_db::migration_ledger::lock::JitterSource;
use betterlite_db::postgres_store::diagnostics::{DriverError, PoolFailure};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::postgres_store::table_client::StoreTableClient;
use betterlite_db::table_ops::access::CONFIG_ATTRIBUTE;
use betterlite_db::table_ops::rows::RowError;
use betterlite_db::table_ops::{
    ConfigParamInvalidator, FailureSink, InvalidateFuture, TableOps, TableOpsError, TablePorts,
    TableSettings,
};
use betterlite_db::tool_spend::RetryPause;
use betterlite_server_ops::config_param_cache::store::{
    ConfigParamStore as _, TableConfigParamStore,
};
use deadpool_postgres::tokio_postgres::Error as PgError;
use deadpool_postgres::{PoolError, TimeoutType};

pub(super) async fn read_config_param(
    store: &PostgresStore,
    name: &str,
    clock: &dyn WriteClock,
    pause: &dyn RetryPause,
    failures: &dyn FailureSink<Infallible>,
) -> Result<Option<JsonValue>, TableOpsError<Infallible>> {
    let client = StoreTableClient {
        store,
        attributes: &[CONFIG_ATTRIBUTE],
    };
    let database = store
        .pool
        .as_ref()
        .map(|_| WriterPinnedClient::Writer(&client));
    let operations = TableOps {
        database,
        ports: TablePorts {
            clock,
            jitter: &NoJitter,
            pause,
            sink: failures,
            invalidator: &NoInvalidator,
        },
        settings: TableSettings::default(),
    };
    let params = TableConfigParamStore {
        operations: &operations,
    };
    let found = params.find_param(name).await?;
    Ok(found.map(|row| json_value(row.param_value)))
}

#[must_use]
pub(super) fn into_db_error(error: TableOpsError<Infallible>) -> DbError<RowError> {
    match error {
        TableOpsError::NoDbConnected => DbError::NoDbConnected,
        TableOpsError::Database { source } => source,
        TableOpsError::Lookup { source } => match source {},
        TableOpsError::Timeout {
            operation: "acquire",
            ..
        } => DbError::Pool {
            source: PoolFailure {
                driver: PoolError::Timeout(TimeoutType::Wait),
            },
        },
        TableOpsError::Timeout { .. } => DbError::Backend {
            source: DriverError {
                driver: PgError::__private_api_timeout(),
            },
        },
        TableOpsError::Encode { source, .. } => DbError::InvalidRecord {
            source: RowError::Json(source),
        },
        error @ (TableOpsError::MissingAttribute { .. }
        | TableOpsError::MissingField { .. }
        | TableOpsError::WrongType { .. }) => DbError::InvalidRecord {
            source: preserved_row_error(error),
        },
    }
}

// The legacy ConfigRowReader error only carries RowError; keep the table error reachable as the typed source.
fn preserved_row_error(error: TableOpsError<Infallible>) -> RowError {
    let cause = PreservedTableError(error);
    RowError::Json(serde_json::Error::io(io::Error::other(cause)))
}

#[derive(Debug)]
struct PreservedTableError(TableOpsError<Infallible>);

impl fmt::Display for PreservedTableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl StdError for PreservedTableError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.0)
    }
}

fn json_value(data: JsonData) -> JsonValue {
    match data {
        JsonData::Null => JsonValue::Null,
        JsonData::Bool(flag) => JsonValue::Bool(flag),
        JsonData::Number(number) => JsonValue::Number(number),
        JsonData::String(text) => JsonValue::String(text),
        JsonData::Array(items) => JsonValue::Array(items.into_iter().map(json_value).collect()),
        JsonData::Object(fields) => JsonValue::Object(
            fields
                .into_iter()
                .map(|(name, value)| (name, json_value(value)))
                .collect(),
        ),
    }
}

struct NoJitter;

impl JitterSource for NoJitter {
    #[cfg_attr(test, mutants::skip)]
    fn uniform_nanos(&self, _upper_exclusive_nanos: u64) -> u64 {
        0
    }
}

struct NoInvalidator;

impl ConfigParamInvalidator for NoInvalidator {
    #[cfg_attr(test, mutants::skip)]
    fn invalidate_param<'call>(&'call self, _param_name: &'call str) -> InvalidateFuture<'call> {
        Box::pin(async {})
    }
}
