use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_router::request_scheduler::service::{RequestIdSource, RequestScheduler};
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_value_store::{Clock, StoreError, local_store};

// Router.scheduler: this worker's queue always, and the queue Redis shares when the config names a server
pub fn request_scheduler(
    config: &Config,
    shared: Option<RoutingStateStore>,
    clock: Clock,
) -> Result<Arc<RequestScheduler>, StoreError> {
    let local = local_store(&config.sections.local_ttl_cache, clock)?;
    // Router.schedule_acompletion's `str(uuid.uuid4())`
    let request_ids: RequestIdSource = Arc::new(|| {
        let generated = uuid::Uuid::new_v4();
        generated.to_string()
    });
    Ok(Arc::new(RequestScheduler::new(
        local,
        shared,
        config.sections.request_scheduler.clone(),
        request_ids,
    )))
}
