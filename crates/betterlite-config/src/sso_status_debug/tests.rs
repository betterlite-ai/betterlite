#![cfg(test)]

use crate::loader::ConfigLoader;
use rstest::rstest;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

#[rstest]
#[case::absent("{}", "", "", (false, false))]
#[case::null("general_settings: {default_team_disabled: null}", "", "", (false, false))]
#[case::configured("general_settings: {default_team_disabled: true}", "false", "false", (true, false))]
#[case::forced("general_settings: {default_team_disabled: false}", "TrUe", "true", (true, true))]
#[case::unrelated("{}", "yes", "false", (false, false))]
#[case::unrecognized("{}", "", "maybe", (false, false))]
#[case::truthy_is_not_opt_in("{}", "", "yes", (false, false))]
#[case::trimmed("{}", "", " TRUE ", (false, true))]
fn loads_status_debug_settings(
    #[case] yaml: &str,
    #[case] team: &str,
    #[case] debug: &str,
    #[case] expected: (bool, bool),
) {
    let config = ConfigLoader {
        lookup: BTreeMap::from([
            ("PROXY_DEFAULT_TEAM_DISABLED".to_owned(), team.to_owned()),
            ("ENABLE_SSO_DEBUG".to_owned(), debug.to_owned()),
        ]),
    }
    .load(yaml)
    .unwrap();
    let settings = &config.sections.sso_status_debug;
    assert_eq!(settings.default_team_disabled, expected.0);
    assert_eq!(settings.debug_enabled, expected.1);
    assert_eq!(settings.max_spendlog_rows, 1_000_000);
    assert_eq!(settings.proxy_base_url, None);
    assert_eq!(settings.logout_url, None);
    assert_eq!(settings.api_doc_base_url, None);
}

#[test]
fn loads_status_debug_settings_urls_and_threshold() {
    let config = ConfigLoader {
        lookup: serde_json::from_str::<BTreeMap<String, String>>(include_str!(
            "fixtures/urls.json"
        ))
        .unwrap(),
    }
    .load("{}")
    .unwrap();
    let settings = &config.sections.sso_status_debug;
    assert_eq!(
        settings.proxy_base_url.as_deref(),
        Some("https://proxy.test")
    );
    assert_eq!(settings.logout_url.as_deref(), Some("https://logout.test"));
    assert_eq!(
        settings.api_doc_base_url.as_deref(),
        Some("https://docs.test")
    );
    assert_eq!(settings.max_spendlog_rows, 0);
}

#[rstest]
#[case::wrong_team("general_settings: {default_team_disabled: nope}", "", "")]
#[case::wrong_threshold("{}", "bad", "")]
fn loads_status_debug_settings_rejects_bad_types(
    #[case] yaml: &str,
    #[case] count: &str,
    #[case] debug: &str,
) {
    let result = ConfigLoader {
        lookup: BTreeMap::from([
            ("MAX_SPENDLOG_ROWS_TO_QUERY".to_owned(), count.to_owned()),
            ("ENABLE_SSO_DEBUG".to_owned(), debug.to_owned()),
        ]),
    }
    .load(yaml);
    assert!(result.is_err());
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/sso-status-debug-*")] path: PathBuf,
) {
    let yaml = fs::read_to_string(path).unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&yaml)
    .unwrap();
    assert!(config.sections.sso_status_debug.default_team_disabled);
}

#[test]
fn loads_status_debug_settings_defaults() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    assert_eq!(config.sections.sso_status_debug, super::Settings::default());
}
