use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _, AgentRegistryError};
use betterlite_config::sections::database_startup::startup::StartupSettings;
use betterlite_config::types::Config;
use betterlite_db::database_reencryption::MigrationError;
use betterlite_db::database_reencryption::outcome::MigrationOutcome;
use betterlite_db::database_reencryption::runner::migrate_if_requested;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::migration_ledger::lock::LockError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_server_management::password_policy::hashing::{OsSalts, PasswordHasher};
use betterlite_server_management::password_policy::migration::{
    MigrationError as PasswordError, migrate_passwords_to_scrypt,
};
use betterlite_server_ops::coord_redis_boot::env_refs::{EnvironmentSecrets, ResolveContext};
use betterlite_server_ops::coord_redis_boot::error::CoordRedisError;
use betterlite_server_ops::coord_redis_boot::init::{buffer_redis, init_from_db};
use betterlite_server_ops::database_startup::native::Running;
use betterlite_server_ops::database_startup::refresh::CredentialRefresh;
use betterlite_server_ops::database_startup::serving::StartupError;
use betterlite_server_ops::redis_cache_wiring::hooks::ServiceEventHooksError;
use thiserror::Error;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::ports::AgentGrantMigration;

mod open;
mod passwords;
mod redis;
mod settings;
mod tests;

const PASSWORD_HASH_WORKERS: usize = 2;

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
    #[error("the stored values could not be migrated: {message}")]
    StoredValues {
        message: Box<str>,
        #[source]
        source: Box<MigrationError>,
    },
    #[error("the password migration failed")]
    Passwords {
        #[source]
        source: Box<PasswordError<DbError>>,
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
}

pub struct OpenDatabase {
    pub running: Running,
    pub handle: DatabaseHandle,
}

pub async fn open_database(
    config: &Config,
    environment: &BTreeMap<String, String>,
    refresh: Option<Arc<dyn CredentialRefresh>>,
    availability: Arc<Availability>,
) -> Result<Option<OpenDatabase>, DatabaseStepError> {
    let mut settings = StartupSettings::from_config(config);
    settings.database_url = settings::environment_url(environment, "DATABASE_URL");
    settings.direct_url = settings::environment_url(environment, "DIRECT_URL");
    if settings.database_url.is_none() {
        return Ok(None);
    }
    let (running, handle) = open::start(settings, refresh, availability).await?;
    Ok(Some(OpenDatabase { running, handle }))
}

pub async fn run_migrations(
    handle: &DatabaseHandle,
    config: &Config,
) -> Result<Option<MigrationOutcome>, DatabaseStepError> {
    let cipher = settings::database_cipher(config);
    let Some(request) = settings::migration_request(config, &cipher) else {
        return Ok(None);
    };
    let session = handle
        .store
        .session()
        .await
        .map_err(|source| DatabaseStepError::Session {
            source: Box::new(source),
        })?;
    let linked = Some(&session);
    let log = |line: &str| -> Result<(), MigrationError> {
        tracing::warn!("{line}");
        Ok(())
    };
    let outcome = migrate_if_requested(&request, move || Ok(linked), log, |failure| Err(failure))
        .await
        .map_err(|failure| DatabaseStepError::StoredValues {
            message: failure.message.into_boxed_str(),
            source: Box::new(failure.cause),
        })?;
    Ok(outcome)
}

pub async fn migrate_passwords(handle: &DatabaseHandle) -> Result<String, DatabaseStepError> {
    let store = passwords::PostgresPasswords {
        store: Arc::clone(&handle.store),
    };
    let hasher = PasswordHasher::new(OsSalts, PASSWORD_HASH_WORKERS);
    let result = migrate_passwords_to_scrypt(&store, &hasher)
        .await
        .map_err(|source| DatabaseStepError::Passwords {
            source: Box::new(source),
        })?;
    Ok(result)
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
    environment: &BTreeMap<String, String>,
    factory: Arc<LiveClientFactory>,
) -> Result<Option<Arc<RedisCache>>, DatabaseStepError> {
    let Some(handle) = database else {
        return Ok(None);
    };
    let Some(block) = redis::persisted_redis_block(handle).await else {
        return Ok(None);
    };
    let coordination = settings::coordination_settings(config)?;
    let wiring = redis::build_wiring(config, factory)?;
    let secrets = EnvironmentSecrets;
    let context = ResolveContext {
        secrets: &secrets,
        env: environment,
    };
    let target = redis::NoRedisTarget;
    let attach = redis::usage_attach(&target);
    let cache = init_from_db(
        Some(&block),
        &coordination.litellm_settings,
        &context,
        &wiring,
        &attach,
    )
    .await
    .map_err(|source| DatabaseStepError::Redis {
        source: Box::new(source),
    })?;
    Ok(cache)
}

pub async fn build_buffer_redis(
    config: &Config,
    usage_redis: Option<&Arc<RedisCache>>,
    environment: &BTreeMap<String, String>,
    factory: Arc<LiveClientFactory>,
) -> Result<Option<Arc<RedisCache>>, DatabaseStepError> {
    let coordination = settings::coordination_settings(config)?;
    let wiring = redis::build_wiring(config, factory)?;
    let cache = buffer_redis(
        &coordination.general_settings,
        usage_redis,
        &wiring,
        environment,
    )
    .await
    .map_err(|source| DatabaseStepError::Redis {
        source: Box::new(source),
    })?;
    Ok(cache)
}
