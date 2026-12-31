use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::Arc;

use super::records::GENERAL_SETTINGS;
use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_user_writes::retry::{SystemWriteClock, WriteClock};
use betterlite_db::migration_ledger::lock::JitterSource;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::table_ops::access::CONFIG_ATTRIBUTE;
use betterlite_db::table_ops::{
    ConfigParamInvalidator, FailureFuture, FailureSink, InvalidateFuture, TableFailureEvent,
    TableOps, TableOpsError, TablePorts, TableSettings,
};
use betterlite_db::tool_spend::{RetryPause, TokioPause};
use betterlite_redis::config_sync::publish::publish_config_param_change;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_server_mcp::proxy_config_state::database::{
    ConfigStateDatabase, DatabaseConfigState, SectionWrite,
};
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use deadpool_postgres::Client;

use super::ports::{ConfigFieldRowError, ConfigFieldRows};
use crate::config_param_cache::store::{
    ConfigParamCacheInvalidator, ConfigParamStore as _, TableConfigParamStore,
};
use crate::config_param_cache::{ConfigChangeFuture, ConfigChangePublisher, ConfigParamCache};

mod tests;

// The table ports the overlay injects into the shared row read, so its typed error stays the same
pub struct TableRowPorts<'ports> {
    pub clock: &'ports dyn WriteClock,
    pub pause: &'ports dyn RetryPause,
    pub failures: &'ports dyn FailureSink<Infallible>,
}

// ConfigRepository.table.find_first: the LiteLLM_Config row behind every config route and the overlay reload
pub struct TableConfigFieldRows {
    // prisma_client.db: the row reads the replica while it is up
    pub stores: RoutedStores,
}

impl TableConfigFieldRows {
    // The typed read keeps TableOpsError so the overlay still reports an unavailable database and a timeout as such
    pub async fn config_param_typed(
        &self,
        name: &str,
        ports: &TableRowPorts<'_>,
    ) -> Result<Option<JsonValue>, TableOpsError<Infallible>> {
        let routing = self.stores.client().routing(&[CONFIG_ATTRIBUTE]);
        let database = self
            .stores
            .writer
            .pool
            .as_ref()
            .map(|_| WriterPinnedClient::Routed(&routing));
        let operations = TableOps {
            database,
            ports: TablePorts {
                clock: ports.clock,
                jitter: &NoJitter,
                pause: ports.pause,
                sink: ports.failures,
                invalidator: &NoInvalidator,
            },
            settings: TableSettings::default(),
        };
        let params = TableConfigParamStore {
            operations: &operations,
        };
        // ConfigParamRow's decoder turns a JSON text param_value into the value it encodes, as ConfigRepository does
        let found = params.find_param(name).await?;
        Ok(found.map(|row| json_value(row.param_value)))
    }
}

#[async_trait]
impl ConfigFieldRows for TableConfigFieldRows {
    async fn config_param(&self, name: &str) -> Result<Option<JsonValue>, ConfigFieldRowError> {
        let ports = TableRowPorts {
            clock: &SystemWriteClock,
            pause: &TokioPause,
            failures: &SilentFailures,
        };
        let found = self.config_param_typed(name, &ports).await;
        found.map_err(|error| match error {
            TableOpsError::NoDbConnected => ConfigFieldRowError::Unavailable,
            TableOpsError::Database { .. }
            | TableOpsError::Lookup { .. }
            | TableOpsError::MissingAttribute { .. }
            | TableOpsError::MissingField { .. }
            | TableOpsError::WrongType { .. }
            | TableOpsError::Encode { .. }
            | TableOpsError::Timeout { .. } => ConfigFieldRowError::Read,
        })
    }
}

// DatabaseConfigState borrows its store, cipher and invalidator; this owner builds that view per call over the shared values
pub struct OwnedConfigDatabase {
    pub store: Arc<PostgresStore>,
    pub cipher: Arc<DbCipher>,
    pub config_cache: Arc<DualCache<LocalMemoryOps>>,
    pub config_ttl_seconds: f64,
    pub publisher: RedisParamChangePublisher,
}

#[derive(Clone, Copy)]
enum OwnedWrite<'write> {
    Invalidate,
    Section(&'write SectionWrite),
    ConfigRows(&'write [(String, JsonValue)]),
    Environment {
        sealed: &'write BTreeMap<String, JsonValue>,
        deleted: &'write BTreeSet<String>,
    },
}

impl OwnedConfigDatabase {
    async fn write(
        &self,
        operation: OwnedWrite<'_>,
    ) -> Result<Option<BTreeMap<String, JsonValue>>, ConfigStateError> {
        let cache = ConfigParamCache {
            cache: self.config_cache.as_ref(),
            ttl_seconds: self.config_ttl_seconds,
        };
        let invalidator = ConfigParamCacheInvalidator {
            cache: &cache,
            publisher: &self.publisher,
        };
        let database = DatabaseConfigState {
            store: self.store.as_ref(),
            cipher: self.cipher.as_ref(),
            invalidator: &invalidator,
        };
        match operation {
            OwnedWrite::Invalidate => {
                invalidator.invalidate_param(GENERAL_SETTINGS).await;
                Ok(None)
            }
            OwnedWrite::Section(write) => database.merge_section(write).await,
            OwnedWrite::ConfigRows(rows) => {
                database.insert_config(rows).await?;
                Ok(None)
            }
            OwnedWrite::Environment { sealed, deleted } => {
                database
                    .merge_environment_variables(sealed, deleted)
                    .await?;
                Ok(None)
            }
        }
    }
}

#[async_trait]
impl ConfigStateDatabase for OwnedConfigDatabase {
    async fn field_session(&self) -> Result<Option<Client>, ConfigStateError> {
        self.store
            .session()
            .await
            .map(Some)
            .map_err(|source| ConfigStateError::Database { source })
    }

    async fn invalidate_general(&self) {
        if let Err(error) = self.write(OwnedWrite::Invalidate).await {
            tracing::error!(%error, "could not invalidate the general settings cache");
        }
    }

    fn seal_environment(
        &self,
        values: &BTreeMap<String, JsonValue>,
    ) -> Result<BTreeMap<String, JsonValue>, ConfigStateError> {
        let config_cache = ConfigParamCache {
            cache: self.config_cache.as_ref(),
            ttl_seconds: self.config_ttl_seconds,
        };
        let cache_invalidator = ConfigParamCacheInvalidator {
            cache: &config_cache,
            publisher: &self.publisher,
        };
        DatabaseConfigState {
            store: self.store.as_ref(),
            cipher: self.cipher.as_ref(),
            invalidator: &cache_invalidator,
        }
        .seal_environment(values)
    }

    async fn merge_section(
        &self,
        write: &SectionWrite,
    ) -> Result<Option<BTreeMap<String, JsonValue>>, ConfigStateError> {
        self.write(OwnedWrite::Section(write)).await
    }

    async fn insert_config(&self, rows: &[(String, JsonValue)]) -> Result<(), ConfigStateError> {
        self.write(OwnedWrite::ConfigRows(rows)).await.map(drop)
    }

    async fn merge_environment_variables(
        &self,
        sealed: &BTreeMap<String, JsonValue>,
        deleted: &BTreeSet<String>,
    ) -> Result<(), ConfigStateError> {
        self.write(OwnedWrite::Environment { sealed, deleted })
            .await
            .map(drop)
    }
}

// LiteLLM's publish_config_param_change is best effort, and without a Redis it publishes nothing
pub struct RedisParamChangePublisher {
    pub cache: Option<Arc<RedisCache>>,
}

impl ConfigChangePublisher for RedisParamChangePublisher {
    fn publish_param_change<'call>(
        &'call self,
        param_name: &'call str,
    ) -> ConfigChangeFuture<'call> {
        Box::pin(async move {
            publish_config_param_change(self.cache.as_deref(), param_name).await;
        })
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

struct SilentFailures;

impl FailureSink<Infallible> for SilentFailures {
    #[cfg_attr(test, mutants::skip)]
    fn record(&self, _event: TableFailureEvent<'_, Infallible>) -> FailureFuture<'_> {
        Box::pin(async {})
    }
}

struct NoInvalidator;

impl ConfigParamInvalidator for NoInvalidator {
    #[cfg_attr(test, mutants::skip)]
    fn invalidate_param<'call>(&'call self, _param_name: &'call str) -> InvalidateFuture<'call> {
        Box::pin(async {})
    }
}
