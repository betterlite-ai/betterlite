use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, PoisonError, Weak};

use betterlite_router::router_runtime_settings::RouterRuntimeSettings;
use betterlite_server_ops::deployment_sync_port::{DeploymentSyncPort, SettingsObserver};

use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::ports::DatabaseHandle;

// The config write routes call add_deployment(prisma_client); without one there is nothing to reconcile
pub struct SyncPortAdapter {
    pub sync: Arc<DeploymentSync>,
    pub database: Option<DatabaseHandle>,
}

impl DeploymentSyncPort for SyncPortAdapter {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let Some(database) = &self.database else {
                return;
            };
            let _outcome = Box::pin(self.sync.add_deployment(Some(database.client()))).await;
        })
    }

    fn observe_settings(&self, observer: Weak<dyn SettingsObserver>) {
        let mut slot = self
            .sync
            .settings
            .observer
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = Some(observer);
    }

    fn router_settings(&self) -> Option<RouterRuntimeSettings> {
        Some(
            self.sync
                .router_settings
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
    }
}
