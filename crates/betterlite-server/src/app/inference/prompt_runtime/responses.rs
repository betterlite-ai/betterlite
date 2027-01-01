use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_core::api::prompt_hook_dispatch::gate::should_run_prompt_hooks;
use betterlite_core::api::prompt_hook_dispatch::hook_call::{
    AsyncPromptCallRequest, PromptCallRequest,
};
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_create::deps::PromptSource;
use betterlite_core::api::responses_create_call::deps::{
    AsyncPromptPort, CreateReturn, SyncHandoff,
};
use betterlite_core::api::responses_json::{decision_json, json_value};
use betterlite_core::api::responses_parameters::prompt_merge::{ClientMessage, ReturnedMessage};
use betterlite_core::api::responses_provider_selection::ParameterMap;
use betterlite_core::api::responses_provider_selection::prompting::{
    HookRequest, MergeAnswer, MergeRequest, PromptManager, PromptManagerError,
};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::registry::prompt_registry_helpers::parse_prompt_version;

use super::error::PromptRuntimeError;
use super::{Hook, PromptRuntime};
use crate::state::ServerState;
use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_create::error::CreateError;
use betterlite_core::api::responses_create_call::aresponses;
use betterlite_core::api::responses_create_call::deps::AsyncCreateDeps;
use betterlite_core::api::responses_create_call::error::{AsyncCreateCause, AsyncCreateError};
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_sdk::router_container::stack::logging_state;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;

fn fields(input: &ParameterMap) -> JsonObject {
    let entries = input.iter();
    entries
        .map(|(key, value)| (key.clone(), decision_json(value)))
        .collect()
}

// The hook prepends messages. Match the original tail backwards so identical prompt text gets no client index.
fn returned(client: &[ClientMessage], messages: &[Json]) -> Vec<ReturnedMessage> {
    let mut unmatched = client.iter().enumerate().rev().peekable();
    let mut returned = Vec::with_capacity(messages.len());
    for item in messages.iter().rev() {
        let message = json_value(item);
        let source = unmatched
            .next_if(|(_, entry)| entry.message == message)
            .map(|(index, _)| index);
        returned.push(ReturnedMessage { source, message });
    }
    returned.reverse();
    returned
}

fn variables(value: Option<&JsonValue>) -> Result<Option<JsonObject>, PromptRuntimeError> {
    match value {
        Some(JsonValue::Object(values)) => Ok(Some(fields(values))),
        None | Some(JsonValue::Null) => Ok(None),
        Some(
            JsonValue::Text(_) | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_),
        ) => Err(PromptRuntimeError::Variables),
    }
}

impl PromptRuntime {
    pub(super) async fn merge_response(
        &self,
        request: &MergeRequest<'_>,
        logging: &mut LoggingState,
    ) -> Result<MergeAnswer, PromptRuntimeError> {
        let params = fields(request.non_default_params);
        let mut kwargs = fields(request.request_kwargs);
        let messages: Vec<_> = request
            .messages
            .iter()
            .map(|item| decision_json(&item.message))
            .collect();
        let prompt_variables = variables(request.prompt_variables)?;
        let call = PromptCallRequest {
            model: request.model,
            messages: &messages,
            non_default_params: &params,
            prompt_id: request.prompt_id,
            prompt_variables: prompt_variables.as_ref(),
            prompt_label: request.prompt_label,
            prompt_version: parse_prompt_version(
                request.prompt_version.map(decision_json).as_ref(),
            ),
            prompt_spec: None,
            manager: None,
            request_kwargs: Some(&mut kwargs),
            injected_for_every_deployment: false,
        };
        let hook = Hook::Async(AsyncPromptCallRequest { call, tools: None });
        let answer = self.dispatch(logging, hook).await?;
        let mut options = answer.non_default_params;
        options.extend(
            kwargs
                .into_iter()
                .filter(|(key, value)| params.get(key) != Some(value)),
        );
        Ok(MergeAnswer {
            model: answer.model,
            messages: returned(request.messages, &answer.messages),
            optional_params: options
                .into_iter()
                .map(|(key, value)| (key, json_value(&value)))
                .collect(),
        })
    }
}

// B932 borrows the log for its entire call but first invokes a port without a log argument.
pub(crate) struct Responses<'call, 'state, 'env> {
    runtime: &'call PromptRuntime,
    log: Mutex<Option<&'call mut LogContext<'state, 'env>>>,
    merged: OnceLock<MergeAnswer>,
}

#[async_trait]
impl AsyncPromptPort for Responses<'_, '_, '_> {
    fn runs_prompt_hooks(&self, request: &HookRequest<'_>) -> bool {
        let stores = self.runtime.vector_stores.store_snapshot();
        should_run_prompt_hooks(
            &fields(request.non_default_params),
            request.prompt_id,
            None,
            stores.as_ref(),
        )
    }

    async fn async_merge_prompt(
        &self,
        request: &MergeRequest<'_>,
    ) -> Result<MergeAnswer, PromptManagerError> {
        let log = self
            .log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or_else(|| PromptManagerError {
                message: "the Responses log is in use".to_owned(),
            })?;
        let result = self.runtime.merge_response(request, log.state).await;
        *self.log.lock().unwrap_or_else(PoisonError::into_inner) = Some(log);
        let answer = result.map_err(|error| PromptManagerError {
            message: error.to_string(),
        })?;
        let _stored = self.merged.set(answer.clone());
        Ok(answer)
    }
}

// The synchronous stage consumes the async result and must never fetch a second template.
impl PromptManager for Responses<'_, '_, '_> {
    fn runs_prompt_hooks(&self, request: &HookRequest<'_>) -> bool {
        let prepared = self.merged.get();
        prepared.is_some() && AsyncPromptPort::runs_prompt_hooks(self, request)
    }

    fn get_chat_completion_prompt(
        &self,
        _request: &MergeRequest<'_>,
    ) -> Result<MergeAnswer, PromptManagerError> {
        self.merged
            .get()
            .cloned()
            .ok_or_else(|| PromptManagerError {
                message: "the Responses prompt was not prepared".to_owned(),
            })
    }
}

impl PromptSource for Responses<'_, '_, '_> {}

struct Handoff<'call, 'log, 'state, 'env> {
    prompts: &'call Responses<'log, 'state, 'env>,
    execution: &'call dyn SyncHandoff<()>,
}

impl SyncHandoff<()> for Handoff<'_, '_, '_, '_> {
    fn handoff<'call>(
        &'call self,
        call: &'call ResponsesCreateCall,
        context: (),
        _log: &'call mut LogContext<'_, '_>,
    ) -> CreateReturn<'call, ()>
    where
        (): 'call,
    {
        let log = self
            .prompts
            .log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match log {
            Some(original) => self.execution.handoff(call, context, original),
            None => CreateReturn::Completed(None),
        }
    }
}

impl<'call, 'state, 'env> Responses<'call, 'state, 'env> {
    pub(crate) fn for_call(
        server: &'call ServerState,
        log: &'call mut LogContext<'state, 'env>,
    ) -> Self {
        let runtime = PromptRuntime::for_server(server);
        Self {
            runtime,
            log: Mutex::new(Some(log)),
            merged: OnceLock::new(),
        }
    }

    pub(crate) async fn invoke(
        &self,
        deps: &AsyncCreateDeps<'_>,
        execution: &dyn SyncHandoff<()>,
        call: &ResponsesCreateCall,
        env: &PrePostEnv<'_>,
    ) -> Result<Created<()>, AsyncCreateError> {
        let clock = Runtime {
            start: Instant::now(),
        };
        // Only the handoff sees this argument. It substitutes the original log after the async hook releases it.
        let empty = logging_state("aresponses", None, &self.runtime.redactor, &clock, &clock)
            .map_err(|error| AsyncCreateError {
                cause: Box::new(AsyncCreateCause::Create(CreateError::Logging(error))),
                provider: call.custom_llm_provider.clone().unwrap_or_default(),
                model: call.model.clone(),
            })?;
        let mut state = empty.into_inner().unwrap_or_else(PoisonError::into_inner);
        let mut placeholder = LogContext {
            state: &mut state,
            env,
        };
        let handoff = Handoff {
            prompts: self,
            execution,
        };
        aresponses(deps, &handoff, call, (), &mut placeholder).await
    }
}
