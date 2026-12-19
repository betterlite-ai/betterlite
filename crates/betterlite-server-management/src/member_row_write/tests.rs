#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "each name states one LiteLLM behavior and asserts it end to end"
)]

use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::membership::MembershipBudget;
use betterlite_server_base::key_fields::values::Amount;
use rust_decimal::Decimal;
use serde_json::Number;
use uuid::Uuid;

use super::error::{MISSING_USER, MULTIPLE_USERS, MemberRowWriteError};
use super::fixtures::budgets::FakeBudget;
use super::fixtures::fakes::{Call, FakeTables};
use super::fixtures::rows::stored_user;
use super::ports::MemberTableWrites as _;
use super::service::add_new_member;
use super::transaction::TransactionMemberTables;

mod postgres_support;
mod support;

use postgres_support::{Harness, UserSeed};
use support::{
    COUNT_BY_EMAIL, COUNT_MEMBERSHIPS, COUNT_USERS, SELECT_MEMBERSHIP_BUDGET,
    SELECT_MEMBERSHIP_SPEND, SELECT_MEMBERSHIP_TOTAL_SPEND, SELECT_PRIMARY_KEY_COLUMNS,
    budget_calls, email_lookups, member, membership_call, money, number, params,
    recent_budget_call, recorded_calls, request, settings, string, table_user, written_user,
};

#[tokio::test]
async fn defaults_missing_null_and_zero() {
    let configured = settings(Some("100"), Some("30d"));
    let suppressed_params = params(vec![
        ("max_budget", JsonData::Null),
        ("budget_duration", JsonData::Null),
    ]);
    let suppressed = FakeTables::default();
    let suppressed_request = request(member(Some("u-null"), None), "team");
    add_new_member(
        &configured,
        Some(&suppressed_params),
        &suppressed_request,
        &suppressed,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the suppressed defaults");
    let suppressed_create = written_user(&recorded_calls(&suppressed));
    assert!(!suppressed_create.contains_key("max_budget"));
    assert!(!suppressed_create.contains_key("budget_duration"));
    assert_eq!(
        suppressed_create.get("models"),
        Some(&JsonData::Array(Vec::new()))
    );

    let missing = FakeTables::default();
    let missing_request = request(member(Some("u-missing"), None), "team");
    add_new_member(
        &configured,
        None,
        &missing_request,
        &missing,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the global defaults");
    let missing_create = written_user(&recorded_calls(&missing));
    assert_eq!(number(&missing_create, "max_budget"), Some(100.0_f64));
    assert_eq!(
        string(&missing_create, "budget_duration").as_deref(),
        Some("30d")
    );
    let missing_row = table_user(&missing, "u-missing").expect("the stored row");
    assert_eq!(missing_row.max_budget, Some(money("100")));
    assert_eq!(missing_row.budget_duration.as_deref(), Some("30d"));

    let zero_params = params(vec![("max_budget", JsonData::Number(Number::from(0_i32)))]);
    let zero = FakeTables::default();
    let zero_request = request(member(Some("u-zero"), None), "team");
    add_new_member(
        &configured,
        Some(&zero_params),
        &zero_request,
        &zero,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the zero budget");
    let zero_create = written_user(&recorded_calls(&zero));
    assert_eq!(number(&zero_create, "max_budget"), Some(0.0_f64));
    let zero_row = table_user(&zero, "u-zero").expect("the stored row");
    assert_eq!(zero_row.max_budget, Some(Decimal::ZERO));
}

#[tokio::test]
async fn supplied_email_truthiness() {
    let configured = params(vec![(
        "user_email",
        JsonData::String("config@example.com".to_owned()),
    )]);
    let defaults = settings(None, None);

    let empty = FakeTables::default();
    let empty_request = request(member(None, Some("")), "team");
    add_new_member(
        &defaults,
        Some(&configured),
        &empty_request,
        &empty,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the empty email");
    let empty_create = written_user(&recorded_calls(&empty));
    assert_eq!(
        string(&empty_create, "user_email").as_deref(),
        Some("config@example.com")
    );

    let given = FakeTables::default();
    let given_request = request(member(None, Some("given@example.com")), "team");
    add_new_member(
        &defaults,
        Some(&configured),
        &given_request,
        &given,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the given email");
    let given_create = written_user(&recorded_calls(&given));
    assert_eq!(
        string(&given_create, "user_email").as_deref(),
        Some("given@example.com")
    );

    let by_id = FakeTables::default();
    let id_request = request(member(Some("u1"), Some("given@example.com")), "team");
    add_new_member(
        &defaults,
        Some(&configured),
        &id_request,
        &by_id,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the id member");
    let id_create = written_user(&recorded_calls(&by_id));
    // the id branch never forwards the member's email, so the configured one still applies
    assert_eq!(
        string(&id_create, "user_email").as_deref(),
        Some("config@example.com")
    );
}

#[tokio::test]
async fn fixed_internal_user_role() {
    let configured = params(vec![
        ("user_id", JsonData::String("configured-id".to_owned())),
        ("user_role", JsonData::String("proxy_admin".to_owned())),
    ]);
    let tables = FakeTables::default();
    let member_request = request(member(Some("chosen-id"), None), "team");
    add_new_member(
        &settings(None, None),
        Some(&configured),
        &member_request,
        &tables,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the member");
    let create = written_user(&recorded_calls(&tables));
    assert_eq!(string(&create, "user_id").as_deref(), Some("chosen-id"));
    assert_eq!(
        string(&create, "user_role").as_deref(),
        Some("internal_user")
    );
}

#[tokio::test]
async fn id_precedes_email() {
    let tables = FakeTables::default();
    let member_request = request(member(Some("id-wins"), Some("member@example.com")), "team");
    add_new_member(
        &settings(None, None),
        None,
        &member_request,
        &tables,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the member");
    let calls = recorded_calls(&tables);
    assert!(matches!(calls.first(), Some(Call::UpsertUser(_))));
    assert!(matches!(calls.get(1), Some(Call::AppendTeam { .. })));
    assert_eq!(email_lookups(&calls), 0);
    // an empty supplied id is still a supplied id: the id branch runs without an email lookup
    let empty_tables = FakeTables::default();
    let empty_request = request(member(Some(""), Some("member@example.com")), "team");
    add_new_member(
        &settings(None, None),
        None,
        &empty_request,
        &empty_tables,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the empty id member");
    let empty_calls = recorded_calls(&empty_tables);
    assert!(matches!(empty_calls.first(), Some(Call::UpsertUser(_))));
    assert_eq!(email_lookups(&empty_calls), 0);
    let empty_create = written_user(&empty_calls);
    assert_eq!(string(&empty_create, "user_id").as_deref(), Some(""));
}

#[tokio::test]
async fn user_defaults_not_overwritten() {
    let harness = Harness::open().await;
    let teams = vec!["t0".to_owned()];
    let models = vec!["gpt-old".to_owned()];
    harness
        .seed_user(&UserSeed {
            user_id: "u1",
            email: Some("old@example.com"),
            teams: &teams,
            models: &models,
            max_budget: Some(money("7.5")),
            user_role: Some("proxy_admin"),
            budget_duration: Some("1d"),
        })
        .await;
    let configured = params(vec![
        (
            "models",
            JsonData::Array(vec![JsonData::String("gpt-new".to_owned())]),
        ),
        ("user_email", JsonData::String("new@example.com".to_owned())),
    ]);
    let tables = harness.tables();
    let member_request = request(member(Some("u1"), None), "t1");
    let result = add_new_member(
        &settings(Some("100"), Some("30d")),
        Some(&configured),
        &member_request,
        &tables,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the existing member");
    assert_eq!(result.user.user_email.as_deref(), Some("old@example.com"));
    assert_eq!(result.user.max_budget, Some(money("7.5")));
    assert_eq!(result.user.user_role.as_deref(), Some("proxy_admin"));
    assert_eq!(result.user.teams, teams);
    let stored = harness.user("u1").await.expect("the stored user");
    assert_eq!(stored.teams, vec!["t0".to_owned(), "t1".to_owned()]);
    assert_eq!(stored.user_email.as_deref(), Some("old@example.com"));
    assert_eq!(stored.max_budget, Some(money("7.5")));
    let memberships: i64 = harness.one(COUNT_MEMBERSHIPS, &[&"u1"]).await;
    assert_eq!(memberships, 1);
    harness.close().await;
}

#[tokio::test]
async fn concurrent_id_upsert() {
    let harness = Harness::open().await;
    let first = harness.tables();
    let second = harness.tables();
    let first_budget = FakeBudget::resolving(None);
    let second_budget = FakeBudget::resolving(None);
    let same_member = member(Some("concurrent-user"), None);
    let first_request = request(same_member, "team");
    let second_request = request(same_member, "team");
    let defaults = settings(None, None);
    let (first_result, second_result) = tokio::join!(
        add_new_member(&defaults, None, &first_request, &first, &first_budget),
        add_new_member(&defaults, None, &second_request, &second, &second_budget),
    );
    first_result.expect("the first member");
    second_result.expect("the second member");
    let count: i64 = harness.one(COUNT_USERS, &[&"concurrent-user"]).await;
    assert_eq!(count, 1);
    let stored = harness.user("concurrent-user").await.expect("the user row");
    assert_eq!(stored.teams, vec!["team".to_owned()]);
    let memberships: i64 = harness.one(COUNT_MEMBERSHIPS, &[&"concurrent-user"]).await;
    assert_eq!(memberships, 1);
    harness.close().await;
}

#[tokio::test]
async fn concurrent_same_and_different_team_append() {
    let harness = Harness::open().await;
    let teams: Vec<String> = Vec::new();
    let models: Vec<String> = Vec::new();
    harness
        .seed_user(&UserSeed {
            user_id: "u1",
            email: None,
            teams: &teams,
            models: &models,
            max_budget: None,
            user_role: None,
            budget_duration: None,
        })
        .await;
    let first = harness.tables();
    let second = harness.tables();
    let third = harness.tables();
    let first_budget = FakeBudget::resolving(None);
    let second_budget = FakeBudget::resolving(None);
    let third_budget = FakeBudget::resolving(None);
    let same_member = member(Some("u1"), None);
    let first_request = request(same_member, "team-a");
    let second_request = request(same_member, "team-a");
    let third_request = request(same_member, "team-b");
    let defaults = settings(None, None);
    let (first_result, second_result, third_result) = tokio::join!(
        add_new_member(&defaults, None, &first_request, &first, &first_budget),
        add_new_member(&defaults, None, &second_request, &second, &second_budget),
        add_new_member(&defaults, None, &third_request, &third, &third_budget),
    );
    first_result.expect("the first append");
    second_result.expect("the second append");
    third_result.expect("the other team");
    let stored = harness.user("u1").await.expect("the stored user");
    let mut sorted = stored.teams.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        vec!["team-a".to_owned(), "team-b".to_owned()],
        "each team appears once"
    );
    harness.close().await;
}

#[tokio::test]
async fn returned_user_is_preappend_snapshot() {
    let harness = Harness::open().await;
    let teams = vec!["t0".to_owned()];
    let models: Vec<String> = Vec::new();
    harness
        .seed_user(&UserSeed {
            user_id: "u1",
            email: None,
            teams: &teams,
            models: &models,
            max_budget: None,
            user_role: None,
            budget_duration: None,
        })
        .await;
    let tables = harness.tables();
    let member_request = request(member(Some("u1"), None), "t1");
    let result = add_new_member(
        &settings(None, None),
        None,
        &member_request,
        &tables,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the member");
    assert_eq!(result.user.teams, vec!["t0".to_owned()]);
    let stored = harness.user("u1").await.expect("the stored user");
    assert_eq!(stored.teams, vec!["t0".to_owned(), "t1".to_owned()]);
    harness.close().await;
}

#[tokio::test]
async fn email_none_zero_one_many_rows() {
    let none_tables = FakeTables::default();
    let none_budget = FakeBudget::resolving(None);
    let none_request = request(member(None, None), "team");
    let none_error = add_new_member(
        &settings(None, None),
        None,
        &none_request,
        &none_tables,
        &none_budget,
    )
    .await
    .expect_err("no member rows are written");
    assert!(matches!(none_error, MemberRowWriteError::MissingUser));
    assert_eq!(budget_calls(&none_budget).len(), 1);
    assert!(
        !recorded_calls(&none_tables)
            .iter()
            .any(|call| matches!(call, Call::UpsertMembership { .. }))
    );

    let zero_tables = FakeTables::default();
    let zero_request = request(member(None, Some("new@example.com")), "team");
    let zero_result = add_new_member(
        &settings(None, None),
        None,
        &zero_request,
        &zero_tables,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the created member");
    assert_eq!(
        zero_result.user.user_email.as_deref(),
        Some("new@example.com")
    );
    assert_eq!(
        zero_result.user.teams,
        vec!["team".to_owned()],
        "a created user starts with the team"
    );
    let generated = Uuid::parse_str(&zero_result.user.user_id).expect("the generated user id");
    assert_eq!(generated.to_string(), zero_result.user.user_id);
    let zero_calls = recorded_calls(&zero_tables);
    assert!(matches!(
        zero_calls.first(),
        Some(Call::FindUsersByEmail(email)) if email == "new@example.com"
    ));
    assert!(matches!(zero_calls.get(1), Some(Call::CreateUser(_))));

    let one_tables = FakeTables::with_users(vec![stored_user(
        "existing",
        Some("one@example.com"),
        vec!["t0".to_owned()],
    )]);
    let one_request = request(member(None, Some("one@example.com")), "team");
    let one_result = add_new_member(
        &settings(None, None),
        None,
        &one_request,
        &one_tables,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the existing member");
    assert_eq!(one_result.user.user_id, "existing");
    assert_eq!(one_result.user.teams, vec!["t0".to_owned()]);
    let existing_row = table_user(&one_tables, "existing").expect("the stored row");
    assert_eq!(existing_row.teams, vec!["t0".to_owned(), "team".to_owned()]);

    let many_tables = FakeTables::with_users(vec![
        stored_user("first", Some("duplicate@example.com"), Vec::new()),
        stored_user("second", Some("duplicate@example.com"), Vec::new()),
    ]);
    let many_budget = FakeBudget::resolving(None);
    let many_request = request(member(None, Some("duplicate@example.com")), "team");
    let many_error = add_new_member(
        &settings(None, None),
        None,
        &many_request,
        &many_tables,
        &many_budget,
    )
    .await
    .expect_err("the duplicate emails");
    assert!(matches!(many_error, MemberRowWriteError::MultipleUsers));
    assert_eq!(many_error.status(), 400);
    assert_eq!(many_error.to_string(), MULTIPLE_USERS);
    assert!(budget_calls(&many_budget).is_empty());
}

#[tokio::test]
async fn email_case_sensitive() {
    let harness = Harness::open().await;
    let teams: Vec<String> = Vec::new();
    let models: Vec<String> = Vec::new();
    harness
        .seed_user(&UserSeed {
            user_id: "seeded",
            email: Some("Case@Example.com"),
            teams: &teams,
            models: &models,
            max_budget: None,
            user_role: None,
            budget_duration: None,
        })
        .await;
    let tables = harness.tables();
    let member_request = request(member(None, Some("case@example.com")), "team");
    let result = add_new_member(
        &settings(None, None),
        None,
        &member_request,
        &tables,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the lower-case member");
    assert_ne!(result.user.user_id, "seeded");
    let exact: i64 = harness.one(COUNT_BY_EMAIL, &[&"Case@Example.com"]).await;
    let lower: i64 = harness.one(COUNT_BY_EMAIL, &[&"case@example.com"]).await;
    assert_eq!(exact, 1);
    assert_eq!(lower, 1);
    // the exact email matches the seeded row, so it appends instead of creating a second one
    let exact_tables = harness.tables();
    let exact_request = request(member(None, Some("Case@Example.com")), "team");
    let exact_result = add_new_member(
        &settings(None, None),
        None,
        &exact_request,
        &exact_tables,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the exact-case member");
    assert_eq!(exact_result.user.user_id, "seeded");
    let exact_after: i64 = harness.one(COUNT_BY_EMAIL, &[&"Case@Example.com"]).await;
    assert_eq!(exact_after, 1);
    harness.close().await;
}

#[tokio::test]
async fn transaction_create_jsonifies() {
    let harness = Harness::open().await;
    let mut client = harness.client().await;
    let transaction = client.transaction().await.expect("the transaction");
    let tables = TransactionMemberTables {
        session: &transaction,
    };
    let mut create = BTreeMap::new();
    create.insert("user_id".to_owned(), JsonData::String("tx-user".to_owned()));
    create.insert(
        "teams".to_owned(),
        JsonData::Array(vec![JsonData::String("team".to_owned())]),
    );
    create.insert(
        "max_budget".to_owned(),
        JsonData::Number(Number::from_f64(7.5).expect("the budget")),
    );
    let mut metadata = BTreeMap::new();
    metadata.insert("source".to_owned(), JsonData::String("sso".to_owned()));
    create.insert("metadata".to_owned(), JsonData::Object(metadata));
    let mut model_spend = BTreeMap::new();
    model_spend.insert("gpt-4o".to_owned(), JsonData::Number(Number::from(5_i32)));
    create.insert("model_spend".to_owned(), JsonData::Object(model_spend));
    let mut model_max_budget = BTreeMap::new();
    model_max_budget.insert("gpt-4o".to_owned(), JsonData::Number(Number::from(2_i32)));
    create.insert(
        "model_max_budget".to_owned(),
        JsonData::Object(model_max_budget),
    );
    let user = tables
        .create_user(&create)
        .await
        .expect("the created row")
        .expect("the returned row");
    assert_eq!(user.user_id, "tx-user");
    assert_eq!(user.max_budget, Some(money("7.5")));
    let payload = user.metadata.expect("the metadata payload");
    assert!(matches!(
        payload.0.get("source"),
        Some(JsonData::String(source)) if source == "sso"
    ));
    let spend = user.model_spend.0.expect("the model spend payload");
    assert_eq!(
        spend.0.get("gpt-4o"),
        Some(&JsonData::Number(Number::from(5_i32)))
    );
    let limits = user.model_max_budget.0.expect("the model limit payload");
    assert_eq!(
        limits.0.get("gpt-4o"),
        Some(&JsonData::Number(Number::from(2_i32)))
    );
    transaction.commit().await.expect("the commit");
    harness.close().await;
}

#[tokio::test]
async fn budget_resolution_receives_all_fields() {
    let tables = FakeTables::default();
    let budget = FakeBudget::resolving(Some("resolved-budget".to_owned()));
    let allowed = vec!["gpt-4o".to_owned()];
    let mut member_request = request(member(Some("u1"), None), "team");
    member_request.max_budget_in_team = Some(Amount(money("0")));
    member_request.allowed_models = Some(&allowed);
    member_request.budget_duration = Some("30d");
    member_request.default_team_budget_id = Some("team-default");
    member_request.auth_user_id = Some("auth-user");
    let result = add_new_member(
        &settings(None, None),
        None,
        &member_request,
        &tables,
        &budget,
    )
    .await
    .expect("the member");
    let call = recent_budget_call(&budget);
    assert_eq!(call.max_budget_in_team, Some(Amount(money("0"))));
    assert_eq!(call.allowed_models, Some(allowed));
    assert_eq!(call.budget_duration.as_deref(), Some("30d"));
    assert_eq!(call.default_team_budget_id.as_deref(), Some("team-default"));
    assert_eq!(call.actor, "auth-user");
    assert!(!call.has_session);
    let (user_id, team_id, budget_id) = membership_call(&recorded_calls(&tables));
    assert_eq!((user_id.as_str(), team_id.as_str()), ("u1", "team"));
    assert_eq!(budget_id.as_deref(), Some("resolved-budget"));
    assert_eq!(
        result.membership.budget_id.as_deref(),
        Some("resolved-budget")
    );

    let fallback_budget = FakeBudget::resolving(None);
    let fallback_tables = FakeTables::default();
    let mut fallback_request = request(member(Some("u2"), None), "team");
    fallback_request.auth_user_id = Some("");
    add_new_member(
        &settings(None, None),
        None,
        &fallback_request,
        &fallback_tables,
        &fallback_budget,
    )
    .await
    .expect("the anonymous member");
    assert_eq!(recent_budget_call(&fallback_budget).actor, "admin");
}

#[tokio::test]
async fn membership_without_budget() {
    let tables = FakeTables::default();
    let budget = FakeBudget::resolving(None);
    let member_request = request(member(Some("u1"), None), "team");
    let result = add_new_member(
        &settings(None, None),
        None,
        &member_request,
        &tables,
        &budget,
    )
    .await
    .expect("the member");
    let (_, _, budget_id) = membership_call(&recorded_calls(&tables));
    assert_eq!(budget_id, None);
    assert_eq!(result.membership.budget_id, None);
    assert_eq!(budget_calls(&budget).len(), 1);
}

#[tokio::test]
async fn missing_user_still_resolves_budget() {
    let tables = FakeTables::default().missing_user();
    let budget = FakeBudget::resolving(Some("b1".to_owned()));
    let member_request = request(member(Some("u1"), None), "team");
    let error = add_new_member(
        &settings(None, None),
        None,
        &member_request,
        &tables,
        &budget,
    )
    .await
    .expect_err("the missing row");
    assert!(matches!(error, MemberRowWriteError::MissingUser));
    assert_eq!(error.status(), 500);
    assert_eq!(error.to_string(), MISSING_USER);
    assert_eq!(budget_calls(&budget).len(), 1);
    assert!(
        !recorded_calls(&tables)
            .iter()
            .any(|call| matches!(call, Call::UpsertMembership { .. }))
    );
}

#[tokio::test]
async fn same_transaction_single_connection() {
    let harness = Harness::open().await;
    harness.seed_budget("tx-budget").await;
    let mut client = harness.client().await;
    let transaction = client.transaction().await.expect("the transaction");
    let tables = TransactionMemberTables {
        session: &transaction,
    };
    let budget = FakeBudget::resolving(Some("tx-budget".to_owned()));
    let member_request = request(member(Some("tx-user"), None), "team");
    let result = add_new_member(
        &settings(None, None),
        None,
        &member_request,
        &tables,
        &budget,
    )
    .await
    .expect("the member");
    assert!(recent_budget_call(&budget).has_session);
    assert_eq!(result.membership.budget_id.as_deref(), Some("tx-budget"));
    let invisible: i64 = harness.one(COUNT_USERS, &[&"tx-user"]).await;
    assert_eq!(invisible, 0, "another connection sees no uncommitted row");
    transaction.commit().await.expect("the commit");
    let committed: i64 = harness.one(COUNT_USERS, &[&"tx-user"]).await;
    assert_eq!(committed, 1);
    let committed_memberships: i64 = harness.one(COUNT_MEMBERSHIPS, &[&"tx-user"]).await;
    assert_eq!(committed_memberships, 1);
    // an existing user gets a second team through the caller's transaction and connection
    let mut append_client = harness.client().await;
    let append_transaction = append_client
        .transaction()
        .await
        .expect("the append transaction");
    let append_tables = TransactionMemberTables {
        session: &append_transaction,
    };
    let append_request = request(member(Some("tx-user"), None), "team-2");
    add_new_member(
        &settings(None, None),
        None,
        &append_request,
        &append_tables,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the appended team");
    append_transaction
        .commit()
        .await
        .expect("the append commit");
    let appended = harness.user("tx-user").await.expect("the appended user");
    assert_eq!(appended.teams, vec!["team".to_owned(), "team-2".to_owned()]);

    let mut second_client = harness.client().await;
    let rollback_transaction = second_client
        .transaction()
        .await
        .expect("the second transaction");
    let rollback_tables = TransactionMemberTables {
        session: &rollback_transaction,
    };
    let rollback_request = request(member(Some("rolled-back"), None), "team");
    add_new_member(
        &settings(None, None),
        None,
        &rollback_request,
        &rollback_tables,
        &FakeBudget::resolving(None),
    )
    .await
    .expect("the rolled-back member");
    rollback_transaction.rollback().await.expect("the rollback");
    let rolled_back: i64 = harness.one(COUNT_USERS, &[&"rolled-back"]).await;
    assert_eq!(rolled_back, 0);
    harness.close().await;
}

#[tokio::test]
async fn existing_membership_keeps_budget() {
    let harness = Harness::open().await;
    harness.seed_budget("old-budget").await;
    let teams: Vec<String> = Vec::new();
    let models: Vec<String> = Vec::new();
    harness
        .seed_user(&UserSeed {
            user_id: "u1",
            email: None,
            teams: &teams,
            models: &models,
            max_budget: None,
            user_role: None,
            budget_duration: None,
        })
        .await;
    harness
        .seed_membership("u1", "team", Some("old-budget"))
        .await;
    let tables = harness.tables();
    let member_request = request(member(Some("u1"), None), "team");
    let result = add_new_member(
        &settings(None, None),
        None,
        &member_request,
        &tables,
        &FakeBudget::resolving(Some("new-budget".to_owned())),
    )
    .await
    .expect("the member");
    assert_eq!(result.membership.budget_id.as_deref(), Some("old-budget"));
    let stored_budget: Option<String> = harness
        .one(SELECT_MEMBERSHIP_BUDGET, &[&"u1", &"team"])
        .await;
    assert_eq!(stored_budget.as_deref(), Some("old-budget"));
    let included = result.membership.litellm_budget_table;
    let linked = match included {
        Some(MembershipBudget::Full(row)) => row.budget.budget_id,
        Some(MembershipBudget::Base(row)) => row.budget_id,
        None => panic!("the budget relation is included"),
    };
    assert_eq!(linked.as_deref(), Some("old-budget"));
    harness.close().await;
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let harness = Harness::open().await;
    harness.seed_budget("pinned-budget").await;
    let configured = params(vec![
        (
            "models",
            JsonData::Array(vec![JsonData::String("gpt-4o".to_owned())]),
        ),
        (
            "user_email",
            JsonData::String("pinned@example.com".to_owned()),
        ),
    ]);
    let tables = harness.tables();
    let member_request = request(member(Some("pinned-user"), None), "pinned-team");
    add_new_member(
        &settings(Some("40.5"), Some("30d")),
        Some(&configured),
        &member_request,
        &tables,
        &FakeBudget::resolving(Some("pinned-budget".to_owned())),
    )
    .await
    .expect("the pinned member");
    let stored = harness.user("pinned-user").await.expect("the pinned row");
    assert_eq!(stored.teams, vec!["pinned-team".to_owned()]);
    assert_eq!(stored.models, vec![JsonData::String("gpt-4o".to_owned())]);
    assert_eq!(stored.user_role.as_deref(), Some("internal_user"));
    assert_eq!(stored.max_budget, Some(money("40.5")));
    assert_eq!(stored.budget_duration.as_deref(), Some("30d"));
    assert_eq!(stored.user_email.as_deref(), Some("pinned@example.com"));
    assert_eq!(stored.spend, Decimal::ZERO);
    let budget_id: Option<String> = harness
        .one(SELECT_MEMBERSHIP_BUDGET, &[&"pinned-user", &"pinned-team"])
        .await;
    assert_eq!(budget_id.as_deref(), Some("pinned-budget"));
    let spend: f64 = harness
        .one(SELECT_MEMBERSHIP_SPEND, &[&"pinned-user", &"pinned-team"])
        .await;
    let total: f64 = harness
        .one(
            SELECT_MEMBERSHIP_TOTAL_SPEND,
            &[&"pinned-user", &"pinned-team"],
        )
        .await;
    assert_eq!(spend.to_bits(), 0.0_f64.to_bits());
    assert_eq!(total.to_bits(), 0.0_f64.to_bits());
    let key_columns: Vec<String> = harness.all(SELECT_PRIMARY_KEY_COLUMNS, &[]).await;
    assert_eq!(
        key_columns,
        vec!["user_id".to_owned(), "team_id".to_owned()],
        "the pinned membership key stays composite"
    );
    harness.close().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    let user_harness = Harness::open().await;
    user_harness.fail_at("user").await;
    let user_tables = user_harness.tables();
    let user_budget = FakeBudget::resolving(None);
    let user_request = request(member(Some("user-failure"), None), "team");
    let user_error = add_new_member(
        &settings(None, None),
        None,
        &user_request,
        &user_tables,
        &user_budget,
    )
    .await
    .expect_err("the user insert");
    assert!(matches!(user_error, MemberRowWriteError::UserWrite(_)));
    let user_rows: i64 = user_harness.one(COUNT_USERS, &[&"user-failure"]).await;
    assert_eq!(user_rows, 0);
    let user_memberships: i64 = user_harness
        .one(COUNT_MEMBERSHIPS, &[&"user-failure"])
        .await;
    assert_eq!(user_memberships, 0);
    assert!(budget_calls(&user_budget).is_empty());
    user_harness.close().await;

    let append_harness = Harness::open().await;
    let teams: Vec<String> = Vec::new();
    let models: Vec<String> = Vec::new();
    append_harness
        .seed_user(&UserSeed {
            user_id: "append-failure",
            email: None,
            teams: &teams,
            models: &models,
            max_budget: None,
            user_role: None,
            budget_duration: None,
        })
        .await;
    append_harness.fail_at("append").await;
    let append_tables = append_harness.tables();
    let append_budget = FakeBudget::resolving(None);
    let append_request = request(member(Some("append-failure"), None), "team");
    let append_error = add_new_member(
        &settings(None, None),
        None,
        &append_request,
        &append_tables,
        &append_budget,
    )
    .await
    .expect_err("the teams append");
    assert!(matches!(append_error, MemberRowWriteError::Query(_)));
    let append_stored = append_harness
        .user("append-failure")
        .await
        .expect("the seeded user");
    assert!(append_stored.teams.is_empty());
    let append_memberships: i64 = append_harness
        .one(COUNT_MEMBERSHIPS, &[&"append-failure"])
        .await;
    assert_eq!(append_memberships, 0);
    assert!(budget_calls(&append_budget).is_empty());
    append_harness.close().await;

    let budget_harness = Harness::open().await;
    let budget_tables = budget_harness.tables();
    let budget_request = request(member(Some("budget-failure"), None), "team");
    let failing_budget = FakeBudget::failing("injected budget failure");
    let budget_error = add_new_member(
        &settings(None, None),
        None,
        &budget_request,
        &budget_tables,
        &failing_budget,
    )
    .await
    .expect_err("the budget resolution");
    assert!(matches!(budget_error, MemberRowWriteError::Budget(_)));
    let budget_stored = budget_harness
        .user("budget-failure")
        .await
        .expect("the partial user row");
    assert_eq!(budget_stored.teams, vec!["team".to_owned()]);
    let budget_memberships: i64 = budget_harness
        .one(COUNT_MEMBERSHIPS, &[&"budget-failure"])
        .await;
    assert_eq!(budget_memberships, 0);
    budget_harness.close().await;

    let membership_harness = Harness::open().await;
    membership_harness.seed_budget("member-budget").await;
    membership_harness.fail_at("membership").await;
    let membership_tables = membership_harness.tables();
    let membership_request = request(member(Some("membership-failure"), None), "team");
    let membership_error = add_new_member(
        &settings(None, None),
        None,
        &membership_request,
        &membership_tables,
        &FakeBudget::resolving(Some("member-budget".to_owned())),
    )
    .await
    .expect_err("the membership insert");
    assert!(matches!(membership_error, MemberRowWriteError::Query(_)));
    let membership_stored = membership_harness
        .user("membership-failure")
        .await
        .expect("the partial user row");
    assert_eq!(membership_stored.teams, vec!["team".to_owned()]);
    let membership_rows: i64 = membership_harness
        .one(COUNT_MEMBERSHIPS, &[&"membership-failure"])
        .await;
    assert_eq!(membership_rows, 0);
    membership_harness.close().await;

    let decode_harness = Harness::open().await;
    decode_harness
        .seed_nan_user("nan-user", "nan@example.com")
        .await;
    let mut decode_client = decode_harness.client().await;
    let decode_transaction = decode_client
        .transaction()
        .await
        .expect("the decode transaction");
    let decode_tables = TransactionMemberTables {
        session: &decode_transaction,
    };
    let decode_request = request(member(None, Some("nan@example.com")), "team");
    let decode_error = add_new_member(
        &settings(None, None),
        None,
        &decode_request,
        &decode_tables,
        &FakeBudget::resolving(None),
    )
    .await
    .expect_err("the undecodable row");
    assert!(matches!(decode_error, MemberRowWriteError::UserRecord(_)));
    decode_transaction
        .rollback()
        .await
        .expect("the decode rollback");
    let decode_by_email: i64 = decode_harness
        .one(COUNT_BY_EMAIL, &[&"nan@example.com"])
        .await;
    assert_eq!(decode_by_email, 1, "no second row is created");
    decode_harness.close().await;
}
