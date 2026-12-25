#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::logging_service_events::wiring::LoggingWiring;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

// one success event as the logger got it: the call id and the response its payload carries
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Logged {
    pub(crate) call_id: String,
    pub(crate) response: Option<Json>,
    pub(crate) start_time: Decimal,
    pub(crate) end_time: Decimal,
    pub(crate) guardrails: Vec<String>,
    // the url and status of the upstream exchange the call details carried, None when the state held no exchange
    pub(crate) upstream: Option<(String, u16)>,
    pub(crate) call_type: String,
    pub(crate) key_hash: Option<String>,
    pub(crate) litellm_metadata: IndexMap<String, Json>,
}

#[derive(Default)]
pub(crate) struct SeenSuccesses {
    events: Mutex<Vec<Logged>>,
}

impl SeenSuccesses {
    pub(crate) fn logged(&self) -> Vec<Logged> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, event: &LoggerEvent, upstream: Option<(String, u16)>) {
        let payload = &event.payload;
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Logged {
                call_id: payload.litellm_call_id.clone().unwrap_or_default(),
                response: payload.response.clone(),
                start_time: payload.start_time,
                end_time: payload.end_time,
                guardrails: payload
                    .guardrail_information
                    .iter()
                    .flatten()
                    .filter_map(|record| record.guardrail_name.clone().flatten())
                    .collect(),
                upstream,
                call_type: payload.call_type.clone(),
                key_hash: payload.metadata.user_api_key_hash.clone(),
                litellm_metadata: IndexMap::clone(&event.litellm_metadata),
            });
    }
}

#[async_trait]
impl CallbackLogger for SeenSuccesses {
    fn callback_name(&self) -> &'static str {
        "seen_successes"
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.record(&event, None);
        Ok(())
    }

    // reading the call details is what hands this logger the SuccessCall, and with it the upstream exchange
    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        let upstream = call
            .upstream
            .as_ref()
            .map(|exchange| (exchange.request.url.to_string(), exchange.status_code));
        self.record(&event, upstream);
        Ok(())
    }
}

// the booted wiring with its success handler's registry replaced by one that holds the recording logger
pub(crate) fn record_successes<Recorder>(state: &Arc<ServerState>, seen: &Arc<Recorder>)
where
    Recorder: CallbackLogger + 'static,
{
    let wiring = Slot::wiring(state).unwrap();
    let mut registry = CallbackRegistry::new(10_usize);
    let identity = CallbackIdentity {
        class_name: seen.callback_name().to_owned(),
        attributes: IndexMap::new(),
    };
    let logger: Arc<dyn CallbackLogger> = Arc::<Recorder>::clone(seen);
    let registration = registry.register(
        identity,
        CallbackSink::Logger(logger),
        CallbackList::Callbacks,
    );
    assert_eq!(registration, Registration::Registered);
    let mut success = OwnedSuccessHandler::clone(&wiring.success);
    success.registry = Arc::new(RwLock::new(registry));
    let _installed = Slot::install(
        state,
        LoggingWiring {
            pipeline: Arc::clone(&wiring.pipeline),
            stream_assembler: Arc::clone(&wiring.stream_assembler),
            success: Arc::new(success),
            worker_settings: wiring.worker_settings,
            log_level: wiring.log_level,
            json_logs: wiring.json_logs,
        },
    );
}
