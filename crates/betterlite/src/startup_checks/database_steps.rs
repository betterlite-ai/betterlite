use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _, AgentRegistryError};
use betterlite_config::sections::database_startup::startup::StartupSettings;
use betterlite_config::types::Config;
use betterlite_db::database_reencryption::outcome::MigrationOutcome;
use betterlite_db::database_reencryption::runner::MigrationRequest;
use betterlite_db::database_replica::availability::Availability;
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
use betterlite_server_ops::database_startup::native::Running;
use betterlite_server_ops::database_startup::refresh::CredentialRefresh;
use betterlite_server_ops::database_startup::serving::StartupError;
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheWiring;
use betterlite_server_ops::redis_cache_wiring::hooks::{
    CallIdGenerator, ServiceEventHooks, ServiceEventHooksError,
};
use secrecy::SecretString;
use thiserror::Error;

use self::lifecycle::LifecycleInputs;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::ports::AgentGrantMigration;

pub mod lifecycle;
mod migrations;
mod open;
pub mod passwords;
mod redis;
pub mod settings;
pub mod stored_values;
mod tests;

#[derive(Debug, Error)]
pub enum DatabaseStepError {
    #[error("the database startup could not be prepared")]
    Prepare {
        #[source]
        source: Box<LockError>,
    },
    #[error("the database startup failed")]
    Start {
        #[source]
        source: Box<StartupError>,
    },
    #[error("the database startup opened no connection pool")]
    NoPool,
    #[error("the database session could not be opened")]
    Session {
        #[source]
        source: Box<DbError>,
    },
    #[error("the stored values could not be migrated: {source}")]
    StoredValues {
        #[source]
        source: Box<stored_values::StoredValuesFailure>,
    },
    #[error("the password migration failed")]
    Passwords {
        #[source]
        source: Box<PasswordError<passwords::PasswordStoreError>>,
    },
    #[error("the agent grant migration failed")]
    AgentGrants {
        #[source]
        source: Box<AgentRegistryError>,
    },
    #[error("the coordination Redis selection failed")]
    Redis {
        #[source]
        source: Box<CoordRedisError>,
    },
    #[error("the Redis service event hooks could not start")]
    RedisHooks {
        #[source]
        source: Box<ServiceEventHooksError>,
    },
    #[error("the database lifecycle startup failed")]
    Lifecycle {
        #[source]
        source: Box<lifecycle::LifecycleDatabaseError>,
    },
}

pub struct OpenDatabase {
    pub running: Running,
    pub handle: DatabaseHandle,
    pub lifecycle: lifecycle::DatabaseLifecycle,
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
    let mut startup_settings = StartupSettings::from_config(config);
    startup_settings.database_url = settings::environment_url(environment, "DATABASE_URL");
    startup_settings.direct_url = settings::environment_url(environment, "DIRECT_URL");
    if startup_settings.database_url.is_none() {
        return Ok(None);
    }
    open::open(config, inputs, startup_settings, refresh, availability).await
}

pub async fn run_migrations(
    handle: &DatabaseHandle,
    config: &Config,
    resolved_master_key: Option<&SecretString>,
) -> Result<Option<MigrationOutcome>, DatabaseStepError> {
    let Some(previous_key) = config
        .sections
        .database_reencryption
        .migrate_from_master_key
        .as_ref()
    else {
        return Ok(None);
    };
    let Some(master_key) = resolved_master_key else {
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
        salt_key_is_set: config.sections.database_reencryption.salt_key_is_set,
        cipher: &cipher,
        max_depth: config.sections.database_reencryption.max_recurse_depth,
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
    let report = migrate_passwords_to_scrypt(&store, &hasher)
        .await
        .map_err(|source| DatabaseStepError::Passwords {
            source: Box::new(source),
        })?;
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
    let result = registry
        .migrate_legacy_grant_ids(&handle.store)
        .await
        .map_err(|source| DatabaseStepError::AgentGrants {
            source: Box::new(source),
        })?;
    Ok(AgentGrantMigration {
        rewritten: result.rewritten,
        missed: result.missed,
    })
}

pub async fn select_usage_redis(
    database: Option<&DatabaseHandle>,
    config: &Config,
    context: &ResolveContext<'_>,
    wiring: &RedisCacheWiring,
    attach: &UsageAttach<'_>,
) -> Result<Option<Arc<RedisCache>>, DatabaseStepError> {
    let Some(handle) = database else {
        return Ok(None);
    };
    let Some(block) = redis::persisted_redis_block(handle).await else {
        return Ok(None);
    };
    let coordination = settings::coordination_settings(config)?;
    init_from_db(
        Some(&block),
        &coordination.litellm_settings,
        context,
        wiring,
        attach,
    )
    .await
    .map_err(|source| DatabaseStepError::Redis {
        source: Box::new(source),
    })
}

pub async fn build_buffer_redis(
    config: &Config,
    usage_redis: Option<&Arc<RedisCache>>,
    environment: &BTreeMap<String, String>,
    wiring: &RedisCacheWiring,
) -> Result<Option<Arc<RedisCache>>, DatabaseStepError> {
    let coordination = settings::coordination_settings(config)?;
    buffer_redis(
        &coordination.general_settings,
        usage_redis,
        wiring,
        environment,
    )
    .await
    .map_err(|source| DatabaseStepError::Redis {
        source: Box::new(source),
    })
}

pub fn build_redis_wiring<Sink>(
    config: &Config,
    inputs: RedisWiringInputs<Sink>,
) -> Result<RedisCacheWiring, DatabaseStepError>
where
    Sink: ServiceEventSink + 'static,
{
    let RedisWiringInputs {
        factory,
        sink,
        success_clock,
        call_ids,
        breaker_clock,
    } = inputs;
    let hooks = ServiceEventHooks::start(sink, success_clock, call_ids).map_err(|source| {
        DatabaseStepError::RedisHooks {
            source: Box::new(source),
        }
    })?;
    Ok(RedisCacheWiring {
        factory,
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(hooks),
        policy: RedisFailureSettings::from(&config.sections.redis_failure_policy),
        clock: breaker_clock,
        default_ttl: config.sections.redis_cache.default_ttl,
        default_major_version: config
            .sections
            .redis_cache_primitives
            .default_redis_major_version,
    })
}
