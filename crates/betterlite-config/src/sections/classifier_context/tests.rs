#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::ConfigLoader;
use crate::sections::classifier_context::{
    Config, DEFAULT_BUDGET_CHARS, DEFAULT_INCLUDE_ASSISTANT_TURNS, DEFAULT_WINDOW_SIZE, Settings,
};

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, String> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.classifier_context)
        .map_err(|error| error.to_string())
}

fn router(fields: &str) -> String {
    format!(
        "model_list:\n  - model_name: router\n    litellm_params:\n      model: openai/gpt-4o\n      complexity_router_config:\n{fields}"
    )
}

fn configured(fields: &str, variables: &[(&str, &str)]) -> Result<Config, String> {
    let source = router(fields);
    let resolved = settings(&source, variables)?;
    Ok(resolved.deployments[0].unwrap_or_default())
}

#[test]
fn the_defaults_are_the_pinned_litellm_values() {
    assert_eq!(
        Config::default(),
        Config {
            classifier_context_window_size: DEFAULT_WINDOW_SIZE,
            classifier_context_budget_chars: DEFAULT_BUDGET_CHARS,
            classifier_context_per_turn_chars: None,
            classifier_context_include_assistant_turns: DEFAULT_INCLUDE_ASSISTANT_TURNS,
        }
    );
    assert_eq!(DEFAULT_WINDOW_SIZE, 3);
    assert_eq!(DEFAULT_BUDGET_CHARS, 8000);
    assert!(!DEFAULT_INCLUDE_ASSISTANT_TURNS);
}

#[test]
fn a_deployment_without_the_key_keeps_its_index() {
    let source =
        "model_list:\n  - model_name: router\n    litellm_params:\n      model: openai/gpt-4o\n";
    let resolved = settings(source, &[]).unwrap();
    assert_eq!(
        resolved,
        Settings {
            deployments: vec![None],
        }
    );
}

#[test]
fn an_empty_router_config_resolves_to_the_defaults() {
    let resolved = settings(&router("        {}\n"), &[]).unwrap();
    assert_eq!(resolved.deployments, vec![Some(Config::default())]);
}

#[test]
fn declared_values_replace_the_defaults() {
    let fields = concat!(
        "        classifier_context_window_size: 5\n",
        "        classifier_context_budget_chars: 1200\n",
        "        classifier_context_per_turn_chars: 400\n",
        "        classifier_context_include_assistant_turns: true\n"
    );
    let found = configured(fields, &[]).unwrap();
    assert_eq!(
        found,
        Config {
            classifier_context_window_size: 5,
            classifier_context_budget_chars: 1200,
            classifier_context_per_turn_chars: Some(400),
            classifier_context_include_assistant_turns: true,
        }
    );
}

#[test]
fn zero_disables_the_window_and_the_budget_without_being_refused() {
    let fields = concat!(
        "        classifier_context_window_size: 0\n",
        "        classifier_context_budget_chars: 0\n"
    );
    let found = configured(fields, &[]).unwrap();
    assert_eq!(found.classifier_context_window_size, 0);
    assert_eq!(found.classifier_context_budget_chars, 0);
}

#[test]
fn environment_values_resolve_once_in_the_config() {
    let fields = concat!(
        "        classifier_context_window_size: os.environ/WINDOW\n",
        "        classifier_context_budget_chars: os.environ/BUDGET\n",
        "        classifier_context_per_turn_chars: os.environ/PER_TURN\n",
        "        classifier_context_include_assistant_turns: os.environ/ASSISTANT\n"
    );
    let found = configured(
        fields,
        &[
            ("WINDOW", "4"),
            ("BUDGET", "900"),
            ("PER_TURN", "300"),
            ("ASSISTANT", "yes"),
        ],
    )
    .unwrap();
    assert_eq!(found.classifier_context_window_size, 4);
    assert_eq!(found.classifier_context_budget_chars, 900);
    assert_eq!(found.classifier_context_per_turn_chars, Some(300));
    assert!(found.classifier_context_include_assistant_turns);
}

#[test]
fn empty_environment_values_count_as_unset() {
    let fields = concat!(
        "        classifier_context_window_size: os.environ/WINDOW\n",
        "        classifier_context_per_turn_chars: os.environ/PER_TURN\n",
        "        classifier_context_include_assistant_turns: os.environ/ASSISTANT\n"
    );
    let found = configured(
        fields,
        &[("WINDOW", ""), ("PER_TURN", ""), ("ASSISTANT", "")],
    )
    .unwrap();
    assert_eq!(found.classifier_context_window_size, DEFAULT_WINDOW_SIZE);
    assert_eq!(found.classifier_context_per_turn_chars, None);
    assert!(!found.classifier_context_include_assistant_turns);
}

#[test]
fn a_zero_per_turn_cap_is_rejected() {
    let error = configured("        classifier_context_per_turn_chars: 0\n", &[]).unwrap_err();
    assert!(
        error.contains("classifier_context_per_turn_chars"),
        "{error}"
    );
}

#[rstest]
#[case("        classifier_context_window_size: -1\n")]
#[case("        classifier_context_budget_chars: 1.5\n")]
#[case("        classifier_context_per_turn_chars: many\n")]
fn a_value_that_is_not_a_whole_count_is_rejected(#[case] fields: &str) {
    let error = configured(fields, &[]).unwrap_err();
    assert!(error.contains("classifier_context_"), "{error}");
}

#[test]
fn a_quoted_boolean_is_rejected_as_the_wrong_type() {
    let error = configured(
        "        classifier_context_include_assistant_turns: \"true\"\n",
        &[],
    )
    .unwrap_err();
    assert!(
        error.contains("classifier_context_include_assistant_turns"),
        "{error}"
    );
}
