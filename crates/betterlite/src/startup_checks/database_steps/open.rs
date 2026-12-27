use super::lifecycle::postgres::probe_reader;
use super::lifecycle::reconnect::ReaderRefresh;
use super::lifecycle::{self, LifecycleDatabaseError, LifecycleInputs};
use super::settings;
use super::{DatabasePrepareError, DatabaseStepError, OpenDatabase};
use crate::deployment_sync::ports::DatabaseHandle;
use betterlite_config::sections::database_startup::startup::StartupSettings;
use betterlite_config::types::Config;
use betterlite_db::auth_reconnect::clock::ReconnectClock;
use betterlite_db::auth_reconnect::serving::{ReaderRecreate, ServingEngine, ServingReconnect};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::db_lifecycle::DatabaseFailure as _;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_ops::database_startup::native::PoolInputs;
use betterlite_server_ops::database_startup::native::{NativeDatabase, Running};
use betterlite_server_ops::database_startup::reader::NativePools;
use betterlite_server_ops::database_startup::refresh::PoolCredentials;
use betterlite_server_ops::database_startup::tokens::production_credentials;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::runtime::Handle;

pub(super) fn pool_inputs(
    environment: &BTreeMap<String, String>,
    credentials: Option<Arc<dyn PoolCredentials>>,
    availability: &Arc<Availability>,
) -> PoolInputs {
    PoolInputs {
        credentials,
        reader_url: settings::environment_url(environment, "DATABASE_URL_READ_REPLICA"),
        availability: Arc::clone(availability),
    }
}

// B10358's reader pool when DATABASE_URL_READ_REPLICA opened one, else the writer's own Arc so every read side is the writer
pub(super) fn reader_store(
    serving: &NativePools,
    writer: &Arc<PostgresStore>,
) -> Arc<PostgresStore> {
    serving.reader.as_ref().map_or_else(
        || Arc::clone(writer),
        |replica| Arc::new(replica.pool.store()),
    )
}

pub(super) struct LifecycleReader {
    pub(super) up: bool,
    pub(super) failure: Option<LifecycleDatabaseError>,
}

// with a reader URL the reader pool's own first session decides, so a lifecycle reader is probed only without one
pub(super) async fn probe_lifecycle_reader(
    inputs: &LifecycleInputs,
    pools: &PoolInputs,
) -> LifecycleReader {
    if pools.reader_url.is_some() {
        return LifecycleReader {
            up: false,
            failure: None,
        };
    }
    let generation = inputs.reader_generation.as_deref();
    let failure = probe_reader(inputs.reader.as_deref(), generation, &pools.availability).await;
    LifecycleReader {
        up: inputs.reader.is_some() && failure.is_none(),
        failure,
    }
}

// a caller that passes no credentials gets the production minters for the configured token switches
pub(super) fn resolve_credentials(
    config: &Config,
    environment: &BTreeMap<String, String>,
    supplied: Option<Arc<dyn PoolCredentials>>,
) -> Result<Arc<dyn PoolCredentials>, DatabasePrepareError> {
    if let Some(given) = supplied {
        return Ok(given);
    }
    let minted = production_credentials(config, environment, Handle::current())?;
    let resolved: Arc<dyn PoolCredentials> = Arc::new(minted);
    Ok(resolved)
}

pub(super) async fn start_database(
    config: &Config,
    startup: StartupSettings,
    pools: PoolInputs,
    reader_up: bool,
) -> Result<Option<Running>, DatabaseStepError> {
    let database = NativeDatabase::packaged(startup, pools).map_err(DatabasePrepareError::from)?;
    match database.with_reader_status(reader_up).start().await {
        Ok(running) => Ok(Some(running)),
        Err(error) if settings::outage_tolerated(config) && error.is_connection_failure() => {
            tracing::warn!(
                "database connection failed before setup; continuing without a database because allow_requests_on_db_unavailable is enabled"
            );
            Ok(None)
        }
        Err(error) => Err(DatabaseStepError::Start(Box::new(error))),
    }
}

// one reconnect per opened database, so the watchdog, the object sync reads and the settings reloads share one cooldown and failure count
fn serving_reconnect(
    config: &Config,
    clock: &Arc<dyn ReconnectClock>,
    serving: &NativePools,
    availability: &Arc<Availability>,
    url: Option<SecretString>,
) -> Arc<ServingReconnect> {
    let reader = serving
        .reader
        .as_ref()
        .map(|replica| -> Arc<dyn ReaderRecreate> {
            Arc::new(ReaderRefresh {
                refresh: Arc::clone(&replica.refresh),
            })
        });
    let engine = ServingEngine {
        pool: Arc::clone(&serving.writer),
        availability: Arc::clone(availability),
        reader,
    };
    let settings = config.sections.auth_reconnect;
    Arc::new(ServingReconnect::new(
        engine,
        settings,
        Arc::clone(clock),
        url,
    ))
}

pub(super) async fn finish(
    config: &Config,
    inputs: LifecycleInputs,
    running: Running,
    mut handle: DatabaseHandle,
    url: Option<SecretString>,
) -> Result<OpenDatabase, DatabaseStepError> {
    let state = Arc::clone(&inputs.state);
    let Some(serving) = running.pool.as_ref() else {
        running.shutdown().await;
        return Err(DatabaseStepError::NoPool);
    };
    let reconnect = serving_reconnect(config, &inputs.clock, serving, &handle.availability, url);
    handle.reconnect = Some(Arc::clone(&reconnect));
    let reader_pool = serving.reader.as_ref();
    let (lifecycle, failure) =
        lifecycle::start(config, inputs, &handle, reader_pool, reconnect).await;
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
