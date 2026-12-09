#![cfg(test)]

mod database;
mod support;

use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_error::proxy_exception::ProxyException;
use tracing::Level;

use self::support::{EventLog, RecordingAdd, RecordingRemove, capture};
use super::error::{
    RosterWriteError, RosterWriteFailure, ScimRosterSyncError, roster_write_status,
};
use super::{RosterWrite, RosterWrites};
use crate::team_member_delete::error::{MemberDeleteError, MemberDeleteRejection};
use crate::team_member_writes::error::{InternalFailure, MemberWriteError};

fn proxy_exception(code: &str, error_type: &str, message: &str) -> ProxyException {
    ProxyException {
        message: message.to_owned(),
        error_type: error_type.to_owned(),
        param: None,
        code: code.to_owned(),
        openai_code: None,
        headers: BTreeMap::new(),
        provider_specific_fields: BTreeMap::new(),
    }
}

fn detail(status: u16, message: &str) -> MemberWriteError {
    MemberWriteError::Text {
        status,
        message: message.to_owned(),
    }
}

fn proxy_error(code: &str) -> RosterWriteError {
    RosterWriteError::Add(MemberWriteError::Proxy(Box::new(proxy_exception(
        code,
        "BadRequestError",
        "denied",
    ))))
}

fn failure(description: &str, status_code: u16) -> RosterWriteFailure {
    RosterWriteFailure {
        description: description.to_owned(),
        status_code,
    }
}

#[test]
fn labels_read_like_litellm() {
    let add = RosterWrite::Add {
        user_id: String::from("test-user-a"),
        team_id: String::from("test-team-a"),
    };
    let remove = RosterWrite::Remove {
        user_id: String::from("test-user-a"),
        team_id: String::from("test-team-a"),
    };
    assert_eq!(add.label(), "add test-user-a to test-team-a");
    assert_eq!(remove.label(), "remove test-user-a from test-team-a");
}

#[test]
fn status_reads_an_http_error_its_proxy_code_or_five_hundred() {
    let http = RosterWriteError::Add(detail(404, "gone"));
    let missing = RosterWriteError::Remove(MemberDeleteError::Rejection(
        MemberDeleteRejection::UserNotInTeam,
    ));
    let forbidden = RosterWriteError::Remove(MemberDeleteError::Rejection(
        MemberDeleteRejection::Forbidden {
            route: "/team/member_delete",
            team_id: String::from("test-team-a"),
        },
    ));
    let no_database = RosterWriteError::Remove(MemberDeleteError::Rejection(
        MemberDeleteRejection::NoDatabase,
    ));
    let row = RosterWriteError::Remove(MemberDeleteError::MissingRow);
    let principal = RosterWriteError::Principal(AuthError::NonStringApiKey);
    assert_eq!(roster_write_status(&http), 404);
    assert_eq!(roster_write_status(&proxy_error("403")), 403);
    assert_eq!(roster_write_status(&proxy_error("bad")), 500);
    assert_eq!(roster_write_status(&proxy_error("0403")), 403);
    assert_eq!(roster_write_status(&proxy_error("+403")), 403);
    assert_eq!(
        roster_write_status(&proxy_error("\u{0664}\u{0660}\u{0663}")),
        500
    );
    assert_eq!(roster_write_status(&proxy_error("70000")), 500);
    assert_eq!(
        roster_write_status(&RosterWriteError::Add(MemberWriteError::Internal(
            InternalFailure::TeamRow
        ))),
        500
    );
    assert_eq!(roster_write_status(&missing), 400);
    assert_eq!(roster_write_status(&forbidden), 403);
    assert_eq!(roster_write_status(&no_database), 500);
    assert_eq!(roster_write_status(&row), 500);
    assert_eq!(roster_write_status(&principal), 500);
}

#[test]
fn a_unanimous_batch_keeps_its_status_and_a_mixed_one_reports_five_hundred() {
    let unanimous = ScimRosterSyncError {
        failures: vec![
            failure("add test-user-a to test-team-a: denied", 403),
            failure("remove test-user-a from test-team-b: denied", 403),
        ],
        attempted: 2,
    };
    assert_eq!(unanimous.status_code(), 403);
    assert_eq!(
        unanimous.to_string(),
        "SCIM roster sync failed on 2 of 2 team membership writes, leaving the roster partially updated. Retry the push to reconcile it. Failed writes: add test-user-a to test-team-a: denied; remove test-user-a from test-team-b: denied"
    );
    let mixed = ScimRosterSyncError {
        failures: vec![
            failure("add test-user-a to test-team-a: missing", 404),
            failure("remove test-user-a from test-team-b: absent", 400),
        ],
        attempted: 3,
    };
    assert_eq!(mixed.status_code(), 500);
    let empty = ScimRosterSyncError {
        failures: Vec::new(),
        attempted: 0,
    };
    assert_eq!(empty.status_code(), 500);
    assert_eq!(
        empty.to_string(),
        "SCIM roster sync failed on 0 of 0 team membership writes, leaving the roster partially updated. Retry the push to reconcile it. Failed writes: "
    );
}

#[tokio::test]
async fn writes_run_adds_first_then_removes_in_the_given_order() {
    let log = EventLog::default();
    let add = RecordingAdd::new(log.clone(), Vec::new());
    let remove = RecordingRemove::new(log.clone(), Vec::new());
    let writes = RosterWrites {
        add: &add,
        remove: &remove,
    };
    let teams_to_add = vec![String::from("test-team-a"), String::from("test-team-b")];
    let teams_to_remove = vec![String::from("test-team-c"), String::from("test-team-d")];
    writes
        .patch_team_membership("test-user-a", &teams_to_add, &teams_to_remove, true)
        .await
        .unwrap();
    assert_eq!(
        log.events(),
        vec![
            "add:test-user-a:test-team-a:proxy_admin",
            "add:test-user-a:test-team-b:proxy_admin",
            "remove:test-user-a:test-team-c:proxy_admin",
            "remove:test-user-a:test-team-d:proxy_admin",
        ]
    );
}

#[tokio::test]
async fn an_existing_member_and_an_absent_one_are_no_ops_logged_at_debug() {
    let (captured, _guard) = capture(Level::DEBUG);
    let log = EventLog::default();
    let add = RecordingAdd::new(
        log.clone(),
        vec![MemberWriteError::Proxy(Box::new(proxy_exception(
            "400",
            "team_member_already_in_team",
            "already a member",
        )))],
    );
    let remove = RecordingRemove::new(
        log.clone(),
        vec![MemberDeleteError::Rejection(
            MemberDeleteRejection::UserNotInTeam,
        )],
    );
    let writes = RosterWrites {
        add: &add,
        remove: &remove,
    };
    writes
        .patch_team_membership(
            "test-user-a",
            &[String::from("test-team-a")],
            &[String::from("test-team-b")],
            true,
        )
        .await
        .unwrap();
    let logs = captured.contents();
    assert!(
        logs.contains("User test-user-a is already in team test-team-a, skipping add"),
        "{logs}"
    );
    assert!(
        logs.contains("User test-user-a is not in team test-team-b, skipping remove"),
        "{logs}"
    );
}

#[tokio::test]
async fn the_no_op_text_outside_the_proxy_type_is_a_real_failure() {
    let log = EventLog::default();
    let add = RecordingAdd::new(
        log.clone(),
        vec![detail(400, "team_member_already_in_team")],
    );
    let remove = RecordingRemove::new(log.clone(), Vec::new());
    let writes = RosterWrites {
        add: &add,
        remove: &remove,
    };
    let failure = writes
        .patch_team_membership("test-user-a", &[String::from("test-team-a")], &[], true)
        .await
        .unwrap_err();
    assert_eq!(failure.failures.len(), 1);
    assert_eq!(failure.failures[0].status_code, 400);
    assert_eq!(
        failure.failures[0].description,
        "add test-user-a to test-team-a: team_member_already_in_team"
    );
}

#[tokio::test]
async fn a_failed_write_is_logged_and_collected_as_a_failure() {
    let (captured, _guard) = capture(Level::DEBUG);
    let log = EventLog::default();
    let add = RecordingAdd::new(log.clone(), vec![detail(503, "upstream down")]);
    let remove = RecordingRemove::new(log.clone(), Vec::new());
    let writes = RosterWrites {
        add: &add,
        remove: &remove,
    };
    let error = writes
        .patch_team_membership(
            "test-user-a",
            &[String::from("test-team-a")],
            &[String::from("test-team-b")],
            true,
        )
        .await
        .unwrap_err();
    assert_eq!(error.failures.len(), 1);
    assert_eq!(error.failures[0].status_code, 503);
    assert_eq!(
        error.failures[0].description,
        "add test-user-a to test-team-a: upstream down"
    );
    assert!(
        captured
            .contents()
            .contains("SCIM roster write failed (add test-user-a to test-team-a): upstream down"),
        "{}",
        captured.contents()
    );
}

#[tokio::test]
async fn a_failure_does_not_stop_the_writes_after_it() {
    let log = EventLog::default();
    let add = RecordingAdd::new(log.clone(), vec![detail(503, "upstream down")]);
    let remove = RecordingRemove::new(log.clone(), Vec::new());
    let writes = RosterWrites {
        add: &add,
        remove: &remove,
    };
    let error = writes
        .patch_team_membership(
            "test-user-a",
            &[String::from("test-team-a")],
            &[String::from("test-team-b")],
            true,
        )
        .await
        .unwrap_err();
    assert_eq!(error.attempted, 2);
    assert_eq!(error.failures.len(), 1);
    assert_eq!(error.status_code(), 503);
    assert_eq!(
        log.events(),
        vec![
            "add:test-user-a:test-team-a:proxy_admin",
            "remove:test-user-a:test-team-b:proxy_admin",
        ]
    );
}

#[tokio::test]
async fn without_raise_the_failed_batch_returns_ok_and_logs_the_error() {
    let (captured, _guard) = capture(Level::DEBUG);
    let log = EventLog::default();
    let add = RecordingAdd::new(log.clone(), vec![detail(500, "boom")]);
    let remove = RecordingRemove::new(log.clone(), Vec::new());
    let writes = RosterWrites {
        add: &add,
        remove: &remove,
    };
    writes
        .patch_team_membership("test-user-a", &[String::from("test-team-a")], &[], false)
        .await
        .unwrap();
    assert!(
        captured
            .contents()
            .contains("SCIM roster write failed (add test-user-a to test-team-a): boom"),
        "{}",
        captured.contents()
    );
    assert_eq!(log.events().len(), 1);
}
