#![cfg(test)]

use crate::types::Config;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;

#[rstest]
#[case::unset(None, None, None, None)]
#[case::empty_nim(None, Some(""), None, None)]
#[case::empty_explicit(None, None, Some(""), None)]
#[case::riva(Some("riva"), Some("nim"), None, Some("riva"))]
#[case::nim(None, Some("nim"), None, Some("nim"))]
#[case::empty_riva(Some(""), Some("nim"), Some(""), Some("nim"))]
#[case::explicit(Some("riva"), Some("nim"), Some("explicit"), Some("explicit"))]
fn riva_dispatch_settings(
    #[case] riva: Option<&str>,
    #[case] nim: Option<&str>,
    #[case] explicit: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let mut environment = BTreeMap::new();
    environment.extend(riva.map(|key| (String::from("NVIDIA_RIVA_API_KEY"), key.to_owned())));
    environment.extend(nim.map(|key| (String::from("NVIDIA_NIM_API_KEY"), key.to_owned())));
    let key = explicit.map(SecretString::from);
    let (api_base, api_key) = Config::riva_dispatch_settings(&environment, None, key.as_ref());
    assert_eq!(api_base, None);
    assert_eq!(
        api_key.as_ref().map(|value| value.expose_secret()),
        expected
    );
}

#[rstest]
#[case::absent(None, None, None)]
#[case::empty_environment(Some(""), None, None)]
#[case::environment(Some("grpc://env"), None, Some("grpc://env"))]
#[case::empty_explicit(Some("grpc://env"), Some(""), Some("grpc://env"))]
#[case::explicit(Some("grpc://env"), Some("grpc://explicit"), Some("grpc://explicit"))]
fn riva_dispatch_settings_base(
    #[case] environment_base: Option<&str>,
    #[case] explicit: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let environment = environment_base
        .map(|base| (String::from("NVIDIA_RIVA_API_BASE"), base.to_owned()))
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let (base, key) = Config::riva_dispatch_settings(&environment, explicit, None);
    assert_eq!(base.as_deref(), expected);
    assert!(key.is_none());
}
