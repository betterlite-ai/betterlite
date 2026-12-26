#![cfg(test)]

use std::future::pending;
use std::time::Duration;

use betterlite_db::database_failures::deadline::{DbLookupDeadlineExceeded, DbLookupError};
use betterlite_db::database_faults::{DbError, ErrorType};
use rstest::rstest;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::{PermissionError, ReadFault, TRANSIENT_MESSAGE, permission_fault};

const fn database_failure(error_type: ErrorType) -> DbLookupError {
    DbLookupError::Database(DbError {
        error_type,
        message: String::new(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    })
}

#[test]
fn permission_reads_distinguish_outages_from_refusals() {
    let lookup = |error_type| PermissionError::Lookup(database_failure(error_type));
    assert_eq!(
        permission_fault(&lookup(ErrorType::Connect)),
        ReadFault::DatabaseUnavailable {
            message: TRANSIENT_MESSAGE.to_owned(),
        }
    );
    assert_eq!(
        permission_fault(&lookup(ErrorType::RecordNotFound)),
        ReadFault::Refused
    );
}

fn deadline(cause: Option<DbLookupError>) -> DbLookupError {
    DbLookupError::Deadline(DbLookupDeadlineExceeded {
        lookup: String::from("object_permission"),
        deadline_seconds: 1.0,
        cause: cause.map(Box::new),
    })
}

#[rstest]
#[case::without_cause(None)]
#[case::missing_record(Some(database_failure(ErrorType::RecordNotFound)))]
fn permission_deadlines_report_transient_outages(#[case] cause: Option<DbLookupError>) {
    assert_eq!(
        permission_fault(&PermissionError::Lookup(deadline(cause))),
        ReadFault::DatabaseUnavailable {
            message: TRANSIENT_MESSAGE.to_owned(),
        }
    );
}

#[test]
fn permission_deadlines_preserve_permanent_database_faults() {
    let inner = deadline(Some(database_failure(ErrorType::Prisma)));
    let error = PermissionError::Lookup(deadline(Some(inner)));
    assert_eq!(
        permission_fault(&error),
        ReadFault::DatabaseUnavailable {
            message: String::from(
                "Service Unavailable, the authentication database reported a Prisma fault, which is not a transient outage and will not clear by retrying. The proxy deployment needs attention."
            ),
        }
    );
}

#[tokio::test]
async fn elapsed_permission_reads_are_outages_and_cancelled_tasks_are_refused() {
    let elapsed = timeout(Duration::ZERO, pending::<()>()).await.unwrap_err();
    let error = PermissionError::Lookup(DbLookupError::Elapsed(elapsed));
    assert_eq!(
        permission_fault(&error),
        ReadFault::DatabaseUnavailable {
            message: TRANSIENT_MESSAGE.to_owned(),
        }
    );
    let mut tasks = JoinSet::new();
    tasks.spawn(pending::<()>());
    tasks.abort_all();
    let cancelled = tasks.join_next().await.unwrap().unwrap_err();
    let failure = PermissionError::Lookup(DbLookupError::Task(cancelled));
    assert_eq!(permission_fault(&failure), ReadFault::Refused);
}
