#![cfg(test)]

use betterlite_models::decisions::Json;

use crate::db_object_sync::tests::support::json;

#[test]
fn every_stored_value_type_becomes_the_decision_enum() {
    let stored = json!({
        "text": "value",
        "flag": true,
        "count": 3,
        "nothing": null,
        "list": ["a", false, null],
        "nested": {"inner": 1}
    });
    let converted = super::decision_json(&stored);
    let expected: Json = serde_json::from_value(stored).expect("the value is decision JSON");
    assert_eq!(converted, expected);
}
