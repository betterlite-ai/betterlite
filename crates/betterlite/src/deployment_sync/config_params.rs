use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::database_replica::routing::RoutingDatabase;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::migration_ledger::lock::JitterSource;
use betterlite_db::postgres_store::table_client::StoreTableClient;
use betterlite_db::table_ops::access::{CONFIG_ATTRIBUTE, USER_ATTRIBUTE};
use betterlite_db::table_ops::rows::ConfigParamRow;
use betterlite_db::table_ops::{
    ConfigParamInvalidator, FailureFuture, FailureSink, InvalidateFuture, TableFailureEvent,
    TableOps, TableOpsError, TablePorts, TableSettings,
};
use betterlite_db::tool_spend::TokioPause;
use betterlite_server_ops::config_param_cache::store::{ConfigParamStore, TableConfigParamStore};
use betterlite_server_ops::config_param_cache::{ConfigParamCache, ConfigParamCacheError};

use super::ports::{ConfigParamError, ConfigParams, DatabaseHandle};
use crate::db_object_sync::ports::DbObjectStoreError;

struct ZeroJitter;

impl JitterSource for ZeroJitter {
    fn uniform_nanos(&self, _upper_exclusive_nanos: u64) -> u64 {
        0
    }
}

struct SilentFailures;

impl FailureSink<Infallible> for SilentFailures {
    fn record(&self, _event: TableFailureEvent<'_, Infallible>) -> FailureFuture<'_> {
        Box::pin(async {})
    }
}

struct NoopInvalidation;

impl ConfigParamInvalidator for NoopInvalidation {
    fn invalidate_param<'call>(&'call self, _param_name: &'call str) -> InvalidateFuture<'call> {
        Box::pin(async {})
    }
}

// built per call, since the routing database copies the shared reader and writer flags when it is made
struct ConfigParamTables<'store> {
    routing: RoutingDatabase<StoreTableClient<'store>>,
    clock: SystemWriteClock,
    jitter: ZeroJitter,
    pause: TokioPause,
    failures: SilentFailures,
    invalidation: NoopInvalidation,
}

impl<'store> ConfigParamTables<'store> {
    fn new(stores: &'store RoutedStores) -> Self {
        Self {
            routing: stores.client().routing(&[CONFIG_ATTRIBUTE, USER_ATTRIBUTE]),
            clock: SystemWriteClock,
            jitter: ZeroJitter,
            pause: TokioPause,
            failures: SilentFailures,
            invalidation: NoopInvalidation,
        }
    }

    fn operations(&self) -> TableOps<'_, StoreTableClient<'store>> {
        let ports = TablePorts {
            clock: &self.clock,
            jitter: &self.jitter,
            pause: &self.pause,
            sink: &self.failures,
            invalidator: &self.invalidation,
        };
        TableOps {
            database: Some(WriterPinnedClient::Routed(&self.routing)),
            ports,
            settings: TableSettings::default(),
        }
    }
}

// get_generic_data reads the config row through prisma_client.db, so the rows read the replica while it is up
pub struct DatabaseConfigParamStore {
    stores: RoutedStores,
}

impl DatabaseConfigParamStore {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10299 builds this store over the one database handle
    pub fn new(database: &DatabaseHandle) -> Self {
        Self {
            stores: RoutedStores::from(database),
        }
    }
}

#[rustfmt::skip]
impl ConfigParamStore for DatabaseConfigParamStore {
    type ClientError = Infallible;

    async fn find_param(&self, param_name: &str) -> Result<Option<ConfigParamRow>, TableOpsError<Infallible>> {
        let tables = ConfigParamTables::new(&self.stores);
        let operations = tables.operations();
        let store = TableConfigParamStore { operations: &operations };
        store.find_param(param_name).await
    }

    async fn find_params(&self, param_names: &[String]) -> Result<Vec<ConfigParamRow>, TableOpsError<Infallible>> {
        let tables = ConfigParamTables::new(&self.stores);
        let operations = tables.operations();
        let store = TableConfigParamStore { operations: &operations };
        store.find_params(param_names).await
    }

    async fn user_row(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, TableOpsError<Infallible>> {
        let tables = ConfigParamTables::new(&self.stores);
        let operations = tables.operations();
        let store = TableConfigParamStore { operations: &operations };
        store.user_row(user_id).await
    }
}

pub struct CachedConfigParams<Store: ConfigParamStore = DatabaseConfigParamStore> {
    cache: Arc<DualCache<LocalMemoryOps>>,
    ttl_seconds: f64,
    store: Store,
}

impl<Store: ConfigParamStore> CachedConfigParams<Store> {
    #[must_use]
    pub const fn new(
        cache: Arc<DualCache<LocalMemoryOps>>,
        ttl_seconds: f64,
        store: Store,
    ) -> Self {
        Self {
            cache,
            ttl_seconds,
            store,
        }
    }

    // ConfigParamCache borrows its two inputs, so each read builds the same view over the shared values
    #[must_use]
    pub fn view(&self) -> ConfigParamCache<'_, LocalMemoryOps> {
        ConfigParamCache {
            cache: self.cache.as_ref(),
            ttl_seconds: self.ttl_seconds,
        }
    }

    async fn read_value(
        &self,
        name: &str,
    ) -> Result<Option<JsonValue>, ConfigParamCacheError<Store::ClientError>> {
        let cache = self.view();
        let row = cache.get(&self.store, name).await?;
        row.map(|found| serde_json::to_value(found.param_value))
            .transpose()
            .map_err(|source| ConfigParamCacheError::Decode { source })
    }

    pub async fn get_config_param(
        &self,
        name: &str,
    ) -> Result<Option<JsonValue>, DbObjectStoreError> {
        let value = self
            .read_value(name)
            .await
            .map_err(|error| DbObjectStoreError {
                source: Box::new(error),
            })?;
        Ok(value)
    }
}

#[async_trait]
impl<Store: ConfigParamStore + Send + Sync + 'static> ConfigParams for CachedConfigParams<Store> {
    async fn prefetch(&self, names: &[&str]) {
        let owned: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
        let cache = self.view();
        cache.prefetch(&self.store, &owned).await;
    }

    #[rustfmt::skip]
    async fn read(&self, name: &str) -> Result<Option<JsonValue>, ConfigParamError> {
        match self.read_value(name).await {
            Ok(value) => Ok(value),
            Err(source) => Err(ConfigParamError { name: name.to_owned(), source: Box::new(source) }),
        }
    }
}

// Startup and the reload job both consult the general row when storage is otherwise off.
pub(crate) async fn storage_override(params: &dyn ConfigParams) -> bool {
    let row = match params.read("general_settings").await {
        Ok(value) => value,
        Err(error) => {
            tracing::debug!("Failed to check DB for store_model_in_db: {error}");
            return false;
        }
    };
    let flag = row
        .as_ref()
        .and_then(|value| value.get("store_model_in_db"));
    let enabled = flag.and_then(JsonValue::as_bool) == Some(true)
        || flag
            .and_then(JsonValue::as_str)
            .is_some_and(|text| text.eq_ignore_ascii_case("true"));
    if enabled {
        tracing::info!("store_model_in_db=True loaded from DB, overriding config/env");
    }
    enabled
}

mod tests;
