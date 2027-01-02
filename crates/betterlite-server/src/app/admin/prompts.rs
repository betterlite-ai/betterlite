use std::sync::Arc;

use axum::Router;
use betterlite_prompts::registry::prompt_registry::RegistryPromptCallbacks;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use tokio::sync::Mutex;

use self::table::PromptStore;
use crate::state::ServerState;
use crate::state::shared::shared_stores;

mod table;
mod tests;

pub(crate) const PATHS: [&str; 5] = [
    "/prompts",
    "/prompts/list",
    "/prompts/{prompt_id}",
    "/prompts/{prompt_id}/info",
    "/prompts/{prompt_id}/versions",
];

pub(crate) struct PromptRouters {
    pub(crate) read: Router,
    pub(crate) write: Router,
}

pub(crate) fn mount_prompts(router: Router, state: &Arc<ServerState>) -> Router {
    let shared = &state.shared;
    let table = shared_stores(shared).map(|stores| PromptStore {
        stores,
        publish: redis_config_change_publisher(shared.redis.usage.clone()),
    });
    let PromptRouters { read, write } = PromptRouters::from_registry(
        Arc::clone(&shared.prompts),
        table,
        Arc::new(Mutex::new(RegistryPromptCallbacks {
            registry: Arc::clone(&shared.callbacks),
        })),
    );
    router.merge(read).merge(write)
}
