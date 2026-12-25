#![cfg(test)]

use super::super::error::CallError;
use super::super::retry::{Attempt, Mode, execute};
use super::super::tasks::{gather, timed};
use async_trait::async_trait;
use betterlite_mcp::client::cleanup::http_client::ResponseHead;
use betterlite_mcp::client::http_transport::error::McpHttpError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::client::tools::calling::error_tool_result;
use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use http::{HeaderMap, HeaderValue};
use rstest::rstest;
use std::collections::VecDeque;
use std::fs::read_to_string;
use std::future::pending;
use std::sync::Arc;
use tempfile::NamedTempFile;
use tokio::task::yield_now;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};
use tracing::subscriber::set_default;

struct FakeAttempt {
    replies: VecDeque<Result<ToolCallResult, SessionError<SdkError>>>,
    raises: Vec<bool>,
    refreshed: usize,
    fail_refresh: bool,
}

#[async_trait]
impl Attempt for FakeAttempt {
    async fn call(&mut self, raise: bool) -> Result<ToolCallResult, SessionError<SdkError>> {
        self.raises.push(raise);
        let reply = self.replies.pop_front().unwrap();
        if raise
            || matches!(
                &reply,
                Err(SessionError::Cancelled | SessionError::CleanupTimedOut)
            )
        {
            reply
        } else {
            Ok(reply.unwrap_or_else(|error| error_tool_result(&error)))
        }
    }
    async fn refresh(&mut self) -> Result<(), CallError> {
        self.refreshed += 1;
        if self.fail_refresh {
            Err(CallError::Forbidden("refresh failed"))
        } else {
            Ok(())
        }
    }
}

fn success() -> ToolCallResult {
    ToolCallResult::Complete(CallToolResult {
        content: Vec::new(),
        is_error: false,
        structured_content: None,
        meta: None,
    })
}

fn status(code: u16) -> SessionError<SdkError> {
    let mut headers = HeaderMap::new();
    headers.insert(
        "www-authenticate",
        HeaderValue::from_static("Bearer realm=upstream"),
    );
    SessionError::Runtime(Arc::new(SdkError::Http(Arc::new(McpHttpError::Status(
        Box::new(ResponseHead {
            status: code,
            headers,
            capture: None,
        }),
    )))))
}

#[rstest]
#[case::unauthorized(401)]
#[case::forbidden(403)]
#[tokio::test]
async fn obo_retries_auth_once_without_raising_second_failure(#[case] code: u16) {
    let mut attempt = FakeAttempt {
        replies: VecDeque::from([Err(status(code)), Err(status(401))]),
        raises: Vec::new(),
        refreshed: 0,
        fail_refresh: false,
    };
    let ToolCallResult::Complete(result) = execute(&mut attempt, Mode::Obo).await.unwrap() else {
        panic!("expected error result");
    };
    assert!(result.is_error);
    assert_eq!(attempt.raises, [true, false]);
    assert_eq!(attempt.refreshed, 1);
    assert!(attempt.replies.is_empty());
}

#[rstest]
#[case::success(Ok(success()))]
#[case::http(Err(status(500)))]
#[case::transport(Err(SessionError::Runtime(Arc::new(SdkError::SessionClosed))))]
#[tokio::test]
async fn obo_success_and_non_auth_failure_do_not_refresh(
    #[case] reply: Result<ToolCallResult, SessionError<SdkError>>,
) {
    let expected = reply.as_ref().cloned().unwrap_or_else(error_tool_result);
    let mut attempt = FakeAttempt {
        replies: VecDeque::from([reply]),
        raises: Vec::new(),
        refreshed: 0,
        fail_refresh: false,
    };
    assert_eq!(execute(&mut attempt, Mode::Obo).await.unwrap(), expected);
    assert_eq!(attempt.refreshed, 0);
    assert_eq!(attempt.raises, [true]);
}

#[tokio::test]
async fn refresh_failure_propagates() {
    let mut attempt = FakeAttempt {
        replies: VecDeque::from([Err(status(401))]),
        raises: Vec::new(),
        refreshed: 0,
        fail_refresh: true,
    };
    assert_eq!(
        execute(&mut attempt, Mode::Obo)
            .await
            .unwrap_err()
            .to_string(),
        "refresh failed"
    );
    assert_eq!(attempt.raises, [true]);
}

#[tokio::test]
async fn forwarded_401_preserves_challenge_and_label_only() {
    let mut attempt = FakeAttempt {
        replies: VecDeque::from([Err(status(401))]),
        raises: Vec::new(),
        refreshed: 0,
        fail_refresh: false,
    };
    let CallError::UpstreamAuth {
        status: code,
        www_authenticate,
        server,
    } = execute(&mut attempt, Mode::Forwarded("label"))
        .await
        .unwrap_err()
    else {
        panic!("missing challenge");
    };
    assert_eq!(code, 401);
    assert_eq!(www_authenticate.as_deref(), Some("Bearer realm=upstream"));
    assert_eq!(server, "label");
    assert_eq!(attempt.refreshed, 0);
    assert_eq!(attempt.raises, [true]);
}

#[rstest]
#[case::forbidden(403)]
#[case::server(500)]
#[tokio::test]
async fn forwarded_403_and_500_are_error_results(#[case] code: u16) {
    let mut attempt = FakeAttempt {
        replies: VecDeque::from([Err(status(code))]),
        raises: Vec::new(),
        refreshed: 0,
        fail_refresh: false,
    };
    assert_eq!(
        execute(&mut attempt, Mode::Forwarded("label"))
            .await
            .unwrap(),
        error_tool_result(&status(code))
    );
    assert_eq!(attempt.raises, [true]);
    assert_eq!(attempt.refreshed, 0);
    let mut ordinary = FakeAttempt {
        replies: VecDeque::from([Err(status(401))]),
        raises: Vec::new(),
        refreshed: 0,
        fail_refresh: false,
    };
    assert_eq!(
        execute(&mut ordinary, Mode::Ordinary).await.unwrap(),
        error_tool_result(&status(401))
    );
    assert_eq!(ordinary.raises, [false]);
}

#[tokio::test(start_paused = true)]
async fn timeout_is_504_and_cancels_the_during_hook() {
    let tracker = TaskTracker::new();
    let during = tracker.spawn(pending());
    let handle = during.abort_handle();
    let error = timed(
        2.5_f64,
        gather(Some(AbortOnDropHandle::new(during)), pending()),
    )
    .await
    .unwrap_err();
    let response = error.http_response().unwrap().unwrap();
    assert_eq!(response.status, 504);
    assert_eq!(
        serde_json::to_string(&response.detail).unwrap(),
        r#"{"error":"timeout","message":"MCP tool call timed out after 2.5s"}"#
    );
    yield_now().await;
    assert!(handle.is_finished());
    tracker.close();
    tracker.wait().await;
}

#[tokio::test(start_paused = true)]
async fn gather_returns_tool_result_with_or_without_hook_and_honors_errors() {
    let tracker = TaskTracker::new();
    assert_eq!(
        gather(None, async { Ok(success()) }).await.unwrap(),
        success()
    );
    let during = tracker.spawn(async { Ok(()) });
    assert_eq!(
        gather(Some(AbortOnDropHandle::new(during)), async {
            Ok(success())
        })
        .await
        .unwrap(),
        success()
    );
    assert!(matches!(
        timed(f64::INFINITY, pending()).await.unwrap_err(),
        CallError::InvalidTimeout(_)
    ));
    let error = timed(0.0_f64, pending()).await.unwrap_err();
    assert!(matches!(error, CallError::Timeout { .. }));
    assert_eq!(
        timed(1.0_f64, async { Ok(success()) }).await.unwrap(),
        success()
    );
}

#[tokio::test]
async fn during_rejection_propagates_and_tool_failure_aborts_hook() {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    let tracker = TaskTracker::new();
    let during = tracker.spawn(async {
        Err(ProxyHookError::Http {
            status: 403,
            detail: "blocked".to_owned(),
        })
    });
    let error = gather(Some(AbortOnDropHandle::new(during)), pending())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        CallError::Hook(ProxyHookError::Http { status: 403, .. })
    ));
    let waiting = tracker.spawn(pending());
    let handle = waiting.abort_handle();
    let failed = gather(Some(AbortOnDropHandle::new(waiting)), async {
        Err(CallError::Forbidden("denied"))
    })
    .await
    .unwrap_err();
    assert_eq!(failed.to_string(), "denied");
    drop(guard);
    let text = read_to_string(log.path()).unwrap();
    assert!(text.contains("Guardrail blocked MCP tool call during result check: blocked"));
    yield_now().await;
    assert!(handle.is_finished());
}

#[rstest]
#[case::ordinary(Mode::Ordinary)]
#[case::obo(Mode::Obo)]
#[case::forwarded(Mode::Forwarded("label"))]
#[tokio::test]
async fn cancellation_is_never_masked_or_retried(#[case] mode: Mode<'_>) {
    let mut attempt = FakeAttempt {
        replies: VecDeque::from([Err(SessionError::Cancelled)]),
        raises: Vec::new(),
        refreshed: 0,
        fail_refresh: false,
    };
    assert!(matches!(
        execute(&mut attempt, mode).await.unwrap_err(),
        CallError::Session(SessionError::Cancelled)
    ));
    assert_eq!(attempt.refreshed, 0);
}

#[rstest]
#[case::zero(0.0_f64)]
#[case::negative(-1.0_f64)]
#[tokio::test]
async fn nonpositive_timeout_never_polls_the_call(#[case] seconds: f64) {
    let error = timed(seconds, async {
        panic!("a nonpositive deadline must not start work")
    })
    .await
    .unwrap_err();
    assert!(matches!(error, CallError::Timeout { .. }));
    assert_eq!(error.http_response().unwrap().unwrap().status, 504);
}
