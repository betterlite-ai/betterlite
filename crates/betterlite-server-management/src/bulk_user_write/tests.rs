#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "each case is a flat list of exact assertions"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_faults::ErrorType;
use betterlite_db::team_rows::member::MemberRole;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::prometheus_label_projection::label_factory_context::PrometheusLabelFactoryContext;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_prometheus::label_value_record::{LabelDumpValue, UserApiKeyLabelValues};
use betterlite_secrets::secret_codec::CALLBACK_VAR_ENCRYPTED_PREFIX;
use betterlite_server_base::key_fields::values::Amount;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use tokio::task::yield_now;

use self::support::json;
use super::assignments::{assignments_by_team, row_teams};
use super::bounded::bounded;
use super::contracts::{BULK_NEW_USER_CONCURRENCY, RowFailure, TeamAssignment, UserCreateData};
use super::detach::detach_failed_teams;
use super::error::BulkWriteError;
use super::error_message::{Failure, error_message};
use super::insert::insert_users;
use super::payload::{default_member_budget_id, user_create_payload};
use super::publish::publish_team_writes;
use super::user_row::UserRow;
use crate::proxy_request_contracts::user::{NewUserRequestTeam, TeamUserRole};

mod postgres;
mod support;

fn infrastructure() -> BulkWriteError {
    BulkWriteError::Database {
        message: "connection closed".to_owned(),
        error_type: ErrorType::Read,
    }
}

fn rejected() -> BulkWriteError {
    BulkWriteError::Database {
        message: "invalid input".to_owned(),
        error_type: ErrorType::Data,
    }
}

fn conflict(user_id: &str, index: usize) -> RowFailure {
    RowFailure {
        index,
        user_id: Some(user_id.to_owned()),
        user_email: None,
        error: format!("User id={user_id} already exists"),
    }
}

async fn yield_times(count: usize) {
    for _ in 0..count {
        yield_now().await;
    }
}

#[test]
fn row_contract_defaults_and_ignored_extras() {
    let parsed = support::row(json!({
        "user_id": "u1",
        "future_field": {"nested": [1, 2]},
        "another_extra": true
    }));
    assert_eq!(parsed, support::blank("u1"));
    assert_eq!(parsed.spend, Some(Amount(Decimal::ZERO)));
    let error = serde_json::from_value::<UserRow>(json!({"user_email": "u@example.com"}))
        .expect_err("a row without a user_id");
    assert!(error.is_data());
}

#[test]
fn payload_all_fields_and_defaults() {
    let fixture = support::fixture();
    let fold = support::FixedFold {
        log: support::EventLog::default(),
        output: r#"{"folded":true}"#.to_owned(),
    };
    let full = support::row(json!({
        "user_id": "u1",
        "user_email": "u1@example.com",
        "user_alias": "alias",
        "user_role": "internal_user",
        "team_id": "t0",
        "max_budget": 12.5,
        "spend": 3.5,
        "models": ["gpt-4"],
        "metadata": {"k": "v"},
        "max_parallel_requests": 4,
        "tpm_limit": 5,
        "rpm_limit": 6,
        "budget_duration": "2d",
        "allowed_cache_controls": ["cooldown"],
        "sso_user_id": "sso",
        "object_permission_id": "op",
        "model_max_budget": {"gpt-4": 9.5},
        "model_rpm_limit": {"gpt-4": 1},
        "model_tpm_limit": {"gpt-4": 2},
        "mcp_rpm_limit": {"server": 3},
        "tag_rpm_limit": {"tag": 4},
        "guardrails": ["g1", "g2"],
        "policies": ["p1"],
        "prompts": ["pr1"]
    }));
    let teams = vec![
        support::request_team("t2", TeamUserRole::Admin),
        support::request_team("t1", TeamUserRole::User),
    ];
    let prepared = support::prepared(full, 0, teams);
    let full_payload =
        user_create_payload(&prepared, fixture.clock(), &fold).expect("a full payload");
    let expected = UserCreateData {
        user_id: "u1".to_owned(),
        user_email: Some("u1@example.com".to_owned()),
        user_alias: Some("alias".to_owned()),
        user_role: Some(UserRole::InternalUser),
        team_id: Some("t0".to_owned()),
        max_budget: Some(Amount(Decimal::new(125, 1))),
        spend: Amount(Decimal::new(35, 1)),
        models: vec!["gpt-4".to_owned()],
        metadata: r#"{"folded":true}"#.to_owned(),
        max_parallel_requests: Some(4),
        tpm_limit: Some(5),
        rpm_limit: Some(6),
        budget_duration: Some("2d".to_owned()),
        budget_reset_at: Some(support::instant("2026-05-03T00:00:00Z")),
        allowed_cache_controls: vec!["cooldown".to_owned()],
        sso_user_id: Some("sso".to_owned()),
        object_permission_id: Some("op".to_owned()),
        teams: vec!["t2".to_owned(), "t1".to_owned()],
        model_max_budget: r#"{"gpt-4":9.5}"#.to_owned(),
    };
    assert_eq!(full_payload, expected);
    assert_eq!(
        fold.log.events(),
        vec!["metadata=1,model_rpm=1,model_tpm=1,mcp=1,tag=1,guardrails=2,policies=1,prompts=1"]
    );

    let defaults = support::prepared(support::blank("u2"), 1, vec![]);
    let default_payload =
        user_create_payload(&defaults, fixture.clock(), &fold).expect("a default payload");
    assert_eq!(default_payload.spend, Amount(Decimal::ZERO));
    assert_eq!(default_payload.models, Vec::<String>::new());
    assert_eq!(default_payload.allowed_cache_controls, Vec::<String>::new());
    assert_eq!(default_payload.metadata, r#"{"folded":true}"#);
    assert_eq!(default_payload.model_max_budget, "{}");
    assert_eq!(default_payload.budget_reset_at, None);
    assert_eq!(default_payload.teams, Vec::<String>::new());
    assert_eq!(default_payload.max_budget, None);
    assert_eq!(fold.log.events().len(), 2);
    assert_eq!(fold.log.events()[1], "");
}

#[test]
fn payload_callback_encryption_and_original_fallback() {
    let fixture = support::fixture();
    let document = json!({
        "user_id": "u1",
        "metadata": {"logging": [{"callback_vars": {"api_key": "sk-secret"}}]}
    });
    let prepared = support::prepared(support::row(document), 0, vec![]);
    let encrypted = user_create_payload(
        &prepared,
        fixture.clock(),
        &support::CallbackFold { fallback: false },
    )
    .expect("the encrypted payload");
    assert!(
        encrypted.metadata.contains(CALLBACK_VAR_ENCRYPTED_PREFIX),
        "{}",
        encrypted.metadata
    );
    let original = user_create_payload(
        &prepared,
        fixture.clock(),
        &support::CallbackFold { fallback: true },
    )
    .expect("the fallback payload");
    assert_eq!(
        original.metadata,
        r#"{"logging":[{"callback_vars":{"api_key":"sk-secret"}}]}"#
    );
    let null = support::prepared(support::blank("u2"), 1, vec![]);
    let payload = user_create_payload(
        &null,
        fixture.clock(),
        &support::CallbackFold { fallback: false },
    )
    .expect("the null metadata payload");
    assert_eq!(payload.metadata, "null");
}

#[test]
fn reset_only_for_truthy_duration() {
    let fixture = support::fixture();
    let fold = support::FixedFold {
        log: support::EventLog::default(),
        output: "null".to_owned(),
    };
    let mut absent = support::blank("u1");
    absent.budget_duration = None;
    let absent_payload = user_create_payload(
        &support::prepared(absent, 0, vec![]),
        fixture.clock(),
        &fold,
    )
    .expect("an absent duration");
    assert_eq!(absent_payload.budget_reset_at, None);

    let mut empty = support::blank("u2");
    empty.budget_duration = Some(String::new());
    let empty_payload =
        user_create_payload(&support::prepared(empty, 1, vec![]), fixture.clock(), &fold)
            .expect("an empty duration");
    assert_eq!(empty_payload.budget_reset_at, None);

    let mut truthy = support::blank("u3");
    truthy.budget_duration = Some("2d".to_owned());
    let truthy_payload = user_create_payload(
        &support::prepared(truthy, 2, vec![]),
        fixture.clock(),
        &fold,
    )
    .expect("a truthy duration");
    assert_eq!(
        truthy_payload.budget_reset_at,
        Some(support::instant("2026-05-03T00:00:00Z"))
    );

    let mut invalid = support::blank("u4");
    invalid.budget_duration = Some("3mo".to_owned());
    let failed = user_create_payload(
        &support::prepared(invalid, 3, vec![]),
        fixture.clock(),
        &fold,
    );
    assert!(matches!(failed, Err(BulkWriteError::Payload { .. })));
}

#[test]
fn assignment_first_seen_order() {
    let mut first = support::blank("u1");
    first.user_email = Some("u1@example.com".to_owned());
    let second = support::blank("u2");
    let priced = NewUserRequestTeam {
        team_id: "t1".to_owned(),
        max_budget_in_team: Some(Amount(Decimal::from(7_i32))),
        user_role: TeamUserRole::User,
    };
    let users = vec![
        support::prepared(
            first,
            0,
            vec![
                support::request_team("t2", TeamUserRole::Admin),
                priced.clone(),
                priced,
            ],
        ),
        support::prepared(
            second,
            1,
            vec![
                support::request_team("t1", TeamUserRole::User),
                support::request_team("t3", TeamUserRole::Admin),
            ],
        ),
    ];
    let grouped = assignments_by_team(&users);
    let order: Vec<&str> = grouped.keys().map(String::as_str).collect();
    assert_eq!(order, vec!["t2", "t1", "t3"]);
    let first_member = TeamAssignment {
        user_id: "u1".to_owned(),
        user_email: Some("u1@example.com".to_owned()),
        role: TeamUserRole::User,
        max_budget_in_team: Some(Amount(Decimal::from(7_i32))),
    };
    let second_member = TeamAssignment {
        user_id: "u2".to_owned(),
        user_email: None,
        role: TeamUserRole::User,
        max_budget_in_team: None,
    };
    assert_eq!(
        grouped["t1"],
        vec![first_member.clone(), first_member, second_member]
    );
    assert_eq!(grouped["t2"].len(), 1);
    assert_eq!(grouped["t3"][0].role, TeamUserRole::Admin);
}

#[test]
fn metadata_budget_string_only() {
    assert_eq!(default_member_budget_id(None), None);
    assert_eq!(default_member_budget_id(Some(&BTreeMap::new())), None);
    let stored = |document: JsonValue| {
        serde_json::from_value::<BTreeMap<String, JsonData>>(document)
            .expect("the metadata fixture is an object")
    };
    assert_eq!(
        default_member_budget_id(Some(&stored(json!({"team_member_budget_id": "b-1"})))),
        Some("b-1".to_owned())
    );
    assert_eq!(
        default_member_budget_id(Some(&stored(json!({"team_member_budget_id": ""})))),
        Some(String::new())
    );
    assert_eq!(
        default_member_budget_id(Some(&stored(json!({"team_member_budget_id": 7})))),
        None
    );
    assert_eq!(
        default_member_budget_id(Some(&stored(json!({"team_member_budget_id": null})))),
        None
    );
    assert_eq!(
        default_member_budget_id(Some(&stored(json!({"team_member_budget_id": true})))),
        None
    );
    assert_eq!(
        default_member_budget_id(Some(&stored(json!({"other": "b-1"})))),
        None
    );
}

#[test]
fn row_teams_requested_order() {
    let prepared = support::prepared(
        support::blank("u1"),
        0,
        vec![
            support::request_team("t2", TeamUserRole::User),
            support::request_team("t1", TeamUserRole::User),
        ],
    );
    let mut writes = IndexMap::new();
    writes.insert(
        "t2".to_owned(),
        support::team_write("t2", &["u1"], &[], Vec::new()),
    );
    writes.insert(
        "t1".to_owned(),
        support::team_write("t1", &[], &[("u1", "team is locked")], Vec::new()),
    );
    let (landed, failures) = row_teams(&prepared, &writes).expect("both writes exist");
    assert_eq!(landed, vec!["t2".to_owned()]);
    assert_eq!(failures, vec!["team is locked".to_owned()]);

    let mut reversed = IndexMap::new();
    reversed.insert(
        "t1".to_owned(),
        support::team_write("t1", &["u1"], &[], Vec::new()),
    );
    reversed.insert(
        "t2".to_owned(),
        support::team_write("t2", &[], &[("u1", "no")], Vec::new()),
    );
    let (reversed_landed, reversed_failures) =
        row_teams(&prepared, &reversed).expect("both writes exist");
    assert_eq!(reversed_landed, vec!["t1".to_owned()]);
    assert_eq!(reversed_failures, vec!["no".to_owned()]);

    let missing = IndexMap::new();
    let error = row_teams(&prepared, &missing).expect_err("a write without a team entry");
    assert_eq!(
        error,
        BulkWriteError::Store {
            message: "no team write for t2".to_owned()
        }
    );
}

#[test]
fn exception_message_shapes() {
    assert_eq!(error_message(&Failure::Other("boom")), "boom");
    assert_eq!(error_message(&Failure::Other("")), "");
    assert_eq!(
        error_message(&Failure::Http(&support::json_data(
            json!({"error": "denied", "code": 7})
        ))),
        "denied"
    );
    assert_eq!(
        error_message(&Failure::Http(&support::json_data(json!("plain detail")))),
        "plain detail"
    );
    assert_eq!(
        error_message(&Failure::Http(&support::json_data(json!(7)))),
        "7"
    );
    assert_eq!(
        error_message(&Failure::Http(&support::json_data(json!({"error": 500})))),
        "500"
    );
    assert_eq!(
        error_message(&Failure::Http(&support::json_data(
            json!({"code": 7, "error": "denied"})
        ))),
        "denied"
    );
    assert_eq!(
        error_message(&Failure::Http(&support::json_data(json!({"detail": "x"})))),
        r#"{"detail":"x"}"#
    );
}

#[tokio::test]
async fn bounded_ten_preserves_order_and_exception_values() {
    assert_eq!(BULK_NEW_USER_CONCURRENCY, 10);
    let live = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let futures: Vec<_> = (0..25_usize)
        .map(|index| {
            let row_live = Arc::clone(&live);
            let row_peak = Arc::clone(&peak);
            let outcome = if index.is_multiple_of(5) {
                Err(index)
            } else {
                Ok(index)
            };
            async move {
                let running = row_live.fetch_add(1, Ordering::SeqCst).saturating_add(1);
                row_peak.fetch_max(running, Ordering::SeqCst);
                yield_times(25_usize.saturating_sub(index)).await;
                row_live.fetch_sub(1, Ordering::SeqCst);
                outcome
            }
        })
        .collect();
    let outcomes = bounded(BULK_NEW_USER_CONCURRENCY, futures).await;
    let expected: Vec<Result<usize, usize>> = (0..25_usize)
        .map(|index| {
            if index.is_multiple_of(5) {
                Err(index)
            } else {
                Ok(index)
            }
        })
        .collect();
    assert_eq!(outcomes, expected);
    let high = peak.load(Ordering::SeqCst);
    assert!(high <= 10, "peak {high}");
    assert!(high > 1, "peak {high}");
}

#[tokio::test]
async fn empty_batch_no_io() {
    let users = support::FakeUsers::new();
    let fold = support::FixedFold {
        log: support::EventLog::default(),
        output: "null".to_owned(),
    };
    let fixture = support::fixture();
    let (created, failures) = insert_users(&users, &[], fixture.clock(), &fold)
        .await
        .expect("no rows");
    assert!(created.is_empty());
    assert!(failures.is_empty());
    assert!(users.events().is_empty());
    assert!(fold.log.events().is_empty());
}

#[tokio::test]
async fn payload_error_before_insert() {
    let users = support::FakeUsers::new();
    let fixture = support::fixture();
    let prepared = vec![support::prepared(support::blank("u1"), 0, vec![])];
    let outcome = insert_users(&users, &prepared, fixture.clock(), &support::FailingFold).await;
    assert!(matches!(outcome, Err(BulkWriteError::Payload { .. })));
    assert!(users.events().is_empty());
}

#[tokio::test]
async fn lost_response_all_landed_succeeds() {
    let users = support::FakeUsers::new();
    users.fail_create_many(infrastructure());
    users.land(&["u1", "u2"]);
    let fixture = support::fixture();
    let fold = support::FixedFold {
        log: support::EventLog::default(),
        output: "null".to_owned(),
    };
    let prepared = vec![
        support::prepared(support::blank("u1"), 0, vec![]),
        support::prepared(support::blank("u2"), 1, vec![]),
    ];
    let (created, failures) = insert_users(&users, &prepared, fixture.clock(), &fold)
        .await
        .expect("an insert");
    assert_eq!(created.len(), 2);
    assert!(failures.is_empty());
    assert_eq!(users.events(), vec!["create_many", "find:2"]);
}

#[tokio::test]
async fn partial_landed_ids_conflict() {
    let users = support::FakeUsers::new();
    users.fail_create_many(infrastructure());
    users.land(&["u1"]);
    let fixture = support::fixture();
    let fold = support::FixedFold {
        log: support::EventLog::default(),
        output: "null".to_owned(),
    };
    let prepared = vec![
        support::prepared(support::blank("u1"), 0, vec![]),
        support::prepared(support::blank("u2"), 1, vec![]),
        support::prepared(support::blank("u3"), 2, vec![]),
    ];
    let (created, failures) = insert_users(&users, &prepared, fixture.clock(), &fold)
        .await
        .expect("an insert");
    let created_ids: Vec<&str> = created
        .iter()
        .map(|user| user.row.user_id.as_str())
        .collect();
    assert_eq!(created_ids, vec!["u2", "u3"]);
    assert_eq!(failures, vec![conflict("u1", 0)]);
    let events = users.events();
    assert_eq!(events[0], "create_many");
    assert_eq!(events[1], "find:3");
    let mut retried = events[2..].to_vec();
    retried.sort();
    assert_eq!(retried, vec!["create:u2", "create:u3"]);
}

#[tokio::test]
async fn non_infrastructure_all_landed_conflict() {
    let users = support::FakeUsers::new();
    users.fail_create_many(rejected());
    users.land(&["u1", "u2"]);
    let fixture = support::fixture();
    let fold = support::FixedFold {
        log: support::EventLog::default(),
        output: "null".to_owned(),
    };
    let prepared = vec![
        support::prepared(support::blank("u1"), 0, vec![]),
        support::prepared(support::blank("u2"), 1, vec![]),
    ];
    let (created, failures) = insert_users(&users, &prepared, fixture.clock(), &fold)
        .await
        .expect("an insert");
    assert!(created.is_empty());
    assert_eq!(failures, vec![conflict("u1", 0), conflict("u2", 1)]);
    assert_eq!(users.events(), vec!["create_many", "find:2"]);
}

#[tokio::test]
async fn failed_readback_no_retries() {
    let users = support::FakeUsers::new();
    users.fail_create_many(infrastructure());
    users.fail_readback(BulkWriteError::Store {
        message: "readback failed".to_owned(),
    });
    let fixture = support::fixture();
    let fold = support::FixedFold {
        log: support::EventLog::default(),
        output: "null".to_owned(),
    };
    let prepared = vec![
        support::prepared(support::blank("u1"), 0, vec![]),
        support::prepared(support::blank("u2"), 1, vec![]),
    ];
    let outcome = insert_users(&users, &prepared, fixture.clock(), &fold).await;
    assert_eq!(
        outcome.err(),
        Some(BulkWriteError::Store {
            message: "readback failed".to_owned()
        })
    );
    assert_eq!(users.events(), vec!["create_many", "find:2"]);
}

#[tokio::test]
async fn retry_failures_after_taken() {
    let users = support::FakeUsers::new();
    users.fail_create_many(rejected());
    users.land(&["u2", "u4"]);
    users.fail_create(
        "u3",
        BulkWriteError::Store {
            message: "boom".to_owned(),
        },
    );
    let fixture = support::fixture();
    let fold = support::FixedFold {
        log: support::EventLog::default(),
        output: "null".to_owned(),
    };
    let prepared = vec![
        support::prepared(support::blank("u1"), 0, vec![]),
        support::prepared(support::blank("u2"), 1, vec![]),
        support::prepared(support::blank("u3"), 2, vec![]),
        support::prepared(support::blank("u4"), 3, vec![]),
    ];
    let (created, failures) = insert_users(&users, &prepared, fixture.clock(), &fold)
        .await
        .expect("an insert");
    let created_ids: Vec<&str> = created
        .iter()
        .map(|user| user.row.user_id.as_str())
        .collect();
    assert_eq!(created_ids, vec!["u1"]);
    let expected = vec![
        conflict("u2", 1),
        conflict("u4", 3),
        RowFailure {
            index: 2,
            user_id: Some("u3".to_owned()),
            user_email: None,
            error: "boom".to_owned(),
        },
    ];
    assert_eq!(failures, expected);
}

#[tokio::test]
async fn metrics_missing_or_error_continue() {
    let writes = vec![support::team_write(
        "t1",
        &["u1"],
        &[],
        vec![
            support::member("u0", MemberRole::User),
            support::member("u1", MemberRole::User),
        ],
    )];
    let settings = PrometheusLabelSettings::with_defaults();
    let unregistered = support::FakeInvalidation::new();
    publish_team_writes::<support::RecordingGauge>(
        &writes,
        None,
        support::labels(&settings),
        &unregistered,
    )
    .await;
    assert_eq!(unregistered.log.events(), vec!["invalidate:u1:t1"]);

    let (broken_gauge, broken_events) = support::recording_gauge();
    let context = PrometheusLabelFactoryContext::new(
        &UserApiKeyLabelValues::from_entries(&[(
            "team".to_owned(),
            LabelDumpValue::String("another-team".to_owned()),
        )]),
        &settings,
        EndUserCostTrackingSettings::default(),
    )
    .expect("a label context");
    let (guard, log) = support::capture_log();
    let broken_invalidation = support::FakeInvalidation::new();
    publish_team_writes(
        &writes,
        Some(&broken_gauge),
        LabelSource::Context(&context),
        &broken_invalidation,
    )
    .await;
    drop(guard);
    assert!(support::metric_events(&broken_events).is_empty());
    assert!(support::logged_text(&log).contains("failed to emit team members metric"));
    assert_eq!(broken_invalidation.log.events(), vec!["invalidate:u1:t1"]);

    let (working_gauge, working_events) = support::recording_gauge();
    let working_invalidation = support::FakeInvalidation::new();
    publish_team_writes(
        &writes,
        Some(&working_gauge),
        support::labels(&settings),
        &working_invalidation,
    )
    .await;
    assert_eq!(
        support::metric_events(&working_events),
        vec!["team=t1,team_alias=:2"]
    );
    assert_eq!(working_invalidation.log.events(), vec!["invalidate:u1:t1"]);
}

#[tokio::test]
async fn eviction_error_warns() {
    let writes = vec![support::team_write(
        "t1",
        &["u1", "u2"],
        &[],
        vec![
            support::member("u1", MemberRole::User),
            support::member("u2", MemberRole::User),
        ],
    )];
    let invalidated = support::FakeInvalidation::new();
    invalidated.fail("u2");
    let settings = PrometheusLabelSettings::with_defaults();
    let (gauge, events) = support::recording_gauge();
    let (guard, log) = support::capture_log();
    publish_team_writes(
        &writes,
        Some(&gauge),
        support::labels(&settings),
        &invalidated,
    )
    .await;
    drop(guard);
    assert_eq!(
        support::metric_events(&events),
        vec!["team=t1,team_alias=:2"]
    );
    let mut called = invalidated.log.events();
    called.sort();
    assert_eq!(called, vec!["invalidate:u1:t1", "invalidate:u2:t1"]);
    let text = support::logged_text(&log);
    assert!(text.contains("cache eviction failed"), "{text}");
    assert!(text.contains("Store"), "{text}");
}

#[tokio::test]
async fn failed_detach_retains_stale_teams() {
    let users = support::FakeUsers::new();
    users.seed_teams("u1", &["t1", "t2"]);
    users.seed_teams("u2", &["t1", "t2"]);
    users.fail_update("u1");
    let prepared = vec![
        support::prepared(
            support::blank("u1"),
            0,
            vec![
                support::request_team("t1", TeamUserRole::User),
                support::request_team("t2", TeamUserRole::User),
            ],
        ),
        support::prepared(
            support::blank("u2"),
            1,
            vec![
                support::request_team("t1", TeamUserRole::User),
                support::request_team("t2", TeamUserRole::User),
            ],
        ),
    ];
    let mut writes = IndexMap::new();
    writes.insert(
        "t1".to_owned(),
        support::team_write("t1", &["u1", "u2"], &[], Vec::new()),
    );
    writes.insert(
        "t2".to_owned(),
        support::team_write("t2", &["u2"], &[("u1", "locked")], Vec::new()),
    );
    let (guard, log) = support::capture_log();
    detach_failed_teams(&users, &prepared, &writes)
        .await
        .expect("the detach");
    drop(guard);
    assert_eq!(users.teams("u1"), vec!["t1", "t2"]);
    assert_eq!(users.teams("u2"), vec!["t1", "t2"]);
    assert_eq!(users.events(), vec!["update:u1"]);
    let text = support::logged_text(&log);
    assert!(
        text.contains("could not detach failed teams from user"),
        "{text}"
    );
    assert!(text.contains("Store"), "{text}");
}

#[tokio::test]
async fn postgres_pinned_rows() {
    postgres::pinned_rows().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    postgres::failure_effects().await;
}
