#![cfg(test)]
use super::{build_system_prompt, build_user_prompt, filter_selection, suggest_tool};
use crate::template_catalog::TemplateRecord;
use rstest::rstest;

fn fixture(input: &str) -> TemplateRecord {
    serde_json::from_str(input).unwrap()
}

#[test]
fn tool_schema_and_key_order() {
    assert_eq!(
        suggest_tool().to_string(),
        r#"{"type":"function","function":{"name":"select_policy_templates","description":"Select one or more policy templates that best match the user's security requirements","parameters":{"type":"object","properties":{"selected_templates":{"type":"array","items":{"type":"object","properties":{"template_id":{"type":"string","description":"The ID of the selected template"},"reason":{"type":"string","description":"Brief reason why this template matches"}},"required":["template_id","reason"]},"description":"List of templates that match the user's requirements"},"explanation":{"type":"string","description":"Overall explanation of why these templates were suggested"}},"required":["selected_templates","explanation"]}}}"#
    );
}

#[test]
fn system_orders_and_quotes_examples_verbatim() {
    let templates = [
        fixture(
            r#"{"id":"alpha","title":"A","description":"one","example_sentences":["a\"b","c"]}"#,
        ),
        fixture(r#"{"id":"beta","title":"B","description":"two","example_sentences":[]}"#),
        fixture(r#"{"id":"gamma","title":"C","description":"three"}"#),
    ];
    assert_eq!(
        build_system_prompt(&templates).unwrap(),
        concat!(
            "You are a security policy advisor. The user will describe attacks or content they want to block. ",
            "Your job is to select the most relevant policy templates from the available set. ",
            "Use the select_policy_templates tool to return your selections. Only select templates that are clearly relevant to what the user wants to block.\n\n",
            "Available templates:\n\n",
            "- ID: alpha\n  Title: A\n  Description: one\n  Example attacks it protects against: \"a\"b\", \"c\"\n\n",
            "- ID: beta\n  Title: B\n  Description: two\n  Example attacks it protects against: none\n\n",
            "- ID: gamma\n  Title: C\n  Description: three\n  Example attacks it protects against: none"
        )
    );
}

#[rstest]
#[case::sequence(fixture(r#"["a","b","c"]"#))]
#[case::missing_id(fixture(r#"{"title":"b","description":"c"}"#))]
#[case::missing_title(fixture(r#"{"id":"a","description":"c"}"#))]
#[case::missing_description(fixture(r#"{"id":"a","title":"b"}"#))]
#[case::number_id(fixture(r#"{"id":1,"title":"b","description":"c"}"#))]
#[case::null_title(fixture(r#"{"id":"a","title":null,"description":"c"}"#))]
#[case::list_description(fixture(r#"{"id":"a","title":"b","description":[]}"#))]
fn system_requires_text_fields(#[case] record: TemplateRecord) {
    build_system_prompt(&[record]).unwrap_err();
}

#[test]
fn user_numbers_nonblank_examples_and_keeps_spaces() {
    let attacks = [" a ", "", "\t", "b"].map(String::from);
    assert_eq!(
        build_user_prompt(&attacks, " test "),
        "Example attack prompts I want to block:\n  1.  a \n  2. b\n\nDescription of what I want to block:  test "
    );
    assert_eq!(
        build_user_prompt(&[], " d"),
        "\nDescription of what I want to block:  d"
    );
    assert_eq!(build_user_prompt(&[String::new()], " \n"), "");
    assert_eq!(
        build_user_prompt(&["\u{1c}\u{1d}".to_owned()], "\u{1e}\u{1f}"),
        ""
    );
}

#[test]
fn filter_keeps_known_ids_and_extra_fields_in_order() {
    let result = fixture(
        r#"{"extra":true,"selected_templates":[null,{},{"template_id":"no"},{"template_id":"yes","reason":"a"},{"template_id":"yes"}],"explanation":"ok"}"#,
    );
    let filtered = filter_selection(result, &[fixture(r#"{"id":"yes"}"#)]).unwrap();
    assert_eq!(
        filtered.to_string(),
        r#"{"extra":true,"selected_templates":[{"template_id":"yes","reason":"a"},{"template_id":"yes"}],"explanation":"ok"}"#
    );
    let absent = filter_selection(fixture(r#"{"explanation":"why"}"#), &[]).unwrap();
    assert_eq!(
        absent.to_string(),
        r#"{"explanation":"why","selected_templates":[]}"#
    );
}

#[test]
fn filter_rejects_bad_shapes() {
    filter_selection(fixture("[]"), &[]).unwrap_err();
    filter_selection(fixture(r#"{"selected_templates":null}"#), &[]).unwrap_err();
}
