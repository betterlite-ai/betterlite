use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{entries, recorded, sent_event};
use crate::api::realtime_websocket_route::close_after_internal_failure;

fn server_error(message: &str) -> Json {
    let event =
        format!(r#"{{"type":"error","error":{{"type":"server_error","message":"{message}"}}}}"#);
    serde_json::from_str(&event).unwrap()
}

// the redacted text is the event and the close reason; an empty one keeps an empty event and the fallback reason
#[rstest]
#[case::redacted("REDACTED failed", "REDACTED failed")]
#[case::empty("", "Internal server error")]
#[case::multibyte_cut(&"\u{e9}".repeat(64), &"\u{e9}".repeat(61))]
#[tokio::test]
async fn the_failure_is_sent_as_server_error_then_closed_1011(
    #[case] redacted: &str,
    #[case] reason: &str,
) {
    let (mut socket, _releases, journal) = recorded();
    close_after_internal_failure(&mut socket, redacted).await;
    let recorded_entries = entries(&journal);
    assert_eq!(sent_event(&recorded_entries[0]), server_error(redacted));
    assert_eq!(recorded_entries[1], format!("close 1011 {reason}"));
    assert_eq!(recorded_entries.len(), 2);
}

// a dead client neither skips the close nor turns a failed close into an error
#[tokio::test]
async fn failed_sends_and_closes_are_only_logged() {
    let (mut socket, _releases, journal) = recorded();
    socket.send_fails = true;
    socket.close_fails = true;
    close_after_internal_failure(&mut socket, "REDACTED failed").await;
    assert_eq!(
        entries(&journal),
        ["send failed", "close 1011 REDACTED failed"]
    );
}
