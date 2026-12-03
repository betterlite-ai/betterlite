use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_stream_logging::source::{
    AsyncByteSource, CloseCall, CloseResult, EmptySource, SourceFailure, StreamSource,
    SyncByteSource,
};
use betterlite_core::api::file_stream_logging::{FileContentStreamingResponse, FileStreamSetup};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use futures_util::future::{Either, select};
use indexmap::IndexMap;
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use super::super::ports::{ContentHooks, OpenedContent, StreamHidden, StreamedReply};
use super::super::pump::ContentPump;
use super::support::{self, Fixture};

fn failing_reply() -> OpenedContent {
    let response = FileContentStreamingResponse::new(
        FileStreamSetup {
            source: StreamSource::Sync(Box::new(EmptySource)),
            file_id: String::from("file-1"),
            model: None,
            custom_llm_provider: Some(String::from("openai")),
            logger: None,
        },
        Arc::new(support::FixedClock),
    );
    OpenedContent::Streamed(Box::new(StreamedReply {
        headers: IndexMap::new(),
        response,
        hidden: StreamHidden::default(),
    }))
}

// the streaming reply is a 200 body of the chunks: provider headers first, then the route's custom headers
#[tokio::test]
async fn streaming_content_response() {
    let fixture = support::basic();
    let (reply, closed) = support::streamed_reply(
        &["ab", "cd"],
        &[
            ("content-type", "text/plain"),
            ("content-disposition", "attachment"),
            ("x-litellm-version", "9.9.9"),
            ("x-custom-upstream", "kept"),
        ],
    );
    fixture
        .opener
        .replies(vec![Ok(OpenedContent::Streamed(Box::new(reply)))]);
    let response = support::send(&fixture, support::get("/v1/files/file-1/content")).await;
    let (status, headers, body) = support::read(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"abcd");
    assert_stream_headers(&headers);
    assert!(closed.load(Ordering::SeqCst));
    assert_open_call(&fixture);
    octet_stream_fallback().await;
    hidden_params_headers().await;
}

#[tokio::test]
async fn team_provider_key_reaches_streamed_open_as_trusted_credentials() {
    let fixture = support::fixture(
        support::Catalog::with(&[(
            "gpt-4o",
            r#"{"api_key":"team-secret","custom_llm_provider":"openai","api_base":"https://team.test"}"#,
        )]),
        support::Grants::default(),
        false,
        None,
        Vec::new(),
    );
    let (reply, _closed) = support::streamed_reply(&["abc"], &[]);
    fixture
        .opener
        .replies(vec![Ok(OpenedContent::Streamed(Box::new(reply)))]);
    let response = support::send(
        &fixture,
        support::request(
            "GET",
            "/v1/files/file-1/content",
            Some(r#"{"models":["gpt-4o"]}"#),
            &[],
            None,
        ),
    )
    .await;
    assert_eq!(support::read(response).await.0, StatusCode::OK);
    let call = support::locked(fixture.opener.calls())
        .first()
        .cloned()
        .unwrap();
    assert_eq!(call.trusted_key.as_deref(), Some("team-secret"));
    assert_eq!(call.data.get("api_key"), None);
}

fn assert_stream_headers(headers: &HeaderMap) {
    assert_eq!(
        support::header(headers, "content-type").as_deref(),
        Some("text/plain")
    );
    assert_eq!(
        support::header(headers, "content-disposition").as_deref(),
        Some("attachment")
    );
    assert_eq!(
        support::header(headers, "x-custom-upstream").as_deref(),
        Some("kept")
    );
    // the route's version header overrides the provider's
    assert_eq!(
        support::header(headers, "x-litellm-version").as_deref(),
        Some("1.105.1")
    );
}

fn assert_open_call(fixture: &Fixture) {
    let calls = support::locked(fixture.opener.calls()).clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].file_id, "file-1");
    assert_eq!(calls[0].provider, "openai");
    assert!(calls[0].stream);
    assert_eq!(calls[0].data.get("model"), Some(&Json::Null));
}

// a provider that sends no content type streams as octet-stream
async fn octet_stream_fallback() {
    let fixture = support::basic();
    let (reply, _closed) =
        support::streamed_reply(&["x"], &[("content-disposition", "attachment")]);
    fixture
        .opener
        .replies(vec![Ok(OpenedContent::Streamed(Box::new(reply)))]);
    let response = support::send(&fixture, support::get("/v1/files/file-1/content")).await;
    let (status, headers, body) = support::read(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"x");
    assert_eq!(
        support::header(&headers, "content-type").as_deref(),
        Some("application/octet-stream")
    );
}

// the hidden params become the custom identity headers, with the api base's query string stripped
async fn hidden_params_headers() {
    let fixture = support::basic();
    let (reply, _closed) = support::streamed_reply_with(
        &["y"],
        &[],
        StreamHidden {
            model_id: String::from("mid"),
            cache_key: String::from("ck"),
            api_base: String::from("https://up.test?key=secret"),
        },
    );
    fixture
        .opener
        .replies(vec![Ok(OpenedContent::Streamed(Box::new(reply)))]);
    let response = support::send(&fixture, support::get("/v1/files/file-1/content")).await;
    let (status, headers, _body) = support::read(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        support::header(&headers, "x-litellm-model-id").as_deref(),
        Some("mid")
    );
    assert_eq!(
        support::header(&headers, "x-litellm-cache-key").as_deref(),
        Some("ck")
    );
    assert_eq!(
        support::header(&headers, "x-litellm-model-api-base").as_deref(),
        Some("https://up.test")
    );
}

// stream_file_content_with_logging: status after EOF, failure hook on an exception, aclose either way
#[tokio::test]
async fn content_stream_completion() {
    let fixture = support::fixture(
        support::Catalog::default(),
        support::Grants::default(),
        false,
        None,
        vec![("litellm_call_id", JsonValue::String(String::from("call-1")))],
    );
    let (reply, closed) = support::streamed_reply(&["ab"], &[]);
    fixture
        .opener
        .replies(vec![Ok(OpenedContent::Streamed(Box::new(reply)))]);
    let response = support::send(&fixture, support::get("/v1/files/file-1/content")).await;
    // the status is enqueued only once the iterator ends, which has not happened yet
    assert!(fixture.hooks.events().is_empty());
    let (status, _, body) = support::read(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"ab");
    assert_eq!(fixture.hooks.events(), vec![String::from("success:call-1")]);
    assert!(closed.load(Ordering::SeqCst));
    absent_call_id().await;
    source_error_breaks_the_body().await;
    dropped_stream_closes().await;
}

// the pre-call always sets a call id, so only a pump built without one exercises the empty fallback
async fn absent_call_id() {
    let hooks = Arc::new(support::RecordingHooks::default());
    let (reply, _closed) = support::streamed_reply(&["z"], &[]);
    let pump = ContentPump::new(
        reply.response,
        Arc::<support::RecordingHooks>::clone(&hooks),
        JsonObject::new(),
        support::empty_key(),
        TaskTracker::new(),
    );
    let (_, _, body) = support::read(Response::new(pump.body())).await;
    assert_eq!(body, b"z");
    assert_eq!(hooks.events(), vec![String::from("success:")]);
}

// LiteLLM's cancellation bypasses the exception handler: close only, with no status and no failure callback
#[tokio::test]
async fn cancelled_stream_closes_without_logging() {
    let fixture = support::basic();
    let (reply, closed) = support::cancelled_reply();
    fixture
        .opener
        .replies(vec![Ok(OpenedContent::Streamed(Box::new(reply)))]);
    let response = support::send(&fixture, support::get("/v1/files/file-1/content")).await;
    let (status, _, body) = support::read(response).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert!(closed.load(Ordering::SeqCst));
    assert!(fixture.hooks.events().is_empty());
}

// the source a sync pump wraps: its close is the only observable cleanup
struct ClosingSyncSource {
    closed: Arc<AtomicBool>,
}

impl SyncByteSource for ClosingSyncSource {
    fn next_chunk(&mut self) -> Option<Result<Vec<u8>, SourceFailure>> {
        None
    }

    fn close(&mut self) -> Option<CloseResult> {
        self.closed.store(true, Ordering::SeqCst);
        Some(Ok(()))
    }
}

struct BlockingFailureHooks {
    entered: Arc<Notify>,
}

#[async_trait]
impl ContentHooks for BlockingFailureHooks {
    fn success_status(&self, _call_id: &str) {}

    async fn post_call_failure(&self, _data: &JsonObject, _auth: &UserAPIKeyAuth, _error: &str) {
        self.entered.notify_one();
        pending::<()>().await;
    }
}

// a client that disconnects inside the failure hook still closes the stream, because the response is handed only to the tracked close
#[tokio::test]
async fn a_pump_dropped_during_the_failure_hook_still_closes() {
    let closed = Arc::new(AtomicBool::new(false));
    let response = FileContentStreamingResponse::new(
        FileStreamSetup {
            source: StreamSource::Sync(Box::new(ClosingSyncSource {
                closed: Arc::clone(&closed),
            })),
            file_id: String::from("file-1"),
            model: None,
            custom_llm_provider: Some(String::from("openai")),
            logger: None,
        },
        Arc::new(support::FixedClock),
    );
    let entered = Arc::new(Notify::new());
    let tasks = TaskTracker::new();
    let pump = ContentPump::new(
        response,
        Arc::new(BlockingFailureHooks {
            entered: Arc::clone(&entered),
        }),
        JsonObject::new(),
        support::empty_key(),
        tasks.clone(),
    );
    let mut body = Box::pin(to_bytes(pump.body(), usize::MAX));
    let notified = Box::pin(entered.notified());
    let outcome = timeout(Duration::from_secs(1), select(notified, &mut body))
        .await
        .unwrap();
    assert!(
        matches!(outcome, Either::Left(_)),
        "the failure hook did not block"
    );
    drop(body);
    tasks.close();
    timeout(Duration::from_secs(1), tasks.wait()).await.unwrap();
    assert!(closed.load(Ordering::SeqCst));
}

// a source error reaches the failure hook and breaks the committed body, never a JSON envelope
async fn source_error_breaks_the_body() {
    let fixture = support::basic();
    fixture.opener.replies(vec![Ok(failing_reply())]);
    let response = support::send(&fixture, support::get("/v1/files/file-1/content")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let broken = to_bytes(response.into_body(), usize::MAX).await;
    broken.expect_err("a source error reached the client as a whole body");
    let events = fixture.hooks.events();
    assert_eq!(events.len(), 1);
    assert!(events[0].starts_with("failure:"));
    assert!(!events.iter().any(|event| event.starts_with("success:")));
}

// a client that drops the stream closes the upstream without inventing a status or a failure, and the tracker owns the close
async fn dropped_stream_closes() {
    let hooks = Arc::new(support::RecordingHooks::default());
    let (reply, closed) = support::streamed_reply(&["ab"], &[]);
    let tasks = TaskTracker::new();
    let pump = ContentPump::new(
        reply.response,
        Arc::<support::RecordingHooks>::clone(&hooks),
        JsonObject::new(),
        support::empty_key(),
        tasks.clone(),
    );
    drop(pump.body());
    tasks.close();
    timeout(Duration::from_secs(1), tasks.wait()).await.unwrap();
    assert!(closed.load(Ordering::SeqCst));
    assert!(hooks.events().is_empty());
}

// a source whose close waits until the test releases it, so the tracker's wait can prove which tracker owns it
struct HoldingCloseSource {
    released: Arc<Notify>,
    closed: Arc<AtomicBool>,
}

#[async_trait]
impl AsyncByteSource for HoldingCloseSource {
    async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, SourceFailure>> {
        None
    }

    async fn aclose(&mut self) -> Option<CloseResult> {
        self.released.notified().await;
        self.closed.store(true, Ordering::SeqCst);
        Some(Ok(()))
    }

    fn close(&mut self) -> CloseCall<'_> {
        CloseCall::Absent
    }
}

// the route hands the pump the tracker the server installs, so shutdown can await a dropped stream's close
#[tokio::test]
async fn the_route_pump_runs_on_the_servers_task_tracker() {
    let fixture = support::basic();
    let released = Arc::new(Notify::new());
    let closed = Arc::new(AtomicBool::new(false));
    let response = FileContentStreamingResponse::new(
        FileStreamSetup {
            source: StreamSource::Async(Box::new(HoldingCloseSource {
                released: Arc::clone(&released),
                closed: Arc::clone(&closed),
            })),
            file_id: String::from("file-1"),
            model: None,
            custom_llm_provider: Some(String::from("openai")),
            logger: None,
        },
        Arc::new(support::FixedClock),
    );
    fixture
        .opener
        .replies(vec![Ok(OpenedContent::Streamed(Box::new(StreamedReply {
            headers: IndexMap::new(),
            response,
            hidden: StreamHidden::default(),
        })))]);
    let tasks = TaskTracker::new();
    let mut request = support::get("/v1/files/file-1/content");
    request.extensions_mut().insert(tasks.clone());
    let served = support::send(&fixture, request).await;
    drop(served);
    tasks.close();
    // the blocked close keeps wait pending only when the pump spawned it on this tracker
    let blocked = timeout(Duration::from_millis(100), tasks.wait()).await;
    blocked.expect_err("the pump's close did not wait on the request's tracker");
    released.notify_one();
    timeout(Duration::from_secs(1), tasks.wait()).await.unwrap();
    assert!(closed.load(Ordering::SeqCst));
}
