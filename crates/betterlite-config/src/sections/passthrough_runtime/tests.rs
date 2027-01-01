#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};

#[rstest]
#[case::absent("model_list: []", "true", false)]
#[case::empty_general("general_settings: {}", "true", false)]
#[case::null(
    "general_settings: {passthrough_managed_object_ids: null}",
    "true",
    false
)]
#[case::disabled(include_str!("../../../fuzz/corpus/config_yaml/passthrough-runtime-false.yaml"), "true", false)]
#[case::enabled(include_str!("../../../fuzz/corpus/config_yaml/passthrough-runtime-true.yaml"), "false", true)]
fn loads_managed_object_ids(
    #[case] source: &str,
    #[case] environment: &str,
    #[case] expected: bool,
) {
    let lookup = BTreeMap::from([(
        "PASSTHROUGH_MANAGED_OBJECT_IDS".to_owned(),
        environment.to_owned(),
    )]);
    let config = ConfigLoader { lookup }.load(source).unwrap();
    assert_eq!(
        config.sections.passthrough_runtime.managed_object_ids,
        expected
    );
}

#[rstest]
#[case::text("invalid")]
#[case::quoted("\"true\"")]
#[case::number("1")]
#[case::list("[true]")]
#[case::mapping("{enabled: true}")]
fn requires_a_boolean(#[case] value: &str) {
    let source = format!("general_settings:\n  passthrough_managed_object_ids: {value}");
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    assert!(matches!(
        loader.load(&source),
        Err(ConfigError::Yaml { .. })
    ));
}

#[test]
fn rejects_an_unknown_neighbor() {
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    let source =
        "general_settings: {passthrough_managed_object_ids: true, unknown_passthrough: false}";
    assert!(matches!(
        loader.load(source),
        Err(ConfigError::Unsupported { paths }) if paths == ["general_settings.unknown_passthrough"]
    ));
}
