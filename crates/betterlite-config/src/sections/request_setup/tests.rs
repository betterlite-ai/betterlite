#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_env::EnvError;
use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};

use super::Settings;

const FORWARDED_FOR_PATH: &str = "general_settings.use_x_forwarded_for";

fn load(source: &str, env: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = env
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Ok(ConfigLoader { lookup }.load(source)?.sections.request_setup)
}

#[derive(Debug)]
enum Expected {
    Loaded(Settings),
    InvalidScalar(&'static str),
    InvalidEnvironment(&'static str),
}

#[rstest]
#[case::forwarded_for_enabled(
    "general_settings:\n  use_x_forwarded_for: true\n",
    &[],
    Expected::Loaded(Settings {
        use_x_forwarded_for: Some(true),
    })
)]
#[case::forwarded_for_disabled(
    "general_settings:\n  use_x_forwarded_for: false\n",
    &[],
    Expected::Loaded(Settings {
        use_x_forwarded_for: Some(false),
    })
)]
#[case::forwarded_for_unset(
    "litellm_settings:\n  drop_params: false\n",
    &[],
    Expected::Loaded(Settings {
        use_x_forwarded_for: None,
    })
)]
#[case::forwarded_for_null(
    "general_settings:\n  use_x_forwarded_for: null\n",
    &[],
    Expected::Loaded(Settings {
        use_x_forwarded_for: None,
    })
)]
#[case::forwarded_for_env_true(
    "general_settings:\n  use_x_forwarded_for: os.environ/FORWARDED_FOR_TEST\n",
    &[("FORWARDED_FOR_TEST", "true")],
    Expected::Loaded(Settings {
        use_x_forwarded_for: Some(true),
    })
)]
#[case::forwarded_for_env_off(
    "general_settings:\n  use_x_forwarded_for: os.environ/FORWARDED_FOR_TEST\n",
    &[("FORWARDED_FOR_TEST", "0")],
    Expected::Loaded(Settings {
        use_x_forwarded_for: Some(false),
    })
)]
#[case::forwarded_for_env_empty(
    "general_settings:\n  use_x_forwarded_for: os.environ/FORWARDED_FOR_TEST\n",
    &[("FORWARDED_FOR_TEST", "")],
    Expected::Loaded(Settings {
        use_x_forwarded_for: None,
    })
)]
#[case::forwarded_for_env_invalid(
    "general_settings:\n  use_x_forwarded_for: os.environ/FORWARDED_FOR_TEST\n",
    &[("FORWARDED_FOR_TEST", "maybe")],
    Expected::InvalidEnvironment("FORWARDED_FOR_TEST")
)]
#[case::forwarded_for_text(
    "general_settings:\n  use_x_forwarded_for: \"true\"\n",
    &[],
    Expected::InvalidEnvironment(FORWARDED_FOR_PATH)
)]
#[case::forwarded_for_number(
    "general_settings:\n  use_x_forwarded_for: 1\n",
    &[],
    Expected::InvalidScalar(FORWARDED_FOR_PATH)
)]
#[case::forwarded_for_list(
    "general_settings:\n  use_x_forwarded_for: [true]\n",
    &[],
    Expected::InvalidScalar(FORWARDED_FOR_PATH)
)]
fn loads_settings(#[case] source: &str, #[case] env: &[(&str, &str)], #[case] expected: Expected) {
    match (load(source, env), expected) {
        (Ok(loaded), Expected::Loaded(want)) => assert_eq!(loaded, want),
        (Err(ConfigError::InvalidScalar { path, .. }), Expected::InvalidScalar(want)) => {
            assert_eq!(path, want);
        }
        (Err(ConfigError::Environment { source: failure }), Expected::InvalidEnvironment(want)) => {
            assert_eq!(
                failure,
                EnvError::Bool {
                    name: want.to_owned()
                }
            );
        }
        (other, want) => panic!("{want:?} expected, got {other:?}"),
    }
}

// every request-setup seed loads through B002's decoder with the key accepted
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/request-setup-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    assert!(matches!(
        config.sections.request_setup.use_x_forwarded_for,
        None | Some(true)
    ));
}

// the negative control: a near miss of a supported key still reaches the unsupported-key report
#[test]
fn reports_unknown_sibling_key() {
    let error = load("general_settings:\n  use_forwarded_for: true\n", &[])
        .expect_err("an unknown key must fail the load");
    match error {
        ConfigError::Unsupported { paths } => {
            assert_eq!(paths, vec!["general_settings.use_forwarded_for".to_owned()]);
        }
        other @ (ConfigError::CustomDimensions(_)
        | ConfigError::Environment { .. }
        | ConfigError::Yaml { .. }
        | ConfigError::MissingEnvironment { .. }
        | ConfigError::InvalidFloat { .. }
        | ConfigError::InvalidInteger { .. }
        | ConfigError::InvalidScalar { .. }
        | ConfigError::LoadThread { .. }) => panic!("Unsupported expected, got {other:?}"),
    }
}
