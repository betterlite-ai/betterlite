use std::convert::Infallible;
use std::sync::Arc;

use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::migration_ledger::lock::JitterSource;
use betterlite_db::postgres_store::table_client::StoreTableClient;
use betterlite_db::reload_schedule::store::ScheduleDeadlines;
use betterlite_db::table_ops::access::CONFIG_ATTRIBUTE;
use betterlite_db::table_ops::{
    ConfigParamInvalidator, FailureFuture, FailureSink, InvalidateFuture, TableFailureEvent,
    TableOps, TablePorts, TableSettings,
};
use betterlite_db::tool_spend::TokioPause;
use betterlite_server_ops::config_param_cache::ConfigParamCache;
use betterlite_server_ops::config_param_cache::store::TableConfigParamStore;
use betterlite_server_ops::periodic_reloads::PeriodicReloadChecks;
use betterlite_server_ops::periodic_reloads::config_rows::DatabaseReloadConfigRows;
use betterlite_server_ops::periodic_reloads::sources::ReloadSources;
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;

use super::evictor::CacheEvictor;
use crate::deployment_sync::ports::DatabaseHandle;

const CONFIG_ATTRIBUTES: &[&str] = &[CONFIG_ATTRIBUTE];

#[derive(Default)]
struct ZeroJitter;

impl JitterSource for ZeroJitter {
    fn uniform_nanos(&self, _upper_exclusive_nanos: u64) -> u64 {
        0
    }
}

#[derive(Default)]
struct SilentSink;

impl FailureSink<Infallible> for SilentSink {
    fn record(&self, _event: TableFailureEvent<'_, Infallible>) -> FailureFuture<'_> {
        Box::pin(async {})
    }
}

#[derive(Default)]
struct NoopInvalidator;

impl ConfigParamInvalidator for NoopInvalidator {
    fn invalidate_param<'call>(&'call self, _param_name: &'call str) -> InvalidateFuture<'call> {
        Box::pin(async {})
    }
}

#[derive(Default)]
pub(super) struct ReloadPorts {
    clock: SystemWriteClock,
    jitter: ZeroJitter,
    pause: TokioPause,
    sink: SilentSink,
    invalidator: NoopInvalidator,
}

impl ReloadPorts {
    pub(super) const fn table_ports(&self) -> TablePorts<'_, Infallible> {
        TablePorts {
            clock: &self.clock,
            jitter: &self.jitter,
            pause: &self.pause,
            sink: &self.sink,
            invalidator: &self.invalidator,
        }
    }
}

pub(super) async fn reload_beta_headers<Memory>(
    handle: &DatabaseHandle,
    reloads: &Arc<PeriodicReloads>,
    sources: &ReloadSources,
    config_cache: &ConfigParamCache<'_, Memory>,
) where
    Memory: MemoryCacheOps,
{
    let ports = ReloadPorts::default();
    let table_client = StoreTableClient {
        store: handle.store.as_ref(),
        attributes: CONFIG_ATTRIBUTES,
    };
    let operations = TableOps {
        database: Some(WriterPinnedClient::Writer(&table_client)),
        ports: ports.table_ports(),
        settings: TableSettings::default(),
    };
    let evictor = CacheEvictor {
        cache: config_cache,
    };
    let store = TableConfigParamStore {
        operations: &operations,
    };
    let rows = DatabaseReloadConfigRows {
        client: Some(handle.client()),
        evictor: &evictor,
        deadlines: ScheduleDeadlines::default(),
        cache: config_cache,
        store: &store,
    };
    let checks = PeriodicReloadChecks {
        reloads: Arc::clone(reloads),
        sources: sources.clone(),
    };
    checks.check_beta_headers_reload(&rows).await;
}
