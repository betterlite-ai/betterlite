use std::sync::Arc;

use super::transport::GenericPromptTransport;
use betterlite_core::api::prompt_hook_dispatch::{
    CompatibleLoggerFactory, PromptCheckError, PromptManager,
};
use betterlite_models::decisions::Json;
use betterlite_models::generic_prompt_api::manager::GenericPromptManager;

use betterlite_models::model_registration::JsonObject;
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
use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;

const GENERIC: &str = GenericPromptManager::<GenericPromptTransport>::INTEGRATION_NAME;

#[derive(Clone)]
pub(super) struct Files {
    pub(super) slots: Arc<Semaphore>,
    pub(super) tracker: TaskTracker,
}

// Dispatch checks eligibility synchronously, so compute it on the blocking pool first.
struct Checked {
    manager: FactoryManager,
    files: Files,
    // Store failed reads as false so dispatch never retries directory access on the executor.
    eligible: bool,
}

impl Files {
    pub(super) async fn check(
        &self,
        manager: &mut FactoryManager,
        id: Option<&str>,
    ) -> Result<(), PromptRuntimeError> {
        if !matches!(
            manager.integration_name(),
            GENERIC | DotpromptManager::INTEGRATION_NAME
        ) {
            return Ok(());
        }
        let eligible = if let Some(name) = id.filter(|_| manager.integration_name() != GENERIC) {
            let permit = Arc::clone(&self.slots).acquire_owned().await?;
            let prompt_id = name.to_owned();
            let candidate = Arc::clone(manager);
            self.tracker
                .spawn_blocking(move || {
                    let dynamic = Json::Object(JsonObject::new());
                    let runs = candidate.should_run(Some(&prompt_id), None, &dynamic);
                    drop(permit);
                    runs.unwrap_or(false)
                })
                .await?
        } else {
            false
        };
        *manager = Arc::new(Checked {
            manager: Arc::clone(manager),
            files: self.clone(),
            eligible,
        });
        Ok(())
    }
}

enum Mode {
    Sync,
    Async,
}

impl PromptManager<PromptFactoryError> for Checked {
    fn integration_name(&self) -> &'static str {
        self.manager.integration_name()
    }

    fn should_run(
        &self,
        prompt_id: Option<&str>,
        spec: Option<&PromptSpec>,
        dynamic: &StandardCallbackDynamicParams,
    ) -> Result<bool, PromptCheckError> {
        if self.manager.integration_name() == GENERIC {
            return self.manager.should_run(prompt_id, spec, dynamic);
        }
        Ok(self.eligible)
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

impl Checked {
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
pub(super) struct CallFactory<'call> {
    pub(super) factory: &'call PromptLoggerFactory,
    pub(super) files: &'call Files,
}

impl CompatibleLoggerFactory<PromptFactoryError> for CallFactory<'_> {
    fn known_callbacks(&self) -> &[&'static str] {
        self.factory.known_callbacks()
    }

    fn init(&self, name: &str) -> Option<FactoryManager> {
        let manager = self.factory.init(name)?;
        if manager.integration_name() == DotpromptManager::INTEGRATION_NAME {
            // Model-prefix selection proceeds directly to the hook, bypassing eligibility.
            return Some(Arc::new(Checked {
                manager,
                files: self.files.clone(),
                eligible: false,
            }));
        }
        Some(manager)
    }
}
