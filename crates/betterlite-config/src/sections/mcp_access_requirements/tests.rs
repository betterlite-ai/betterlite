#![cfg(test)]
use crate::loader::ConfigLoader;
use rstest::rstest;
use std::collections::BTreeMap;

#[rstest]
#[case::absent("", (false, false))]
#[case::null(
    "general_settings: {require_key_mcp_access_defined: null, require_end_user_mcp_access_defined: null}",
    (false, false)
)]
#[case::key(
    "general_settings: {require_key_mcp_access_defined: true}",
    (true, false)
)]
#[case::end_user(
    "general_settings: {require_end_user_mcp_access_defined: true}",
    (false, true)
)]
#[case::explicit_false(
    "general_settings: {require_key_mcp_access_defined: false, require_end_user_mcp_access_defined: false}",
    (false, false)
)]
fn loads_requirements(#[case] text: &str, #[case] expected: (bool, bool)) {
    let (key, end) = expected;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(text)
    .unwrap();
    let settings = config.sections.mcp_access_requirements;
    assert_eq!(settings.require_key_mcp_access_defined, key);
    assert_eq!(settings.require_end_user_mcp_access_defined, end);
}

#[rstest]
#[case::unset(None, false)]
#[case::empty(Some(""), false)]
#[case::true_value(Some("true"), true)]
#[case::false_value(Some("false"), false)]
#[case::one(Some("1"), true)]
#[case::zero(Some("0"), false)]
#[case::yes(Some("yes"), true)]
#[case::no(Some("no"), false)]
#[case::on(Some("on"), true)]
#[case::off(Some("off"), false)]
#[case::uppercase(Some("TRUE"), true)]
#[case::mixed_case(Some("FaLsE"), false)]
#[case::padded_true(Some("  yes\t"), true)]
#[case::padded_false(Some("\tOFF  "), false)]
#[case::whitespace(Some(" \t "), false)]
fn environment_flags(#[case] value: Option<&str>, #[case] expected: bool) {
    let lookup = value
        .map(|text| ("FLAG".to_owned(), text.to_owned()))
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let loaded = ConfigLoader { lookup }.load("general_settings: {require_key_mcp_access_defined: os.environ/FLAG, require_end_user_mcp_access_defined: os.environ/FLAG}").unwrap();
    assert_eq!(
        loaded
            .sections
            .mcp_access_requirements
            .require_key_mcp_access_defined,
        expected
    );
    assert_eq!(
        loaded
            .sections
            .mcp_access_requirements
            .require_end_user_mcp_access_defined,
        expected
    );
}

#[rstest]
#[case::string("'yes'")]
#[case::number("1")]
#[case::list("[]")]
fn invalid_flags_name_the_field(#[case] value: &str) {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let error = loader
        .load(&format!(
            "general_settings: {{require_key_mcp_access_defined: {value}}}"
        ))
        .unwrap_err();
    assert!(error.to_string().contains("require_key_mcp_access_defined"));
}

#[test]
fn invalid_environment_bool_is_not_truthy() {
    let lookup = BTreeMap::from([("FLAG".to_owned(), "maybe".to_owned())]);
    let error = ConfigLoader { lookup }
        .load("general_settings: {require_end_user_mcp_access_defined: os.environ/FLAG}")
        .unwrap_err();
    assert_eq!(error.category(), "environment");
    assert_eq!(
        error.to_string(),
        "environment variable FLAG must be a bool"
    );
}
