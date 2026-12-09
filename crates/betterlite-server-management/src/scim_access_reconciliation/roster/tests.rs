#![cfg(test)]

mod database;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use super::{handle_group_membership_changes, handle_team_membership_changes};
use crate::scim_access_reconciliation::membership::error::RosterWriteError;
use crate::scim_access_reconciliation::membership::ports::TeamMembershipWrite;
use crate::scim_access_reconciliation::membership::{RosterWrite, RosterWrites};
use crate::team_member_delete::error::MemberDeleteError;
use crate::team_member_writes::error::MemberWriteError;

#[derive(Clone, Default)]
struct EventLog {
    entries: Arc<Mutex<Vec<String>>>,
}

impl EventLog {
    fn push(&self, entry: String) {
        lock(&self.entries).push(entry);
    }

    fn events(&self) -> Vec<String> {
        lock(&self.entries).clone()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn members(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| String::from(*id)).collect()
}

struct RecordingWrites {
    log: EventLog,
    fail_on: Vec<String>,
}

fn failure(write: &RosterWrite) -> RosterWriteError {
    match write {
        RosterWrite::Add { .. } => RosterWriteError::Add(MemberWriteError::Text {
            status: 503,
            message: String::from("upstream down"),
        }),
        RosterWrite::Remove { .. } => RosterWriteError::Remove(MemberDeleteError::MissingRow),
    }
}

#[async_trait]
impl TeamMembershipWrite for RecordingWrites {
    async fn write_member(
        &self,
        write: &RosterWrite,
        _auth: &UserAPIKeyAuth,
    ) -> Result<(), RosterWriteError> {
        let label = write.label();
        self.log.push(label.clone());
        if self.fail_on.contains(&label) {
            return Err(failure(write));
        }
        Ok(())
    }
}

fn writes(fake: &RecordingWrites) -> RosterWrites<'_> {
    RosterWrites { writes: fake }
}

#[tokio::test]
async fn team_differences_are_sets_and_adds_run_before_removes() {
    let fake = RecordingWrites {
        log: EventLog::default(),
        fail_on: Vec::new(),
    };
    let batch = writes(&fake);
    handle_team_membership_changes(
        &batch,
        "test-user-a",
        &[
            String::from("test-team-b"),
            String::from("test-team-c"),
            String::from("test-team-b"),
        ],
        &[
            String::from("test-team-c"),
            String::from("test-team-d"),
            String::from("test-team-d"),
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        fake.log.events(),
        vec![
            String::from("add test-user-a to test-team-d"),
            String::from("remove test-user-a from test-team-b"),
        ]
    );
}

#[tokio::test]
async fn only_added_teams_are_written_without_a_remove_batch() {
    let fake = RecordingWrites {
        log: EventLog::default(),
        fail_on: Vec::new(),
    };
    let batch = writes(&fake);
    handle_team_membership_changes(&batch, "test-user-a", &[], &[String::from("test-team-a")])
        .await
        .unwrap();
    assert_eq!(
        fake.log.events(),
        vec![String::from("add test-user-a to test-team-a")]
    );
}

#[tokio::test]
async fn identical_team_lists_write_nothing() {
    let fake = RecordingWrites {
        log: EventLog::default(),
        fail_on: Vec::new(),
    };
    let batch = writes(&fake);
    let teams = vec![String::from("test-team-a")];
    handle_team_membership_changes(&batch, "test-user-a", &teams, &teams)
        .await
        .unwrap();
    assert!(fake.log.events().is_empty());
}

#[tokio::test]
async fn a_team_write_failure_raises_with_every_attempted_write_counted() {
    let fake = RecordingWrites {
        log: EventLog::default(),
        fail_on: vec![String::from("add test-user-a to test-team-x")],
    };
    let batch = writes(&fake);
    let error = handle_team_membership_changes(
        &batch,
        "test-user-a",
        &[String::from("test-team-b")],
        &[String::from("test-team-x")],
    )
    .await
    .unwrap_err();
    assert_eq!(error.attempted, 2);
    assert_eq!(error.failures.len(), 1);
    assert_eq!(error.status_code(), 503);
    assert!(
        error.failures[0]
            .description
            .starts_with("add test-user-a to test-team-x: ")
    );
    assert_eq!(fake.log.events().len(), 2);
}

#[tokio::test]
async fn group_differences_are_sorted_with_adds_before_removes() {
    let fake = RecordingWrites {
        log: EventLog::default(),
        fail_on: Vec::new(),
    };
    let batch = writes(&fake);
    handle_group_membership_changes(
        &batch,
        "test-team-a",
        &members(&["test-user-d", "test-user-b"]),
        &members(&["test-user-c", "test-user-a"]),
    )
    .await
    .unwrap();
    assert_eq!(
        fake.log.events(),
        vec![
            String::from("add test-user-a to test-team-a"),
            String::from("add test-user-c to test-team-a"),
            String::from("remove test-user-b from test-team-a"),
            String::from("remove test-user-d from test-team-a"),
        ]
    );
}

#[tokio::test]
async fn a_failed_group_batch_attempts_every_member_and_names_each_failure() {
    let fake = RecordingWrites {
        log: EventLog::default(),
        fail_on: vec![
            String::from("add test-user-a to test-team-a"),
            String::from("remove test-user-c from test-team-a"),
        ],
    };
    let batch = writes(&fake);
    let error = handle_group_membership_changes(
        &batch,
        "test-team-a",
        &members(&["test-user-b", "test-user-c"]),
        &members(&["test-user-a", "test-user-b"]),
    )
    .await
    .unwrap_err();
    assert_eq!(error.attempted, 2);
    assert_eq!(error.failures.len(), 2);
    assert_eq!(error.status_code(), 500);
    let message = error.message();
    assert!(
        message.contains("add test-user-a to test-team-a"),
        "{message}"
    );
    assert!(
        message.contains("remove test-user-c from test-team-a"),
        "{message}"
    );
    assert_eq!(
        fake.log.events(),
        vec![
            String::from("add test-user-a to test-team-a"),
            String::from("remove test-user-c from test-team-a"),
        ]
    );
}

#[tokio::test]
async fn an_unchanged_group_roster_returns_ok_without_writes() {
    let fake = RecordingWrites {
        log: EventLog::default(),
        fail_on: Vec::new(),
    };
    let batch = writes(&fake);
    let roster = members(&["test-user-a"]);
    handle_group_membership_changes(&batch, "test-team-a", &roster, &roster)
        .await
        .unwrap();
    assert!(fake.log.events().is_empty());
}
