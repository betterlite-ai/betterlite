use std::mem;
use std::sync::Arc;

use betterlite_core::api::prompt_hook_dispatch::PromptHookDispatch;
use betterlite_core::api::prompt_hook_dispatch::hook_call::PromptCallRequest;
use betterlite_core::api::prompt_hook_dispatch::selection::{
    PromptSelectionRequest, select_prompt_manager,
};
use betterlite_core::api::responses_provider_selection::prompting::{
    PromptFactoryError, PromptRuntimeError,
};
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::dotprompt_compilation::init::manager::DotpromptManager;
use tracing::dispatcher;

use super::router::Loan;
use super::{Callbacks, FactoryManager, PromptRuntime};

struct Selection {
    model: String,
    id: String,
    spec: Option<PromptSpec>,
    options: JsonObject,
    tools: Option<Vec<JsonObject>>,
    dynamic: Json,
    stores: Option<VectorStoreRegistry>,
}

impl Selection {
    fn run(&self, stamp: &mut LoggingState, mut candidates: Callbacks) -> Option<FactoryManager> {
        let mut callbacks = candidates.managers.clone();
        let mut dispatch = PromptHookDispatch::new(
            stamp,
            &mut candidates.managers,
            &mut callbacks,
            candidates.factory.as_ref(),
            self.stores.as_ref(),
        );
        let request = PromptSelectionRequest {
            model: &self.model,
            non_default_params: &self.options,
            tools: self.tools.as_deref(),
            prompt_id: Some(&self.id),
            prompt_spec: self.spec.as_ref(),
            dynamic_callback_params: Some(&self.dynamic),
        };
        select_prompt_manager(&mut dispatch, &request)
    }

    // Only the selector's integration stamp crosses the worker boundary. The call keeps its log even on cancellation.
    async fn select_on_pool(
        self,
        runtime: &PromptRuntime,
        logging: &mut LoggingState,
        candidates: Callbacks,
    ) -> Result<Option<FactoryManager>, PromptRuntimeError> {
        let permit = Arc::clone(&runtime.files.slots).acquire_owned().await?;
        let mut stamp = Loan::take(&runtime.redactor, None)?;
        let subscriber = dispatcher::get_default(Clone::clone);
        let (selected, integration) = runtime
            .files
            .tracker
            .spawn_blocking(move || {
                let _guard = dispatcher::set_default(&subscriber);
                let decision = self.run(&mut stamp.state, candidates);
                drop(permit);
                (
                    decision,
                    stamp
                        .state
                        .model_call_details
                        .shift_remove("prompt_integration"),
                )
            })
            .await?;
        if let Some(value) = integration {
            logging
                .model_call_details
                .insert("prompt_integration".to_owned(), value);
        }
        Ok(selected)
    }
}

pub(super) async fn prepare_managers(
    runtime: &PromptRuntime,
    logging: &mut LoggingState,
    input: &mut PromptCallRequest<'_, PromptFactoryError>,
    tools: Option<&[JsonObject]>,
) -> Result<Callbacks, PromptRuntimeError> {
    let mut available = runtime.configured().await?;
    for manager in &mut available.managers {
        *manager = runtime.files.wrap(Arc::clone(manager));
    }
    // Only a Dotprompt with an id can open files during B8560 selection.
    if let Some(id) = input.prompt_id
        && available
            .managers
            .iter()
            .any(|manager| manager.integration_name() == DotpromptManager::INTEGRATION_NAME)
    {
        let selection = Selection {
            model: input.model.to_owned(),
            id: id.to_owned(),
            spec: input.prompt_spec.cloned(),
            options: input.non_default_params.clone(),
            tools: tools.map(<[JsonObject]>::to_vec),
            dynamic: Json::Object(logging.callback_dynamic_params.clone()),
            stores: runtime.vector_stores.store_snapshot(),
        };
        let candidates = Callbacks {
            managers: mem::take(&mut available.managers),
            factory: Arc::clone(&available.factory),
        };
        input.manager = selection
            .select_on_pool(runtime, logging, candidates)
            .await?;
    }
    Ok(available)
}
