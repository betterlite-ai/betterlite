pub(crate) mod chat;
mod files;
pub mod managers;
pub(crate) mod pre_call;
pub(crate) mod responses;
mod router;
pub(super) mod sdk;
mod selection;
pub mod templates;
mod tests;
pub mod transport;

use std::collections::BTreeMap;
use std::slice;
use std::sync::{Arc, PoisonError, RwLock as CallbackLock, Weak};

use self::files::{CallFactory, Files};
use betterlite_core::api::prompt_hook_dispatch::hook_call::{
    AsyncPromptCallRequest, PromptCallRequest, async_completion_prompt, get_chat_completion_prompt,
};
use betterlite_core::api::prompt_hook_dispatch::{CompatibleLoggerFactory, PromptHookDispatch};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::Attribute;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::orchestration::prompt_orchestration::ChatCompletionPrompt;
use betterlite_prompts::registry::prompt_registry::{
    InMemoryPromptRegistry, PROMPT_CALLBACK_CLASS, REGISTRY_KEY, Registration,
};
use betterlite_redact::secret::Redactor;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use tokio::sync::{RwLock, Semaphore};

use self::managers::SpecManagers;
use crate::app::callbacks::catalog::prompt_factory::{
    FactoryManager, PromptArm, PromptLoggerFactory,
};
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

struct Callbacks {
    managers: Vec<FactoryManager>,
    factory: Arc<CallFactory>,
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
    pub(crate) fn for_server(state: &ServerState) -> Arc<Self> {
        let mut slot = state
            .callback_loggers
            .prompts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(slot.get_or_insert_with(|| {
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
        }))
    }

    fn named(
        &self,
        configured: &mut BTreeMap<String, Option<FactoryManager>>,
        name: String,
    ) -> Option<FactoryManager> {
        if !PromptArm::try_from(name.as_str()).is_ok_and(PromptArm::custom_prompt_management) {
            return None;
        }
        configured
            .entry(name)
            .or_insert_with_key(|key| self.factory.configured(slice::from_ref(key)).pop())
            .clone()
    }

    // Capture callback order and registered managers at the same revision.
    async fn snapshot(&self) -> Vec<Callback> {
        let Some(callbacks) = self.callbacks.upgrade() else {
            return Vec::new();
        };
        // Take the prompt lock first to match the writers' lock order.
        let live = self.registry.read().await;
        let order = callbacks.read().unwrap_or_else(PoisonError::into_inner);
        [
            CallbackList::Callbacks,
            CallbackList::Success,
            CallbackList::Failure,
        ]
        .into_iter()
        .flat_map(|list| order.list_identities(list))
        .filter_map(|entry| {
            if entry.class_name != PROMPT_CALLBACK_CLASS {
                return Some(Callback::Named(entry.class_name.clone()));
            }
            let Attribute::Text(key) = entry.attributes.get(REGISTRY_KEY)? else {
                return None;
            };
            let spec = live.in_memory_prompts.get(key)?;
            let slot = live.registrations.get(key)?;
            Some(Callback::Registered(Box::new(spec.clone()), slot.clone()))
        })
        .collect()
    }

    async fn configured(&self) -> Result<Callbacks, PromptRuntimeError> {
        let mut managers = Vec::new();
        let mut configured = BTreeMap::new();
        for entry in self.snapshot().await {
            let manager = match entry {
                Callback::Registered(spec, slot) => {
                    Some(self.managers.manager_for(&spec, &slot).await?)
                }
                Callback::Named(name) => self.named(&mut configured, name),
            };
            if let Some(found) = manager
                && !managers.iter().any(|known| Arc::ptr_eq(known, &found))
            {
                managers.push(found);
            }
        }
        Ok(Callbacks {
            managers,
            factory: Arc::new(CallFactory {
                files: self.files.clone(),
                factory: Arc::clone(&self.factory),
                configured,
            }),
        })
    }

    async fn dispatch(
        &self,
        logging: &mut LoggingState,
        mut request: Hook<'_>,
    ) -> Result<ChatCompletionPrompt, PromptRuntimeError> {
        let (input, tools) = match &mut request {
            Hook::Async(hook) => (&mut hook.call, hook.tools),
            Hook::Blocking(call) => (call, None),
        };
        let (mut managers, factory) = if let Some(manager) = input.manager.take() {
            input.manager = Some(self.files.wrap(manager));
            (Vec::new(), None)
        } else {
            let available = selection::prepare_managers(self, logging, input, tools).await?;
            (available.managers, Some(available.factory))
        };
        let resolver: &dyn CompatibleLoggerFactory<PromptFactoryError> = match &factory {
            None => self.factory.as_ref(),
            Some(call_factory) => call_factory.as_ref(),
        };
        let mut callbacks = managers.clone();
        let stores = self.vector_stores.store_snapshot();
        let mut dispatch = PromptHookDispatch::new(
            logging,
            &mut managers,
            &mut callbacks,
            resolver,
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
        PromptRuntime::for_server(state),
    );
}
