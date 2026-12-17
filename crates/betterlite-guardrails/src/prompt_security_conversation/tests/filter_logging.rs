#![cfg(test)]

use super::messages::filter_roles;
use super::support::fixture;
use crate::generic_guardrail_contracts::GuardrailInputType::{Request, Response};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use tracing::{Level, subscriber};
use tracing_subscriber::fmt;

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_poisoned| io::Error::other("log lock poisoned"))?
            .write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn logs_roles_and_totals() {
    let sink = Sink::default();
    let writer = sink.clone();
    let logger = fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(Level::DEBUG)
        .finish();
    subscriber::with_default(logger, || {
        let messages: Vec<_> = serde_json::from_str(
            r#"[{"role":"tool","content":"sensitive"},{"role":"function"},{"role":"user"}]"#,
        )
        .unwrap();
        assert_eq!(filter_roles(messages.clone(), false).len(), 1);
        assert_eq!(filter_roles(messages, true).len(), 3);
    });
    let text = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("Filtered message with role 'function'"));
    assert!(text.contains("Filtered 2 messages (3 -> 1 messages)"));
    assert!(text.contains("Transformed message from role 'tool' to 'other'"));
    assert!(text.contains("Transformed 2 tool/function messages"));
    assert!(!text.contains("sensitive"));
}

#[tokio::test]
async fn protect_redacts_sensitive_data() {
    let sink = Sink::default();
    let writer = sink.clone();
    let logger = fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(Level::DEBUG)
        .finish();
    let mock =
        fixture(r#"{"result":{"response":{"action":"modify","modified_text":"private-output"}}}"#)
            .await;
    let capture = subscriber::set_default(logger);
    mock.scan(Request, r#"{"texts":["private-input"]}"#)
        .await
        .unwrap();
    mock.scan(Response, r#"{"texts":["private-input"]}"#)
        .await
        .unwrap();
    drop(capture);
    let text = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("REDACTED"));
    assert!(text.contains("messages_count=1"));
    assert!(text.contains("response_length=13"));
    assert!(text.contains("Prompt Security response"));
    assert!(!text.contains("sample-key"));
    assert!(!text.contains("private-input"));
    assert!(!text.contains("private-output"));
}
