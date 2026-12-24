#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::hook_callback_args::Settings;

const THRESHOLDS: &str = "callback_settings:\n  lakera_prompt_injection:\n    api_key: sk-lakera\n    category_thresholds:\n      prompt_injection: 0.5\n      jailbreak: 0.8\nlitellm_settings:\n  callbacks: [lakera_prompt_injection]\n";
const PII_CONFIG: &str = "callback_settings:\n  presidio:\n    presidio_analyzer_api_base: http://analyzer\n    pii_entities_config:\n      CREDIT_CARD: MASK\n      EMAIL_ADDRESS: BLOCK\n";
const NULL_ENTRY: &str =
    "callback_settings:\n  presidio: null\n  lakera_prompt_injection:\n    api_key: sk-lakera\n";
const OTHER_NAMES: &str = "callback_settings:\n  langfuse:\n    langfuse_public_key: pk\n  aporia_prompt_injection:\n    api_key: sk-aporia\n";
const ENVIRONMENT: &str = "callback_settings:\n  lakera_prompt_injection:\n    api_key: os.environ/LAKERA_KEY\n    category_thresholds:\n      jailbreak: os.environ/LAKERA_JAILBREAK\n";

fn load(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let config = ConfigLoader { lookup }.load(source)?;
    Ok(config.sections.hook_callback_args)
}

#[rstest]
#[case::nested_category_thresholds(
    THRESHOLDS,
    &[],
    r#"{"lakera_prompt_injection":{"api_key":"sk-lakera","category_thresholds":{"jailbreak":0.8,"prompt_injection":0.5}}}"#
)]
#[case::presidio_pii_entities_config(
    PII_CONFIG,
    &[],
    r#"{"presidio":{"pii_entities_config":{"CREDIT_CARD":"MASK","EMAIL_ADDRESS":"BLOCK"},"presidio_analyzer_api_base":"http://analyzer"}}"#
)]
#[case::null_entry_is_dropped(NULL_ENTRY, &[], r#"{"lakera_prompt_injection":{"api_key":"sk-lakera"}}"#)]
#[case::absent_map("litellm_settings:\n  callbacks: [prometheus]\n", &[], "{}")]
#[case::other_names_are_ignored(OTHER_NAMES, &[], "{}")]
#[case::environment_references_resolve(
    ENVIRONMENT,
    &[("LAKERA_KEY", "sk-env"), ("LAKERA_JAILBREAK", "0.7")],
    r#"{"lakera_prompt_injection":{"api_key":"sk-env","category_thresholds":{"jailbreak":"0.7"}}}"#
)]
fn loaded_hook_callback_args(
    #[case] source: &str,
    #[case] variables: &[(&str, &str)],
    #[case] expected: &str,
) {
    let settings = load(source, variables).unwrap();
    assert_eq!(serde_json::to_string(&settings.args).unwrap(), expected);
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/hook-callback-args-*")] path: PathBuf,
) {
    let source = fs::read_to_string(&path).unwrap();
    let settings = load(&source, &[]).unwrap();
    let names: Vec<&str> = settings.args.keys().map(String::as_str).collect();
    assert!(matches!(
        names.as_slice(),
        ["lakera_prompt_injection"] | ["presidio"]
    ));
}
