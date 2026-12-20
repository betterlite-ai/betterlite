use std::sync::{Arc, Mutex, PoisonError};

use betterlite_logging::logging_interactions::completion::InteractionLoggingState;
use betterlite_logging::logging_success::dispatch::dispatch_success_handlers;
use betterlite_logging::logging_success::handler::{
    SuccessHandler, async_success_handler, success_handler,
};
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use thiserror::Error;
use tokio::runtime::{Builder, Handle};
use tokio_util::task::TaskTracker;

use super::logging::InteractionsStreamLogging;
use super::records::InteractionsSuccessCall;
use crate::api::interactions::contract::records::{InteractionsLogging, Params};

#[derive(Clone)]
pub struct StreamHandles {
    pub state: Arc<Mutex<Option<InteractionLoggingState>>>,
    pub callbacks: Arc<OwnedSuccessHandler>,
    pub tasks: TaskTracker,
}

#[derive(Debug, Error)]
enum CallLoggingError {
    #[error("the call's litellm_params could not be converted to JSON")]
    Json(#[source] serde_json::Error),
}

pub struct CallStreamLogging {
    logging: InteractionsLogging,
    handles: StreamHandles,
}

impl CallStreamLogging {
    #[must_use]
    pub fn for_call(handles: StreamHandles) -> Self {
        let logging = {
            let held = handles.state.lock().unwrap_or_else(PoisonError::into_inner);
            let params = held
                .as_ref()
                .and_then(|state| state.logging.model_call_details.get("litellm_params"));
            InteractionsLogging {
                model_call_details: params.map_or_else(Params::new, copied_params),
            }
        };
        Self { logging, handles }
    }

    fn spawn_async_handler(&self, mode: HandlerMode, request: SuccessRequest) {
        let state = Arc::clone(&self.handles.state);
        let callbacks = Arc::clone(&self.handles.callbacks);
        self.handles.tasks.spawn(async move {
            let Some(mut held) = take_state(&state) else {
                return;
            };
            let handler = SuccessHandler::from(callbacks.as_ref());
            match mode {
                HandlerMode::Dispatch => {
                    dispatch_success_handlers(
                        &handler,
                        &mut held.logging,
                        &mut held.correlation,
                        &request,
                    )
                    .await;
                }
                HandlerMode::AsyncOnly => {
                    async_success_handler(
                        &handler,
                        &mut held.logging,
                        &mut held.correlation,
                        &request,
                    )
                    .await;
                }
            }
            *state.lock().unwrap_or_else(PoisonError::into_inner) = Some(held);
        });
    }
}

impl InteractionsStreamLogging for CallStreamLogging {
    fn logging(&mut self) -> &mut InteractionsLogging {
        &mut self.logging
    }

    fn clock(&self) -> &dyn SuccessClock {
        self.handles.callbacks.clock.as_ref()
    }

    fn dispatch_success_handlers(&self, call: InteractionsSuccessCall) {
        let Some(request) = success_request(&call) else {
            return;
        };
        self.spawn_async_handler(HandlerMode::Dispatch, request);
    }

    fn run_async_success_handler(&self, call: InteractionsSuccessCall) {
        let Some(request) = success_request(&call) else {
            return;
        };
        if Handle::try_current().is_ok() {
            self.spawn_async_handler(HandlerMode::AsyncOnly, request);
            return;
        }
        let Ok(runtime) = Builder::new_current_thread().enable_all().build() else {
            tracing::warn!("the interaction logging runtime could not be built");
            return;
        };
        let Some(mut held) = take_state(&self.handles.state) else {
            return;
        };
        let handler = SuccessHandler::from(self.handles.callbacks.as_ref());
        runtime.block_on(async_success_handler(
            &handler,
            &mut held.logging,
            &mut held.correlation,
            &request,
        ));
        *self
            .handles
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(held);
    }

    fn submit_success_handler(&self, call: InteractionsSuccessCall) {
        let Some(request) = success_request(&call) else {
            return;
        };
        let Some(mut held) = take_state(&self.handles.state) else {
            return;
        };
        let handler = SuccessHandler::from(self.handles.callbacks.as_ref());
        success_handler(&handler, &mut held.logging, &mut held.correlation, &request);
        *self
            .handles
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(held);
    }
}

enum HandlerMode {
    Dispatch,
    AsyncOnly,
}

fn take_state(
    state: &Arc<Mutex<Option<InteractionLoggingState>>>,
) -> Option<InteractionLoggingState> {
    let taken = state.lock().unwrap_or_else(PoisonError::into_inner).take();
    if taken.is_none() {
        tracing::warn!("the interaction stream logging state is held by another call");
    }
    taken
}

fn copied_params(params: &Json) -> Params {
    match params_to_fields(params) {
        Ok(value) => Params::from([(String::from("litellm_params"), value)]),
        Err(error) => {
            tracing::warn!(%error, "the interaction stream litellm_params could not be copied");
            Params::new()
        }
    }
}

fn params_to_fields(params: &Json) -> Result<JsonValue, CallLoggingError> {
    let encoded = serde_json::to_string(params).map_err(CallLoggingError::Json)?;
    let parsed = serde_json::from_str(&encoded).map_err(CallLoggingError::Json)?;
    Ok(parsed)
}

fn success_request(call: &InteractionsSuccessCall) -> Option<SuccessRequest> {
    let Ok(encoded) = serde_json::to_string(&call.response) else {
        tracing::warn!("the completed interaction chunk could not be encoded");
        return None;
    };
    let Ok(response) = serde_json::from_str::<Json>(&encoded) else {
        tracing::warn!("the completed interaction chunk could not be decoded");
        return None;
    };
    Some(SuccessRequest {
        result: SuccessResult::Other(response),
        start_time: Some(call.start_time),
        end_time: Some(call.end_time),
        cache_hit: call.cache_hit,
        prefer_async_handlers: call.prefer_async_handlers,
        standard_logging_object: None,
        guardrail_snapshot: None,
    })
}

mod tests;
