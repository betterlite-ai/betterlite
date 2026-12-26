use std::sync::Arc;

use betterlite_models::fetch_policy::client::CatalogClient;
use betterlite_models::fetch_policy::retry::{CatalogSleeper, JitterSource};
use betterlite_models::reload::{CatalogService, FetchLimits};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

// what the import-time load reads: the one service, its fetch, and the runtime its background retry lives on
pub(super) struct CostMapSeed<C, S, J> {
    pub(super) service: Arc<CatalogService>,
    pub(super) client: Arc<C>,
    pub(super) sleeper: Arc<S>,
    pub(super) jitter: J,
    pub(super) tasks: TaskTracker,
    // stop cancels only health_cancel before it waits on the tracker, so the retry ends on that token
    pub(super) cancel: CancellationToken,
}

// get_model_cost_map at import: the bundled map when local, else one fetch with the bundled fallback and a retry thread
pub(super) async fn seed_cost_map<C, S, J>(seed: CostMapSeed<C, S, J>)
where
    C: CatalogClient + Send + Sync + 'static,
    S: CatalogSleeper + 'static,
    J: JitterSource + Send + 'static,
{
    let CostMapSeed {
        service,
        client,
        sleeper,
        jitter,
        tasks,
        cancel,
    } = seed;
    let outcome = service
        .startup(FetchLimits::default(), client, sleeper, jitter)
        .await;
    if let Some(retry) = outcome.retry {
        let _retry = tasks.spawn(async move {
            let _outcome = cancel.run_until_cancelled(retry.run(service)).await;
        });
    }
}

mod tests;
