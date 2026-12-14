use std::sync::Arc;

use betterlite_config::sections::database_startup::startup::StartupSettings;
use betterlite_db::database_replica::availability::Availability;
use betterlite_server_ops::database_startup::native::{NativeDatabase, NativePool, Running};
use betterlite_server_ops::database_startup::refresh::CredentialRefresh;

use super::DatabaseStepError;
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
    let store = running.pool.as_ref().map(NativePool::store);
    let Some(store) = store else {
        running.close().await;
        return Err(DatabaseStepError::NoPool);
    };
    let handle = DatabaseHandle {
        store: Arc::new(store),
        availability,
    };
    Ok((running, handle))
}
