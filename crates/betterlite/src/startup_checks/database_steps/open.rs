use super::lifecycle::postgres::probe_reader;
use super::lifecycle::{self, LifecycleDatabaseError, LifecycleInputs, ServingPools};
use super::settings;
use super::{DatabasePrepareError, DatabaseStepError, OpenDatabase};
use crate::deployment_sync::ports::DatabaseHandle;
use betterlite_config::sections::database_startup::startup::StartupSettings;
use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::db_lifecycle::DatabaseFailure as _;
use betterlite_server_ops::database_startup::native::PoolInputs;
use betterlite_server_ops::database_startup::native::{NativeDatabase, Running};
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

pub(super) async fn finish(
    config: &Config,
    inputs: LifecycleInputs,
    running: Running,
    handle: DatabaseHandle,
    url: Option<SecretString>,
) -> Result<OpenDatabase, DatabaseStepError> {
    let state = Arc::clone(&inputs.state);
    let Some(serving) = running.pool.as_ref() else {
        running.shutdown().await;
        return Err(DatabaseStepError::NoPool);
    };
    let pools = ServingPools {
        writer: &serving.writer,
        reader: serving.reader.as_ref(),
    };
    let (lifecycle, failure) = lifecycle::start(config, inputs, &handle, pools, url).await;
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
