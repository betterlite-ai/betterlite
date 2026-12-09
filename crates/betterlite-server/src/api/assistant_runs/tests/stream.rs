use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderValue};
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::WireField;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::thread_runs::records::RunEvent;
use futures_util::StreamExt as _;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};
use tracing::Level;
use tracing::subscriber::set_default;
use tracing_subscriber::fmt::fmt;

use crate::sse_error_frames::sse_error_payload;

use super::super::errors::ExceptionView;
use super::super::generator::{PlainSteps, assistant_stream};
use super::super::hooks::{HttpExceptionView, RunStreamFailure};
use super::support::{
    FailureMode, FakeDispatch, FakeHooks, FakeSteps, StreamingMode, body_json, delayed_events,
    events, failing, frame_json, frames, gated_events, guarded_after, guarded_pending, json,
    keepalive_server, named, next_frame, ok_events, panicking_events, post, preopened, read_frames,
    run_reply, run_state, send, server_with,
};

const STREAM_URI: &str = "/v1/threads/thread_a/runs";
const STREAM_BODY: &str = r#"{"assistant_id":"asst_a","stream":true}"#;
const EVENT_NAMES: [&str; 4] = [
    "thread.run.created",
    "thread.message.delta",
    "thread.run.requires_action",
    "thread.run.failed",
];

fn frame_events() -> Vec<RunEvent> {
    vec![
        named(
            EVENT_NAMES[0],
            json!({
                "id": "run_1",
                "object": "thread.run",
                "status": "created",
                "cancelled_at": null,
                "completed_at": null,
                "last_error": null,
                "tools": [],
                "parallel_tool_calls": false,
                "temperature": 0,
                "instructions": ""
            }),
        ),
        named(
            EVENT_NAMES[1],
            json!({"id": "run_1", "delta": {"content": [{"index": 0, "type": "text", "text": {"value": "Hi", "annotations": []}}]}}),
        ),
        named(
            EVENT_NAMES[2],
            json!({"id": "run_1", "status": "requires_action", "required_action": {"type": "submit_tool_outputs", "submit_tool_outputs": {"tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]}}}),
        ),
        named(
            EVENT_NAMES[3],
            json!({"id": "run_1", "status": "failed", "last_error": {"code": "server_error", "message": "boom"}}),
        ),
    ]
}

fn created_event() -> RunEvent {
    named("thread.run.created", json!({"id": "run_1"}))
}

async fn run_stream_with(dispatch: FakeDispatch, hooks: Arc<FakeHooks>) -> Response {
    let run = run_state(Some(Arc::new(dispatch)), hooks, Arc::new(PlainSteps));
    send(server_with(""), run, post(STREAM_URI, STREAM_BODY)).await
}

#[tokio::test]
async fn assistant_run_event_frames() {
    let entry = preopened(ok_events(frame_events()));
    let response =
        run_stream_with(FakeDispatch::streaming(entry), Arc::new(FakeHooks::new())).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(
        headers.get(CONTENT_TYPE),
        Some(&HeaderValue::from_static(
            "text/event-stream; charset=utf-8"
        ))
    );
    assert_eq!(
        headers.get(CACHE_CONTROL),
        Some(&HeaderValue::from_static("no-cache"))
    );
    assert_eq!(
        headers.get("x-accel-buffering"),
        Some(&HeaderValue::from_static("no"))
    );
    let frames = read_frames(response).await;
    assert_eq!(frames.len(), 5);
    assert_data_frames(&frames);
    assert_pruned_created(&frame_json(&frames[0]));
    assert_eq!(
        frame_json(&frames[2])["data"]["required_action"]["submit_tool_outputs"]["tool_calls"][0]["id"],
        json!("call_1")
    );
    assert_eq!(
        frame_json(&frames[3])["data"]["last_error"]["message"],
        json!("boom")
    );
    assert_eq!(frames[4], "data: [DONE]\n\n");
}

fn assert_data_frames(frames: &[String]) {
    for (index, frame) in frames.iter().take(4).enumerate() {
        assert!(frame.starts_with("data: "), "{frame}");
        assert!(frame.ends_with("\n\n"), "{frame}");
        assert!(
            !frame.lines().any(|line| line.starts_with("event:")),
            "{frame}"
        );
        assert_eq!(
            frame_json(frame)["event"],
            JsonValue::String(EVENT_NAMES[index].to_owned())
        );
    }
}

fn assert_pruned_created(created: &JsonValue) {
    assert!(created["data"].get("cancelled_at").is_none());
    assert!(created["data"].get("last_error").is_none());
    assert_eq!(created["data"]["tools"], json!([]));
    assert_eq!(created["data"]["parallel_tool_calls"], json!(false));
    assert_eq!(created["data"]["temperature"], json!(0));
    assert_eq!(created["data"]["instructions"], json!(""));
}

#[tokio::test]
async fn assistant_stream_hook_lifetime() {
    hook_called_once_after_entry().await;
    hook_replaces_the_iterator().await;
    disconnect_before_the_first_event();
    disconnect_after_an_event().await;
    disconnect_while_waiting_for_a_keepalive().await;
    polling_schedules_success_status().await;
}

async fn hook_called_once_after_entry() {
    let hooks = Arc::new(FakeHooks::new());
    let entry = preopened(ok_events(frame_events().into_iter().take(3).collect()));
    let response = run_stream_with(FakeDispatch::streaming(entry), Arc::clone(&hooks)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let frames = read_frames(response).await;
    assert_eq!(frames.len(), 4);
    assert_eq!(hooks.streaming_calls(), 1);
    let data = hooks.streaming_data();
    assert_eq!(data.len(), 1);
    assert!(
        matches!(data[0].get("assistant_id"), Some(JsonValue::String(value)) if value == "asst_a")
    );
    assert!(hooks.success_calls().is_empty());
}

async fn hook_replaces_the_iterator() {
    let replacement = ok_events(vec![named(
        "thread.run.completed",
        json!({"id": "replaced_1"}),
    )]);
    let hooks = Arc::new(FakeHooks::with_streaming(StreamingMode::Replace(
        replacement,
    )));
    let entry = preopened(panicking_events(
        "the entered iterator was polled before the hook",
    ));
    let response = run_stream_with(FakeDispatch::streaming(entry), Arc::clone(&hooks)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let frames = read_frames(response).await;
    assert_eq!(frames.len(), 2);
    assert_eq!(
        frame_json(&frames[0])["event"],
        json!("thread.run.completed")
    );
    assert_eq!(frame_json(&frames[0])["data"]["id"], json!("replaced_1"));
    assert_eq!(frames[1], "data: [DONE]\n\n");
    assert_eq!(hooks.streaming_calls(), 1);
}

fn disconnect_before_the_first_event() {
    let flag = Arc::new(AtomicBool::new(false));
    let generator = assistant_stream(
        preopened(guarded_pending(&flag)),
        None,
        Arc::new(FakeHooks::new()),
        Arc::new(PlainSteps),
        JsonMap::new(),
    );
    drop(generator);
    assert!(flag.load(Ordering::SeqCst));
}

async fn disconnect_after_an_event() {
    let flag = Arc::new(AtomicBool::new(false));
    let mut generator = assistant_stream(
        preopened(guarded_after(created_event(), &flag)),
        None,
        Arc::new(FakeHooks::new()),
        Arc::new(PlainSteps),
        JsonMap::new(),
    );
    assert!(generator.next().await.is_some());
    drop(generator);
    assert!(flag.load(Ordering::SeqCst));
}

async fn disconnect_while_waiting_for_a_keepalive() {
    let flag = Arc::new(AtomicBool::new(false));
    let entry = preopened(guarded_pending(&flag));
    let run = run_state(
        Some(Arc::new(FakeDispatch::streaming(entry))),
        Arc::new(FakeHooks::new()),
        Arc::new(PlainSteps),
    );
    let response = send(keepalive_server("0.02"), run, post(STREAM_URI, STREAM_BODY)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut reader = frames(response);
    assert_eq!(
        next_frame(&mut reader).await.expect("the ping"),
        ": ping\n\n"
    );
    drop(reader);
    timeout(Duration::from_secs(2), wait_for(&flag))
        .await
        .expect("the pending iterator is dropped on disconnect");
}

async fn wait_for(flag: &Arc<AtomicBool>) {
    while !flag.load(Ordering::SeqCst) {
        sleep(Duration::from_millis(5)).await;
    }
}

async fn polling_schedules_success_status() {
    for (body, expected) in [
        (r#"{"assistant_id":"asst_a"}"#, ""),
        (
            r#"{"assistant_id":"asst_a","litellm_call_id":"call_9"}"#,
            "call_9",
        ),
    ] {
        let hooks = Arc::new(FakeHooks::new());
        let run = run_state(
            Some(Arc::new(FakeDispatch::polled(run_reply(
                "run_a",
                "completed",
            )))),
            Arc::clone(&hooks),
            Arc::new(PlainSteps),
        );
        let response = send(server_with(""), run, post(STREAM_URI, body)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(hooks.success_calls(), vec![String::from(expected)]);
        assert_eq!(hooks.streaming_calls(), 0);
        assert!(hooks.failure_calls().is_empty());
    }
}

#[tokio::test]
async fn assistant_generator_failures() {
    plain_failure_after_one_event().await;
    failure_before_the_first_event().await;
    coded_exception_ignores_its_code_attribute().await;
    rate_limit_before_the_first_event().await;
    manager_entry_failure().await;
    serialization_failure().await;
    suspended_yield_failure().await;
    hook_failure().await;
}

async fn plain_failure_after_one_event() {
    let source = events(vec![
        Ok(created_event()),
        Err(RunStreamFailure::Plain(String::from("stream broke"))),
    ]);
    let hooks = Arc::new(FakeHooks::new());
    let entry = preopened(source);
    let response = run_stream_with(FakeDispatch::streaming(entry), Arc::clone(&hooks)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let frames = read_frames(response).await;
    assert_eq!(frames.len(), 2);
    assert_eq!(
        frame_json(&frames[1]),
        json!({"error": {"message": "stream broke", "type": "None", "param": "None", "code": "500"}})
    );
    assert!(!frames.iter().any(|frame| frame.contains("[DONE]")));
    assert_eq!(hooks.failure_calls().len(), 1);
    assert_eq!(hooks.failure_calls()[0].view.message, "stream broke");
}

async fn failure_before_the_first_event() {
    let source = events(vec![Err(RunStreamFailure::Plain(String::from(
        "stream broke",
    )))]);
    let hooks = Arc::new(FakeHooks::new());
    let entry = preopened(source);
    let response = run_stream_with(FakeDispatch::streaming(entry), Arc::clone(&hooks)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response.headers().get(CONTENT_TYPE),
        Some(&HeaderValue::from_static("application/json"))
    );
    assert_eq!(
        body_json(response).await,
        json!({"error": {"message": "stream broke", "type": "None", "param": "None", "code": "500"}})
    );
    assert_eq!(hooks.failure_calls().len(), 1);
}

fn slow_down() -> ExceptionView {
    ExceptionView {
        message: String::from("slow down"),
        error_type: WireField::Text(String::from("rate_limit_error")),
        param: WireField::Null,
        code: WireField::Text(String::from("rate_limit_exceeded")),
        status: Some(429),
        detail: None,
    }
}

async fn coded_exception_ignores_its_code_attribute() {
    let source = events(vec![
        Ok(created_event()),
        Err(RunStreamFailure::Exception(slow_down())),
    ]);
    let entry = preopened(source);
    let response =
        run_stream_with(FakeDispatch::streaming(entry), Arc::new(FakeHooks::new())).await;
    assert_eq!(response.status(), StatusCode::OK);
    let frames = read_frames(response).await;
    assert_eq!(
        frame_json(&frames[1]),
        json!({"error": {"message": "slow down", "type": "rate_limit_error", "param": null, "code": "429"}})
    );
}

async fn rate_limit_before_the_first_event() {
    let source = events(vec![Err(RunStreamFailure::Exception(slow_down()))]);
    let entry = preopened(source);
    let response =
        run_stream_with(FakeDispatch::streaming(entry), Arc::new(FakeHooks::new())).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        body_json(response).await,
        json!({"error": {"message": "slow down", "type": "rate_limit_error", "param": null, "code": "429"}})
    );
}

// async with response: the manager's request runs inside the generator, so its failure is framed, not raised
async fn manager_entry_failure() {
    let hooks = Arc::new(FakeHooks::new());
    let entry = failing(RunStreamFailure::Plain(String::from("manager broke")));
    let run = run_state(
        Some(Arc::new(FakeDispatch::streaming(entry))),
        Arc::clone(&hooks),
        Arc::new(PlainSteps),
    );
    let response = send(server_with(""), run, post(STREAM_URI, STREAM_BODY)).await;
    assert_start_failure(response, "manager broke", &hooks).await;
}

async fn assert_start_failure(response: Response, message: &str, hooks: &Arc<FakeHooks>) {
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let envelope = body_json(response).await;
    assert_eq!(
        envelope["error"]["message"],
        JsonValue::String(message.to_owned())
    );
    assert_eq!(envelope["error"]["type"], json!("None"));
    assert_eq!(envelope["error"]["param"], json!("None"));
    assert_eq!(envelope["error"]["code"], json!("500"));
    assert_eq!(hooks.failure_calls().len(), 1);
}

async fn serialization_failure() {
    let hooks = Arc::new(FakeHooks::new());
    let steps = Arc::new(FakeSteps::failing_serialize_at(2));
    let source = ok_events(vec![created_event(), created_event()]);
    let entry = preopened(source);
    let run = run_state(
        Some(Arc::new(FakeDispatch::streaming(entry))),
        Arc::clone(&hooks),
        steps,
    );
    let response = send(server_with(""), run, post(STREAM_URI, STREAM_BODY)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let frames = read_frames(response).await;
    assert_eq!(frames.len(), 2);
    assert_eq!(
        frame_json(&frames[1])["error"]["message"],
        json!("cannot serialize the event")
    );
    assert!(!frames.iter().any(|frame| frame.contains("[DONE]")));
    assert_eq!(hooks.failure_calls().len(), 1);
}

async fn suspended_yield_failure() {
    let steps = Arc::new(FakeSteps::failing_write_at(1));
    let source = ok_events(vec![
        created_event(),
        named("thread.run.completed", json!({"id": "run_1"})),
    ]);
    let entry = preopened(source);
    let run = run_state(
        Some(Arc::new(FakeDispatch::streaming(entry))),
        Arc::new(FakeHooks::new()),
        steps,
    );
    let response = send(server_with(""), run, post(STREAM_URI, STREAM_BODY)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let frames = read_frames(response).await;
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0], "data: the client went away\n\n");
    assert_eq!(
        frame_json(&frames[1])["event"],
        json!("thread.run.completed")
    );
    assert_eq!(frames[2], "data: [DONE]\n\n");
}

async fn hook_failure() {
    let hooks = Arc::new(FakeHooks::with_streaming(StreamingMode::Broken(
        String::from("hook broke"),
    )));
    let entry = preopened(ok_events(vec![created_event()]));
    let response = run_stream_with(FakeDispatch::streaming(entry), Arc::clone(&hooks)).await;
    assert_start_failure(response, "hook broke", &hooks).await;
}

#[tokio::test]
async fn assistant_stream_http_exception() {
    http_exception_frames().await;
    http_exception_logs_without_wire_tracebacks().await;
}

async fn http_exception_frames() {
    let blocked = HttpExceptionView {
        status: 403,
        message: String::from("blocked"),
    };
    let hooks = Arc::new(FakeHooks::with_streaming(StreamingMode::Http(
        blocked.clone(),
    )));
    let entry = preopened(ok_events(vec![created_event()]));
    let response = run_stream_with(FakeDispatch::streaming(entry), Arc::clone(&hooks)).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        response.headers().get(CONTENT_TYPE),
        Some(&HeaderValue::from_static(
            "text/event-stream; charset=utf-8"
        ))
    );
    let frames = read_frames(response).await;
    assert_eq!(frames.len(), 2);
    assert_eq!(
        frame_json(&frames[0])["error"],
        json!({"message": "blocked", "type": "permission_error", "param": null, "code": "403"})
    );
    assert_eq!(frames[1], "data: [DONE]\n\n");
    assert_eq!(hooks.failure_calls().len(), 1);
    late_http_failure_is_not_framed(blocked).await;
}

async fn late_http_failure_is_not_framed(blocked: HttpExceptionView) {
    let source = events(vec![
        Ok(created_event()),
        Err(RunStreamFailure::Http(blocked)),
    ]);
    let late_hooks = Arc::new(FakeHooks::new());
    let late_entry = preopened(source);
    let late_response =
        run_stream_with(FakeDispatch::streaming(late_entry), Arc::clone(&late_hooks)).await;
    assert_eq!(late_response.status(), StatusCode::OK);
    let late_frames = read_frames(late_response).await;
    assert_eq!(late_frames.len(), 1);
    assert_eq!(
        frame_json(&late_frames[0])["event"],
        json!("thread.run.created")
    );
    assert!(!late_frames.iter().any(|frame| frame.contains("[DONE]")));
    assert_eq!(late_hooks.failure_calls().len(), 1);
}

async fn http_exception_logs_without_wire_tracebacks() {
    let log = Captured::default();
    let writer = log.clone();
    let subscriber = fmt()
        .with_writer(move || writer.clone())
        .with_max_level(Level::TRACE)
        .with_ansi(false)
        .finish();
    let _installed = set_default(subscriber);
    let source = events(vec![Err(RunStreamFailure::Plain(String::from(
        "stream broke",
    )))]);
    let entry = preopened(source);
    let response =
        run_stream_with(FakeDispatch::streaming(entry), Arc::new(FakeHooks::new())).await;
    let body = body_json(response).await.to_string();
    let logs = log.contents();
    assert!(logs.contains("inside generator"), "{logs}");
    assert!(logs.contains("stream broke"), "{logs}");
    assert!(!body.contains("Traceback"), "{body}");
    assert!(!body.contains("inside generator"), "{body}");
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(bytes.to_vec()).expect("utf-8 log lines")
    }
}

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn assistant_run_keepalive() {
    keepalive_ping_precedes_the_first_event().await;
    no_interval_means_no_ping().await;
    client_keepalive_cannot_enable_pings().await;
    late_failure_is_sanitized_under_200().await;
    late_failure_hook_replaces_the_frame().await;
    late_failure_carries_the_exception_attributes();
}

// The audit's SseFailure keeps the raw exception's code, type and param for B7324's payload.
fn late_failure_carries_the_exception_attributes() {
    let view = ExceptionView {
        message: String::from("conflict"),
        error_type: WireField::Text(String::from("my_error")),
        param: WireField::Text(String::from("thread_id")),
        code: WireField::Text(String::from("429")),
        status: None,
        detail: None,
    };
    let (status, payload) = sse_error_payload(&view.to_late_failure());
    assert_eq!(status, 429);
    assert_eq!(payload["code"], json!("429"));
    assert_eq!(payload["type"], json!("my_error"));
    assert_eq!(payload["param"], json!("thread_id"));
}

async fn keepalive_ping_precedes_the_first_event() {
    let gate = Arc::new(Notify::new());
    let entry = preopened(gated_events(created_event(), &gate));
    let run = run_state(
        Some(Arc::new(FakeDispatch::streaming(entry))),
        Arc::new(FakeHooks::new()),
        Arc::new(PlainSteps),
    );
    let response = send(keepalive_server("0.02"), run, post(STREAM_URI, STREAM_BODY)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(CACHE_CONTROL),
        Some(&HeaderValue::from_static("no-cache"))
    );
    assert_eq!(
        response.headers().get("x-accel-buffering"),
        Some(&HeaderValue::from_static("no"))
    );
    let mut reader = frames(response);
    assert_eq!(next_frame(&mut reader).await.as_deref(), Some(": ping\n\n"));
    gate.notify_one();
    let event = next_frame(&mut reader).await.expect("the first event");
    assert_eq!(frame_json(&event)["event"], json!("thread.run.created"));
    assert_eq!(
        next_frame(&mut reader).await.as_deref(),
        Some("data: [DONE]\n\n")
    );
    assert_eq!(next_frame(&mut reader).await, None);
}

async fn no_interval_means_no_ping() {
    let entry = preopened(delayed_events(created_event(), Duration::from_millis(50)));
    let run = run_state(
        Some(Arc::new(FakeDispatch::streaming(entry))),
        Arc::new(FakeHooks::new()),
        Arc::new(PlainSteps),
    );
    let response = send(server_with(""), run, post(STREAM_URI, STREAM_BODY)).await;
    let frames = read_frames(response).await;
    assert_eq!(frames.len(), 2);
    assert_eq!(frame_json(&frames[0])["event"], json!("thread.run.created"));
}

async fn client_keepalive_cannot_enable_pings() {
    let body = r#"{"assistant_id":"asst_a","stream":true,"keepalive_seconds":1}"#;
    let entry = preopened(delayed_events(created_event(), Duration::from_millis(50)));
    let run = run_state(
        Some(Arc::new(FakeDispatch::streaming(entry))),
        Arc::new(FakeHooks::new()),
        Arc::new(PlainSteps),
    );
    let response = send(server_with(""), run, post(STREAM_URI, body)).await;
    let frames = read_frames(response).await;
    assert_eq!(frames.len(), 2);
    assert_eq!(frame_json(&frames[0])["event"], json!("thread.run.created"));
}

async fn late_failure_is_sanitized_under_200() {
    let gate = Arc::new(Notify::new());
    let dispatch = FakeDispatch::failing_on_signal("dispatch broke", &gate);
    let hooks = Arc::new(FakeHooks::new());
    let run = run_state(
        Some(Arc::new(dispatch)),
        Arc::clone(&hooks),
        Arc::new(PlainSteps),
    );
    let response = send(keepalive_server("0.02"), run, post(STREAM_URI, STREAM_BODY)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut reader = frames(response);
    assert_eq!(next_frame(&mut reader).await.as_deref(), Some(": ping\n\n"));
    gate.notify_one();
    let error = next_frame(&mut reader).await.expect("the failure frame");
    assert_eq!(
        frame_json(&error)["error"],
        json!({"message": "dispatch broke", "type": "internal_server_error", "param": null, "code": "500"})
    );
    assert_eq!(
        next_frame(&mut reader).await.as_deref(),
        Some("data: [DONE]\n\n")
    );
    assert_eq!(next_frame(&mut reader).await, None);
    assert_eq!(hooks.failure_calls().len(), 1);
}

async fn late_failure_hook_replaces_the_frame() {
    let replaced = HttpExceptionView {
        status: 403,
        message: String::from("replaced"),
    };
    for (mode, message) in [
        (FailureMode::Replace(replaced.clone()), "replaced"),
        (FailureMode::Http(replaced), "replaced"),
        (
            FailureMode::Broken(String::from("hook exploded")),
            "dispatch broke",
        ),
    ] {
        let gate = Arc::new(Notify::new());
        let dispatch = FakeDispatch::failing_on_signal("dispatch broke", &gate);
        let hooks = Arc::new(FakeHooks::with_failure(mode));
        let run = run_state(
            Some(Arc::new(dispatch)),
            Arc::clone(&hooks),
            Arc::new(PlainSteps),
        );
        let response = send(keepalive_server("0.02"), run, post(STREAM_URI, STREAM_BODY)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut reader = frames(response);
        assert_eq!(next_frame(&mut reader).await.as_deref(), Some(": ping\n\n"));
        gate.notify_one();
        let error = next_frame(&mut reader).await.expect("the failure frame");
        assert_eq!(
            frame_json(&error)["error"]["message"],
            JsonValue::String(message.to_owned())
        );
        assert_eq!(
            next_frame(&mut reader).await.as_deref(),
            Some("data: [DONE]\n\n")
        );
        assert_eq!(next_frame(&mut reader).await, None);
        assert_eq!(hooks.failure_calls().len(), 1);
    }
}
