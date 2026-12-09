#![cfg(test)]

mod database;
mod support;

use std::fs;
use std::sync::{Arc, Mutex};

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use rstest::rstest;
use secrecy::SecretString;
use tempfile::NamedTempFile;
use tracing::subscriber::{DefaultGuard, set_default};

use self::support::{
    EventLog, NoopSpend, NoopTransport, RecordingCache, RecordingEviction, ScriptedRows, key_row,
    lock,
};
use super::error::ScimKeyBlockError;
use super::ports::{AuthStoreKeyEviction, ScimKeyEviction as _};
use super::{SCIM_BLOCKED_METADATA_KEY, key_was_scim_blocked, set_user_keys_blocked};

fn payload(json: &str) -> Payload {
    serde_json::from_str(json).unwrap()
}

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

#[rstest]
#[case::absent(None, false)]
#[case::empty_metadata(Some("{}"), false)]
#[case::false_marker(Some(r#"{"scim_blocked": false}"#), false)]
#[case::string_true(Some(r#"{"scim_blocked": "true"}"#), false)]
#[case::number_one(Some(r#"{"scim_blocked": 1}"#), false)]
#[case::list_marker(Some(r#"{"scim_blocked": [true]}"#), false)]
#[case::object_marker(Some(r#"{"scim_blocked": {"enabled": true}}"#), false)]
#[case::true_marker(Some(r#"{"scim_blocked": true}"#), true)]
fn only_the_boolean_true_marker_counts(#[case] metadata: Option<&str>, #[case] expected: bool) {
    let value = metadata.map(payload);
    assert_eq!(key_was_scim_blocked(value.as_ref()), expected);
}

#[tokio::test]
async fn blocking_tags_every_unblocked_key_and_evicts_only_after_all_writes() {
    let log = EventLog::default();
    let rows = ScriptedRows {
        log: log.clone(),
        candidates: vec![
            key_row(r#"{"token": "key-a", "user_id": "test-user-a", "metadata": {}}"#),
            key_row(
                r#"{"token": "key-b", "user_id": "test-user-a", "blocked": false, "metadata": {"owner": "ops"}}"#,
            ),
        ],
        fail_on: Vec::new(),
        read_fails: false,
        writes: Mutex::new(Vec::new()),
    };
    let eviction = RecordingEviction { log: log.clone() };
    let affected = set_user_keys_blocked(&rows, &eviction, "test-user-a", true)
        .await
        .unwrap();
    assert_eq!(affected, 2);
    let writes = lock(&rows.writes);
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0].token, "key-a");
    assert!(writes[0].blocked);
    assert_eq!(
        writes[0].metadata.0.get(SCIM_BLOCKED_METADATA_KEY),
        Some(&JsonData::Bool(true))
    );
    assert_eq!(
        writes[1].metadata.0.get("owner"),
        Some(&JsonData::String(String::from("ops")))
    );
    assert_eq!(
        log.events(),
        vec![
            String::from("read:true"),
            String::from("write:key-a"),
            String::from("write:key-b"),
            String::from("evict:key-a"),
            String::from("evict:key-b"),
        ]
    );
}

#[tokio::test]
async fn blocking_logs_the_flipped_key_count_for_the_user() {
    let (log, guard) = capture_logs();
    let rows = ScriptedRows {
        log: EventLog::default(),
        candidates: vec![
            key_row(r#"{"token": "key-a", "user_id": "test-user-a"}"#),
            key_row(r#"{"token": "key-b", "user_id": "test-user-a"}"#),
        ],
        fail_on: Vec::new(),
        read_fails: false,
        writes: Mutex::new(Vec::new()),
    };
    let eviction = RecordingEviction {
        log: EventLog::default(),
    };
    let affected = set_user_keys_blocked(&rows, &eviction, "test-user-a", true)
        .await
        .unwrap();
    assert_eq!(affected, 2);
    drop(guard);
    let output = fs::read_to_string(log.path()).unwrap();
    assert!(
        output.contains("SCIM: blocked 2 virtual key(s) for user_id=test-user-a"),
        "{output}"
    );
}

#[tokio::test]
async fn unblocking_flips_only_the_boolean_marker_and_strips_it() {
    let log = EventLog::default();
    let rows = ScriptedRows {
        log: log.clone(),
        candidates: vec![
            key_row(
                r#"{"token": "key-scim", "user_id": "test-user-a", "blocked": true, "metadata": {"scim_blocked": true, "owner": "ops"}}"#,
            ),
            key_row(
                r#"{"token": "key-text", "user_id": "test-user-a", "blocked": true, "metadata": {"scim_blocked": "true"}}"#,
            ),
            key_row(
                r#"{"token": "key-manual", "user_id": "test-user-a", "blocked": true, "metadata": {"reason": "admin"}}"#,
            ),
        ],
        fail_on: Vec::new(),
        read_fails: false,
        writes: Mutex::new(Vec::new()),
    };
    let eviction = RecordingEviction { log: log.clone() };
    let affected = set_user_keys_blocked(&rows, &eviction, "test-user-a", false)
        .await
        .unwrap();
    assert_eq!(affected, 1);
    let writes = lock(&rows.writes);
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].token, "key-scim");
    assert!(!writes[0].blocked);
    assert_eq!(
        writes[0].metadata.0.get("owner"),
        Some(&JsonData::String(String::from("ops")))
    );
    assert!(!writes[0].metadata.0.contains_key(SCIM_BLOCKED_METADATA_KEY));
    drop(writes);
    assert_eq!(
        log.events(),
        vec![
            String::from("read:false"),
            String::from("write:key-scim"),
            String::from("evict:key-scim"),
        ]
    );
}

#[tokio::test]
async fn no_candidates_write_and_evict_nothing() {
    let log = EventLog::default();
    let rows = ScriptedRows {
        log: log.clone(),
        candidates: Vec::new(),
        fail_on: Vec::new(),
        read_fails: false,
        writes: Mutex::new(Vec::new()),
    };
    let eviction = RecordingEviction { log: log.clone() };
    let affected = set_user_keys_blocked(&rows, &eviction, "test-user-a", true)
        .await
        .unwrap();
    assert_eq!(affected, 0);
    assert!(lock(&rows.writes).is_empty());
    assert_eq!(log.events(), vec![String::from("read:true")]);
}

#[tokio::test]
async fn a_row_without_a_token_fails_before_any_write() {
    let log = EventLog::default();
    let rows = ScriptedRows {
        log: log.clone(),
        candidates: vec![
            key_row(r#"{"token": "key-a", "user_id": "test-user-a"}"#),
            key_row(r#"{"user_id": "test-user-a"}"#),
        ],
        fail_on: Vec::new(),
        read_fails: false,
        writes: Mutex::new(Vec::new()),
    };
    let eviction = RecordingEviction { log: log.clone() };
    let error = set_user_keys_blocked(&rows, &eviction, "test-user-a", true)
        .await
        .unwrap_err();
    assert!(matches!(error, ScimKeyBlockError::MissingToken));
    assert!(lock(&rows.writes).is_empty());
    assert_eq!(log.events(), vec![String::from("read:true")]);
}

#[tokio::test]
async fn a_failed_write_keeps_the_rows_before_it_and_evicts_nothing() {
    let log = EventLog::default();
    let rows = ScriptedRows {
        log: log.clone(),
        candidates: vec![
            key_row(r#"{"token": "key-a", "user_id": "test-user-a"}"#),
            key_row(r#"{"token": "key-b", "user_id": "test-user-a"}"#),
        ],
        fail_on: vec![String::from("key-b")],
        read_fails: false,
        writes: Mutex::new(Vec::new()),
    };
    let eviction = RecordingEviction { log: log.clone() };
    let error = set_user_keys_blocked(&rows, &eviction, "test-user-a", true)
        .await
        .unwrap_err();
    assert!(matches!(error, ScimKeyBlockError::Write(_)));
    let writes = lock(&rows.writes);
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].token, "key-a");
    assert!(writes[0].blocked);
    drop(writes);
    assert_eq!(
        log.events(),
        vec![
            String::from("read:true"),
            String::from("write:key-a"),
            String::from("write:key-b"),
        ]
    );
}

#[tokio::test]
async fn the_auth_store_eviction_deletes_the_hashed_token_from_the_cache() {
    let cache = RecordingCache::default();
    let invalidation = AuthInvalidation {
        auth: Arc::new(cache.clone()),
        usage: None,
        spend: Arc::new(NoopSpend),
        transport: Arc::new(NoopTransport),
        clock: Arc::new(SystemClock),
        access_group_ttl: 0.0,
    };
    let eviction = AuthStoreKeyEviction {
        invalidation: &invalidation,
    };
    eviction
        .evict_key_object(&SecretString::from("hashed-key"))
        .await;
    assert_eq!(cache.deleted(), vec![String::from("hashed-key")]);
}

#[tokio::test]
async fn an_unreadable_key_table_writes_nothing() {
    let log = EventLog::default();
    let rows = ScriptedRows {
        log: log.clone(),
        candidates: Vec::new(),
        fail_on: Vec::new(),
        read_fails: true,
        writes: Mutex::new(Vec::new()),
    };
    let eviction = RecordingEviction { log: log.clone() };
    let error = set_user_keys_blocked(&rows, &eviction, "test-user-a", true)
        .await
        .unwrap_err();
    assert!(matches!(error, ScimKeyBlockError::Read(_)));
    assert!(lock(&rows.writes).is_empty());
    assert!(log.events().is_empty());
}
