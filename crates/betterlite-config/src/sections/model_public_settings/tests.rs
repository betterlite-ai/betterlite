#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};

fn load_from(
    source: &str,
    environment: &[(&str, &str)],
) -> Result<crate::sections::model_public_settings::Settings, ConfigError> {
    let lookup = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    Ok(ConfigLoader { lookup }
        .load(source)?
        .sections
        .model_public_settings)
}

fn load(source: &str) -> Result<crate::sections::model_public_settings::Settings, ConfigError> {
    load_from(source, &[])
}

#[rstest]
#[case::one_group(
    "litellm_settings:\n  public_model_groups:\n    - gpt-4o\n",
    Some(vec![String::from("gpt-4o")])
)]
#[case::several_groups(
    "litellm_settings:\n  public_model_groups: [gpt-4o, claude-3]\n",
    Some(vec![String::from("gpt-4o"), String::from("claude-3")])
)]
#[case::empty_list("litellm_settings:\n  public_model_groups: []\n", Some(Vec::new()))]
#[case::absent("litellm_settings:\n  num_retries: 2\n", None)]
#[case::null_value("litellm_settings:\n  public_model_groups: null\n", None)]
#[case::empty_document("", None)]
fn loads_settings(#[case] source: &str, #[case] expected: Option<Vec<String>>) {
    assert_eq!(load(source).unwrap().public_model_groups, expected);
}

#[test]
fn defaults_and_precedence() {
    // the pinned default is None until litellm_settings names the key
    assert_eq!(load("model_list: []\n").unwrap().public_model_groups, None);
    // unrelated settings in both sections leave the default alone
    let unrelated =
        "general_settings:\n  model_list_healthy_only: true\nlitellm_settings:\n  num_retries: 2\n";
    assert_eq!(load(unrelated).unwrap().public_model_groups, None);
    // the litellm_settings entry is the one LiteLLM assigns, whatever else the document holds
    let declared = "general_settings:\n  model_list_healthy_only: true\nlitellm_settings:\n  num_retries: 2\n  public_model_groups: [right]\n";
    assert_eq!(
        load(declared).unwrap().public_model_groups,
        Some(vec![String::from("right")]),
        "the litellm_settings entry is the one LiteLLM assigns"
    );
    // LiteLLM resolves os.environ/ only in mapping values, so a list entry stays literal
    let literal =
        "litellm_settings:\n  public_model_groups:\n    - os.environ/PUBLIC_MODEL_GROUP_NAME\n";
    assert_eq!(
        load(literal).unwrap().public_model_groups,
        Some(vec![String::from("os.environ/PUBLIC_MODEL_GROUP_NAME")])
    );
    // a list keeps its order
    let ordered = "litellm_settings:\n  public_model_groups:\n    - second\n    - first\n";
    assert_eq!(
        load(ordered).unwrap().public_model_groups,
        Some(vec![String::from("second"), String::from("first")])
    );
}

#[rstest]
#[case::unset(&[], false)]
#[case::true_text(&[("STORE_MODEL_IN_DB", "true")], true)]
#[case::one(&[("STORE_MODEL_IN_DB", "1")], true)]
#[case::false_text(&[("STORE_MODEL_IN_DB", "false")], false)]
#[case::empty_counts_as_unset(&[("STORE_MODEL_IN_DB", "")], false)]
fn store_model_in_db_follows_the_environment(
    #[case] environment: &[(&str, &str)],
    #[case] expected: bool,
) {
    assert_eq!(
        load_from("", environment).unwrap().store_model_in_db,
        expected,
        "{environment:?}"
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
    let unreadable = load_from("", &[("STORE_MODEL_IN_DB", "sometimes")]);
    match unreadable {
        Err(ConfigError::Environment { source }) => {
            assert!(source.to_string().contains("STORE_MODEL_IN_DB"), "{source}");
        }
        other => panic!("an unreadable variable fails the load: {other:?}"),
    }
}
