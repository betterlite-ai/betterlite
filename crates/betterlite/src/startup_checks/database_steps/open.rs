use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::database_startup::startup::StartupSettings;
use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::db_lifecycle::DatabaseFailure as _;
use betterlite_server_ops::database_startup::native::{NativeDatabase, Running};
use betterlite_server_ops::database_startup::refresh::CredentialRefresh;

use super::{DatabaseStepError, OpenDatabase, lifecycle, settings};
use crate::deployment_sync::ports::DatabaseHandle;

pub(super) async fn start(
    settings: StartupSettings,
    refresh: Option<Arc<dyn CredentialRefresh>>,
    availability: Arc<Availability>,
) -> Result<(Running, DatabaseHandle), DatabaseStepError> {
    let database = NativeDatabase::packaged(settings, refresh).map_err(|source| {
        DatabaseStepError::Prepare {
            source: Box::new(source),
        }
    })?;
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
    let handle = DatabaseHandle {
        store: Arc::new(pool.store()),
        availability,
    };
    Ok((running, handle))
}

pub(super) async fn open(
    config: &Config,
    environment: &BTreeMap<String, String>,
    startup_settings: StartupSettings,
    refresh: Option<Arc<dyn CredentialRefresh>>,
    availability: Arc<Availability>,
) -> Result<Option<OpenDatabase>, DatabaseStepError> {
    let (running, handle) = match start(startup_settings, refresh, availability).await {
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
    finish(config, environment, running, handle).await.map(Some)
}

pub(super) async fn finish(
    config: &Config,
    environment: &BTreeMap<String, String>,
    mut running: Running,
    handle: DatabaseHandle,
) -> Result<OpenDatabase, DatabaseStepError> {
    let (lifecycle, failure) = lifecycle::start(config, environment, &handle).await;
    let Some(source) = failure else {
        return Ok(OpenDatabase {
            running,
            handle,
            lifecycle,
        });
    };
    if settings::outage_tolerated(config) && source.is_connection_failure() {
        tracing::warn!(
            "Retaining the connected Prisma client after a post-connect startup step failed: {source}. The DB health watchdog keeps probing and reconnects once the database recovers."
        );
        return Ok(OpenDatabase {
            running,
            handle,
            lifecycle,
        });
    }
    lifecycle.stop().await;
    running.shutdown().await;
    Err(DatabaseStepError::Lifecycle {
        source: Box::new(source),
    })
}
