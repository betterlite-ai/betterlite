use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_key_lookup::KeyLookups;
use betterlite_auth::auth_key_lookup::cache::{KeyCache, KeyCacheWriter};
use betterlite_auth::auth_key_lookup::key_object::{KeyRequest, get_key_object};
use betterlite_auth::auth_key_lookup::reader::{KeyReader, KeySource};
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::combined_key_read::error::{DatabaseFailure, KeyReadError};
use betterlite_db::combined_key_read::grace::DeprecatedToken;
use betterlite_db::combined_key_read::sql::{COMBINED_KEY_SQL, DEPRECATED_KEY_SQL};
use betterlite_db::combined_key_read::view::{CombinedKeyView, ViewError, epoch_decimal};
use betterlite_db::database_failures::gate::{
    DbLookupStallTracker, LoopBoundSemaphore, SystemClock,
};
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_db::key_hash::KeyHash;
use betterlite_db::key_user_writes::hash::hash_token_if_needed;
use betterlite_db::postgres_store::diagnostics::DriverError;
use betterlite_db::postgres_store::session::PostgresStore;
use chrono::{NaiveDateTime, Utc};
use opentelemetry::trace::SpanContext;
use secrecy::ExposeSecret as _;
use tokio_util::task::TaskTracker;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

mod tests;

// Virtual keys read straight from the configured database until B870's identity store is installed.
pub(super) struct DatabaseResolver {
    lookups: KeyLookups,
}

impl DatabaseResolver {
    pub(super) fn for_state(state: &Arc<ServerState>) -> Option<Arc<dyn MasterKeyResolver>> {
        let store = cli_writer_store(state)?;
        let failures = state.config.sections.database_failures;
        let resolver: Arc<dyn MasterKeyResolver> = Arc::new(Self::with_store(
            store,
            failures.max_concurrency,
            failures.deadline_seconds,
        ));
        Some(resolver)
    }

    // B738's reader owns the configured gate, the deadline and the one reconnect retry; this stopgap adds only the source.
    fn with_store(
        store: Arc<PostgresStore>,
        max_concurrency: usize,
        deadline_seconds: f64,
    ) -> Self {
        Self {
            lookups: KeyLookups {
                reader: Some(Arc::new(KeyReader {
                    source: Arc::new(PostgresKeySource { store }),
                    reconnect: None,
                    gate: Arc::new(LoopBoundSemaphore {
                        value: max_concurrency,
                        slot: Mutex::new(None),
                    }),
                    tracker: Arc::new(DbLookupStallTracker {
                        clock: SystemClock,
                        last_hit: Mutex::new(None),
                    }),
                    tasks: TaskTracker::new(),
                    default_deadline_seconds: deadline_seconds,
                })),
                cache: Arc::new(UncachedKeys),
                writer: Arc::new(UnwrittenKeys),
                permissions: None,
            },
        }
    }
}

// get_key_object owns the row's validation into UserAPIKeyAuth and the missing-key answer; the database is read only.
#[async_trait]
impl MasterKeyResolver for DatabaseResolver {
    async fn resolve(&self, hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        let request = KeyRequest {
            hashed_token,
            parent_otel_span: None,
            check_cache_only: None,
            check_db_only: true,
        };
        get_key_object(&self.lookups, &request)
            .await
            .map_err(|error| error.failure())
    }
}

struct PostgresKeySource {
    store: Arc<PostgresStore>,
}

#[async_trait]
impl KeySource for PostgresKeySource {
    async fn read_key(
        &self,
        hashed_token: &str,
        _use_writer: bool,
        _parent_otel_span: Option<SpanContext>,
    ) -> Result<Option<CombinedKeyView>, KeyReadError> {
        match combined_view(&self.store, hashed_token).await? {
            Some(view) => Ok(Some(view)),
            None => grace_view(&self.store, hashed_token).await,
        }
    }
}

// get_data's combined_view branch: the joined key row, before the deprecated-key hop.
async fn combined_view(
    store: &PostgresStore,
    hashed_token: &str,
) -> Result<Option<CombinedKeyView>, KeyReadError> {
    let session = store
        .session()
        .await
        .map_err(|error| KeyReadError::Database(fault(ErrorType::Connect, error.to_string())))?;
    let hash = KeyHash::from(hashed_token);
    let found = session
        .query_opt(COMBINED_KEY_SQL, &[&hash])
        .await
        .map_err(|driver| {
            KeyReadError::Database(DatabaseFailure::Driver(Arc::new(DriverError { driver })))
        })?;
    let Some(row) = found else {
        return Ok(None);
    };
    let text: String = row.try_get(0).map_err(|driver| {
        KeyReadError::Database(DatabaseFailure::Driver(Arc::new(DriverError { driver })))
    })?;
    view_from_text(&text).map(Some)
}

fn view_from_text(text: &str) -> Result<CombinedKeyView, KeyReadError> {
    let row: JsonData = serde_json::from_str(text)
        .map_err(|error| KeyReadError::Database(fault(ErrorType::Data, error.to_string())))?;
    let JsonData::Object(fields) = row else {
        return Err(KeyReadError::View(ViewError::NotAnObject));
    };
    CombinedKeyView::construct(fields, epoch_decimal(Utc::now())).map_err(KeyReadError::View)
}

// _lookup_deprecated_key: a token inside its revoke window reads as the active key it was rotated to, once.
async fn grace_view(
    store: &PostgresStore,
    hashed_token: &str,
) -> Result<Option<CombinedKeyView>, KeyReadError> {
    let Ok(Some(deprecated)) = deprecated_token(store, hashed_token).await else {
        return Ok(None);
    };
    let active = deprecated.active_token_id.expose_secret();
    if active.is_empty() {
        return Ok(None);
    }
    let active_token = hash_token_if_needed(active);
    combined_view(store, &active_token).await
}

async fn deprecated_token(
    store: &PostgresStore,
    hashed_token: &str,
) -> Result<Option<DeprecatedToken>, KeyReadError> {
    let session = store
        .session()
        .await
        .map_err(|error| KeyReadError::Database(fault(ErrorType::Connect, error.to_string())))?;
    let hash = KeyHash::from(hashed_token);
    let now = Utc::now().naive_utc();
    let found = session
        .query_opt(DEPRECATED_KEY_SQL, &[&hash, &now])
        .await
        .map_err(|driver| {
            KeyReadError::Database(DatabaseFailure::Driver(Arc::new(DriverError { driver })))
        })?;
    let Some(row) = found else {
        return Ok(None);
    };
    let active_token_id: Option<String> = row.try_get(0).map_err(|driver| {
        KeyReadError::Database(DatabaseFailure::Driver(Arc::new(DriverError { driver })))
    })?;
    let revoke_at: Option<NaiveDateTime> = row.try_get(1).map_err(|driver| {
        KeyReadError::Database(DatabaseFailure::Driver(Arc::new(DriverError { driver })))
    })?;
    DeprecatedToken::from_columns(active_token_id, revoke_at)
        .map(Some)
        .map_err(|error| KeyReadError::Database(fault(ErrorType::Data, error.to_string())))
}

const fn fault(error_type: ErrorType, message: String) -> DatabaseFailure {
    DatabaseFailure::Reported(DbError {
        error_type,
        message,
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    })
}

// check_db_only skips the cache read, so a hit and a miss answer the same lookup and no test can tell them apart.
struct UncachedKeys;

#[async_trait]
impl KeyCache for UncachedKeys {
    #[cfg_attr(test, mutants::skip)]
    async fn read_key(&self, _hashed_token: &str) -> Option<UserAPIKeyAuth> {
        None
    }
}

// get_key_object returns before the cache write under check_db_only; its empty default is the same mutant.
struct UnwrittenKeys;

#[async_trait]
impl KeyCacheWriter for UnwrittenKeys {
    #[cfg_attr(test, mutants::skip)]
    async fn write_key(
        &self,
        _hashed_token: &str,
        _auth: &mut UserAPIKeyAuth,
    ) -> Result<(), InvalidationError> {
        Ok(())
    }
}
