use std::sync::Arc;

use axum::Router;
use betterlite_models::prompt_contracts::PromptManagementClient;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::callbacks::PromptCallbackManager;
use tokio::sync::Mutex;

use self::table::PromptTable;
use crate::routes::prompts::write::state::PromptWriteState;
use crate::routes::prompts::{read, write};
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

pub(crate) fn mount_prompts(router: Router, state: &Arc<ServerState>) -> Router {
    let shared = &state.shared;
    let table = shared
        .db
        .as_ref()
        .map(|store| PromptTable(Arc::clone(store)));
    let reader = read::PromptReadState {
        table: table.clone().map(Arc::new),
        prompts: Arc::clone(&shared.prompts),
    };
    let writer = PromptWriteState {
        table,
        registry: Arc::clone(&shared.prompts),
        callbacks: Arc::new(Mutex::new(CallbackEvents)),
    };
    router
        .merge(read::routes(reader))
        .merge(write::routes(Arc::new(writer)))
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
