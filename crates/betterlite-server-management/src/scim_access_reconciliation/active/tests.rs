#![cfg(test)]

use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use rstest::rstest;

use super::scim_active_value;

fn payload(json: &str) -> Payload {
    serde_json::from_str(json).unwrap()
}

#[test]
fn absent_null_and_empty_metadata_have_no_active_value() {
    assert_eq!(scim_active_value(None), None);
    assert_eq!(scim_active_value(Some(&payload("{}"))), None);
    assert_eq!(
        scim_active_value(Some(&payload(r#"{"scim_active": null}"#))),
        None
    );
    assert_eq!(
        scim_active_value(Some(&payload(r#"{"other": true}"#))),
        None
    );
}

#[rstest]
#[case::disabled(r#"{"scim_active": false}"#, Some(false))]
#[case::enabled(r#"{"scim_active": true}"#, Some(true))]
#[case::zero(r#"{"scim_active": 0}"#, Some(false))]
#[case::one(r#"{"scim_active": 1}"#, Some(true))]
#[case::negative_zero(r#"{"scim_active": -0.0}"#, Some(false))]
#[case::fraction(r#"{"scim_active": 0.5}"#, Some(true))]
#[case::empty_text(r#"{"scim_active": ""}"#, Some(false))]
#[case::text(r#"{"scim_active": "false"}"#, Some(true))]
#[case::empty_list(r#"{"scim_active": []}"#, Some(false))]
#[case::list(r#"{"scim_active": [false]}"#, Some(true))]
#[case::empty_object(r#"{"scim_active": {}}"#, Some(false))]
#[case::object(r#"{"scim_active": {"enabled": false}}"#, Some(true))]
fn reads_each_json_value_with_python_truthiness(
    #[case] metadata: &str,
    #[case] expected: Option<bool>,
) {
    assert_eq!(scim_active_value(Some(&payload(metadata))), expected);
}

#[test]
fn a_user_rows_metadata_is_read_the_same_way() {
    let disabled: LiteLLMUserTable =
        serde_json::from_str(r#"{"user_id": "test-user-a", "metadata": {"scim_active": false}}"#)
            .unwrap();
    let absent: LiteLLMUserTable = serde_json::from_str(r#"{"user_id": "test-user-a"}"#).unwrap();
    assert_eq!(scim_active_value(disabled.metadata.as_ref()), Some(false));
    assert_eq!(scim_active_value(absent.metadata.as_ref()), None);
}
