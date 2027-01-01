pub(crate) mod chat;
pub mod error;
pub mod managers;
pub(crate) mod pre_call;
pub(crate) mod responses;
mod router;
pub(super) mod sdk;
pub mod templates;
mod tests;
pub mod transport;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock as CallbackLock, Weak};

use betterlite_core::api::prompt_hook_dispatch::PromptHookDispatch;
use betterlite_core::api::prompt_hook_dispatch::hook_call::{
    AsyncPromptCallRequest, PromptCallRequest, async_completion_prompt, get_chat_completion_prompt,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::orchestration::prompt_orchestration::{
    ChatCompletionPrompt, PromptOrchestrationError,
};
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_redact::secret::Redactor;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use tokio::sync::RwLock;

use self::managers::SpecManagers;
use crate::app::callbacks::catalog::prompt_factory::error::PromptFactoryError;
use crate::app::callbacks::catalog::prompt_factory::{FactoryManager, PromptLoggerFactory};
use crate::proxy_logging::state::callbacks::set_prompt_templates;
use crate::state::ServerState;

// the process's one prompt factory, callback order and registry, over which each call builds its own dispatch
pub struct PromptRuntime {
    pub factory: Arc<PromptLoggerFactory>,
    callbacks: Weak<CallbackLock<CallbackRegistry>>,
    redactor: Arc<Redactor>,
    pub registry: Arc<RwLock<InMemoryPromptRegistry>>,
    pub vector_stores: Arc<VectorStores>,
    pub managers: SpecManagers,
}

enum Hook<'call> {
    Blocking(PromptCallRequest<'call, PromptFactoryError>),
    Async(AsyncPromptCallRequest<'call, PromptFactoryError>),
}

impl PromptRuntime {
    #[must_use]
    pub(crate) fn for_server(state: &ServerState) -> &Arc<Self> {
        state.callback_loggers.prompts.get_or_init(|| {
            Arc::new(Self {
                factory: Arc::clone(&state.callback_loggers.prompt_factory),
                // The registry holds its resolver, which shares this slot.
                callbacks: Arc::downgrade(&state.shared.callbacks),
                registry: Arc::clone(&state.shared.prompts),
                vector_stores: Arc::clone(&state.shared.vector_stores),
                redactor: Arc::clone(&state.redactor),
                managers: SpecManagers {
                    http: state.shared.http.clone(),
                    built: Mutex::new(BTreeMap::new()),
                },
            })
        })
    }

    fn configured(&self) -> Vec<FactoryManager> {
        let Some(callbacks) = self.callbacks.upgrade() else {
            return Vec::new();
        };
        let names: Vec<_> = callbacks
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .list_identities(CallbackList::Callbacks)
            .iter()
            .map(|entry| entry.class_name.clone())
            .collect();
        self.factory.configured(&names)
    }

    async fn dispatch(
        &self,
        logging: &mut LoggingState,
        request: Hook<'_>,
    ) -> Result<ChatCompletionPrompt, PromptOrchestrationError<PromptFactoryError>> {
        let mut managers = self.configured();
        let mut callbacks = managers.clone();
        let stores = self.vector_stores.store_snapshot();
        let mut dispatch = PromptHookDispatch::new(
            logging,
            &mut managers,
            &mut callbacks,
            self.factory.as_ref(),
            stores.as_ref(),
        );
        match request {
            Hook::Async(call) => async_completion_prompt(&mut dispatch, call).await,
            Hook::Blocking(call) => get_chat_completion_prompt(&mut dispatch, call).await,
        }
    }
}

// Carry cache breakpoint markers written to request_kwargs without overwriting template options with the original request.
fn merged_options(
    mut params: JsonObject,
    updated: JsonObject,
    original: &JsonObject,
) -> JsonObject {
    params.extend(
        updated
            .into_iter()
            .filter(|(key, value)| original.get(key) != Some(value)),
    );
    params
}

pub fn install_prompt_runtime(state: &Arc<ServerState>) {
    set_prompt_templates(
        &state.shared.proxy_logging,
        Arc::<PromptRuntime>::clone(PromptRuntime::for_server(state)),
    );
}
