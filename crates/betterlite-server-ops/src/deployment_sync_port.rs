use std::future::Future;
use std::pin::Pin;
use std::sync::Weak;

use async_trait::async_trait;

use betterlite_router::router_runtime_settings::RouterRuntimeSettings;

mod tests;

#[async_trait]
pub trait SettingsObserver: Send + Sync {
    async fn publish_settings(&self);
}

// B8381's DeploymentSync lives in the binary crate, so the config write routes reach it through this port
pub trait DeploymentSyncPort: Send + Sync {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;

    fn observe_settings(&self, _observer: Weak<dyn SettingsObserver>) {}

    // A standalone router has no deployment sync publishing its full settings.
    fn router_settings(&self) -> Option<RouterRuntimeSettings> {
        None
    }
}
