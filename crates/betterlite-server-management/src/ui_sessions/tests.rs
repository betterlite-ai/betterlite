#![cfg(test)]

mod decode;
mod fakes;
mod logout;
mod password;
mod postgres_support;
mod revoke;

use std::sync::Arc;

use serde_json::json;

use crate::ui_sessions::error::UiSessionError;
use crate::ui_sessions::logout::{Logout, logout};
use crate::ui_sessions::ports::{SessionArchive as _, UiSessionRows as _, UserPasswords as _};
use crate::ui_sessions::postgres::PostgresUiSessions;
use crate::ui_sessions::revoke::{Revocation, revoke_ui_session_keys};
use fakes::{CALLER_TOKEN, FakeEviction, OTHER_TEAM, UI_TEAM};
use postgres_support::{
    CLEAR_FAILURES, COUNT_ARCHIVED, INSERT_FAILURE, INSERT_SESSION, INSERT_USER, PostgresHarness,
    RENAME_SESSIONS_AWAY, RENAME_SESSIONS_BACK, SELECT_ARCHIVED_TOKENS, SELECT_PASSWORD,
    SELECT_TOKENS,
};

const SESSION_METADATA: &str = r#"{"login_method": "username_password"}"#;

#[tokio::test]
async fn postgres_rows_and_failures() {
    let harness = PostgresHarness::open().await;
    harness
        .exec(INSERT_USER, &[&"u1", &Some("stored-hash")])
        .await;
    for (token, team) in [
        (CALLER_TOKEN, UI_TEAM),
        ("other", UI_TEAM),
        ("other-team", OTHER_TEAM),
    ] {
        harness
            .exec(INSERT_SESSION, &[&token, &"u1", &team, &SESSION_METADATA])
            .await;
    }
    let store = Arc::new(PostgresStore {
        pool: Some(harness.pool.clone()),
    });
    let sessions = PostgresUiSessions { store };
    let caller = fakes::caller(UI_TEAM, Some("u1"), Some(CALLER_TOKEN));
    let eviction = FakeEviction::default();

    assert_eq!(
        sessions.stored_password("u1").await.unwrap(),
        Some("stored-hash".to_owned())
    );
    assert!(sessions.stored_password("missing").await.unwrap().is_none());
    sessions.write_password("u1", "fresh-hash").await.unwrap();
    assert_eq!(
        harness.row(SELECT_PASSWORD, &[&"u1"]).await,
        (
            "fresh-hash".to_owned(),
            "false".to_owned(),
            "null".to_owned()
        )
    );
    let rows = sessions.sessions_for_user("u1").await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(sessions.find_session(CALLER_TOKEN).await.unwrap().is_some());
    assert!(sessions.find_session("absent").await.unwrap().is_none());

    let revocation = Revocation {
        sessions: Some(&sessions),
        archive: Some(&sessions),
        eviction: Some(&eviction),
    };
    let revoked =
        revoke_ui_session_keys(&revocation, &caller, "u1", Some(CALLER_TOKEN), None).await;
    assert_eq!(revoked, 1);
    assert_eq!(harness.count(COUNT_ARCHIVED).await, 1);
    assert_eq!(harness.text(SELECT_ARCHIVED_TOKENS).await, "other");
    assert_eq!(
        harness.text(SELECT_TOKENS).await,
        format!("{CALLER_TOKEN},other-team")
    );
    assert_eq!(*eviction.evicted.lock().unwrap(), ["other"]);

    harness
        .exec(
            INSERT_SESSION,
            &[&"second", &"u1", &UI_TEAM, &SESSION_METADATA],
        )
        .await;
    harness.exec(INSERT_FAILURE, &[&"archive"]).await;
    assert_eq!(
        revoke_ui_session_keys(&revocation, &caller, "u1", Some(CALLER_TOKEN), None).await,
        0
    );
    assert_eq!(harness.count(COUNT_ARCHIVED).await, 1);
    assert!(harness.text(SELECT_TOKENS).await.contains("second"));
    harness.exec(CLEAR_FAILURES, &[]).await;

    harness.exec(INSERT_FAILURE, &[&"delete"]).await;
    assert_eq!(
        revoke_ui_session_keys(&revocation, &caller, "u1", Some(CALLER_TOKEN), None).await,
        0
    );
    assert_eq!(harness.count(COUNT_ARCHIVED).await, 2);
    assert!(harness.text(SELECT_TOKENS).await.contains("second"));
    assert!(
        !eviction
            .evicted
            .lock()
            .unwrap()
            .contains(&"second".to_owned())
    );
    harness.exec(CLEAR_FAILURES, &[]).await;

    harness.exec(RENAME_SESSIONS_AWAY, &[]).await;
    assert!(sessions.sessions_for_user("u1").await.is_err());
    assert_eq!(
        revoke_ui_session_keys(&revocation, &caller, "u1", Some(CALLER_TOKEN), None).await,
        0
    );
    harness.exec(RENAME_SESSIONS_BACK, &[]).await;
    assert_eq!(harness.count(COUNT_ARCHIVED).await, 2);

    let failing_cache = FakeEviction {
        fail: true,
        // ast-grep-ignore: no-default-struct-update - the fixture names only the field this case reads
        ..FakeEviction::default()
    };
    let revocation = Revocation {
        sessions: Some(&sessions),
        archive: Some(&sessions),
        eviction: Some(&failing_cache),
    };
    assert_eq!(
        revoke_ui_session_keys(&revocation, &caller, "u1", Some(CALLER_TOKEN), None).await,
        0
    );
    assert_eq!(harness.count(COUNT_ARCHIVED).await, 3);
    assert!(!harness.text(SELECT_TOKENS).await.contains("second"));

    harness
        .exec(
            INSERT_SESSION,
            &[&"logout", &"u1", &UI_TEAM, &SESSION_METADATA],
        )
        .await;
    let logout_caller = fakes::caller(UI_TEAM, Some("u1"), Some("logout"));
    let closing = Logout {
        sessions: Some(&sessions),
        archive: Some(&sessions),
        eviction: Some(&eviction),
    };
    let outcome = logout(&closing, &logout_caller).await.unwrap();
    assert_eq!(outcome.message, "Session revoked.");
    assert!(outcome.revoked);
    assert_eq!(harness.count(COUNT_ARCHIVED).await, 4);
    assert!(!harness.text(SELECT_TOKENS).await.contains("logout"));
    eviction.evicted.lock().unwrap().clear();
    let outcome = logout(&closing, &logout_caller).await.unwrap();
    assert_eq!(outcome.message, "Session already revoked.");
    assert!(!outcome.revoked);
    assert_eq!(*eviction.evicted.lock().unwrap(), ["logout"]);

    harness
        .exec(
            INSERT_SESSION,
            &[&"logout2", &"u1", &UI_TEAM, &SESSION_METADATA],
        )
        .await;
    let caller2 = fakes::caller(UI_TEAM, Some("u1"), Some("logout2"));
    harness.exec(INSERT_FAILURE, &[&"archive"]).await;
    assert!(logout(&closing, &caller2).await.is_err());
    harness.exec(CLEAR_FAILURES, &[]).await;
    assert_eq!(harness.count(COUNT_ARCHIVED).await, 4);
    assert!(harness.text(SELECT_TOKENS).await.contains("logout2"));

    harness.exec(INSERT_FAILURE, &[&"delete"]).await;
    assert!(logout(&closing, &caller2).await.is_err());
    harness.exec(CLEAR_FAILURES, &[]).await;
    assert_eq!(harness.count(COUNT_ARCHIVED).await, 5);
    assert!(harness.text(SELECT_TOKENS).await.contains("logout2"));

    let non_ui = fakes::caller(OTHER_TEAM, Some("u1"), Some("logout2"));
    assert!(matches!(
        logout(&closing, &non_ui).await.unwrap_err(),
        UiSessionError::NotUiSession
    ));
    assert_eq!(harness.count(COUNT_ARCHIVED).await, 5);

    harness
        .exec(
            INSERT_SESSION,
            &[&"logout3", &"u1", &UI_TEAM, &SESSION_METADATA],
        )
        .await;
    let caller3 = fakes::caller(UI_TEAM, Some("u1"), Some("logout3"));
    let failing = Logout {
        sessions: Some(&sessions),
        archive: Some(&sessions),
        eviction: Some(&failing_cache),
    };
    assert!(logout(&failing, &caller3).await.is_err());
    assert_eq!(harness.count(COUNT_ARCHIVED).await, 6);
    assert!(!harness.text(SELECT_TOKENS).await.contains("logout3"));

    harness.close().await;
}
