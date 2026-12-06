#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};

fn load(source: &str) -> Result<Option<Vec<String>>, ConfigError> {
    Ok(ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)?
    .sections
    .model_public_settings
    .public_model_groups)
}

#[rstest]
#[case::one_group("litellm_settings:\n  public_model_groups:\n    - gpt-4o\n", Some(vec!["gpt-4o"]))]
#[case::several_groups(
    "litellm_settings:\n  public_model_groups: [gpt-4o, claude-3]\n",
    Some(vec!["gpt-4o", "claude-3"])
)]
#[case::empty_list("litellm_settings:\n  public_model_groups: []\n", Some(Vec::new()))]
#[case::absent("litellm_settings:\n  num_retries: 2\n", None)]
#[case::null_value("litellm_settings:\n  public_model_groups: null\n", None)]
#[case::empty_document("", None)]
fn loads_settings(#[case] source: &str, #[case] expected: Option<Vec<String>>) {
    assert_eq!(load(source).unwrap(), expected);
}

#[test]
fn defaults_and_precedence() {
    // the pinned default is None until litellm_settings names the key
    assert_eq!(load("model_list: []\n").unwrap(), None);
    // unrelated settings in both sections leave the default alone
    let unrelated =
        "general_settings:\n  model_list_healthy_only: true\nlitellm_settings:\n  num_retries: 2\n";
    assert_eq!(load(unrelated).unwrap(), None);
    // the litellm_settings entry is the one LiteLLM assigns, whatever else the document holds
    let declared = "general_settings:\n  model_list_healthy_only: true\nlitellm_settings:\n  num_retries: 2\n  public_model_groups: [right]\n";
    assert_eq!(
        load(declared).unwrap(),
        Some(vec![String::from("right")]),
        "the litellm_settings entry is the one LiteLLM assigns"
    );
    // LiteLLM resolves os.environ/ only in mapping values, so a list entry stays literal
    let literal = "litellm_settings:\n  public_model_groups:\n    - os.environ/PUBLIC_MODEL_GROUP_NAME\n";
    assert_eq!(
        load(literal).unwrap(),
        Some(vec![String::from("os.environ/PUBLIC_MODEL_GROUP_NAME")])
    );
    // a list keeps its order
    let ordered = "litellm_settings:\n  public_model_groups:\n    - second\n    - first\n";
    assert_eq!(
        load(ordered).unwrap(),
        Some(vec![String::from("second"), String::from("first")])
    );
}

#[test]
fn invalid_value_fallback() {
    let text = load("litellm_settings:\n  public_model_groups: not-a-list\n");
    assert!(
        matches!(text, Err(ConfigError::Yaml { .. })),
        "a scalar where the list belongs fails the document: {text:?}"
    );
    let number = load("litellm_settings:\n  public_model_groups: 3\n");
    assert!(
        matches!(number, Err(ConfigError::Yaml { .. })),
        "a number is not a list of names: {number:?}"
    );
    let entry = load("litellm_settings:\n  public_model_groups:\n    - {name: gpt-4o}\n");
    assert!(
        matches!(entry, Err(ConfigError::Yaml { .. })),
        "a mapping entry is not a model group name: {entry:?}"
    );
}
