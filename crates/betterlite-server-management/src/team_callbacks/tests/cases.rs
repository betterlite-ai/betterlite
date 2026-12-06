use std::fs;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_auth::user_roles::UserRole;
use tempfile::NamedTempFile;
use tracing::subscriber::DefaultGuard;

use crate::member_request_contracts::callbacks::CallbackType;
use crate::team_callbacks::add::add_team_callback;
use crate::team_callbacks::delete::delete_team_callback;
use crate::team_callbacks::error::{CallbackFailure, CallbackRoute};

use super::{
    TEAM_ID, TWO_EVENTS, add, caller, deps, fixture, http_status, identity, runtime,
    sealed_metadata, team, team_with_metadata,
};

fn capture_logs() -> (NamedTempFile, DefaultGuard) {
    let log = NamedTempFile::new().unwrap();
    let writer = Arc::new(log.reopen().unwrap());
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(writer)
        .finish();
    (log, tracing::subscriber::set_default(subscriber))
}

fn log_text(log: &NamedTempFile) -> String {
    fs::read_to_string(log.path()).unwrap()
}

#[test]
fn delete_surviving_arrays_and_message() {
    let fixture = fixture(Some(team_with_metadata(&sealed_metadata(TWO_EVENTS))));
    let team_admin = caller("team-admin", Some(UserRole::InternalUser));
    let who = identity(Some("team-admin"));
    let runtime = runtime();
    let outcome = runtime
        .block_on(delete_team_callback(
            &deps(&fixture, &team_admin, &who, None),
            TEAM_ID,
            "langfuse",
        ))
        .unwrap();
    assert_eq!(outcome.message, "Callback langfuse removed for team team-1");
    assert_eq!(outcome.success_callbacks, vec!["langsmith".to_owned()]);
    assert!(outcome.failure_callbacks.is_empty());
    assert_eq!(fixture.order(), vec!["find", "update", "cache", "audit"]);
}

#[test]
fn http_proxy_errors_preserved_without_error_log() {
    let metadata = sealed_metadata(
        r#"{"owner":"ops","logging":[{"callback_name":"langfuse","callback_type":"success","callback_vars":{}}]}"#,
    );
    let fixture = fixture(Some(team_with_metadata(&metadata)));
    let team_admin = caller("team-admin", Some(UserRole::InternalUser));
    let who = identity(Some("team-admin"));
    let runtime = runtime();
    let (log, guard) = capture_logs();
    let invalid = add(
        "langfuse",
        Some(CallbackType::Success),
        &[("langfuse_environment", "Prod Env")],
    );
    let http = runtime
        .block_on(add_team_callback(
            &deps(&fixture, &team_admin, &who, None),
            TEAM_ID,
            &invalid,
        ))
        .unwrap_err();
    assert_eq!(http_status(&http), Some(StatusCode::BAD_REQUEST));
    http.log(CallbackRoute::Add);
    let duplicate = add("langfuse", Some(CallbackType::Success), &[]);
    let proxy = runtime
        .block_on(add_team_callback(
            &deps(&fixture, &team_admin, &who, None),
            TEAM_ID,
            &duplicate,
        ))
        .unwrap_err();
    assert!(matches!(proxy, CallbackFailure::Proxy { .. }));
    proxy.log(CallbackRoute::Add);
    let missing = runtime
        .block_on(delete_team_callback(
            &deps(&fixture, &team_admin, &who, None),
            TEAM_ID,
            "langsmith",
        ))
        .unwrap_err();
    assert_eq!(http_status(&missing), Some(StatusCode::NOT_FOUND));
    missing.log(CallbackRoute::Delete);
    drop(guard);
    let text = log_text(&log);
    assert!(
        !text.contains("ERROR"),
        "no error line for HTTP or Proxy failures: {text}"
    );
    assert!(!text.contains("delete_team_callback"));
}

#[test]
fn add_exception_delete_error_debug_catchall500() {
    let mut fixture = fixture(Some(team()));
    fixture.store.query_error = true;
    let team_admin = caller("team-admin", Some(UserRole::InternalUser));
    let who = identity(Some("team-admin"));
    let runtime = runtime();
    let (log, guard) = capture_logs();
    let request = add("langfuse", Some(CallbackType::Success), &[]);
    let added = runtime
        .block_on(add_team_callback(
            &deps(&fixture, &team_admin, &who, None),
            TEAM_ID,
            &request,
        ))
        .unwrap_err();
    added.log(CallbackRoute::Add);
    let deleted = runtime
        .block_on(delete_team_callback(
            &deps(&fixture, &team_admin, &who, None),
            TEAM_ID,
            "langfuse",
        ))
        .unwrap_err();
    deleted.log(CallbackRoute::Delete);
    drop(guard);
    let CallbackFailure::Internal {
        message: added_message,
        param: added_param,
    } = &added
    else {
        panic!("a store failure is the catch-all 500");
    };
    assert!(added_message.contains("boom"));
    assert_eq!(added_param, "None");
    let CallbackFailure::Internal {
        message: deleted_message,
        param: deleted_param,
    } = &deleted
    else {
        panic!("a store failure is the catch-all 500");
    };
    assert!(deleted_message.contains("boom"));
    assert_eq!(deleted_param, "None");
    let text = log_text(&log);
    assert!(text.contains("add_team_callbacks"));
    assert!(text.contains("delete_team_callback"));
    assert_eq!(text.matches("ERROR").count(), 2);
    assert!(text.contains("DEBUG"));
}
