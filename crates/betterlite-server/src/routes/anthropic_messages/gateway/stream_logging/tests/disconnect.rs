#![cfg(test)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_http::error::HttpError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::parked_stream::DetachedFailureHook;
use betterlite_models::decisions::Json;
use futures_util::StreamExt as _;
use futures_util::stream;
use tokio::sync::oneshot;

use super::{
    CALL_ID, HEAD, MODEL, StreamLog, TAIL, drain_tasks, fixture, host_stream, logged,
    native_request,
};
use crate::api::anthropic_messages_routes::hooks::MessagesHooks as _;
use crate::app::inference::route_pre_call::messages_hooks::ProxyMessagesHooks;
use crate::proxy_logging::failure_ports::tests::record_failures;

#[derive(Default)]
struct Hook(Mutex<Vec<(String, String)>>);

#[async_trait]
impl DetachedFailureHook for Hook {
    async fn fire(&self, state: Arc<Mutex<LoggingState>>, message: &str) {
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
    assert!(state.lock().unwrap().parked.on_detached_failure.is_none());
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
