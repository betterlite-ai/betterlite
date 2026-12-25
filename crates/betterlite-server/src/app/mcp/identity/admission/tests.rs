#![cfg(test)]

use std::future::pending;
use std::io::Error as IoError;
use std::sync::{Arc, Weak};
use std::time::Duration;

use betterlite_auth::admitted_user::{ReadFault, UserReads as _};
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_read::table::AuthReadError;
use betterlite_auth::auth_user_lookup::error::{UserLookupError, UserReadFailure};
use betterlite_auth::auth_user_lookup::store::UserStoreError;
use betterlite_db::database_availability::message::TRANSIENT_MESSAGE;
use betterlite_db::database_failures::deadline::{DbLookupDeadlineExceeded, DbLookupError};
use betterlite_db::database_faults::ErrorType;
use betterlite_server_mcp::mcp::live_admission::live_store::outage_message;
use betterlite_server_mcp::mcp::live_admission::testing::fault;
use rstest::rstest;
use tokio::time::timeout;

use super::{ReadFailure, ServerUserReads, read_fault, read_outage};
use crate::routes::tests::{empty_config, state_for};

// the two reads map their failures as user_by_id and object_permission do
fn user_fault(error: &UserLookupError) -> ReadFault {
    read_fault(read_outage(ReadFailure::User(error)), error)
}

fn permission_fault(error: &PermissionError) -> ReadFault {
    read_fault(read_outage(ReadFailure::Permission(error)), error)
}

fn transient() -> ReadFault {
    ReadFault::DatabaseUnavailable {
        message: TRANSIENT_MESSAGE.to_owned(),
    }
}

fn deadline() -> DbLookupError {
    DbLookupError::Deadline(DbLookupDeadlineExceeded {
        lookup: "get_user_object".to_owned(),
        deadline_seconds: 5.0,
        cause: None,
    })
}

#[tokio::test]
async fn user_reads_report_no_database_without_a_pool() {
    let state = state_for(&empty_config());
    let reads = ServerUserReads {
        state: Arc::downgrade(&state),
        database: state.shared.db.is_some(),
    };
    assert!(!reads.has_database());
}

#[rstest]
#[case::no_database(true)]
#[case::server_gone(false)]
#[tokio::test]
async fn user_reads_without_their_lookups_fail_closed(#[case] live_server: bool) {
    let state = state_for(&empty_config());
    let reads = ServerUserReads {
        state: if live_server {
            Arc::downgrade(&state)
        } else {
            Weak::new()
        },
        database: true,
    };
    let user = reads.user_by_id("user-1", false).await.unwrap_err();
    assert!(matches!(user, ReadFault::Other(_)), "{user:?}");
    let permission = reads.object_permission("perm-1", true).await.unwrap_err();
    assert!(matches!(permission, ReadFault::Other(_)), "{permission:?}");
}

#[rstest]
#[case::unavailable(UserLookupError::Unavailable(Box::new(IoError::other("socket"))))]
// the shape get_user_object raises: the store's read around the lookup around the fault
#[case::unavailable_under_the_store(UserLookupError::Unavailable(Box::new(
    UserStoreError::Read(AuthReadError::Lookup(DbLookupError::Database(fault(
        ErrorType::Connect,
        None
    ))))
)))]
#[case::unavailable_deadline(UserLookupError::Unavailable(Box::new(deadline())))]
#[case::before_the_lookup(UserLookupError::PreLookup(Box::new(IoError::other("socket"))))]
#[case::missing_user(UserLookupError::UserMissing(UserReadFailure {
    user_id: "user-1".to_owned(),
    cause: Box::new(IoError::other("socket")),
}))]
fn a_user_read_outage_under_its_wrapper_is_a_503(#[case] error: UserLookupError) {
    assert_eq!(user_fault(&error), transient());
}

#[rstest]
#[case::no_database(UserLookupError::NoDatabase)]
#[case::ordinary_failure(UserLookupError::UserMissing(UserReadFailure {
    user_id: "user-1".to_owned(),
    cause: Box::new(fault(ErrorType::Other, None)),
}))]
fn any_other_user_read_failure_is_a_401(#[case] error: UserLookupError) {
    let expected = error.to_string();
    assert_eq!(user_fault(&error), ReadFault::Other(expected));
}

#[rstest]
#[case::outage(
    PermissionError::Lookup(DbLookupError::Database(fault(ErrorType::Connect, None))),
    true
)]
#[case::deadline(PermissionError::Lookup(deadline()), true)]
#[case::missing(PermissionError::MissingInDatabaseOnly, false)]
#[case::no_database(PermissionError::NoDatabase, false)]
fn a_permission_read_is_a_503_only_on_an_outage(
    #[case] error: PermissionError,
    #[case] outage: bool,
) {
    let mapped = permission_fault(&error);
    assert_eq!(
        matches!(mapped, ReadFault::DatabaseUnavailable { .. }),
        outage,
        "{mapped:?}"
    );
}

// tokio's Elapsed has no constructor, so the timer that raises it runs here
#[tokio::test]
async fn an_elapsed_lookup_is_a_503_on_both_reads() {
    let permission = timeout(Duration::ZERO, pending::<()>()).await.unwrap_err();
    let user = timeout(Duration::ZERO, pending::<()>()).await.unwrap_err();
    assert_eq!(
        permission_fault(&PermissionError::Lookup(DbLookupError::Elapsed(permission))),
        transient()
    );
    let error = UserLookupError::Unavailable(Box::new(DbLookupError::Elapsed(user)));
    assert_eq!(user_fault(&error), transient());
}

// a Prisma fault is permanent, so both reads keep its own 503 text instead of the transient fallback
#[test]
fn a_permanent_fault_keeps_its_text_on_both_reads() {
    let message = outage_message(&fault(ErrorType::Prisma, None)).unwrap();
    assert_ne!(message, TRANSIENT_MESSAGE);
    let expected = ReadFault::DatabaseUnavailable { message };
    let user = UserLookupError::Unavailable(Box::new(UserStoreError::Read(AuthReadError::Lookup(
        DbLookupError::Database(fault(ErrorType::Prisma, None)),
    ))));
    assert_eq!(user_fault(&user), expected);
    let permission =
        PermissionError::Lookup(DbLookupError::Database(fault(ErrorType::Prisma, None)));
    assert_eq!(permission_fault(&permission), expected);
}
