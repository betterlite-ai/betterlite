#![cfg(test)]

use indexmap::IndexMap;
use rstest::rstest;
use serde_json::value::RawValue;

use super::finalize;

fn entries(text: &str) -> IndexMap<String, Box<RawValue>> {
    serde_json::from_str(text).unwrap()
}

#[test]
fn finalize_installs_rules_and_expands_aliases() {
    let finalized = finalize(entries(
        r#"{"a":{"litellm_provider":"openai","aliases":["b","d"]},"b":{"litellm_provider":"other"},"c":{"litellm_provider":"openai","aliases":["d"]},"fallback_generalizations":{"rules":[{"name":"acme-ids","pattern":"^acme-","model_info":{"litellm_provider":"acme"}}]}}"#,
    ))
    .unwrap();
    assert_eq!(finalized.rules.len(), 1);
    assert!(!finalized.entries.contains_key("fallback_generalizations"));
    assert_eq!(
        finalized.entries.get("a").map(|value| value.get()),
        Some(r#"{"litellm_provider":"openai"}"#)
    );
    assert_eq!(
        finalized.entries.get("b").map(|value| value.get()),
        Some(r#"{"litellm_provider":"other"}"#)
    );
    assert_eq!(
        finalized.entries.get("d").map(|value| value.get()),
        Some(r#"{"litellm_provider":"openai"}"#)
    );
    let keys: Vec<&str> = finalized.entries.keys().map(String::as_str).collect();
    assert_eq!(keys, ["a", "b", "c", "d"]);
}

#[rstest]
#[case::no_aliases(r#"{"m":{"max_tokens":null,"input_cost_per_token":1.5e-7}}"#)]
#[case::sample_spec(r#"{"sample_spec":{"mode":"chat"},"m":{}}"#)]
fn finalize_keeps_entries_without_aliases_byte_for_byte(#[case] text: &str) {
    let finalized = finalize(entries(text)).unwrap();
    let written = serde_json::to_string(&finalized.entries).unwrap();
    assert_eq!(written, text);
    assert!(finalized.rules.is_empty());
}

#[rstest]
#[case::not_a_list(r#"{"m":{"aliases":"x","mode":"chat"}}"#)]
#[case::empty_list(r#"{"m":{"aliases":[],"mode":"chat"}}"#)]
fn finalize_drops_an_aliases_member_that_adds_nothing(#[case] text: &str) {
    let finalized = finalize(entries(text)).unwrap();
    let written = serde_json::to_string(&finalized.entries).unwrap();
    assert_eq!(written, r#"{"m":{"mode":"chat"}}"#);
}

#[rstest]
#[case::not_an_object(r#"{"fallback_generalizations":[1]}"#)]
#[case::no_rules(r#"{"fallback_generalizations":{"other":1}}"#)]
fn finalize_removes_a_block_without_rules(#[case] text: &str) {
    let finalized = finalize(entries(text)).unwrap();
    assert!(finalized.entries.is_empty());
    assert!(finalized.rules.is_empty());
}

// LiteLLM installs an empty rule list when the rules value is not a list
#[test]
fn finalize_reads_a_non_list_rules_value_as_no_rules() {
    let finalized = finalize(entries(
        r#"{"fallback_generalizations":{"rules":7},"m":{}}"#,
    ))
    .unwrap();
    assert!(finalized.rules.is_empty());
    let keys: Vec<&str> = finalized.entries.keys().map(String::as_str).collect();
    assert_eq!(keys, ["m"]);
}
