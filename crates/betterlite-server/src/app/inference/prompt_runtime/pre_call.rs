use crate::guardrails::callback_caps::errors::PreCallHookError;
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::walk::ports::{PreCallMode, PreCallRequest};
use crate::pre_call_step::step::HookLog;
use crate::proxy_logging::ports::PreCall;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use opentelemetry::Context;
use std::sync::PoisonError;
struct PreCallLog {
    slot: Option<HookLog>,
    state: Option<LoggingState>,
}

impl PreCallLog {
    fn take() -> Self {
        let slot = Context::map_current(|context| context.get::<HookLog>().cloned());
        let state = slot
            .as_ref()
            .and_then(|log| log.0.lock().unwrap_or_else(PoisonError::into_inner).take());
        Self { slot, state }
    }
}

impl Drop for PreCallLog {
    fn drop(&mut self) {
        if let (Some(slot), Some(state)) = (&self.slot, self.state.take()) {
            *slot.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(state);
        }
    }
}

pub(crate) async fn run(
    hook: &PreCallHook,
    mut call: PreCall<'_>,
    mode: PreCallMode,
) -> Result<Option<JsonMap>, PreCallHookError> {
    let mut log = PreCallLog::take();
    if let (Some(data), Some(logging)) = (&mut call.data, log.state.as_mut()) {
        hook.prepare_prompt(data, logging, call.call_type, mode)
            .await?;
    }
    let request = PreCallRequest {
        call_type: call.call_type,
        mode,
        endpoint_type: call.endpoint_type,
        logging: None,
    };
    hook.run(Some(call.key), call.data, call.callbacks, request)
        .await
        .map_err(PreCallHookError::from)
}
