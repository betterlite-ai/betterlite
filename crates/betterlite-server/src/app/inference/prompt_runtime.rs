pub(crate) mod chat;
mod directory;
pub mod error;
mod files;
pub mod managers;
pub(crate) mod pre_call;
pub(crate) mod responses;
mod router;
pub(super) mod sdk;
pub mod templates;
mod tests;
pub mod transport;

use std::collections::BTreeMap;
use std::slice;
use std::sync::{Arc, Mutex, PoisonError, RwLock as CallbackLock, Weak};

use self::files::{CallFactory, Files};
use betterlite_core::api::prompt_hook_dispatch::PromptHookDispatch;
use betterlite_core::api::prompt_hook_dispatch::hook_call::{
    AsyncPromptCallRequest, PromptCallRequest, async_completion_prompt, get_chat_completion_prompt,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::orchestration::prompt_orchestration::ChatCompletionPrompt;
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_redact::secret::Redactor;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use tokio::sync::{RwLock, Semaphore};

use self::managers::SpecManagers;
use crate::app::callbacks::catalog::prompt_factory::{FactoryManager, PromptLoggerFactory};
use crate::proxy_logging::state::callbacks::set_prompt_templates;
use crate::state::ServerState;
use betterlite_core::api::responses_provider_selection::prompting::PromptFactoryError;
use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;

// the process's one prompt factory, callback order and registry, over which each call builds its own dispatch
pub struct PromptRuntime {
    pub factory: Arc<PromptLoggerFactory>,
    callbacks: Weak<CallbackLock<CallbackRegistry>>,
    redactor: Arc<Redactor>,
    pub registry: Arc<RwLock<InMemoryPromptRegistry>>,
    pub vector_stores: Arc<VectorStores>,
    pub managers: SpecManagers,
    files: Files,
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
                    built: Mutex::new(BTreeMap::new()),
                },
            })
        })
    }

    async fn configured(&self) -> Result<Vec<FactoryManager>, PromptRuntimeError> {
        let Some(callbacks) = self.callbacks.upgrade() else {
            return Ok(Vec::new());
        };
        let entries = callbacks
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .list_identities(CallbackList::Callbacks)
            .to_vec();
        let mut managers = Vec::new();
        for entry in entries {
            let manager = if entry.class_name == "CustomPromptManagement" {
                self.registered(&entry).await?
            } else {
                self.factory
                    .configured(slice::from_ref(&entry.class_name))
                    .pop()
            };
            if let Some(found) = manager
                && !managers.iter().any(|known| Arc::ptr_eq(known, &found))
            {
                managers.push(found);
            }
        }
        Ok(managers)
    }

    async fn registered(
        &self,
        entry: &CallbackIdentity,
    ) -> Result<Option<FactoryManager>, PromptRuntimeError> {
        let id = entry.attributes.get("prompt_id");
        let model = entry.attributes.get("prompt_template_model");
        let live = self.registry.read().await;
        let snapshot = live
            .prompt_id_to_custom_prompt
            .iter()
            .find_map(|(key, callback)| {
                if callback.prompt_id.clone().map(Attribute::Text).as_ref() == id
                    && callback
                        .prompt_template_model
                        .clone()
                        .map(Attribute::Text)
                        .as_ref()
                        == model
                {
                    Some((live.in_memory_prompts.get(key)?.clone(), callback.clone()))
                } else {
                    None
                }
            });
        drop(live);
        let Some((spec, callback)) = snapshot else {
            return Ok(None);
        };
        self.explicit_manager(&spec, &callback).await.map(Some)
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
