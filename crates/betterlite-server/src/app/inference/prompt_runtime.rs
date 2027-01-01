pub(crate) mod chat;
mod directory;
mod files;
pub mod managers;
pub(crate) mod pre_call;
pub(crate) mod responses;
mod router;
pub(super) mod sdk;
pub mod templates;
mod tests;
pub mod transport;

use std::slice;
use std::sync::{Arc, PoisonError, RwLock as CallbackLock, Weak};

use self::files::{CallFactory, Files};
use betterlite_core::api::prompt_hook_dispatch::PromptHookDispatch;
use betterlite_core::api::prompt_hook_dispatch::hook_call::{
    AsyncPromptCallRequest, PromptCallRequest, async_completion_prompt, get_chat_completion_prompt,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::orchestration::prompt_orchestration::ChatCompletionPrompt;
use betterlite_prompts::registry::prompt_registry::{
    InMemoryPromptRegistry, Registration, callback_identity,
};
use betterlite_redact::secret::Redactor;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use indexmap::IndexMap;
use tokio::sync::{RwLock, Semaphore};

use self::managers::SpecManagers;
use crate::app::callbacks::catalog::prompt_factory::{FactoryManager, PromptLoggerFactory};
use crate::proxy_logging::state::callbacks::set_prompt_templates;
use crate::state::ServerState;
use betterlite_core::api::responses_provider_selection::prompting::PromptFactoryError;
use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;

// the process's one prompt factory, callback order and registry, over which each call builds its own dispatch
pub struct PromptRuntime {
    factory: Arc<PromptLoggerFactory>,
    callbacks: Weak<CallbackLock<CallbackRegistry>>,
    redactor: Arc<Redactor>,
    registry: Arc<RwLock<InMemoryPromptRegistry>>,
    vector_stores: Arc<VectorStores>,
    managers: SpecManagers,
    files: Files,
}

enum Callback {
    Named(String),
    Registered(Box<PromptSpec>, Registration),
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
                files: Files {
                    slots: Arc::new(Semaphore::new(2)),
                    tracker: state.shared.http.tracker.clone(),
                },
                managers: SpecManagers {
                    http: state.shared.http.clone(),
                    directory: state
                        .config
                        .sections
                        .prompt_runtime
                        .global_prompt_directory
                        .clone(),
                },
            })
        })
    }

    // Writers take the prompt lock before updating the ordered callback list. Snapshot in
    // that order so one call cannot mix two revisions while waiting for a manager to initialize.
    async fn snapshot(&self) -> Vec<Callback> {
        let Some(callbacks) = self.callbacks.upgrade() else {
            return Vec::new();
        };
        let live = self.registry.read().await;
        let entries = callbacks
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .list_identities(CallbackList::Callbacks)
            .to_vec();
        let mut keys = IndexMap::new();
        for (key, client) in &live.prompt_id_to_custom_prompt {
            keys.entry(callback_identity(client).key()).or_insert(key);
        }
        entries
            .into_iter()
            .filter_map(|entry| {
                if entry.class_name != "CustomPromptManagement" {
                    return Some(Callback::Named(entry.class_name));
                }
                let key = *keys.get(&entry.key())?;
                let spec = live.in_memory_prompts.get(key)?;
                let slot = live.registrations.get(key)?;
                Some(Callback::Registered(Box::new(spec.clone()), slot.clone()))
            })
            .collect()
    }

    async fn configured(&self) -> Result<Vec<FactoryManager>, PromptRuntimeError> {
        let mut managers = Vec::new();
        for entry in self.snapshot().await {
            let manager = match entry {
                Callback::Registered(spec, slot) => {
                    Some(self.managers.manager_for(&spec, &slot).await?)
                }
                Callback::Named(name) => self.factory.configured(slice::from_ref(&name)).pop(),
            };
            if let Some(found) = manager
                && !managers.iter().any(|known| Arc::ptr_eq(known, &found))
            {
                managers.push(found);
            }
        }
        Ok(managers)
    }

    async fn dispatch(
        &self,
        logging: &mut LoggingState,
        mut request: Hook<'_>,
    ) -> Result<ChatCompletionPrompt, PromptRuntimeError> {
        let input = match &mut request {
            Hook::Async(hook) => &mut hook.call,
            Hook::Blocking(call) => call,
        };
        let mut managers = if let Some(selected) = &mut input.manager {
            self.files.check(selected, None).await?;
            Vec::new()
        } else {
            let mut configured = self.configured().await?;
            for candidate in &mut configured {
                self.files.check(candidate, input.prompt_id).await?;
            }
            configured
        };
        let factory = CallFactory {
            factory: &self.factory,
            files: &self.files,
        };
        let mut callbacks = managers.clone();
        let stores = self.vector_stores.store_snapshot();
        let mut dispatch = PromptHookDispatch::new(
            logging,
            &mut managers,
            &mut callbacks,
            &factory,
            stores.as_ref(),
        );
        match request {
            Hook::Async(call) => async_completion_prompt(&mut dispatch, call).await,
            Hook::Blocking(call) => get_chat_completion_prompt(&mut dispatch, call).await,
        }
        .map_err(PromptRuntimeError::from)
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
