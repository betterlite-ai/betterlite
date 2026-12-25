use super::convert::Call;
use betterlite_config::sections::logging_privacy::Settings;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_interactions::completion::InteractionLoggingState;
use betterlite_logging::logging_interactions::reservation::{ReleaseFuture, ReservationRelease};
use betterlite_logging::logging_service_events::clock::SystemClock;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::ports::StandardPayloadBuilder;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::call_helpers::metadata::MetadataMap;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use chrono::{DateTime, FixedOffset, Utc};
use indexmap::IndexMap;
use std::convert::Infallible;
use std::future::ready;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use uuid::Uuid;

// The SDK has no proxy budget reservation or installed payload sinks.
#[derive(Clone)]
pub(super) struct Local;
impl ReservationRelease for Local {
    type Error = Infallible;
    fn release<'release>(
        &'release self,
        _reservation: &'release MetadataMap,
    ) -> ReleaseFuture<'release, Self::Error> {
        Box::pin(ready(Ok(())))
    }
}
impl StandardPayloadBuilder for Local {
    fn build(
        &self,
        _state: &LoggingState,
        _response: &Json,
        _start: DateTime<FixedOffset>,
        _end: DateTime<FixedOffset>,
    ) -> Option<StandardLoggingPayload> {
        None
    }
}
pub(super) fn callbacks() -> Arc<OwnedSuccessHandler> {
    Arc::new(OwnedSuccessHandler {
        registry: Arc::new(RwLock::new(CallbackRegistry::new(0))),
        payload_builder: Arc::new(Local),
        stream_assembler: Arc::new(ChatStreamAssembler),
        clock: Arc::new(SystemClock),
        excluded_fields: Vec::new(),
        known_callback: Arc::new(|_| false),
        privacy: Arc::new(Settings::default()),
        cost: None,
    })
}
pub(super) fn state(
    call: Option<&Call>,
    kind: &str,
    redactor: &Redactor,
) -> Result<InteractionLoggingState, LoggingStateError> {
    let mut correlation = CorrelationContext::default();
    let init = LoggingInit {
        model: call
            .and_then(|request| request.model.clone())
            .unwrap_or_default(),
        call_type: kind.to_owned(),
        start_time: Utc::now().fixed_offset(),
        litellm_call_id: Uuid::new_v4().to_string(),
        function_id: Uuid::new_v4().to_string(),
        messages: None,
        stream: call.and_then(|request| request.stream),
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
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    let logging = LoggingState::new(
        init,
        setup,
        redactor,
        || Uuid::new_v4().to_string(),
        || Duration::ZERO,
    )?;
    Ok(InteractionLoggingState {
        logging,
        correlation,
    })
}
