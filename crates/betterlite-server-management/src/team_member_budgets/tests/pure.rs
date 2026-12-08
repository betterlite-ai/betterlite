use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::MemberRole;

use super::fixtures::rows::{limits, member};
use super::{amount, email_member, user_member};
use crate::team_member_budgets::ports::{BudgetIdGenerator as _, UuidHex};
use crate::team_member_budgets::pure::{
    create_duration, generated_budget_id, roster_user_id, should_create_budget,
    strip_system_managed_metadata_keys,
};

#[test]
fn strip_only_server_key() {
    let mut metadata = JsonData::Object(BTreeMap::from([
        (
            "team_member_budget_id".to_owned(),
            JsonData::String("server".to_owned()),
        ),
        ("owner".to_owned(), JsonData::String("caller".to_owned())),
    ]));
    strip_system_managed_metadata_keys(&mut metadata);
    let JsonData::Object(entries) = metadata else {
        panic!("strip leaves the object shape alone");
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries.get("owner"),
        Some(&JsonData::String("caller".to_owned()))
    );

    let mut null = JsonData::Null;
    strip_system_managed_metadata_keys(&mut null);
    assert_eq!(null, JsonData::Null);

    let mut text = JsonData::String("value".to_owned());
    strip_system_managed_metadata_keys(&mut text);
    assert_eq!(text, JsonData::String("value".to_owned()));
}

#[test]
fn zero_limit_present() {
    assert!(should_create_budget(&limits(
        Some(amount(0)),
        None,
        None,
        None
    )));
    assert!(should_create_budget(&limits(None, Some(0), None, None)));
    assert!(should_create_budget(&limits(None, None, Some(0), None)));
    assert!(should_create_budget(&limits(None, None, None, Some(""))));
    assert!(!should_create_budget(&limits(None, None, None, None)));
}

#[test]
fn alias_budget_id() {
    assert_eq!(
        generated_budget_id(Some("My Team"), "abc123"),
        "team-My-Team-budget-abc123"
    );
    assert_eq!(
        generated_budget_id(Some("a  b"), "abc123"),
        "team-a--b-budget-abc123"
    );
    assert_eq!(generated_budget_id(None, "abc123"), "team-budget-abc123");
}

#[test]
fn empty_alias_budget_id() {
    assert_eq!(
        generated_budget_id(Some(""), "abc123"),
        "team--budget-abc123"
    );
}

#[test]
fn member_duration_inheritance() {
    assert_eq!(
        create_duration(Some("30d"), None, false),
        Some("30d".to_owned())
    );
    assert_eq!(create_duration(Some(""), None, false), None);
    assert_eq!(create_duration(None, None, false), None);
    assert_eq!(
        create_duration(Some("30d"), Some("1d"), false),
        Some("1d".to_owned())
    );
}

#[test]
fn explicit_null_duration() {
    assert_eq!(create_duration(Some("30d"), None, true), None);
    assert_eq!(
        create_duration(Some("30d"), Some("1d"), true),
        Some("1d".to_owned())
    );
}

#[test]
fn uuid_hex_is_32_hex_chars() {
    let hex = UuidHex.hex();
    assert_eq!(hex.len(), 32);
    assert!(hex.chars().all(|character| character.is_ascii_hexdigit()));
}

#[test]
fn id_before_email() {
    let roster = [
        member(Some("u1"), Some("a@example.com"), MemberRole::User),
        member(Some("u2"), Some("a@example.com"), MemberRole::User),
    ];
    assert_eq!(
        roster_user_id(Some("u2"), Some("a@example.com"), &roster).as_deref(),
        Some("u2")
    );
    assert_eq!(
        roster_user_id(Some("missing"), Some("a@example.com"), &roster),
        None
    );
    assert_eq!(
        roster_user_id(None, Some("a@example.com"), &roster).as_deref(),
        Some("u1")
    );

    let idless = [email_member("b@example.com"), user_member("u3")];
    assert_eq!(roster_user_id(None, Some("b@example.com"), &idless), None);
    assert_eq!(roster_user_id(None, Some("z@example.com"), &idless), None);
    assert_eq!(roster_user_id(None, None, &idless), None);
}
