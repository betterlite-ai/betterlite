#![cfg(test)]

use std::io::Error as IoError;
use std::sync::{Arc, Weak};

use betterlite_auth::admitted_user::{ReadFault, UserReads as _};
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_user_lookup::error::{UserLookupError, UserReadFailure};
use betterlite_db::database_availability::message::TRANSIENT_MESSAGE;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_faults::ErrorType;
use betterlite_server_mcp::mcp::live_admission::testing::fault;
use rstest::rstest;

use super::{ServerUserReads, permission_fault, user_fault};
use crate::routes::tests::{empty_config, state_for};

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
#[case::before_the_lookup(UserLookupError::PreLookup(Box::new(IoError::other("socket"))))]
#[case::missing_user(UserLookupError::UserMissing(UserReadFailure {
    user_id: "user-1".to_owned(),
    cause: Box::new(IoError::other("socket")),
}))]
fn a_user_read_outage_under_its_wrapper_is_a_503(#[case] error: UserLookupError) {
    assert_eq!(
        user_fault(&error),
        ReadFault::DatabaseUnavailable {
            message: TRANSIENT_MESSAGE.to_owned()
        }
    );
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
