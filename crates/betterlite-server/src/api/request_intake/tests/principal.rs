#![cfg(test)]

use rstest::rstest;
use rust_decimal::Decimal;

use super::harness::key;
use crate::api::request_intake::intake_principal;

#[rstest]
#[case::absent("{}")]
#[case::null(r#"{"user_spend":null,"team_spend":null,"end_user_max_budget":null}"#)]
#[case::zero(r#"{"spend":0}"#)]
fn auth_null_budgets(#[case] fields: &str) {
    let auth = key(fields);
    let principal = intake_principal(Some(&auth)).expect("nullable auth budgets decode");
    let facts = principal.facts;
    assert_eq!(facts.spend, Decimal::ZERO);
    assert_eq!(facts.max_budget, None);
    assert_eq!(facts.user_spend, None);
    assert_eq!(facts.user_max_budget, None);
    assert_eq!(facts.team_spend, None);
    assert_eq!(facts.team_max_budget, None);
    assert_eq!(facts.end_user_max_budget, None);
    assert!(principal.via_virtual_key);
}

#[test]
fn auth_preserves_budget_values() {
    let auth = key(
        r#"{"spend":1.25,"max_budget":10,"user_spend":0,"user_max_budget":30,"team_spend":2.5,"team_max_budget":20,"end_user_max_budget":40}"#,
    );
    let principal = intake_principal(Some(&auth)).expect("populated auth budgets decode");
    let facts = principal.facts;
    assert_eq!(facts.spend, Decimal::new(125, 2));
    assert_eq!(facts.max_budget, Some(Decimal::from(10_i64)));
    assert_eq!(facts.user_spend, Some(Decimal::ZERO));
    assert_eq!(facts.user_max_budget, Some(Decimal::from(30_i64)));
    assert_eq!(facts.team_spend, Some(Decimal::new(25, 1)));
    assert_eq!(facts.team_max_budget, Some(Decimal::from(20_i64)));
    assert_eq!(facts.end_user_max_budget, Some(Decimal::from(40_i64)));
}
