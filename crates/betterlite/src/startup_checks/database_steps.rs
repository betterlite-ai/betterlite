use self::lifecycle::postgres::{reader_available, report_reader_failure};
use self::lifecycle::{LIFECYCLE_OPERATION_TIMEOUT, LifecycleInputs};
use self::migrations::{RotationOutcome, StoredValuesFailure};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::ports::AgentGrantMigration;
use crate::proxy_state::ProxyState;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _, AgentRegistryError};
use betterlite_config::sections::database_startup::startup::StartupSettings;
use betterlite_config::types::Config;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_reencryption::runner::MigrationRequest;
use betterlite_db::database_refresh::handle::PoolHandle as _;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::db_lifecycle::DatabaseFailure as _;
use betterlite_db::migration_ledger::lock::LockError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_logging::logging_service_events::sink::ServiceEventSink;
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_router::redis_failure_policy::Settings as RedisFailureSettings;
use betterlite_router::routing_state_store::BreakerClock;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_server_management::password_policy::hashing::{OsSalts, PasswordHasher};
use betterlite_server_management::password_policy::migration::{
    MigrationError as PasswordError, migrate_passwords_to_scrypt,
};
use betterlite_server_ops::coord_redis_boot::attach::UsageAttach;
use betterlite_server_ops::coord_redis_boot::env_refs::ResolveContext;
use betterlite_server_ops::coord_redis_boot::error::CoordRedisError;
use betterlite_server_ops::coord_redis_boot::init::{buffer_redis, init_from_db};
use betterlite_server_ops::coord_redis_boot::settings::CoordinationRedisBlock;
use betterlite_server_ops::coordination_redis_settings::store::{
    DatabaseGeneralSettingsStore, persisted_settings,
};
use betterlite_server_ops::database_startup::native::{NativeDatabase, Running};
use betterlite_server_ops::database_startup::refresh::CredentialRefresh;
use betterlite_server_ops::database_startup::serving::StartupError;
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheWiring;
use betterlite_server_ops::redis_cache_wiring::hooks::{
    CallIdGenerator, ServiceEventHooks, ServiceEventHooksError,
};
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tokio::time::timeout;
pub mod lifecycle;
pub mod migrations;
pub mod passwords;
pub mod settings;
mod tests;
#[derive(Debug, Error)]
pub enum DatabaseStepError {
    #[error("the database startup could not be prepared")]
    Prepare(#[from] LockError),
    #[error("the database startup failed")]
    Start(#[from] Box<StartupError>),
    #[error("the database startup opened no connection pool")]
    NoPool,
    #[error(transparent)]
    Deadline(#[from] migrations::Deadline),
    #[error("the database session could not be opened")]
    Session(#[from] Box<DbError>),
    #[error("the stored values could not be migrated: {source}")]
    StoredValues { source: Box<StoredValuesFailure> },
    #[error("the password migration failed")]
    Passwords(#[from] PasswordError<passwords::PasswordStoreError>),
    #[error("the agent grant migration failed")]
    AgentGrants(#[from] AgentRegistryError),
    #[error("the coordination Redis selection failed")]
    Redis(#[from] Box<CoordRedisError>),
    #[error("the Redis service event hooks could not start")]
    RedisHooks(#[from] ServiceEventHooksError),
    #[error("the database lifecycle startup failed")]
    Lifecycle(#[from] Box<lifecycle::LifecycleDatabaseError>),
}
pub struct OpenDatabase {
    pub running: Running,
    pub handle: DatabaseHandle,
    pub lifecycle: lifecycle::DatabaseLifecycle,
    pub state: Arc<ProxyState>,
}
pub struct RedisWiringInputs<Sink> {
    pub factory: Arc<LiveClientFactory>,
    pub sink: Arc<Sink>,
    pub success_clock: Arc<dyn SuccessClock>,
    pub call_ids: CallIdGenerator,
    pub breaker_clock: BreakerClock,
}
pub async fn open_database(
    config: &Config,
    environment: &BTreeMap<String, String>,
    refresh: Option<Arc<dyn CredentialRefresh>>,
    availability: Arc<Availability>,
    inputs: LifecycleInputs,
) -> Result<Option<OpenDatabase>, DatabaseStepError> {
    let mut startup = StartupSettings::from_config(config);
    let Some(url) = settings::environment_url(environment, "DATABASE_URL") else {
        return Ok(None);
    };
    startup.database_url = Some(url.clone());
    startup.direct_url = settings::environment_url(environment, "DIRECT_URL");
    let mut database = NativeDatabase::packaged(startup, refresh)?;
    let mut reader_failure = None;
    if let Some(reader) = &inputs.reader {
        reader_failure = reader_available(reader, inputs.reader_generation.as_deref())
            .await
            .err();
        database = database.with_reader_status(reader_failure.is_none());
        availability
            .reader_unavailable
            .store(reader_failure.is_some(), Ordering::SeqCst);
    }
    let mut running = match database.start().await {
        Ok(running) => running,
        Err(error) if settings::outage_tolerated(config) && error.is_connection_failure() => {
            tracing::warn!(
                "database connection failed before setup; continuing without a database because allow_requests_on_db_unavailable is enabled"
            );
            return Ok(None);
        }
        Err(error) => return Err(DatabaseStepError::Start(Box::new(error))),
    };
    let Some(pool) = &running.pool else {
        running.close().await;
        return Err(DatabaseStepError::NoPool);
    };
    let failed = &availability.writer_unavailable;
    failed.store(!pool.is_connected(), Ordering::SeqCst);
    if let Some(reader_error) = &reader_failure
        && pool.is_connected()
    {
        report_reader_failure(reader_error);
    }
    let handle = DatabaseHandle {
        store: Arc::new(pool.store()),
        availability,
    };
    finish(config, inputs, running, handle, Some(url))
        .await
        .map(Some)
}
async fn finish(
    config: &Config,
    inputs: LifecycleInputs,
    running: Running,
    handle: DatabaseHandle,
    url: Option<SecretString>,
) -> Result<OpenDatabase, DatabaseStepError> {
    let state = Arc::new(ProxyState::default());
    let (lifecycle, failure) =
        lifecycle::start(config, inputs, &handle, running.pool.as_ref(), url, &state).await;
    if let Some(source) = failure {
        if !settings::outage_tolerated(config) || !source.is_connection_failure() {
            lifecycle.stop().await;
            running.shutdown().await;
            return Err(DatabaseStepError::Lifecycle(Box::new(source)));
        }
        tracing::warn!(
            "Retaining the connected Prisma client after a post-connect startup step failed: {source}. The DB health watchdog keeps probing and reconnects once the database recovers."
        );
    }
    Ok(OpenDatabase {
        running,
        handle,
        lifecycle,
        state,
    })
}
pub async fn run_migrations(
    handle: &DatabaseHandle,
    config: &Config,
    resolved_master_key: Option<&SecretString>,
) -> Result<Option<RotationOutcome>, DatabaseStepError> {
    let rotation = &config.sections.database_reencryption;
    let (Some(previous_key), Some(master_key)) =
        (&rotation.migrate_from_master_key, resolved_master_key)
    else {
        return Ok(None);
    };
    let cipher = DbCipher {
        settings: config.general_settings.cipher.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    };
    let request = MigrationRequest {
        previous_master_key: Some(previous_key),
        master_key: Some(master_key),
        salt_key_is_set: rotation.salt_key_is_set,
        cipher: &cipher,
        max_depth: rotation.max_recurse_depth,
    };
    let tolerated = settings::outage_tolerated(config);
    migrations::execute(handle, &request, [previous_key, master_key], tolerated).await
}
pub async fn migrate_passwords(handle: &DatabaseHandle) -> Result<String, DatabaseStepError> {
    let store = passwords::PostgresPasswords {
        store: Arc::clone(&handle.store),
        timeout: passwords::PASSWORD_MIGRATION_TIMEOUT,
        originals: Mutex::new(BTreeMap::new()),
        attempted: AtomicUsize::new(0),
        rewritten: AtomicUsize::new(0),
    };
    let hasher = PasswordHasher::new(OsSalts, passwords::PASSWORD_HASH_WORKERS);
    let report = migrate_passwords_to_scrypt(&store, &hasher).await?;
    if store.attempted.load(Ordering::SeqCst) == 0 {
        return Ok(report);
    }
    Ok(format!(
        "Migrated {} plaintext passwords to scrypt",
        store.rewritten.load(Ordering::SeqCst)
    ))
}
pub async fn migrate_agent_grants(
    registry: &AgentRegistry,
    handle: &DatabaseHandle,
) -> Result<AgentGrantMigration, DatabaseStepError> {
    let result = registry.migrate_legacy_grant_ids(&handle.store).await?;
    Ok(AgentGrantMigration {
        rewritten: result.rewritten,
        missed: result.missed,
    })
}
async fn redis_block(database: Option<PrismaClient<'_>>) -> Option<CoordinationRedisBlock> {
    let client = database?;
    let flags = client.availability;
    let store = if flags.reader_unavailable.load(Ordering::SeqCst) {
        client.writer
    } else {
        client.reader
    };
    let settings = DatabaseGeneralSettingsStore {
        store: Arc::new(store.clone()),
        availability: Availability::default(),
    };
    let persisted = persisted_settings(Some(&settings));
    match timeout(LIFECYCLE_OPERATION_TIMEOUT, persisted).await {
        Ok(Ok(Some(value))) => Some(CoordinationRedisBlock { value }),
        Ok(Ok(None)) => None,
        Ok(Err(error)) => {
            tracing::warn!("Could not read coordination_redis from the database: {error}");
            None
        }
        Err(_elapsed) => {
            tracing::warn!(
                "Could not read coordination_redis from the database: the lookup timed out"
            );
            None
        }
    }
}
pub async fn select_usage_redis(
    database: Option<PrismaClient<'_>>,
    config: &Config,
    context: &ResolveContext<'_>,
    wiring: &RedisCacheWiring,
    attach: &UsageAttach<'_>,
) -> Result<Option<Arc<RedisCache>>, DatabaseStepError> {
    let Some(block) = redis_block(database).await else {
        return Ok(None);
    };
    let section = settings::coordination_settings(config)?.litellm_settings;
    init_from_db(Some(&block), &section, context, wiring, attach)
        .await
        .map_err(|error| DatabaseStepError::Redis(Box::new(error)))
}
pub async fn build_buffer_redis(
    config: &Config,
    usage_redis: Option<&Arc<RedisCache>>,
    environment: &BTreeMap<String, String>,
    wiring: &RedisCacheWiring,
) -> Result<Option<Arc<RedisCache>>, DatabaseStepError> {
    let settings = settings::coordination_settings(config)?;
    buffer_redis(&settings.general_settings, usage_redis, wiring, environment)
        .await
        .map_err(|error| DatabaseStepError::Redis(Box::new(error)))
}
pub fn build_redis_wiring<Sink>(
    config: &Config,
    inputs: RedisWiringInputs<Sink>,
) -> Result<RedisCacheWiring, DatabaseStepError>
where
    Sink: ServiceEventSink + 'static,
{
    let hooks = ServiceEventHooks::start(inputs.sink, inputs.success_clock, inputs.call_ids)?;
    let primitives = &config.sections.redis_cache_primitives;
    Ok(RedisCacheWiring {
        factory: inputs.factory,
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(hooks),
        policy: RedisFailureSettings::from(&config.sections.redis_failure_policy),
        clock: inputs.breaker_clock,
        default_ttl: config.sections.redis_cache.default_ttl,
        default_major_version: primitives.default_redis_major_version,
    })
}
