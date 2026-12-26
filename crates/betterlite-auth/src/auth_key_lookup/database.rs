use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_db::combined_key_read::error::KeyReadError;
use betterlite_db::combined_key_read::grace::DeprecatedKeyCache;
use betterlite_db::combined_key_read::ports::{KeyFailureHook, NoSpanResolver, QUERY_FIRST_METHOD};
use betterlite_db::combined_key_read::postgres::{DEPRECATED_TOKEN_TABLE, PostgresKeyDatabase};
use betterlite_db::combined_key_read::reader::{KeyReader, ReadServices};
use betterlite_db::combined_key_read::request::{CombinedKeyRequest, KeyQueryType};
use betterlite_db::combined_key_read::system::{
    NoPlanReconnect, TracingDbSink, TracingKeyDiagnostics,
};
use betterlite_db::combined_key_read::view::CombinedKeyView;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::tool_spend::TokioPause;
use opentelemetry::trace::SpanContext;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use super::reader::KeySource;

mod tests;

// LiteLLM's _deprecated_key_cache is one module-level cache every get_data call shares, so one source carries one cache across its reads
pub struct DatabaseKeySource {
    // prisma_client.db: get_data reads the replica, and a use_writer read takes the writer through writer_wrapper
    pub stores: RoutedStores,
    pub hook: Arc<dyn KeyFailureHook>,
    pub jitter: SystemJitter,
    pub tasks: TaskTracker,
    pub deprecated: Arc<Mutex<DeprecatedKeyCache>>,
}

#[async_trait]
impl KeySource for DatabaseKeySource {
    async fn read_key(
        &self,
        hashed_token: &str,
        use_writer: bool,
        parent_otel_span: Option<SpanContext>,
    ) -> Result<Option<CombinedKeyView>, KeyReadError> {
        let routing = self
            .stores
            .client()
            .routing(&[QUERY_FIRST_METHOD, DEPRECATED_TOKEN_TABLE]);
        let database = PostgresKeyDatabase {
            database: Some(WriterPinnedClient::Routed(&routing)),
        };
        let reader = KeyReader {
            database: &database,
            reconnect: &NoPlanReconnect,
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
        reader.read(&request).await
    }
}
