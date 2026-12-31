use std::io;
use std::sync::Arc;

use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::passthrough_stream_lifecycle::failure::{
    StreamFailure, StreamFailureDispatch as _,
};
use betterlite_models::decisions::Json;
use futures_util::FutureExt as _;
use tokio::time::timeout;

use super::{Duration, created, server_state};
use crate::app::pass_through::routes::deps::failure::StreamFailures;
use crate::passthrough::callbacks::TeamCallbackWiring;
use crate::proxy_logging::failure_ports::runtime::failure_runtime;

fn upstream_failure(message: &'static str) -> StreamFailure {
    StreamFailure::upstream(
        "APIConnectionError".to_owned(),
        message.to_owned(),
        String::new(),
        Arc::new(io::Error::other(message)),
    )
}

fn failure_flag(held: &LoggingState) -> Option<Json> {
    held.model_call_details
        .get("has_logged_async_failure")
        .cloned()
}

#[tokio::test]
async fn a_stream_failure_runs_the_async_failure_handlers_on_the_stream_state() {
    let state = server_state();
    let failures = StreamFailures {
        runtime: Arc::new(failure_runtime(&state).unwrap()),
    };
    let logging = created(&TeamCallbackWiring::default());
    let failure = upstream_failure("the upstream closed the stream");
    failures
        .dispatch_failure(Arc::clone(&logging.object), &failure)
        .await;
    let logged = logging.object.read(&mut failure_flag).unwrap();
    assert_eq!(logged, Some(Json::Bool(true)));
}

// the caller of the failure work goes away after its first poll; the blocking handlers still put the state back
#[tokio::test]
async fn a_cancelled_failure_dispatch_still_restores_the_stream_state() {
    let state = server_state();
    let failures = StreamFailures {
        runtime: Arc::new(failure_runtime(&state).unwrap()),
    };
    let logging = created(&TeamCallbackWiring::default());
    let failure = upstream_failure("cancelled");
    let work = failures.dispatch_failure(Arc::clone(&logging.object), &failure);
    let _: Option<()> = work.now_or_never();
    let tracker = &state.shared.http.tracker;
    tracker.close();
    timeout(Duration::from_secs(5), tracker.wait())
        .await
        .unwrap();
    assert!(logging.object.slot.lock().unwrap().is_some());
}
