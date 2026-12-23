use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::logging_service_events::wiring::LoggingWiring;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use indexmap::IndexMap;

use super::call_hooks::{ASKED_STREAM, STREAM};
use crate::routes::chat::call_hooks::tests::{exchanged, hooked_app, posted};
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

// a success logger that keeps the litellm_call_id of every event it gets; the payload's id is the response id
#[derive(Default)]
struct SeenSuccesses {
    ids: Mutex<Vec<String>>,
}

#[async_trait]
impl CallbackLogger for SeenSuccesses {
    fn callback_name(&self) -> &'static str {
        "seen_successes"
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event.payload.litellm_call_id.clone().unwrap_or_default());
        Ok(())
    }
}

// the booted wiring with its success handler's registry replaced by one that holds the recording logger
fn record_successes(state: &Arc<ServerState>, seen: &Arc<SeenSuccesses>) {
    let wiring = Slot::wiring(state).unwrap();
    let mut registry = CallbackRegistry::new(10_usize);
    let identity = CallbackIdentity {
        class_name: String::from("SeenSuccesses"),
        attributes: IndexMap::new(),
    };
    let logger: Arc<dyn CallbackLogger> = Arc::<SeenSuccesses>::clone(seen);
    let registration = registry.register(
        identity,
        CallbackSink::Logger(logger),
        CallbackList::Callbacks,
    );
    assert_eq!(registration, Registration::Registered);
    let mut success = OwnedSuccessHandler::clone(&wiring.success);
    success.registry = Arc::new(registry);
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

#[tokio::test]
async fn chat_stream_state_reaches_the_success_logger_once_with_the_step_call_id() {
    let answer = reply("200 OK", &[("content-type", "text/event-stream")], STREAM);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let request = posted("/v1/chat/completions", ASKED_STREAM);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(
        exchange.body.ends_with("data: [DONE]\n\n"),
        "{}",
        exchange.body
    );
    let tracker = state.shared.http.tracker.clone();
    tracker.close();
    tracker.wait().await;
    let ids = seen
        .ids
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(ids, vec![String::from("client-call")]);
}
