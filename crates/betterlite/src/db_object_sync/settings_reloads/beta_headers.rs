use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use crate::db_config_overlay::runtime_sink::ProxyLoggingFailureSink;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_db::auxiliary_repository::bindings::ConfigOverrides;
use betterlite_db::auxiliary_repository::repository::TableBinding as _;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::key_user_writes::retry::WriteClock;
use betterlite_db::migration_ledger::lock::JitterSource;
use betterlite_db::postgres_store::diagnostics::{DriverError, PoolFailure};
use betterlite_db::postgres_store::errors::DbError as NativeDbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::postgres_store::table_client::StoreTableClient;
use betterlite_db::reload_schedule::ReloadSchedule;
use betterlite_db::reload_schedule::store::ScheduleDeadlines;
use betterlite_db::table_ops::access::CONFIG_ATTRIBUTE;
use betterlite_db::table_ops::rows::ConfigParamRow;
use betterlite_db::table_ops::{
    ConfigParamInvalidator, FailureFuture, FailureSink, InvalidateFuture, TableFailureEvent,
    TableOps, TableOpsError, TablePorts, TableSettings,
};
use betterlite_db::tool_spend::RetryPause;
use betterlite_server_ops::config_param_cache::store::TableConfigParamStore;
use betterlite_server_ops::periodic_reloads::config_rows::{
    ConfigRowsError, DatabaseReloadConfigRows, ReloadConfigRows,
};
use chrono::{DateTime, Utc};
use deadpool_postgres::Client as PooledClient;
use deadpool_postgres::Transaction as PooledTransaction;
use deadpool_postgres::tokio_postgres::Error as PgError;
use deadpool_postgres::tokio_postgres::error::SqlState;
use tokio::time::timeout;

use super::DatabaseSettingsReloads;
use super::evictor::CacheEvictor;
use crate::deployment_sync::ports::DatabaseHandle;

const CONFIG_ATTRIBUTES: &[&str] = &[CONFIG_ATTRIBUTE, ConfigOverrides::NAME];
const BETA_HEADERS_PARAM: &str = "anthropic_beta_headers_reload_config";
const UPSERT_BETA_HEADERS_SQL: &str = "INSERT INTO \"LiteLLM_Config\" (\"param_name\", \"param_value\") VALUES ($1, $2::text::jsonb) ON CONFLICT (\"param_name\") DO UPDATE SET \"param_value\" = EXCLUDED.\"param_value\"";

#[derive(Default)]
struct ZeroJitter;

impl JitterSource for ZeroJitter {
    fn uniform_nanos(&self, _upper_exclusive_nanos: u64) -> u64 {
        0
    }
}

pub(super) struct ReloadPorts {
    pub(super) clock: Arc<dyn WriteClock>,
    pub(super) pause: Arc<dyn RetryPause>,
    pub(super) settings: TableSettings,
    pub(super) failures: Arc<ProxyLoggingFailureSink>,
}

#[derive(Default)]
struct NoopInvalidator;

impl ConfigParamInvalidator for NoopInvalidator {
    fn invalidate_param<'call>(&'call self, _param_name: &'call str) -> InvalidateFuture<'call> {
        Box::pin(async {})
    }
}

pub(super) struct SilentFailures;

pub(super) static SILENT_FAILURES: SilentFailures = SilentFailures;

impl FailureSink<Infallible> for SilentFailures {
    fn record(&self, _event: TableFailureEvent<'_, Infallible>) -> FailureFuture<'_> {
        Box::pin(async {})
    }
}

pub(super) fn config_client(handle: &DatabaseHandle) -> StoreTableClient<'_> {
    StoreTableClient {
        store: handle.store.as_ref(),
        attributes: CONFIG_ATTRIBUTES,
    }
}

impl ReloadPorts {
    pub(super) fn table_ports<'view>(
        &'view self,
        sink: &'view dyn FailureSink<Infallible>,
    ) -> TablePorts<'view, Infallible> {
        TablePorts {
            clock: self.clock.as_ref(),
            jitter: &ZeroJitter,
            pause: self.pause.as_ref(),
            sink,
            invalidator: &NoopInvalidator,
        }
    }

    pub(super) fn operations<'view, 'store>(
        &'view self,
        client: &'view StoreTableClient<'store>,
        sink: &'view dyn FailureSink<Infallible>,
    ) -> TableOps<'view, StoreTableClient<'store>> {
        TableOps {
            database: Some(WriterPinnedClient::Writer(client)),
            ports: self.table_ports(sink),
            settings: self.settings,
        }
    }
}

impl<Memory: MemoryCacheOps> DatabaseSettingsReloads<Memory> {
    pub async fn reload_beta_headers(&self) {
        let _guard = self.reloader.lock().await;
        let table_client = config_client(&self.handle);
        let operations = self
            .ports
            .operations(&table_client, self.ports.failures.as_ref());
        let view = self.config_view();
        let evictor = CacheEvictor { cache: &view };
        let store = TableConfigParamStore {
            operations: &operations,
        };
        let rows = DatabaseReloadConfigRows {
            client: Some(self.handle.client()),
            evictor: &evictor,
            deadlines: ScheduleDeadlines::default(),
            cache: &view,
            store: &store,
        };
        let bounded = BoundedBetaRows {
            rows,
            store: Arc::clone(&self.handle.store),
            settings: self.ports.settings,
        };
        self.periodic_checks
            .check_beta_headers_reload(&bounded)
            .await;
    }
}

// LiteLLM clears force_reload with one direct upsert, without retries or generic-data failure alerts.
pub(super) struct BoundedBetaRows<Rows> {
    pub(super) rows: Rows,
    pub(super) store: Arc<PostgresStore>,
    pub(super) settings: TableSettings,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum BetaRowError {
    #[error(transparent)]
    Read(#[from] ConfigRowsError<Infallible>),
    #[error("the beta-header reload request could not be cleared: {0}")]
    Write(#[from] TableOpsError<Infallible>),
}

impl<Rows> ReloadConfigRows for BoundedBetaRows<Rows>
where
    Rows: ReloadConfigRows<Error = ConfigRowsError<Infallible>>,
{
    type Error = BetaRowError;

    async fn read_schedule(&self) -> Result<Option<ReloadSchedule>, Self::Error> {
        self.rows.read_schedule().await.map_err(BetaRowError::Read)
    }

    async fn record_run(&self, ran_at: DateTime<Utc>) -> Result<(), Self::Error> {
        self.rows
            .record_run(ran_at)
            .await
            .map_err(BetaRowError::Read)
    }

    async fn read_beta_headers(&self) -> Result<Option<ConfigParamRow>, Self::Error> {
        self.rows
            .read_beta_headers()
            .await
            .map_err(BetaRowError::Read)
    }

    async fn write_beta_headers(&self, value: JsonData) -> Result<(), Self::Error> {
        upsert_beta_headers(self.store.as_ref(), self.settings, &value)
            .await
            .map_err(BetaRowError::Write)
    }

    async fn evict_beta_headers(&self) -> Result<(), Self::Error> {
        self.rows
            .evict_beta_headers()
            .await
            .map_err(BetaRowError::Read)
    }
}

fn encode_beta_headers(value: &JsonData) -> Result<String, TableOpsError<Infallible>> {
    let encoded = match value {
        JsonData::String(text) => text.clone(),
        other @ (JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::Array(_)
        | JsonData::Object(_)) => {
            serde_json::to_string(other).map_err(|source| TableOpsError::Encode {
                column: "param_value",
                source,
            })?
        }
    };
    serde_json::to_string(&JsonData::String(encoded)).map_err(|source| TableOpsError::Encode {
        column: "param_value",
        source,
    })
}

pub(super) async fn statement<Call, Output>(
    operation: &'static str,
    deadline: Duration,
    call: Call,
) -> Result<Output, TableOpsError<Infallible>>
where
    Call: Future<Output = Result<Output, PgError>>,
{
    match timeout(deadline, call).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(driver)) if driver.code() != Some(&SqlState::QUERY_CANCELED) => {
            Err(TableOpsError::from(DriverError { driver }))
        }
        Ok(Err(_)) | Err(_) => Err(TableOpsError::Timeout {
            operation,
            deadline,
        }),
    }
}

// Transaction-local deadlines bound server execution without changing the next borrower's settings.
async fn begin(
    client: &mut PooledClient,
    deadline: Duration,
) -> Result<PooledTransaction<'_>, TableOpsError<Infallible>> {
    let transaction = statement("begin", deadline, client.transaction()).await?;
    // PostgreSQL treats zero as unlimited, so sub-millisecond deadlines round up.
    let milliseconds = deadline
        .as_millis()
        .clamp(1, u128::from(i32::MAX.unsigned_abs()));
    let setting = format!("{milliseconds}ms");
    statement(
        "deadline",
        deadline,
        transaction.query_one(
            "SELECT set_config('statement_timeout', $1, true)",
            &[&setting],
        ),
    )
    .await?;
    Ok(transaction)
}

async fn write_beta_headers(
    client: &mut PooledClient,
    stored: &str,
    deadline: Duration,
) -> Result<(), TableOpsError<Infallible>> {
    let transaction = begin(client, deadline).await?;
    statement(
        "beta-header upsert",
        deadline,
        transaction.execute(UPSERT_BETA_HEADERS_SQL, &[&BETA_HEADERS_PARAM, &stored]),
    )
    .await?;
    statement("commit", deadline, transaction.commit()).await?;
    Ok(())
}

async fn upsert_beta_headers(
    store: &PostgresStore,
    settings: TableSettings,
    value: &JsonData,
) -> Result<(), TableOpsError<Infallible>> {
    let stored = encode_beta_headers(value)?;
    let pool = store.pool.as_ref().ok_or(TableOpsError::NoDbConnected)?;
    let mut client = timeout(settings.acquire_timeout, pool.get())
        .await
        .map_err(|_elapsed| TableOpsError::Timeout {
            operation: "acquire",
            deadline: settings.acquire_timeout,
        })?
        .map_err(|driver| TableOpsError::Database {
            source: NativeDbError::Pool {
                source: PoolFailure { driver },
            },
        })?;
    let outcome = write_beta_headers(&mut client, &stored, settings.query_timeout).await;
    if matches!(outcome, Err(TableOpsError::Timeout { .. })) {
        drop(PooledClient::take(client));
    }
    outcome
}
