#![cfg(test)]
use crate::loader::ConfigLoader;
use rstest::rstest;
use std::collections::BTreeMap;

#[rstest]
#[case::absent("{}", false)]
#[case::null(
    "general_settings: {mcp_allow_all_keys_respects_mcp_scope: null}",
    false
)]
#[case::enabled(
    "general_settings: {mcp_allow_all_keys_respects_mcp_scope: true}",
    true
)]
#[case::disabled(
    "general_settings: {mcp_allow_all_keys_respects_mcp_scope: false}",
    false
)]
fn loads_scope(#[case] text: &str, #[case] expected: bool) {
    let loaded = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(text)
    .unwrap();
    assert_eq!(loaded.sections.mcp_allow_all_scope.respects_scope, expected);
}

#[rstest]
#[case::unset(None, false)]
#[case::empty(Some(""), false)]
#[case::enabled(Some("true"), true)]
#[case::disabled(Some("false"), false)]
fn environment_scope(#[case] value: Option<&str>, #[case] expected: bool) {
    let lookup = value
        .map(|text| ("TEST_SCOPE".to_owned(), text.to_owned()))
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let loaded = ConfigLoader { lookup }
        .load("general_settings: {mcp_allow_all_keys_respects_mcp_scope: os.environ/TEST_SCOPE}")
        .unwrap();
    assert_eq!(loaded.sections.mcp_allow_all_scope.respects_scope, expected);
}

#[rstest]
#[case::string("'yes'")]
#[case::integer("1")]
#[case::list("[]")]
fn invalid_scope(#[case] value: &str) {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let failure = loader
        .load(&format!(
            "general_settings: {{mcp_allow_all_keys_respects_mcp_scope: {value}}}"
        ))
        .unwrap_err();
    assert!(
        failure
            .to_string()
            .contains("mcp_allow_all_keys_respects_mcp_scope")
    );
}

#[test]
fn invalid_environment_bool() {
    let lookup = BTreeMap::from([("TEST_SCOPE".to_owned(), "maybe".to_owned())]);
    let failure = ConfigLoader { lookup }
        .load("general_settings: {mcp_allow_all_keys_respects_mcp_scope: os.environ/TEST_SCOPE}")
        .unwrap_err();
    assert_eq!(
        failure.to_string(),
        "environment variable TEST_SCOPE must be a bool"
    );
}
