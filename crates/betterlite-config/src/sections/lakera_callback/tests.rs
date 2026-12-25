#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;
use secrecy::ExposeSecret;

use crate::loader::ConfigLoader;
use crate::sections::guardrail_identity::item::GuardrailValue;
use crate::sections::guardrail_params::error::GuardrailParamsError;
use crate::sections::guardrail_params::mode::LitellmParamsMode;
use crate::sections::guardrail_params::records::LakeraCategoryThresholds;
use crate::sections::lakera_callback::{ModerationCheck, decode_args};

const EVERY_KEY: &str = "callback_settings:\n  lakera_prompt_injection:\n    moderation_check: pre_call\n    category_thresholds:\n      jailbreak: 0.5\n      prompt_injection: 0.7\n    api_base: http://lakera.local\n    api_key: sk-lakera\n    guardrail_name: lakera-legacy\n    event_hook: pre_call\n    default_on: true\n    unknown_key: ignored\n";

// the args map the loader keeps for the callback, cloned out of the loaded config
fn lakera_args(source: &str) -> Option<BTreeMap<String, GuardrailValue>> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    config
        .sections
        .hook_callback_args
        .args
        .get("lakera_prompt_injection")
        .cloned()
}

#[test]
fn loaded_lakera_callback_config() {
    let params = decode_args(lakera_args(EVERY_KEY).as_ref()).unwrap();
    assert_eq!(params.moderation_check, ModerationCheck::PreCall);
    assert_eq!(
        params.category_thresholds,
        Some(LakeraCategoryThresholds {
            prompt_injection: Some(0.7_f64),
            jailbreak: Some(0.5_f64),
        })
    );
    assert_eq!(params.api_base.as_deref(), Some("http://lakera.local"));
    assert_eq!(
        params.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-lakera")
    );
    assert_eq!(params.guardrail_name.as_deref(), Some("lakera-legacy"));
    assert_eq!(
        params.event_hook,
        Some(LitellmParamsMode::One("pre_call".to_owned()))
    );
    assert!(params.default_on);
}

#[rstest]
#[case::absent_map("litellm_settings:\n  callbacks: [lakera_prompt_injection]\n")]
#[case::empty_map("callback_settings:\n  lakera_prompt_injection: {}\n")]
#[case::unknown_key_only(
    "callback_settings:\n  lakera_prompt_injection:\n    unknown_key: ignored\n"
)]
fn a_map_without_known_keys_gives_the_defaults(#[case] source: &str) {
    let params = decode_args(lakera_args(source).as_ref()).unwrap();
    assert_eq!(params.moderation_check, ModerationCheck::InParallel);
    assert_eq!(params.category_thresholds, None);
    assert_eq!(params.api_base, None);
    assert!(params.api_key.is_none());
    assert_eq!(params.guardrail_name, None);
    assert_eq!(params.event_hook, None);
    assert!(!params.default_on);
}

#[rstest]
#[case::moderation_check("moderation_check: always", "moderation_check")]
#[case::default_on("default_on: sometimes", "default_on")]
#[case::threshold(
    "category_thresholds:\n      jailbreak: high",
    "category_thresholds.jailbreak"
)]
fn a_value_of_the_wrong_type_names_its_key(#[case] entry: &str, #[case] key: &str) {
    let source = format!("callback_settings:\n  lakera_prompt_injection:\n    {entry}\n");
    let Err(GuardrailParamsError::InvalidField { field }) =
        decode_args(lakera_args(&source).as_ref())
    else {
        panic!("the wrong value type decodes");
    };
    assert_eq!(field, key);
}
