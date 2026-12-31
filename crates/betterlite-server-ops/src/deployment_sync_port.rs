use std::future::{Future, ready};
use std::pin::Pin;
use std::time::Duration;
use tokio::time::timeout;

use betterlite_router::router_runtime_settings::RouterRuntimeSettings;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;

mod tests;

// B8381's DeploymentSync lives in the binary crate, so the config write routes reach it through this port
pub trait DeploymentSyncPort: Send + Sync {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;

    fn add_with_outcome(&self) -> Pin<Box<dyn Future<Output = ReconcileOutcome> + Send + '_>> {
        Box::pin(async move {
            self.add_deployment().await;
            ReconcileOutcome::default()
        })
    }

    // clear_cache already holds MODEL_RECONCILE_LOCK, so the public wrapper would deadlock.
    fn add_deployment_locked(&self) -> Pin<Box<dyn Future<Output = ReconcileOutcome> + Send + '_>> {
        Box::pin(ready(ReconcileOutcome::default()))
    }

    // A standalone router has no deployment sync publishing its full settings.
    fn router_settings(&self) -> Option<RouterRuntimeSettings> {
        None
    }
}

pub const RELOAD_DEADLINE: Duration = Duration::from_secs(60);

// Bound the entire post-write reconcile, including time spent waiting for the lock.
pub async fn bounded_reload<F>(reload: F) -> ReconcileOutcome
where
    F: Future<Output = ReconcileOutcome>,
{
    timeout(RELOAD_DEADLINE, reload)
        .await
        .inspect_err(|elapsed| {
            tracing::warn!(%elapsed, "the router reload after a model write did not finish in time");
        })
        .unwrap_or_default()
}
