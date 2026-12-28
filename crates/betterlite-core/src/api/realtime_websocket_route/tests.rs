#![cfg(test)]

use super::{Cleanup, Failure, Query, Templates};
use crate::api::realtime_contracts::error::WebSocketError;
use crate::api::realtime_contracts::transport::{ClientWebSocket, ScopedWebSocket, WebSocketScope};
use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use rstest::rstest;
use std::future::{pending, ready};
use std::sync::atomic::{AtomicBool, Ordering};

#[test]
fn realtime_query_projection_cache() {
    let cache = Templates::default();
    let project = |raw| cache.project(&Query::parse(raw));
    assert!(project("").is_empty());
    assert_eq!(
        project("model="),
        IndexMap::from([("model".to_owned(), String::new())])
    );
    assert_eq!(
        project("intent="),
        IndexMap::from([("intent".to_owned(), String::new())])
    );
    let expected = IndexMap::from([
        ("model".to_owned(), "b".to_owned()),
        ("intent".to_owned(), "transcription".to_owned()),
    ]);
    let raw = "intent=transcription&model=a&model=b&ignored=x&guardrails=g";
    let mut first = project(raw);
    assert_eq!(first, expected);
    first.clear();
    assert_eq!(project("model=b&intent=transcription"), expected);
    assert_eq!(cache.0.lock().unwrap().len(), 4);
    (0..996_u16).for_each(|id| {
        drop(cache.project(&Query::parse(&format!("model={id}"))));
    });
    let oldest = Query::parse("").pair;
    assert!(cache.0.lock().unwrap().contains(&oldest));
    drop(project("model=last"));
    assert!(!cache.0.lock().unwrap().contains(&oldest));
    assert!(project("").is_empty());
}

#[rstest]
#[case::absent("", None)]
#[case::empty("guardrails=", None)]
#[case::blank("guardrails=+,+,",Some(vec![]))]
#[case::list("guardrails=old&guardrails=+first,+,second%20",Some(vec!["first","second"]))]
fn guardrail_projection(#[case] raw: &str, #[case] expected: Option<Vec<&str>>) {
    let mut query = Query::parse(raw);
    assert_eq!(
        query.take_guardrails(),
        expected.map(|list| list.into_iter().map(str::to_owned).collect::<Vec<_>>())
    );
    assert_eq!(query.take_guardrails(), None);
}

#[derive(Default)]
struct Socket {
    scope: WebSocketScope,
    sent: Vec<String>,
    closed: Vec<(u16, String)>,
}

impl ScopedWebSocket for Socket {
    fn scope(&self) -> &WebSocketScope {
        &self.scope
    }
}

#[async_trait]
impl ClientWebSocket for Socket {
    async fn receive_text(&mut self) -> Result<String, WebSocketError> {
        pending().await
    }
    async fn send_text(&mut self, data: &str) -> Result<(), WebSocketError> {
        self.sent.push(data.to_owned());
        Err(WebSocketError {
            message: "send".to_owned(),
        })
    }
    async fn close(&mut self, code: u16, reason: Option<&str>) -> Result<(), WebSocketError> {
        self.closed.push((code, reason.unwrap().to_owned()));
        Err(WebSocketError {
            message: "close".to_owned(),
        })
    }
}

#[rstest]
#[case::secret("api_key=abcdefgh failed", "REDACTED failed", "REDACTED failed")]
#[case::empty("", "", "Internal server error")]
#[case::unicode(&"\u{e9}".repeat(64),&"\u{e9}".repeat(64),&"\u{e9}".repeat(61))]
#[tokio::test]
async fn upstream_internal_failure(
    #[case] original: &str,
    #[case] message: &str,
    #[case] reason: &str,
) {
    let mut socket = Socket::default();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    Failure::Internal(original, Some(&redactor))
        .notify(&mut socket)
        .await;
    assert_eq!(
        socket.sent,
        [format!(
            r#"{{"type":"error","error":{{"type":"server_error","message":"{message}"}}}}"#
        )]
    );
    assert_eq!(socket.closed, [(1011, reason.to_owned())]);
    let mut disabled = Socket::default();
    Failure::Internal(original, None)
        .notify(&mut disabled)
        .await;
    assert_eq!(
        disabled.sent,
        [format!(
            r#"{{"type":"error","error":{{"type":"server_error","message":"{original}"}}}}"#
        )]
    );
}

#[rstest]
#[case::success((true,false),(false,false))]
#[case::both((true,true),(false,false))]
#[case::failed((false,true),(true,false))]
#[case::unlogged((false,false),(true,true))]
#[tokio::test]
async fn logged_resources(#[case] flags: (bool, bool), #[case] expected: (bool, bool)) {
    let released = AtomicBool::new(false);
    let slot = AtomicBool::new(false);
    let cleanup = Cleanup::logged(Some(Json::Bool(flags.0)), Some(Json::Bool(flags.1)));
    cleanup
        .run(
            async {
                released.store(true, Ordering::SeqCst);
                Ok::<(), ()>(())
            },
            async {
                assert!(released.load(Ordering::SeqCst));
                slot.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .unwrap();
    assert_eq!(
        (released.load(Ordering::SeqCst), slot.load(Ordering::SeqCst)),
        expected
    );
}

#[tokio::test]
async fn release_barriers() {
    let cleanup = Cleanup::logged(None, None);
    let slot = AtomicBool::new(false);
    let parallel = || async {
        slot.store(true, Ordering::SeqCst);
        Ok::<(), &str>(())
    };
    assert!(cleanup.run(pending(), parallel()).now_or_never().is_none());
    assert!(!slot.load(Ordering::SeqCst));
    assert_eq!(
        cleanup.run(ready(Err("budget")), parallel()).await,
        Err("budget")
    );
    assert!(!slot.load(Ordering::SeqCst));
    assert!(
        cleanup
            .run(ready(Ok::<(), ()>(())), pending())
            .now_or_never()
            .is_none()
    );
    Cleanup::Cancelled.run(pending(), parallel()).await.unwrap();
    assert!(slot.load(Ordering::SeqCst));
}

#[tokio::test]
async fn precall_send_failure_still_closes() {
    let mut socket = Socket::default();
    Failure::Guardrail("blocked").notify(&mut socket).await;
    assert_eq!(
        socket.sent,
        [r#"{"type":"error","error":{"type":"guardrail_error","message":"blocked"}}"#]
    );
    assert_eq!(socket.closed, [(1011, "Pre-call error".to_owned())]);
}

#[rstest]
#[case::unauthorized(401, 1008)]
#[case::forbidden(403, 1008)]
#[case::limited(429, 1013)]
#[case::unavailable(503, 1011)]
#[tokio::test]
async fn refusal_cleanup(#[case] status: u16, #[case] code: u16) {
    let mut socket = Socket::default();
    let message = format!("Upstream realtime handshake rejected with HTTP {status}");
    Failure::Refused(status).notify(&mut socket).await;
    assert_eq!(
        socket.sent,
        [format!(
            r#"{{"type":"error","error":{{"type":"server_error","message":"{message}"}}}}"#
        )]
    );
    assert_eq!(socket.closed, [(code, message)]);
}
