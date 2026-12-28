#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::batch_read_routes::Settings;

fn load(source: &str) -> Result<Settings, ConfigError> {
    let lookup = BTreeMap::from([(String::from("BATCH_READ_LB"), String::from("true"))]);
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.batch_read_routes)
}

#[rstest]
#[case::omitted("{}", None)]
#[case::null(
    "litellm_settings:\n  enable_loadbalancing_on_batch_endpoints: null\n",
    None
)]
#[case::explicit_false(
    "litellm_settings:\n  enable_loadbalancing_on_batch_endpoints: false\n",
    Some(false)
)]
#[case::explicit_true(
    "litellm_settings:\n  enable_loadbalancing_on_batch_endpoints: true\n",
    Some(true)
)]
#[case::environment_reference(
    "litellm_settings:\n  enable_loadbalancing_on_batch_endpoints: os.environ/BATCH_READ_LB\n",
    Some(true)
)]
fn loads_settings(#[case] source: &str, #[case] expected: Option<bool>) {
    let settings = load(source).expect("the batch read setting loads");
    assert_eq!(settings.loadbalancing, expected);
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/batch-read-routes-*")] path: PathBuf,
) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let settings = load(&source).expect("every corpus seed loads");
    let name = path.to_str().expect("every corpus path is UTF-8");
    let expected = if name.contains("-true") {
        Some(true)
    } else if name.contains("-false") {
        Some(false)
    } else {
        None
    };
    assert_eq!(settings.loadbalancing, expected);
}
