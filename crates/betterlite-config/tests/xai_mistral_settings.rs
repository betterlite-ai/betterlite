#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::Sections;
use rstest::rstest;
use secrecy::ExposeSecret;

const GLOBALS: &str =
    "litellm_settings: {api_base: os.environ/BASE, api_key: os.environ/KEY, xai_key: xkey}";
const ENV: &[(&str, &str)] = &[
    ("MISTRAL_API_KEY", "m"),
    ("MISTRAL_API_BASE", "https://m"),
    ("CODESTRAL_API_KEY", "c"),
    ("CODESTRAL_API_BASE", "https://c"),
    ("XAI_API_KEY", "x"),
    ("XAI_API_BASE", "https://x"),
    ("BASE", "https://global"),
    ("KEY", "global"),
];

fn load(source: &str, environment: &[(&str, &str)]) -> Sections {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    *ConfigLoader { lookup }.load(source).unwrap().sections
}

#[rstest]
#[case::absent("", &[], false, (None, None))]
#[case::empty("", &[("MISTRAL_API_KEY",""),("MISTRAL_API_BASE",""),("CODESTRAL_API_KEY",""),("CODESTRAL_API_BASE","")], false, (None, None))]
#[case::environment("", ENV, true, (None, None))]
#[case::global(GLOBALS, ENV, true, (Some("global"), Some("https://global")))]
fn xai_mistral_settings(
    #[case] source: &str,
    #[case] environment: &[(&str, &str)],
    #[case] configured: bool,
    #[case] fim: (Option<&str>, Option<&str>),
) {
    let (fim_key, fim_base) = fim;
    let settings = load(source, environment);
    let codestral = &settings.codestral_credentials;
    assert_eq!(
        codestral.api_key.as_ref().map(ExposeSecret::expose_secret),
        fim_key
    );
    assert_eq!(codestral.global_base.as_deref(), fim_base);
    assert_leaf_settings(&settings, configured);
}

// the resource SDK section still reads litellm_settings' api_base and api_key, so neither key is unknown
#[test]
fn litellm_globals_stay_known_without_the_mistral_section() {
    let settings = load(
        "litellm_settings: {api_base: https://global, api_key: global}",
        &[],
    );
    let global = &settings.resource_sdk_settings;
    assert_eq!(global.api_base.as_deref(), Some("https://global"));
    assert_eq!(
        global.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("global")
    );
}

fn assert_leaf_settings(settings: &Sections, configured: bool) {
    if configured {
        assert_eq!(settings.xai_identity.api_base.as_deref(), Some("https://x"));
        assert_eq!(
            settings
                .xai_identity
                .environment_key
                .as_ref()
                .unwrap()
                .expose_secret(),
            "x"
        );
        assert_eq!(
            settings
                .mistral_options
                .api_key
                .as_ref()
                .unwrap()
                .expose_secret(),
            "m"
        );
        assert_eq!(
            settings.mistral_resources.api_base.as_deref(),
            Some("https://m")
        );
    } else {
        assert!(settings.xai_identity.environment_key.is_none());
    }
}
