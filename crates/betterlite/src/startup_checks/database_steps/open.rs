use super::lifecycle::postgres::{probe_reader, report_reader_failure};
use super::lifecycle::{LifecycleDatabaseError, LifecycleInputs, ServingPools};
use super::settings;
use super::{DatabasePrepareError, DatabaseStepError, OpenDatabase};
use crate::deployment_sync::ports::DatabaseHandle;
use betterlite_config::sections::database_startup::startup::StartupSettings;
use betterlite_config::types::Config;
use betterlite_db::database_refresh::handle::PoolHandle as _;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::db_lifecycle::DatabaseFailure as _;
use betterlite_server_ops::database_startup::native::PoolInputs;
use betterlite_server_ops::database_startup::native::{NativeDatabase, Running};
use betterlite_server_ops::database_startup::refresh::PoolCredentials;
use betterlite_server_ops::database_startup::tokens::production_credentials;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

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

pub async fn open_database(
    config: &Config,
    environment: &BTreeMap<String, String>,
    credentials: Option<Arc<dyn PoolCredentials>>,
    availability: Arc<Availability>,
    inputs: LifecycleInputs,
) -> Result<Option<OpenDatabase>, DatabaseStepError> {
    let mut startup = StartupSettings::from_config(config);
    let Some(url) = settings::environment_url(environment, "DATABASE_URL") else {
        return Ok(None);
    };
    startup.database_url = Some(url.clone());
    startup.direct_url = settings::environment_url(environment, "DIRECT_URL");
    let credentials = match credentials {
        Some(credentials) => Some(credentials),
        None => Some(Arc::new(
            production_credentials(config, environment, tokio::runtime::Handle::current())
                .map_err(DatabasePrepareError::from)?,
        ) as Arc<dyn PoolCredentials>),
    };
    let pools = pool_inputs(environment, credentials, &availability);
    let reader = probe_lifecycle_reader(&inputs, &pools).await;
    let database = NativeDatabase::packaged(startup, pools).map_err(DatabasePrepareError::from)?;
    let mut running = match database.with_reader_status(reader.up).start().await {
        Ok(running) => running,
        Err(error)
            if super::settings::outage_tolerated(config) && error.is_connection_failure() =>
        {
            tracing::warn!(
                "database connection failed before setup; continuing without a database because allow_requests_on_db_unavailable is enabled"
            );
            return Ok(None);
        }
        Err(error) => return Err(DatabaseStepError::Start(Box::new(error))),
    };
    let Some(serving) = &running.pool else {
        running.close().await;
        return Err(DatabaseStepError::NoPool);
    };
    let connected = serving.writer.is_connected();
    availability
        .writer_unavailable
        .store(!connected, Ordering::SeqCst);
    if connected && let Some(reader_error) = &reader.failure {
        report_reader_failure(reader_error);
    }
    let handle = DatabaseHandle {
        store: Arc::new(serving.writer.store()),
        availability,
    };
    finish(config, inputs, running, handle, Some(url))
        .await
        .map(Some)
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
    let (lifecycle, failure) = super::lifecycle::start(config, inputs, &handle, pools, url).await;
    if let Some(source) = failure {
        if !super::settings::outage_tolerated(config) || !source.is_connection_failure() {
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
