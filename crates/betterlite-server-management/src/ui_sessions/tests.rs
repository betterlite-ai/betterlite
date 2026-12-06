#![cfg(test)]

mod decode;
mod fakes;
mod logout;
mod password;
mod ports;
mod postgres_support;
mod revoke;

use std::sync::{Arc, Mutex};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::postgres_store::session::PostgresStore;

use crate::ui_sessions::error::UiSessionError;
use crate::ui_sessions::logout::{Logout, logout};
use crate::ui_sessions::ports::{UiSessionRows as _, UserPasswords as _};
use crate::ui_sessions::postgres::PostgresUiSessions;
use crate::ui_sessions::revoke::{Revocation, revoke_ui_session_keys};
use fakes::{CALLER_TOKEN, FakeEviction, OTHER_TEAM, UI_TEAM};
use postgres_support::{
    CLEAR_FAILURES, COUNT_ARCHIVED, DELETE_SESSION, INJECTED_FAILURE, INSERT_FAILURE,
    INSERT_SESSION, INSERT_USER, PostgresHarness, RENAME_SESSIONS_AWAY, RENAME_SESSIONS_BACK,
    SELECT_ARCHIVED_TOKENS, SELECT_PASSWORD, SELECT_TOKENS,
};

const SESSION_METADATA: &str = r#"{"login_method": "username_password"}"#;

struct World {
    harness: PostgresHarness,
    sessions: PostgresUiSessions,
    caller: UserAPIKeyAuth,
    eviction: FakeEviction,
}

impl World {
    async fn open() -> Self {
        let harness = PostgresHarness::open().await;
        harness
            .exec(INSERT_USER, &[&"u1", &Some("stored-hash")])
            .await;
        harness
            .exec(INSERT_USER, &[&"no-password", &None::<&str>])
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
        Self {
            harness,
            sessions: PostgresUiSessions { store },
            caller: fakes::caller(UI_TEAM, Some("u1"), Some(CALLER_TOKEN)),
            eviction: FakeEviction::default(),
        }
    }

    fn revocation(&self) -> Revocation<'_> {
        Revocation {
            sessions: Some(&self.sessions),
            archive: Some(&self.sessions),
            eviction: Some(&self.eviction),
        }
    }
}

// The check names this exact test, so every stage below runs inside it and each stage stays short.
#[tokio::test]
async fn postgres_rows_and_failures() {
    let world = World::open().await;
    check_stored_password(&world).await;
    check_password_write(&world).await;
    check_session_reads(&world).await;
    missing_database_is_not_an_outage().await;
    revoke_keeps_caller(&world).await;
    failed_revocation(&world, FailureStage::Archive).await;
    failed_revocation(&world, FailureStage::Delete).await;
    failed_revocation(&world, FailureStage::Read).await;
    failed_revocation(&world, FailureStage::Cache).await;
    logout_flow(&world).await;
    logout_archive_failure(&world).await;
    logout_delete_failure(&world).await;
    logout_non_ui_denied(&world).await;
    logout_cache_failure(&world).await;
    failure_classification(&world).await;
    archive_outage_keeps_projection(&world).await;
    let World { harness, .. } = world;
    harness.close().await;
}

async fn check_stored_password(world: &World) {
    let sessions = &world.sessions;
    assert_eq!(
        sessions.stored_password("u1").await.unwrap(),
        Some("stored-hash".to_owned())
    );
    assert!(sessions.stored_password("missing").await.unwrap().is_none());
    assert!(
        sessions
            .stored_password("no-password")
            .await
            .unwrap()
            .is_none(),
        "a row with no password reads as an unset password, not a store failure"
    );
}

async fn check_password_write(world: &World) {
    world
        .sessions
        .write_password("u1", "fresh-hash")
        .await
        .unwrap();
    assert_eq!(
        world.harness.row(SELECT_PASSWORD, &[&"u1"]).await,
        (
            "fresh-hash".to_owned(),
            "false".to_owned(),
            "null".to_owned()
        )
    );
}

async fn check_session_reads(world: &World) {
    let sessions = &world.sessions;
    let rows = sessions.sessions_for_user("u1").await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(sessions.find_session(CALLER_TOKEN).await.unwrap().is_some());
    assert!(sessions.find_session("absent").await.unwrap().is_none());
}

// A store with no pool answers a plain 500: B731 reserves the 503 projection for a driver outage.
async fn missing_database_is_not_an_outage() {
    let disconnected = PostgresUiSessions {
        store: Arc::new(PostgresStore { pool: None }),
    };
    let error = disconnected.stored_password("u1").await.unwrap_err();
    assert_eq!(error.status_code(), 500);
    assert!(error.unavailable().is_none());
}

async fn revoke_keeps_caller(world: &World) {
    let revocation = world.revocation();
    let revoked =
        revoke_ui_session_keys(&revocation, &world.caller, "u1", Some(CALLER_TOKEN), None).await;
    assert_eq!(revoked, 1);
    assert_eq!(world.harness.count(COUNT_ARCHIVED).await, 1);
    assert_eq!(world.harness.text(SELECT_ARCHIVED_TOKENS).await, "other");
    assert_eq!(
        world.harness.text(SELECT_TOKENS).await,
        format!("{CALLER_TOKEN},other-team")
    );
    assert_eq!(*world.eviction.evicted.lock().unwrap(), ["other"]);
}

#[derive(Clone, Copy)]
enum FailureStage {
    Archive,
    Delete,
    Read,
    Cache,
}

// Each failing revocation stage answers zero, leaves the stages before it done and evicts nothing.
async fn failed_revocation(world: &World, stage: FailureStage) {
    let failing = FakeEviction {
        evicted: Mutex::new(Vec::new()),
        fail: true,
    };
    let eviction = if matches!(stage, FailureStage::Cache) {
        &failing
    } else {
        &world.eviction
    };
    prepare_stage(world, stage).await;
    let revocation = Revocation {
        sessions: Some(&world.sessions),
        archive: Some(&world.sessions),
        eviction: Some(eviction),
    };
    assert_eq!(
        revoke_ui_session_keys(&revocation, &world.caller, "u1", Some(CALLER_TOKEN), None).await,
        0
    );
    finish_stage(world, stage).await;
}

async fn prepare_stage(world: &World, stage: FailureStage) {
    match stage {
        FailureStage::Archive => {
            insert_session(&world.harness, "second").await;
            world
                .harness
                .exec(INSERT_FAILURE, &[&"archive", &INJECTED_FAILURE, &false])
                .await;
        }
        FailureStage::Delete => {
            world
                .harness
                .exec(INSERT_FAILURE, &[&"delete", &INJECTED_FAILURE, &false])
                .await;
        }
        FailureStage::Read => {
            world.harness.exec(RENAME_SESSIONS_AWAY, &[]).await;
            let error = world.sessions.sessions_for_user("u1").await.unwrap_err();
            assert_eq!(
                error.status_code(),
                500,
                "a missing table is a data error, not a transport outage"
            );
            assert!(error.unavailable().is_none());
        }
        FailureStage::Cache => {}
    }
}

async fn finish_stage(world: &World, stage: FailureStage) {
    match stage {
        FailureStage::Read => world.harness.exec(RENAME_SESSIONS_BACK, &[]).await,
        FailureStage::Archive | FailureStage::Delete => {
            world.harness.exec(CLEAR_FAILURES, &[]).await;
        }
        FailureStage::Cache => {}
    }
    let archived = match stage {
        FailureStage::Archive => 1,
        FailureStage::Delete | FailureStage::Read => 2,
        FailureStage::Cache => 3,
    };
    assert_eq!(world.harness.count(COUNT_ARCHIVED).await, archived);
    if !matches!(stage, FailureStage::Read) {
        assert_eq!(
            world.harness.text(SELECT_TOKENS).await.contains("second"),
            !matches!(stage, FailureStage::Cache)
        );
    }
    assert!(
        !world
            .eviction
            .evicted
            .lock()
            .unwrap()
            .contains(&"second".to_owned())
    );
}

async fn insert_session(harness: &PostgresHarness, token: &str) {
    harness
        .exec(
            INSERT_SESSION,
            &[&token, &"u1", &UI_TEAM, &SESSION_METADATA],
        )
        .await;
}

async fn logout_flow(world: &World) {
    world
        .harness
        .exec(
            INSERT_SESSION,
            &[&"logout", &"u1", &UI_TEAM, &SESSION_METADATA],
        )
        .await;
    let caller = fakes::caller(UI_TEAM, Some("u1"), Some("logout"));
    let closing = Logout {
        sessions: Some(&world.sessions),
        archive: Some(&world.sessions),
        eviction: Some(&world.eviction),
    };
    let outcome = logout(&closing, &caller).await.unwrap();
    assert_eq!(outcome.message, "Session revoked.");
    assert!(outcome.revoked);
    assert_eq!(world.harness.count(COUNT_ARCHIVED).await, 4);
    assert!(!world.harness.text(SELECT_TOKENS).await.contains("logout"));
    world.eviction.evicted.lock().unwrap().clear();
    let again = logout(&closing, &caller).await.unwrap();
    assert_eq!(again.message, "Session already revoked.");
    assert!(!again.revoked);
    assert_eq!(*world.eviction.evicted.lock().unwrap(), ["logout"]);
}

// The stage's own work runs before the injected failure: the archive insert, the delete, or the cache eviction.
async fn failing_logout(
    world: &World,
    token: &str,
    table: Option<&str>,
    fail_eviction: bool,
) -> UiSessionError {
    let caller = fakes::caller(UI_TEAM, Some("u1"), Some(token));
    let failing_cache = FakeEviction {
        fail: true,
        // ast-grep-ignore: no-default-struct-update - the fixture names only the field this case reads
        ..FakeEviction::default()
    };
    let eviction: &FakeEviction = if fail_eviction {
        &failing_cache
    } else {
        &world.eviction
    };
    let closing = Logout {
        sessions: Some(&world.sessions),
        archive: Some(&world.sessions),
        eviction: Some(eviction),
    };
    if let Some(name) = table {
        world
            .harness
            .exec(INSERT_FAILURE, &[&name, &INJECTED_FAILURE, &false])
            .await;
    }
    let error = logout(&closing, &caller).await.unwrap_err();
    world.harness.exec(CLEAR_FAILURES, &[]).await;
    error
}

async fn logout_archive_failure(world: &World) {
    insert_session(&world.harness, "logout2").await;
    let archived_before = world.harness.count(COUNT_ARCHIVED).await;
    let error = failing_logout(world, "logout2", Some("archive"), false).await;
    assert_eq!(error.status_code(), 500);
    assert_eq!(world.harness.count(COUNT_ARCHIVED).await, archived_before);
    assert!(world.harness.text(SELECT_TOKENS).await.contains("logout2"));
}

async fn logout_delete_failure(world: &World) {
    let error = failing_logout(world, "logout2", Some("delete"), false).await;
    assert!(
        error.unavailable().is_none(),
        "the archive round trip failed at the delete stage"
    );
    assert_eq!(world.harness.count(COUNT_ARCHIVED).await, 5);
    let tokens = world.harness.text(SELECT_TOKENS).await;
    assert!(
        tokens.contains("logout2"),
        "the live row survives a failed delete"
    );
}

async fn logout_non_ui_denied(world: &World) {
    let closing = Logout {
        sessions: Some(&world.sessions),
        archive: Some(&world.sessions),
        eviction: Some(&world.eviction),
    };
    let non_ui = fakes::caller(OTHER_TEAM, Some("u1"), Some("logout2"));
    assert!(matches!(
        logout(&closing, &non_ui).await.unwrap_err(),
        UiSessionError::NotUiSession
    ));
    assert_eq!(world.harness.count(COUNT_ARCHIVED).await, 5);
}

async fn logout_cache_failure(world: &World) {
    insert_session(&world.harness, "logout3").await;
    let error = failing_logout(world, "logout3", None, true).await;
    assert!(matches!(error, UiSessionError::Store(_)));
    let archived = world.harness.count(COUNT_ARCHIVED).await;
    let tokens = world.harness.text(SELECT_TOKENS).await;
    assert_eq!(archived, 6);
    assert!(!tokens.contains("logout3"));
}

// LiteLLM's is_database_service_unavailable_error: a native transport SQLSTATE, an outage word in the server message or the stale prepared plan is the 503; a missing table stays a 500.
async fn failure_classification(world: &World) {
    insert_session(&world.harness, "outage").await;
    delete_failure_is_an_outage(world, "connection failure", true).await;
    delete_failure_is_an_outage(world, "connection closed", false).await;
    delete_failure_is_an_outage(world, "cached plan must not change result type", false).await;
    world.harness.exec(DELETE_SESSION, &[&"outage"]).await;
}

async fn delete_failure_is_an_outage(world: &World, message: &str, connection_failure: bool) {
    world
        .harness
        .exec(INSERT_FAILURE, &[&"delete", &message, &connection_failure])
        .await;
    let error = world
        .sessions
        .delete_sessions(&["outage".to_owned()])
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 503, "{message} is a database outage");
    assert!(
        error.unavailable().is_some(),
        "{message} keeps B731's projection"
    );
    world.harness.exec(CLEAR_FAILURES, &[]).await;
}

// A failing archive insert carries the same outage classification as the read and delete stages around it.
async fn archive_outage_keeps_projection(world: &World) {
    insert_session(&world.harness, "archive-outage").await;
    let caller = fakes::caller(UI_TEAM, Some("u1"), Some("archive-outage"));
    let closing = Logout {
        sessions: Some(&world.sessions),
        archive: Some(&world.sessions),
        eviction: Some(&world.eviction),
    };
    world
        .harness
        .exec(INSERT_FAILURE, &[&"archive", &"connection failure", &true])
        .await;
    let error = logout(&closing, &caller).await.unwrap_err();
    assert_eq!(error.status_code(), 503);
    assert!(error.unavailable().is_some());
    world.harness.exec(CLEAR_FAILURES, &[]).await;
}
