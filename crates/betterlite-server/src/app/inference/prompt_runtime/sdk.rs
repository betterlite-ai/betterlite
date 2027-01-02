use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::prompt_hook_dispatch::gate::should_run_prompt_hooks;
use betterlite_core::api::prompt_hook_dispatch::hook_call::{
    AsyncPromptCallRequest, PromptCallRequest,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::completion_request::ports::{
    CacheSeedRequest, PromptManagement, PromptManagementError, PromptOutcome, PromptRequest,
};

use super::router::Loan;
use super::{Hook, PromptRuntime, merged_options};
use betterlite_core::api::responses_create_call::deps::prompt_status;
use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;

enum Form<'call> {
    Blocking,
    Async(Option<&'call [JsonObject]>),
}

pub(crate) struct SdkPrompts {
    pub(in crate::app::inference) runtime: Arc<PromptRuntime>,
    pub(in crate::app::inference) logging: Option<LoggingHandle>,
    pub(in crate::app::inference) tools: Mutex<Option<Vec<JsonObject>>>,
}

fn tool_objects(items: &[Json]) -> Vec<JsonObject> {
    items
        .iter()
        .filter_map(|tool| {
            if let Json::Object(fields) = tool {
                Some(fields.clone())
            } else {
                None
            }
        })
        .collect()
}

fn failed(error: PromptRuntimeError) -> PromptManagementError {
    let message = error.to_string();
    PromptManagementError {
        status_code: prompt_status(&error),
        source: Some(Box::new(error)),
        message,
    }
}

#[async_trait]
impl PromptManagement for SdkPrompts {
    fn seed_cache_control(&self, _request: &CacheSeedRequest<'_>, _params: &mut JsonObject) {}

    fn should_run(
        &self,
        prompt_id: Option<&str>,
        non_default_params: &JsonObject,
        tools: Option<&[Json]>,
    ) -> bool {
        let objects = tools.map(tool_objects);
        let stores = self.runtime.vector_stores.store_snapshot();
        let run = should_run_prompt_hooks(
            non_default_params,
            prompt_id,
            objects.as_deref(),
            stores.as_ref(),
        );
        *self.tools.lock().unwrap_or_else(PoisonError::into_inner) = objects;
        run
    }

    async fn get_chat_completion_prompt(
        &self,
        request: PromptRequest,
    ) -> Result<PromptOutcome, PromptManagementError> {
        let result = self.prepare(request, Form::Blocking).await;
        result.map_err(failed)
    }

    async fn async_completion_prompt(
        &self,
        request: PromptRequest,
    ) -> Result<PromptOutcome, PromptManagementError> {
        let tools = self
            .tools
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        self.prepare(request, Form::Async(tools.as_deref()))
            .await
            .map_err(failed)
    }
}

impl SdkPrompts {
    async fn prepare(
        &self,
        request: PromptRequest,
        form: Form<'_>,
    ) -> Result<PromptOutcome, PromptRuntimeError> {
        let mut logging = Loan::take(&self.runtime.redactor, self.logging.as_ref())?;
        let messages: Vec<Json> = transcode(&request.messages)?;
        let mut kwargs = request.non_default_params.clone();
        let call = PromptCallRequest {
            model: &request.model,
            messages: &messages,
            non_default_params: &request.non_default_params,
            prompt_id: request.prompt_id.as_deref(),
            prompt_variables: request.prompt_variables.as_ref(),
            prompt_version: request.prompt_version,
            prompt_label: request.prompt_label.as_deref(),
            manager: None,
            prompt_spec: None,
            request_kwargs: Some(&mut kwargs),
            injected_for_every_deployment: false,
        };
        let hook = match form {
            Form::Async(tools) => Hook::Async(AsyncPromptCallRequest { call, tools }),
            Form::Blocking => Hook::Blocking(call),
        };
        let prompt = self.runtime.dispatch(&mut logging.state, hook).await?;
        let non_default_params = merged_options(
            prompt.non_default_params,
            kwargs,
            &request.non_default_params,
        );
        Ok(PromptOutcome {
            model: prompt.model,
            messages: transcode(&prompt.messages)?,
            non_default_params,
        })
    }
}
