#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use crate::api::provider_settings_list::{SettingsListError, set_settings_list};
use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::file_upload_routing::{FILES_SETTINGS, Settings, get_files_provider_config};

fn load_with(source: &str, environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.file_upload_routing)
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn record(provider: &str, api_key: &str) -> Json {
    Json::Object(IndexMap::from([
        ("custom_llm_provider".to_owned(), text(provider)),
        ("api_key".to_owned(), text(api_key)),
    ]))
}

const RECORDS: &str = "files_settings:\n  - custom_llm_provider: openai\n    api_key: os.environ/FILE_TEST_KEY\n    api_base: https://files.test/v1\n  - custom_llm_provider: openai\n    api_key: second\n";

#[test]
fn absent_keys_take_the_defaults() {
    assert_eq!(load_with("{}", &[]).unwrap(), Settings::default());
}

#[rstest]
#[case::null("files_settings:\n", None)]
#[case::empty("files_settings: []\n", Some(Vec::new()))]
fn loads_a_null_and_an_empty_list_apart(#[case] source: &str, #[case] expected: Option<Vec<Json>>) {
    assert_eq!(load_with(source, &[]).unwrap().files_settings, expected);
}

#[test]
fn resolves_each_record_secret_from_the_injected_environment() {
    let settings = load_with(RECORDS, &[("FILE_TEST_KEY", "sk-files")]).unwrap();
    let records = settings.files_settings.unwrap();
    let Json::Object(first) = &records[0] else {
        panic!("the first record is a map");
    };
    assert_eq!(first.get("api_key"), Some(&text("sk-files")));
    assert_eq!(first.get("api_base"), Some(&text("https://files.test/v1")));
    assert_eq!(records[1], record("openai", "second"));
}

#[test]
fn a_missing_secret_fails_the_load_naming_the_variable() {
    let error = load_with(RECORDS, &[]).unwrap_err();
    assert!(
        matches!(
            &error,
            ConfigError::MissingEnvironment { variable, path }
                if variable == "FILE_TEST_KEY" && path == "files_settings"
        ),
        "{error:?}"
    );
}

#[rstest]
#[case::text("files_settings: openai\n", false)]
#[case::map("files_settings: {custom_llm_provider: openai}\n", false)]
#[case::boolean_true("files_settings: true\n", true)]
fn a_non_list_fails_the_load_naming_the_key(#[case] source: &str, #[case] flag: bool) {
    let error = load_with(source, &[]).unwrap_err();
    assert!(
        matches!(&error, ConfigError::InvalidScalar { path, value } if path == "files_settings" && *value == flag),
        "{error:?}"
    );
}

#[test]
fn a_non_list_set_names_the_files_config() {
    let error = set_settings_list(
        None,
        Some(&text("openai")),
        FILES_SETTINGS,
        &BTreeMap::new(),
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid files config, expected a list is not a list"
    );
}

#[test]
fn a_non_dict_record_survives_the_load_and_fails_the_lookup() {
    let settings = load_with(
        "files_settings:\n  - not-a-record\n  - custom_llm_provider: openai\n",
        &[],
    )
    .unwrap();
    let records = settings.files_settings.unwrap();
    assert_eq!(records[0], text("not-a-record"));
    let error = get_files_provider_config(Some(&records), "openai").unwrap_err();
    assert!(matches!(
        error,
        SettingsListError::NotAProviderMap { kind: "str" }
    ));
    assert_eq!(error.to_string(), "'str' object has no attribute 'get'");
}

#[test]
fn a_null_set_keeps_the_previous_list() {
    let previous = vec![record("openai", "first")];
    let kept = set_settings_list(
        Some(previous.clone()),
        Some(&Json::Null),
        FILES_SETTINGS,
        &BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(kept, Some(previous.clone()));
    let unchanged = set_settings_list(kept, None, FILES_SETTINGS, &BTreeMap::new()).unwrap();
    assert_eq!(unchanged, Some(previous));
}

#[rstest]
#[case::unset(None)]
#[case::empty(Some(Vec::new()))]
#[case::configured(Some(vec![record("vertex_ai", "never-read")]))]
fn vertex_never_reads_the_list(#[case] records: Option<Vec<Json>>) {
    assert_eq!(
        get_files_provider_config(records.as_deref(), "vertex_ai").unwrap(),
        None
    );
}

#[test]
fn another_provider_needs_the_list_set() {
    let error = get_files_provider_config(None, "openai").unwrap_err();
    assert!(matches!(error, SettingsListError::Unset { .. }));
    assert_eq!(
        error.to_string(),
        "files_settings is not set, set it on your config.yaml file."
    );
}

#[test]
fn the_first_matching_record_wins_and_no_match_is_null() {
    let records = vec![
        record("azure", "azure-key"),
        record("openai", "first"),
        record("openai", "second"),
    ];
    assert_eq!(
        get_files_provider_config(Some(&records), "openai").unwrap(),
        Some(record("openai", "first"))
    );
    assert_eq!(
        get_files_provider_config(Some(&records), "anthropic").unwrap(),
        None
    );
    assert_eq!(
        get_files_provider_config(Some(&[]), "openai").unwrap(),
        None
    );
}

#[rstest]
#[case::literal_true(
    "litellm_settings: {enable_loadbalancing_on_batch_endpoints: true}\n",
    true
)]
#[case::literal_false(
    "litellm_settings: {enable_loadbalancing_on_batch_endpoints: false}\n",
    false
)]
#[case::null(
    "litellm_settings: {enable_loadbalancing_on_batch_endpoints: null}\n",
    false
)]
#[case::text_true(
    "litellm_settings: {enable_loadbalancing_on_batch_endpoints: 'true'}\n",
    false
)]
#[case::one(
    "litellm_settings: {enable_loadbalancing_on_batch_endpoints: 1}\n",
    false
)]
#[case::absent("litellm_settings: {}\n", false)]
fn only_a_literal_true_turns_the_legacy_batch_routing_on(
    #[case] source: &str,
    #[case] enabled: bool,
) {
    assert_eq!(load_with(source, &[]).unwrap().batch_loadbalancing, enabled);
}
