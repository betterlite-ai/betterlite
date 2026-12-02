#![cfg(test)]

use betterlite_config::sections::settings::JsonValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use rstest::rstest;
use serde_json::{from_str, to_value};

use super::{InputTokensCall, InputTokensError, project};
use crate::api::api_boundaries::ApiLimits;
use crate::api::request_body::JsonObject;
use crate::shadow_requests::surfaces::environment::empty_cache;

fn cache() -> DualLocalCache {
    empty_cache().unwrap()
}

fn body(text: &str) -> JsonObject {
    from_str(text).unwrap()
}

fn project_text(text: &str) -> Result<InputTokensCall, InputTokensError> {
    project(&body(text), ApiLimits::default(), &cache())
}

fn messages_of(text: &str) -> JsonValue {
    let call = project_text(text).unwrap();
    to_value(&call.messages).unwrap()
}

fn as_json(text: &str) -> JsonValue {
    from_str(text).unwrap()
}

#[test]
fn missing_model_wins_over_missing_input() {
    let error = project_text("{}").unwrap_err();
    assert_eq!(error, InputTokensError::MissingModel);
}

#[rstest]
#[case::absent(r#"{"input":"hi"}"#)]
#[case::null(r#"{"model":null,"input":"hi"}"#)]
#[case::numeric(r#"{"model":42,"input":"hi"}"#)]
#[case::empty(r#"{"model":"","input":"hi"}"#)]
fn a_model_that_is_not_a_nonempty_string_is_missing(#[case] text: &'static str) {
    assert_eq!(
        project_text(text).unwrap_err(),
        InputTokensError::MissingModel
    );
}

#[rstest]
#[case::absent(r#"{"model":"gpt-4o"}"#)]
#[case::null(r#"{"model":"gpt-4o","input":null}"#)]
fn input_absent_or_null_is_missing(#[case] text: &'static str) {
    assert_eq!(
        project_text(text).unwrap_err(),
        InputTokensError::MissingInput
    );
}

#[rstest]
#[case::empty_string(r#"{"model":"gpt-4o","input":""}"#)]
#[case::empty_list(r#"{"model":"gpt-4o","input":[]}"#)]
fn empty_string_or_list_input_is_rejected(#[case] text: &'static str) {
    assert_eq!(
        project_text(text).unwrap_err(),
        InputTokensError::EmptyInput
    );
}

#[test]
fn a_string_input_becomes_one_user_message() {
    let call = project_text(r#"{"model":"gpt-4o","input":"Hello"}"#).unwrap();
    assert_eq!(call.model, "gpt-4o");
    assert_eq!(
        to_value(&call.messages).unwrap(),
        as_json(r#"[{"role":"user","content":"Hello"}]"#)
    );
    assert_eq!(call.tools, None);
}

#[test]
fn instructions_precede_a_list_input_and_an_empty_one_adds_nothing() {
    assert_eq!(
        messages_of(
            r#"{"model":"gpt-4o","input":[{"role":"user","content":"hi"}],"instructions":"be brief"}"#
        ),
        as_json(r#"[{"role":"system","content":"be brief"},{"role":"user","content":"hi"}]"#)
    );
    assert_eq!(
        messages_of(
            r#"{"model":"gpt-4o","input":[{"role":"user","content":"hi"}],"instructions":""}"#
        ),
        as_json(r#"[{"role":"user","content":"hi"}]"#)
    );
}

#[rstest]
#[case::number("42")]
#[case::boolean("true")]
#[case::object("{}")]
fn a_scalar_or_object_input_contributes_no_messages(#[case] input: &'static str) {
    let text = format!(r#"{{"model":"gpt-4o","input":{input}}}"#);
    let call = project_text(&text).unwrap();
    assert!(call.messages.is_empty());
}

#[test]
fn instructions_with_a_scalar_input_still_come_first() {
    assert_eq!(
        messages_of(r#"{"model":"gpt-4o","input":42,"instructions":"be brief"}"#),
        as_json(r#"[{"role":"system","content":"be brief"}]"#)
    );
}

#[test]
fn an_input_item_that_is_not_an_object_names_the_conversion() {
    let error = project_text(r#"{"model":"gpt-4o","input":[1]}"#).unwrap_err();
    let InputTokensError::Conversion { message } = error else {
        panic!("the item is not an object");
    };
    assert!(!message.is_empty());
    assert!(
        project_text(r#"{"model":"gpt-4o","input":[1]}"#)
            .unwrap_err()
            .to_string()
            .starts_with("Invalid request for token counting: ")
    );
}

#[test]
fn tools_go_through_absent_null_and_present() {
    let absent = project_text(r#"{"model":"gpt-4o","input":"hi"}"#).unwrap();
    assert_eq!(absent.tools, None);
    let null = project_text(r#"{"model":"gpt-4o","input":"hi","tools":null}"#).unwrap();
    assert_eq!(null.tools, None);
    let empty = project_text(r#"{"model":"gpt-4o","input":"hi","tools":[]}"#).unwrap();
    assert_eq!(empty.tools, Some(Vec::new()));
    let tools = project_text(
        r#"{"model":"gpt-4o","input":"hi","tools":[{"type":"function","name":"lookup"}]}"#,
    )
    .unwrap();
    assert_eq!(tools.tools.unwrap().len(), 1);
}

#[rstest]
#[case::tools_not_a_list(r#"{"model":"gpt-4o","input":"hi","tools":"not-a-list"}"#)]
#[case::tools_with_a_number(r#"{"model":"gpt-4o","input":"hi","tools":[1]}"#)]
fn tools_that_are_not_a_list_of_objects_are_a_conversion_error(#[case] text: &'static str) {
    let error = project_text(text).unwrap_err();
    assert!(matches!(error, InputTokensError::Conversion { .. }));
}

#[test]
fn instructions_that_are_not_a_string_are_a_conversion_error() {
    let error = project_text(r#"{"model":"gpt-4o","input":"hi","instructions":3}"#).unwrap_err();
    assert!(matches!(error, InputTokensError::Conversion { .. }));
}

#[test]
fn the_envelope_fields_follow_the_kind_of_rejection() {
    assert_eq!(InputTokensError::MissingModel.param(), Some("model"));
    assert_eq!(
        InputTokensError::MissingModel.code(),
        Some("missing_required_parameter")
    );
    assert_eq!(InputTokensError::MissingInput.param(), Some("input"));
    assert_eq!(
        InputTokensError::MissingInput.code(),
        Some("missing_required_parameter")
    );
    assert_eq!(InputTokensError::EmptyInput.param(), None);
    assert_eq!(
        InputTokensError::EmptyInput.code(),
        Some("missing_required_parameter")
    );
    let conversion = InputTokensError::Conversion {
        message: String::from("x"),
    };
    assert_eq!(conversion.param(), None);
    assert_eq!(conversion.code(), None);
}
