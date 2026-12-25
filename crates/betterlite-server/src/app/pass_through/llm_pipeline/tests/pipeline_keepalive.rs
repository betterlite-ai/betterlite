use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::to_bytes;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_server_passthrough::passthrough_processor::ProcessedReply;

use super::pipeline_calls::{FRAMES, FakePreCall, direct_record, pipeline, pre_call, processed};
use super::support::{SSE_HEADERS, configured, two_deployments};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::app::pass_through::llm_pipeline::errors::PassthroughFailure;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::state::ServerState;

// several keepalive intervals, so the stream is open before the call answers
const SLOW: Duration = Duration::from_secs(1);
const PING: &str = ": ping\n\n";
const DONE: &str = "data: [DONE]\n\n";

// a configured server with no router installed and a quarter-second keepalive
fn kept_alive_state() -> Arc<ServerState> {
    let dead = SocketAddr::from(([127, 0, 0, 1], 9));
    let source = format!(
        "{}litellm_settings:\n  sse_keepalive_ping_interval_seconds: 0.25\n",
        two_deployments(dead, dead)
    );
    configured(&source)
}

fn recording(state: &ServerState) -> Arc<RecordingProxyHooks> {
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    hooks
}

// the whole body of the stream the keepalive opened
async fn streamed_text(answered: Result<ProcessedReply, PassthroughFailure>) -> String {
    let Ok(ProcessedReply::Streaming(answer)) = answered else {
        panic!("a slow streaming call opened no stream");
    };
    assert_eq!(answer.headers()["x-accel-buffering"], "no");
    let body = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

#[tokio::test]
async fn pipeline_a_slow_stream_opens_with_keepalives_and_relays_the_frames() {
    let served = serve(reply("200 OK", &SSE_HEADERS, FRAMES), SLOW).unwrap();
    let state = kept_alive_state();
    let step = pre_call(Some(format!("http://{}/v1", served.address)), false);
    let answered = processed(&pipeline(&state, &step), &direct_record(true), None).await;
    let text = streamed_text(answered).await;
    assert!(text.starts_with(PING), "{text}");
    assert!(text.ends_with(FRAMES), "{text}");
}

#[tokio::test]
async fn pipeline_a_late_failure_ends_the_stream_with_an_error_frame_after_one_failure_hook() {
    let state = kept_alive_state();
    let hooks = recording(&state);
    let step = Arc::new(FakePreCall {
        api_base: None,
        refusal: true,
        delay: SLOW,
        seen: Mutex::new(Vec::new()),
    });
    let answered = processed(&pipeline(&state, &step), &direct_record(true), None).await;
    let text = streamed_text(answered).await;
    assert!(text.starts_with(PING), "{text}");
    assert!(text.contains("the key is over its budget"), "{text}");
    assert!(text.ends_with(DONE), "{text}");
    assert_eq!(hooks.calls().failures, 1);
}

#[tokio::test]
async fn pipeline_a_failure_inside_the_first_interval_is_left_to_the_route() {
    let state = kept_alive_state();
    let hooks = recording(&state);
    let step = pre_call(None, true);
    let answered = processed(&pipeline(&state, &step), &direct_record(true), None).await;
    let Err(failure) = answered else {
        panic!("a refusal inside the first interval opened a stream");
    };
    assert!(matches!(failure.kind, LlmApiFailure::Proxy(_)));
    assert_eq!(failure.context.call_id.as_deref(), Some("call-refused"));
    // the route's handle_llm_api_exception runs the failure hook, so the keepalive did not
    assert_eq!(hooks.calls().failures, 0);
}
