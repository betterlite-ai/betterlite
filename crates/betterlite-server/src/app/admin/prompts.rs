use std::sync::Arc;

use axum::Router;
use betterlite_db::database_replica::availability::Availability;
use betterlite_models::prompt_contracts::PromptManagementClient;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::callbacks::PromptCallbackManager;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use tokio::sync::Mutex;

use self::table::PromptStore;
use crate::state::ServerState;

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
    let table = shared.db.as_ref().map(|db| PromptStore {
        db: Arc::clone(db),
        availability: Arc::new(Availability::default()),
        publish: redis_config_change_publisher(shared.redis.usage.clone()),
    });
    let PromptRouters { read, write } = PromptRouters::from_registry(
        Arc::clone(&shared.prompts),
        table,
        Arc::new(Mutex::new(CallbackEvents)),
    );
    router.merge(read).merge(write)
}

// The shared prompt registry owns the live clients. Keep their contents out of the tracing sink.
struct CallbackEvents;

impl PromptCallbackManager for CallbackEvents {
    fn add_litellm_callback(&mut self, _callback: &PromptManagementClient) {
        tracing::debug!("registered prompt callback");
    }

    fn remove_callback_from_all_lists(&mut self, _callback: &PromptManagementClient) {
        tracing::debug!("removed prompt callback");
    }
}
