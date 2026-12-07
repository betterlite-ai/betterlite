#![cfg(test)]

use betterlite_models::decisions::Json;

use super::super::json::{json_equal, object_field, text_field, without_nulls};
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
    assert!(json_equal(
        &number(1),
        &Json::Number(serde_json::Number::from_f64(1.0).expect("the float parses"))
    ));
    assert!(!json_equal(&number(1), &number(2)));
    assert!(json_equal(
        &Json::Number(serde_json::Number::from_f64(0.5).expect("the float parses")),
        &Json::Number(serde_json::from_str("5e-1").expect("the exponent literal parses"))
    ));
    let huge: serde_json::Number =
        serde_json::from_str("1e40").expect("the exponent literal parses");
    assert!(json_equal(
        &Json::Number(huge.clone()),
        &Json::Number(huge.clone())
    ));
    assert!(!json_equal(&Json::Number(huge), &number(1)));
}

#[test]
fn collections_compare_recursively() {
    let one = Json::List(vec![number(1)]);
    let one_float = Json::List(vec![Json::Number(
        serde_json::Number::from_f64(1.0).expect("the float parses"),
    )]);
    assert!(json_equal(&one, &one_float));
    assert!(!json_equal(&one, &Json::List(vec![number(2)])));
    assert!(!json_equal(&one, &Json::List(vec![number(1), number(2)])));
    let left = Json::Object(object(vec![("a", number(1))]));
    let right = Json::Object(object(vec![(
        "a",
        Json::Number(serde_json::Number::from_f64(1.0).expect("the float parses")),
    )]));
    assert!(json_equal(&left, &right));
    assert!(!json_equal(
        &left,
        &Json::Object(object(vec![("a", number(2))]))
    ));
    assert!(!json_equal(
        &left,
        &Json::Object(object(vec![("b", number(1))]))
    ));
    assert!(!json_equal(
        &left,
        &Json::Object(object(vec![("a", number(1)), ("b", number(2))]))
    ));
}

#[test]
fn other_shapes_compare_exactly() {
    assert!(json_equal(&text("same"), &text("same")));
    assert!(!json_equal(&text("same"), &text("different")));
    assert!(json_equal(&Json::Bool(true), &Json::Bool(true)));
    assert!(!json_equal(&Json::Bool(true), &Json::Bool(false)));
    assert!(json_equal(&Json::Null, &Json::Null));
    assert!(!json_equal(&text("1"), &number(1)));
}
