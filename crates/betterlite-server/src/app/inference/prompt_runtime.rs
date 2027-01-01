pub mod error;
pub mod managers;
pub mod templates;
mod tests;
pub mod transport;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_core::api::prompt_hook_dispatch::PromptHookDispatch;
use betterlite_core::api::prompt_hook_dispatch::hook_call::{
    AsyncPromptCallRequest, async_completion_prompt,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_prompts::orchestration::prompt_orchestration::{
    ChatCompletionPrompt, PromptOrchestrationError,
};
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use tokio::sync::RwLock;

use self::managers::SpecManagers;
use crate::app::callbacks::catalog::prompt_factory::PromptLoggerFactory;
use crate::app::callbacks::catalog::prompt_factory::error::PromptFactoryError;
use crate::proxy_logging::state::callbacks::set_prompt_templates;
use crate::state::ServerState;

// the process's one prompt factory, callback order and registry, over which each call builds its own dispatch
pub struct PromptRuntime {
    pub factory: Arc<PromptLoggerFactory>,
    pub callbacks: Vec<String>,
    pub registry: Arc<RwLock<InMemoryPromptRegistry>>,
    pub vector_stores: Arc<VectorStores>,
    pub managers: SpecManagers,
}

impl PromptRuntime {
    // LiteLLM's async_get_chat_completion_prompt on the call's own logging object, never a copy of it
    pub async fn async_prompt(
        &self,
        logging: &mut LoggingState,
        request: AsyncPromptCallRequest<'_, PromptFactoryError>,
    ) -> Result<ChatCompletionPrompt, PromptOrchestrationError<PromptFactoryError>> {
        let mut managers = self.factory.configured(&self.callbacks);
        let mut callbacks = managers.clone();
        let stores = self.vector_stores.store_snapshot();
        let mut dispatch = PromptHookDispatch::new(
            logging,
            &mut managers,
            &mut callbacks,
            self.factory.as_ref(),
            stores.as_ref(),
        );
        async_completion_prompt(&mut dispatch, request).await
    }
}

// callbacks::start has filled the callback slot, and no request is served before this returns
pub fn install_prompt_runtime(state: &Arc<ServerState>) {
    let runtime = PromptRuntime {
        factory: Arc::clone(&state.callback_loggers.prompt_factory),
        callbacks: state.config.sections.callback_settings.callbacks.clone(),
        registry: Arc::clone(&state.shared.prompts),
        vector_stores: Arc::clone(&state.shared.vector_stores),
        managers: SpecManagers {
            http: state.shared.http.clone(),
            built: Mutex::new(BTreeMap::new()),
        },
    };
    set_prompt_templates(&state.shared.proxy_logging, Arc::new(runtime));
}
