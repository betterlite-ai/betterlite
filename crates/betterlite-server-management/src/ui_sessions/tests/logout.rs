use chrono::DateTime;

use super::fakes::{
    CALLER_TOKEN, FakeArchive, FakeEviction, FakeRows, OTHER_TEAM, UI_TEAM, caller,
    caller_with_metadata, json_value, session_row,
};
use crate::ui_sessions::error::UiSessionError;
use crate::ui_sessions::logout::{Logout, clear_session_cookie, logout};

fn session() -> FakeRows {
    FakeRows {
        found: Some(session_row(
            Some(CALLER_TOKEN),
            "u1",
            UI_TEAM,
            &json_value(r#"{"login_method": "username_password"}"#),
        )),
        // ast-grep-ignore: no-default-struct-update - the fixture names only the fields this case reads
        ..FakeRows::default()
    }
}

#[tokio::test]
async fn logout_sso_session_allowed() {
    let rows = session();
    let archive = FakeArchive::default();
    let eviction = FakeEviction::default();
    let closing = Logout {
        sessions: Some(&rows),
        archive: Some(&archive),
        eviction: Some(&eviction),
    };
    let caller = caller_with_metadata(
        UI_TEAM,
        Some("u1"),
        Some(CALLER_TOKEN),
        &json_value(r#"{"login_method": "sso"}"#),
    );
    let outcome = logout(&closing, &caller).await.unwrap();
    assert_eq!(outcome.message, "Session revoked.");
    assert!(outcome.revoked);
    assert_eq!(archive.archived.lock().unwrap().len(), 1);
    assert_eq!(*rows.deleted.lock().unwrap(), [CALLER_TOKEN.to_owned()]);
    assert_eq!(*eviction.evicted.lock().unwrap(), [CALLER_TOKEN.to_owned()]);
}

#[tokio::test]
async fn logout_non_ui_denied() {
    let rows = session();
    let archive = FakeArchive::default();
    let eviction = FakeEviction::default();
    let closing = Logout {
        sessions: Some(&rows),
        archive: Some(&archive),
        eviction: Some(&eviction),
    };
    let caller = caller(OTHER_TEAM, Some("u1"), Some(CALLER_TOKEN));
    let error = logout(&closing, &caller).await.unwrap_err();
    assert!(matches!(error, UiSessionError::NotUiSession));
    assert_eq!(error.status_code(), 403);
    assert!(archive.archived.lock().unwrap().is_empty());
    assert!(rows.deleted.lock().unwrap().is_empty());
    assert!(eviction.evicted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn logout_null_token() {
    let rows = session();
    let archive = FakeArchive::default();
    let eviction = FakeEviction::default();
    let closing = Logout {
        sessions: Some(&rows),
        archive: Some(&archive),
        eviction: Some(&eviction),
    };
    let caller = caller(UI_TEAM, Some("u1"), None);
    let outcome = logout(&closing, &caller).await.unwrap();
    assert_eq!(outcome.message, "Session already revoked.");
    assert!(!outcome.revoked);
    assert!(archive.archived.lock().unwrap().is_empty());
    assert!(rows.deleted.lock().unwrap().is_empty());
    assert!(eviction.evicted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn logout_missing_row_evicts() {
    let rows = FakeRows::default();
    let archive = FakeArchive::default();
    let eviction = FakeEviction::default();
    let closing = Logout {
        sessions: Some(&rows),
        archive: Some(&archive),
        eviction: Some(&eviction),
    };
    let caller = caller(UI_TEAM, Some("u1"), Some(CALLER_TOKEN));
    let outcome = logout(&closing, &caller).await.unwrap();
    assert_eq!(outcome.message, "Session already revoked.");
    assert_eq!(*eviction.evicted.lock().unwrap(), [CALLER_TOKEN.to_owned()]);
    assert!(archive.archived.lock().unwrap().is_empty());
    assert!(rows.deleted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn logout_archive_delete_evict_cookie() {
    let rows = session();
    let archive = FakeArchive::default();
    let eviction = FakeEviction::default();
    let closing = Logout {
        sessions: Some(&rows),
        archive: Some(&archive),
        eviction: Some(&eviction),
    };
    let caller = caller(UI_TEAM, Some("u1"), Some(CALLER_TOKEN));
    let outcome = logout(&closing, &caller).await.unwrap();
    assert!(outcome.revoked);
    assert_eq!(
        *archive.changed_by.lock().unwrap(),
        [None::<String>],
        "logout archives without a changed-by header"
    );
    assert_eq!(*rows.deleted.lock().unwrap(), [CALLER_TOKEN.to_owned()]);
    assert_eq!(*eviction.evicted.lock().unwrap(), [CALLER_TOKEN.to_owned()]);
}

#[tokio::test]
async fn logout_archive_failure() {
    let rows = session();
    let archive = FakeArchive {
        fail: true,
        // ast-grep-ignore: no-default-struct-update - the fixture names only the fields this case reads
        ..FakeArchive::default()
    };
    let eviction = FakeEviction::default();
    let closing = Logout {
        sessions: Some(&rows),
        archive: Some(&archive),
        eviction: Some(&eviction),
    };
    let caller = caller(UI_TEAM, Some("u1"), Some(CALLER_TOKEN));
    assert!(matches!(
        logout(&closing, &caller).await.unwrap_err(),
        UiSessionError::Store(_)
    ));
    assert!(rows.deleted.lock().unwrap().is_empty());
    assert!(eviction.evicted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn logout_delete_failure() {
    let rows = FakeRows {
        found: Some(session_row(
            Some(CALLER_TOKEN),
            "u1",
            UI_TEAM,
            &json_value(r#"{"login_method": "username_password"}"#),
        )),
        fail_delete: true,
        // ast-grep-ignore: no-default-struct-update - the fixture names only the fields this case reads
        ..FakeRows::default()
    };
    let archive = FakeArchive::default();
    let eviction = FakeEviction::default();
    let closing = Logout {
        sessions: Some(&rows),
        archive: Some(&archive),
        eviction: Some(&eviction),
    };
    let caller = caller(UI_TEAM, Some("u1"), Some(CALLER_TOKEN));
    assert!(matches!(
        logout(&closing, &caller).await.unwrap_err(),
        UiSessionError::Store(_)
    ));
    assert_eq!(archive.archived.lock().unwrap().len(), 1);
    assert!(eviction.evicted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn logout_cache_failure() {
    let rows = session();
    let archive = FakeArchive::default();
    let eviction = FakeEviction {
        fail: true,
        // ast-grep-ignore: no-default-struct-update - the fixture names only the fields this case reads
        ..FakeEviction::default()
    };
    let closing = Logout {
        sessions: Some(&rows),
        archive: Some(&archive),
        eviction: Some(&eviction),
    };
    let caller = caller(UI_TEAM, Some("u1"), Some(CALLER_TOKEN));
    assert!(matches!(
        logout(&closing, &caller).await.unwrap_err(),
        UiSessionError::Store(_)
    ));
    assert_eq!(archive.archived.lock().unwrap().len(), 1);
    assert_eq!(*rows.deleted.lock().unwrap(), [CALLER_TOKEN.to_owned()]);
}

// The revoked bearer is rejected by B052's auth before either endpoint runs; this module only sees the row-less token and answers already revoked without trusting the credential.
#[tokio::test]
async fn logout_revoked_bearer_auth_failure() {
    let rows = FakeRows::default();
    let archive = FakeArchive::default();
    let eviction = FakeEviction::default();
    let closing = Logout {
        sessions: Some(&rows),
        archive: Some(&archive),
        eviction: Some(&eviction),
    };
    let caller = caller(UI_TEAM, Some("u1"), Some(CALLER_TOKEN));
    let outcome = logout(&closing, &caller).await.unwrap();
    assert_eq!(outcome.message, "Session already revoked.");
    assert!(!outcome.revoked);
    assert_eq!(*eviction.evicted.lock().unwrap(), [CALLER_TOKEN.to_owned()]);
}

// LiteLLM's delete_cookie passes expires=0, which CPython renders from the request clock.
#[test]
fn logout_cookie_uses_the_request_time() {
    let at = DateTime::from_timestamp(1_796_421_600, 0).unwrap();
    assert_eq!(
        clear_session_cookie(at),
        "token=\"\"; expires=Fri, 04 Dec 2026 22:00:00 GMT; Max-Age=0; Path=/; SameSite=lax"
    );
}
