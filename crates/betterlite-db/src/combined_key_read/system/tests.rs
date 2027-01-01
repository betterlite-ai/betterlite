#![cfg(test)]

use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Utc};
use rstest::rstest;
use secrecy::SecretString;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::{MakeWriter, fmt};

use crate::auth_reconnect::clock::SystemClock;
use crate::auth_reconnect::request::ReconnectRequest;
use crate::auth_reconnect::serving::{ServingEngine, ServingReconnect};
use crate::auth_reconnect::settings::ReconnectSettings;
use crate::auth_reconnect::stale::StaleReadEngine;
use crate::combined_key_read::ports::{Diagnostic, KeyReadDiagnostics as _, PlanReconnect as _};
use crate::database_failures::metrics::{
    DbService, DbServiceEvent, DbServiceEventSink as _, DbServiceFailureEvent,
};
use crate::database_faults::{DbError, ErrorType};
use crate::database_refresh::handle::PoolProvider as _;
use crate::database_refresh::native::NativePoolProvider;
use crate::database_replica::availability::Availability;

use super::{TracingDbSink, TracingKeyDiagnostics};

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn text(&self) -> String {
        String::from_utf8(
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
        .expect("the captured log is UTF-8")
    }
}

impl io::Write for LogBuffer {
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

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(Level::DEBUG)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

#[rstest]
#[case::cached_plan_at_warn(
    Diagnostic::CachedPlan { message: "cached plan must not change result type" },
    Level::WARN
)]
#[case::token_hash_at_debug(Diagnostic::TokenHash, Level::DEBUG)]
#[case::attempt_failure_at_debug(
    Diagnostic::AttemptFailure { message: "attempt failed" },
    Level::DEBUG
)]
#[case::failure_traceback_at_debug(
    Diagnostic::FailureTraceback { message: "traceback" },
    Level::DEBUG
)]
#[case::backoff_at_debug(Diagnostic::Backoff { tries: 1 }, Level::DEBUG)]
#[case::deprecated_used_at_debug(Diagnostic::DeprecatedUsed, Level::DEBUG)]
#[case::deprecated_lookup_failed_at_debug(
    Diagnostic::DeprecatedLookupFailed { message: "lookup failed" },
    Level::DEBUG
)]
fn diagnostics_follow_get_data_levels(
    #[case] diagnostic: Diagnostic<'static>,
    #[case] expected: Level,
) {
    let (buffer, _guard) = capture_logs();
    TracingKeyDiagnostics.emit(diagnostic);
    let text = buffer.text();
    assert_eq!(
        text.split_whitespace().next(),
        Some(expected.as_str()),
        "{text}"
    );
}

#[tokio::test]
async fn db_events_are_traced() {
    let (buffer, _guard) = capture_logs();
    TracingDbSink
        .success(db_event("get_data", 0.25))
        .await
        .expect("an infallible success sink");
    TracingDbSink
        .failure(failed_event("get_data", 1.5, "the database read failed"))
        .await
        .expect("an infallible failure sink");
    let text = buffer.text();
    let success = text
        .lines()
        .find(|line| line.contains("finished in 0.25s"))
        .expect("the success event is traced");
    assert!(success.starts_with("DEBUG"), "{text}");
    assert!(success.contains("postgres"), "{text}");
    assert!(success.contains("get_data"), "{text}");
    let failure = text
        .lines()
        .find(|line| line.contains("failed after 1.5s"))
        .expect("the failure event is traced");
    assert!(failure.starts_with("DEBUG"), "{text}");
    assert!(failure.contains("postgres"), "{text}");
    assert!(failure.contains("get_data"), "{text}");
    assert!(failure.contains("the database read failed"), "{text}");
}

#[tokio::test]
async fn plan_reconnect_reports_none() {
    let url = SecretString::from("postgresql://localhost/offline?sslmode=disable");
    let pool = Arc::new(NativePoolProvider.build(&url, None).unwrap());
    let engine = ServingEngine {
        pool: Arc::clone(&pool),
        availability: Arc::new(Availability::default()),
        reader: None,
    };
    let reconnect = ServingReconnect::new(
        engine,
        ReconnectSettings::default(),
        Arc::new(SystemClock),
        None,
    );
    let target = reconnect.read_target();
    assert_eq!(target.generation, 0);
    assert!(Arc::ptr_eq(target.handle.as_ref().unwrap(), &pool));
    assert!(!target.connected);
    let stale = StaleReadEngine::observe(&target);
    let request = ReconnectRequest {
        reason: "postgres_cached_plan_error",
        force: false,
        force_recreate: true,
        timeout: None,
        lock_timeout: None,
        database_url: None,
    };
    let attempted = reconnect
        .attempt(&request, stale.as_ref())
        .await
        .expect("a missing startup URL declines the repair");
    assert!(!attempted);
    assert!(reconnect.policy.has_failed_repair_for(&pool, 0));
}

fn db_event(call_type: &str, duration_seconds: f64) -> DbServiceEvent {
    let at = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).expect("a fixed timestamp");
    DbServiceEvent {
        service: DbService::Postgres,
        call_type: call_type.to_owned(),
        parent_otel_span: None,
        duration_seconds,
        start_time: at,
        end_time: at,
        event_metadata: None,
    }
}

fn failed_event(call_type: &str, duration_seconds: f64, message: &str) -> DbServiceFailureEvent {
    DbServiceFailureEvent {
        event: db_event(call_type, duration_seconds),
        error: DbError {
            error_type: ErrorType::Prisma,
            message: message.to_owned(),
            code: None,
            meta_code: None,
            traceback_modules: Vec::new(),
            cause: None,
        },
    }
}
