#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::sections::cohere_rerank_settings::Settings;
use rstest::rstest;
use secrecy::ExposeSecret as _;

const MODULE_KEY: &str = "litellm_settings:\n  cohere_key: module-key\n";

fn settings(environment: &[(&str, &str)], source: &str) -> Result<Settings, ConfigError> {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    Ok(ConfigLoader { lookup }
        .load(source)?
        .sections
        .cohere_rerank_settings)
}

fn module_key(environment: &[(&str, &str)], source: &str) -> Option<String> {
    settings(environment, source)
        .expect("the config loads")
        .cohere_key
        .map(|secret| secret.expose_secret().to_owned())
}

#[rstest]
#[case::module_key(&[], MODULE_KEY, Some("module-key"))]
#[case::empty_module_key(&[], "litellm_settings:\n  cohere_key: ''\n", Some(""))]
#[case::missing(&[], "", None)]
#[case::environment_names_are_left_to_the_call(&[("COHERE_API_KEY", "long"), ("CO_API_KEY", "short")], "", None)]
#[case::environment_names_beside_the_module_key(&[("COHERE_API_KEY", "long")], MODULE_KEY, Some("module-key"))]
fn only_the_module_key_loads(
    #[case] environment: &[(&str, &str)],
    #[case] source: &str,
    #[case] expected: Option<&str>,
) {
    assert_eq!(module_key(environment, source).as_deref(), expected);
}

#[test]
fn an_environment_reference_in_the_module_key_loads_the_variable() {
    let key = module_key(
        &[("MODULE_KEY", "from-env")],
        "litellm_settings:\n  cohere_key: os.environ/MODULE_KEY\n",
    );
    assert_eq!(key.as_deref(), Some("from-env"));
}

#[test]
fn a_reference_to_an_unset_variable_fails_the_load() {
    let error = settings(
        &[],
        "litellm_settings:\n  cohere_key: os.environ/MODULE_KEY\n",
    )
    .expect_err("the reference cannot resolve");
    assert!(matches!(error, ConfigError::MissingEnvironment { .. }));
}
