#![cfg(test)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};

use super::StreamSuccess;
use crate::app::inference::success_logging::SuccessExit;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::proxy_logging::deferred_stream::DeferredSuccess as _;
use crate::proxy_logging::deferred_stream::tests::support::{assembled_response, stream_state};
use crate::routes::chat::call_hooks::tests::{drain_tasks, hooked_app};

// what the armed chat closure hands its success handlers for a parked stream
fn parked_success() -> SuccessRequest {
    SuccessRequest {
        result: SuccessResult::Chat(assembled_response()),
        start_time: None,
        end_time: None,
        cache_hit: Some(false),
        prefer_async_handlers: true,
        standard_logging_object: None,
        guardrail_snapshot: None,
    }
}

#[tokio::test]
async fn deferred_success_reaches_the_logger_once_on_the_requests_state() {
    let upstream = SocketAddr::from(([127, 0, 0, 1], 9));
    let (_router, state, _proxy) = hooked_app("openai/gpt-4o-mini", upstream, "").await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let success = Arc::new(StreamSuccess {
        state: Arc::new(Mutex::new(stream_state())),
        exit: SuccessExit::for_server(&state).unwrap(),
    });
    success
        .dispatch_success_handlers(parked_success())
        .await
        .unwrap();
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "call-deferred");
}
