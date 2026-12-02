#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;
use secrecy::ExposeSecret;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::batch_route_support::Settings;

fn load(yaml: &str, environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let config = ConfigLoader { lookup }.load(yaml)?;
    Ok(config.sections.batch_route_support)
}

fn value(settings: &Settings, key: &str) -> Option<String> {
    let secret = match key {
        "litellm_settings.api_key" => settings.api_key.as_ref(),
        "litellm_settings.openai_key" => settings.openai_key.as_ref(),
        "env.OPENAI_API_KEY" => settings.openai_api_key.as_ref(),
        _ => panic!("{key} is not a batch route support key"),
    };
    secret.map(|text| text.expose_secret().to_owned())
}

#[derive(Clone, Copy, Debug)]
enum Expected {
    Value(&'static str),
    Unset,
    Error(&'static str),
}

#[rustfmt::skip]
#[rstest]
#[case::litellm_settings_api_key("litellm_settings:\n  api_key: sk-api\n", &[], "litellm_settings.api_key", Expected::Value("sk-api"))]
#[case::litellm_settings_openai_key("litellm_settings:\n  openai_key: sk-openai\n", &[], "litellm_settings.openai_key", Expected::Value("sk-openai"))]
#[case::env_openai_api_key("litellm_settings: {}\n", &[("OPENAI_API_KEY", "sk-env")], "env.OPENAI_API_KEY", Expected::Value("sk-env"))]
#[case::unset_defaults("litellm_settings: {}\n", &[], "litellm_settings.api_key", Expected::Unset)]
#[case::explicit_api_key_wins_over_the_environment("litellm_settings:\n  api_key: sk-api\n", &[("OPENAI_API_KEY", "sk-env")], "litellm_settings.api_key", Expected::Value("sk-api"))]
#[case::missing_environment_reference("litellm_settings:\n  openai_key: os.environ/GONE\n", &[], "litellm_settings.openai_key", Expected::Error("missing_environment"))]
#[case::wrong_value_type("litellm_settings:\n  api_key: [not, text]\n", &[], "litellm_settings.api_key", Expected::Error("yaml"))]
fn loads_settings(
    #[case] yaml: &str,
    #[case] environment: &[(&str, &str)],
    #[case] key: &str,
    #[case] expected: Expected,
) {
    match (load(yaml, environment), expected) {
        (Ok(settings), Expected::Value(text)) => {
            assert_eq!(value(&settings, key).as_deref(), Some(text));
        }
        (Ok(settings), Expected::Unset) => assert_eq!(value(&settings, key), None),
        (Err(error), Expected::Error(category)) => {
            assert_eq!(error.category(), category, "{error} is a {category} error");
        }
        (result, wanted) => panic!("{key}: expected {wanted:?}, got {result:?}"),
    }
}

// both keys load through this section, so neither shows up in the loader's unsupported-key report
#[test]
fn the_keys_are_not_reported_as_unsupported() {
    let settings = load(
        "litellm_settings:\n  api_key: sk-api\n  openai_key: sk-openai\n",
        &[],
    )
    .expect("both keys are config keys this section reads");
    assert_eq!(
        value(&settings, "litellm_settings.openai_key").as_deref(),
        Some("sk-openai")
    );
}

#[test]
fn an_explicit_empty_key_is_used_as_given() {
    let settings = load("litellm_settings:\n  api_key: \"\"\n", &[]).expect("settings load");
    assert_eq!(
        value(&settings, "litellm_settings.api_key").as_deref(),
        Some("")
    );
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/batch-route-support-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let lookup = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "sk-from-env".to_owned())]);
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    assert_eq!(
        config
            .sections
            .batch_route_support
            .openai_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-from-env")
    );
}
