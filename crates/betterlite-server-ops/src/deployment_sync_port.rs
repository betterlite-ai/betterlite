use std::future::Future;
use std::pin::Pin;

use betterlite_router::router_runtime_settings::RouterRuntimeSettings;

mod tests;

// B8381's DeploymentSync lives in the binary crate, so the config write routes reach it through this port
pub trait DeploymentSyncPort: Send + Sync {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    // No sync means the startup router still owns every setting.
    fn router_settings(&self) -> RouterRuntimeSettings {
        RouterRuntimeSettings::default()
    }
}
