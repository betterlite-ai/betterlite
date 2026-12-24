#![cfg(test)]

use std::sync::{Arc, Weak};

use betterlite_auth::admitted_user::{ReadFault, UserReads as _};
use rstest::rstest;

use super::ServerUserReads;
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
