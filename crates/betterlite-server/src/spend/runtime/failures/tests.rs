#![cfg(test)]

use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::collector::TracebackPolicy;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::spend_queues::entity::SpendAmount;
use betterlite_db::spend_writer::{
    SpendWriterFailure, SpendWriterFailureSink as _, SpendWriterOperation,
};
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::sync::watch;
use tracing::Level;
use tracing::subscriber::with_default;

use super::SpendErrorLog;

const UPDATE_DATABASE_LINE: &str = "Spend tracking - update_database failed. Spend log insertion or daily transaction enqueue may not have completed for this request. response_cost=0.25, token=hashed-key, user_id=u1, team_id=None, org_id=org-1, end_user_id=None";

#[derive(Debug, thiserror::Error)]
#[error("the spend queue refused the update")]
struct Refused;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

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

// The sink's output under an INFO subscriber, where the suppression policy decides alone.
fn logged(suppress: bool, failure: SpendWriterFailure<'_>) -> String {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(Level::INFO)
        .with_writer(move || writer.clone())
        .finish();
    let (_sender, tracebacks) = watch::channel(TracebackPolicy { suppress });
    let sink = SpendErrorLog { tracebacks };
    with_default(subscriber, || sink.report(failure));
    let bytes = captured.0.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

fn failed_step<'call>(
    operation: SpendWriterOperation,
    token: Option<&'call str>,
    error: &'call Refused,
) -> SpendWriterFailure<'call> {
    SpendWriterFailure {
        operation,
        response_cost: Some(SpendAmount(Decimal::new(25, 2))),
        token,
        user_id: Some("u1"),
        team_id: None,
        org_id: Some("org-1"),
        end_user_id: None,
        error,
    }
}

#[test]
fn spend_error_log_hashes_the_key() {
    let error = Refused;
    let logs = logged(
        false,
        failed_step(
            SpendWriterOperation::UpdateDatabase,
            Some("sk-secret"),
            &error,
        ),
    );
    let hashed = hash_token("sk-secret");
    assert!(logs.contains(&format!(
        "response_cost=0.25, token={hashed}, user_id=u1, team_id=None, org_id=org-1, end_user_id=None"
    )));
    assert!(!logs.contains("sk-secret"));
}

#[rstest]
#[case::update_database(SpendWriterOperation::UpdateDatabase, UPDATE_DATABASE_LINE)]
#[case::key_enqueue(
    SpendWriterOperation::KeyEnqueue,
    "Update Key DB Call failed to execute - the spend queue refused the update"
)]
#[case::user_enqueue(
    SpendWriterOperation::UserEnqueue,
    "Spend tracking - failed to enqueue user spend update. user_id=u1, end_user_id=None, response_cost=0.25 - the spend queue refused the update"
)]
fn spend_error_log_names_each_step(#[case] operation: SpendWriterOperation, #[case] line: &str) {
    let error = Refused;
    let logs = logged(false, failed_step(operation, Some("hashed-key"), &error));
    assert_eq!(logs.lines().count(), 1);
    assert!(logs.contains(line), "{logs}");
    assert!(logs.contains("ERROR"));
}

#[test]
fn spend_error_log_drops_the_traceback_when_suppressed() {
    let error = Refused;
    let operation = SpendWriterOperation::UpdateDatabase;
    let shown = logged(false, failed_step(operation, Some("hashed-key"), &error));
    assert!(shown.contains(UPDATE_DATABASE_LINE));
    assert!(shown.contains("traceback"));
    assert!(shown.contains("the spend queue refused the update"));
    let suppressed = logged(true, failed_step(operation, Some("hashed-key"), &error));
    assert!(suppressed.contains(UPDATE_DATABASE_LINE));
    assert!(!suppressed.contains("traceback"));
    assert!(!suppressed.contains("the spend queue refused the update"));
}
