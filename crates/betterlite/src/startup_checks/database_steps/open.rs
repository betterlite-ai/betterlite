use betterlite_db::auth_reconnect::probe::writer_select_one;
use secrecy::SecretString;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::time::timeout;

use betterlite_config::sections::database_startup::startup::StartupSettings;
use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::db_lifecycle::DatabaseFailure as _;
use betterlite_server_ops::database_startup::native::{NativeDatabase, Running};
use betterlite_server_ops::database_startup::refresh::CredentialRefresh;

use super::lifecycle::{LIFECYCLE_OPERATION_TIMEOUT, LifecycleInputs};
use super::{DatabaseStepError, OpenDatabase, lifecycle, settings};
use crate::deployment_sync::ports::DatabaseHandle;

pub(super) async fn start(
    settings: StartupSettings,
    refresh: Option<Arc<dyn CredentialRefresh>>,
    availability: Arc<Availability>,
    inputs: &LifecycleInputs,
) -> Result<(Running, DatabaseHandle), DatabaseStepError> {
    let mut database = NativeDatabase::packaged(settings, refresh).map_err(|source| {
        DatabaseStepError::Prepare {
            source: Box::new(source),
        }
    })?;
    if let Some(reader) = &inputs.reader {
        let connected = match &reader.pool {
            Some(pool) => matches!(
                timeout(LIFECYCLE_OPERATION_TIMEOUT, writer_select_one(pool)).await,
                Ok(Ok(()))
            ),
            None => false,
        };
        database = database.with_reader_status(connected);
        let reader_unavailable = &availability.reader_unavailable;
        reader_unavailable.store(!connected, Ordering::SeqCst);
    }
    let mut running = database
        .start()
        .await
        .map_err(|source| DatabaseStepError::Start {
            source: Box::new(source),
        })?;
    let Some(pool) = running.pool.as_ref() else {
        running.close().await;
        return Err(DatabaseStepError::NoPool);
    };
    let writer_unavailable = &availability.writer_unavailable;
    writer_unavailable.store(running.heartbeat.is_none(), Ordering::SeqCst);
    let handle = DatabaseHandle {
        store: Arc::new(pool.store()),
        availability,
    };
    Ok((running, handle))
}

pub(super) async fn open(
    config: &Config,
    inputs: LifecycleInputs,
    startup_settings: StartupSettings,
    refresh: Option<Arc<dyn CredentialRefresh>>,
    availability: Arc<Availability>,
) -> Result<Option<OpenDatabase>, DatabaseStepError> {
    let url = startup_settings.database_url.clone();
    let (running, handle) = match start(startup_settings, refresh, availability, &inputs).await {
        Ok(opened) => opened,
        Err(error) => {
            if let DatabaseStepError::Start { source } = &error
                && settings::outage_tolerated(config)
                && source.is_connection_failure()
            {
                tracing::warn!(
                    "database connection failed before setup; continuing without a database because allow_requests_on_db_unavailable is enabled"
                );
                return Ok(None);
            }
            return Err(error);
        }
    };
    finish(config, inputs, running, handle, url).await.map(Some)
}

pub(super) async fn finish(
    config: &Config,
    inputs: LifecycleInputs,
    running: Running,
    handle: DatabaseHandle,
    url: Option<SecretString>,
) -> Result<OpenDatabase, DatabaseStepError> {
    let (lifecycle, failure) =
        lifecycle::start(config, inputs, &handle, running.pool.as_ref(), url).await;
    if let Some(source) = failure {
        if !settings::outage_tolerated(config) || !source.is_connection_failure() {
            lifecycle.stop().await;
            running.shutdown().await;
            return Err(DatabaseStepError::Lifecycle {
                source: Box::new(source),
            });
        }
        tracing::warn!(
            "Retaining the connected Prisma client after a post-connect startup step failed: {source}. The DB health watchdog keeps probing and reconnects once the database recovers."
        );
    }
    Ok(OpenDatabase {
        running,
        handle,
        lifecycle,
    })
}
