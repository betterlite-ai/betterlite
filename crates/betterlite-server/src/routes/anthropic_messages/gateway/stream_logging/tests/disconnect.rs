#![cfg(test)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::advance;

use async_trait::async_trait;
use betterlite_http::error::HttpError;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::parked_stream::DetachedFailureHook;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use futures_util::StreamExt as _;
use futures_util::stream;
use indexmap::IndexMap;
use rstest::rstest;
use tokio::sync::Notify;
use tokio::sync::oneshot;

use super::{
    CALL_ID, HEAD, MODEL, StreamLog, TAIL, drain_tasks, fixture, host_stream, logged,
    native_request,
};
use crate::api::anthropic_messages_routes::hooks::MessagesHooks as _;
use crate::app::inference::route_pre_call::messages_hooks::ProxyMessagesHooks;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::state::ServerState;

#[derive(Default)]
struct Hook(Mutex<Vec<(String, String)>>);

#[async_trait]
impl DetachedFailureHook for Hook {
    async fn fire(&self, state: Arc<Mutex<LoggingState>>, failure: &ExceptionFacts) {
        assert_eq!(failure.class_name, "ReadTimeout");
        assert_eq!(failure.status_code, None);
        let message = failure.message.as_deref().unwrap();
        let held = state.lock().unwrap();
        assert!(
            held.model_call_details
                .contains_key("combined_usage_object")
        );
        self.0
            .lock()
            .unwrap()
            .push((held.litellm_call_id.clone(), message.to_owned()));
    }
}

#[tokio::test]
async fn stream_logging_a_read_failure_after_detach_uses_both_chunks_and_fires_once() {
    let server = fixture().server;
    let seen = record_failures(&server);
    let (runtime, recorder) = logged(&server);
    let native = native_request(&server, MODEL);
    let hook = Arc::new(Hook::default());
    let state = native.logging.as_ref().unwrap();
    state.lock().unwrap().parked.on_detached_failure = Some(Arc::<Hook>::clone(&hook));
    let (release, wait) = oneshot::channel();
    let source = stream::iter([Ok(HEAD.as_bytes().to_vec())])
        .chain(stream::once(async move {
            wait.await.unwrap();
            Ok(TAIL.as_bytes().to_vec())
        }))
        .chain(stream::iter([Err(HttpError::Timeout)]));
    let mut body = host_stream(source.boxed(), StreamLog::start(&native));
    assert_eq!(
        body.next_chunk().await.unwrap(),
        Some(HEAD.as_bytes().to_vec())
    );
    drop(body);
    release.send(()).unwrap();
    drain_tasks(&server).await;
    runtime.stop_workers().await;
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
    assert_eq!(seen.total_tokens(), vec![15_i64]);
    assert_eq!(recorder.count(), 0);
    assert_eq!(
        *hook.0.lock().unwrap(),
        vec![(CALL_ID.to_owned(), HttpError::Timeout.to_string())]
    );
    let held = state.lock().unwrap();
    assert!(held.parked.on_detached_failure.is_none());
    let details = serde_json::to_value(&held.model_call_details).unwrap();
    let information = &details["standard_logging_object"]["error_information"];
    assert_eq!(information["error_class"], "ReadTimeout");
    assert_eq!(information["error_code"], "");
}

#[tokio::test]
async fn stream_logging_at_the_cap_bills_the_retained_prefix_and_aborts() {
    let server = fixture().server;
    let (runtime, recorder) = logged(&server);
    let native = native_request(&server, MODEL);
    let services = native.streams.as_ref().unwrap();
    let hooks = ProxyMessagesHooks {
        logging: Arc::clone(&server.shared.proxy_logging),
        tasks: server.shared.http.tracker.clone(),
        failure: Arc::clone(&services.failure),
        detached_drains: Arc::new(AtomicUsize::new(
            services.limits.unwrap().max_detached_stream_drains,
        )),
    };
    hooks.prepare_stream(&mut native.logging.as_ref().unwrap().lock().unwrap());
    let (release, wait) = oneshot::channel();
    let (polled, check) = oneshot::channel();
    let reads = stream::once(async move {
        wait.await.unwrap();
        Ok(HEAD.as_bytes().to_vec())
    })
    .chain(stream::once(async move {
        polled.send(()).unwrap();
        Ok(TAIL.as_bytes().to_vec())
    }));
    let body = host_stream(reads.boxed(), StreamLog::start(&native));
    drop(body);
    release.send(()).unwrap();
    drain_tasks(&server).await;
    runtime.stop_workers().await;
    assert!(check.await.is_err());
    let (event, call) = recorder.only_call();
    assert_eq!(event.payload.prompt_tokens, 10);
    assert_eq!(
        call.call_details.get("prompt_cache_response_complete"),
        Some(&Json::Bool(false))
    );
}

#[tokio::test]
async fn stream_logging_a_replaced_stream_leaves_the_new_attempts_hook_armed() {
    let server = fixture().server;
    let seen = record_failures(&server);
    let (runtime, recorder) = logged(&server);
    let native = native_request(&server, MODEL);
    let state = native.logging.as_ref().unwrap();
    state.lock().unwrap().parked.on_detached_failure = Some(Arc::new(Hook::default()));
    let (release, wait) = oneshot::channel();
    let reads = stream::once(async move {
        wait.await.unwrap();
        Err(HttpError::Timeout)
    });
    let body = host_stream(reads.boxed(), StreamLog::start(&native));
    native.superseded.store(true, Ordering::Release);
    drop(body);
    release.send(()).unwrap();
    drain_tasks(&server).await;
    runtime.stop_workers().await;
    assert!(seen.call_ids().is_empty());
    assert_eq!(recorder.count(), 0);
    assert!(state.lock().unwrap().parked.on_detached_failure.is_some());
}

#[derive(Default)]
struct PendingLogger {
    entered: Notify,
    release: Notify,
    asynchronous: AtomicUsize,
    synchronous: AtomicUsize,
}

#[async_trait]
impl CallbackLogger for PendingLogger {
    fn callback_name(&self) -> &'static str {
        "pending_failure"
    }

    fn log_failure_event(&self, _event: &LoggerEvent) -> Result<(), LoggerError> {
        self.synchronous.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn async_log_failure_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.asynchronous.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        self.release.notified().await;
        Ok(())
    }
}

fn register_pending(server: &ServerState, legacy: bool) -> Arc<PendingLogger> {
    let logger = Arc::new(PendingLogger::default());
    let sink = CallbackSink::Logger(Arc::<PendingLogger>::clone(&logger));
    {
        let mut registry = server.shared.callbacks.write().unwrap();
        let mut add = |name: &str, callback| {
            let identity = CallbackIdentity {
                class_name: name.to_owned(),
                attributes: IndexMap::new(),
            };
            assert_eq!(
                registry.register(identity, callback, CallbackList::Failure),
                Registration::Registered
            );
        };
        add("PendingLogger", sink);
        if legacy {
            add("Legacy", CallbackSink::Tracing);
        }
    }
    logger
}

#[rstest]
#[case::async_only(false)]
#[case::legacy_callback(true)]
#[tokio::test]
async fn stream_logging_disconnect_during_a_pending_failure_callback(#[case] legacy: bool) {
    let server = fixture().server;
    let (runtime, recorder) = logged(&server);
    let native = native_request(&server, MODEL);
    let logger = register_pending(&server, legacy);
    let hook = Arc::new(Hook::default());
    let state = native.logging.as_ref().unwrap();
    state.lock().unwrap().parked.on_detached_failure = Some(Arc::<Hook>::clone(&hook));
    let reads = stream::iter([Ok(HEAD.as_bytes().to_vec()), Err(HttpError::Timeout)]);
    let mut body = host_stream(reads.boxed(), StreamLog::start(&native));
    assert!(body.next_chunk().await.unwrap().is_some());
    logger.entered.notified().await;
    drop(body);
    // The callback needs this same single-threaded reactor to complete.
    tokio::task::yield_now().await;
    logger.release.notify_one();
    drain_tasks(&server).await;
    runtime.stop_workers().await;
    assert_eq!(logger.asynchronous.load(Ordering::SeqCst), 1);
    assert_eq!(
        logger.synchronous.load(Ordering::SeqCst),
        usize::from(legacy)
    );
    assert_eq!(hook.0.lock().unwrap().len(), 1);
    assert_eq!(recorder.count(), 0);
}

#[rstest]
#[case::unacknowledged(3, false)]
#[case::no_room_for_flush(2, false)]
#[case::blocked_chunk(1, false)]
#[case::superseded(3, true)]
#[tokio::test(start_paused = true)]
async fn stream_logging_a_stalled_reader_cannot_hold_the_pump_past_its_deadline(
    #[case] capacity: usize,
    #[case] superseded: bool,
) {
    let server = fixture().server;
    let (runtime, recorder) = logged(&server);
    let native = native_request(&server, MODEL);
    let mut log = StreamLog::start(&native).unwrap();
    log.limits.queue_maxsize = capacity;
    let registry = Arc::clone(&log.services.registry);
    let reads = stream::iter([Ok(HEAD.as_bytes().to_vec()), Ok(TAIL.as_bytes().to_vec())]);
    let body = host_stream(reads.boxed(), Some(log));
    tokio::task::yield_now().await;
    native.superseded.store(superseded, Ordering::Release);
    advance(Duration::from_secs(29)).await;
    tokio::task::yield_now().await;
    assert_eq!(registry.sizes().live_pumps, 1);
    assert_eq!(registry.sizes().detached_drains, 0);
    assert_eq!(runtime.messages_worker.stats().accepted, 0);
    advance(Duration::from_secs(2)).await;
    tokio::task::yield_now().await;
    assert_eq!(registry.sizes().live_pumps, 0);
    drop(body);
    runtime.messages_worker.flush().await;
    assert_eq!(recorder.count(), usize::from(!superseded));
    if !superseded {
        assert_eq!(recorder.only_call().0.payload.completion_tokens, 5);
    }
    runtime.stop_workers().await;
}
