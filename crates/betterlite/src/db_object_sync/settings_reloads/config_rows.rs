use std::convert::Infallible;
use std::sync::Arc;

use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::reload_schedule::ReloadSchedule;
use betterlite_db::reload_schedule::evictor::ConfigParamEvictor;
use betterlite_db::reload_schedule::store::{
    ReloadScheduleError, ScheduleDeadlines, clear_reload_interval, record_manual_reload,
    write_reload_interval,
};
use betterlite_db::resource_repository::config::{ConfigError, ConfigRepository};
use betterlite_db::table_ops::TableOpsError;
use betterlite_db::table_ops::rows::ConfigParamRow;
use betterlite_redis::config_sync::table_actions::TableActions as _;
use betterlite_server_ops::config_param_cache::ConfigParamCache;
use betterlite_server_ops::config_param_cache::store::TableConfigParamStore;
use betterlite_server_ops::periodic_reloads::config_rows::{
    ConfigRowsError, DatabaseReloadConfigRows, ReloadConfigRows,
};
use betterlite_server_ops::reload_routes::beta_config::BETA_RELOAD_CONFIG_PARAM_NAME;
use betterlite_server_ops::reload_routes::ports::{
    ReloadConfigStore, ReloadStoreError, StoreFuture,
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

impl<Memory: MemoryCacheOps> ConfigReloadRows<Memory> {
    // The rows borrow the table client, operations, cache view and evictor built for one call.
    async fn with_rows<ResultValue, Operation>(
        &self,
        operation: Operation,
    ) -> Result<ResultValue, BetaRowError>
    where
        ResultValue: Send + 'static,
        Operation: Send
            + for<'rows> FnOnce(
                &'rows dyn RowsView,
            ) -> BoxFuture<'rows, Result<ResultValue, BetaRowError>>,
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
        operation(rows_view).await
    }
}

impl<Memory: MemoryCacheOps> ReloadConfigRows for ConfigReloadRows<Memory> {
    type Error = BetaRowError;

    async fn read_schedule(&self) -> Result<Option<ReloadSchedule>, BetaRowError> {
        self.with_rows(|rows| rows.read_schedule()).await
    }

    async fn record_run(&self, ran_at: DateTime<Utc>) -> Result<(), BetaRowError> {
        self.with_rows(|rows| rows.record_run(ran_at)).await
    }

    async fn read_beta_headers(&self) -> Result<Option<ConfigParamRow>, BetaRowError> {
        self.with_rows(|rows| rows.read_beta_headers()).await
    }

    async fn write_beta_headers(&self, value: JsonData) -> Result<(), BetaRowError> {
        self.with_rows(|rows| rows.write_beta_headers(value)).await
    }

    async fn evict_beta_headers(&self) -> Result<(), BetaRowError> {
        self.with_rows(|rows| rows.evict_beta_headers()).await
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BetaRowError {
    #[error(transparent)]
    Read(#[from] ConfigRowsError<Infallible>),
    #[error("the beta-header reload request could not be cleared: {0}")]
    Write(#[from] TableOpsError<Infallible>),
}

impl<Memory: MemoryCacheOps> ConfigReloadRows<Memory> {
    // the schedule helpers evict through the same cache view the timer's rows read
    async fn with_evictor<ResultValue, Operation>(
        &self,
        operation: Operation,
    ) -> Result<ResultValue, ReloadStoreError>
    where
        ResultValue: Send + 'static,
        Operation: Send
            + for<'call> FnOnce(
                PrismaClient<'call>,
                &'call dyn ConfigParamEvictor,
            )
                -> BoxFuture<'call, Result<ResultValue, ReloadScheduleError>>,
    {
        let view = ConfigParamCache {
            cache: self.config_cache.as_ref(),
            ttl_seconds: self.config_ttl_seconds,
        };
        let evictor = CacheEvictor { cache: &view };
        operation(self.handle.client(), &evictor)
            .await
            .map_err(ReloadStoreError::Schedule)
    }

    async fn delete_beta_row(&self) -> Result<(), ReloadStoreError> {
        let repository = ConfigRepository::new(Some(self.handle.client()), false);
        let table = repository.table().map_err(ConfigError::Database)?;
        // Prisma's delete answers None for a missing row, so a second cancel still succeeds
        table
            .delete(BETA_RELOAD_CONFIG_PARAM_NAME.to_owned())
            .await
            .map_err(ConfigError::Table)?;
        Ok(())
    }
}

// the reload routes write the same LiteLLM_Config rows, through the same cache, as the timer's checks
impl<Memory: MemoryCacheOps> ReloadConfigStore for ConfigReloadRows<Memory> {
    fn read_schedule(&self) -> StoreFuture<'_, Option<ReloadSchedule>> {
        Box::pin(async move {
            self.with_rows(|rows| rows.read_schedule())
                .await
                .map_err(ReloadStoreError::from)
        })
    }

    fn write_interval(&self, interval_hours: u32) -> StoreFuture<'_, ()> {
        Box::pin(self.with_evictor(move |client, evictor| {
            Box::pin(write_reload_interval(
                Some(client),
                evictor,
                interval_hours,
                ScheduleDeadlines::default(),
            ))
        }))
    }

    fn clear_interval(&self) -> StoreFuture<'_, ()> {
        Box::pin(self.with_evictor(|client, evictor| {
            Box::pin(clear_reload_interval(
                Some(client),
                evictor,
                ScheduleDeadlines::default(),
            ))
        }))
    }

    fn record_manual_reload(&self, ran_at: DateTime<Utc>) -> StoreFuture<'_, u32> {
        Box::pin(self.with_evictor(move |client, evictor| {
            Box::pin(record_manual_reload(
                Some(client),
                evictor,
                ran_at,
                ScheduleDeadlines::default(),
            ))
        }))
    }

    fn read_beta_config(&self) -> StoreFuture<'_, Option<JsonData>> {
        Box::pin(async move {
            self.with_rows(|rows| rows.read_beta_headers())
                .await
                .map(|row| {
                    row.map(|stored| stored.param_value)
                        .filter(|value| !matches!(value, JsonData::Null))
                })
                .map_err(ReloadStoreError::from)
        })
    }

    fn write_beta_config(&self, value: JsonData) -> StoreFuture<'_, ()> {
        Box::pin(async move {
            self.with_rows(|rows| rows.write_beta_headers(value))
                .await
                .map_err(ReloadStoreError::from)
        })
    }

    fn delete_beta_config(&self) -> StoreFuture<'_, ()> {
        Box::pin(self.delete_beta_row())
    }

    fn invalidate_beta_config(&self) -> StoreFuture<'_, ()> {
        Box::pin(async move {
            self.with_rows(|rows| rows.evict_beta_headers())
                .await
                .map_err(ReloadStoreError::from)
        })
    }
}

impl From<BetaRowError> for ReloadStoreError {
    fn from(error: BetaRowError) -> Self {
        match error {
            BetaRowError::Read(source) => Self::Rows(source),
            BetaRowError::Write(source) => Self::Write(source),
        }
    }
}
