#![cfg(test)]

use std::collections::BTreeMap;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::tag_routing::Settings;

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.tag_routing)
}

fn router_settings(body: &str) -> String {
    format!("model_list: []\nrouter_settings:\n{body}")
}

#[test]
fn absent_keys_leave_the_pinned_defaults() {
    let resolved = settings("model_list: []\n", &[]).unwrap();
    assert_eq!(resolved, Settings::default());
    assert_eq!(resolved.enable_tag_filtering, None);
    assert!(resolved.tag_filtering_match_any);
    assert_eq!(resolved.tag_routing_prefix, None);
}

#[test]
fn an_empty_router_settings_leaves_the_defaults() {
    let resolved = settings("model_list: []\nrouter_settings: {}\n", &[]).unwrap();
    assert_eq!(resolved, Settings::default());
}

#[test]
fn explicit_values_are_read_as_given() {
    let source = router_settings(
        "  enable_tag_filtering: true\n  tag_filtering_match_any: false\n  tag_routing_prefix: \"group:\"\n",
    );
    let resolved = settings(&source, &[]).unwrap();
    assert_eq!(
        resolved,
        Settings {
            enable_tag_filtering: Some(true),
            tag_filtering_match_any: false,
            tag_routing_prefix: Some("group:".to_owned()),
        }
    );
}

#[test]
fn explicit_nulls_leave_the_optional_keys_unset() {
    let source = router_settings("  enable_tag_filtering: null\n  tag_routing_prefix: null\n");
    let resolved = settings(&source, &[]).unwrap();
    assert_eq!(resolved.enable_tag_filtering, None);
    assert_eq!(resolved.tag_routing_prefix, None);
    assert!(resolved.tag_filtering_match_any);
}

#[test]
fn environment_references_are_resolved_once() {
    let source = router_settings(
        "  enable_tag_filtering: os.environ/ENABLE_TAG_FILTERING\n  tag_filtering_match_any: os.environ/MATCH_ANY\n  tag_routing_prefix: os.environ/TAG_PREFIX\n",
    );
    let resolved = settings(
        &source,
        &[
            ("ENABLE_TAG_FILTERING", "true"),
            ("MATCH_ANY", "0"),
            ("TAG_PREFIX", "group:"),
        ],
    )
    .unwrap();
    assert_eq!(resolved.enable_tag_filtering, Some(true));
    assert!(!resolved.tag_filtering_match_any);
    assert_eq!(resolved.tag_routing_prefix, Some("group:".to_owned()));
}

#[test]
fn empty_environment_values_count_as_unset() {
    let source = router_settings(
        "  enable_tag_filtering: os.environ/ENABLE_TAG_FILTERING\n  tag_filtering_match_any: os.environ/MATCH_ANY\n  tag_routing_prefix: os.environ/TAG_PREFIX\n",
    );
    let resolved = settings(
        &source,
        &[
            ("ENABLE_TAG_FILTERING", ""),
            ("MATCH_ANY", ""),
            ("TAG_PREFIX", ""),
        ],
    )
    .unwrap();
    assert_eq!(resolved.enable_tag_filtering, None);
    assert!(resolved.tag_filtering_match_any);
    assert_eq!(resolved.tag_routing_prefix, None);
}

#[test]
fn a_literal_empty_prefix_is_the_explicit_value() {
    let resolved = settings(&router_settings("  tag_routing_prefix: \"\"\n"), &[]).unwrap();
    assert_eq!(resolved.tag_routing_prefix, Some(String::new()));
}

#[test]
fn a_missing_environment_variable_names_its_path() {
    let source = router_settings("  enable_tag_filtering: os.environ/ABSENT\n");
    let ConfigError::MissingEnvironment { variable, path } = settings(&source, &[]).unwrap_err()
    else {
        panic!("a missing reference names the variable");
    };
    assert_eq!(variable, "ABSENT");
    assert_eq!(path, "router_settings.enable_tag_filtering");
}

#[test]
fn text_that_is_not_a_flag_is_a_load_error() {
    let source = router_settings("  enable_tag_filtering: maybe\n");
    assert!(matches!(
        settings(&source, &[]),
        Err(ConfigError::Environment { .. })
    ));
}

#[test]
fn a_non_scalar_value_is_a_load_error() {
    let number = router_settings("  tag_routing_prefix: 3\n");
    assert!(matches!(
        settings(&number, &[]),
        Err(ConfigError::Yaml { .. })
    ));
    let list = router_settings("  tag_filtering_match_any: [true]\n");
    assert!(matches!(
        settings(&list, &[]),
        Err(ConfigError::Yaml { .. })
    ));
    let mapping = router_settings("  enable_tag_filtering: {flag: true}\n");
    assert!(matches!(
        settings(&mapping, &[]),
        Err(ConfigError::Yaml { .. })
    ));
}

#[test]
fn the_shipped_valid_seed_loads() {
    let source = include_str!("../../../fuzz/corpus/config_yaml/tag-routing-valid.yaml");
    let resolved = settings(source, &[]).unwrap();
    assert_eq!(resolved.enable_tag_filtering, Some(true));
    assert!(!resolved.tag_filtering_match_any);
    assert_eq!(resolved.tag_routing_prefix, Some("group:".to_owned()));
}

#[test]
fn the_shipped_invalid_seed_is_rejected() {
    let source = include_str!("../../../fuzz/corpus/config_yaml/tag-routing-invalid.yaml");
    assert!(matches!(
        settings(source, &[]),
        Err(ConfigError::Environment { .. })
    ));
}
