use betterlite_config::sections::settings::settings_rules::JsonValue;
use betterlite_config::ui_settings::UiSettingsDict;

use crate::ui_settings_routes::decode::{
    PatchBodyError, decode_stored_row, decode_ui_settings_patch, list_repr,
};

use super::support::json;

#[test]
fn decode_reads_a_json_object() {
    let decoded =
        decode_ui_settings_patch(br#"{"enable_chat_ui": true}"#).expect("the object decodes");
    assert_eq!(decoded.get("enable_chat_ui"), Some(&JsonValue::Bool(true)));
}

#[test]
fn decode_rejects_an_empty_body_as_missing() {
    assert_eq!(decode_ui_settings_patch(b""), Err(PatchBodyError::Missing));
}

#[test]
fn decode_reports_json_error_positions() {
    assert_eq!(
        decode_ui_settings_patch(b"{"),
        Err(PatchBodyError::JsonInvalid { position: 1 })
    );
    assert_eq!(
        decode_ui_settings_patch(br#"{"a" 1}"#),
        Err(PatchBodyError::JsonInvalid { position: 5 })
    );
    assert_eq!(
        decode_ui_settings_patch(br#"{"a": }"#),
        Err(PatchBodyError::JsonInvalid { position: 6 })
    );
    assert_eq!(
        decode_ui_settings_patch(b"{\"\xc3\xa9\": }"),
        Err(PatchBodyError::JsonInvalid { position: 6 })
    );
}

#[test]
fn decode_reports_positions_after_the_first_line() {
    assert_eq!(
        decode_ui_settings_patch(b"{\n  \"a\": }"),
        Err(PatchBodyError::JsonInvalid { position: 9 })
    );
    assert_eq!(
        decode_ui_settings_patch(b"{\n \"a\": "),
        Err(PatchBodyError::JsonInvalid { position: 8 })
    );
}

#[test]
fn decode_reads_an_empty_string_row_as_empty_settings() {
    assert_eq!(
        decode_stored_row(Some(r#""""#.to_owned())).expect("the empty row reads"),
        UiSettingsDict::new()
    );
    assert_eq!(
        decode_stored_row(None).expect("the missing row reads"),
        UiSettingsDict::new()
    );
}

#[test]
fn decode_rejects_non_object_json() {
    assert_eq!(
        decode_ui_settings_patch(b"[]"),
        Err(PatchBodyError::NotAnObject)
    );
    assert_eq!(
        decode_ui_settings_patch(br#""x""#),
        Err(PatchBodyError::NotAnObject)
    );
    assert_eq!(
        decode_ui_settings_patch(b"1"),
        Err(PatchBodyError::NotAnObject)
    );
    assert_eq!(
        decode_ui_settings_patch(b"null"),
        Err(PatchBodyError::NotAnObject)
    );
}

#[test]
fn body_issues_carry_only_the_public_fields() {
    let issue = PatchBodyError::JsonInvalid { position: 6 }.issue();
    assert_eq!(
        serde_json::to_value(issue).expect("the issue serializes"),
        json(r#"{"type": "json_invalid", "loc": ["body", 6], "msg": "JSON decode error"}"#)
    );
    let missing = PatchBodyError::Missing.issue();
    assert_eq!(
        serde_json::to_value(missing).expect("the issue serializes"),
        json(r#"{"type": "missing", "loc": ["body"], "msg": "Field required"}"#)
    );
}

#[test]
fn list_repr_quotes_like_python() {
    assert_eq!(
        list_repr(&["max_budget".to_owned(), "projects".to_owned()]),
        "['max_budget', 'projects']"
    );
    assert_eq!(list_repr(&["it's".to_owned()]), "[\"it's\"]");
    assert_eq!(list_repr(&[r#"a'b"c"#.to_owned()]), "['a\\'b\"c']");
    assert_eq!(list_repr(&["a\u{1}b".to_owned()]), "['a\\x01b']");
    assert_eq!(list_repr(&[]), "[]");
}
