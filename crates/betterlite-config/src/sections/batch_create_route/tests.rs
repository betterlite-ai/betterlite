#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::batch_create_route::Settings;

fn load(source: &str, environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.batch_create_route)
}

#[rstest]
#[case::unset_defaults_off("{}", false)]
#[case::explicit_true(
    "litellm_settings:\n  enable_loadbalancing_on_batch_endpoints: true\n",
    true
)]
#[case::explicit_false(
    "litellm_settings:\n  enable_loadbalancing_on_batch_endpoints: false\n",
    false
)]
#[case::null_is_off(
    "litellm_settings:\n  enable_loadbalancing_on_batch_endpoints: null\n",
    false
)]
#[case::text_true_is_not_literal_true(
    "litellm_settings:\n  enable_loadbalancing_on_batch_endpoints: \"true\"\n",
    false
)]
#[case::one_is_not_literal_true(
    "litellm_settings:\n  enable_loadbalancing_on_batch_endpoints: 1\n",
    false
)]
#[case::environment_reference_true(
    "litellm_settings:\n  enable_loadbalancing_on_batch_endpoints: os.environ/BATCH_LB\n",
    true
)]
#[case::environment_reference_unset(
    "litellm_settings:\n  enable_loadbalancing_on_batch_endpoints: os.environ/BATCH_LB_UNSET\n",
    false
)]
#[case::environment_reference_yes(
    "litellm_settings:\n  enable_loadbalancing_on_batch_endpoints: os.environ/BATCH_LB_YES\n",
    true
)]
fn loads_settings(#[case] source: &str, #[case] enabled: bool) {
    let settings = load(
        source,
        &[
            ("BATCH_LB", "true"),
            ("BATCH_LB_YES", "yes"),
            ("BATCH_LB_BAD", "maybe"),
        ],
    )
    .expect("the batch setting loads");
    assert_eq!(settings.batch_loadbalancing, enabled);
}

#[test]
fn the_key_is_not_reported_unsupported() {
    let source = "litellm_settings:\n  enable_loadbalancing_on_batch_endpoints: true\n  not_a_batch_key: 1\n";
    let Err(ConfigError::Unsupported { paths }) = load(source, &[]) else {
        panic!("the unknown sibling key is reported");
    };
    assert!(paths.iter().any(|path| path.contains("not_a_batch_key")));
    assert!(
        !paths
            .iter()
            .any(|path| path.contains("enable_loadbalancing_on_batch_endpoints"))
    );
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/batch-create-route-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let settings = load(&source, &[]).expect("every corpus seed loads");
    assert!(settings.batch_loadbalancing);
}

#[test]
fn an_unreadable_environment_flag_is_a_load_error() {
    let source =
        "litellm_settings:\n  enable_loadbalancing_on_batch_endpoints: os.environ/BATCH_LB_BAD\n";
    let error = load(source, &[("BATCH_LB_BAD", "maybe")]).expect_err("maybe is not a flag");
    assert!(error.to_string().contains("BATCH_LB_BAD"));
}
