use std::sync::{Arc, Mutex, PoisonError, Weak};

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
use opentelemetry::Context;

use super::error::status;
use super::{Hook, PromptRuntime, merged_options};
use crate::state::ServerState;
use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;

enum Form<'call> {
    Blocking,
    Async(Option<&'call [JsonObject]>),
}

struct SdkPrompts {
    runtime: Arc<PromptRuntime>,
    logging: Option<LoggingHandle>,
    tools: Mutex<Option<Vec<JsonObject>>>,
}

// The shared SDK target also serves calls outside inference. Scope its prompt port to this attempt.
pub(in crate::app::inference) fn prompt_context(
    server: &Weak<ServerState>,
    logging: Option<&LoggingHandle>,
) -> Context {
    let Some(state) = server.upgrade() else {
        return Context::current();
    };
    let port: Arc<dyn PromptManagement + Send> = Arc::new(SdkPrompts {
        runtime: Arc::clone(PromptRuntime::for_server(&state)),
        logging: logging.cloned(),
        tools: Mutex::default(),
    });
    Context::current_with_value(port)
}

fn failed(error: PromptRuntimeError) -> PromptManagementError {
    let message = error.to_string();
    PromptManagementError {
        status_code: status(&error),
        message,
    }
}

#[async_trait]
impl PromptManagement for SdkPrompts {
    fn seed_cache_control(&self, _request: &CacheSeedRequest<'_>, _params: &mut JsonObject) {}

    fn should_run(&self, id: Option<&str>, params: &JsonObject, tools: Option<&[Json]>) -> bool {
        let objects = tools.map(|items| {
            items
                .iter()
                .filter_map(|tool| {
                    if let Json::Object(fields) = tool {
                        Some(fields.clone())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        });
        let stores = self.runtime.vector_stores.store_snapshot();
        let run = should_run_prompt_hooks(params, id, objects.as_deref(), stores.as_ref());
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
        let mut logging = self.runtime.borrow_log(self.logging.as_ref())?;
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
