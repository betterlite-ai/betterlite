use std::sync::Arc;
use std::time::Duration;

use betterlite_core::api::claude_skill_write::Routing;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_openai::chat::execution::ChatExecutor;
use indexmap::IndexMap;

use crate::mcp::outbound_credentials::{SystemWallClock, WallClock as _};

pub(super) struct CallLogging {
    pub(super) executor: Arc<ChatExecutor>,
    pub(super) clock: SystemWallClock,
}

impl CallLogging {
    pub(super) fn begin(
        &self,
        operation: &str,
        routing: &Routing,
    ) -> Result<LoggingState, LoggingStateError> {
        let next_id = self.executor.next_id;
        let init = LoggingInit {
            model: routing.model.clone().unwrap_or_default(),
            call_type: operation.to_owned(),
            start_time: self.clock.now().fixed_offset(),
            litellm_call_id: next_id().to_string(),
            function_id: String::new(),
            messages: None,
            stream: None,
            litellm_trace_id: None,
            kwargs: IndexMap::new(),
            litellm_params: IndexMap::new(),
            callback_dynamic_params: IndexMap::new(),
            trusted_callback_vars: Vec::new(),
            standard_built_in_tools_params: IndexMap::new(),
            dynamic_callbacks: DynamicCallbacks::default(),
            applied_guardrails: None,
            request_logging: RequestLoggingFlags::default(),
            callback_policy: CallbackPolicy::default(),
        };
        let mut context = CorrelationContext::default();
        let setup = CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        };
        LoggingState::new(
            init,
            setup,
            &self.executor.redactor,
            || next_id().to_string(),
            Duration::default,
        )
    }
}
