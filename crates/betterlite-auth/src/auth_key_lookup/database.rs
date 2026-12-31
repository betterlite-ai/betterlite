use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::auth_reconnect::serving::ServingReconnect;
use betterlite_db::combined_key_read::error::{DatabaseFailure, KeyReadError};
use betterlite_db::combined_key_read::grace::DeprecatedKeyCache;
use betterlite_db::combined_key_read::ports::{
    DeprecatedFuture, KeyFailureHook, KeyReadDatabase, NoSpanResolver, QUERY_FIRST_METHOD,
    RowFuture,
};
use betterlite_db::combined_key_read::postgres::{DEPRECATED_TOKEN_TABLE, PostgresKeyDatabase};
use betterlite_db::combined_key_read::reader::{KeyReader, ReadServices};
use betterlite_db::combined_key_read::request::{CombinedKeyRequest, KeyQueryType};
use betterlite_db::combined_key_read::system::{TracingDbSink, TracingKeyDiagnostics};
use betterlite_db::combined_key_read::view::CombinedKeyView;
use betterlite_db::database_faults::reconnect::DbReconnect;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_hash::KeyHash;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::postgres_store::diagnostics::DriverError;
use betterlite_db::tool_spend::TokioPause;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use opentelemetry::trace::SpanContext;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use super::reader::KeySource;

mod tests;

// LiteLLM's _deprecated_key_cache is one module-level cache every get_data call shares, so one source carries one cache across its reads
pub struct DatabaseKeySource {
    // prisma_client.db: get_data reads the replica, and a use_writer read takes the writer through writer_wrapper
    pub stores: RoutedStores,
    pub reconnect: Arc<ServingReconnect>,
    pub hook: Arc<dyn KeyFailureHook>,
    pub jitter: SystemJitter,
    pub tasks: TaskTracker,
    pub deprecated: Arc<Mutex<DeprecatedKeyCache>>,
}

// A grace hop reports its error twice. Only an actual row query can replace the last native failure.
struct KeyQueries<'db> {
    stores: &'db RoutedStores,
    driver: Mutex<Option<Arc<DriverError>>>,
}

type QueryFuture<'db, Row> = BoxFuture<'db, Result<Option<Row>, DatabaseFailure>>;

impl KeyQueries<'_> {
    fn query<'lookup, Read, Row>(
        &'lookup self,
        hash: &'lookup KeyHash,
        read: Read,
    ) -> QueryFuture<'lookup, Row>
    where
        Read: for<'db> FnOnce(&'db dyn KeyReadDatabase, &'db KeyHash) -> QueryFuture<'db, Row>
            + Send
            + 'lookup,
        Row: 'lookup,
    {
        Box::pin(async move {
            // A plan repair can mark the replica unavailable between the query and its retry.
            let routing = self
                .stores
                .client()
                .routing(&[QUERY_FIRST_METHOD, DEPRECATED_TOKEN_TABLE]);
            let database = PostgresKeyDatabase {
                database: Some(WriterPinnedClient::Routed(&routing)),
            };
            let result = read(&database, hash).await;
            let last = if let Err(DatabaseFailure::Driver(error)) = &result {
                Some(Arc::clone(error))
            } else {
                None
            };
            *self.driver.lock().unwrap_or_else(PoisonError::into_inner) = last;
            result
        })
    }
}

impl KeyReadDatabase for KeyQueries<'_> {
    fn read_row<'lookup>(
        &'lookup self,
        hash: &'lookup KeyHash,
        use_writer: bool,
    ) -> RowFuture<'lookup> {
        self.query(hash, move |db, token| db.read_row(token, use_writer))
    }

    fn deprecated_row<'lookup>(
        &'lookup self,
        hash: &'lookup KeyHash,
        now: DateTime<Utc>,
        use_writer: bool,
    ) -> DeprecatedFuture<'lookup> {
        self.query(hash, move |db, token| {
            db.deprecated_row(token, now, use_writer)
        })
    }
}

#[async_trait]
impl KeySource for DatabaseKeySource {
    fn reconnect_client(&self) -> Option<Box<dyn DbReconnect + Send>> {
        Some(Box::new(Arc::clone(&self.reconnect)))
    }

    async fn read_key(
        &self,
        hashed_token: &str,
        use_writer: bool,
        parent_otel_span: Option<SpanContext>,
    ) -> Result<Option<CombinedKeyView>, KeyReadError> {
        let database = KeyQueries {
            stores: &self.stores,
            driver: Mutex::new(None),
        };
        let reader = KeyReader {
            database: &database,
            reconnect: self.reconnect.as_ref(),
            sink: Arc::new(TracingDbSink),
            services: ReadServices {
                clock: &SystemWriteClock,
                jitter: &self.jitter,
                pause: &TokioPause,
                diagnostics: &TracingKeyDiagnostics,
                hook: self.hook.as_ref(),
                resolver: &NoSpanResolver,
                tasks: &self.tasks,
            },
            cache: Arc::clone(&self.deprecated),
        };
        let request = CombinedKeyRequest {
            token: Some(SecretString::from(hashed_token.to_owned())),
            query_type: KeyQueryType::FindUnique,
            check_deprecated: true,
            use_writer,
            parent_otel_span,
        };
        reader.read(&request).await.map_err(|error| {
            let last = database
                .driver
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner);
            last.map_or(error, |driver| {
                KeyReadError::Database(DatabaseFailure::Driver(driver))
            })
        })
    }
}
