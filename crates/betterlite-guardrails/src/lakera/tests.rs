#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_config::sections::lakera_callback::ModerationCheck;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::{
    LakeraCategoryThresholds, LakeraEventHook, LegacyLakeraModeration,
    LegacyLakeraModerationParams, SUPPORTED_EVENT_HOOKS,
};

#[path = "tests/lakera_moderation.rs"]
mod lakera_moderation;

fn empty_env(_key: &str) -> String {
    String::new()
}

fn env_with_both(key: &str) -> String {
    match key {
        "LAKERA_API_KEY" => "env-key".to_owned(),
        "LAKERA_API_BASE" => "https://env.example".to_owned(),
        _ => String::new(),
    }
}

#[rstest]
#[case::empty_env_uses_defaults(
    LegacyLakeraModerationParams::default(),
    empty_env,
    ("", "https://api.lakera.ai", ModerationCheck::InParallel),
)]
#[case::env_supplies_key_and_base(
    LegacyLakeraModerationParams::default(),
    env_with_both,
    ("env-key", "https://env.example", ModerationCheck::InParallel),
)]
#[case::explicit_values_win_over_env(
    LegacyLakeraModerationParams {
        moderation_check: Some(ModerationCheck::PreCall),
        category_thresholds: None,
        api_base: Some("https://explicit.example".to_owned()),
        api_key: Some(SecretString::from("explicit-key")),
    },
    env_with_both,
    ("explicit-key", "https://explicit.example", ModerationCheck::PreCall),
)]
fn constructor_resolves_env_defaults_and_overrides(
    #[case] params: LegacyLakeraModerationParams,
    #[case] get_env: fn(&str) -> String,
    #[case] expected: (&str, &str, ModerationCheck),
) {
    let lakera = LegacyLakeraModeration::new(params, get_env, reqwest::Client::default);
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
    let lakera = LegacyLakeraModeration::new(params, empty_env, reqwest::Client::default);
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

static HANDLER_BUILD_COUNT: AtomicUsize = AtomicUsize::new(0);

fn counting_client() -> reqwest::Client {
    HANDLER_BUILD_COUNT.fetch_add(1, Ordering::SeqCst);
    reqwest::Client::default()
}

#[test]
fn handler_is_built_once_in_constructor() {
    let before = HANDLER_BUILD_COUNT.load(Ordering::SeqCst);
    let lakera = LegacyLakeraModeration::new(
        LegacyLakeraModerationParams::default(),
        empty_env,
        counting_client,
    );
    assert_eq!(HANDLER_BUILD_COUNT.load(Ordering::SeqCst), before + 1);
    drop(lakera.async_handler);
}

#[rstest]
#[case::port_supplies_key_and_base(
    BTreeMap::from([
        ("LAKERA_API_KEY".to_owned(), "env-key".to_owned()),
        ("LAKERA_API_BASE".to_owned(), "https://env.example".to_owned()),
    ]),
    ("env-key", "https://env.example"),
)]
#[case::empty_base_falls_back_to_default(
    BTreeMap::from([("LAKERA_API_BASE".to_owned(), String::new())]),
    ("", "https://api.lakera.ai"),
)]
#[case::unset_port_uses_defaults(BTreeMap::new(), ("", "https://api.lakera.ai"))]
fn with_environment_reads_defaults_through_the_port(
    #[case] env: BTreeMap<String, String>,
    #[case] expected: (&str, &str),
) {
    let lakera = LegacyLakeraModeration::with_environment(
        LegacyLakeraModerationParams::default(),
        &env,
        reqwest::Client::default(),
    );
    assert_eq!(
        (lakera.api_key.expose_secret(), lakera.api_base.as_str()),
        expected
    );
}
