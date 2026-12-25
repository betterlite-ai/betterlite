use betterlite_core::api::realtime_websocket_route::session_end::SessionLogged;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rstest::rstest;

use super::support::{Setup, harness, internal, object};
use crate::api::realtime_websocket_route::SessionEnd;

// any other failure is redacted, sent as server_error and closed 1011 with the same text, and nothing logged frees both resources
#[rstest]
#[case::secret("api_key=abcdefgh failed")]
#[case::unsupported("Unsupported model: claude-oracle")]
#[tokio::test]
async fn upstream_internal_failure_sends_the_redacted_text(#[case] message: &str) {
    let route = harness(Setup {
        denial: None,
        failure: None,
        end: SessionEnd {
            logged: SessionLogged::default(),
            failure: Some(internal(message)),
        },
    });
    route.handshake("/v1/realtime?model=realtime-a", &[]).await;
    let redacted = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
        .unwrap()
        .redact_string(message);
    assert!(!redacted.contains("abcdefgh"));
    let entries = route.entries();
    let event =
        format!(r#"{{"type":"error","error":{{"type":"server_error","message":"{redacted}"}}}}"#);
    assert_eq!(
        object(entries[5].strip_prefix("send ").unwrap()),
        object(&event)
    );
    assert_eq!(
        entries[6..],
        [
            format!("close 1011 {redacted}"),
            "release budget".to_owned(),
            "release parallel call-1".to_owned(),
        ]
    );
}
