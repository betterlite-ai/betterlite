use std::sync::{Arc, Mutex};

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::disk::Clock;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::collector::TracebackPolicy;
use betterlite_config::sections::config_param_cache::Settings as ParamCacheSettings;
use betterlite_config::types::GeneralSettings;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_server_management::db_row_decrypt::warnings::Warnings;
use tokio::sync::{Semaphore, watch};

use super::error::SyncWiringError;
use crate::db_config_overlay::environ::{WORKER_LIMIT, Workers};
use crate::deployment_sync::config_params::{CachedConfigParams, DatabaseConfigParamStore};
use crate::deployment_sync::ports::{CleanupSchedulerSlot, DatabaseHandle};

// the per-item cap of the memory tier in KiB, the 1024 the auth cache tiers use too
const ITEM_LIMIT_KIB: i64 = 1024;

// LiteLLM keeps these in module globals; here each exists once and every holder clones its Arc
pub struct SyncValues {
    pub config_cache: Arc<DualCache<LocalMemoryOps>>,
    pub config_ttl_seconds: f64,
    pub cipher: Arc<DbCipher>,
    pub warnings: Arc<Warnings>,
    pub workers: Arc<Workers>,
    // the one cleanup scheduler slot: the deployment sync reads it, start fills it after register_jobs
    pub cleanup_scheduler: Arc<CleanupSchedulerSlot>,
    // the one LITELLM_SUPPRESS_SPEND_LOG_TRACEBACKS channel: both environment writers send to it and the spend runtime subscribes
    pub tracebacks: watch::Sender<TracebackPolicy>,
}

// litellm_config_cache is one DualCache whose memory and Redis tiers both default to the param TTL
pub fn sync_values(
    general: &GeneralSettings,
    param_cache: ParamCacheSettings,
    clock: Clock,
) -> Result<SyncValues, SyncWiringError> {
    let memory = LocalMemoryOps::new(ITEM_LIMIT_KIB, clock)
        .map_err(|source| SyncWiringError::ConfigCache { source })?;
    let config_cache = DualCache::new(
        Arc::new(memory),
        None,
        DualCacheSettings {
            default_in_memory_ttl: Some(param_cache.ttl_seconds),
            default_redis_ttl: Some(param_cache.ttl_seconds),
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
    );
    let workers = Workers {
        slots: Arc::new(Semaphore::new(WORKER_LIMIT)),
        live: Mutex::new(Vec::new()),
        drain: Mutex::new(None),
    };
    let cipher = DbCipher {
        settings: general.cipher.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    };
    Ok(SyncValues {
        config_cache: Arc::new(config_cache),
        config_ttl_seconds: param_cache.ttl_seconds,
        cipher: Arc::new(cipher),
        warnings: Arc::new(Warnings::default()),
        workers: Arc::new(workers),
        cleanup_scheduler: Arc::new(CleanupSchedulerSlot::new()),
        tracebacks: watch::Sender::new(TracebackPolicy::default()),
    })
}

// add_deployment reads no param without a database, so the handle then has no pool and a read answers NoDbConnected
#[must_use]
pub fn config_params(
    values: &SyncValues,
    database: Option<&DatabaseHandle>,
) -> Arc<CachedConfigParams> {
    let handle = database.cloned().unwrap_or_else(|| DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        reader: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
        reconnect: None,
    });
    Arc::new(CachedConfigParams::new(
        Arc::clone(&values.config_cache),
        values.config_ttl_seconds,
        DatabaseConfigParamStore::new(&handle),
    ))
}
