#![cfg(test)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_http::error::HttpError;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::parked_stream::DetachedFailureHook;
use betterlite_logging::worker::DEFAULT_EVENT_TIMEOUT;
use betterlite_models::decisions::Json;
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;
use tokio::sync::{Notify, oneshot};
use tokio::time::{advance, timeout};
use uuid::Uuid;

use super::super::super::tests::pending::register_pending;
use super::{
    CALL_ID, HEAD, MODEL, StreamLog, TAIL, drain_tasks, fixture, host_stream, logged,
    native_request,
};
use crate::api::anthropic_messages_routes::hooks::MessagesHooks as _;
use crate::app::inference::route_pre_call::messages_hooks::ProxyMessagesHooks;
use crate::proxy_logging::failure_ports::tests::record_failures;

#[derive(Default)]
struct Hook {
    calls: Mutex<Vec<(String, String)>>,
    fired: Notify,
}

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
        self.calls
            .lock()
            .unwrap()
            .push((held.litellm_call_id.clone(), message.to_owned()));
        self.fired.notify_one();
    }
}

#[tokio::test]
async fn stream_logging_the_failure_stamp_uses_the_gateway_id_generator() {
    let server = fixture().server;
    let (runtime, _recorder) = logged(&server);
    let mut native = native_request(&server, MODEL);
    let services = Arc::get_mut(native.streams.as_mut().unwrap()).unwrap();
    services.next_id = Uuid::nil;
    let stamp = services.failure_stamp();
    assert_eq!(stamp.id, "chatcmpl-00000000-0000-0000-0000-000000000000");
    runtime.stop_workers().await;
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
    let mut body = host_stream(source.boxed(), StreamLog::start(&native), false);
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
        *hook.calls.lock().unwrap(),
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
    let body = host_stream(reads.boxed(), StreamLog::start(&native), false);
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
    let body = host_stream(reads.boxed(), StreamLog::start(&native), false);
    native.superseded.store(true, Ordering::Release);
    drop(body);
    release.send(()).unwrap();
    drain_tasks(&server).await;
    runtime.stop_workers().await;
    assert!(seen.call_ids().is_empty());
    assert_eq!(recorder.count(), 0);
    assert!(state.lock().unwrap().parked.on_detached_failure.is_some());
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
    let mut body = host_stream(reads.boxed(), StreamLog::start(&native), false);
    assert!(body.next_chunk().await.unwrap().is_some());
    logger.entered.notified().await;
    assert_eq!(state.try_lock().unwrap().litellm_call_id, CALL_ID);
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
    assert_eq!(hook.calls.lock().unwrap().len(), 1);
    assert_eq!(recorder.count(), 0);
}

#[tokio::test(start_paused = true)]
async fn stream_logging_a_stuck_callback_cannot_block_the_hook_or_shutdown() {
    let server = fixture().server;
    let logger = register_pending(&server, false);
    let (runtime, recorder) = logged(&server);
    let native = native_request(&server, MODEL);
    let hook = Arc::new(Hook::default());
    let state = native.logging.as_ref().unwrap();
    state.lock().unwrap().parked.on_detached_failure = Some(Arc::<Hook>::clone(&hook));
    let reads = stream::iter([Ok(HEAD.as_bytes().to_vec()), Err(HttpError::Timeout)]);
    let body = host_stream(reads.boxed(), StreamLog::start(&native), false);
    logger.entered.notified().await;
    drop(body);
    timeout(Duration::from_secs(2), hook.fired.notified())
        .await
        .unwrap();
    assert_eq!(runtime.worker.stats().timed_out, 0);
    advance(DEFAULT_EVENT_TIMEOUT.saturating_add(Duration::from_secs(1))).await;
    runtime.worker.flush().await;
    assert_eq!(runtime.worker.stats().timed_out, 1);
    drain_tasks(&server).await;
    runtime.stop_workers().await;
    assert_eq!(logger.asynchronous.load(Ordering::SeqCst), 1);
    assert_eq!(hook.calls.lock().unwrap().len(), 1);
    assert_eq!(recorder.count(), 0);
    let held = state.try_lock().unwrap();
    assert_eq!(held.litellm_call_id, CALL_ID);
    assert!(held.parked.on_detached_failure.is_none());
    assert!(
        held.model_call_details
            .contains_key("standard_logging_object")
    );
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
    let slots = Arc::clone(&log.seams.slots);
    let reads = stream::iter([Ok(HEAD.as_bytes().to_vec()), Ok(TAIL.as_bytes().to_vec())]);
    let body = host_stream(reads.boxed(), Some(log), false);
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
    // Dropping the body could submit a stale job and hide a missed deadline in the pump.
    assert!(slots.fields.lock().unwrap().deferred_args.is_none());
    assert_eq!(
        runtime.messages_worker.stats().accepted,
        usize::from(!superseded)
    );
    drop(body);
    runtime.messages_worker.flush().await;
    assert_eq!(recorder.count(), usize::from(!superseded));
    if !superseded {
        assert_eq!(recorder.only_call().0.payload.completion_tokens, 5);
    }
    runtime.stop_workers().await;
}
