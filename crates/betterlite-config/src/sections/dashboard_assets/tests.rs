#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use super::Settings;
use crate::loader::{ConfigError, ConfigLoader};

#[test]
fn defaults_ignore_yaml_environment_table() {
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    let config = loader.load("environment_variables: {LITELLM_UI_PATH: /yaml, LITELLM_NON_ROOT: 'true', LITELLM_ASSETS_PATH: /logos}").unwrap();
    assert_eq!(
        config.sections.dashboard_assets,
        Settings {
            non_root: false,
            ui_path: None,
            assets_path: None,
        }
    );
    assert!(config.environment_variables.contains_key("LITELLM_UI_PATH"));
}

#[rstest]
#[case::configured("True", true, "/site", "/brand")]
#[case::empty("", false, "", "")]
#[case::flag("on", true, "relative", " asset path ")]
#[case::off("0", false, "/static", "logos")]
fn reads_asset_environment(
    #[case] flag: &str,
    #[case] enabled: bool,
    #[case] ui: &str,
    #[case] logos: &str,
) {
    let lookup = BTreeMap::from([
        ("LITELLM_UI_PATH".to_owned(), ui.to_owned()),
        ("LITELLM_ASSETS_PATH".to_owned(), logos.to_owned()),
        ("LITELLM_NON_ROOT".to_owned(), flag.to_owned()),
    ]);
    let config = ConfigLoader { lookup }.load("{}").unwrap();
    assert_eq!(
        config.sections.dashboard_assets,
        Settings {
            non_root: enabled,
            ui_path: Some(ui.to_owned()),
            assets_path: Some(logos.to_owned()),
        }
    );
}

#[test]
fn rejects_bad_flag_and_general_settings() {
    let loader = ConfigLoader {
        lookup: BTreeMap::from([("LITELLM_NON_ROOT".to_owned(), "maybe".to_owned())]),
    };
    let error = loader.load("{}").unwrap_err();
    assert!(error.to_string().contains("LITELLM_NON_ROOT"));
    assert!(matches!(
        loader.load("general_settings: {LITELLM_UI_PATH: /ui}"),
        Err(ConfigError::Unsupported { .. })
    ));
}
