use std::mem;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use crate::app::inference::sdk_hooks::messages::status_class;
use async_trait::async_trait;
use betterlite_core::api::prompt_hook_dispatch::hook_call::PromptCallRequest;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_router::prompt_dispatch::ports::{CompilePromptCall, CompiledPrompt};
use betterlite_router_ports::completion_ports::prompts::{PromptCompiler, PromptFailure};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_container::stack::logging_state;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;

use super::error::status;
use super::{Hook, PromptRuntime, merged_options};
use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;

// A router can cancel an attempt mid-fetch. Return the original state even on that path.
pub(super) struct Loan<'call> {
    slot: Option<&'call Mutex<LoggingState>>,
    pub(super) state: LoggingState,
}

impl Drop for Loan<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot {
            let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
            mem::swap(&mut self.state, &mut held);
        }
    }
}

impl PromptRuntime {
    pub(super) fn borrow_log<'call>(
        &self,
        logging: Option<&'call LoggingHandle>,
    ) -> Result<Loan<'call>, PromptRuntimeError> {
        let clock = Runtime {
            start: Instant::now(),
        };
        let empty = logging_state("acompletion", None, &self.redactor, &clock, &clock)?;
        let mut state = empty.into_inner().unwrap_or_else(PoisonError::into_inner);
        let slot = logging.map(|handle| handle.state.as_ref());
        if let Some(shared) = slot {
            let mut held = shared.lock().unwrap_or_else(PoisonError::into_inner);
            mem::swap(&mut state, &mut held);
        }
        Ok(Loan { state, slot })
    }
}

fn text(value: Option<&Json>) -> Option<&str> {
    if let Some(Json::Text(name)) = value {
        Some(name)
    } else {
        None
    }
}

fn failure(error: PromptRuntimeError) -> PromptFailure {
    let message = error.to_string();
    let class = status_class(status(&error), &message).unwrap_or_else(|| plain_error(&message));
    PromptFailure {
        class,
        source: Box::new(error),
    }
}

#[async_trait]
impl PromptCompiler for PromptRuntime {
    async fn compile(
        &self,
        call: CompilePromptCall<'_>,
        logging: Option<&LoggingHandle>,
    ) -> Result<CompiledPrompt, PromptFailure> {
        let mut log = self.borrow_log(logging).map_err(failure)?;
        let mut kwargs = call.request.clone();
        let request = PromptCallRequest {
            model: call.model,
            messages: call.messages,
            non_default_params: call.non_default_params,
            prompt_variables: if let Some(Json::Object(values)) = call.prompt_variables {
                Some(values)
            } else {
                None
            },
            prompt_id: text(call.prompt_id),
            prompt_spec: None,
            manager: None,
            prompt_label: text(call.prompt_label),
            prompt_version: None,
            request_kwargs: Some(&mut kwargs),
            injected_for_every_deployment: call.injected_for_every_deployment,
        };
        let compiled = self
            .dispatch(&mut log.state, Hook::Blocking(request))
            .await
            .map_err(failure)?;
        let optional_params = merged_options(compiled.non_default_params, kwargs, call.request);
        Ok(CompiledPrompt {
            model: compiled.model,
            messages: compiled.messages,
            optional_params,
        })
    }
}
