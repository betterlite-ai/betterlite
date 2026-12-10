use std::sync::Mutex;

use betterlite_auth::user_roles::UserRole;
use betterlite_db::team_rows::member::MemberRole;

use super::support::{
    RecordingOrgAdder, RecordingTeamAdder, ScriptedTeamFailure, caller, capture_logs,
};
use crate::user_fields::membership::{TeamAddError, add_user_to_organizations, add_user_to_team};

const DEBUG_LINE: &str = "user is already a member of the team";
const ERROR_LINE: &str = "failed to add the user to the team";

#[tokio::test]
async fn org_member_shape() {
    let adder = RecordingOrgAdder {
        failures: Vec::new(),
        calls: Mutex::new(Vec::new()),
    };
    let caller_auth = caller("caller-1");
    add_user_to_organizations(
        &adder,
        "user-1",
        &["org-1".to_owned(), "org-1".to_owned()],
        &caller_auth,
    )
    .await;
    let calls = adder.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|recorded| {
        recorded.organization_id == "org-1"
            && recorded.member_user_id.as_deref() == Some("user-1")
            && recorded.member_user_email.is_none()
            && recorded.role == UserRole::InternalUser
            && recorded.caller.as_deref() == Some("caller-1")
            && recorded.path == "/user/new"
    }));
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(calls);
}

#[tokio::test]
async fn org_failures_discarded() {
    let adder = RecordingOrgAdder {
        failures: vec!["org-2".to_owned()],
        calls: Mutex::new(Vec::new()),
    };
    let caller_auth = caller("caller-1");
    add_user_to_organizations(
        &adder,
        "user-1",
        &["org-1".to_owned(), "org-2".to_owned(), "org-3".to_owned()],
        &caller_auth,
    )
    .await;
    let calls = adder.calls.lock().unwrap();
    let mut organization_ids: Vec<&str> = calls
        .iter()
        .map(|recorded| recorded.organization_id.as_str())
        .collect();
    organization_ids.sort_unstable();
    assert_eq!(organization_ids, vec!["org-1", "org-2", "org-3"]);
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(calls);
}

#[tokio::test]
async fn team_member_arguments() {
    let adder = RecordingTeamAdder {
        failure: None,
        calls: Mutex::new(Vec::new()),
    };
    let caller_auth = caller("caller-1");
    add_user_to_team(&adder, "user-1", "team-1", &caller_auth)
        .await
        .unwrap();
    let calls = adder.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let recorded = &calls[0];
    assert_eq!(recorded.team_id, "team-1");
    assert_eq!(recorded.member_user_id.as_deref(), Some("user-1"));
    assert_eq!(recorded.member_user_email, None);
    assert_eq!(recorded.role, MemberRole::User);
    assert_eq!(recorded.max_budget_in_team, None);
    assert_eq!(recorded.budget_duration, None);
    assert_eq!(recorded.allowed_models, None);
    assert_eq!(recorded.caller.as_deref(), Some("caller-1"));
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(calls);
}

#[tokio::test]
async fn team_http_known_debug() {
    let (buffer, guard) = capture_logs();
    let adder = RecordingTeamAdder {
        failure: Some(ScriptedTeamFailure::Http {
            status: 400,
            message: "Member already exists in team".to_owned(),
        }),
        calls: Mutex::new(Vec::new()),
    };
    let caller_auth = caller("caller-1");
    add_user_to_team(&adder, "user-1", "team-1", &caller_auth)
        .await
        .unwrap();
    drop(guard);
    let logs = buffer.contents();
    assert!(logs.contains(DEBUG_LINE));
    assert!(!logs.contains(ERROR_LINE));
}

#[tokio::test]
async fn team_http_other_swallowed() {
    let (buffer, guard) = capture_logs();
    let adder = RecordingTeamAdder {
        failure: Some(ScriptedTeamFailure::Http {
            status: 400,
            message: "the budget is invalid".to_owned(),
        }),
        calls: Mutex::new(Vec::new()),
    };
    let caller_auth = caller("caller-1");
    add_user_to_team(&adder, "user-1", "team-1", &caller_auth)
        .await
        .unwrap();
    drop(guard);
    let logs = buffer.contents();
    assert!(logs.contains(ERROR_LINE));
    assert!(!logs.contains(DEBUG_LINE));

    let (second_buffer, second_guard) = capture_logs();
    let second_adder = RecordingTeamAdder {
        failure: Some(ScriptedTeamFailure::Http {
            status: 500,
            message: "Member already exists in team".to_owned(),
        }),
        calls: Mutex::new(Vec::new()),
    };
    let second_caller = caller("caller-1");
    add_user_to_team(&second_adder, "user-1", "team-1", &second_caller)
        .await
        .unwrap();
    drop(second_guard);
    let second_logs = second_buffer.contents();
    assert!(second_logs.contains(ERROR_LINE));
    assert!(!second_logs.contains(DEBUG_LINE));
}

#[tokio::test]
async fn team_proxy_duplicate_debug() {
    let (buffer, guard) = capture_logs();
    let adder = RecordingTeamAdder {
        failure: Some(ScriptedTeamFailure::Proxy {
            error_type: "team_member_already_in_team".to_owned(),
            message: "duplicate member".to_owned(),
        }),
        calls: Mutex::new(Vec::new()),
    };
    let caller_auth = caller("caller-1");
    add_user_to_team(&adder, "user-1", "team-1", &caller_auth)
        .await
        .unwrap();
    drop(guard);
    let logs = buffer.contents();
    assert!(logs.contains(DEBUG_LINE));
    assert!(!logs.contains(ERROR_LINE));

    let (second_buffer, second_guard) = capture_logs();
    let second_adder = RecordingTeamAdder {
        failure: Some(ScriptedTeamFailure::Proxy {
            error_type: "unrelated_type".to_owned(),
            message: "the member doesn't exist".to_owned(),
        }),
        calls: Mutex::new(Vec::new()),
    };
    let second_caller = caller("caller-1");
    add_user_to_team(&second_adder, "user-1", "team-1", &second_caller)
        .await
        .unwrap();
    drop(second_guard);
    let second_logs = second_buffer.contents();
    assert!(second_logs.contains(DEBUG_LINE));
    assert!(!second_logs.contains(ERROR_LINE));
}

#[tokio::test]
async fn team_other_substring_swallowed() {
    let (buffer, guard) = capture_logs();
    let adder = RecordingTeamAdder {
        failure: Some(ScriptedTeamFailure::Other {
            message: "the member doesn't exist".to_owned(),
        }),
        calls: Mutex::new(Vec::new()),
    };
    let caller_auth = caller("caller-1");
    add_user_to_team(&adder, "user-1", "team-1", &caller_auth)
        .await
        .unwrap();
    drop(guard);
    let logs = buffer.contents();
    assert!(logs.contains(DEBUG_LINE));
    assert!(!logs.contains(ERROR_LINE));
}

#[tokio::test]
async fn team_unexpected_rethrows() {
    let (buffer, guard) = capture_logs();
    let adder = RecordingTeamAdder {
        failure: Some(ScriptedTeamFailure::Other {
            message: "unexpected failure".to_owned(),
        }),
        calls: Mutex::new(Vec::new()),
    };
    let caller_auth = caller("caller-1");
    let failure = add_user_to_team(&adder, "user-1", "team-1", &caller_auth)
        .await
        .unwrap_err();
    assert!(matches!(failure, TeamAddError::Other { .. }));
    drop(guard);
    let logs = buffer.contents();
    assert!(logs.contains(ERROR_LINE));
    assert!(!logs.contains(DEBUG_LINE));

    let (second_buffer, second_guard) = capture_logs();
    let second_adder = RecordingTeamAdder {
        failure: Some(ScriptedTeamFailure::Proxy {
            error_type: "unrelated_type".to_owned(),
            message: "unexpected failure".to_owned(),
        }),
        calls: Mutex::new(Vec::new()),
    };
    let second_caller = caller("caller-1");
    let second_failure = add_user_to_team(&second_adder, "user-1", "team-1", &second_caller)
        .await
        .unwrap_err();
    assert!(matches!(second_failure, TeamAddError::Proxy { .. }));
    drop(second_guard);
    assert!(second_buffer.contents().contains(ERROR_LINE));
}
