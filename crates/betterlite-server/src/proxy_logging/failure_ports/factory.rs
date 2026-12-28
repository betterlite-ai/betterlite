use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_failure::FailureClock as _;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, Messages, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use uuid::Uuid;

use super::json::{decision, decisions};
use super::logging::ProxyFailureLogging;
use super::runtime::FailureRuntime;
use crate::failure_hook::ports::{FailureLogging, LoggingFactory};

// LiteLLM's function_setup for a request that failed before any logging object existed
pub struct StateLoggingFactory {
    pub runtime: Arc<FailureRuntime>,
}

fn body_text(request_data: &JsonMap, field: &str) -> Option<String> {
    request_data
        .get(field)
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}

impl StateLoggingFactory {
    // function_setup's Logging(...) over the request body, before anything holds it
    pub fn logging_state(
        &self,
        route: &str,
        call_id: &str,
        request_data: &JsonMap,
    ) -> Result<LoggingState, LoggingStateError> {
        let messages = request_data
            .get("messages")
            .and_then(JsonValue::as_array)
            .map(|items| Messages::Values(items.iter().map(decision).collect()));
        let init = LoggingInit {
            model: body_text(request_data, "model").unwrap_or_default(),
            call_type: route.to_owned(),
            start_time: self.runtime.clock.now(),
            litellm_call_id: call_id.to_owned(),
            function_id: body_text(request_data, "id").unwrap_or_default(),
            messages,
            stream: request_data.get("stream").and_then(JsonValue::as_bool),
            litellm_trace_id: body_text(request_data, "litellm_trace_id"),
            kwargs: decisions(request_data),
            litellm_params: IndexMap::new(),
            callback_dynamic_params: IndexMap::new(),
            trusted_callback_vars: Vec::new(),
            standard_built_in_tools_params: IndexMap::new(),
            dynamic_callbacks: DynamicCallbacks::default(),
            applied_guardrails: None,
            request_logging: RequestLoggingFlags::default(),
            callback_policy: CallbackPolicy::default(),
        };
        let setup = CorrelationSetup {
            context: &mut CorrelationContext::default(),
            settings: CorrelationSettings::default(),
        };
        LoggingState::new(
            init,
            setup,
            &self.runtime.redactor,
            || Uuid::new_v4().to_string(),
            || Duration::ZERO,
        )
    }
}

impl LoggingFactory for StateLoggingFactory {
    fn create_logging(
        &self,
        route: &str,
        call_id: &str,
        request_data: &JsonMap,
    ) -> Result<Arc<dyn FailureLogging>, LoggingStateError> {
        let state = self.logging_state(route, call_id, request_data)?;
        Ok(Arc::new(ProxyFailureLogging {
            state: Arc::new(Mutex::new(state)),
            runtime: Arc::clone(&self.runtime),
        }))
    }
}
