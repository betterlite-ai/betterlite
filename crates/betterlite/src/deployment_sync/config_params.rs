use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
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

pub struct DatabaseConfigParamStore {
    database: DatabaseHandle,
}

impl DatabaseConfigParamStore {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10299 builds this store over the one database handle
    pub fn new(database: DatabaseHandle) -> Self {
        Self { database }
    }
}

#[rustfmt::skip]
impl ConfigParamStore for DatabaseConfigParamStore {
    type ClientError = Infallible;

    async fn find_param(&self, param_name: &str) -> Result<Option<ConfigParamRow>, TableOpsError<Infallible>> {
        let client = StoreTableClient { store: self.database.store.as_ref(), attributes: &[CONFIG_ATTRIBUTE, USER_ATTRIBUTE] };
        let clock = SystemWriteClock;
        let jitter = ZeroJitter;
        let pause = TokioPause;
        let failures = SilentFailures;
        let invalidation = NoopInvalidation;
        let operations = TableOps {
            database: Some(WriterPinnedClient::Writer(&client)),
            ports: TablePorts { clock: &clock, jitter: &jitter, pause: &pause, sink: &failures, invalidator: &invalidation },
            settings: TableSettings::default(),
        };
        let store = TableConfigParamStore { operations: &operations };
        store.find_param(param_name).await
    }

    async fn find_params(&self, param_names: &[String]) -> Result<Vec<ConfigParamRow>, TableOpsError<Infallible>> {
        let client = StoreTableClient { store: self.database.store.as_ref(), attributes: &[CONFIG_ATTRIBUTE, USER_ATTRIBUTE] };
        let clock = SystemWriteClock;
        let jitter = ZeroJitter;
        let pause = TokioPause;
        let failures = SilentFailures;
        let invalidation = NoopInvalidation;
        let operations = TableOps {
            database: Some(WriterPinnedClient::Writer(&client)),
            ports: TablePorts { clock: &clock, jitter: &jitter, pause: &pause, sink: &failures, invalidator: &invalidation },
            settings: TableSettings::default(),
        };
        let store = TableConfigParamStore { operations: &operations };
        store.find_params(param_names).await
    }

    async fn user_row(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, TableOpsError<Infallible>> {
        let client = StoreTableClient { store: self.database.store.as_ref(), attributes: &[CONFIG_ATTRIBUTE, USER_ATTRIBUTE] };
        let clock = SystemWriteClock;
        let jitter = ZeroJitter;
        let pause = TokioPause;
        let failures = SilentFailures;
        let invalidation = NoopInvalidation;
        let operations = TableOps {
            database: Some(WriterPinnedClient::Writer(&client)),
            ports: TablePorts { clock: &clock, jitter: &jitter, pause: &pause, sink: &failures, invalidator: &invalidation },
            settings: TableSettings::default(),
        };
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
    pub fn new(cache: Arc<DualCache<LocalMemoryOps>>, ttl_seconds: f64, store: Store) -> Self {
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

    #[must_use]
    pub fn shared_cache(&self) -> Arc<DualCache<LocalMemoryOps>> {
        Arc::clone(&self.cache)
    }

    async fn read_value(
        &self,
        name: &str,
    ) -> Result<Option<JsonValue>, ConfigParamCacheError<Store::ClientError>> {
        let cache = self.view();
        let row = cache.get(&self.store, name).await?;
        Ok(row.map(|found| json_data_to_value(found.param_value)))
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

    async fn read(&self, name: &str) -> Result<Option<JsonValue>, ConfigParamError> {
        let value = self
            .read_value(name)
            .await
            .map_err(|error| ConfigParamError {
                name: name.to_owned(),
                source: Box::new(error),
            })?;
        Ok(value)
    }
}

fn json_data_to_value(value: JsonData) -> JsonValue {
    match value {
        JsonData::Null => JsonValue::Null,
        JsonData::Bool(flag) => JsonValue::Bool(flag),
        JsonData::Number(number) => JsonValue::Number(number),
        JsonData::String(text) => JsonValue::String(text),
        JsonData::Array(items) => {
            JsonValue::Array(items.into_iter().map(json_data_to_value).collect())
        }
        JsonData::Object(entries) => JsonValue::Object(
            entries
                .into_iter()
                .map(|(key, item)| (key, json_data_to_value(item)))
                .collect(),
        ),
    }
}

mod tests;
