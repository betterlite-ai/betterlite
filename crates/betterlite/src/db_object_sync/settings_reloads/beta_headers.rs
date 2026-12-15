use std::convert::Infallible;
use std::sync::Arc;

use crate::db_config_overlay::runtime_sink::ProxyLoggingFailureSink;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::key_user_writes::retry::WriteClock;
use betterlite_db::migration_ledger::lock::JitterSource;
use betterlite_db::postgres_store::table_client::StoreTableClient;
use betterlite_db::reload_schedule::store::ScheduleDeadlines;
use betterlite_db::table_ops::access::CONFIG_ATTRIBUTE;
use betterlite_db::table_ops::{
    ConfigParamInvalidator, InvalidateFuture, TableOps, TablePorts, TableSettings,
};
use betterlite_db::tool_spend::RetryPause;
use betterlite_server_ops::config_param_cache::store::TableConfigParamStore;
use betterlite_server_ops::periodic_reloads::config_rows::DatabaseReloadConfigRows;

use super::DatabaseSettingsReloads;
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

pub(super) struct ReloadPorts {
    pub(super) clock: Arc<dyn WriteClock>,
    pub(super) pause: Arc<dyn RetryPause>,
    pub(super) failures: Arc<ProxyLoggingFailureSink>,
}

#[derive(Default)]
struct NoopInvalidator;

impl ConfigParamInvalidator for NoopInvalidator {
    fn invalidate_param<'call>(&'call self, _param_name: &'call str) -> InvalidateFuture<'call> {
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
    pub(super) fn table_ports(&self) -> TablePorts<'_, Infallible> {
        TablePorts {
            clock: self.clock.as_ref(),
            jitter: &ZeroJitter,
            pause: self.pause.as_ref(),
            sink: self.failures.as_ref(),
            invalidator: &NoopInvalidator,
        }
    }

    pub(super) fn operations<'view, 'store>(
        &'view self,
        client: &'view StoreTableClient<'store>,
    ) -> TableOps<'view, StoreTableClient<'store>> {
        TableOps {
            database: Some(WriterPinnedClient::Writer(client)),
            ports: self.table_ports(),
            settings: TableSettings::default(),
        }
    }
}

impl<Memory: MemoryCacheOps> DatabaseSettingsReloads<'_, Memory> {
    pub async fn reload_beta_headers(&self) {
        let _guard = self.reloader.lock().await;
        let table_client = config_client(&self.handle);
        let operations = self.ports.operations(&table_client);
        let cache = self.config_cache.as_ref();
        let evictor = CacheEvictor { cache };
        let store = TableConfigParamStore {
            operations: &operations,
        };
        let rows = DatabaseReloadConfigRows {
            client: Some(self.handle.client()),
            evictor: &evictor,
            deadlines: ScheduleDeadlines::default(),
            cache,
            store: &store,
        };
        self.periodic_checks.check_beta_headers_reload(&rows).await;
    }
}
