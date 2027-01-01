#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;
use secrecy::ExposeSecret as _;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::azure_content_safety::Settings;

const LISTED: &str = "litellm_settings:\n  callbacks: [prometheus, azure_content_safety]\n";

fn load(source: &str) -> Result<Settings, ConfigError> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)?;
    Ok(config.sections.azure_content_safety)
}

#[test]
fn loaded_azure_content_safety_config() {
    let source = format!(
        "{LISTED}  azure_content_safety_params:\n    endpoint: https://safety.example.com\n    api_key: oracle-azure-key\n    thresholds: {{Hate: 6, Violence: 2}}\n"
    );
    let params = load(&source)
        .unwrap()
        .params
        .expect("the listed callback reads its params");
    assert_eq!(params.endpoint, "https://safety.example.com");
    assert_eq!(params.api_key.expose_secret(), "oracle-azure-key");
    let thresholds = BTreeMap::from([("Hate".to_owned(), 6), ("Violence".to_owned(), 2)]);
    assert_eq!(params.thresholds, Some(thresholds));
    let unlisted = "litellm_settings:\n  callbacks: [prometheus]\n  azure_content_safety_params:\n    endpoint: https://safety.example.com\n    region: eastus\n";
    assert!(load(unlisted).unwrap().params.is_none());
}

#[rstest]
#[case::absent_key("")]
#[case::null_thresholds("    thresholds: null\n")]
fn thresholds_left_out_keep_the_class_defaults(#[case] thresholds: &str) {
    let source = format!(
        "{LISTED}  azure_content_safety_params:\n    endpoint: https://safety.example.com\n    api_key: oracle-azure-key\n{thresholds}"
    );
    let params = load(&source).unwrap().params.unwrap();
    assert_eq!(params.thresholds, None);
}

#[rstest]
#[case::absent_params("", "litellm_settings.azure_content_safety_params")]
#[case::null_params(
    "  azure_content_safety_params: null\n",
    "litellm_settings.azure_content_safety_params"
)]
#[case::list_params(
    "  azure_content_safety_params: [one]\n",
    "litellm_settings.azure_content_safety_params"
)]
#[case::missing_endpoint(
    "  azure_content_safety_params:\n    api_key: oracle-azure-key\n",
    "litellm_settings.azure_content_safety_params.endpoint"
)]
#[case::missing_api_key(
    "  azure_content_safety_params:\n    endpoint: https://safety.example.com\n",
    "litellm_settings.azure_content_safety_params.api_key"
)]
#[case::numeric_api_key(
    "  azure_content_safety_params:\n    endpoint: https://safety.example.com\n    api_key: 42\n",
    "litellm_settings.azure_content_safety_params.api_key"
)]
#[case::text_thresholds(
    "  azure_content_safety_params:\n    endpoint: https://safety.example.com\n    api_key: oracle-azure-key\n    thresholds: high\n",
    "litellm_settings.azure_content_safety_params.thresholds"
)]
fn a_listed_callback_without_usable_params_stops_startup(#[case] params: &str, #[case] path: &str) {
    let Err(ConfigError::InvalidScalar { path: named, .. }) = load(&format!("{LISTED}{params}"))
    else {
        panic!("the constructor refuses these params");
    };
    assert_eq!(named, path);
}

#[test]
fn an_unknown_param_key_stops_startup_naming_it() {
    let source = format!(
        "{LISTED}  azure_content_safety_params:\n    endpoint: https://safety.example.com\n    api_key: oracle-azure-key\n    region: eastus\n"
    );
    let Err(ConfigError::Unsupported { paths }) = load(&source) else {
        panic!("the constructor takes no region argument");
    };
    assert_eq!(
        paths,
        ["litellm_settings.azure_content_safety_params.region"]
    );
}

#[rstest]
#[case::no_callbacks("litellm_settings:\n  azure_content_safety_params: [one]\n")]
#[case::other_callbacks(
    "litellm_settings:\n  callbacks: [prometheus]\n  azure_content_safety_params: null\n"
)]
fn params_without_the_callback_are_never_read(#[case] source: &str) {
    assert!(load(source).unwrap().params.is_none());
}

const LEGACY_ITEM: &str = "litellm_settings:\n  guardrails:\n    - content:\n        callbacks: [azure_content_safety]\n        default_on: true\n";
const PARAMS: &str = "  azure_content_safety_params:\n    endpoint: https://safety.example.com\n    api_key: oracle-azure-key\n";

// a default_on legacy item reaches the same initialize_callbacks_on_proxy arm, which reads litellm_settings["azure_content_safety_params"]
#[test]
fn loaded_azure_content_safety_legacy_item() {
    let params = load(&format!("{LEGACY_ITEM}{PARAMS}"))
        .unwrap()
        .params
        .expect("the default_on item reads the params");
    assert_eq!(params.endpoint, "https://safety.example.com");
    assert_eq!(params.api_key.expose_secret(), "oracle-azure-key");
    let Err(ConfigError::InvalidScalar { path, .. }) = load(LEGACY_ITEM) else {
        panic!("the arm raises a KeyError without the params");
    };
    assert_eq!(path, "litellm_settings.azure_content_safety_params");
    let not_default_on = "litellm_settings:\n  guardrails:\n    - content:\n        callbacks: [azure_content_safety]\n        default_on: false\n";
    assert!(load(not_default_on).unwrap().params.is_none());
}
