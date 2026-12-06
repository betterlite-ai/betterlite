use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use secrecy::ExposeSecret as _;
use serde_json::json;

use super::fakes::{
    CALLER_TOKEN, FakeArchive, FakeEviction, FakeRows, UI_TEAM, caller, session_row,
};
use crate::ui_sessions::revoke::{Revocation, revoke_ui_session_keys};

fn row(token: &str) -> LiteLLMVerificationToken {
    session_row(
        Some(token),
        "u1",
        UI_TEAM,
        &json!({"login_method": "username_password"}),
    )
}

#[tokio::test]
async fn revoke_without_db() {
    let archive = FakeArchive::default();
    let eviction = FakeEviction::default();
    let revocation = Revocation {
        sessions: None,
        archive: Some(&archive),
        eviction: Some(&eviction),
    };
    let caller = caller(UI_TEAM, Some("u1"), Some(CALLER_TOKEN));
    assert_eq!(
        revoke_ui_session_keys(&revocation, &caller, "u1", Some(CALLER_TOKEN), None).await,
        0
    );
    assert!(archive.archived.lock().unwrap().is_empty());
    assert!(eviction.evicted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn revoke_null_and_kept_tokens() {
    let rows = FakeRows {
        rows: vec![
            session_row(
                None,
                "u1",
                UI_TEAM,
                &json!({"login_method": "username_password"}),
            ),
            row(CALLER_TOKEN),
            row("other"),
        ],
        // ast-grep-ignore: no-default-struct-update - the fixture names only the fields this case reads
        ..FakeRows::default()
    };
    let archive = FakeArchive::default();
    let eviction = FakeEviction::default();
    let revocation = Revocation {
        sessions: Some(&rows),
        archive: Some(&archive),
        eviction: Some(&eviction),
    };
    let caller = caller(UI_TEAM, Some("u1"), Some(CALLER_TOKEN));
    assert_eq!(
        revoke_ui_session_keys(&revocation, &caller, "u1", Some(CALLER_TOKEN), None).await,
        1
    );
    assert_eq!(
        *archive.archived.lock().unwrap(),
        [vec!["other".to_owned()]]
    );
    assert_eq!(*eviction.evicted.lock().unwrap(), ["other".to_owned()]);
    assert_eq!(*rows.deleted.lock().unwrap(), ["other".to_owned()]);
}

#[tokio::test]
async fn revoke_selected_count() {
    let rows = FakeRows {
        rows: vec![row(CALLER_TOKEN), row("a"), row("b")],
        // ast-grep-ignore: no-default-struct-update - the fixture names only the fields this case reads
        ..FakeRows::default()
    };
    let archive = FakeArchive::default();
    let eviction = FakeEviction::default();
    let revocation = Revocation {
        sessions: Some(&rows),
        archive: Some(&archive),
        eviction: Some(&eviction),
    };
    let caller = caller(UI_TEAM, Some("u1"), Some(CALLER_TOKEN));
    assert_eq!(
        revoke_ui_session_keys(&revocation, &caller, "u1", Some(CALLER_TOKEN), None).await,
        2
    );
    assert_eq!(
        *rows.deleted.lock().unwrap(),
        ["a".to_owned(), "b".to_owned()]
    );
    let kept = rows.rows.iter().find(|entry| {
        entry
            .token
            .as_ref()
            .map(|token| token.expose_secret().as_str())
            == Some(CALLER_TOKEN)
    });
    assert!(kept.is_some());
}

#[tokio::test]
async fn revoke_archive_failure() {
    let rows = FakeRows {
        rows: vec![row(CALLER_TOKEN), row("other")],
        // ast-grep-ignore: no-default-struct-update - the fixture names only the fields this case reads
        ..FakeRows::default()
    };
    let archive = FakeArchive {
        fail: true,
        // ast-grep-ignore: no-default-struct-update - the fixture names only the field this case reads
        ..FakeArchive::default()
    };
    let eviction = FakeEviction::default();
    let revocation = Revocation {
        sessions: Some(&rows),
        archive: Some(&archive),
        eviction: Some(&eviction),
    };
    let caller = caller(UI_TEAM, Some("u1"), Some(CALLER_TOKEN));
    assert_eq!(
        revoke_ui_session_keys(&revocation, &caller, "u1", Some(CALLER_TOKEN), None).await,
        0
    );
    assert_eq!(archive.archived.lock().unwrap().len(), 1);
    assert!(rows.deleted.lock().unwrap().is_empty());
    assert!(eviction.evicted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn revoke_delete_failure_keeps_archive() {
    let rows = FakeRows {
        rows: vec![row(CALLER_TOKEN), row("other")],
        fail_delete: true,
        // ast-grep-ignore: no-default-struct-update - the fixture names only the fields this case reads
        ..FakeRows::default()
    };
    let archive = FakeArchive::default();
    let eviction = FakeEviction::default();
    let revocation = Revocation {
        sessions: Some(&rows),
        archive: Some(&archive),
        eviction: Some(&eviction),
    };
    let caller = caller(UI_TEAM, Some("u1"), Some(CALLER_TOKEN));
    assert_eq!(
        revoke_ui_session_keys(&revocation, &caller, "u1", Some(CALLER_TOKEN), None).await,
        0
    );
    assert_eq!(archive.archived.lock().unwrap().len(), 1);
    assert_eq!(*rows.deleted.lock().unwrap(), ["other".to_owned()]);
    assert!(eviction.evicted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn revoke_cache_failure_keeps_deletion() {
    let rows = FakeRows {
        rows: vec![row(CALLER_TOKEN), row("other")],
        // ast-grep-ignore: no-default-struct-update - the fixture names only the fields this case reads
        ..FakeRows::default()
    };
    let archive = FakeArchive::default();
    let eviction = FakeEviction {
        fail: true,
        // ast-grep-ignore: no-default-struct-update - the fixture names only the field this case reads
        ..FakeEviction::default()
    };
    let revocation = Revocation {
        sessions: Some(&rows),
        archive: Some(&archive),
        eviction: Some(&eviction),
    };
    let caller = caller(UI_TEAM, Some("u1"), Some(CALLER_TOKEN));
    assert_eq!(
        revoke_ui_session_keys(&revocation, &caller, "u1", Some(CALLER_TOKEN), None).await,
        0
    );
    assert_eq!(archive.archived.lock().unwrap().len(), 1);
    assert_eq!(*rows.deleted.lock().unwrap(), ["other".to_owned()]);
    assert_eq!(*eviction.evicted.lock().unwrap(), ["other".to_owned()]);
}
