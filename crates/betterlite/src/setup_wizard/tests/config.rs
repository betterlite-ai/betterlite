#![cfg(test)]

use crate::provider_selection::PROVIDERS;
use crate::setup_wizard::config::{Environment, build_config, save};
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
fn azure_without_deployment(#[case] deployment: Option<&str>) {
    let mut env = Environment::from([
        ("AZURE_AI_API_KEY".to_owned(), SecretString::from("key")),
        (
            "_LITELLM_AZURE_AI_API_BASE_AZURE".to_owned(),
            SecretString::from("base"),
        ),
    ]);
    if let Some(value) = deployment {
        env.insert(
            "_LITELLM_AZURE_DEPLOYMENT_AZURE".to_owned(),
            SecretString::from(value),
        );
    }
    let config = build_config(&[&PROVIDERS[3]], &env, &SecretString::from(""));
    assert_eq!(
        config,
        "model_list:\n\ngeneral_settings:\n  master_key: \"\"\n\nenvironment_variables:\n  AZURE_AI_API_KEY: \"key\"\n"
    );
    assert_eq!(
        env.get("_LITELLM_AZURE_AI_API_BASE_AZURE")
            .unwrap()
            .expose_secret(),
        "base"
    );
}
#[test]
fn azure_without_base_and_slash_name() {
    let env = Environment::from([
        ("AZURE_AI_API_KEY".to_owned(), SecretString::from("key")),
        (
            "_LITELLM_AZURE_DEPLOYMENT_AZURE".to_owned(),
            SecretString::from("team/model"),
        ),
    ]);
    let config = build_config(&[&PROVIDERS[3]], &env, &SecretString::from("master"));
    assert_eq!(
        config,
        "model_list:\n  - model_name: azure-model\n    litellm_params:\n      model: azure/team/model\n      api_key: os.environ/AZURE_AI_API_KEY\n      api_version: 2024-07-01-preview\n\ngeneral_settings:\n  master_key: \"master\"\n\nenvironment_variables:\n  AZURE_AI_API_KEY: \"key\"\n"
    );
}
#[test]
fn blank_credentials_are_present() {
    let env = IndexMap::from([("OPENAI_API_KEY".to_owned(), SecretString::from(""))]);
    let config = build_config(&[&PROVIDERS[0]], &env, &SecretString::from("master"));
    assert_eq!(
        config,
        "model_list:\n  - model_name: gpt-4o\n    litellm_params:\n      model: gpt-4o\n      api_key: os.environ/OPENAI_API_KEY\n  - model_name: gpt-4o-mini\n    litellm_params:\n      model: gpt-4o-mini\n      api_key: os.environ/OPENAI_API_KEY\n\ngeneral_settings:\n  master_key: \"master\"\n\nenvironment_variables:\n  OPENAI_API_KEY: \"\"\n"
    );
}
#[cfg(unix)]
#[test]
fn config_replaces_symlink_safely() {
    use std::fs::{metadata, read_to_string, write};
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("target");
    let config = directory.path().join("litellm_config.yaml");
    write(&target, "original").unwrap();
    symlink(&target, &config).unwrap();
    save(&config, "secret").unwrap();
    assert_eq!(read_to_string(&target).unwrap(), "original");
    assert_eq!(read_to_string(&config).unwrap(), "secret");
    assert_eq!(
        metadata(&config).unwrap().permissions().mode() & 0o777,
        0o600
    );
    save(&config, "replacement").unwrap();
    assert_eq!(read_to_string(&config).unwrap(), "replacement");
}
