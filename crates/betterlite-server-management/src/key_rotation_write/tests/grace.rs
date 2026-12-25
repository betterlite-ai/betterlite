#![cfg(test)]

use serde::Serialize;

use super::*;

async fn revoked_at<T>(fields: T, grace: &str) -> Option<DateTime<Utc>>
where
    T: Serialize,
{
    let run = Run::new().with_data(fields).with_grace(grace);
    let recorder = Recorder::default();
    run.run(&recorder).await.expect("the rotation succeeds");
    find_deprecated(&recorder).map(|call| call.revoke_at)
}

async fn revoked_from_env(grace: &str) -> Option<DateTime<Utc>> {
    let run = Run::new().with_grace(grace);
    let recorder = Recorder::default();
    run.run(&recorder).await.expect("the rotation succeeds");
    find_deprecated(&recorder).map(|call| call.revoke_at)
}

#[tokio::test]
async fn grace_request_env_empty_zero_negative() {
    let now = Run::new().now;
    let hours = now + TimeDelta::hours(24);
    assert_eq!(
        revoked_at(data(r#"{"grace_period": "24h"}"#), "2d").await,
        Some(hours),
        "a request grace period wins over the environment"
    );
    let days = now + TimeDelta::days(2);
    assert_eq!(
        revoked_at(data(r#"{"grace_period": ""}"#), "2d").await,
        Some(days),
        "an empty request grace period falls back to the environment"
    );
    assert_eq!(
        revoked_at(data(r#"{"grace_period": null}"#), "2d").await,
        Some(days),
        "a null grace period falls back to the environment"
    );
    assert_eq!(
        revoked_at(data(r#"{"grace_period": "0"}"#), "2d").await,
        None,
        "a zero grace period revokes immediately"
    );
    assert_eq!(
        revoked_at(data(r#"{"grace_period": "-5h"}"#), "2d").await,
        None,
        "a negative grace period revokes immediately"
    );
    assert_eq!(
        revoked_from_env("0s").await,
        None,
        "a zero environment grace period revokes immediately"
    );
}

#[tokio::test]
async fn grace_invalid_warns() {
    let recorder = Recorder::default();
    let response = Run::new()
        .with_data(data(r#"{"grace_period": "next tuesday"}"#))
        .with_grace("also invalid")
        .run(&recorder)
        .await
        .expect("an invalid grace period is skipped, not fatal");
    assert!(!raw_response_key(&response).is_empty());
    assert_eq!(find_deprecated(&recorder), None);
    assert!(ran(&recorder, "update_token"));
    assert!(ran(&recorder, "queue_rotated"));
}

#[tokio::test]
async fn grace_write_failure_warns_continues() {
    let recorder = Recorder::default().with_failure("deprecated");
    let response = Run::new()
        .with_grace("1h")
        .run(&recorder)
        .await
        .expect("a failed overlap write does not undo the rotation");
    assert!(!raw_response_key(&response).is_empty());
    assert!(ran(&recorder, "archive"));
    assert!(ran(&recorder, "update_token"));
    assert!(ran(&recorder, "queue_rotated"));
}

#[tokio::test]
async fn grace_repeated_upsert() {
    let database = TestDatabase::start().await;
    let store = database.store();
    let old = hash_token("sk-repeated-grace");
    let first = DateTime::parse_from_rfc3339("2026-05-06T07:08:09Z")
        .expect("the first instant parses")
        .with_timezone(&Utc);
    let second = first + TimeDelta::hours(2);
    upsert_deprecated_key(&store, &old, "hash-one", first)
        .await
        .expect("the first overlap row inserts");
    upsert_deprecated_key(&store, &old, "hash-two", second)
        .await
        .expect("the second overlap row upserts");
    let (active, revoke_at) = database
        .deprecated_row(&old)
        .await
        .expect("the overlap row exists");
    assert_eq!(active, "hash-two");
    assert_eq!(revoke_at, second.naive_utc());
    assert_eq!(database.deprecated_count(&old).await, 1);
    database.close().await;
}
