use std::sync::Arc;

use betterlite_auth::auth_read::table::ReadContext;
use betterlite_db::database_failures::gate::SystemClock;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::database_faults::{DbError as DatabaseFault, ErrorType};
use betterlite_db::postgres_store::errors::DbError as SessionFault;
use tokio_util::task::TaskTracker;

// a bounded row read's deadline and stall tracker, built per call so no session is held between calls
#[must_use]
pub(super) fn read_context(deadline_seconds: f64, tasks: &TaskTracker) -> ReadContext<SystemClock> {
    ReadContext {
        default_deadline_seconds: deadline_seconds,
        tracker: Arc::new(super::build::tracker()),
        tasks: tasks.clone(),
    }
}

// a store session that never opened reaches the auth read tables as the prisma-shaped fault they carry
#[must_use]
pub(super) fn session_fault(error: &SessionFault) -> DatabaseFault {
    let error_type = if matches!(error, SessionFault::NoDbConnected) {
        ErrorType::NoDbConnection
    } else if is_native_transport_error(error) {
        ErrorType::Connect
    } else {
        ErrorType::Prisma
    };
    DatabaseFault {
        error_type,
        message: error.to_string(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    }
}
