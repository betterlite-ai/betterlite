use betterlite_auth::auth_invalidation::{SPEND_COUNTER_TTL_SECONDS, SPEND_DB_FLOOR_TTL_SECONDS};
use betterlite_db::key_user_writes::hash::hash_token;
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use rstest::rstest;
use rust_decimal::Decimal;
use serde::Deserialize;

use super::support::{call, capture_logs, decimal, internal_user, json, proxy_admin};
use crate::key_spend_reset::error::KeySpendResetError;
use crate::key_spend_reset::fixtures::fakes::{FakeClock, ResetEvent};
use crate::key_spend_reset::fixtures::harness::Harness;
use crate::key_spend_reset::fixtures::rows::{key_record, team_object, updated_key};
use crate::key_spend_reset::value::reset_request;

fn admin_harness() -> Harness {
    Harness::new(Some(key_record(
        Some(decimal("10")),
        None,
        None,
        None,
        None,
    )))
}

fn find(hashed: &str) -> ResetEvent {
    ResetEvent::Find {
        hashed: hashed.to_owned(),
    }
}

fn spend_write(hashed: &str, spend: Decimal) -> ResetEvent {
    ResetEvent::SpendWrite {
        hashed: hashed.to_owned(),
        spend,
    }
}

fn eviction(hashed: &str) -> ResetEvent {
    ResetEvent::Evict {
        hashed: hashed.to_owned(),
    }
}

fn counter_events(key: &str, value: f64) -> Vec<ResetEvent> {
    let floor = format!("spend_db_floor:{key}");
    vec![
        ResetEvent::Memory {
            key: key.to_owned(),
            value,
            ttl: SPEND_COUNTER_TTL_SECONDS,
        },
        ResetEvent::Redis {
            key: key.to_owned(),
            value,
            ttl: SPEND_COUNTER_TTL_SECONDS,
        },
        ResetEvent::Memory {
            key: floor.clone(),
            value,
            ttl: SPEND_DB_FLOOR_TTL_SECONDS,
        },
        ResetEvent::Publish {
            key: key.to_owned(),
            value: Some(value),
            ttl: Some(SPEND_COUNTER_TTL_SECONDS),
        },
        ResetEvent::Publish {
            key: floor,
            value: Some(value),
            ttl: Some(SPEND_DB_FLOOR_TTL_SECONDS),
        },
    ]
}

fn success_events(hashed: &str, spend: Decimal, value: f64) -> Vec<ResetEvent> {
    let mut events = vec![find(hashed), spend_write(hashed, spend)];
    events.extend(counter_events(&format!("spend:key:{hashed}"), value));
    events.push(eviction(hashed));
    events
}

fn window_counter_key(hashed: &str, duration: &str) -> String {
    format!("spend:key:{hashed}:window:{duration}")
}

fn window_memory(hashed: &str, duration: &str) -> ResetEvent {
    ResetEvent::Memory {
        key: window_counter_key(hashed, duration),
        value: 0.0_f64,
        ttl: SPEND_COUNTER_TTL_SECONDS,
    }
}

fn position(events: &[ResetEvent], wanted: &ResetEvent) -> usize {
    events
        .iter()
        .position(|event| event == wanted)
        .expect("the required event")
}

#[test]
fn reset_required_field() {
    let error = reset_request(&json("{}")).expect_err("a missing reset_to");
    assert!(matches!(
        error,
        KeySpendResetError::RequestValidation { .. }
    ));
    assert_eq!(error.status(), Some(422));
    assert!(error.to_string().contains("missing field `reset_to`"));
}

#[test]
fn reset_bool_422() {
    let error = reset_request(&json(r#"{"reset_to": true}"#)).expect_err("a boolean amount");
    assert!(matches!(
        error,
        KeySpendResetError::RequestValidation { .. }
    ));
    assert_eq!(error.status(), Some(422));
    assert!(
        error
            .to_string()
            .contains("reset_to must be a number, not a boolean")
    );
}

#[test]
fn reset_number_coercion() {
    assert_eq!(
        reset_request(&json(r#"{"reset_to": 5}"#)).expect("an integer amount"),
        decimal("5")
    );
    assert_eq!(
        reset_request(&json(r#"{"reset_to": 5.5}"#)).expect("a float amount"),
        decimal("5.5")
    );
}

#[test]
fn reset_nonfinite_422() {
    let error = reset_request(&json(r#"{"reset_to": 1e999}"#)).expect_err("a nonfinite amount");
    assert!(matches!(
        error,
        KeySpendResetError::RequestValidation { .. }
    ));
    assert_eq!(error.status(), Some(422));
}

#[tokio::test]
async fn reset_negative() {
    let harness = admin_harness();
    let error = harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("-1")))
        .await
        .expect_err("a negative amount");
    assert_eq!(error.to_string(), "reset_to must be >= 0");
    assert_eq!(error.status(), Some(400));
    assert_eq!(harness.events(), vec![find("key-1")]);
}

#[tokio::test]
async fn reset_above_current() {
    let harness = admin_harness();
    let error = harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("11")))
        .await
        .expect_err("above the current spend");
    assert_eq!(
        error.to_string(),
        "reset_to (11) must be <= current spend (10)"
    );
    assert_eq!(error.status(), Some(400));
    assert_eq!(harness.events(), vec![find("key-1")]);

    let empty = Harness::new(Some(key_record(None, None, None, None, None)));
    let zero_error = empty
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("1")))
        .await
        .expect_err("above a null spend");
    assert_eq!(
        zero_error.to_string(),
        "reset_to (1) must be <= current spend (0)"
    );
}

#[tokio::test]
async fn reset_lower_budget_ceiling() {
    let lower_relation = Harness::new(Some(key_record(
        Some(decimal("10")),
        Some(decimal("10")),
        None,
        None,
        Some(decimal("4")),
    )));
    let error = lower_relation
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("5")))
        .await
        .expect_err("above the relation ceiling");
    assert_eq!(error.to_string(), "reset_to (5) must be <= budget (4)");
    assert_eq!(error.status(), Some(400));

    let lower_key = Harness::new(Some(key_record(
        Some(decimal("10")),
        Some(decimal("4")),
        None,
        None,
        Some(decimal("10")),
    )));
    let key_error = lower_key
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("5")))
        .await
        .expect_err("above the key ceiling");
    assert_eq!(key_error.to_string(), "reset_to (5) must be <= budget (4)");

    let at_ceiling = Harness::new(Some(key_record(
        Some(decimal("10")),
        Some(decimal("4")),
        None,
        None,
        Some(decimal("10")),
    )));
    at_ceiling
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("4")))
        .await
        .expect("the key ceiling itself is allowed");
}

#[tokio::test]
async fn reset_equal_boundary() {
    let mut harness = Harness::new(Some(key_record(
        Some(decimal("5")),
        Some(decimal("5")),
        None,
        None,
        None,
    )));
    harness.rows.updated = Some(updated_key(Some(decimal("5")), Some("2027-01-01T00:00:00")));
    let response = harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("5")))
        .await
        .expect("the current spend itself is allowed");
    assert_eq!(response.spend, decimal("5"));
    assert_eq!(response.previous_spend, decimal("5"));
    assert_eq!(response.max_budget, Some(decimal("5")));
    assert_eq!(
        response.budget_reset_at.as_deref(),
        Some("2027-01-01T00:00:00")
    );
}

#[tokio::test]
async fn reset_validation_before_permission() {
    let harness = Harness::new(Some(key_record(
        Some(decimal("1")),
        None,
        Some("team-1"),
        None,
        None,
    )));
    let error = harness
        .service()
        .reset(&internal_user("ordinary"), &call("key-1", decimal("2")))
        .await
        .expect_err("validated before the team admin check");
    assert_eq!(
        error.to_string(),
        "reset_to (2) must be <= current spend (1)"
    );
    assert_eq!(error.status(), Some(400));
    assert_eq!(harness.events(), vec![find("key-1")]);
}

#[tokio::test]
async fn reset_proxy_admin() {
    let harness = Harness::new(Some(key_record(
        Some(decimal("10")),
        None,
        Some("team-1"),
        None,
        None,
    )));
    let response = harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("2")))
        .await
        .expect("a proxy admin needs no team");
    assert_eq!(response.spend, decimal("2"));
    assert_eq!(response.previous_spend, decimal("10"));
    assert_eq!(harness.events(), success_events("key-1", decimal("2"), 2.0));
}

#[tokio::test]
async fn reset_team_admin() {
    let team = team_object("team-1", &["admin-1"]).expect("a team row");
    let harness = Harness::new(Some(key_record(
        Some(decimal("10")),
        None,
        Some("team-1"),
        None,
        None,
    )))
    .with_team(team);
    harness
        .service()
        .reset(&internal_user("admin-1"), &call("key-1", decimal("2")))
        .await
        .expect("a team admin");
    let events = harness.events();
    assert_eq!(events[0], find("key-1"));
    assert_eq!(
        events[1],
        ResetEvent::TeamRead {
            team_id: "team-1".to_owned(),
        }
    );
    assert_eq!(events[2], spend_write("key-1", decimal("2")));
}

#[tokio::test]
async fn reset_owner_denied() {
    let harness = admin_harness();
    let error = harness
        .service()
        .reset(&internal_user("owner-1"), &call("key-1", decimal("2")))
        .await
        .expect_err("an ordinary key owner");
    assert_eq!(
        error.to_string(),
        "You must be a proxy admin or team admin to reset key spend"
    );
    assert_eq!(error.status(), Some(403));
    assert_eq!(harness.events(), vec![find("key-1")]);
}

#[tokio::test]
async fn reset_substring_hash() {
    let hashed_key = "sk-team/sk-target";
    let hashed = hash_token(hashed_key);
    let harness = Harness::new(Some(key_record(Some(decimal("1")), None, None, None, None)));
    let response = harness
        .service()
        .reset(&proxy_admin(), &call(hashed_key, decimal("0")))
        .await
        .expect("a slash- and sk-containing key");
    assert_eq!(response.key_hash, hashed);
    assert_eq!(harness.events()[0], find(&hashed));

    let middle = "abcskdef";
    let middle_harness = Harness::new(Some(key_record(Some(decimal("1")), None, None, None, None)));
    let middle_response = middle_harness
        .service()
        .reset(&proxy_admin(), &call(middle, decimal("0")))
        .await
        .expect("sk anywhere hashes");
    assert_eq!(middle_response.key_hash, hash_token(middle));

    let plain = "plain-token";
    let plain_harness = Harness::new(Some(key_record(Some(decimal("1")), None, None, None, None)));
    let plain_response = plain_harness
        .service()
        .reset(&proxy_admin(), &call(plain, decimal("0")))
        .await
        .expect("a stored hash is used as given");
    assert_eq!(plain_response.key_hash, plain);
    assert_eq!(plain_harness.events()[0], find(plain));
}

#[tokio::test]
async fn reset_database_absent() {
    let harness = admin_harness().without_database();
    let error = harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("2")))
        .await
        .expect_err("no database");
    assert_eq!(error.to_string(), "DB not connected. prisma_client is None");
    assert_eq!(error.status(), Some(500));
    assert!(harness.events().is_empty());
}

#[tokio::test]
async fn reset_key_absent() {
    let harness = Harness::new(None);
    let error = harness
        .service()
        .reset(&proxy_admin(), &call("sk-missing", decimal("0")))
        .await
        .expect_err("an absent key");
    assert_eq!(error.to_string(), "Key [REDACTED] not found.");
    assert_eq!(error.status(), Some(404));
    assert_eq!(harness.events(), vec![find(&hash_token("sk-missing"))]);
    let stored_error = harness
        .service()
        .reset(&proxy_admin(), &call("deadbeef", decimal("0")))
        .await
        .expect_err("an absent stored hash");
    assert_eq!(stored_error.to_string(), "Key deadbeef not found.");
}

#[tokio::test]
async fn reset_null_update() {
    let mut harness = admin_harness();
    harness.rows.updated = None;
    let error = harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("2")))
        .await
        .expect_err("a null update result");
    assert_eq!(error.to_string(), "Failed to update key spend");
    assert_eq!(error.status(), Some(500));
    assert_eq!(
        harness.events(),
        vec![find("key-1"), spend_write("key-1", decimal("2"))]
    );
}

#[tokio::test]
async fn reset_unexpected_error() {
    let harness = Harness::new(Some(key_record(
        Some(decimal("10")),
        None,
        None,
        Some(r#"[{"budget_duration":"garbage"}]"#),
        None,
    )));
    let error = harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("1")))
        .await
        .expect_err("an invalid stored duration");
    assert!(matches!(error, KeySpendResetError::Duration(_)));
    assert_eq!(error.status(), None);
    let mut expected = vec![find("key-1"), spend_write("key-1", decimal("1"))];
    expected.extend(counter_events("spend:key:key-1", 1.0));
    assert_eq!(harness.events(), expected);
}

#[tokio::test]
async fn reset_partial_lifetime_value() {
    let harness = admin_harness();
    harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("3.25")))
        .await
        .expect("a partial reset");
    let events = harness.events();
    assert_eq!(
        events[2],
        ResetEvent::Memory {
            key: "spend:key:key-1".to_owned(),
            value: 3.25_f64,
            ttl: SPEND_COUNTER_TTL_SECONDS,
        }
    );
    assert_eq!(
        events[4],
        ResetEvent::Memory {
            key: "spend_db_floor:spend:key:key-1".to_owned(),
            value: 3.25_f64,
            ttl: SPEND_DB_FLOOR_TTL_SECONDS,
        }
    );
}

#[tokio::test]
async fn reset_counter_floor_ttls() {
    let harness = admin_harness();
    harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("2")))
        .await
        .expect("a reset");
    let counters: Vec<ResetEvent> = harness.events().into_iter().skip(2).take(5).collect();
    assert_eq!(counters, counter_events("spend:key:key-1", 2.0));
}

#[tokio::test]
async fn reset_redis_warning_continues() {
    let mut harness = admin_harness();
    harness.spend.redis_fails = true;
    let (logs, _guard) = capture_logs();
    harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("2")))
        .await
        .expect("a Redis failure is a warning");
    assert!(
        logs.text()
            .contains("Failed to update spend counter spend:key:key-1 in Redis")
    );
    let events = harness.events();
    assert_eq!(
        events[4],
        ResetEvent::Memory {
            key: "spend_db_floor:spend:key:key-1".to_owned(),
            value: 2.0_f64,
            ttl: SPEND_DB_FLOOR_TTL_SECONDS,
        }
    );
    assert_eq!(
        events[5],
        ResetEvent::Publish {
            key: "spend:key:key-1".to_owned(),
            value: Some(2.0_f64),
            ttl: Some(SPEND_COUNTER_TTL_SECONDS),
        }
    );
}

#[tokio::test]
async fn reset_broadcast_order() {
    let harness = admin_harness();
    harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("2")))
        .await
        .expect("a reset");
    assert_eq!(harness.events(), success_events("key-1", decimal("2"), 2.0));
}

#[derive(Deserialize)]
struct StoredWindow {
    #[serde(default)]
    budget_duration: Option<String>,
    #[serde(default)]
    reset_at: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

fn at(base: DateTime<Utc>, seconds: i64) -> String {
    let delta = TimeDelta::try_seconds(seconds).expect("a small delta");
    base.checked_add_signed(delta)
        .expect("an in-range timestamp")
        .to_rfc3339_opts(SecondsFormat::Micros, false)
}

fn stored_windows(events: &[ResetEvent]) -> Vec<StoredWindow> {
    let limits = events
        .iter()
        .find_map(|event| match event {
            ResetEvent::WindowWrite { limits, .. } => Some(limits.clone()),
            ResetEvent::Find { .. }
            | ResetEvent::SpendWrite { .. }
            | ResetEvent::TeamRead { .. }
            | ResetEvent::Memory { .. }
            | ResetEvent::Redis { .. }
            | ResetEvent::Publish { .. }
            | ResetEvent::Evict { .. } => None,
        })
        .expect("one window write");
    serde_json::from_str(&limits).expect("the window array")
}

#[tokio::test]
async fn reset_windows_floating() {
    let base = DateTime::from_timestamp(1_800_000_000, 0).expect("the clock base");
    let mut harness = Harness::new(Some(key_record(
        Some(decimal("10")),
        None,
        None,
        Some(r#"[{"budget_duration":"1h","model":"m"},{"budget_duration":"1d"}]"#),
        None,
    )));
    harness.clock = FakeClock::new(base).stepping(1);
    harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("0")))
        .await
        .expect("two floating windows");
    let events = harness.events();
    let windows = stored_windows(&events);
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].budget_duration.as_deref(), Some("1h"));
    assert_eq!(windows[0].model.as_deref(), Some("m"));
    assert_eq!(
        windows[0].reset_at.as_deref(),
        Some(at(base, 3_600).as_str())
    );
    assert_eq!(
        windows[1].reset_at.as_deref(),
        Some(at(base, 86_401).as_str())
    );

    let first_counter = window_memory("key-1", "1h");
    let second_counter = window_memory("key-1", "1d");
    let window_write = events
        .iter()
        .position(|event| matches!(event, ResetEvent::WindowWrite { .. }))
        .expect("one window write");
    assert!(events.contains(&first_counter));
    assert!(events.contains(&second_counter));
    assert!(position(&events, &first_counter) > window_write);
    assert!(position(&events, &second_counter) > position(&events, &first_counter));
    assert_eq!(events.last(), Some(&eviction("key-1")));
}

#[tokio::test]
async fn reset_windows_invalid_duration_unchanged() {
    let harness = Harness::new(Some(key_record(
        Some(decimal("10")),
        None,
        None,
        Some(r#"[{"budget_duration":"garbage"},{"budget_duration":"2h"}]"#),
        None,
    )));
    let error = harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("1")))
        .await
        .expect_err("an invalid duration");
    assert!(matches!(error, KeySpendResetError::Duration(_)));
    let events = harness.events();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ResetEvent::WindowWrite { .. }))
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        ResetEvent::Memory { key, .. } | ResetEvent::Redis { key, .. }
            | ResetEvent::Publish { key, .. } if key.contains(":window:")
    )));
    // the source raises inside _reset_key_budget_windows, before its final _delete_cache_key_object
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ResetEvent::Evict { .. }))
    );
}

#[rstest]
#[case::no_windows(None)]
#[case::empty_array(Some("[]"))]
#[case::empty_string(Some(""))]
#[tokio::test]
async fn reset_empty_windows_no_write(#[case] stored: Option<&str>) {
    let harness = Harness::new(Some(key_record(
        Some(decimal("10")),
        None,
        None,
        stored,
        None,
    )));
    harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("2")))
        .await
        .expect("no windows to advance");
    assert!(
        !harness
            .events()
            .iter()
            .any(|event| matches!(event, ResetEvent::WindowWrite { .. }))
    );
}

#[tokio::test]
async fn reset_window_persist_before_counters() {
    let harness = Harness::new(Some(key_record(
        Some(decimal("10")),
        None,
        None,
        Some(r#"[{"budget_duration":"1h"}]"#),
        None,
    )));
    harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("2")))
        .await
        .expect("one window");
    let events = harness.events();
    let window_write = events
        .iter()
        .position(|event| matches!(event, ResetEvent::WindowWrite { .. }))
        .expect("one window write");
    let lifetime = position(
        &events,
        &ResetEvent::Memory {
            key: "spend:key:key-1".to_owned(),
            value: 2.0_f64,
            ttl: SPEND_COUNTER_TTL_SECONDS,
        },
    );
    let window_counter = position(
        &events,
        &ResetEvent::Memory {
            key: window_counter_key("key-1", "1h"),
            value: 0.0_f64,
            ttl: SPEND_COUNTER_TTL_SECONDS,
        },
    );
    assert!(lifetime < window_write);
    assert!(window_write < window_counter);
}

#[tokio::test]
async fn reset_auth_eviction_last() {
    let harness = Harness::new(Some(key_record(
        Some(decimal("10")),
        None,
        None,
        Some(r#"[{"budget_duration":"1h"}]"#),
        None,
    )));
    harness
        .service()
        .reset(&proxy_admin(), &call("key-1", decimal("2")))
        .await
        .expect("one window");
    let events = harness.events();
    assert_eq!(events.last(), Some(&eviction("key-1")));
    let window_floor_publish = events
        .iter()
        .position(|event| {
            matches!(
                event,
                ResetEvent::Publish { key, value, .. } if key.starts_with("spend_db_floor:spend:key:key-1:window:1h") && *value == Some(0.0_f64)
            )
        })
        .expect("the window floor publish");
    assert_eq!(events.len() - 2, window_floor_publish);
}

#[tokio::test]
async fn reset_changed_by_no_extra_write() {
    let mut accepted = call("key-1", decimal("2"));
    accepted.changed_by = Some("admin@example.com");
    let harness = admin_harness();
    harness
        .service()
        .reset(&proxy_admin(), &accepted)
        .await
        .expect("the changed-by header is accepted");
    assert_eq!(harness.events(), success_events("key-1", decimal("2"), 2.0));
}
