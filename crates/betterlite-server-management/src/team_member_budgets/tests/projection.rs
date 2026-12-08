use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTableFull, Timestamp};
use betterlite_db::team_rows::membership::{Counter, LiteLLMTeamMembership, MembershipBudget};
use betterlite_server_base::key_fields::values::Amount;
use chrono::DateTime;

use super::amount;
use super::fixtures::rows::{BudgetRow, Patch, membership};
use crate::team_member_budgets::projection::{BudgetLimits, limits_audit_value, result};
use crate::team_request_contracts::values::BudgetSource;

fn limits(budget_id: Option<&str>, max_budget: Option<Amount>) -> BudgetLimits {
    BudgetLimits {
        budget_id: budget_id.map(str::to_owned),
        max_budget,
        tpm_limit: None,
        rpm_limit: None,
        budget_duration: None,
        allowed_models: Some(Vec::new()),
    }
}

#[test]
fn positive_default_inheritance() {
    let patch = Patch::id("u1").build();
    let inherited_budgets = BTreeMap::from([("u1".to_owned(), limits(Some("b"), None))]);
    let inherited = result(
        &patch.reference,
        Some("u1"),
        None,
        &inherited_budgets,
        Some(amount(10)),
    );
    assert!(inherited.success);
    assert_eq!(inherited.max_budget, Some(amount(10)));
    assert_eq!(inherited.max_budget_source, Some(BudgetSource::TeamDefault));

    let own_budgets = BTreeMap::from([("u1".to_owned(), limits(Some("b"), Some(amount(5))))]);
    let own = result(
        &patch.reference,
        Some("u1"),
        None,
        &own_budgets,
        Some(amount(10)),
    );
    assert_eq!(own.max_budget, Some(amount(5)));
    assert_eq!(own.max_budget_source, Some(BudgetSource::Member));
}

#[test]
fn zero_member_cap() {
    let patch = Patch::id("u1").build();
    let budgets = BTreeMap::from([("u1".to_owned(), limits(Some("b"), Some(amount(0))))]);
    let outcome = result(
        &patch.reference,
        Some("u1"),
        None,
        &budgets,
        Some(amount(10)),
    );
    assert_eq!(outcome.max_budget, Some(amount(0)));
    assert_eq!(outcome.max_budget_source, Some(BudgetSource::Member));
}

#[test]
fn inheritance_keeps_rates() {
    let patch = Patch::id("u1").build();
    let mut budget = limits(Some("b"), None);
    budget.tpm_limit = Some(3);
    budget.rpm_limit = Some(4);
    budget.budget_duration = Some("1d".to_owned());
    budget.allowed_models = Some(vec!["gpt-4o".to_owned()]);
    let budgets = BTreeMap::from([("u1".to_owned(), budget)]);
    let outcome = result(
        &patch.reference,
        Some("u1"),
        None,
        &budgets,
        Some(amount(10)),
    );
    assert_eq!(outcome.budget_id.as_deref(), Some("b"));
    assert_eq!(outcome.max_budget, Some(amount(10)));
    assert_eq!(outcome.max_budget_source, Some(BudgetSource::TeamDefault));
    assert_eq!(outcome.tpm_limit, Some(3));
    assert_eq!(outcome.rpm_limit, Some(4));
    assert_eq!(outcome.budget_duration.as_deref(), Some("1d"));
    assert_eq!(outcome.allowed_models, Some(vec!["gpt-4o".to_owned()]));

    let none = result(
        &patch.reference,
        Some("u1"),
        None,
        &budgets,
        Some(amount(0)),
    );
    assert_eq!(none.max_budget, None);
    assert_eq!(none.max_budget_source, None);
}

fn audit_entries(value: &str) -> Vec<JsonData> {
    let JsonData::Object(root) = serde_json::from_str::<JsonData>(value).expect("audit json")
    else {
        panic!("the audit value is an object");
    };
    let Some(JsonData::Array(entries)) = root.get("team_member_budgets") else {
        panic!("the audit value lists members");
    };
    entries.clone()
}

fn assert_budgeted_member(entry: &JsonData) {
    let JsonData::Object(member) = entry else {
        panic!("each member is an object");
    };
    assert_eq!(
        member.get("user_id"),
        Some(&JsonData::String("u1".to_owned()))
    );
    assert_eq!(
        member.get("budget_id"),
        Some(&JsonData::String("b1".to_owned()))
    );
    let Some(JsonData::Number(max_budget)) = member.get("max_budget") else {
        panic!("the budget row keeps its cap");
    };
    assert_eq!(
        max_budget.as_f64().map(f64::to_bits),
        Some(5.0_f64.to_bits())
    );
    assert_eq!(
        member.get("allowed_models"),
        Some(&JsonData::Array(Vec::new()))
    );
    assert!(!member.contains_key("tpm_limit"));
    assert!(!member.contains_key("budget_reset_at"));
}

fn assert_unbudgeted_member(entry: &JsonData) {
    let JsonData::Object(member) = entry else {
        panic!("each member is an object");
    };
    assert_eq!(
        member.get("user_id"),
        Some(&JsonData::String("u2".to_owned()))
    );
    assert_eq!(
        member.get("budget_id"),
        Some(&JsonData::String("b2".to_owned()))
    );
    assert!(!member.contains_key("max_budget"));
    assert!(!member.contains_key("allowed_models"));
}

#[test]
fn audit_null_projection() {
    let plain = membership("t1", "u2", Some("b2"), None);
    let budget = BudgetRow::new("b1").max_budget(5);
    let with_budget = membership("t1", "u1", Some("b1"), Some(&budget));
    let value = limits_audit_value(&[plain, with_budget]).expect("the audit value serializes");

    let entries = audit_entries(&value);
    assert_eq!(entries.len(), 2);
    assert_budgeted_member(&entries[0]);
    assert_unbudgeted_member(&entries[1]);
}

#[test]
fn audit_reset_timestamp() {
    let row = BudgetRow::new("b1").max_budget(5);
    let budget = LiteLLMBudgetTableFull {
        budget: row.table(),
        created_at: Timestamp::Aware(
            DateTime::parse_from_rfc3339("2025-01-01T00:00:00+00:00").expect("timestamp"),
        ),
        budget_reset_at: Some(Timestamp::Aware(
            DateTime::parse_from_rfc3339("2025-01-02T03:04:05.678901+00:00").expect("timestamp"),
        )),
    };
    let full = LiteLLMTeamMembership {
        user_id: "u1".to_owned(),
        team_id: "t1".to_owned(),
        budget_id: Some("b1".to_owned()),
        spend: Counter::default(),
        total_spend: Counter::default(),
        litellm_budget_table: Some(MembershipBudget::Full(budget)),
    };
    let value = limits_audit_value(&[full]).expect("the audit value serializes");
    let entries = audit_entries(&value);
    let JsonData::Object(member) = &entries[0] else {
        panic!("each member is an object");
    };
    assert_eq!(
        member.get("budget_reset_at"),
        Some(&JsonData::String("2025-01-02T03:04:05.678901Z".to_owned()))
    );
}
