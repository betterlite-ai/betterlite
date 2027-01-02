use std::sync::Arc;

use super::transport::GenericPromptTransport;
use betterlite_core::api::prompt_hook_dispatch::{
    CompatibleLoggerFactory, PromptCheckError, PromptManager,
};
use betterlite_models::generic_prompt_api::manager::GenericPromptManager;
use std::collections::BTreeMap;

use betterlite_models::prompt_contracts::StandardCallbackDynamicParams;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::dotprompt_compilation::init::manager::DotpromptManager;
use betterlite_prompts::orchestration::prompt_orchestration::{
    ChatCompletionPrompt, ChatCompletionPromptRequest, CompletionFuture, PromptOrchestrationError,
};
use tokio::runtime::Handle;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::task::TaskTracker;

use crate::app::callbacks::catalog::prompt_factory::{FactoryManager, PromptLoggerFactory};
use betterlite_core::api::responses_provider_selection::prompting::PromptFactoryError;

const GENERIC: &str = GenericPromptManager::<GenericPromptTransport>::INTEGRATION_NAME;

#[derive(Clone)]
pub(super) struct Files {
    pub(super) slots: Arc<Semaphore>,
    pub(super) tracker: TaskTracker,
}

struct BlockingManager {
    manager: FactoryManager,
    files: Files,
}

impl Files {
    pub(super) fn wrap(&self, manager: FactoryManager) -> FactoryManager {
        if matches!(
            manager.integration_name(),
            GENERIC | DotpromptManager::INTEGRATION_NAME
        ) {
            return Arc::new(BlockingManager {
                manager,
                files: self.clone(),
            });
        }
        manager
    }
}

enum Mode {
    Sync,
    Async,
}

impl PromptManager<PromptFactoryError> for BlockingManager {
    fn integration_name(&self) -> &'static str {
        self.manager.integration_name()
    }

    fn should_run(
        &self,
        prompt_id: Option<&str>,
        prompt_spec: Option<&PromptSpec>,
        dynamic_callback_params: &StandardCallbackDynamicParams,
    ) -> Result<bool, PromptCheckError> {
        self.manager
            .should_run(prompt_id, prompt_spec, dynamic_callback_params)
    }

    fn get_chat_completion_prompt<'call>(
        &'call self,
        request: ChatCompletionPromptRequest<'call>,
    ) -> CompletionFuture<'call, PromptFactoryError> {
        self.render(request, Mode::Sync)
    }

    fn async_completion_prompt<'call>(
        &'call self,
        request: ChatCompletionPromptRequest<'call>,
    ) -> CompletionFuture<'call, PromptFactoryError> {
        if self.manager.integration_name() == GENERIC {
            return self.manager.async_completion_prompt(request);
        }
        self.render(request, Mode::Async)
    }
}

impl BlockingManager {
    fn render<'call>(
        &'call self,
        input: ChatCompletionPromptRequest<'call>,
        mode: Mode,
    ) -> CompletionFuture<'call, PromptFactoryError> {
        Box::pin(async move {
            let id = input.prompt_id.unwrap_or_default();
            let failure = |source| PromptOrchestrationError::Compile {
                prompt_id: id.to_owned(),
                source,
            };
            let permit = Arc::clone(&self.files.slots)
                .acquire_owned()
                .await
                .map_err(|error| failure(PromptFactoryError::Admission(error)))?;
            self.files
                .tracker
                .spawn_blocking(self.work(input, mode, permit))
                .await
                .map_err(|error| failure(PromptFactoryError::Worker(error)))?
        })
    }

    fn work(
        &self,
        input: ChatCompletionPromptRequest<'_>,
        mode: Mode,
        permit: OwnedSemaphorePermit,
    ) -> impl FnOnce() -> Result<ChatCompletionPrompt, PromptOrchestrationError<PromptFactoryError>>
    + Send
    + 'static
    + use<> {
        let manager = Arc::clone(&self.manager);
        let model = input.model.to_owned();
        let id = input.prompt_id.map(str::to_owned);
        let variables = input.prompt_variables.cloned();
        let dynamic = input.dynamic_callback_params.clone();
        let spec = input.prompt_spec.cloned();
        let label = input.prompt_label.map(str::to_owned);
        let runtime = Handle::current();
        move || {
            let request = ChatCompletionPromptRequest {
                model: &model,
                messages: input.messages,
                non_default_params: input.non_default_params,
                prompt_id: id.as_deref(),
                prompt_variables: variables.as_ref(),
                dynamic_callback_params: &dynamic,
                prompt_spec: spec.as_ref(),
                prompt_label: label.as_deref(),
                prompt_version: input.prompt_version,
                ignore_flags: input.ignore_flags,
            };
            let hook = match mode {
                Mode::Sync => manager.get_chat_completion_prompt(request),
                Mode::Async => manager.async_completion_prompt(request),
            };
            let result = runtime.block_on(hook);
            drop(permit);
            result
        }
    }
}

// A model prefix can also select the directory manager without a configured callback.
pub(super) struct CallFactory {
    pub(super) factory: Arc<PromptLoggerFactory>,
    pub(super) files: Files,
    pub(super) configured: BTreeMap<String, Option<FactoryManager>>,
}

impl CompatibleLoggerFactory<PromptFactoryError> for CallFactory {
    fn known_callbacks(&self) -> &[&'static str] {
        self.factory.known_callbacks()
    }

    fn init(&self, name: &str) -> Option<FactoryManager> {
        // A failed configured arm may retry next call, never a second time for this prefix.
        let manager = self
            .configured
            .get(name)
            .map_or_else(|| self.factory.init(name), Clone::clone)?;
        Some(self.files.wrap(manager))
    }
}
