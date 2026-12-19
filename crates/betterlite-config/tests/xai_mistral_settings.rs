#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::Sections;
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};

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

#[rstest]
#[case::absent("", &[],None, "https://api.mistral.ai/v1",(None,None))]
#[case::empty("", &[("MISTRAL_API_KEY",""),("MISTRAL_API_BASE",""),("CODESTRAL_API_KEY",""),("CODESTRAL_API_BASE","")],None,"https://api.mistral.ai/v1",(None,None))]
#[case::environment("", ENV, Some("m"), "https://m", (Some("c"), None))]
#[case::global(
    GLOBALS,
    ENV,
    Some("global"),
    "https://global",
    (Some("global"), Some("https://global"))
)]
fn xai_mistral_settings(
    #[case] source: &str,
    #[case] environment: &[(&str, &str)],
    #[case] key: Option<&str>,
    #[case] base: &str,
    #[case] fim: (Option<&str>, Option<&str>),
) {
    let (fim_key, fim_base) = fim;
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    let settings = ConfigLoader { lookup }.load(source).unwrap().sections;
    let mistral = &settings.mistral_credentials;
    assert_eq!(
        mistral.api_key.as_ref().map(ExposeSecret::expose_secret),
        key
    );
    assert_eq!(mistral.api_base, base);
    let codestral = &settings.codestral_credentials;
    assert_eq!(
        codestral.fim_key.as_ref().map(ExposeSecret::expose_secret),
        fim_key
    );
    assert_eq!(codestral.global_base.as_deref(), fim_base);
    assert_leaf_settings(&settings, key.is_some());
    let explicit = SecretString::from("explicit");
    let (url, token) = mistral.resolve(Some("https://explicit"), Some(&explicit));
    assert_eq!(url, "https://explicit");
    assert_eq!(token.unwrap().expose_secret(), "explicit");
}

fn assert_leaf_settings(settings: &Sections, configured: bool) {
    let codestral = &settings.codestral_credentials;
    if configured {
        assert_eq!(codestral.chat_base, "https://c");
        assert_eq!(codestral.chat_key.as_ref().unwrap().expose_secret(), "c");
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
        assert_eq!(codestral.chat_base, "https://codestral.mistral.ai/v1");
        assert!(codestral.chat_key.is_none());
        assert!(settings.xai_identity.environment_key.is_none());
    }
}
