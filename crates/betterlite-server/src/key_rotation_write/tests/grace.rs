#![cfg(test)]

use super::*;

#[tokio::test]
async fn grace_request_env_empty_zero_negative() {
    let request_wins = Run::new()
        .with_data(json!({"grace_period": "24h"}))
        .with_grace("2d");
    let recorder = Recorder::default();
    request_wins
        .run(&recorder)
        .await
        .expect("the rotation succeeds");
    assert_eq!(
        find_deprecated(&recorder)
            .expect("the overlap row is written")
            .2,
        request_wins.now + TimeDelta::hours(24)
    );

    let env_fallback = Run::new()
        .with_data(json!({"grace_period": ""}))
        .with_grace("2d");
    let recorder = Recorder::default();
    env_fallback
        .run(&recorder)
        .await
        .expect("the rotation succeeds");
    assert_eq!(
        find_deprecated(&recorder)
            .expect("the overlap row is written")
            .2,
        env_fallback.now + TimeDelta::days(2)
    );

    for grace in [json!("0"), json!("-5h")] {
        let recorder = Recorder::default();
        Run::new()
            .with_data(json!({"grace_period": grace}))
            .with_grace("2d")
            .run(&recorder)
            .await
            .expect("the rotation succeeds without an overlap");
        assert_eq!(
            find_deprecated(&recorder),
            None,
            "a zero or negative grace period revokes immediately"
        );
    }

    let null_falls_back = Run::new()
        .with_data(json!({"grace_period": null}))
        .with_grace("2d");
    let recorder = Recorder::default();
    null_falls_back
        .run(&recorder)
        .await
        .expect("the rotation succeeds");
    assert_eq!(
        find_deprecated(&recorder)
            .expect("the overlap row is written")
            .2,
        null_falls_back.now + TimeDelta::days(2),
        "a null grace period falls back to the environment"
    );

    let recorder = Recorder::default();
    Run::new()
        .with_grace("0s")
        .run(&recorder)
        .await
        .expect("the rotation succeeds without an overlap");
    assert_eq!(find_deprecated(&recorder), None);
}

#[tokio::test]
async fn grace_invalid_warns() {
    let recorder = Recorder::default();
    let response = Run::new()
        .with_data(json!({"grace_period": "next tuesday"}))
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
    let mut recorder = Recorder::default();
    recorder.fail_at = Some("deprecated");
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
