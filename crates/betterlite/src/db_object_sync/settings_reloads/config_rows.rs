use std::convert::Infallible;
use std::sync::Arc;

use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::reload_schedule::ReloadSchedule;
use betterlite_db::reload_schedule::store::ScheduleDeadlines;
use betterlite_db::table_ops::TableOpsError;
use betterlite_db::table_ops::rows::ConfigParamRow;
use betterlite_server_ops::config_param_cache::ConfigParamCache;
use betterlite_server_ops::config_param_cache::store::TableConfigParamStore;
use betterlite_server_ops::periodic_reloads::config_rows::{
    ConfigRowsError, DatabaseReloadConfigRows, ReloadConfigRows,
};
use chrono::{DateTime, Utc};

use super::beta_headers::{BoundedBetaRows, ReloadPorts, config_client};
use super::evictor::CacheEvictor;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::BoxFuture;

pub struct ConfigReloadRows<Memory: MemoryCacheOps> {
    pub(crate) handle: DatabaseHandle,
    pub(crate) ports: ReloadPorts,
    pub(crate) config_cache: Arc<DualCache<Memory>>,
    pub(crate) config_ttl_seconds: f64,
}

trait RowsView: Send + Sync {
    fn read_schedule(&self) -> BoxFuture<'_, Result<Option<ReloadSchedule>, BetaRowError>>;

    fn record_run(&self, ran_at: DateTime<Utc>) -> BoxFuture<'_, Result<(), BetaRowError>>;

    fn read_beta_headers(&self) -> BoxFuture<'_, Result<Option<ConfigParamRow>, BetaRowError>>;

    fn write_beta_headers(&self, value: JsonData) -> BoxFuture<'_, Result<(), BetaRowError>>;

    fn evict_beta_headers(&self) -> BoxFuture<'_, Result<(), BetaRowError>>;
}

impl<Rows> RowsView for BoundedBetaRows<Rows>
where
    Rows: ReloadConfigRows<Error = ConfigRowsError<Infallible>>,
{
    fn read_schedule(&self) -> BoxFuture<'_, Result<Option<ReloadSchedule>, BetaRowError>> {
        Box::pin(ReloadConfigRows::read_schedule(self))
    }

    fn record_run(&self, ran_at: DateTime<Utc>) -> BoxFuture<'_, Result<(), BetaRowError>> {
        Box::pin(ReloadConfigRows::record_run(self, ran_at))
    }

    fn read_beta_headers(&self) -> BoxFuture<'_, Result<Option<ConfigParamRow>, BetaRowError>> {
        Box::pin(ReloadConfigRows::read_beta_headers(self))
    }

    fn write_beta_headers(&self, value: JsonData) -> BoxFuture<'_, Result<(), BetaRowError>> {
        Box::pin(ReloadConfigRows::write_beta_headers(self, value))
    }

    fn evict_beta_headers(&self) -> BoxFuture<'_, Result<(), BetaRowError>> {
        Box::pin(ReloadConfigRows::evict_beta_headers(self))
    }
}

trait RowOperation: Send {
    type Output: Send + 'static;

    fn run(self, rows: &dyn RowsView) -> BoxFuture<'_, Result<Self::Output, BetaRowError>>;
}

struct ReadSchedule;

impl RowOperation for ReadSchedule {
    type Output = Option<ReloadSchedule>;

    fn run(self, rows: &dyn RowsView) -> BoxFuture<'_, Result<Self::Output, BetaRowError>> {
        rows.read_schedule()
    }
}

struct RecordRun(DateTime<Utc>);

impl RowOperation for RecordRun {
    type Output = ();

    fn run(self, rows: &dyn RowsView) -> BoxFuture<'_, Result<Self::Output, BetaRowError>> {
        rows.record_run(self.0)
    }
}

struct ReadBetaHeaders;

impl RowOperation for ReadBetaHeaders {
    type Output = Option<ConfigParamRow>;

    fn run(self, rows: &dyn RowsView) -> BoxFuture<'_, Result<Self::Output, BetaRowError>> {
        rows.read_beta_headers()
    }
}

struct WriteBetaHeaders(JsonData);

impl RowOperation for WriteBetaHeaders {
    type Output = ();

    fn run(self, rows: &dyn RowsView) -> BoxFuture<'_, Result<Self::Output, BetaRowError>> {
        rows.write_beta_headers(self.0)
    }
}

struct EvictBetaHeaders;

impl RowOperation for EvictBetaHeaders {
    type Output = ();

    fn run(self, rows: &dyn RowsView) -> BoxFuture<'_, Result<Self::Output, BetaRowError>> {
        rows.evict_beta_headers()
    }
}

impl<Memory: MemoryCacheOps> ConfigReloadRows<Memory> {
    // The rows borrow the table client, operations, cache view and evictor built for one call.
    async fn with_rows<Operation>(
        &self,
        operation: Operation,
    ) -> Result<Operation::Output, BetaRowError>
    where
        Operation: RowOperation,
    {
        let table_client = config_client(&self.handle);
        let operations = self
            .ports
            .operations(&table_client, self.ports.failures.as_ref());
        let view = ConfigParamCache {
            cache: self.config_cache.as_ref(),
            ttl_seconds: self.config_ttl_seconds,
        };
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
        let rows_view: &dyn RowsView = &bounded;
        operation.run(rows_view).await
    }
}

impl<Memory: MemoryCacheOps> ReloadConfigRows for ConfigReloadRows<Memory> {
    type Error = BetaRowError;

    async fn read_schedule(&self) -> Result<Option<ReloadSchedule>, BetaRowError> {
        self.with_rows(ReadSchedule).await
    }

    async fn record_run(&self, ran_at: DateTime<Utc>) -> Result<(), BetaRowError> {
        self.with_rows(RecordRun(ran_at)).await
    }

    async fn read_beta_headers(&self) -> Result<Option<ConfigParamRow>, BetaRowError> {
        self.with_rows(ReadBetaHeaders).await
    }

    async fn write_beta_headers(&self, value: JsonData) -> Result<(), BetaRowError> {
        self.with_rows(WriteBetaHeaders(value)).await
    }

    async fn evict_beta_headers(&self) -> Result<(), BetaRowError> {
        self.with_rows(EvictBetaHeaders).await
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BetaRowError {
    #[error(transparent)]
    Read(#[from] ConfigRowsError<Infallible>),
    #[error("the beta-header reload request could not be cleared: {0}")]
    Write(#[from] TableOpsError<Infallible>),
}
