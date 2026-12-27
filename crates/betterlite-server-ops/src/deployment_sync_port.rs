use std::future::Future;
use std::pin::Pin;

use betterlite_router::router_runtime_settings::RouterRuntimeSettings;

mod tests;

// B8381's DeploymentSync lives in the binary crate, so the config write routes reach it through this port
pub trait DeploymentSyncPort: Send + Sync {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;

    // A standalone router has no deployment sync publishing its full settings.
    fn router_settings(&self) -> Option<RouterRuntimeSettings> {
        None
    }
}
