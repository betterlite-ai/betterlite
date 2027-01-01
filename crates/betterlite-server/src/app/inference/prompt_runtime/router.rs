use std::mem;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_core::api::prompt_hook_dispatch::hook_call::PromptCallRequest;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_router::prompt_dispatch::ports::{CompilePromptCall, CompiledPrompt};
use betterlite_router_ports::completion_ports::prompts::PromptCompiler;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_completion::types::RouterError;
use betterlite_sdk::router_container::stack::logging_state;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;

use super::error::PromptRuntimeError;
use super::{Hook, PromptRuntime};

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

#[async_trait]
impl PromptCompiler for PromptRuntime {
    async fn compile(
        &self,
        call: CompilePromptCall<'_>,
        logging: Option<&LoggingHandle>,
    ) -> Result<CompiledPrompt, RouterError> {
        let mut log = self
            .borrow_log(logging)
            .map_err(|error| RouterError::from(error.to_string()))?;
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
            .dispatch(&mut log.state, Hook::Router(request))
            .await
            .map_err(|_error| RouterError::from("the router prompt could not be compiled"))?;
        let mut optional_params = compiled.non_default_params;
        // The router merges optional params over its borrowed request, including the cache injection marker.
        optional_params.extend(
            kwargs
                .into_iter()
                .filter(|(name, value)| call.request.get(name) != Some(value)),
        );
        Ok(CompiledPrompt {
            model: compiled.model,
            messages: compiled.messages,
            optional_params,
        })
    }
}
