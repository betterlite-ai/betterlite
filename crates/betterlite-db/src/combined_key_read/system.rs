use std::convert::Infallible;

use crate::database_failures::metrics::{
    DbMetricFuture, DbServiceEvent, DbServiceEventSink, DbServiceFailureEvent,
};

use super::ports::{Diagnostic, KeyReadDiagnostics};

mod tests;

// get_data logs the cached-plan warning above every other key-read line, so the only warn-level diagnostic is that one
pub struct TracingKeyDiagnostics;

impl KeyReadDiagnostics for TracingKeyDiagnostics {
    fn emit(&self, diagnostic: Diagnostic<'_>) {
        match diagnostic {
            Diagnostic::CachedPlan { message } => tracing::warn!("{message}"),
            Diagnostic::TokenHash => {
                tracing::debug!("PrismaClient: find_unique for a hashed token");
            }
            Diagnostic::AttemptFailure { message } => tracing::debug!("{message}"),
            Diagnostic::FailureTraceback { message } => tracing::debug!("{message}"),
            Diagnostic::Backoff { tries } => {
                tracing::debug!("retrying the database key read after {tries} attempt(s)");
            }
            Diagnostic::DeprecatedUsed => {
                tracing::debug!("Deprecated key used during grace period");
            }
            Diagnostic::DeprecatedLookupFailed { message } => tracing::debug!("{message}"),
        }
    }
}

// the db event sink a production read uses; LiteLLM hands the same events to ServiceLogging
pub struct TracingDbSink;

impl DbServiceEventSink for TracingDbSink {
    type Failure = Infallible;

    fn success(&self, event: DbServiceEvent) -> DbMetricFuture<'_, Infallible> {
        tracing::debug!(
            "database service {} {} finished in {}s",
            event.service.as_str(),
            event.call_type,
            event.duration_seconds
        );
        Box::pin(async { Ok(()) })
    }

    fn failure(&self, event: DbServiceFailureEvent) -> DbMetricFuture<'_, Infallible> {
        tracing::debug!(
            "database service {} {} failed after {}s: {}",
            event.event.service.as_str(),
            event.event.call_type,
            event.event.duration_seconds,
            event.error
        );
        Box::pin(async { Ok(()) })
    }
}
