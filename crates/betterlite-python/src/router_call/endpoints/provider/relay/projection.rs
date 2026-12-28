use std::sync::{Arc, RwLock};

use betterlite_config::sections::logging_privacy::Settings;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_service_events::clock::SystemClock;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::ports::{StandardPayloadBuilder, StreamAssembler};
use betterlite_logging::logging_success::types::{SuccessError, SuccessMode, SuccessResult};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::decisions::Json;
use betterlite_router_ports::router_caches::attempts::AttemptLeg;
use betterlite_router_ports::router_caches::{Callbacks, RouterCaches};
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use chrono::{DateTime, FixedOffset};

struct Projection(Callbacks<ChatStreamAssembler>);

impl StreamAssembler for Projection {
    fn logged_result(
        &self,
        state: &mut LoggingState,
        result: SuccessResult,
    ) -> Result<SuccessResult, SuccessError> {
        // The provider projects full bodies before returning and calls this same hook on relay flush.
        Ok(self.0.observe_passthrough(&state.litellm_params, result))
    }

    fn assemble(
        &self,
        state: &LoggingState,
        result: &SuccessResult,
        mode: SuccessMode,
    ) -> Option<Json> {
        self.0.inner.assemble(state, result, mode)
    }
}

impl StandardPayloadBuilder for Projection {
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

pub(in crate::router_call::endpoints) fn handler(
    caches: &RouterCaches,
    source: &Arc<dyn RouterSource>,
    clock: &Arc<dyn WrapperClock>,
) -> Arc<OwnedSuccessHandler> {
    let observer = Arc::new(Projection(Callbacks {
        inner: Arc::new(ChatStreamAssembler),
        source: Arc::clone(source),
        cooldowns: Arc::clone(&caches.cooldowns),
        counters: Arc::clone(&caches.counters),
        clock: Arc::clone(clock),
        leg: AttemptLeg::Async,
    }));
    Arc::new(OwnedSuccessHandler {
        registry: Arc::new(RwLock::new(CallbackRegistry::new(0))),
        payload_builder: Arc::<Projection>::clone(&observer),
        stream_assembler: observer,
        clock: Arc::new(SystemClock),
        excluded_fields: Vec::new(),
        known_callback: Arc::new(|_| false),
        privacy: Arc::new(Settings::default()),
        cost: None,
    })
}
