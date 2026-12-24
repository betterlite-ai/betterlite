#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::user_info::Settings;

fn load(source: &str) -> Result<Settings, ConfigError> {
    load_with(source, &[])
}

fn load_with(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Ok(ConfigLoader { lookup }.load(source)?.sections.user_info)
}

#[rstest]
#[case::absent("{}", false)]
#[case::false_setting("general_settings: {disable_master_key_return: false}", false)]
fn master_return_default_false(#[case] source: &str, #[case] disabled: bool) {
    assert_eq!(load(source).unwrap().disable_master_key_return, disabled);
}

#[rstest]
#[case::literal_true("general_settings: {disable_master_key_return: true}", true)]
#[case::string_true("general_settings: {disable_master_key_return: \"true\"}", false)]
#[case::integer_one("general_settings: {disable_master_key_return: 1}", false)]
#[case::float_one("general_settings: {disable_master_key_return: 1.0}", false)]
#[case::null("general_settings: {disable_master_key_return: null}", false)]
fn master_return_exact_boolean(#[case] source: &str, #[case] disabled: bool) {
    assert_eq!(load(source).unwrap().disable_master_key_return, disabled);
}

// jiff's from_env resolves TZDIR plus the platform directories; the loader takes only TZDIR, empty as unset
#[rstest]
#[case::set("TZDIR", "/opt/zoneinfo", Some("/opt/zoneinfo"))]
#[case::empty("TZDIR", "", None)]
#[case::other_variable("ZONEINFO", "/opt/zoneinfo", None)]
fn timezone_directory_comes_from_tzdir(
    #[case] name: &str,
    #[case] value: &str,
    #[case] expected: Option<&str>,
) {
    let settings = load_with("{}", &[(name, value)]).unwrap();
    assert_eq!(settings.timezone_directory, expected.map(PathBuf::from));
}

#[test]
fn timezone_directory_is_independent_of_the_yaml() {
    let settings = load_with(
        "{general_settings: {disable_master_key_return: true}}",
        &[("TZDIR", "/z")],
    )
    .unwrap();
    assert_eq!(
        settings.timezone_directory,
        Some(PathBuf::from("/z")),
        "the general_settings key does not change the environment lookup"
    );
    assert!(settings.disable_master_key_return);
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(#[files("fuzz/corpus/config_yaml/user-info-*")] path: PathBuf) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .expect("every corpus seed loads");
    assert!(config.sections.user_info.disable_master_key_return);
}
