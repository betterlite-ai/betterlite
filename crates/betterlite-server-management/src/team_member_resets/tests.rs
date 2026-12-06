#![cfg(test)]

use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::team_access::caller::TeamCaller;
use rust_decimal::Decimal;

use super::error::{NOT_A_FLOAT, NOT_FINITE, ResetError, SELF_RESET};
use super::fixtures::fakes::{FakeAccess, FakeDb, FakeDefaults, FakeInvalidation};
use super::fixtures::harness::Harness;
use super::fixtures::rows::{membership_object, team_object};
use super::request::reset_spend_target;
use super::value::ResetTarget;

mod postgres_support;

fn amount(text: &str) -> Decimal {
    text.parse::<Decimal>().expect("the test amount")
}

fn caller(user_id: &str, role: UserRole) -> TeamCaller {
    TeamCaller {
        user_id: Some(user_id.to_owned()),
        user_role: Some(role),
        team_id: None,
        team_service_account: false,
    }
}

fn admin() -> TeamCaller {
    caller("admin", UserRole::ProxyAdmin)
}

fn harness_with_membership(spend: &str, max_budget: Option<&str>) -> Harness {
    let limit = max_budget.map(amount);
    let membership = membership_object(
        "u",
        "t",
        Some(amount(spend)),
        limit.map(|_limit| "member-budget"),
        limit,
    );
    Harness::new(
        Some(team_object("t", None).expect("the test team row")),
        Some(membership),
    )
}

#[tokio::test]
async fn no_database() {
    let harness = Harness {
        database: false,
        ..Harness::new(None, None)
    };
    let error = harness
        .spend(&admin(), "t", "u", ResetTarget::Number(Decimal::ZERO))
        .await
        .expect_err("no database");
    assert_eq!(error.status(), Some(500));
    assert!(matches!(error, ResetError::NoDatabase));
    assert!(harness.teams.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn budget_no_database() {
    let harness = Harness {
        database: false,
        ..Harness::new(None, None)
    };
    let error = harness
        .budget(&admin(), "t", "u")
        .await
        .expect_err("no database");
    assert_eq!(error.status(), Some(500));
    assert!(matches!(error, ResetError::NoDatabase));
    assert!(harness.teams.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn team_scope_denied() {
    let harness = Harness {
        access: FakeAccess::new(false),
        ..harness_with_membership("5", None)
    };
    let error = harness
        .spend(&admin(), "t", "u", ResetTarget::Number(Decimal::ZERO))
        .await
        .expect_err("not an admin");
    assert_eq!(error.status(), Some(403));
    assert!(matches!(error, ResetError::AccessDenied));
    assert_eq!(*harness.access.calls.lock().unwrap(), 1);
    assert!(harness.db.member_reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn budget_scope_denied() {
    let harness = Harness {
        access: FakeAccess::new(false),
        ..harness_with_membership("5", None)
    };
    let error = harness
        .budget(&admin(), "t", "u")
        .await
        .expect_err("not an admin");
    assert_eq!(error.status(), Some(403));
    assert!(matches!(error, ResetError::AccessDenied));
    assert_eq!(*harness.access.calls.lock().unwrap(), 1);
    assert!(harness.db.member_reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn member_missing() {
    let harness = Harness::new(
        Some(team_object("t", None).expect("the test team row")),
        Some(membership_object(
            "u",
            "other",
            Some(Decimal::ZERO),
            None,
            None,
        )),
    );
    let error = harness
        .spend(&admin(), "t", "u", ResetTarget::Number(Decimal::ZERO))
        .await
        .expect_err("not a member");
    assert_eq!(error.status(), Some(404));
    assert_eq!(error.to_string(), "User u is not a member of team t.");
    assert!(harness.db.spend_writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn budget_member_missing() {
    let harness = Harness::new(
        Some(team_object("t", None).expect("the test team row")),
        Some(membership_object(
            "u",
            "other",
            Some(Decimal::ZERO),
            None,
            None,
        )),
    );
    let error = harness
        .budget(&admin(), "t", "u")
        .await
        .expect_err("not a member");
    assert_eq!(error.status(), Some(404));
    assert_eq!(error.to_string(), "User u is not a member of team t.");
    assert!(harness.db.budget_writes.lock().unwrap().is_empty());
    assert!(harness.db.budget_reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn self_reset_denied() {
    let harness = harness_with_membership("5", None);
    let error = harness
        .spend(
            &caller("u", UserRole::InternalUser),
            "t",
            "u",
            ResetTarget::Number(Decimal::ZERO),
        )
        .await
        .expect_err("own spend");
    assert_eq!(error.status(), Some(403));
    assert_eq!(error.to_string(), SELF_RESET);
    assert!(matches!(error, ResetError::SelfReset));
    assert!(harness.db.member_reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn proxy_self_spend_allowed() {
    let harness = harness_with_membership("5", None);
    let response = harness
        .spend(
            &caller("u", UserRole::ProxyAdmin),
            "t",
            "u",
            ResetTarget::Number(amount("1")),
        )
        .await
        .expect("a proxy admin resets its own spend");
    assert_eq!(response.spend, amount("1"));
    assert_eq!(response.previous_spend, amount("5"));
}

#[tokio::test]
async fn own_budget_allowed() {
    let harness = Harness::new(
        Some(team_object("t", None).expect("the test team row")),
        Some(membership_object("u", "t", Some(Decimal::ZERO), None, None)),
    );
    let response = harness
        .budget(&caller("u", UserRole::InternalUser), "t", "u")
        .await
        .expect("the budget reset has no self check");
    assert_eq!(response.budget_id, None);
    assert_eq!(response.budget_source, "none");
}

#[tokio::test]
async fn negative_spend() {
    let harness = harness_with_membership("5", None);
    let error = harness
        .spend(&admin(), "t", "u", ResetTarget::Number(amount("-1")))
        .await
        .expect_err("negative");
    assert_eq!(error.status(), Some(400));
    assert_eq!(error.to_string(), NOT_FINITE);
    assert!(harness.db.spend_writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn nonfinite_spend() {
    let harness = harness_with_membership("5", None);
    let error = harness
        .spend(&admin(), "t", "u", ResetTarget::NonFinite)
        .await
        .expect_err("nonfinite");
    assert_eq!(error.status(), Some(400));
    assert_eq!(error.to_string(), NOT_FINITE);
}

#[tokio::test]
async fn wrong_reset_type() {
    let value: JsonValue = serde_json::from_str(r#""abc""#).expect("the test JSON");
    let error = ResetTarget::from_json(&value).expect_err("a string");
    assert_eq!(error.status(), Some(400));
    assert_eq!(error.to_string(), NOT_A_FLOAT);
}

#[tokio::test]
async fn helper_bool_numeric() {
    let value: JsonValue = serde_json::from_str("true").expect("the test JSON");
    let target = ResetTarget::from_json(&value).expect("a bool is an int");
    assert_eq!(target, ResetTarget::Number(Decimal::ONE));
    let harness = harness_with_membership("5", None);
    let response = harness
        .spend(&admin(), "t", "u", target)
        .await
        .expect("the helper accepts a bool");
    assert_eq!(response.spend, Decimal::ONE);
    assert_eq!(response.previous_spend, amount("5"));
}

#[tokio::test]
async fn above_current_spend() {
    let harness = harness_with_membership("10", Some("100"));
    let error = harness
        .spend(&admin(), "t", "u", ResetTarget::Number(amount("11")))
        .await
        .expect_err("past the tracked spend");
    assert_eq!(error.status(), Some(400));
    assert_eq!(
        error.to_string(),
        "reset_to (11) must be <= current spend (10)"
    );
}

#[tokio::test]
async fn above_budget() {
    let harness = harness_with_membership("10", Some("4"));
    let error = harness
        .spend(&admin(), "t", "u", ResetTarget::Number(amount("5")))
        .await
        .expect_err("past the member budget");
    assert_eq!(error.status(), Some(400));
    assert_eq!(error.to_string(), "reset_to (5) must be <= budget (4)");
}

#[tokio::test]
async fn validation_order() {
    let harness = harness_with_membership("10", Some("4"));
    let error = harness
        .spend(&admin(), "t", "u", ResetTarget::Number(amount("11")))
        .await
        .expect_err("past both");
    assert!(error.to_string().contains("must be <= current spend"));
}

#[tokio::test]
async fn equality_allowed() {
    let harness = harness_with_membership("5", Some("5"));
    let response = harness
        .spend(&admin(), "t", "u", ResetTarget::Number(amount("5")))
        .await
        .expect("equal values pass");
    assert_eq!(response.spend, amount("5"));
    assert_eq!(response.max_budget, Some(amount("5")));
}

#[tokio::test]
async fn null_spend_zero() {
    let harness = Harness::new(
        Some(team_object("t", None).expect("the test team row")),
        Some(membership_object("u", "t", None, None, None)),
    );
    let response = harness
        .spend(&admin(), "t", "u", ResetTarget::Number(Decimal::ZERO))
        .await
        .expect("a null spend counts as zero");
    assert_eq!(response.previous_spend, Decimal::ZERO);
    assert_eq!(response.spend, Decimal::ZERO);
}

#[tokio::test]
async fn missing_budget_uncapped() {
    let harness = harness_with_membership("5", None);
    let response = harness
        .spend(&admin(), "t", "u", ResetTarget::Number(amount("5")))
        .await
        .expect("no budget row caps nothing");
    assert_eq!(response.max_budget, None);
}

#[tokio::test]
async fn reset_zero() {
    let harness = harness_with_membership("3.5", Some("10"));
    let response = harness
        .spend(&admin(), "t", "u", ResetTarget::Number(Decimal::ZERO))
        .await
        .expect("zero passes");
    assert_eq!(response.spend, Decimal::ZERO);
    assert_eq!(response.previous_spend, amount("3.5"));
    assert_eq!(response.max_budget, Some(amount("10")));
    assert_eq!(harness.db.spend(), Some(Decimal::ZERO));
    assert_eq!(
        serde_json::to_string(&response).unwrap(),
        r#"{"team_id":"t","user_id":"u","spend":0.0,"previous_spend":3.5,"max_budget":10.0}"#
    );
    assert_eq!(
        harness.invalidation.calls.lock().unwrap().clone(),
        vec![Some(Decimal::ZERO)]
    );
}

#[tokio::test]
async fn reset_response_fields() {
    let harness = harness_with_membership("2.25", Some("9"));
    let response = harness
        .spend(&admin(), "t", "u", ResetTarget::Number(amount("1.5")))
        .await
        .expect("a reset");
    assert_eq!(response.team_id, "t");
    assert_eq!(response.user_id, "u");
    assert_eq!(response.spend, amount("1.5"));
    assert_eq!(response.previous_spend, amount("2.25"));
    assert_eq!(response.max_budget, Some(amount("9")));
    assert_eq!(
        serde_json::to_string(&response).unwrap(),
        r#"{"team_id":"t","user_id":"u","spend":1.5,"previous_spend":2.25,"max_budget":9.0}"#
    );
}

#[tokio::test]
async fn numeric_string_reset() {
    let body: JsonValue = serde_json::from_str(r#"{"reset_to": "2.5"}"#).expect("the test JSON");
    let target = reset_spend_target(&body).expect("the request model accepts a numeric string");
    let harness = harness_with_membership("5", None);
    let response = harness
        .spend(&admin(), "t", "u", target)
        .await
        .expect("a numeric string resets");
    assert_eq!(response.spend, amount("2.5"));
}

#[tokio::test]
async fn missing_reset_to_422() {
    let body: JsonValue = serde_json::from_str("{}").expect("the test JSON");
    let error = reset_spend_target(&body).expect_err("no target");
    assert_eq!(error.status(), Some(422));
    assert!(matches!(error, ResetError::RequestValidation { .. }));
}

#[tokio::test]
async fn bool_reset_422() {
    let body: JsonValue = serde_json::from_str(r#"{"reset_to": true}"#).expect("the test JSON");
    let error = reset_spend_target(&body).expect_err("a bool");
    assert_eq!(error.status(), Some(422));
}

#[tokio::test]
async fn counter_publication() {
    let harness = harness_with_membership("5", None);
    harness
        .spend(&admin(), "t", "u", ResetTarget::Number(amount("2")))
        .await
        .expect("a reset");
    assert_eq!(
        harness.invalidation.calls.lock().unwrap().clone(),
        vec![Some(amount("2"))]
    );
    assert_eq!(
        *harness.invalidation.counter.lock().unwrap(),
        Some(amount("2"))
    );
}

#[tokio::test]
async fn member_spend_only() {
    let harness = harness_with_membership("5", None);
    harness
        .spend(&admin(), "t", "u", ResetTarget::Number(amount("2")))
        .await
        .expect("a reset");
    assert_eq!(
        harness.db.spend_writes.lock().unwrap().clone(),
        vec![amount("2")]
    );
    assert!(harness.db.budget_writes.lock().unwrap().is_empty());
    assert!(
        !harness
            .db
            .budget_reads
            .lock()
            .unwrap()
            .iter()
            .any(|read| read == "member-budget")
    );
}

#[tokio::test]
async fn spend_cache_failure_committed() {
    let harness = Harness {
        invalidation: FakeInvalidation::new().failing(),
        ..harness_with_membership("5", None)
    };
    let error = harness
        .spend(&admin(), "t", "u", ResetTarget::Number(amount("2")))
        .await
        .expect_err("the counter stays stale");
    assert_eq!(error.status(), Some(503));
    assert!(matches!(error, ResetError::SpendResetUnavailable(_)));
    assert_eq!(harness.db.spend(), Some(amount("2")));
    assert_eq!(
        *harness.invalidation.counter.lock().unwrap(),
        Some(amount("2"))
    );
}

#[tokio::test]
async fn write_failure_surfaces() {
    let harness = Harness {
        db: FakeDb::new(Some(membership_object(
            "u",
            "t",
            Some(amount("5")),
            None,
            None,
        )))
        .failing_writes(),
        ..harness_with_membership("5", None)
    };
    let error = harness
        .spend(&admin(), "t", "u", ResetTarget::Number(amount("2")))
        .await
        .expect_err("the injected write failure");
    assert_eq!(error.status(), None);
    assert!(matches!(error, ResetError::Database(_)));
    assert!(harness.invalidation.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn reset_member_default() {
    let harness = Harness {
        defaults: FakeDefaults::new(Some("default-1")),
        db: FakeDb::new(Some(membership_object(
            "u",
            "t",
            Some(Decimal::ZERO),
            Some("own-2"),
            None,
        )))
        .with_budgets(&["default-1"]),
        ..Harness::new(
            Some(team_object("t", None).expect("the test team row")),
            None,
        )
    };
    let response = harness
        .budget(&admin(), "t", "u")
        .await
        .expect("restore the inherited budget");
    assert_eq!(response.budget_id.as_deref(), Some("default-1"));
    assert_eq!(response.previous_budget_id.as_deref(), Some("own-2"));
    assert_eq!(response.budget_source, "team_default");
    assert_eq!(
        harness.db.budget_writes.lock().unwrap().clone(),
        vec![Some("default-1".to_owned())]
    );
    assert_eq!(harness.db.member_reads.lock().unwrap().clone(), vec![false]);
}

#[tokio::test]
async fn shared_budget_unmodified() {
    let harness = Harness {
        defaults: FakeDefaults::new(Some("default-1")),
        db: FakeDb::new(Some(membership_object(
            "u",
            "t",
            Some(amount("5")),
            Some("own-2"),
            Some(amount("7")),
        )))
        .with_budgets(&["default-1"]),
        ..Harness::new(
            Some(team_object("t", None).expect("the test team row")),
            None,
        )
    };
    harness.budget(&admin(), "t", "u").await.expect("a link");
    assert!(harness.db.spend_writes.lock().unwrap().is_empty());
    assert_eq!(harness.db.spend(), Some(amount("5")));
    assert_eq!(harness.db.budget_writes.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn budget_reset_keeps_spend() {
    let harness = Harness {
        defaults: FakeDefaults::new(None),
        db: FakeDb::new(Some(membership_object(
            "u",
            "t",
            Some(amount("5")),
            Some("own-2"),
            None,
        ))),
        ..Harness::new(
            Some(team_object("t", None).expect("the test team row")),
            None,
        )
    };
    harness
        .budget(&admin(), "t", "u")
        .await
        .expect("a disconnect");
    assert!(harness.db.spend_writes.lock().unwrap().is_empty());
    assert_eq!(harness.db.spend(), Some(amount("5")));
}

#[tokio::test]
async fn dangling_default_disconnect() {
    let harness = Harness {
        defaults: FakeDefaults::new(Some("gone")),
        db: FakeDb::new(Some(membership_object(
            "u",
            "t",
            Some(amount("5")),
            Some("own-2"),
            None,
        ))),
        ..Harness::new(
            Some(team_object("t", None).expect("the test team row")),
            None,
        )
    };
    let response = harness
        .budget(&admin(), "t", "u")
        .await
        .expect("a dangling reference disconnects");
    assert_eq!(response.budget_id, None);
    assert_eq!(response.budget_source, "none");
    assert_eq!(harness.db.budget_writes.lock().unwrap().clone(), vec![None]);
    assert_eq!(
        harness.db.budget_reads.lock().unwrap().clone(),
        vec!["gone".to_owned()]
    );
}

#[tokio::test]
async fn empty_default_budget_id_queries_the_table() {
    let harness = Harness {
        defaults: FakeDefaults::new(Some("")),
        db: FakeDb::new(Some(membership_object(
            "u",
            "t",
            Some(amount("5")),
            Some("own-2"),
            None,
        )))
        .with_budgets(&[""]),
        ..Harness::new(
            Some(team_object("t", None).expect("the test team row")),
            None,
        )
    };
    let response = harness
        .budget(&admin(), "t", "u")
        .await
        .expect("an empty string is still an id");
    assert_eq!(response.budget_id.as_deref(), Some(""));
    assert_eq!(response.budget_source, "team_default");
    assert_eq!(
        harness.db.budget_reads.lock().unwrap().clone(),
        vec![String::new()]
    );
}

#[tokio::test]
async fn null_budget_source() {
    let harness = Harness {
        defaults: FakeDefaults::new(None),
        db: FakeDb::new(Some(membership_object(
            "u",
            "t",
            Some(amount("5")),
            Some("own-2"),
            None,
        ))),
        ..Harness::new(
            Some(team_object("t", None).expect("the test team row")),
            None,
        )
    };
    let response = harness
        .budget(&admin(), "t", "u")
        .await
        .expect("a disconnect");
    assert_eq!(response.budget_source, "none");
    assert_eq!(response.budget_id, None);
    assert!(harness.db.budget_reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn budget_cache_without_new_spend() {
    let harness = Harness {
        defaults: FakeDefaults::new(None),
        db: FakeDb::new(Some(membership_object(
            "u",
            "t",
            Some(amount("5")),
            Some("own-2"),
            None,
        ))),
        ..Harness::new(
            Some(team_object("t", None).expect("the test team row")),
            None,
        )
    };
    harness
        .budget(&admin(), "t", "u")
        .await
        .expect("a disconnect");
    assert_eq!(
        harness.invalidation.calls.lock().unwrap().clone(),
        vec![None]
    );
    assert_eq!(*harness.invalidation.counter.lock().unwrap(), None);
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let harness = postgres_support::Harness::open().await;
    harness.seed_member("t", "u", 5.0_f64, None).await;
    harness.seed_budget("default-1", Some(10.0_f64)).await;
    let resets = harness.resets();
    let access = FakeAccess::new(true);
    let defaults = FakeDefaults::new(Some("default-1"));
    let invalidation = FakeInvalidation::new();
    let service = super::service::MemberResets {
        database: Some(&resets),
        teams: &resets,
        access: &access,
        defaults: &defaults,
        invalidation: &invalidation,
    };
    let caller = admin();
    let spent = service
        .reset_spend(&caller, "t", "u", ResetTarget::Number(amount("2")))
        .await
        .expect("the pinned spend reset");
    assert_eq!(spent.spend, amount("2"));
    assert_eq!(spent.previous_spend, amount("5"));
    assert_eq!(spent.max_budget, None);
    assert_eq!(harness.spend("t", "u").await.to_bits(), 2.0_f64.to_bits());
    let linked = service
        .reset_budget(&caller, "t", "u")
        .await
        .expect("the pinned budget restore");
    assert_eq!(linked.budget_id.as_deref(), Some("default-1"));
    assert_eq!(linked.previous_budget_id, None);
    assert_eq!(linked.budget_source, "team_default");
    assert_eq!(
        harness.budget_id("t", "u").await.as_deref(),
        Some("default-1")
    );
    assert_eq!(harness.spend("t", "u").await.to_bits(), 2.0_f64.to_bits());
    harness.close().await;
}

#[tokio::test]
async fn postgres_dangling_default_disconnects() {
    let harness = postgres_support::Harness::open().await;
    harness.seed_member("t", "u", 5.0_f64, None).await;
    let resets = harness.resets();
    let access = FakeAccess::new(true);
    let defaults = FakeDefaults::new(Some("missing-9"));
    let invalidation = FakeInvalidation::new();
    let service = super::service::MemberResets {
        database: Some(&resets),
        teams: &resets,
        access: &access,
        defaults: &defaults,
        invalidation: &invalidation,
    };
    let caller = admin();
    let disconnected = service
        .reset_budget(&caller, "t", "u")
        .await
        .expect("a dangling default disconnects");
    assert_eq!(disconnected.budget_id, None);
    assert_eq!(harness.budget_id("t", "u").await, None);
    harness.close().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    let harness = postgres_support::Harness::open().await;
    harness.seed_member("t", "u", 5.0_f64, None).await;
    harness.fail_membership_updates().await;
    harness.mark_failure().await;
    let resets = harness.resets();
    let access = FakeAccess::new(true);
    let defaults = FakeDefaults::new(None);
    let invalidation = FakeInvalidation::new();
    let caller = admin();
    let service = super::service::MemberResets {
        database: Some(&resets),
        teams: &resets,
        access: &access,
        defaults: &defaults,
        invalidation: &invalidation,
    };
    let error = service
        .reset_spend(&caller, "t", "u", ResetTarget::Number(amount("2")))
        .await
        .expect_err("the injected write failure");
    assert_eq!(error.status(), None);
    assert_eq!(harness.spend("t", "u").await.to_bits(), 5.0_f64.to_bits());
    assert!(invalidation.calls.lock().unwrap().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn postgres_counter_failure_after_commit() {
    let harness = postgres_support::Harness::open().await;
    harness.seed_member("t", "u", 5.0_f64, None).await;
    let resets = harness.resets();
    let access = FakeAccess::new(true);
    let defaults = FakeDefaults::new(None);
    let invalidation = FakeInvalidation::new().failing();
    let caller = admin();
    let service = super::service::MemberResets {
        database: Some(&resets),
        teams: &resets,
        access: &access,
        defaults: &defaults,
        invalidation: &invalidation,
    };
    let error = service
        .reset_spend(&caller, "t", "u", ResetTarget::Number(amount("2")))
        .await
        .expect_err("the failed counter write");
    assert_eq!(error.status(), Some(503));
    assert_eq!(harness.spend("t", "u").await.to_bits(), 2.0_f64.to_bits());
    assert_eq!(*invalidation.counter.lock().unwrap(), Some(amount("2")));
    harness.close().await;
}
