#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::central_auth_checks::{PassThroughEndpoint, Settings};

fn loaded(source: &str) -> Settings {
    loaded_from(source, &[]).unwrap()
}

fn loaded_from(source: &str, environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    let config = ConfigLoader { lookup }.load(source)?;
    Ok(config.sections.central_auth_checks)
}

fn endpoint(path: Option<&str>, auth_is_true: bool) -> PassThroughEndpoint {
    PassThroughEndpoint {
        path: path.map(str::to_owned),
        auth_is_true,
    }
}

#[rstest]
#[case::absent("model_list: []\n")]
#[case::empty_general_settings("general_settings: {}\n")]
#[case::null_settings(
    "general_settings:\n  pass_through_endpoints: null\n  custom_auth_run_common_checks: null\n"
)]
fn default_common_checks(#[case] source: &str) {
    let settings = loaded(source);
    assert_eq!(settings, Settings::default());
    assert!(settings.pass_through_endpoints.is_none());
    assert!(!settings.custom_auth_run_common_checks);
    assert!(!settings.pass_through_skips("/v1/chat/completions"));
}

#[test]
fn pass_through_auth_presence() {
    let source = "general_settings:\n  pass_through_endpoints:\n    - path: /one\n    - path: /two\n      auth: true\n    - path: /three\n      auth: false\n    - path: /four\n      auth: null\n    - path: /five\n      auth: \"true\"\n    - path: /six\n      auth: 1\n    - auth: true\n      target: https://example.test\n";
    let settings = loaded(source);
    let Some(endpoints) = settings.pass_through_endpoints.as_ref() else {
        panic!("the configured endpoints load");
    };
    let expected = vec![
        endpoint(Some("/one"), false),
        endpoint(Some("/two"), true),
        endpoint(Some("/three"), false),
        endpoint(Some("/four"), false),
        endpoint(Some("/five"), false),
        endpoint(Some("/six"), false),
        endpoint(None, true),
    ];
    assert_eq!(endpoints, &expected);
    // the section's exemption loop reads the typed record, so every non-true auth skips its exact path
    assert!(settings.pass_through_skips("/one"));
    assert!(!settings.pass_through_skips("/two"));
    assert!(settings.pass_through_skips("/three"));
    assert!(settings.pass_through_skips("/four"));
    assert!(settings.pass_through_skips("/five"));
    assert!(settings.pass_through_skips("/six"));
    // a pathless endpoint matches the empty route, but this one is authenticated so it never skips
    assert!(!settings.pass_through_skips(""));
    assert!(!settings.pass_through_skips("/one/child"));

    let open = loaded("general_settings:\n  pass_through_endpoints:\n    - auth: false\n");
    assert!(open.pass_through_skips(""));
    assert!(!open.pass_through_skips("/one"));
}

#[test]
fn pass_through_path_reads_the_environment() {
    let source = "general_settings:\n  pass_through_endpoints:\n    - path: os.environ/PASSTHROUGH_PATH\n      auth: false\n";
    let settings = loaded_from(source, &[("PASSTHROUGH_PATH", "/resolved/path")]).unwrap();
    assert_eq!(
        settings.pass_through_endpoints,
        Some(vec![endpoint(Some("/resolved/path"), false)])
    );
    assert!(settings.pass_through_skips("/resolved/path"));
}

#[rstest]
#[case::enabled("true", true)]
#[case::disabled("false", false)]
fn custom_common_enabled(#[case] written: &str, #[case] expected: bool) {
    let source = format!("general_settings:\n  custom_auth_run_common_checks: {written}\n");
    let settings = loaded(&source);
    assert_eq!(settings.custom_auth_run_common_checks, expected);
    assert!(settings.pass_through_endpoints.is_none());
}

#[rstest]
#[case::on("true", true)]
#[case::one("1", true)]
#[case::yes("yes", true)]
#[case::off("false", false)]
#[case::zero("0", false)]
#[case::empty_counts_as_unset("", false)]
fn custom_common_reads_the_environment(#[case] value: &str, #[case] expected: bool) {
    let source =
        "general_settings:\n  custom_auth_run_common_checks: os.environ/CUSTOM_AUTH_COMMON\n";
    let resolved = loaded_from(source, &[("CUSTOM_AUTH_COMMON", value)]).unwrap();
    assert_eq!(resolved.custom_auth_run_common_checks, expected);
}

#[test]
fn custom_common_environment_failure_names_the_setting() {
    let source =
        "general_settings:\n  custom_auth_run_common_checks: os.environ/CUSTOM_AUTH_COMMON\n";
    let missing = loaded_from(source, &[]).unwrap_err();
    assert!(matches!(
        &missing,
        ConfigError::MissingEnvironment { variable, .. } if variable == "CUSTOM_AUTH_COMMON"
    ));
    let unreadable = loaded_from(source, &[("CUSTOM_AUTH_COMMON", "sometimes")]).unwrap_err();
    assert_eq!(
        unreadable.to_string(),
        "environment variable CUSTOM_AUTH_COMMON must be a bool"
    );
}

#[rstest]
#[case::quoted("custom_auth_run_common_checks: \"true\"")]
#[case::number("custom_auth_run_common_checks: 1")]
#[case::list("custom_auth_run_common_checks: [true]")]
#[case::mapping("custom_auth_run_common_checks: {enabled: true}")]
fn custom_common_rejects_a_non_boolean(#[case] setting: &str) {
    let source = format!("general_settings:\n  {setting}\n");
    let error = loaded_from(&source, &[]).unwrap_err();
    let names_the_setting = match &error {
        ConfigError::InvalidScalar { path, .. } => {
            path == "general_settings.custom_auth_run_common_checks"
        }
        ConfigError::Yaml { .. } => true,
        ConfigError::CustomDimensions(_)
        | ConfigError::Environment { .. }
        | ConfigError::Unsupported { .. }
        | ConfigError::MissingEnvironment { .. }
        | ConfigError::InvalidFloat { .. }
        | ConfigError::InvalidInteger { .. }
        | ConfigError::LoadThread { .. } => false,
    };
    assert!(names_the_setting, "{setting}: {error}");
}
