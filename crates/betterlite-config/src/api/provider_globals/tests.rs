#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use crate::loader::ConfigLoader;

const EVERY_KEY: &str = "
litellm_settings:
  api_key: sdk-key
  api_base: http://sdk.example/v1
  xai_key: xai-key
  inception_key: inception-key
  lemonade_key: os.environ/LEMONADE_KEY
";

fn globals(source: &str) -> GlobalCredentials {
    let lookup = BTreeMap::from([(String::from("LEMONADE_KEY"), String::from("lemonade-key"))]);
    let config = ConfigLoader { lookup }.load(source).unwrap();
    GlobalCredentials::from(&config)
}

fn secret(value: Option<&SecretString>) -> Option<String> {
    value.map(|key| key.expose_secret().to_owned())
}

#[rstest]
#[case::every_key(
    EVERY_KEY,
    [
        Some("sdk-key"),
        Some("http://sdk.example/v1"),
        Some("xai-key"),
        Some("inception-key"),
        Some("lemonade-key")
    ]
)]
#[case::no_keys("{}", [None, None, None, None, None])]
fn reads_each_section(#[case] source: &str, #[case] expected: [Option<&str>; 5]) {
    let globals = globals(source);
    assert_eq!(
        secret(globals.api_key.as_ref()),
        expected[0].map(str::to_owned)
    );
    assert_eq!(globals.api_base.as_deref(), expected[1]);
    assert_eq!(
        secret(globals.xai_key.as_ref()),
        expected[2].map(str::to_owned)
    );
    assert_eq!(
        secret(globals.inception_key.as_ref()),
        expected[3].map(str::to_owned)
    );
    assert_eq!(
        secret(globals.lemonade_key.as_ref()),
        expected[4].map(str::to_owned)
    );
}
