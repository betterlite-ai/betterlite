#![cfg(test)]

mod lock;
mod postgres;
mod support;

use betterlite_auth::user_roles::UserRole;
use chrono::Utc;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use self::support::{
    DeletionFault, Harness, INTERNAL, JOB, LockSetup, capture_logs, data, guard, now, row,
};
use crate::ui_session_cleanup::count::{CountError, deleted_token_count};
use crate::ui_session_cleanup::error::CleanupError;
use crate::ui_session_cleanup::ports::{CleanupClock, SystemCleanupClock};

fn count(tokens: &[&str], response: &str) -> Result<i64, CountError> {
    let owned: Vec<String> = tokens.iter().map(|token| (*token).to_owned()).collect();
    deleted_token_count(&owned, &data(response))
}

#[rstest]
#[case::absent(LockSetup::Absent)]
#[case::no_cache(LockSetup::NoCache)]
#[tokio::test]
async fn cleanup_without_distributed_lock(#[case] setup: LockSetup) {
    let mut harness = Harness::default();
    harness.lock = setup;
    assert_eq!(harness.cleanup().await.unwrap(), 1);
    assert_eq!(
        harness.journal(),
        vec!["query".to_owned(), "delete".to_owned(), "hook".to_owned()]
    );
}

#[rstest]
#[case::denied_false(LockSetup::DeniedFalse)]
#[case::denied_null(LockSetup::DeniedNull)]
#[tokio::test]
async fn cleanup_lock_denied(#[case] setup: LockSetup) {
    let (log, _guard) = capture_logs();
    let mut harness = Harness::default();
    harness.lock = setup;
    assert_eq!(harness.cleanup().await.unwrap(), 0);
    assert_eq!(harness.journal(), vec![format!("acquire:{JOB}")]);
    let record = guard(&harness.record);
    assert!(record.queries.is_empty());
    assert!(record.deletions.is_empty());
    drop(record);
    let contents = log.contents();
    assert!(contents.contains("DEBUG"), "{contents}");
    assert!(contents.contains("skipping this cycle"), "{contents}");
}

#[tokio::test]
async fn cleanup_logs_start_and_deleted() {
    let (log, _guard) = capture_logs();
    let mut harness = Harness::default();
    assert_eq!(harness.cleanup().await.unwrap(), 1);
    let contents = log.contents();
    assert!(
        contents.contains("Starting expired UI session key cleanup"),
        "{contents}"
    );
    assert!(
        contents.contains("Deleted expired UI session key(s)") && contents.contains("count=1"),
        "{contents}"
    );
}

#[tokio::test]
async fn cleanup_lock_key() {
    let mut harness = Harness::default();
    harness.lock = LockSetup::Acquired;
    assert_eq!(harness.cleanup().await.unwrap(), 1);
    assert_eq!(
        harness.journal(),
        vec![
            format!("acquire:{JOB}"),
            "query".to_owned(),
            "delete".to_owned(),
            "hook".to_owned(),
            format!("release:{JOB}"),
        ]
    );
}

#[tokio::test]
async fn cleanup_release_on_all_exits() {
    release_after_success().await;
    release_after_empty_rows().await;
    release_after_raced_delete().await;
    release_after_hook_failure().await;
}

async fn release_after_success() {
    let mut harness = Harness::default();
    harness.lock = LockSetup::Acquired;
    assert_eq!(harness.cleanup().await.unwrap(), 1);
    assert_eq!(harness.journal().last(), Some(&format!("release:{JOB}")));
}

async fn release_after_empty_rows() {
    let mut harness = Harness::default();
    harness.lock = LockSetup::Acquired;
    harness.rows = Vec::new();
    assert_eq!(harness.cleanup().await.unwrap(), 0);
    assert_eq!(harness.journal().last(), Some(&format!("release:{JOB}")));
}

async fn release_after_raced_delete() {
    let mut harness = Harness::default();
    harness.lock = LockSetup::Acquired;
    harness.deletion_fault = Some(DeletionFault::Raced);
    assert_eq!(harness.cleanup().await.unwrap(), 0);
    assert_eq!(
        harness.journal(),
        vec![
            format!("acquire:{JOB}"),
            "query".to_owned(),
            "delete".to_owned(),
            format!("release:{JOB}"),
        ]
    );
}

async fn release_after_hook_failure() {
    let mut harness = Harness::default();
    harness.lock = LockSetup::Acquired;
    harness.hook_fails = true;
    assert_eq!(harness.cleanup().await.unwrap(), 0);
    assert_eq!(harness.journal().last(), Some(&format!("release:{JOB}")));
}

#[test]
fn system_clock_reads_utc_now() {
    let clock = SystemCleanupClock;
    let before = Utc::now();
    let now = clock.now();
    let after = Utc::now();
    assert!(before <= now && now <= after);
}

#[tokio::test]
async fn cleanup_release_skipped_when_cache_is_gone() {
    let mut harness = Harness::default();
    harness.lock = LockSetup::CacheVanishes;
    assert_eq!(harness.cleanup().await.unwrap(), 1);
    let journal = harness.journal();
    assert!(journal.contains(&format!("acquire:{JOB}")));
    assert!(!journal.iter().any(|entry| entry.starts_with("release:")));
}

#[tokio::test]
async fn cleanup_release_failure_propagates() {
    let mut success = Harness::default();
    success.lock = LockSetup::ReleaseFails;
    let error = success.cleanup().await.unwrap_err();
    assert!(matches!(error, CleanupError::Release(_)));
    assert_eq!(success.journal().last(), Some(&format!("release:{JOB}")));

    let mut body_failed = Harness::default();
    body_failed.lock = LockSetup::ReleaseFails;
    body_failed.hook_fails = true;
    let error = body_failed.cleanup().await.unwrap_err();
    assert!(matches!(error, CleanupError::Release(_)));
}

#[rstest]
#[case::two(2)]
#[case::zero(0)]
#[case::negative(-1)]
#[tokio::test]
async fn cleanup_batch_take(#[case] batch_size: i64) {
    let mut harness = Harness::default();
    harness.batch_size = batch_size;
    harness.rows = Vec::new();
    assert_eq!(harness.cleanup().await.unwrap(), 0);
    let record = guard(&harness.record);
    let query = &record.queries[0];
    assert_eq!(query.take, batch_size);
    assert_eq!(query.team_id, "litellm-dashboard");
    assert_eq!(query.before, now());
}

#[tokio::test]
async fn cleanup_empty_or_null_tokens() {
    let mut empty = Harness::default();
    empty.rows = Vec::new();
    assert_eq!(empty.cleanup().await.unwrap(), 0);
    assert_eq!(empty.journal(), vec!["query".to_owned()]);
    assert!(guard(&empty.record).deletions.is_empty());

    let mut null_tokens = Harness::default();
    null_tokens.rows = vec![row(None), row(None)];
    assert_eq!(null_tokens.cleanup().await.unwrap(), 0);
    assert_eq!(null_tokens.journal(), vec!["query".to_owned()]);
    let record = guard(&null_tokens.record);
    assert!(record.deletions.is_empty());
    assert!(record.hooks.is_empty());
}

#[tokio::test]
async fn cleanup_empty_token_retained() {
    let mut harness = Harness::default();
    harness.rows = vec![row(Some(""))];
    assert_eq!(harness.cleanup().await.unwrap(), 1);
    let record = guard(&harness.record);
    assert_eq!(record.deletions[0].tokens, vec![String::new()]);
}

#[tokio::test]
async fn cleanup_internal_identity() {
    let mut harness = Harness::default();
    harness.lock = LockSetup::Acquired;
    harness.response = data(r#"{"deleted_keys": ["session-token"]}"#);
    assert_eq!(harness.cleanup().await.unwrap(), 1);
    let record = guard(&harness.record);
    let deletion = &record.deletions[0];
    assert_eq!(deletion.caller.user_id.as_deref(), Some("system"));
    assert!(
        deletion
            .caller
            .api_key
            .as_ref()
            .is_some_and(|value| value.expose_secret() == INTERNAL)
    );
    assert!(
        deletion
            .caller
            .token
            .as_ref()
            .is_some_and(|value| value.expose_secret() == INTERNAL)
    );
    assert_eq!(deletion.caller.user_role, Some(UserRole::ProxyAdmin));
    assert_eq!(deletion.changed_by.as_deref(), Some(INTERNAL));
    let hook = &record.hooks[0];
    assert_eq!(hook.caller.user_id.as_deref(), Some("system"));
    assert!(
        hook.caller
            .api_key
            .as_ref()
            .is_some_and(|value| value.expose_secret() == INTERNAL)
    );
    assert_eq!(hook.caller.user_role, Some(UserRole::ProxyAdmin));
    assert_eq!(hook.request.keys, Some(vec!["session-token".to_owned()]));
    assert_eq!(hook.changed_by.as_deref(), Some(INTERNAL));
}

#[tokio::test]
async fn cleanup_delete_before_hook() {
    let mut harness = Harness::default();
    harness.deletion_rows = vec![row(Some("session-token"))];
    harness.response = data(r#"{"deleted_keys": {"deleted_keys": 1}, "failed_tokens": []}"#);
    assert_eq!(harness.cleanup().await.unwrap(), 1);
    assert_eq!(
        harness.journal(),
        vec!["query".to_owned(), "delete".to_owned(), "hook".to_owned()]
    );
    let record = guard(&harness.record);
    let hook = &record.hooks[0];
    assert_eq!(hook.request.keys, Some(vec!["session-token".to_owned()]));
    assert_eq!(hook.rows.len(), 1);
    assert!(
        hook.rows[0]
            .token
            .as_ref()
            .is_some_and(|value| value.expose_secret() == "session-token")
    );
    assert_eq!(hook.response, harness.response);
}

#[tokio::test]
async fn cleanup_hook_null_response_becomes_empty_object() {
    let mut harness = Harness::default();
    assert_eq!(harness.cleanup().await.unwrap(), 1);
    let record = guard(&harness.record);
    assert_eq!(record.hooks[0].response, data("{}"));
}

#[tokio::test]
async fn cleanup_non_object_response_reaches_hook_unchanged() {
    let mut harness = Harness::default();
    harness.response = data("[]");
    assert_eq!(harness.cleanup().await.unwrap(), 0);
    let record = guard(&harness.record);
    assert_eq!(record.hooks[0].response, data("[]"));
}

#[tokio::test]
async fn cleanup_hook_failure_keeps_deleted_rows() {
    let mut harness = Harness::default();
    harness.rows = vec![row(Some("session-a")), row(Some("session-b"))];
    harness.deletion_rows = harness.rows.clone();
    harness.response = data(r#"{"deleted_keys": 2}"#);
    harness.hook_fails = true;
    assert_eq!(harness.cleanup().await.unwrap(), 0);
    assert_eq!(
        harness.journal(),
        vec!["query".to_owned(), "delete".to_owned(), "hook".to_owned()]
    );
    let record = guard(&harness.record);
    assert_eq!(record.deletions[0].tokens.len(), 2);
    assert_eq!(record.hooks.len(), 1);
}

#[tokio::test]
async fn cleanup_raced_delete_404() {
    let (log, _guard) = capture_logs();
    let mut harness = Harness::default();
    harness.lock = LockSetup::Acquired;
    harness.deletion_fault = Some(DeletionFault::Raced);
    assert_eq!(harness.cleanup().await.unwrap(), 0);
    assert_eq!(
        harness.journal(),
        vec![
            format!("acquire:{JOB}"),
            "query".to_owned(),
            "delete".to_owned(),
            format!("release:{JOB}"),
        ]
    );
    assert!(guard(&harness.record).hooks.is_empty());
    let contents = log.contents();
    assert!(contents.contains("DEBUG"), "{contents}");
    assert!(contents.contains("already deleted"), "{contents}");
    assert!(!contents.contains("ERROR"), "{contents}");
}

#[tokio::test]
async fn cleanup_body_failure_error() {
    let (log, _guard) = capture_logs();
    let mut harness = Harness::default();
    harness.deletion_fault = Some(DeletionFault::Failed);
    assert_eq!(harness.cleanup().await.unwrap(), 0);
    let contents = log.contents();
    assert!(contents.contains("ERROR"), "{contents}");
    assert!(contents.contains("cleanup failed"), "{contents}");
    assert!(!contents.contains("already deleted"), "{contents}");
}

#[tokio::test]
async fn cleanup_rows_failure_error() {
    let (log, _guard) = capture_logs();
    let mut harness = Harness::default();
    harness.rows_fail = true;
    assert_eq!(harness.cleanup().await.unwrap(), 0);
    assert_eq!(harness.journal(), vec!["query".to_owned()]);
    let record = guard(&harness.record);
    assert!(record.deletions.is_empty());
    assert!(record.hooks.is_empty());
    drop(record);
    let contents = log.contents();
    assert!(contents.contains("ERROR"), "{contents}");
    assert!(contents.contains("query failed"), "{contents}");
}

#[rstest]
#[case::null_response("null", 3)]
#[case::deleted_keys_list(r#"{"deleted_keys": ["a", "b"]}"#, 2)]
#[case::deleted_keys_integer(r#"{"deleted_keys": 4}"#, 4)]
#[case::nested_integer(r#"{"deleted_keys": {"deleted_keys": 5}}"#, 5)]
#[case::nested_list(r#"{"deleted_keys": {"deleted_keys": ["a"]}}"#, 1)]
#[case::float_deleted_keys_falls_through(r#"{"deleted_keys": 2.5}"#, 3)]
#[case::string_deleted_keys_falls_through(r#"{"deleted_keys": "2"}"#, 3)]
#[case::huge_deleted_keys_falls_through(r#"{"deleted_keys": 10000000000000000000}"#, 3)]
#[case::missing_deleted_keys(r#"{"failed_tokens": []}"#, 3)]
#[case::failed_list(r#"{"failed_tokens": ["a", "b"]}"#, 1)]
fn cleanup_count_shapes(#[case] response: &str, #[case] expected: i64) {
    assert_eq!(count(&["a", "b", "c"], response).unwrap(), expected);
}

#[rstest]
#[case::true_is_one(r#"{"deleted_keys": true}"#, 1)]
#[case::false_is_zero(r#"{"deleted_keys": false}"#, 0)]
#[case::negative_is_verbatim(r#"{"deleted_keys": -2}"#, -2)]
#[case::nested_true(r#"{"deleted_keys": {"deleted_keys": true}}"#, 1)]
#[case::nested_false(r#"{"deleted_keys": {"deleted_keys": false}}"#, 0)]
#[case::nested_negative(r#"{"deleted_keys": {"deleted_keys": -3}}"#, -3)]
fn cleanup_count_bool_and_negative(#[case] response: &str, #[case] expected: i64) {
    assert_eq!(count(&["a"], response).unwrap(), expected);
}

#[rstest]
#[case::duplicates(r#"{"failed_tokens": ["a", "b", "a"]}"#, 1)]
#[case::string_counts_characters(r#"{"failed_tokens": "aba"}"#, 1)]
#[case::object_counts_keys(r#"{"failed_tokens": {"a": 1, "b": 2}}"#, 1)]
#[case::clamped_at_zero(r#"{"failed_tokens": ["a", "b", "c", "d"]}"#, 0)]
#[case::empty_list_falls_back(r#"{"failed_tokens": []}"#, 3)]
#[case::zero_falls_back(r#"{"failed_tokens": 0}"#, 3)]
#[case::empty_string_falls_back(r#"{"failed_tokens": ""}"#, 3)]
#[case::null_falls_back(r#"{"failed_tokens": null}"#, 3)]
#[case::bool_and_int_collapse(r#"{"failed_tokens": [true, 1]}"#, 2)]
#[case::int_and_float_collapse(r#"{"failed_tokens": [1, 1.0]}"#, 2)]
#[case::exponent_collapse(r#"{"failed_tokens": [100, 1e2]}"#, 2)]
#[case::negative_zero_collapse(r#"{"failed_tokens": [0, -0.0, false]}"#, 2)]
#[case::fractional_stays_distinct(r#"{"failed_tokens": [1.5, 1]}"#, 1)]
#[case::fractional_does_not_round_to_an_integer(r#"{"failed_tokens": [1.5, 2]}"#, 1)]
#[case::huge_int_and_float_collapse(r#"{"failed_tokens": [10000000000000000000, 1e19]}"#, 2)]
#[case::huge_ints_stay_distinct(
    r#"{"failed_tokens": [10000000000000000000, 10000000000000000001]}"#,
    1
)]
fn cleanup_count_distinct_failures(#[case] response: &str, #[case] expected: i64) {
    assert_eq!(count(&["a", "b", "c"], response).unwrap(), expected);
}

#[rstest]
#[case::scalar_count(r#"{"failed_tokens": 5}"#)]
#[case::nested_list(r#"{"failed_tokens": [["a"]]}"#)]
#[case::nested_object(r#"{"failed_tokens": [{"a": 1}]}"#)]
fn cleanup_count_bad_failure_shape(#[case] response: &str) {
    assert!(
        matches!(
            count(&["a", "b"], response),
            Err(CountError::NotIterable | CountError::Unhashable)
        ),
        "{response}"
    );
}

#[rstest]
#[case::list("[]")]
#[case::string(r#""gone""#)]
#[case::number("7")]
#[tokio::test]
async fn cleanup_count_bad_response_shape(#[case] response: &str) {
    assert!(
        matches!(count(&["a"], response), Err(CountError::Response)),
        "{response}"
    );
    let (log, _guard) = capture_logs();
    let mut harness = Harness::default();
    harness.response = data(response);
    assert_eq!(harness.cleanup().await.unwrap(), 0);
    let contents = log.contents();
    assert!(contents.contains("ERROR"), "{contents}");
}

#[tokio::test]
async fn cleanup_expiry_boundary() {
    Box::pin(postgres::cleanup_expiry_boundary()).await;
}

#[tokio::test]
async fn postgres_cleanup_effects() {
    Box::pin(postgres::postgres_cleanup_effects()).await;
}
