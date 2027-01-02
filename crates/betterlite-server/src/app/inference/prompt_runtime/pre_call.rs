use crate::guardrails::callback_caps::errors::PreCallHookError;
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::prompt::run_logged;
use crate::guardrails::pre_call_hook::walk::PreCallWalk;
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
    call: PreCall<'_>,
    mode: PreCallMode,
) -> Result<Option<JsonMap>, PreCallHookError> {
    let mut log = PreCallLog::take();
    let data = match (call.data, log.state.as_mut()) {
        (Some(input), Some(logging)) => {
            let walk = PreCallWalk {
                hook,
                user_api_key_dict: Some(call.key),
                call_type: call.call_type,
                mode,
                endpoint_type: call.endpoint_type,
            };
            return run_logged(&walk, call.callbacks, input, logging).await;
        }
        (input, _) => input,
    };
    let request = PreCallRequest {
        call_type: call.call_type,
        mode,
        endpoint_type: call.endpoint_type,
        logging: None,
    };
    hook.run(Some(call.key), data, call.callbacks, request)
        .await
        .map_err(PreCallHookError::from)
}
