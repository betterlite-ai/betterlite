#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_models::request_pricing::fields::same_value;

use super::super::json::{object_field, text_field, without_nulls};
use super::support::{number, object, text};

#[test]
fn nulls_read_as_absent() {
    let blob = object(vec![
        ("kept", text("value")),
        ("dropped", Json::Null),
        ("zero", number(0)),
    ]);
    let stripped = without_nulls(&blob);
    assert_eq!(stripped.len(), 2);
    assert_eq!(stripped.get("kept"), Some(&text("value")));
    assert_eq!(stripped.get("zero"), Some(&number(0)));
    assert!(!stripped.contains_key("dropped"));
}

#[test]
fn text_fields_need_text() {
    let blob = object(vec![
        ("name", text("public-name")),
        ("empty", text("")),
        ("count", number(1)),
        ("nothing", Json::Null),
    ]);
    assert_eq!(text_field(&blob, "name"), Some("public-name"));
    assert_eq!(text_field(&blob, "empty"), Some(""));
    assert_eq!(text_field(&blob, "count"), None);
    assert_eq!(text_field(&blob, "nothing"), None);
    assert_eq!(text_field(&blob, "missing"), None);
}

#[test]
fn object_fields_need_objects() {
    let inner = object(vec![("team_id", text("team-1"))]);
    let blob = object(vec![
        ("model_info", Json::Object(inner.clone())),
        ("name", text("public-name")),
        ("nothing", Json::Null),
    ]);
    assert_eq!(object_field(&blob, "model_info"), Some(&inner));
    assert_eq!(object_field(&blob, "name"), None);
    assert_eq!(object_field(&blob, "nothing"), None);
    assert_eq!(object_field(&blob, "missing"), None);
}

#[test]
fn numbers_compare_by_value() {
    assert!(same_value(
        &number(1),
        &Json::Number(serde_json::Number::from_f64(1.0).expect("the float parses"))
    ));
    assert!(!same_value(&number(1), &number(2)));
    assert!(same_value(
        &Json::Number(serde_json::Number::from_f64(0.5).expect("the float parses")),
        &Json::Number(serde_json::from_str("5e-1").expect("the exponent literal parses"))
    ));
    let huge: serde_json::Number =
        serde_json::from_str("1e40").expect("the exponent literal parses");
    assert!(same_value(
        &Json::Number(huge.clone()),
        &Json::Number(huge.clone())
    ));
    assert!(!same_value(&Json::Number(huge), &number(1)));
}

#[test]
fn collections_compare_recursively() {
    let one = Json::List(vec![number(1)]);
    let one_float = Json::List(vec![Json::Number(
        serde_json::Number::from_f64(1.0).expect("the float parses"),
    )]);
    assert!(same_value(&one, &one_float));
    assert!(!same_value(&one, &Json::List(vec![number(2)])));
    assert!(!same_value(&one, &Json::List(vec![number(1), number(2)])));
    let left = Json::Object(object(vec![("a", number(1))]));
    let right = Json::Object(object(vec![(
        "a",
        Json::Number(serde_json::Number::from_f64(1.0).expect("the float parses")),
    )]));
    assert!(same_value(&left, &right));
    assert!(!same_value(
        &left,
        &Json::Object(object(vec![("a", number(2))]))
    ));
    assert!(!same_value(
        &left,
        &Json::Object(object(vec![("b", number(1))]))
    ));
    assert!(!same_value(
        &left,
        &Json::Object(object(vec![("a", number(1)), ("b", number(2))]))
    ));
}

#[test]
fn other_shapes_compare_exactly() {
    assert!(same_value(&text("same"), &text("same")));
    assert!(!same_value(&text("same"), &text("different")));
    assert!(same_value(&Json::Bool(true), &Json::Bool(true)));
    assert!(!same_value(&Json::Bool(true), &Json::Bool(false)));
    assert!(same_value(&Json::Null, &Json::Null));
    assert!(!same_value(&text("1"), &number(1)));
}
