#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::{
    LakeraCategoryThresholds, LakeraEventHook, LegacyLakeraModeration,
    LegacyLakeraModerationParams, ModerationCheck, SUPPORTED_EVENT_HOOKS,
};

#[path = "tests/lakera_moderation.rs"]
mod lakera_moderation;

fn no_env() -> BTreeMap<String, String> {
    BTreeMap::new()
}

fn env_with_both() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("LAKERA_API_KEY".to_owned(), "env-key".to_owned()),
        (
            "LAKERA_API_BASE".to_owned(),
            "https://env.example".to_owned(),
        ),
    ])
}

#[rstest]
#[case::empty_env_uses_defaults(
    LegacyLakeraModerationParams::default(),
    no_env(),
    ("", "https://api.lakera.ai", ModerationCheck::InParallel),
)]
#[case::env_supplies_key_and_base(
    LegacyLakeraModerationParams::default(),
    env_with_both(),
    ("env-key", "https://env.example", ModerationCheck::InParallel),
)]
#[case::empty_base_falls_back_to_default(
    LegacyLakeraModerationParams::default(),
    BTreeMap::from([("LAKERA_API_BASE".to_owned(), String::new())]),
    ("", "https://api.lakera.ai", ModerationCheck::InParallel),
)]
#[case::explicit_values_win_over_env(
    LegacyLakeraModerationParams {
        moderation_check: Some(ModerationCheck::PreCall),
        category_thresholds: None,
        api_base: Some("https://explicit.example".to_owned()),
        api_key: Some(SecretString::from("explicit-key")),
    },
    env_with_both(),
    ("explicit-key", "https://explicit.example", ModerationCheck::PreCall),
)]
fn constructor_resolves_env_defaults_and_overrides(
    #[case] params: LegacyLakeraModerationParams,
    #[case] env: BTreeMap<String, String>,
    #[case] expected: (&str, &str, ModerationCheck),
) {
    let lakera = LegacyLakeraModeration::new(params, &env, reqwest::Client::default());
    assert_eq!(
        (
            lakera.api_key.expose_secret(),
            lakera.api_base.as_str(),
            lakera.moderation_check,
        ),
        expected
    );
}

#[test]
fn constructor_keeps_configured_category_thresholds() {
    let params = LegacyLakeraModerationParams {
        category_thresholds: Some(LakeraCategoryThresholds {
            prompt_injection: Some(0.5_f64),
            jailbreak: Some(0.9_f64),
        }),
        moderation_check: None,
        api_base: None,
        api_key: None,
    };
    let env = no_env();
    let lakera = LegacyLakeraModeration::new(params, &env, reqwest::Client::default());
    assert_eq!(
        lakera.category_thresholds,
        Some(LakeraCategoryThresholds {
            prompt_injection: Some(0.5_f64),
            jailbreak: Some(0.9_f64),
        })
    );
}

#[test]
fn event_hooks_returns_pre_call_and_during_call() {
    assert_eq!(
        SUPPORTED_EVENT_HOOKS,
        [LakeraEventHook::PreCall, LakeraEventHook::DuringCall]
    );
}
