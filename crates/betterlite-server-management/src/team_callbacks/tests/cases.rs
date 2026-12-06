use std::fs;
use std::sync::Arc;

use axum::http::StatusCode;
use tempfile::NamedTempFile;
use tracing::subscriber::{DefaultGuard, set_default};

use crate::member_request_contracts::callbacks::CallbackType;
use crate::team_callbacks::error::{CallbackFailure, CallbackRoute};

use super::{
    TWO_EVENTS, add, add_as_team_admin, delete_as_team_admin, fixture, http_status,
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
    (log, set_default(subscriber))
}

fn log_text(log: &NamedTempFile) -> String {
    fs::read_to_string(log.path()).unwrap()
}

#[test]
fn delete_surviving_arrays_and_message() {
    let fixture = fixture(Some(team_with_metadata(&sealed_metadata(TWO_EVENTS))));
    let outcome = delete_as_team_admin(&fixture, "langfuse").unwrap();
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
    let (log, guard) = capture_logs();
    let invalid = add(
        "langfuse",
        Some(CallbackType::Success),
        &[("langfuse_environment", "Prod Env")],
    );
    let http = add_as_team_admin(&fixture, &invalid).unwrap_err();
    assert_eq!(http_status(&http), Some(StatusCode::BAD_REQUEST));
    http.log(CallbackRoute::Add);
    let duplicate = add("langfuse", Some(CallbackType::Success), &[]);
    let proxy = add_as_team_admin(&fixture, &duplicate).unwrap_err();
    assert!(matches!(proxy, CallbackFailure::Proxy { .. }));
    proxy.log(CallbackRoute::Add);
    let missing = delete_as_team_admin(&fixture, "langsmith").unwrap_err();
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
    let (log, guard) = capture_logs();
    let request = add("langfuse", Some(CallbackType::Success), &[]);
    let added = add_as_team_admin(&fixture, &request).unwrap_err();
    added.log(CallbackRoute::Add);
    let deleted = delete_as_team_admin(&fixture, "langfuse").unwrap_err();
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
