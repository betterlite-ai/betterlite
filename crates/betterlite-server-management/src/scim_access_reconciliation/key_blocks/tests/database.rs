use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;

use super::super::error::ScimKeyBlockError;
use super::super::postgres::PostgresScimKeyRows;
use super::super::{SCIM_BLOCKED_METADATA_KEY, set_user_keys_blocked};
use super::support::{EventLog, RecordingEviction};
use crate::scim_access_reconciliation::tests::postgres_support::Harness;

// LiteLLM's Prisma model declares models String[], so every row it writes carries an array, never NULL
const INSERT_KEY: &str = r#"INSERT INTO "LiteLLM_VerificationToken" ("token", "user_id", "blocked", "metadata", "models") VALUES ($1, $2, $3, $4::text::jsonb, ARRAY[]::TEXT[])"#;
const SELECT_BLOCKED: &str =
    r#"SELECT "blocked" FROM "LiteLLM_VerificationToken" WHERE "token" = $1"#;
const SELECT_METADATA: &str =
    r#"SELECT "metadata"::TEXT FROM "LiteLLM_VerificationToken" WHERE "token" = $1"#;
const FAILURE_FUNCTION: &str =
    "CREATE OR REPLACE FUNCTION test_fail_key_update() RETURNS TRIGGER AS $$
BEGIN
    RAISE EXCEPTION 'injected failure at key update';
END;
$$ LANGUAGE plpgsql;";
const FAILURE_TRIGGER: &str = r#"CREATE TRIGGER test_fail_key BEFORE UPDATE ON "LiteLLM_VerificationToken" FOR EACH ROW WHEN (OLD."token" = 'key-b') EXECUTE FUNCTION test_fail_key_update()"#;

async fn seed_key(harness: &Harness, token: &str, blocked: Option<bool>, metadata: &str) {
    let user_id = "test-user-a";
    harness
        .exec(INSERT_KEY, &[&token, &user_id, &blocked, &metadata])
        .await;
}

async fn blocked_flag(harness: &Harness, token: &str) -> Option<bool> {
    harness.one(SELECT_BLOCKED, &[&token]).await
}

async fn metadata(harness: &Harness, token: &str) -> Payload {
    let text: String = harness.one(SELECT_METADATA, &[&token]).await;
    serde_json::from_str(&text).expect("the stored metadata decodes")
}

#[tokio::test]
async fn blocking_treats_null_as_unblocked_and_tags_every_key_it_flips() {
    let harness = Harness::open().await;
    seed_key(&harness, "key-false", Some(false), r#"{"owner": "ops"}"#).await;
    seed_key(&harness, "key-null", None, "{}").await;
    seed_key(&harness, "key-true", Some(true), r#"{"owner": "ops"}"#).await;
    let log = EventLog::default();
    let eviction = RecordingEviction { log: log.clone() };
    let rows = PostgresScimKeyRows {
        store: &harness.store,
    };
    let affected = set_user_keys_blocked(&rows, &eviction, "test-user-a", true)
        .await
        .expect("the block writes");
    assert_eq!(affected, 2);
    assert_eq!(
        log.events(),
        vec![
            String::from("evict:key-false"),
            String::from("evict:key-null"),
        ]
    );
    assert_eq!(blocked_flag(&harness, "key-false").await, Some(true));
    assert_eq!(blocked_flag(&harness, "key-null").await, Some(true));
    assert_eq!(blocked_flag(&harness, "key-true").await, Some(true));
    let flipped = metadata(&harness, "key-false").await;
    assert_eq!(
        flipped.0.get("owner"),
        Some(&JsonData::String(String::from("ops")))
    );
    assert_eq!(
        flipped.0.get(SCIM_BLOCKED_METADATA_KEY),
        Some(&JsonData::Bool(true))
    );
    let untouched = metadata(&harness, "key-true").await;
    assert_eq!(untouched.0.get(SCIM_BLOCKED_METADATA_KEY), None);
    harness.close().await;
}

#[tokio::test]
async fn unblocking_leaves_manually_blocked_keys_and_truthy_markers_alone() {
    let harness = Harness::open().await;
    seed_key(
        &harness,
        "key-scim",
        Some(true),
        r#"{"scim_blocked": true, "owner": "ops"}"#,
    )
    .await;
    seed_key(
        &harness,
        "key-text",
        Some(true),
        r#"{"scim_blocked": "true"}"#,
    )
    .await;
    seed_key(&harness, "key-manual", Some(true), r#"{"reason": "admin"}"#).await;
    let log = EventLog::default();
    let eviction = RecordingEviction { log: log.clone() };
    let rows = PostgresScimKeyRows {
        store: &harness.store,
    };
    let affected = set_user_keys_blocked(&rows, &eviction, "test-user-a", false)
        .await
        .expect("the unblock writes");
    assert_eq!(affected, 1);
    assert_eq!(log.events(), vec![String::from("evict:key-scim")]);
    assert_eq!(blocked_flag(&harness, "key-scim").await, Some(false));
    assert_eq!(blocked_flag(&harness, "key-text").await, Some(true));
    assert_eq!(blocked_flag(&harness, "key-manual").await, Some(true));
    let stripped = metadata(&harness, "key-scim").await;
    assert_eq!(
        stripped.0.get("owner"),
        Some(&JsonData::String(String::from("ops")))
    );
    assert_eq!(stripped.0.get(SCIM_BLOCKED_METADATA_KEY), None);
    harness.close().await;
}

#[tokio::test]
async fn a_failed_update_keeps_the_earlier_rows_changed_and_evicts_nothing() {
    let harness = Harness::open().await;
    harness.batch(FAILURE_FUNCTION).await;
    harness.batch(FAILURE_TRIGGER).await;
    seed_key(&harness, "key-a", None, "{}").await;
    seed_key(&harness, "key-b", Some(false), "{}").await;
    let log = EventLog::default();
    let eviction = RecordingEviction { log: log.clone() };
    let rows = PostgresScimKeyRows {
        store: &harness.store,
    };
    let error = set_user_keys_blocked(&rows, &eviction, "test-user-a", true)
        .await
        .expect_err("the second update fails");
    assert!(matches!(error, ScimKeyBlockError::Write(_)));
    assert_eq!(blocked_flag(&harness, "key-a").await, Some(true));
    assert_eq!(blocked_flag(&harness, "key-b").await, Some(false));
    assert!(log.events().is_empty());
    harness.close().await;
}
